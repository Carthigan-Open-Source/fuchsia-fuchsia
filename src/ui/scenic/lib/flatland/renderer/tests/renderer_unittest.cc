// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async-testing/test_loop.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/wait.h>
#include <lib/async/default.h>
#include <lib/fit/defer.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <functional>
#include <latch>
#include <memory_resource>
#include <thread>
#include <unordered_set>
#include <vector>

#include "src/lib/fsl/handles/object_info.h"
#include "src/ui/lib/escher/impl/command_buffer_pool.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/sampler_cache.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"
#include "src/ui/lib/escher/util/fuchsia_utils.h"
#include "src/ui/lib/escher/util/image_utils.h"
#include "src/ui/lib/escher/vk/gpu_allocator.h"
#include "src/ui/lib/escher/vk/impl/render_pass_cache.h"
#include "src/ui/lib/escher/vk/render_pass_info.h"
#include "src/ui/lib/escher/vk/vma_gpu_allocator.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/global_resolved_layers.h"
#include "src/ui/scenic/lib/flatland/image_formats.h"
#include "src/ui/scenic/lib/flatland/image_import/testing/image_import_test_peer.h"
#include "src/ui/scenic/lib/flatland/renderer/null_renderer.h"
#include "src/ui/scenic/lib/flatland/renderer/tests/common.h"
#include "src/ui/scenic/lib/flatland/renderer/vk_renderer.h"
// TODO(https://fxbug.dev/42179449): Remove dependency on screen_capture.
#include "gmock/gmock.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture.h"
#include "src/ui/scenic/lib/utils/check_is_on_thread.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/lib/utils/shader_warmup.h"
#include "src/ui/scenic/tests/utils/promise.h"

#include <glm/glm.hpp>
#include <glm/gtc/constants.hpp>
#include <glm/gtc/type_ptr.hpp>
#include <glm/gtx/matrix_transform_2d.hpp>

namespace flatland {

fuchsia_sysmem2::BufferUsage get_cpu_usage_read() {
  static const fuchsia_sysmem2::BufferUsage usage = [] {
    fuchsia_sysmem2::BufferUsage usage;
    usage.cpu(fuchsia_sysmem2::kCpuUsageRead);
    return usage;
  }();
  return usage;
}

using allocation::BufferCollectionUsage;
using allocation::ImageMetadata;
using fuchsia_ui_composition::ImageFlip;
using fuchsia_ui_composition::Orientation;

static bool RunPromise(async::TestLoop& loop, fpromise::promise<> promise) {
  bool done = false;
  return integration_tests::RunPromise(
      loop.dispatcher(),
      [&loop, &done] {
        while (!done) {
          loop.RunUntilIdle();
        }
      },
      promise.then([&done](fpromise::result<>& result) {
        done = true;
        return result;
      }));
}

// TODO(https://fxbug.dev/42129956): Move common functions to testing::WithParamInterface instead of
// function calls.
using NullRendererTest = RendererTest;
using VulkanRendererTest = RendererTest;

// We need this function for several tests because directly reading the vmo values for sysmem-backed
// images does not unmap the sRGB image values back into a linear space. So we have to do that
// conversion here before we do any value comparisons. This conversion could be done automatically
// if we were doing a Vulkan read on the vk::Image directly and not a sysmem read of the vmo,
// but we don't have direct access to the images in the Renderer.
static void sRGBtoLinear(const uint8_t* in_sRGB, uint8_t* out_linear, uint32_t num_bytes) {
  for (uint32_t i = 0; i < num_bytes; i++) {
    // Do not de-encode the alpha value.
    if ((i + 1) % 4 == 0) {
      out_linear[i] = in_sRGB[i];
      continue;
    }

    // Function to convert from sRGB to linear RGB.
    float s_val = (float(in_sRGB[i]) / float(0xFF));
    if (0.f <= s_val && s_val <= 0.04045f) {
      out_linear[i] = static_cast<uint8_t>((s_val / 12.92f) * 255.f);
    } else {
      out_linear[i] = static_cast<uint8_t>(std::powf(((s_val + 0.055f) / 1.055f), 2.4f) * 255.f);
    }
  }
}

namespace {

class ScopedGetImageMemoryRequirementsHook {
 public:
  // Intercepts `loader.vkGetImageMemoryRequirements` for the lifetime of this guard.
  // `override_size`, when set, replaces the reported `memory_requirements->size`.
  // `observed_size_out`, when non-null, records the driver's real reported size before overriding.
  ScopedGetImageMemoryRequirementsHook(vk::detail::DispatchLoaderDynamic& loader,
                                       std::optional<uint64_t> override_size,
                                       uint64_t* observed_size_out = nullptr)
      : loader_(loader),
        original_(loader.vkGetImageMemoryRequirements),
        override_size_(override_size),
        observed_size_out_(observed_size_out) {
    FX_CHECK(active_instance_ == nullptr);
    active_instance_ = this;
    loader_.vkGetImageMemoryRequirements = &Trampoline;
  }

  ~ScopedGetImageMemoryRequirementsHook() {
    loader_.vkGetImageMemoryRequirements = original_;
    active_instance_ = nullptr;
  }

  ScopedGetImageMemoryRequirementsHook(const ScopedGetImageMemoryRequirementsHook&) = delete;
  ScopedGetImageMemoryRequirementsHook& operator=(const ScopedGetImageMemoryRequirementsHook&) =
      delete;

 private:
  static void VKAPI_CALL Trampoline(VkDevice device, VkImage image,
                                    VkMemoryRequirements* memory_requirements) {
    ScopedGetImageMemoryRequirementsHook* self = active_instance_;
    self->original_(device, image, memory_requirements);
    if (self->observed_size_out_ != nullptr) {
      *self->observed_size_out_ = memory_requirements->size;
    }
    if (self->override_size_.has_value()) {
      memory_requirements->size = *self->override_size_;
    }
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkGetImageMemoryRequirements original_;
  std::optional<uint64_t> override_size_;
  uint64_t* observed_size_out_ = nullptr;
  static inline ScopedGetImageMemoryRequirementsHook* active_instance_ = nullptr;
};

class ScopedAllocateMemoryCounterHook {
 public:
  // Counts calls to `loader.vkAllocateMemory` for the lifetime of this guard.
  ScopedAllocateMemoryCounterHook(vk::detail::DispatchLoaderDynamic& loader, uint32_t* call_count)
      : loader_(loader), original_(loader.vkAllocateMemory), call_count_(call_count) {
    FX_CHECK(active_instance_ == nullptr);
    FX_CHECK(call_count_ != nullptr);
    active_instance_ = this;
    loader_.vkAllocateMemory = &Trampoline;
  }

  ~ScopedAllocateMemoryCounterHook() {
    loader_.vkAllocateMemory = original_;
    active_instance_ = nullptr;
  }

  ScopedAllocateMemoryCounterHook(const ScopedAllocateMemoryCounterHook&) = delete;
  ScopedAllocateMemoryCounterHook& operator=(const ScopedAllocateMemoryCounterHook&) = delete;

 private:
  static VkResult VKAPI_CALL Trampoline(VkDevice device, const VkMemoryAllocateInfo* allocate_info,
                                        const VkAllocationCallbacks* allocator,
                                        VkDeviceMemory* memory) {
    ScopedAllocateMemoryCounterHook* self = active_instance_;
    ++(*self->call_count_);
    return self->original_(device, allocate_info, allocator, memory);
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkAllocateMemory original_;
  uint32_t* call_count_;
  static inline ScopedAllocateMemoryCounterHook* active_instance_ = nullptr;
};

class ScopedWaitIdleCounterHook {
 public:
  // Counts calls to `loader.vkQueueWaitIdle` and `loader.vkDeviceWaitIdle` for the lifetime of this
  // guard.
  ScopedWaitIdleCounterHook(vk::detail::DispatchLoaderDynamic& loader, uint32_t* queue_call_count,
                            uint32_t* device_call_count)
      : loader_(loader),
        original_queue_wait_idle_(loader.vkQueueWaitIdle),
        original_device_wait_idle_(loader.vkDeviceWaitIdle),
        queue_call_count_(queue_call_count),
        device_call_count_(device_call_count) {
    FX_CHECK(active_instance_ == nullptr);
    FX_CHECK(queue_call_count_ != nullptr);
    FX_CHECK(device_call_count_ != nullptr);
    active_instance_ = this;
    loader_.vkQueueWaitIdle = &QueueWaitIdleTrampoline;
    loader_.vkDeviceWaitIdle = &DeviceWaitIdleTrampoline;
  }

  ~ScopedWaitIdleCounterHook() {
    loader_.vkQueueWaitIdle = original_queue_wait_idle_;
    loader_.vkDeviceWaitIdle = original_device_wait_idle_;
    active_instance_ = nullptr;
  }

  ScopedWaitIdleCounterHook(const ScopedWaitIdleCounterHook&) = delete;
  ScopedWaitIdleCounterHook& operator=(const ScopedWaitIdleCounterHook&) = delete;

 private:
  static VkResult VKAPI_CALL QueueWaitIdleTrampoline(VkQueue queue) {
    ScopedWaitIdleCounterHook* self = active_instance_;
    ++(*self->queue_call_count_);
    return self->original_queue_wait_idle_(queue);
  }

  static VkResult VKAPI_CALL DeviceWaitIdleTrampoline(VkDevice device) {
    ScopedWaitIdleCounterHook* self = active_instance_;
    ++(*self->device_call_count_);
    return self->original_device_wait_idle_(device);
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkQueueWaitIdle original_queue_wait_idle_;
  PFN_vkDeviceWaitIdle original_device_wait_idle_;
  uint32_t* queue_call_count_;
  uint32_t* device_call_count_;
  static inline ScopedWaitIdleCounterHook* active_instance_ = nullptr;
};

class ScopedImportSemaphoreZirconHandleHook {
 public:
  struct ImportedSemaphore {
    VkSemaphore semaphore = VK_NULL_HANDLE;
    zx_koid_t koid = ZX_KOID_INVALID;
  };

  // Records the `VkSemaphore` handle and Zircon event KOID of every valid Zircon handle imported
  // through `loader.vkImportSemaphoreZirconHandleFUCHSIA` for the lifetime of this guard.
  // Because `escher::SemaphorePool` copies `dispatch_loader()` by value at construction, install
  // this guard before creating `escher::Escher` and keep it alive until after `escher::Escher` is
  // destroyed.
  ScopedImportSemaphoreZirconHandleHook(vk::detail::DispatchLoaderDynamic& loader,
                                        std::vector<ImportedSemaphore>* imported_semaphores)
      : loader_(loader),
        original_(loader.vkImportSemaphoreZirconHandleFUCHSIA),
        imported_semaphores_(imported_semaphores) {
    FX_CHECK(active_instance_ == nullptr);
    FX_CHECK(imported_semaphores_ != nullptr);
    active_instance_ = this;
    loader_.vkImportSemaphoreZirconHandleFUCHSIA = &Trampoline;
  }

  ~ScopedImportSemaphoreZirconHandleHook() {
    loader_.vkImportSemaphoreZirconHandleFUCHSIA = original_;
    active_instance_ = nullptr;
  }

  ScopedImportSemaphoreZirconHandleHook(const ScopedImportSemaphoreZirconHandleHook&) = delete;
  ScopedImportSemaphoreZirconHandleHook& operator=(const ScopedImportSemaphoreZirconHandleHook&) =
      delete;

 private:
  static VkResult VKAPI_CALL
  Trampoline(VkDevice device, const VkImportSemaphoreZirconHandleInfoFUCHSIA* import_info) {
    ScopedImportSemaphoreZirconHandleHook* self = active_instance_;
    if (import_info != nullptr && import_info->zirconHandle != ZX_HANDLE_INVALID) {
      self->imported_semaphores_->push_back({
          .semaphore = import_info->semaphore,
          .koid = fsl::GetKoid(import_info->zirconHandle),
      });
    }
    return self->original_(device, import_info);
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkImportSemaphoreZirconHandleFUCHSIA original_;
  std::vector<ImportedSemaphore>* imported_semaphores_;
  static inline ScopedImportSemaphoreZirconHandleHook* active_instance_ = nullptr;
};

class ScopedSetBufferCollectionImageConstraintsHook {
 public:
  ScopedSetBufferCollectionImageConstraintsHook(vk::detail::DispatchLoaderDynamic& loader,
                                                bool or_in_protected_optional)
      : loader_(loader),
        original_(loader.vkSetBufferCollectionImageConstraintsFUCHSIA),
        or_in_protected_optional_(or_in_protected_optional) {
    FX_CHECK(active_instance_ == nullptr);
    active_instance_ = this;
    loader_.vkSetBufferCollectionImageConstraintsFUCHSIA = &Trampoline;
  }

  ~ScopedSetBufferCollectionImageConstraintsHook() {
    loader_.vkSetBufferCollectionImageConstraintsFUCHSIA = original_;
    active_instance_ = nullptr;
  }

  ScopedSetBufferCollectionImageConstraintsHook(
      const ScopedSetBufferCollectionImageConstraintsHook&) = delete;
  ScopedSetBufferCollectionImageConstraintsHook& operator=(
      const ScopedSetBufferCollectionImageConstraintsHook&) = delete;

  uint32_t call_count() const { return call_count_; }
  VkImageConstraintsInfoFlagsFUCHSIA last_observed_flags() const { return last_observed_flags_; }
  const std::vector<std::pair<vk::Format, uint32_t>>& last_observed_format_constraints() const {
    return last_observed_format_constraints_;
  }

 private:
  static VkResult VKAPI_CALL
  Trampoline(VkDevice device, VkBufferCollectionFUCHSIA collection,
             const VkImageConstraintsInfoFUCHSIA* image_constraints_info) {
    ScopedSetBufferCollectionImageConstraintsHook* self = active_instance_;
    ++self->call_count_;
    self->last_observed_flags_ = image_constraints_info->flags;
    self->last_observed_format_constraints_.clear();
    self->last_observed_format_constraints_.reserve(image_constraints_info->formatConstraintsCount);
    for (uint32_t i = 0; i < image_constraints_info->formatConstraintsCount; ++i) {
      const VkImageFormatConstraintsInfoFUCHSIA& fc = image_constraints_info->pFormatConstraints[i];
      self->last_observed_format_constraints_.emplace_back(
          static_cast<vk::Format>(fc.imageCreateInfo.format), fc.sysmemPixelFormat);
    }
    if (self->or_in_protected_optional_) {
      VkImageConstraintsInfoFUCHSIA modified = *image_constraints_info;
      modified.flags |= VK_IMAGE_CONSTRAINTS_INFO_PROTECTED_OPTIONAL_FUCHSIA;
      return self->original_(device, collection, &modified);
    }
    return self->original_(device, collection, image_constraints_info);
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkSetBufferCollectionImageConstraintsFUCHSIA original_;
  const bool or_in_protected_optional_;
  uint32_t call_count_ = 0;
  VkImageConstraintsInfoFlagsFUCHSIA last_observed_flags_ = 0;
  std::vector<std::pair<vk::Format, uint32_t>> last_observed_format_constraints_;
  static inline ScopedSetBufferCollectionImageConstraintsHook* active_instance_ = nullptr;
};

class ScopedGetBufferCollectionPropertiesHook {
 public:
  // Overrides `samplerYcbcrConversionComponents` returned by
  // `loader.vkGetBufferCollectionPropertiesFUCHSIA` for the lifetime of this guard.
  ScopedGetBufferCollectionPropertiesHook(vk::detail::DispatchLoaderDynamic& loader,
                                          VkComponentMapping override_components)
      : loader_(loader),
        original_(loader.vkGetBufferCollectionPropertiesFUCHSIA),
        override_components_(override_components) {
    FX_CHECK(active_instance_ == nullptr);
    active_instance_ = this;
    loader_.vkGetBufferCollectionPropertiesFUCHSIA = &Trampoline;
  }

  ~ScopedGetBufferCollectionPropertiesHook() {
    loader_.vkGetBufferCollectionPropertiesFUCHSIA = original_;
    active_instance_ = nullptr;
  }

  ScopedGetBufferCollectionPropertiesHook(const ScopedGetBufferCollectionPropertiesHook&) = delete;
  ScopedGetBufferCollectionPropertiesHook& operator=(
      const ScopedGetBufferCollectionPropertiesHook&) = delete;

  uint32_t call_count() const { return call_count_; }

 private:
  static VkResult VKAPI_CALL Trampoline(VkDevice device, VkBufferCollectionFUCHSIA collection,
                                        VkBufferCollectionPropertiesFUCHSIA* properties) {
    ScopedGetBufferCollectionPropertiesHook* self = active_instance_;
    const VkResult result = self->original_(device, collection, properties);
    if (result == VK_SUCCESS && properties != nullptr) {
      ++self->call_count_;
      properties->samplerYcbcrConversionComponents = self->override_components_;
    }
    return result;
  }

  vk::detail::DispatchLoaderDynamic& loader_;
  PFN_vkGetBufferCollectionPropertiesFUCHSIA original_;
  const VkComponentMapping override_components_;
  uint32_t call_count_ = 0;
  static inline ScopedGetBufferCollectionPropertiesHook* active_instance_ = nullptr;
};

static constexpr float kDegreesToRadians = glm::pi<float>() / 180.f;

const size_t kBytesPerRGBAPixel = 4;

glm::ivec4 GetPixel(const uint8_t* vmo_host, uint32_t width, uint32_t x, uint32_t y) {
  uint32_t r = vmo_host[y * width * 4 + x * 4];
  uint32_t g = vmo_host[y * width * 4 + x * 4 + 1];
  uint32_t b = vmo_host[y * width * 4 + x * 4 + 2];
  uint32_t a = vmo_host[y * width * 4 + x * 4 + 3];
  return glm::ivec4(r, g, b, a);
}

// When checking the output of a render target, we want to make sure that not only
// are the renderables rendered correctly, but that the rest of the image is black,
// without any errantly colored pixels.
#define CHECK_BLACK_PIXELS(bytes, kTargetWidth, kTargetHeight, color_count) \
  {                                                                         \
    uint32_t black_pixels = 0;                                              \
    for (uint32_t y = 0; y < kTargetHeight; y++) {                          \
      for (uint32_t x = 0; x < kTargetWidth; x++) {                         \
        auto col = GetPixel(bytes, kTargetWidth, x, y);                     \
        if (col == glm::ivec4(0, 0, 0, 0)) {                                \
          black_pixels++;                                                   \
        }                                                                   \
      }                                                                     \
    }                                                                       \
    EXPECT_EQ(black_pixels, kTargetWidth * kTargetHeight - color_count);    \
  }

// Utility function to simplify tests, since setting up a buffer collection is a process that
// requires a lot of boilerplate code. The |collection_info| and |collection_ptr| need to be
// kept alive in the test body, so they are passed in as parameters.
allocation::GlobalBufferCollectionId SetupBufferCollection(
    async::TestLoop& loop, const uint32_t& num_buffers, const uint32_t& image_width,
    const uint32_t& image_height, allocation::BufferCollectionUsage usage, Renderer* renderer,
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fuchsia_sysmem2::BufferCollectionInfo* collection_info,
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection>& collection_ptr,
    allocation::GlobalBufferCollectionId collection_id =
        allocation::GenerateUniqueBufferCollectionId()) {
  // First create the pair of sysmem tokens, one for the client, one for the renderer.
  auto [dup_token, local_token] = flatland::SysmemTokens::Create(sysmem_allocator);
  EXPECT_TRUE(dup_token.is_valid());
  EXPECT_TRUE(local_token.is_valid());

  auto promise = renderer->ImportBufferCollection(collection_id, sysmem_allocator,
                                                  std::move(dup_token), usage, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise)));

  // Create a client-side handle to the buffer collection and set the client constraints.
  auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
  collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(local_token),
      /*image_count*/ num_buffers,
      /*width*/ image_width,
      /*height*/ image_height, std::move(buffer_usage), fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(std::move(memory_constraints)),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  EXPECT_TRUE(collection_ptr.is_valid());

  // Have the client wait for buffers allocated so it can populate its information
  // struct with the vmo data.
  {
    auto wait_result = collection_ptr->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    *collection_info = std::move(wait_result->buffer_collection_info().value());
  }

  return collection_id;
}

ImageMetadata ImportRenderTarget(async::TestLoop& loop, Renderer* renderer,
                                 fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                                 uint32_t width = 64, uint32_t height = 32) {
  const auto target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);
  EXPECT_TRUE(local_token.is_valid());
  EXPECT_TRUE(dup_token.is_valid());
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(
                target_collection_id, sysmem_allocator, std::move(dup_token),
                BufferCollectionUsage::kRenderTarget, fuchsia_math::SizeU{width, height})));

  // Bind the client token with empty constraints so the renderer's Vulkan constraints pick the
  // device's supported format modifier (for example, `kGoogleGoldfishOptimal` on virtual GPUs).
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  const fidl::OneWayStatus bind_result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(local_token))
          .buffer_collection_request(std::move(server_end))
          .Build());
  EXPECT_TRUE(bind_result.ok());
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr(std::move(client_end));
  EXPECT_TRUE(
      target_ptr->SetConstraints(fuchsia_sysmem2::BufferCollectionSetConstraintsRequest{}).is_ok());
  EXPECT_TRUE(target_ptr->WaitForAllBuffersAllocated().is_ok());
  EXPECT_TRUE(target_ptr->Release().is_ok());

  const ImageMetadata render_target = {.collection_id = target_collection_id,
                                       .identifier = allocation::GenerateUniqueImageId(),
                                       .vmo_index = 0,
                                       .width = width,
                                       .height = height};
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget)));
  return render_target;
}

// RAII helper for client-image collections and images in renderer unit tests.
// Clears `ImportedImage` and `ImportedCollection` slots before destruction so
// `~ImportedImage()` and `~ImportedCollection()` invariants hold.
struct ScopedClientCollection {
  std::unique_ptr<utils::ScopedThreadDispatcherSetter> dispatcher_setter;
  allocation::GlobalBufferCollectionId collection_id = allocation::kInvalidId;
  fuchsia_sysmem2::BufferCollectionInfo collection_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection_ptr;
  std::shared_ptr<ImportedCollection> imported_collection;
  std::vector<std::shared_ptr<ImportedImage>> imported_images;

  ScopedClientCollection() = default;
  ScopedClientCollection(const ScopedClientCollection&) = delete;
  ScopedClientCollection& operator=(const ScopedClientCollection&) = delete;
  ScopedClientCollection(ScopedClientCollection&&) = default;
  ScopedClientCollection& operator=(ScopedClientCollection&&) = default;

  ~ScopedClientCollection() {
    for (auto& img : imported_images) {
      if (img) {
        ImageImportTestPeer::ClearForDestruction(*img);
      }
    }
    if (imported_collection) {
      ImageImportTestPeer::ClearCollectionForDestruction(*imported_collection);
    }
  }

  static ScopedClientCollection CreateFromAllocated(
      allocation::GlobalBufferCollectionId id,
      std::unique_ptr<Renderer::GpuCollection> gpu_collection, uint64_t per_buffer_bytes) {
    ScopedClientCollection out;
    if (!utils::IsOnMainThread() && async_get_default_dispatcher() != nullptr) {
      out.dispatcher_setter = std::make_unique<utils::ScopedThreadDispatcherSetter>(
          async_get_default_dispatcher(), async_get_default_dispatcher());
    }
    out.collection_id = id;
    out.imported_collection = std::make_shared<ImportedCollection>(id);
    if (gpu_collection) {
      ImageImportTestPeer::SetGpuCollection(*out.imported_collection, std::move(gpu_collection));
    }
    ImageImportTestPeer::SetCollectionState(
        *out.imported_collection, ImportedCollection::State::kGpuOnly,
        fuchsia_hardware_display_types::wire::kImageTilingTypeLinear, per_buffer_bytes);
    return out;
  }

  static ScopedClientCollection Create(
      Renderer* renderer, fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      uint32_t num_buffers, uint32_t image_width, uint32_t image_height,
      allocation::GlobalBufferCollectionId id = allocation::GenerateUniqueBufferCollectionId()) {
    auto [dup_token, local_token] = flatland::SysmemTokens::Create(sysmem_allocator);
    EXPECT_TRUE(dup_token.is_valid());
    EXPECT_TRUE(local_token.is_valid());

    auto gpu_col = renderer->CreateGpuCollection(id, std::move(dup_token));
    EXPECT_TRUE(gpu_col.is_ok());

    auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
    auto collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator, std::move(local_token), num_buffers, image_width, image_height,
        std::move(buffer_usage), fuchsia_images2::PixelFormat::kR8G8B8A8,
        std::make_optional(std::move(memory_constraints)),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    EXPECT_TRUE(collection_ptr.is_valid());

    auto wait_result = collection_ptr->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    fuchsia_sysmem2::BufferCollectionInfo info =
        std::move(wait_result->buffer_collection_info().value());
    const uint64_t per_buffer_bytes = info.settings()->buffer_settings()->raw_vmo_size().value();

    ScopedClientCollection out = CreateFromAllocated(
        id, gpu_col.is_ok() ? std::move(gpu_col.value()) : nullptr, per_buffer_bytes);
    out.collection_info = std::move(info);
    out.collection_ptr = std::move(collection_ptr);
    return out;
  }

  ImportedImage* ImportImage(Renderer* renderer, const allocation::ImageMetadata& metadata) {
    auto gpu_img = renderer->CreateGpuImage(metadata, *imported_collection->gpu_collection(),
                                            imported_collection->per_buffer_bytes());
    EXPECT_TRUE(gpu_img.is_ok());
    auto img = std::make_shared<ImportedImage>(metadata, ImageReadinessPolicy::kWaitForImports,
                                               nullptr, nullptr);
    ImageImportTestPeer::SetCollection(*img, imported_collection);
    if (gpu_img.is_ok()) {
      ImageImportTestPeer::SetReadyGpuImage(*img, std::move(gpu_img.value()));
    } else {
      ImageImportTestPeer::SetGpuFailed(*img, gpu_img.error_value());
    }
    imported_images.push_back(img);
    return img.get();
  }

  void ReleaseCollection() {
    if (imported_collection) {
      ImageImportTestPeer::ClearCollectionForDestruction(*imported_collection);
      imported_collection.reset();
    }
  }

  void ReleaseImage(allocation::GlobalImageId id) {
    for (auto& img : imported_images) {
      if (img && img->id() == id) {
        ImageImportTestPeer::ClearForDestruction(*img);
      }
    }
  }
};

// Test-local bundle of the per-layer visual params that ImageMetadata used to carry,
// which MakeLayers() maps onto ResolvedLayer.
struct TestLayerInfo {
  allocation::ImageMetadata metadata;
  ImportedImage* image = nullptr;
  BlendMode blend_mode = BlendMode::kReplace();
  std::array<float, 4> multiply_color = {1.f, 1.f, 1.f, 1.f};
};

std::vector<ResolvedLayer> MakeLayers(const std::vector<SrcToDest>& rects,
                                      const std::vector<TestLayerInfo>& images = {}) {
  FX_CHECK(rects.size() == images.size() || images.empty());
  std::vector<ResolvedLayer> output;
  output.reserve(rects.size());
  for (size_t i = 0; i < rects.size(); ++i) {
    const auto& rect = rects[i];
    const auto& meta = images.empty() ? TestLayerInfo{} : images[i];
    ResolvedLayer layer;
    layer.geometry = rect;
    layer.blend_mode = meta.blend_mode;
    layer.topology_index = ResolvedLayer::kInvalidTopologyIndex;

    if (meta.metadata.identifier == allocation::kInvalidImageId) {
      layer.multiply_color = {1.f, 1.f, 1.f, 1.f};
      layer.content = ResolvedLayer::SolidColorContent{.color = meta.multiply_color};
    } else {
      layer.multiply_color = meta.multiply_color;
      layer.content = ResolvedLayer::ImageContent{
          .image_id = meta.metadata.identifier,
          .width = meta.metadata.width,
          .height = meta.metadata.height,
          .image = meta.image,
      };
    }
    output.push_back(layer);
  }
  return output;
}

struct PartialDamageTestTarget {
  uint32_t tile_w = 0;
  uint32_t tile_h = 0;
  uint32_t target_width = 0;
  uint32_t target_height = 0;
  uint32_t readback_stride_px = 0;
  ImageMetadata render_target;
  fuchsia_sysmem2::BufferCollectionInfo readback_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> readback_ptr;
};

vk::Extent2D ComputeMaxRenderTargetGranularity(escher::Escher* escher) {
  const vk::Format depth_format = escher->device()->caps().GetMatchingDepthStencilFormat().value;
  uint32_t max_w = 1;
  uint32_t max_h = 1;
  for (const vk::Format format : {vk::Format::eR8G8B8A8Srgb, vk::Format::eB8G8R8A8Srgb}) {
    escher::RenderPassInfo::AttachmentInfo output_info{
        .format = format,
        .swapchain_layout = vk::ImageLayout::eColorAttachmentOptimal,
        .sample_count = 1,
        .is_transient = false,
    };
    escher::RenderPassInfo render_pass_info;
    escher::RenderPassInfo::InitRenderPassInfo(&render_pass_info, output_info, depth_format,
                                               vk::Format::eUndefined, /*sample_count=*/1,
                                               /*use_transient_depth_and_msaa=*/false);
    auto render_pass = escher->render_pass_cache()->ObtainRenderPass(
        render_pass_info, /*allow_render_pass_creation=*/true);
    FX_CHECK(render_pass);
    const vk::Extent2D granularity = render_pass->render_area_granularity();
    max_w = std::max(max_w, granularity.width);
    max_h = std::max(max_h, granularity.height);
  }
  return vk::Extent2D{max_w, max_h};
}

void SetupPartialDamageTestTarget(async::TestLoop& loop, escher::Escher* escher,
                                  VkRenderer* renderer,
                                  fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                                  PartialDamageTestTarget* out, uint32_t min_tile_size = 32u) {
  const vk::Extent2D granularity = ComputeMaxRenderTargetGranularity(escher);
  const uint32_t gw = std::max(1u, granularity.width);
  const uint32_t gh = std::max(1u, granularity.height);
  out->tile_w = ((min_tile_size + gw - 1) / gw) * gw;
  out->tile_h = ((min_tile_size + gh - 1) / gh) * gh;
  out->target_width = 4 * out->tile_w;
  out->target_height = 4 * out->tile_h;

  allocation::GlobalBufferCollectionId target_id = allocation::GenerateUniqueBufferCollectionId();
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);
  ASSERT_TRUE(RunPromise(loop, renderer->ImportBufferCollection(
                                   target_id, sysmem_allocator, std::move(dup_token),
                                   BufferCollectionUsage::kRenderTarget,
                                   fuchsia_math::SizeU{out->target_width, out->target_height})));
  auto [target_client_end, target_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  ASSERT_TRUE(sysmem_allocator
                  ->BindSharedCollection(
                      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
                          .token(std::move(local_token))
                          .buffer_collection_request(std::move(target_server_end))
                          .Build())
                  .ok());
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr(std::move(target_client_end));
  ASSERT_TRUE(
      target_ptr->SetConstraints(fuchsia_sysmem2::BufferCollectionSetConstraintsRequest{}).is_ok());
  ASSERT_TRUE(target_ptr->WaitForAllBuffersAllocated().is_ok());
  EXPECT_TRUE(target_ptr->Release().is_ok());

  auto readback_id = SetupBufferCollection(
      loop, 1, out->target_width, out->target_height, BufferCollectionUsage::kReadback, renderer,
      sysmem_allocator, &out->readback_info, out->readback_ptr, target_id);
  EXPECT_EQ(target_id, readback_id);
  out->readback_stride_px =
      utils::GetPixelsPerRow(out->readback_info.settings().value(), out->target_width);

  out->render_target = {.collection_id = target_id,
                        .identifier = allocation::GenerateUniqueImageId(),
                        .vmo_index = 0,
                        .width = out->target_width,
                        .height = out->target_height};
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(out->render_target, BufferCollectionUsage::kRenderTarget)));
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(out->render_target, BufferCollectionUsage::kReadback)));
}

std::pmr::vector<vk::Rect2D> ComputeAlignedDamageRenderAreasForTest(
    std::span<const types::Rectangle> damage_rects, vk::Extent2D fb_extent,
    vk::Extent2D granularity) {
  return ComputeAlignedDamageRenderAreas(damage_rects, fb_extent, granularity,
                                         std::pmr::get_default_resource());
}

}  // anonymous namespace

// Make sure a valid token can be used to import a buffer collection.
void ImportCollectionTest(async::TestLoop& loop, Renderer* renderer,
                          fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator) {
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  fidl::Arena arena;
  auto result = sysmem_allocator->AllocateSharedCollection(
      fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
          .token_request(std::move(token_server))
          .Build());
  EXPECT_TRUE(result.ok());

  auto sync_result = fidl::WireCall(token_client)->Sync();
  EXPECT_TRUE(sync_result.ok());

  // First id should be valid.
  auto bcid = allocation::GenerateUniqueBufferCollectionId();
  auto promise =
      renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(token_client),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise)));
}

// Multiple clients may need to reference the same buffer collection in the renderer
// (for example if they both need access to a global camera feed). In this case, both
// clients will be passing their own duped tokens to the same collection to the renderer,
// and will each get back a different ID. The collection itself (which is just a pointer)
// will be in the renderer's map twice. So if all tokens are set, both server-side
// importer collections should be allocated (since they are just pointers that refer
// to the same collection).
void SameTokenTwiceTest(async::TestLoop& loop, Renderer* renderer,
                        fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                        bool use_vulkan) {
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);

  // Create a client token to represent a single client.
  fidl::Arena arena;
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  fidl::OneWayStatus result =
      fidl::WireCall(local_token)
          ->Duplicate(fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateRequest::Builder(arena)
                          .rights_attenuation_mask(ZX_RIGHT_SAME_RIGHTS)
                          .token_request(std::move(server_end))
                          .Build());
  EXPECT_TRUE(result.ok());

  auto sync_result = fidl::WireCall(local_token)->Sync();
  EXPECT_TRUE(sync_result.ok());

  // First id should be valid.
  auto bcid = allocation::GenerateUniqueBufferCollectionId();
  auto promise1 =
      renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(local_token),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  // Second id should be valid.
  auto bcid2 = allocation::GenerateUniqueBufferCollectionId();
  auto promise2 =
      renderer->ImportBufferCollection(bcid2, sysmem_allocator, std::move(dup_token),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));

  // Set the client constraints.
  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(client_end),
                                          /* image_count */ 1, /* width */ 64, /* height */ 32,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // Now check that both server ids are allocated.
  auto import_promise1 =
      renderer->ImportBufferImage({.collection_id = bcid,
                                   .identifier = allocation::GenerateUniqueImageId(),
                                   .vmo_index = 0,
                                   .width = 1,
                                   .height = 1},
                                  BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(import_promise1)));

  auto import_promise2 =
      renderer->ImportBufferImage({.collection_id = bcid2,
                                   .identifier = allocation::GenerateUniqueImageId(),
                                   .vmo_index = 0,
                                   .width = 1,
                                   .height = 1},
                                  BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(import_promise2)));
}

void BadImageInputTest(async::TestLoop& loop, Renderer* renderer,
                       fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                       bool use_vulkan) {
  const uint32_t kNumImages = 1;
  auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);

  auto bcid = allocation::GenerateUniqueBufferCollectionId();
  auto promise1 =
      renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(dup_token),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(local_token),
                                          /* image_count */ kNumImages, /* width */ 64,
                                          /* height */ 32,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // Using an invalid buffer collection id.
  auto image_id = allocation::GenerateUniqueImageId();
  auto promise3 = renderer->ImportBufferImage({.collection_id = allocation::kInvalidId,
                                               .identifier = image_id,
                                               .vmo_index = kNumImages,
                                               .width = 1,
                                               .height = 1},
                                              BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise3)));

  // Using an invalid image identifier.
  auto promise4 = renderer->ImportBufferImage({.collection_id = bcid,
                                               .identifier = allocation::kInvalidImageId,
                                               .vmo_index = kNumImages,
                                               .width = 1,
                                               .height = 1},
                                              BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise4)));

  // VMO index is out of bounds.
  auto promise5 = renderer->ImportBufferImage({.collection_id = bcid,
                                               .identifier = image_id,
                                               .vmo_index = kNumImages,
                                               .width = 1,
                                               .height = 1},
                                              BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise5)));
}

// Test the ImportBufferImage() function. First call ImportBufferImage() without setting the client
// constraints, which should return false, and then set the client constraints which
// should cause it to return true.
void ImportImageTest(async::TestLoop& loop, Renderer* renderer,
                     fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                     bool use_vulkan) {
  auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);

  auto bcid = allocation::GenerateUniqueBufferCollectionId();
  auto promise1 =
      renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(dup_token),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  // The buffer collection should not be valid here.
  auto image_id = allocation::GenerateUniqueImageId();
  auto promise2 = renderer->ImportBufferImage(
      {.collection_id = bcid, .identifier = image_id, .vmo_index = 0, .width = 1, .height = 1},
      BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise2)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(local_token),
                                          /* image_count */ 1, /* width */ 64, /* height */ 32,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // The buffer collection *should* be valid here.
  auto promise3 = renderer->ImportBufferImage(
      {.collection_id = bcid, .identifier = image_id, .vmo_index = 0, .width = 1, .height = 1},
      BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));
}

// Simple release test that calls ReleaseBufferCollection() directly without
// any zx::events just to make sure that the method's functionality itself is
// working as intended.
void DeregistrationTest(async::TestLoop& loop, Renderer* renderer,
                        fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                        bool use_vulkan) {
  auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);

  auto bcid = allocation::GenerateUniqueBufferCollectionId();
  auto promise1 =
      renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(dup_token),
                                       BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  // The buffer collection should not be valid here.
  auto image_id = allocation::GenerateUniqueImageId();
  auto promise2 = renderer->ImportBufferImage(
      {.collection_id = bcid, .identifier = image_id, .vmo_index = 0, .width = 1, .height = 1},
      BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise2)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(local_token),
                                          /* image_count */ 1, /* width */ 64, /* height */ 32,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // The buffer collection *should* be valid here.
  auto promise3 = renderer->ImportBufferImage(
      {.collection_id = bcid, .identifier = image_id, .vmo_index = 0, .width = 1, .height = 1},
      BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));

  // Now release the collection.
  renderer->ReleaseBufferCollection(bcid, BufferCollectionUsage::kRenderTarget);

  // After deregistration, calling ImportBufferImage() should return false.
  auto promise4 = renderer->ImportBufferImage(
      {.collection_id = bcid, .identifier = image_id, .vmo_index = 0, .width = 1, .height = 1},
      BufferCollectionUsage::kRenderTarget);
  EXPECT_FALSE(RunPromise(loop, std::move(promise4)));
}

// Test that destroys the client GpuCollection slot before rendering and makes sure that
// an already-imported client GpuImage can still be rendered.
void RenderImageAfterBufferCollectionReleasedTest(
    async::TestLoop& loop, Renderer* renderer,
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator, bool use_vulkan) {
  auto texture_tokens = SysmemTokens::Create(sysmem_allocator);
  auto target_tokens = SysmemTokens::Create(sysmem_allocator);

  auto texture_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto gpu_collection_res =
      renderer->CreateGpuCollection(texture_collection_id, std::move(texture_tokens.dup_token));
  ASSERT_TRUE(gpu_collection_res.is_ok());

  auto promise2 = renderer->ImportBufferCollection(
      target_collection_id, sysmem_allocator, std::move(target_tokens.dup_token),
      BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  const uint32_t kWidth = 64, kHeight = 32;
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(texture_tokens.local_token),
                                          /* image_count */ 1, /* width */ kWidth,
                                          /* height */ kHeight,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(target_tokens.local_token),
                                          /* image_count */ 1, /* width */ kWidth,
                                          /* height */ kHeight,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // Import render target.
  ImageMetadata render_target = {.collection_id = target_collection_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kWidth,
                                 .height = kHeight};
  auto promise3 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));

  // Import client image.
  ScopedClientCollection client_collection = ScopedClientCollection::CreateFromAllocated(
      texture_collection_id, std::move(gpu_collection_res.value()), UINT64_MAX);
  ImageMetadata image = {.collection_id = texture_collection_id,
                         .identifier = allocation::GenerateUniqueImageId(),
                         .vmo_index = 0,
                         .width = kWidth,
                         .height = kHeight};
  ImportedImage* imported_image = client_collection.ImportImage(renderer, image);

  // Release both collections before rendering.
  client_collection.ReleaseCollection();
  renderer->ReleaseBufferCollection(target_collection_id, BufferCollectionUsage::kRenderTarget);

  // We should still be able to render this image.
  renderer->Render(
      render_target,
      MakeLayers({SrcToDest(types::RectangleF({.x = 0,
                                               .y = 0,
                                               .width = static_cast<float>(kWidth),
                                               .height = static_cast<float>(kHeight)}))},
                 {TestLayerInfo{.metadata = image, .image = imported_image}}),
      {});
  if (use_vulkan) {
    auto vk_renderer = static_cast<VkRenderer*>(renderer);
    vk_renderer->WaitIdle();
  }
}

void RenderAfterImageReleasedTest(async::TestLoop& loop, Renderer* renderer,
                                  fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                                  bool use_vulkan) {
  auto texture_tokens = SysmemTokens::Create(sysmem_allocator);
  auto target_tokens = SysmemTokens::Create(sysmem_allocator);

  auto texture_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto gpu_collection_res =
      renderer->CreateGpuCollection(texture_collection_id, std::move(texture_tokens.dup_token));
  ASSERT_TRUE(gpu_collection_res.is_ok());

  auto promise2 = renderer->ImportBufferCollection(
      target_collection_id, sysmem_allocator, std::move(target_tokens.dup_token),
      BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  const uint32_t kWidth = 64, kHeight = 32;
  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(texture_tokens.local_token),
                                          /* image_count */ 1, /* width */ kWidth,
                                          /* height */ kHeight,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  SetClientConstraintsAndWaitForAllocated(sysmem_allocator, std::move(target_tokens.local_token),
                                          /* image_count */ 1, /* width */ kWidth,
                                          /* height */ kHeight,
                                          use_vulkan ? get_none_usage() : get_cpu_usage_read(),
                                          additional_format_modifiers);

  // Import render target.
  ImageMetadata render_target = {.collection_id = target_collection_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kWidth,
                                 .height = kHeight};
  auto promise3 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));

  // Import client image, then release its GPU slot before sending an empty render.
  ScopedClientCollection client_collection = ScopedClientCollection::CreateFromAllocated(
      texture_collection_id, std::move(gpu_collection_res.value()), UINT64_MAX);
  ImageMetadata image = {.collection_id = texture_collection_id,
                         .identifier = allocation::GenerateUniqueImageId(),
                         .vmo_index = 0,
                         .width = kWidth,
                         .height = kHeight};
  client_collection.ImportImage(renderer, image);
  client_collection.ReleaseImage(image.identifier);

  // Send an empty render.
  renderer->Render(render_target, {}, {});
}

// This test checks to make sure that the Render() function properly signals
// a zx::event which can be used by an async::Wait object to asynchronously
// call a custom function.
void AsyncEventSignalTest(async::TestLoop& loop, Renderer* renderer,
                          fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                          bool use_vulkan) {
  // Setup the render target collection.
  const uint32_t kWidth = 64, kHeight = 32;
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, kWidth, kHeight, BufferCollectionUsage::kRenderTarget,
                            renderer, sysmem_allocator, &client_target_info, target_ptr);

  // Now that the renderer and client have set their contraints, we can import the render target.
  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kWidth,
                                 .height = kHeight};
  auto promise = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise)));

  // Create the release fence that will be passed along to the Render()
  // function and be used to signal when we should release the collection.
  zx::event release_fence;
  auto status = zx::event::create(0, &release_fence);
  EXPECT_EQ(status, ZX_OK);

  // Set up the async::Wait object to wait until the release_fence signals
  // ZX_EVENT_SIGNALED. We make use of a test loop to access an async dispatcher.
  bool signaled = false;
  auto wait = std::make_unique<async::Wait>(release_fence.get(), ZX_EVENT_SIGNALED);
  wait->set_handler([&signaled](async_dispatcher_t*, async::Wait*, zx_status_t /*status*/,
                                const zx_packet_signal_t* /*signal*/) mutable { signaled = true; });
  wait->Begin(loop.dispatcher());

  // The call to Render() will signal the release fence, triggering the wait object to
  // call its handler function.
  std::vector<zx::event> fences;
  fences.push_back(std::move(release_fence));
  renderer->Render(render_target, {}, {.release_fences = fences});

  if (use_vulkan) {
    auto vk_renderer = static_cast<VkRenderer*>(renderer);
    vk_renderer->WaitIdle();
  }

  // Close the test loop and test that our handler was called.
  loop.RunUntilIdle();
  EXPECT_TRUE(signaled);
}

void ImportBufferImageRejectsDimensionsExceedingAllocatedBufferSizeTest(
    async::TestLoop& loop, Renderer* renderer,
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator, bool use_vulkan) {
  constexpr BufferCollectionUsage kUsages[] = {
      BufferCollectionUsage::kRenderTarget,
      BufferCollectionUsage::kReadback,
  };

  for (const BufferCollectionUsage usage : kUsages) {
    SCOPED_TRACE(::testing::Message()
                 << "usage="
                 << (usage == BufferCollectionUsage::kRenderTarget ? "kRenderTarget"
                                                                   : "kReadback"));
    auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);
    const auto bcid = allocation::GenerateUniqueBufferCollectionId();
    ASSERT_TRUE(
        RunPromise(loop, renderer->ImportBufferCollection(
                             bcid, sysmem_allocator, std::move(dup_token), usage, std::nullopt)));

    // Allocate a 16x16 buffer and read back the negotiated sysmem constraints so the tested
    // dimensions account for driver-specific row-stride and size constraints (such as Freedreno's
    // 256-byte row divisor and 32-pixel `required_max_size` height padding, as well as any driver
    // `size_alignment`).
    constexpr uint32_t kAllocatedWidth = 16;
    constexpr uint32_t kAllocatedHeight = 16;
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
    {
      fidl::Arena arena;
      auto bind_result = sysmem_allocator->BindSharedCollection(
          fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
              .token(std::move(local_token))
              .buffer_collection_request(std::move(server_end))
              .Build());
      ASSERT_TRUE(bind_result.ok());
    }
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> client_collection(std::move(client_end));

    std::vector<fuchsia_images2::PixelFormatModifier> format_modifiers = {
        fuchsia_images2::PixelFormatModifier::kLinear,
    };
    if (use_vulkan && escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
      format_modifiers.push_back(fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
    }
    std::vector<fuchsia_sysmem2::ImageFormatConstraints> image_format_constraints;
    image_format_constraints.reserve(format_modifiers.size());
    for (const auto modifier : format_modifiers) {
      fuchsia_sysmem2::ImageFormatConstraints ifc;
      ifc.color_spaces(std::vector{fuchsia_images2::ColorSpace::kSrgb});
      ifc.pixel_format(fuchsia_images2::PixelFormat::kR8G8B8A8);
      ifc.pixel_format_modifier(modifier);
      ifc.required_min_size(fuchsia_math::SizeU(kAllocatedWidth, kAllocatedHeight));
      ifc.required_max_size_list(
          std::vector{fuchsia_math::SizeU(kAllocatedWidth, kAllocatedHeight)});
      image_format_constraints.push_back(std::move(ifc));
    }
    fuchsia_sysmem2::BufferCollectionConstraints client_constraints;
    client_constraints.usage(use_vulkan ? get_none_usage() : get_cpu_usage_read());
    client_constraints.min_buffer_count(1);
    client_constraints.image_format_constraints(std::move(image_format_constraints));
    fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
    set_constraints_request.constraints(std::move(client_constraints));
    ASSERT_TRUE(client_collection->SetConstraints(std::move(set_constraints_request)).is_ok());

    auto wait_result = client_collection->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
    const auto& info = wait_result->buffer_collection_info().value();
    ASSERT_TRUE(client_collection->Release().is_ok());

    const auto constraints = ExtractValidatedSysmemImageConstraints(info);
    ASSERT_TRUE(constraints.has_value());
    const uint32_t align_w = constraints->size_alignment_width();
    const uint32_t align_h = constraints->size_alignment_height();
    const uint32_t valid_width =
        ((std::max(kAllocatedWidth, constraints->min_width()) + align_w - 1) / align_w) * align_w;
    const uint32_t valid_height =
        ((std::max(kAllocatedHeight, constraints->min_height()) + align_h - 1) / align_h) * align_h;
    const uint32_t min_unaligned_row_bytes =
        std::max(constraints->stride_bytes_per_width_pixel() * valid_width,
                 constraints->min_bytes_per_row());
    const uint32_t row_divisor = constraints->bytes_per_row_divisor();
    const uint32_t bytes_per_row =
        ((min_unaligned_row_bytes + row_divisor - 1) / row_divisor) * row_divisor;
    ASSERT_GT(bytes_per_row, 0u);

    const uint32_t min_failing_height =
        static_cast<uint32_t>(constraints->size_bytes() / bytes_per_row) + 1;
    const uint32_t rejected_height = ((min_failing_height + align_h - 1) / align_h) * align_h;
    const ImageMetadata oversized_size_bytes = {
        .collection_id = bcid,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = valid_width,
        .height = rejected_height,
    };
    ASSERT_EQ(ValidateImageMetadataAgainstConstraints(oversized_size_bytes, *constraints),
              ImageConstraintViolation::kImageSizeExceedsBufferSize);
    EXPECT_FALSE(RunPromise(loop, renderer->ImportBufferImage(oversized_size_bytes, usage)));

    // Exceed both `size_bytes` and `raw_vmo_size`.
    const uint32_t min_vmo_failing_height =
        static_cast<uint32_t>(constraints->raw_vmo_size() / bytes_per_row) + 1;
    const uint32_t rejected_vmo_height =
        ((min_vmo_failing_height + align_h - 1) / align_h) * align_h;
    const ImageMetadata oversized_raw_vmo = {
        .collection_id = bcid,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = valid_width,
        .height = rejected_vmo_height,
    };
    ASSERT_EQ(ValidateImageMetadataAgainstConstraints(oversized_raw_vmo, *constraints),
              ImageConstraintViolation::kImageSizeExceedsBufferSize);
    EXPECT_FALSE(RunPromise(loop, renderer->ImportBufferImage(oversized_raw_vmo, usage)));

    // Importing at the allocated dimensions (rounded up to `size_alignment` / `min_size` when
    // required by the driver) and smaller valid dimensions (1x1, when permitted by driver
    // alignment/min_size) on the same collection should succeed.
    const ImageMetadata valid_image = {
        .collection_id = bcid,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = valid_width,
        .height = valid_height,
    };
    ASSERT_EQ(ValidateImageMetadataAgainstConstraints(valid_image, *constraints), std::nullopt);
    EXPECT_TRUE(RunPromise(loop, renderer->ImportBufferImage(valid_image, usage)));
    const ImageMetadata one_by_one = {
        .collection_id = bcid,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = 1,
        .height = 1,
    };
    if (!ValidateImageMetadataAgainstConstraints(one_by_one, *constraints).has_value()) {
      EXPECT_TRUE(RunPromise(loop, renderer->ImportBufferImage(one_by_one, usage)));
    }
  }
}

TEST_F(NullRendererTest, ImportCollectionTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportCollectionTest(loop, &renderer, sysmem_allocator);
}

TEST_F(NullRendererTest, SameTokenTwiceTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  SameTokenTwiceTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, BadImageInputTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  BadImageInputTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, ImportImageTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportImageTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, ImportBufferImageRejectsDimensionsExceedingAllocatedBufferSize) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportBufferImageRejectsDimensionsExceedingAllocatedBufferSizeTest(
      loop, &renderer, sysmem_allocator, /*use_vulkan=*/false);
}

TEST_F(NullRendererTest, DeregistrationTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  DeregistrationTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, RenderImageAfterBufferCollectionReleasedTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  RenderImageAfterBufferCollectionReleasedTest(loop, &renderer, sysmem_allocator,
                                               /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, RenderAfterImageReleasedTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  RenderAfterImageReleasedTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

TEST_F(NullRendererTest, AsyncEventSignalTest) {
  async::TestLoop loop;
  NullRenderer renderer;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  AsyncEventSignalTest(loop, &renderer, sysmem_allocator, /*use_vulkan*/ false);
}

VK_TEST_F(VulkanRendererTest, ImportCollectionTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportCollectionTest(loop, renderer.get(), sysmem_allocator);
}

// Regression test for https://fxbug.dev/573602747: verify that if
// vkCreateBufferCollectionFUCHSIA fails (e.g. with VK_ERROR_OUT_OF_HOST_MEMORY
// or VK_ERROR_INITIALIZATION_FAILED under transient driver/memory pressure),
// VkRenderer::SetConstraintsAndCreateVulkanBufferCollection returns
// std::nullopt and ImportBufferCollection completes its promise with an error
// rather than crashing Scenic via ESCHER_CHECKED_VK_RESULT.
VK_TEST_F(VulkanRendererTest, ImportCollectionHandlesCreateBufferCollectionFailure) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  struct ScopedCreateBufferCollectionHook {
    vk::detail::DispatchLoaderDynamic& loader;
    PFN_vkCreateBufferCollectionFUCHSIA original;
    ScopedCreateBufferCollectionHook(vk::detail::DispatchLoaderDynamic& l,
                                     PFN_vkCreateBufferCollectionFUCHSIA replacement)
        : loader(l), original(l.vkCreateBufferCollectionFUCHSIA) {
      loader.vkCreateBufferCollectionFUCHSIA = replacement;
    }
    ~ScopedCreateBufferCollectionHook() { loader.vkCreateBufferCollectionFUCHSIA = original; }
  };

  auto& dispatch_loader =
      const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());
  const auto bcid = allocation::GenerateUniqueBufferCollectionId();

  {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    auto alloc_result = sysmem_allocator->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(token_server))
            .Build());
    ASSERT_TRUE(alloc_result.ok());
    ASSERT_TRUE(fidl::WireCall(token_client)->Sync().ok());

    ScopedCreateBufferCollectionHook hook(
        dispatch_loader,
        [](VkDevice /*device*/, const VkBufferCollectionCreateInfoFUCHSIA* pCreateInfo,
           const VkAllocationCallbacks* /*pAllocator*/,
           VkBufferCollectionFUCHSIA* pCollection) -> VkResult {
          if (pCreateInfo && pCreateInfo->collectionToken != ZX_HANDLE_INVALID) {
            zx_handle_close(pCreateInfo->collectionToken);
          }
          if (pCollection) {
            *pCollection = VK_NULL_HANDLE;
          }
          return VK_ERROR_OUT_OF_HOST_MEMORY;
        });

    auto promise =
        renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(token_client),
                                         BufferCollectionUsage::kRenderTarget, std::nullopt);
    EXPECT_FALSE(RunPromise(loop, std::move(promise)));
  }

  // After the transient failure, importing with the same collection ID and a
  // healthy vkCreateBufferCollectionFUCHSIA implementation should succeed.
  {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    auto alloc_result = sysmem_allocator->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(token_server))
            .Build());
    ASSERT_TRUE(alloc_result.ok());
    ASSERT_TRUE(fidl::WireCall(token_client)->Sync().ok());

    auto promise =
        renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(token_client),
                                         BufferCollectionUsage::kRenderTarget, std::nullopt);
    EXPECT_TRUE(RunPromise(loop, std::move(promise)));
  }
}

VK_TEST_F(VulkanRendererTest, SameTokenTwiceTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  SameTokenTwiceTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, ReleaseStandaloneReadbackImageAllowsReimport) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  const uint32_t kWidth = 64;
  const uint32_t kHeight = 32;
  fuchsia_sysmem2::BufferCollectionInfo collection_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection_ptr;
  const auto bcid =
      SetupBufferCollection(loop, 1, kWidth, kHeight, BufferCollectionUsage::kReadback,
                            renderer.get(), sysmem_allocator, &collection_info, collection_ptr);

  const ImageMetadata readback_metadata = {
      .collection_id = bcid,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(readback_metadata, BufferCollectionUsage::kReadback)));

  // Re-importing the same `identifier` for `kReadback` while still registered must fail.
  EXPECT_FALSE(RunPromise(
      loop, renderer->ImportBufferImage(readback_metadata, BufferCollectionUsage::kReadback)));

  // Releasing the standalone `kReadback` image (when no `kRenderTarget` image shares `identifier`)
  // must erase it from `readback_image_map_` so a subsequent `kReadback` import succeeds.
  renderer->ReleaseBufferImage(readback_metadata.identifier);
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(readback_metadata, BufferCollectionUsage::kReadback)));
}

VK_TEST_F(VulkanRendererTest, AbandonedImportBufferCollectionAllowsReimport) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);
  const auto bcid = allocation::GenerateUniqueBufferCollectionId();

  // Drop the promise before `DuplicateSync()` replies: `VkRenderer` must release its sysmem tokens
  // cleanly without registering `bcid` or failing the surviving logical sysmem collection.
  {
    auto abandoned =
        renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(dup_token),
                                         BufferCollectionUsage::kRenderTarget, std::nullopt);
  }
  loop.RunUntilIdle();

  fidl::Arena arena;
  auto [retry_token, retry_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  ASSERT_TRUE(
      fidl::WireCall(local_token)
          ->Duplicate(fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateRequest::Builder(arena)
                          .rights_attenuation_mask(ZX_RIGHT_SAME_RIGHTS)
                          .token_request(std::move(retry_server))
                          .Build())
          .ok());
  ASSERT_TRUE(fidl::WireCall(local_token)->Sync().ok());

  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(retry_token),
                                             BufferCollectionUsage::kRenderTarget, std::nullopt)));

  std::vector<fuchsia_images2::PixelFormatModifier> additional_format_modifiers;
  if (escher::VulkanIsSupported() && escher::test::GlobalEscherUsesVirtualGpu()) {
    additional_format_modifiers.push_back(
        fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal);
  }
  // Wait for allocation while running `loop`. The reply to the abandoned import's
  // `DuplicateSync()` may not have been dispatched yet, and sysmem cannot allocate until
  // `VkRenderer` handles that reply on `loop` and releases the duplicated tokens, so blocking this
  // thread here could deadlock.
  EXPECT_TRUE(RunPromise(
      loop, SetClientConstraintsAndWaitForAllocatedAsync(
                sysmem_allocator, std::move(local_token), loop.dispatcher(), /* image_count */ 1,
                /* width */ 64, /* height */ 32, get_none_usage(), additional_format_modifiers)));
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage({.collection_id = bcid,
                                         .identifier = allocation::GenerateUniqueImageId(),
                                         .vmo_index = 0,
                                         .width = 64,
                                         .height = 32},
                                        BufferCollectionUsage::kRenderTarget)));
}

VK_TEST_F(VulkanRendererTest, AbandonedImportBufferCollectionWithClosedPeerAllowsReimport) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  const auto bcid = allocation::GenerateUniqueBufferCollectionId();

  // Drop the promise, then close the token peer before `DuplicateSync()` can reply so the canceled
  // callback takes the `!result.ok()` branch without aborting or registering `bcid`.
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  {
    auto abandoned =
        renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(token_client),
                                         BufferCollectionUsage::kRenderTarget, std::nullopt);
  }
  token_server.reset();
  loop.RunUntilIdle();

  auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator);
  EXPECT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(bcid, sysmem_allocator, std::move(dup_token),
                                             BufferCollectionUsage::kRenderTarget, std::nullopt)));
}

VK_TEST_F(VulkanRendererTest, BadImageInputTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  BadImageInputTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, ImportBufferImageRejectsDimensionsExceedingAllocatedBufferSize) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportBufferImageRejectsDimensionsExceedingAllocatedBufferSizeTest(
      loop, renderer.get(), sysmem_allocator, /*use_vulkan=*/true);
}

VK_TEST_F(VulkanRendererTest, ExtractImageRejectsMemoryRequirementsExceedingRawVmoSize) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);

  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  auto& dispatch_loader =
      const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());

  constexpr BufferCollectionUsage kUsages[] = {
      BufferCollectionUsage::kRenderTarget,
      BufferCollectionUsage::kReadback,
  };

  for (const BufferCollectionUsage usage : kUsages) {
    SCOPED_TRACE(::testing::Message()
                 << "usage="
                 << (usage == BufferCollectionUsage::kRenderTarget ? "kRenderTarget"
                                                                   : "kReadback"));
    fuchsia_sysmem2::BufferCollectionInfo collection_info;
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection_ptr;
    constexpr uint32_t kWidth = 16;
    constexpr uint32_t kHeight = 16;
    const auto bcid = SetupBufferCollection(loop, 1, kWidth, kHeight, usage, renderer.get(),
                                            sysmem_allocator, &collection_info, collection_ptr);
    const uint64_t raw_vmo_size =
        collection_info.settings()->buffer_settings()->raw_vmo_size().value();

    {
      uint32_t allocate_memory_calls = 0;
      ScopedAllocateMemoryCounterHook alloc_hook(dispatch_loader, &allocate_memory_calls);
      ScopedGetImageMemoryRequirementsHook hook(dispatch_loader, raw_vmo_size + 1);

      EXPECT_FALSE(RunPromise(
          loop, renderer->ImportBufferImage({.collection_id = bcid,
                                             .identifier = allocation::GenerateUniqueImageId(),
                                             .vmo_index = 0,
                                             .width = kWidth,
                                             .height = kHeight},
                                            usage)));
      EXPECT_EQ(allocate_memory_calls, 0u);
    }

    {
      uint32_t allocate_memory_calls = 0;
      ScopedAllocateMemoryCounterHook alloc_hook(dispatch_loader, &allocate_memory_calls);
      ScopedGetImageMemoryRequirementsHook hook(dispatch_loader, raw_vmo_size);

      EXPECT_TRUE(RunPromise(
          loop, renderer->ImportBufferImage({.collection_id = bcid,
                                             .identifier = allocation::GenerateUniqueImageId(),
                                             .vmo_index = 0,
                                             .width = kWidth,
                                             .height = kHeight},
                                            usage)));
      EXPECT_EQ(allocate_memory_calls, 1u);
    }

    // With the normal `vkGetImageMemoryRequirements()` restored, importing the image succeeds.
    EXPECT_TRUE(RunPromise(
        loop, renderer->ImportBufferImage({.collection_id = bcid,
                                           .identifier = allocation::GenerateUniqueImageId(),
                                           .vmo_index = 0,
                                           .width = kWidth,
                                           .height = kHeight},
                                          usage)));
  }
}

VK_TEST_F(VulkanRendererTest, ImportImageTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  ImportImageTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, DeregistrationTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  DeregistrationTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

// TODO(https://fxbug.dev/42144999) This test is flaking on FEMU.
VK_TEST_F(VulkanRendererTest, DISABLED_RenderImageAfterBufferCollectionReleasedTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  RenderImageAfterBufferCollectionReleasedTest(loop, renderer.get(), sysmem_allocator,
                                               /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, RenderAfterImageReleasedTest) {
  // TODO(https://fxbug.dev/42178670): Re-enable on FEMU once it doesn't flake.
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  RenderAfterImageReleasedTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, AsyncEventSignalTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  AsyncEventSignalTest(loop, renderer.get(), sysmem_allocator, /*use_vulkan*/ true);
}

VK_TEST_F(VulkanRendererTest, RenderUnsignalsPreSignaledFenceAndSkipsInvalidFences) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  const bool is_virtual_gpu = escher->device()->caps().is_virtual_gpu;

  const ImageMetadata render_target = ImportRenderTarget(loop, renderer.get(), sysmem_allocator);

  zx::event base_event;
  ASSERT_EQ(zx::event::create(0, &base_event), ZX_OK);
  zx::event fence_without_signal;
  ASSERT_EQ(base_event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_SIGNAL, &fence_without_signal),
            ZX_OK);
  zx::event fence_without_wait;
  ASSERT_EQ(base_event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_WAIT, &fence_without_wait),
            ZX_OK);
  zx::event fence_without_duplicate;
  ASSERT_EQ(
      base_event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_DUPLICATE, &fence_without_duplicate),
      ZX_OK);
  zx::event fence_without_transfer;
  ASSERT_EQ(
      base_event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_TRANSFER, &fence_without_transfer),
      ZX_OK);
  zx::event fence_without_inspect;
  ASSERT_EQ(
      base_event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_INSPECT, &fence_without_inspect),
      ZX_OK);

  zx::event pre_signaled_fence;
  ASSERT_EQ(zx::event::create(0, &pre_signaled_fence), ZX_OK);
  zx::event pre_signaled_observer;
  ASSERT_EQ(pre_signaled_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &pre_signaled_observer), ZX_OK);
  ASSERT_EQ(pre_signaled_fence.signal(0, ZX_EVENT_SIGNALED), ZX_OK);

  // Arm an edge-triggered wait while `pre_signaled_observer` is already signaled, so the wait fires
  // only if `Render()` clears `ZX_EVENT_SIGNALED` and the GPU signals it again.
  bool edge_wait_called = false;
  zx_status_t edge_wait_status = ZX_ERR_INTERNAL;
  async::WaitOnce pre_signaled_edge_wait(pre_signaled_observer.get(), ZX_EVENT_SIGNALED,
                                         ZX_WAIT_ASYNC_EDGE);
  ASSERT_EQ(pre_signaled_edge_wait.Begin(loop.dispatcher(),
                                         [&edge_wait_called, &edge_wait_status](
                                             async_dispatcher_t*, async::WaitOnce*,
                                             zx_status_t status, const zx_packet_signal_t*) {
                                           edge_wait_called = true;
                                           edge_wait_status = status;
                                         }),
            ZX_OK);

  zx::event trailing_valid_fence;
  ASSERT_EQ(zx::event::create(0, &trailing_valid_fence), ZX_OK);

  std::vector<zx::event> fences;
  fences.emplace_back();
  fences.push_back(std::move(fence_without_signal));
  fences.push_back(std::move(fence_without_wait));
  fences.push_back(std::move(fence_without_duplicate));
  fences.push_back(std::move(fence_without_transfer));
  fences.push_back(std::move(fence_without_inspect));
  fences.push_back(std::move(pre_signaled_fence));
  fences.push_back(std::move(trailing_valid_fence));

  renderer->Render(render_target, {}, {.release_fences = fences});
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), is_virtual_gpu ? 1u : 0u);
  renderer->WaitIdle();
  loop.RunUntilIdle();
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 0u);

  EXPECT_TRUE(edge_wait_called);
  EXPECT_EQ(edge_wait_status, ZX_OK);
  EXPECT_EQ(pre_signaled_observer.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(fences.back().wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  // `base_event` stays unsignaled because every rights-attenuated duplicate of it was skipped
  // rather than imported as a signal semaphore.
  EXPECT_EQ(base_event.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
}

VK_TEST_F(VulkanRendererTest,
          RenderKeepsSemaphoresAliveWhenCallerClosesFenceAndCleansUpOnDestruction) {
  async::TestLoop loop;
  std::vector<ScopedImportSemaphoreZirconHandleHook::ImportedSemaphore> imported_semaphores;
  auto& env_dispatch_loader = const_cast<vk::detail::DispatchLoaderDynamic&>(
      escher::test::EscherEnvironment::GetGlobalTestEnvironment()
          ->GetVulkanDevice()
          ->dispatch_loader());
  ScopedImportSemaphoreZirconHandleHook import_hook(env_dispatch_loader, &imported_semaphores);

  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());
  const bool is_virtual_gpu = escher->device()->caps().is_virtual_gpu;

  const ImageMetadata render_target = ImportRenderTarget(loop, renderer.get(), sysmem_allocator);

  // Enable the virtual-GPU semaphore keepalive path explicitly on non-virtual GPUs; on virtual
  // GPUs leave the constructor default untouched so the production default is exercised directly.
  if (!is_virtual_gpu) {
    renderer->set_keep_release_semaphores_alive_for_testing(true);
  }

  // Keepalive waits must not be registered when there are no valid release fences to keep alive.
  renderer->Render(render_target, {}, {});
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 0u);
  renderer->WaitIdle();
  loop.RunUntilIdle();

  {
    std::vector<zx::event> invalid_fences;
    invalid_fences.emplace_back();
    renderer->Render(render_target, {}, {.release_fences = invalid_fences});
  }
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 0u);
  renderer->WaitIdle();
  loop.RunUntilIdle();

  // Frame 1: Submit two valid caller release fences - drop the first fence's sole handle
  // immediately after `Render()` returns and keep an observer on the second. Verify that a single
  // per-frame keepalive wait is armed on a distinct renderer-private fence imported after the
  // caller fences, that `pending_semaphore_waits_` retains Frame 1's semaphores even after
  // `escher->Cleanup()` retires the command buffer, and that pooled handles are reused once waits
  // drain and `escher->Cleanup()` runs.
  zx::event frame1_observer;
  zx_koid_t frame1_dropped_koid = ZX_KOID_INVALID;
  zx_koid_t frame1_observed_koid = ZX_KOID_INVALID;
  imported_semaphores.clear();
  {
    zx::event dropped_fence;
    ASSERT_EQ(zx::event::create(0, &dropped_fence), ZX_OK);
    frame1_dropped_koid = fsl::GetKoid(dropped_fence.get());

    zx::event observed_fence;
    ASSERT_EQ(zx::event::create(0, &observed_fence), ZX_OK);
    frame1_observed_koid = fsl::GetKoid(observed_fence.get());
    ASSERT_EQ(observed_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &frame1_observer), ZX_OK);

    std::vector<zx::event> fences;
    fences.push_back(std::move(dropped_fence));
    fences.push_back(std::move(observed_fence));
    renderer->Render(render_target, {}, {.release_fences = fences});
  }
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 1u);
  const std::vector<zx_koid_t> frame1_wait_koids =
      renderer->pending_semaphore_wait_koids_for_testing();
  ASSERT_EQ(frame1_wait_koids.size(), 1u);
  ASSERT_EQ(imported_semaphores.size(), 3u);
  EXPECT_EQ(imported_semaphores[0].koid, frame1_dropped_koid);
  EXPECT_EQ(imported_semaphores[1].koid, frame1_observed_koid);
  EXPECT_NE(imported_semaphores.back().koid, frame1_dropped_koid);
  EXPECT_NE(imported_semaphores.back().koid, frame1_observed_koid);
  EXPECT_EQ(imported_semaphores.back().koid, frame1_wait_koids[0]);

  std::unordered_set<VkSemaphore> frame1_semaphores;
  for (const auto& entry : imported_semaphores) {
    ASSERT_NE(entry.semaphore, VK_NULL_HANDLE);
    frame1_semaphores.insert(entry.semaphore);
  }
  ASSERT_EQ(frame1_semaphores.size(), 3u);

  // Retire Frame 1's command buffer (`CommandBuffer::signal_semaphores_`) before draining the
  // async keepalive wait. `pending_semaphore_waits_` must be the sole owner keeping Frame 1's
  // `VkSemaphore` handles out of `SemaphorePool`, so a probe render must not reuse any of them.
  renderer->WaitIdle();
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 1u);

  imported_semaphores.clear();
  {
    zx::event probe_fence;
    ASSERT_EQ(zx::event::create(0, &probe_fence), ZX_OK);
    std::vector<zx::event> fences;
    fences.push_back(std::move(probe_fence));
    renderer->Render(render_target, {}, {.release_fences = fences});
  }
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 2u);
  ASSERT_EQ(imported_semaphores.size(), 2u);
  std::unordered_set<VkSemaphore> pooled_semaphores = frame1_semaphores;
  for (const auto& entry : imported_semaphores) {
    ASSERT_NE(entry.semaphore, VK_NULL_HANDLE);
    EXPECT_FALSE(frame1_semaphores.contains(entry.semaphore));
    pooled_semaphores.insert(entry.semaphore);
  }
  ASSERT_EQ(pooled_semaphores.size(), 5u);

  // Drain both keepalive waits and retire the probe command buffer so all 5 handles return to
  // `SemaphorePool`.
  renderer->WaitIdle();
  loop.RunUntilIdle();
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 0u);
  EXPECT_EQ(frame1_observer.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  EXPECT_TRUE(escher->Cleanup());

  // Frames 2 & 3: Submit a frame with two observed release fences followed by a second consecutive
  // frame before calling `WaitIdle()` or running the loop. Verify `pending_semaphore_waits_` tracks
  // one entry per frame (1u, then 2u), reuses all 5 pooled `VkSemaphore` handles, drains cleanly to
  // 0u, and signals every caller observer.
  imported_semaphores.clear();
  zx::event frame2_observer_a;
  zx::event frame2_observer_b;
  zx::event frame3_observer;
  {
    zx::event fence_a;
    zx::event fence_b;
    ASSERT_EQ(zx::event::create(0, &fence_a), ZX_OK);
    ASSERT_EQ(zx::event::create(0, &fence_b), ZX_OK);
    ASSERT_EQ(fence_a.duplicate(ZX_RIGHT_SAME_RIGHTS, &frame2_observer_a), ZX_OK);
    ASSERT_EQ(fence_b.duplicate(ZX_RIGHT_SAME_RIGHTS, &frame2_observer_b), ZX_OK);
    std::vector<zx::event> fences;
    fences.push_back(std::move(fence_a));
    fences.push_back(std::move(fence_b));
    renderer->Render(render_target, {}, {.release_fences = fences});
  }
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 1u);
  {
    zx::event fence_c;
    ASSERT_EQ(zx::event::create(0, &fence_c), ZX_OK);
    ASSERT_EQ(fence_c.duplicate(ZX_RIGHT_SAME_RIGHTS, &frame3_observer), ZX_OK);
    std::vector<zx::event> fences;
    fences.push_back(std::move(fence_c));
    renderer->Render(render_target, {}, {.release_fences = fences});
  }
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 2u);
  ASSERT_EQ(imported_semaphores.size(), 5u);
  std::unordered_set<VkSemaphore> reused_semaphores;
  for (const auto& entry : imported_semaphores) {
    EXPECT_TRUE(pooled_semaphores.contains(entry.semaphore));
    reused_semaphores.insert(entry.semaphore);
  }
  EXPECT_EQ(reused_semaphores, pooled_semaphores);
  renderer->WaitIdle();
  loop.RunUntilIdle();
  EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 0u);
  EXPECT_EQ(frame2_observer_a.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(frame2_observer_b.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(frame3_observer.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);

  // Teardown: verify `~VkRenderer()` skips `WaitIdle()` when `pending_semaphore_waits_` is empty
  // and calls `WaitIdle()` once before clearing waits when a keepalive wait is still pending.
  auto empty_renderer = std::make_unique<VkRenderer>(escher->GetWeakPtr());
  {
    auto& dispatch_loader =
        const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());
    uint32_t queue_wait_idle_calls = 0;
    uint32_t device_wait_idle_calls = 0;
    ScopedWaitIdleCounterHook wait_idle_hook(dispatch_loader, &queue_wait_idle_calls,
                                             &device_wait_idle_calls);

    EXPECT_EQ(empty_renderer->pending_semaphore_waits_for_testing(), 0u);
    empty_renderer.reset();
    EXPECT_EQ(queue_wait_idle_calls, 0u);
    EXPECT_EQ(device_wait_idle_calls, 0u);

    {
      zx::event caller_fence;
      ASSERT_EQ(zx::event::create(0, &caller_fence), ZX_OK);
      std::vector<zx::event> fences;
      fences.push_back(std::move(caller_fence));
      renderer->Render(render_target, {}, {.release_fences = fences});
    }
    EXPECT_EQ(renderer->pending_semaphore_waits_for_testing(), 1u);
    renderer.reset();
    EXPECT_EQ(queue_wait_idle_calls, is_virtual_gpu ? 1u : 0u);
    EXPECT_EQ(device_wait_idle_calls, 1u);
  }
  escher.reset();
  loop.RunUntilIdle();
}

// This test actually renders a rectangle using the VKRenderer. We create a single rectangle,
// with a half-red, half-green texture, and translate it. The render target is 16x8
// and the rectangle is 4x2. So in the end the result should look like this:
//
// ----------------
// ----------------
// ----------------
// ------RRGG------
// ------RRGG------
// ----------------
// ----------------
// ----------------
//
// It then renders the renderable a second time, this time with modified UVs so that only
// the green portion of the texture covers the rect, resulting in a fully green view despite
// the texture also having red pixels:
//
// ----------------
// ----------------
// ----------------
// ------GGGG------
// ------GGGG------
// ----------------
// ----------------
// ----------------
//
VK_TEST_F(VulkanRendererTest, RenderTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Setup renderable texture collection.
  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 1, 60, 40);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // The texture width and height, also used for unnormalized texture coordinates.
  const uint32_t kTextureWidth = 4;
  const uint32_t kTextureHeight = 2;

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = static_cast<uint32_t>(kTextureWidth),
                   .height = static_cast<uint32_t>(kTextureHeight)},
  };

  auto promise1 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  renderable_texture.image =
      client_collection.ImportImage(renderer.get(), renderable_texture.metadata);

  // Create a renderable where the upper-left hand corner should be at position (6,3) with a
  // width/height of (4,2).
  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RotateFlip::kIdentity());

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(
      client_collection_info, renderable_texture.metadata.vmo_index,
      HostPointerAccessMode::kWriteOnly, [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
        EXPECT_EQ(kBytesPerRGBAPixel,
                  utils::GetBytesPerPixel(client_collection_info.settings().value()));
        const uint32_t pixels_per_row =
            utils::GetPixelsPerRow(client_collection_info.settings().value(), kTextureWidth);

        // The texture only has 8 pixels, so it needs 32 write values for 4 channels. We
        // set the left half of pixels to red and the right half to green.
        const uint8_t kWriteRed[] = {/*red*/ 255U, 0, 0, 255U};
        const uint8_t kWriteGreen[] = {/*green*/ 0, 255U, 0, 255U};
        for (size_t y = 0; y < kTextureHeight; ++y) {
          for (size_t x = 0; x < kTextureWidth; ++x) {
            memcpy(&vmo_host[(y * pixels_per_row + x) * kBytesPerRGBAPixel],
                   x < kTextureWidth / 2 ? kWriteRed : kWriteGreen, kBytesPerRGBAPixel);
          }
        }
      });

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable}, {renderable_texture}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 3), glm::ivec4(255, 0, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 3), glm::ivec4(255, 0, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 3), glm::ivec4(0, 255, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 3), glm::ivec4(0, 255, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 4), glm::ivec4(255, 0, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 4), glm::ivec4(255, 0, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 4), glm::ivec4(0, 255, 0, 255));
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 4), glm::ivec4(0, 255, 0, 255));

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kTextureWidth * kTextureHeight);
                 });

  // Now let's update the src of the renderable so only the green portion of the image maps
  // onto the rect. Take the rightmost column of the image, which is green, to eliminate any linear
  // filtering artifacts.
  auto renderable2 = SrcToDest(types::RectangleF({.x = static_cast<float>(kTextureWidth - 1),
                                                  .y = 0,
                                                  .width = 1,
                                                  .height = static_cast<float>(kTextureHeight)}),
                               types::RectangleF({.x = 6,
                                                  .y = 3,
                                                  .width = static_cast<float>(kTextureWidth),
                                                  .height = static_cast<float>(kTextureHeight)}),
                               types::RotateFlip::kIdentity());

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable2}, {renderable_texture}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        // All of the renderable's pixels should be green.
        for (uint32_t i = 6; i < 6 + kTextureWidth; i++) {
          for (uint32_t j = 3; j < 3 + kTextureHeight; j++) {
            EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, i, j), glm::ivec4(0, 255, 0, 255));
          }
        }

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, kTextureWidth * kTextureHeight);
      });
}

// This test actually renders a rectangle using the VKRenderer. We create a single rectangle,
// with a half-red, half-green texture. The render target is 128x128 and the rectangle is 128x128.
// So in the end the result should look like this:
//
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
// RRRRRRRRGGGGGGGG
//
VK_TEST_F(VulkanRendererTest, FullScreenRenderTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  const uint32_t kWidth = 128;
  const uint32_t kHeight = 128;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, kWidth, kHeight, BufferCollectionUsage::kRenderTarget,
                            renderer.get(), sysmem_allocator, &client_target_info, target_ptr);

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kWidth,
                                 .height = kHeight};
  auto promise1 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));

  // Setup renderable texture collection.
  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 1, kWidth, kHeight);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = static_cast<uint32_t>(kWidth),
                   .height = static_cast<uint32_t>(kHeight)},
  };
  renderable_texture.image =
      client_collection.ImportImage(renderer.get(), renderable_texture.metadata);

  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kWidth),
                                          .height = static_cast<float>(kHeight)}),
                       types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kWidth),
                                          .height = static_cast<float>(kHeight)}),
                       types::RotateFlip::kIdentity());

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(
      client_collection_info, renderable_texture.metadata.vmo_index,
      HostPointerAccessMode::kWriteOnly, [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
        EXPECT_EQ(kBytesPerRGBAPixel,
                  utils::GetBytesPerPixel(client_collection_info.settings().value()));
        const uint32_t pixels_per_row =
            utils::GetPixelsPerRow(client_collection_info.settings().value(), kWidth);

        const uint8_t kWriteRed[] = {/*red*/ 255U, 0, 0, 255U};
        const uint8_t kWriteGreen[] = {/*green*/ 0, 255U, 0, 255U};
        for (size_t y = 0; y < kHeight; ++y) {
          for (size_t x = 0; x < kWidth; ++x) {
            memcpy(&vmo_host[(y * pixels_per_row + x) * kBytesPerRGBAPixel],
                   x < kWidth / 2 ? kWriteRed : kWriteGreen, kBytesPerRGBAPixel);
          }
        }

        // Flush the cache after writing to host VMO.
        EXPECT_EQ(ZX_OK, zx_cache_flush(vmo_host, pixels_per_row * kHeight * kBytesPerRGBAPixel,
                                        ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));
      });

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable}, {renderable_texture}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   EXPECT_EQ(kBytesPerRGBAPixel,
                             utils::GetBytesPerPixel(client_target_info.settings().value()));
                   const uint32_t pixels_per_row =
                       utils::GetPixelsPerRow(client_target_info.settings().value(), kWidth);

                   // Flush the cache before reading back target image.
                   EXPECT_EQ(ZX_OK,
                             zx_cache_flush(vmo_host, pixels_per_row * kHeight * kBytesPerRGBAPixel,
                                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE));

                   const auto kReadRed = glm::ivec4(255, 0, 0, 255);
                   const auto kReadGreen = glm::ivec4(0, 255, 0, 255);
                   int num_other_pixels = 0;
                   // Make sure the pixels are in the right order.
                   for (uint32_t y = 0; y < kHeight; ++y) {
                     for (uint32_t x = 0; x < kWidth; ++x) {
                       const auto pixel = GetPixel(vmo_host, pixels_per_row, x, y);
                       if (pixel != (x < kWidth / 2 ? kReadRed : kReadGreen)) {
                         if (!num_other_pixels) {
                           FX_LOGS(ERROR) << "Unexpected pixel: " << pixel.r << "," << pixel.g
                                          << "," << pixel.b << "," << pixel.a;
                         }
                         ++num_other_pixels;
                       }
                     }
                   }
                   EXPECT_EQ(num_other_pixels, 0);
                 });
}

// This test actually renders a rectangle using the VKRenderer. We create a single rectangle,
// with a half-red, half-green texture, and translate it. The render target is 32x16
// and the rectangle is 6x2. So in the end the result should look like this:
//
// ----------------
// ----------------
// ----------------
// ------RRGG------
// ------RRGG------
// ----------------
// ----------------
// ----------------
//
// It then renders the renderable more times, rotating it 90* clockwise each time. This results in
// the following images:
//
// ----------------
// ----------------
// -------RR-------
// -------RR-------
// -------GG-------
// -------GG-------
// ----------------
// ----------------
//
// ----------------
// ----------------
// ----------------
// ------GGRR------
// ------GGRR------
// ----------------
// ----------------
// ----------------
//
// ----------------
// ----------------
// -------GG-------
// -------GG-------
// -------RR-------
// -------RR-------
// ----------------
// ----------------
//
VK_TEST_F(VulkanRendererTest, RotationRenderTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 1, 60, 40);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 2, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  const uint32_t kTargetWidth = 32;
  const uint32_t kTargetHeight = 16;

  const uint32_t kTargetWidthFlipped = kTargetHeight;
  const uint32_t kTargetHeightFlipped = kTargetWidth;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create another render target with dimensions flipped.
  ImageMetadata render_target_flipped = {.collection_id = target_id,
                                         .identifier = allocation::GenerateUniqueImageId(),
                                         .vmo_index = 1,
                                         .width = kTargetWidthFlipped,
                                         .height = kTargetHeightFlipped};

  // The texture width and height, also used for unnormalized texture coordinates.
  const uint32_t kTextureWidth = 6;
  const uint32_t kTextureHeight = 2;

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = static_cast<uint32_t>(kTextureWidth),
                   .height = static_cast<uint32_t>(kTextureHeight)},
  };

  auto promise1 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));
  auto promise2 =
      renderer->ImportBufferImage(render_target_flipped, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));
  renderable_texture.image =
      client_collection.ImportImage(renderer.get(), renderable_texture.metadata);

  // Create a renderable where the upper-left hand corner should be at position (5,3)
  // with a width/height of (6,2).
  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RectangleF({.x = 5,
                                          .y = 3,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RotateFlip::kIdentity());

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(
      client_collection_info, renderable_texture.metadata.vmo_index,
      HostPointerAccessMode::kWriteOnly, [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
        EXPECT_EQ(kBytesPerRGBAPixel,
                  utils::GetBytesPerPixel(client_collection_info.settings().value()));
        const uint32_t pixels_per_row =
            utils::GetPixelsPerRow(client_collection_info.settings().value(), kTextureWidth);

        // The texture only has 8 pixels, so it needs 32 write values for 4 channels. We
        // set the left half of pixels to red and the right half to green.
        const uint8_t kWriteRed[] = {/*red*/ 255U, 0, 0, 255U};
        const uint8_t kWriteGreen[] = {/*green*/ 0, 255U, 0, 255U};
        for (size_t y = 0; y < kTextureHeight; ++y) {
          for (size_t x = 0; x < kTextureWidth; ++x) {
            memcpy(&vmo_host[(y * pixels_per_row + x) * kBytesPerRGBAPixel],
                   x < kTextureWidth / 2 ? kWriteRed : kWriteGreen, kBytesPerRGBAPixel);
          }
        }
      });

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable}, {renderable_texture}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   const auto red = glm::ivec4(255, 0, 0, 255);
                   const auto green = glm::ivec4(0, 255, 0, 255);

                   // Reds (left)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 4), red);

                   // Greens (right)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 4), green);

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kTextureWidth * kTextureHeight);
                 });

  // Now let's update the renderable so it is rotated 90 deg.
  auto layers_90deg = screen_capture::ScreenCapture::RotateRenderables(
      MakeLayers({renderable}, {renderable_texture}),
      fuchsia_ui_composition::Rotation::kCw90Degrees, kTargetWidthFlipped, kTargetHeightFlipped);
  // Render the renderable to the render target.
  renderer->Render(render_target_flipped, layers_90deg, {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target_flipped.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        // Make sure the pixels are in the right order.
        const auto red = glm::ivec4(255, 0, 0, 255);
        const auto green = glm::ivec4(0, 255, 0, 255);

        // Reds (top)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 5), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 5), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 6), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 6), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 7), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 7), red);

        // Greens (bottom)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 8), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 8), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 9), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 9), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 10), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 10), green);

        // Make sure the remaining pixels are black.

        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, kTextureWidth * kTextureHeight);
      });

  // Now let's update the renderable so it is rotated 180 deg.
  auto layers_180deg = screen_capture::ScreenCapture::RotateRenderables(
      MakeLayers({renderable}, {renderable_texture}),
      fuchsia_ui_composition::Rotation::kCw180Degrees, 16, 8);
  // Render the renderable to the render target.
  renderer->Render(render_target, layers_180deg, {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   const auto red = glm::ivec4(255, 0, 0, 255);
                   const auto green = glm::ivec4(0, 255, 0, 255);

                   // Greens (left)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 4), green);

                   // Reds (right)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 4), red);

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kTextureWidth * kTextureHeight);
                 });

  // Now let's update the renderable so it is rotated 270 deg.
  auto layers_270deg = screen_capture::ScreenCapture::RotateRenderables(
      MakeLayers({renderable}, {renderable_texture}),
      fuchsia_ui_composition::Rotation::kCw270Degrees, kTargetWidthFlipped, kTargetHeightFlipped);
  // Render the renderable to the render target.
  renderer->Render(render_target_flipped, layers_270deg, {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target_flipped.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        // Make sure the pixels are in the right order.
        const auto red = glm::ivec4(255, 0, 0, 255);
        const auto green = glm::ivec4(0, 255, 0, 255);

        // Greens (top)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 21), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 21), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 22), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 22), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 23), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 23), green);

        // Reds (bottom)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 24), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 24), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 25), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 25), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 3, 26), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 4, 26), red);

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, kTextureWidth * kTextureHeight);
      });
}

// This test actually renders a rectangle using the VKRenderer. We create a single rectangle,
// with a half-red, half-green texture (with red first). We translate it and flip the texture on the
// left-right axis. The render target is 32x16 and the rectangle is 6x2. So in the end the result
// should look like this (note that green is now first):
//
// ----------------
// ----------------
// ----------------
// ------GGGRRR----
// ------GGGRRR----
// ----------------
// ----------------
// ----------------
//
// It then renders the renderable more one more time, rotating it 90* clockwise. This results in the
// following image:
//
// ----------------
// ----------------
// -------GG-------
// -------GG-------
// -------GG-------
// -------RR-------
// -------RR-------
// -------RR-------
// ----------------
// ----------------
//
VK_TEST_F(VulkanRendererTest, FlipLeftRightAndRotate90RenderTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto env = escher::test::EscherEnvironment::GetGlobalTestEnvironment();
  auto unique_escher = std::make_unique<escher::Escher>(
      env->GetVulkanDevice(), env->GetFilesystem(), /*gpu_allocator*/ nullptr);
  VkRenderer renderer(unique_escher->GetWeakPtr());
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(&renderer, sysmem_allocator, 1, 60, 40);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 2, 60, 40, BufferCollectionUsage::kRenderTarget, &renderer,
                            sysmem_allocator, &client_target_info, target_ptr);

  const uint32_t kTargetWidth = 32;
  const uint32_t kTargetHeight = 16;

  const uint32_t kTargetWidthFlipped = kTargetHeight;
  const uint32_t kTargetHeightFlipped = kTargetWidth;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create another render target with dimensions flipped.
  ImageMetadata render_target_flipped = {.collection_id = target_id,
                                         .identifier = allocation::GenerateUniqueImageId(),
                                         .vmo_index = 1,
                                         .width = kTargetWidthFlipped,
                                         .height = kTargetHeightFlipped};

  // The texture width and height, also used for unnormalized texture coordinates.
  const uint32_t kTextureWidth = 6;
  const uint32_t kTextureHeight = 2;

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = static_cast<uint32_t>(kTextureWidth),
                   .height = static_cast<uint32_t>(kTextureHeight)},
  };

  auto promise1 = renderer.ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));
  auto promise2 =
      renderer.ImportBufferImage(render_target_flipped, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));
  renderable_texture.image = client_collection.ImportImage(&renderer, renderable_texture.metadata);

  // Create a renderable where the upper-left hand corner should be at position (5,3)
  // with a width/height of (6,2).
  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RectangleF({.x = 5,
                                          .y = 3,
                                          .width = static_cast<float>(kTextureWidth),
                                          .height = static_cast<float>(kTextureHeight)}),
                       types::RotateFlip::From(fuchsia_ui_composition::Orientation::kCcw0Degrees,
                                               fuchsia_ui_composition::ImageFlip::kLeftRight));

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(
      client_collection_info, renderable_texture.metadata.vmo_index,
      HostPointerAccessMode::kWriteOnly, [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
        EXPECT_EQ(kBytesPerRGBAPixel,
                  utils::GetBytesPerPixel(client_collection_info.settings().value()));
        const uint32_t pixels_per_row =
            utils::GetPixelsPerRow(client_collection_info.settings().value(), kTextureWidth);

        // The texture only has 8 pixels, so it needs 32 write values for 4 channels. We
        // set the left half of pixels to red and the right half to green.
        const uint8_t kWriteRed[] = {/*red*/ 255U, 0, 0, 255U};
        const uint8_t kWriteGreen[] = {/*green*/ 0, 255U, 0, 255U};
        for (size_t y = 0; y < kTextureHeight; ++y) {
          for (size_t x = 0; x < kTextureWidth; ++x) {
            memcpy(&vmo_host[(y * pixels_per_row + x) * kBytesPerRGBAPixel],
                   x < kTextureWidth / 2 ? kWriteRed : kWriteGreen, kBytesPerRGBAPixel);
          }
        }
      });

  // Render the renderable to the render target.
  renderer.Render(render_target, MakeLayers({renderable}, {renderable_texture}), {});
  renderer.WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   const auto red = glm::ivec4(255, 0, 0, 255);
                   const auto green = glm::ivec4(0, 255, 0, 255);

                   // Greens (left)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 5, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 6, 4), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 3), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 7, 4), green);

                   // Reds (right)
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 8, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 9, 4), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 3), red);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 10, 4), red);

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kTextureWidth * kTextureHeight);
                 });

  // Now let's update the renderable so it is rotated 90 deg.
  auto layers_90deg = screen_capture::ScreenCapture::RotateRenderables(
      MakeLayers({renderable}, {renderable_texture}),
      fuchsia_ui_composition::Rotation::kCw90Degrees, kTargetWidthFlipped, kTargetHeightFlipped);
  // Render the renderable to the render target.
  renderer.Render(render_target_flipped, layers_90deg, {});
  renderer.WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target_flipped.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        // Make sure the pixels are in the right order.
        const auto red = glm::ivec4(255, 0, 0, 255);
        const auto green = glm::ivec4(0, 255, 0, 255);

        // Greens (top)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 5), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 5), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 6), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 6), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 7), green);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 7), green);

        // Reds (bottom)
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 8), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 8), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 9), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 9), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 11, 10), red);
        EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 12, 10), red);

        // Make sure the remaining pixels are black.

        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, kTextureWidth * kTextureHeight);
      });
}

// This test actually renders a rectangle using the VKRenderer. We create a single rectangle,
// with a half-red, half-green texture (with red on top). We translate it and flip the texture on
// the up-down axis. The render target is 32x16 and the rectangle is 1x2. So in the end the result
// should look like this (note that green is now first):
//
// G---------
// R---------
// ----------
//
// It then renders the renderable more one more time, rotating it 90* clockwise. This results in the
// following image:
//
// --------RG
// ----------
// ----------
//
VK_TEST_F(VulkanRendererTest, FlipUpDownAndRotate90RenderTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto env = escher::test::EscherEnvironment::GetGlobalTestEnvironment();
  auto unique_escher = std::make_unique<escher::Escher>(
      env->GetVulkanDevice(), env->GetFilesystem(), /*gpu_allocator*/ nullptr);
  VkRenderer renderer(unique_escher->GetWeakPtr());
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(&renderer, sysmem_allocator, 1, 60, 40);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 2, 60, 40, BufferCollectionUsage::kRenderTarget, &renderer,
                            sysmem_allocator, &client_target_info, target_ptr);

  const uint32_t kTargetWidth = 32;
  const uint32_t kTargetHeight = 16;

  const uint32_t kTargetWidthFlipped = kTargetHeight;
  const uint32_t kTargetHeightFlipped = kTargetWidth;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create another render target with dimensions flipped.
  ImageMetadata render_target_flipped = {.collection_id = target_id,
                                         .identifier = allocation::GenerateUniqueImageId(),
                                         .vmo_index = 1,
                                         .width = kTargetWidthFlipped,
                                         .height = kTargetHeightFlipped};

  // The texture width and height, also used for unnormalized texture coordinates.
  const float w = 1;
  const float h = 2;

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = static_cast<uint32_t>(w),
                   .height = static_cast<uint32_t>(h)},
  };

  auto promise1 = renderer.ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise1)));
  auto promise2 =
      renderer.ImportBufferImage(render_target_flipped, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise2)));
  renderable_texture.image = client_collection.ImportImage(&renderer, renderable_texture.metadata);

  // Create a renderable where the upper-left hand corner should be at position (0, 0)
  // with a width/height of (2,6).
  const uint32_t kRenderableWidth = 1;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 0, .y = 0, .width = w, .height = h}),
                       types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}),
                       types::RotateFlip::From(fuchsia_ui_composition::Orientation::kCcw0Degrees,
                                               fuchsia_ui_composition::ImageFlip::kUpDown));

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(
      client_collection_info, renderable_texture.metadata.vmo_index,
      HostPointerAccessMode::kWriteOnly, [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
        EXPECT_EQ(4u, utils::GetBytesPerPixel(client_collection_info.settings().value()));
        uint32_t pixels_per_row =
            utils::GetPixelsPerRow(client_collection_info.settings().value(), 1U);

        const uint8_t kNumWrites = static_cast<uint8_t>((pixels_per_row * 4) + 4);

        const uint8_t kWriteRed[] = {/*red*/ 255U, 0, 0, 255U};
        const uint8_t kWriteGreen[] = {/*green*/ 0, 255U, 0, 255U};

        memcpy(vmo_host, kWriteRed, sizeof(kWriteRed));
        memcpy(&vmo_host[pixels_per_row * 4], kWriteGreen, sizeof(kWriteGreen));
      });

  // Render the renderable to the render target.
  renderer.Render(render_target, MakeLayers({renderable}, {renderable_texture}), {});
  renderer.WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   const auto red = glm::ivec4(255, 0, 0, 255);
                   const auto green = glm::ivec4(0, 255, 0, 255);

                   // Green is now on top after the texture is flipped up-down.
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 0, 0), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, 0, 1), red);

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kRenderableWidth * kRenderableHeight);
                 });

  // Now let's update the renderable so it is rotated 90 deg.
  auto layers_90deg = screen_capture::ScreenCapture::RotateRenderables(
      MakeLayers({renderable}, {renderable_texture}),
      fuchsia_ui_composition::Rotation::kCw90Degrees, kTargetWidthFlipped, kTargetHeightFlipped);
  // Render the renderable to the render target.
  renderer.Render(render_target_flipped, layers_90deg, {});
  renderer.WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target_flipped.vmo_index,
                 HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are in the right order.
                   const auto red = glm::ivec4(255, 0, 0, 255);
                   const auto green = glm::ivec4(0, 255, 0, 255);

                   // Green is on the right, as rotation is applied after flip.
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 15, 0), green);
                   EXPECT_EQ(GetPixel(vmo_host, kTargetWidthFlipped, 14, 0), red);

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      kRenderableWidth * kRenderableHeight);
                 });
}

class VulkanRendererColorTest : public VulkanRendererTest {};

// Tests if the VK renderer can handle rendering an image without a provided image
// and only a multiply color (which means that we do not allocate an image for the
// renderable in this test, only the render target).
VK_TEST_F(VulkanRendererColorTest, SolidColorTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  // Create the render_target image metadata.
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  TestLayerInfo renderable_image_data = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {1.f, 0.4f, 0.f, 1.f},
  };

  auto promise = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise)));

  // Create the two renderables.
  const uint32_t kRenderableWidth = 4;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable}, {renderable_image_data}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

                   // Make sure the pixels are in the right order give that we rotated
                   // the rectangle. Values are BGRA.
                   for (uint32_t i = 6; i < 6 + kRenderableWidth; i++) {
                     for (uint32_t j = 3; j < 3 + kRenderableHeight; j++) {
                       auto pixel = GetPixel(linear_vals.data(), kTargetWidth, i, j);
                       // The sRGB conversion function provides slightly different results depending
                       // on the platform.
                       EXPECT_TRUE(pixel == glm::ivec4(255, 101, 0, 255) ||
                                   pixel == glm::ivec4(255, 102, 0, 255));
                     }
                   }

                   // Make sure the remaining pixels are black.
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, 8U);
                 });
}

// Test that colors change properly when we apply a color correction matrix.
VK_TEST_F(VulkanRendererColorTest, ColorCorrectionTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Set the color correction data on the renderer.
  static const fidl::Array<float, 3> preoffsets = {0, 0, 0};
  static const fidl::Array<float, 9> matrix = {0.288299f, 0.052709f,  -0.257912f,
                                               0.711701f, 0.947291f,  0.257912f,
                                               0.000000f, -0.000000f, 1.000000f};
  static const fidl::Array<float, 3> postoffsets = {0, 0, 0};
  renderer->SetColorConversionValues(matrix, preoffsets, postoffsets);

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  // Create the render_target image metadata.
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  TestLayerInfo renderable_image_data = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {1, 0, 0, 1},
  };

  auto promise = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise)));

  // Create the two renderables.
  const uint32_t kRenderableWidth = 4;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));

  // Render the renderable to the render target.
  renderer->Render(render_target, MakeLayers({renderable}, {renderable_image_data}),
                   {.apply_color_conversion = true});
  renderer->WaitIdle();

  // Calculate expected color.
  float values[16] = {matrix[0], matrix[3], matrix[6], 0, matrix[1], matrix[4], matrix[7], 0,
                      matrix[2], matrix[5], matrix[8], 0, 0,         0,         0,         1};
  glm::mat4 glm_matrix = glm::make_mat4(values);
  auto expected_color_float = glm_matrix * glm::vec4(1, 0, 0, 1);

  // Order needs to be RGBA.
  glm::ivec4 expected_color = {
      static_cast<uint8_t>(std::max(expected_color_float.x * 255, 0.f)),
      static_cast<uint8_t>(std::max(expected_color_float.y * 255, 0.f)),
      static_cast<uint8_t>(std::max(expected_color_float.z * 255, 0.f)),
      static_cast<uint8_t>(std::max(expected_color_float.w * 255, 0.f)),
  };

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

        // Make sure the pixels are in the right order give that we rotated
        // the rectangle. Values are RGBA.
        for (uint32_t i = 6; i < 6 + kRenderableWidth; i++) {
          for (uint32_t j = 3; j < 3 + kRenderableHeight; j++) {
            auto pixel = GetPixel(linear_vals.data(), kTargetWidth, i, j);
            for (uint32_t k = 0; k < 4; k++) {
              // Due to different GPU floating point implementations, and other rounding
              // issues with converting between linear and sRGB, the pixel values may be
              // off by 1.
              EXPECT_TRUE(pixel[k] == expected_color[k] || pixel[k] == expected_color[k] - 1);
            }
          }
        }

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, 8U);
      });
}

// Tests if the VK renderer can handle rendering 2 solid color images. Since solid
// color images make use of a shared default 1x1 white texture within the vk renderer,
// this tests to make sure that there aren't any problems that arise from this sharing.
VK_TEST_F(VulkanRendererColorTest, MultipleSolidColorTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  // Create the render_target image metadata.
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create the image meta data for the solid color renderable - red.
  TestLayerInfo renderable_image_data = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {1, 0, 0, 1},
  };

  // Create the image meta data for the other solid color renderable - blue.
  TestLayerInfo renderable_image_data_2 = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {0, 0, 1, 1},
  };

  auto promise = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise)));

  // Create the two renderables.
  const uint32_t kRenderableWidth = 4;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));
  SrcToDest renderable_2(types::RectangleF({.x = 6,
                                            .y = 5,
                                            .width = static_cast<float>(kRenderableWidth),
                                            .height = static_cast<float>(kRenderableHeight)}));

  // Render the renderable to the render target.
  renderer->Render(
      render_target,
      MakeLayers({renderable, renderable_2}, {renderable_image_data, renderable_image_data_2}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

        // Make sure the pixels are in the right order give that we rotated
        // the rectangle.
        for (uint32_t i = 6; i < 6 + kRenderableWidth; i++) {
          for (uint32_t j = 3; j < 3 + kRenderableHeight; j++) {
            EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, i, j), glm::ivec4(255, 0, 0, 255));
          }
        }

        for (uint32_t i = 6; i < 6 + kRenderableWidth; i++) {
          for (uint32_t j = 5; j < 5 + kRenderableHeight; j++) {
            EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, i, j), glm::ivec4(0, 0, 255, 255));
          }
        }

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, 16U);
      });
}

// Tests if the VK renderer can handle rendering a solid color rectangle as well as
// an image-backed rectangle. Make sure that the two rectangles, if given the same
// dimensions, occupy the exact same number of pixels.
VK_TEST_F(VulkanRendererColorTest, MixSolidColorAndImageTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Both renderables should be the same size.
  const uint32_t kRenderableWidth = 93;
  const uint32_t kRenderableHeight = 78;
  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 1, 100, 100);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  const uint32_t kTargetWidth = 200;
  const uint32_t kTargetHeight = 100;
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 200, 100, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create the image meta data for the solid color renderable - green.
  TestLayerInfo renderable_image_data = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {0, 1, 0, 1},
  };

  // Create the image meta data for the image backed renderable - red.
  TestLayerInfo renderable_image_data_2 = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = kRenderableWidth,
                   .height = kRenderableHeight},
  };

  // Have the client write pixel values to the renderable's texture. They should all be red.
  MapHostPointer(client_collection_info, renderable_image_data_2.metadata.vmo_index,
                 HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   std::vector<uint8_t> writeValues(num_bytes);
                   for (uint32_t i = 0; i < num_bytes; i += 4) {
                     writeValues[i] = 255U;
                     writeValues[i + 1] = 0;
                     writeValues[i + 2] = 0;
                     writeValues[i + 3] = 255U;
                   }

                   memcpy(vmo_host, writeValues.data(), writeValues.size());
                 });

  renderable_image_data_2.image =
      client_collection.ImportImage(renderer.get(), renderable_image_data_2.metadata);
  auto promise2 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise2)));

  // Create the two renderables.
  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));
  SrcToDest renderable_2(types::RectangleF({.x = static_cast<float>(kRenderableWidth + 1),
                                            .y = 0,
                                            .width = static_cast<float>(kRenderableWidth),
                                            .height = static_cast<float>(kRenderableHeight)}));

  // Render the renderable to the render target.
  renderer->Render(
      render_target,
      MakeLayers({renderable, renderable_2}, {renderable_image_data, renderable_image_data_2}), {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the two renderables were rendered side by
  // side at the same size.
  MapHostPointer(client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

                   uint32_t num_red = 0, num_green = 0;
                   for (uint32_t i = 0; i < kTargetWidth; i++) {
                     for (uint32_t j = 0; j < kTargetHeight; j++) {
                       auto pixel = GetPixel(linear_vals.data(), kTargetWidth, i, j);
                       if (pixel == glm::ivec4(0, 255, 0, 255)) {
                         num_green++;
                       } else if (pixel == glm::ivec4(255, 0, 0, 255)) {
                         num_red++;
                       }
                     }
                   }

                   EXPECT_EQ(num_green, num_red);
                   EXPECT_EQ(num_green, kRenderableWidth * kRenderableHeight);
                   EXPECT_EQ(num_red, kRenderableWidth * kRenderableHeight);
                   CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight,
                                      2 * (kRenderableWidth * kRenderableHeight));
                 });
}

// Tests transparency. Render two overlapping rectangles, a red opaque one covered slightly by
// a green transparent one with an alpha of 0.5. The result should look like this:
//
// ----------------
// ----------------
// ----------------
// ------RYYYG----
// ------RYYYG----
// ----------------
// ----------------
// ----------------
VK_TEST_F(VulkanRendererColorTest, TransparencyTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 2, 60, 40);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = 1,
                   .height = 1},
  };

  // Create the texture that will go on the transparent renderable.
  TestLayerInfo transparent_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 1,
                   .width = 1,
                   .height = 1},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
  };

  // Import all the images.
  auto promise1 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise1)));
  renderable_texture.image =
      client_collection.ImportImage(renderer.get(), renderable_texture.metadata);
  transparent_texture.image =
      client_collection.ImportImage(renderer.get(), transparent_texture.metadata);

  // Create the two renderables.
  const uint32_t kRenderableWidth = 4;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));
  SrcToDest transparent_renderable(
      types::RectangleF({.x = 7,
                         .y = 3,
                         .width = static_cast<float>(kRenderableWidth),
                         .height = static_cast<float>(kRenderableHeight)}));

  // Have the client write pixel values to the renderable's texture.
  MapHostPointer(client_collection_info, renderable_texture.metadata.vmo_index,
                 HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Create a red opaque pixel.
                   const uint8_t kNumWrites = 4;
                   const uint8_t kWriteValues[] = {/*red*/ 255U, 0, 0, 255U};
                   memcpy(vmo_host, kWriteValues, sizeof(kWriteValues));
                 });

  MapHostPointer(client_collection_info, transparent_texture.metadata.vmo_index,
                 HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Create a green pixel with an alpha of 0.5.
                   const uint8_t kNumWrites = 4;
                   const uint8_t kWriteValues[] = {/*red*/ 0, 255, 0, 128U};
                   memcpy(vmo_host, kWriteValues, sizeof(kWriteValues));
                 });

  // Render the renderable to the render target.
  renderer->Render(
      render_target,
      MakeLayers({renderable, transparent_renderable}, {renderable_texture, transparent_texture}),
      {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

        // Make sure the pixels are in the right order give that we rotated
        // the rectangle.
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 6, 3), glm::ivec4(255, 0, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 6, 4), glm::ivec4(255, 0, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 7, 3), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 7, 4), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 8, 3), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 8, 4), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 9, 3), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 9, 4), glm::ivec4(126, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 10, 3), glm::ivec4(0, 255, 0, 128));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 10, 4), glm::ivec4(0, 255, 0, 128));

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, 10U);
      });
}

// Partial ordering, true if it's true for all components.
bool operator<=(const glm::tvec4<int, glm::packed_highp>& a,
                const glm::tvec4<int, glm::packed_highp>& b) {
  return a.x <= b.x && a.y <= b.y && a.z <= b.z && a.w <= b.w;
}

MATCHER_P2(InRange, low, high, "") { return low <= arg && arg <= high; }

class VulkanRendererParameterizedMultiplyColorTest
    : public VulkanRendererTest,
      public ::testing::WithParamInterface<BlendMode> {};

// Tests the multiply color for images, which can also affect transparency.
// Render two overlapping rectangles, a red opaque one covered slightly by
// a green transparent one with an alpha of 0.5. These values are set not
// on the pixel values of the images which should be all white and opaque
// (1,1,1,1) but instead via the multiply_color value on the ImageMetadata.
// ----------------
// ----------------
// ----------------
// ------RYYYG----
// ------RYYYG----
// ----------------
// ----------------
// ----------------
VK_TEST_P(VulkanRendererParameterizedMultiplyColorTest, MultiplyColorTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  ScopedClientCollection client_collection =
      ScopedClientCollection::Create(renderer.get(), sysmem_allocator, 1, 1, 1);
  auto& client_collection_info = client_collection.collection_info;
  auto collection_id = client_collection.collection_id;

  // Setup the render target collection.
  fuchsia_sysmem2::BufferCollectionInfo client_target_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr;
  auto target_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kRenderTarget, renderer.get(),
                            sysmem_allocator, &client_target_info, target_ptr);

  const BlendMode blend_mode = GetParam();
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;

  // Create the render_target image metadata.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};

  // Create the image meta data for the renderable.
  TestLayerInfo renderable_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = 1,
                   .height = 1},
      .blend_mode = blend_mode,
      .multiply_color = {1, 0, 0, 1},
  };

  // Create the texture that will go on the transparent renderable.
  std::array<float, 4> transparent_color;
  switch (blend_mode.enum_value()) {
    case BlendMode::Enum::kPremultipliedAlpha:
      transparent_color = {0, 0.5, 0, 0.5};
      break;
    case BlendMode::Enum::kStraightAlpha:
      transparent_color = {0, 1, 0, 0.5};
      break;
    default:
      GTEST_FAIL() << "Unsupported blend mode";
      break;
  }
  TestLayerInfo transparent_texture = {
      .metadata = {.collection_id = collection_id,
                   .identifier = allocation::GenerateUniqueImageId(),
                   .vmo_index = 0,
                   .width = 1,
                   .height = 1},
      .blend_mode = blend_mode,
      .multiply_color = transparent_color,
  };

  // Import all the images.
  auto promise1 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise1)));
  renderable_texture.image =
      client_collection.ImportImage(renderer.get(), renderable_texture.metadata);
  transparent_texture.image =
      client_collection.ImportImage(renderer.get(), transparent_texture.metadata);

  // Create the two renderables.
  const uint32_t kRenderableWidth = 4;
  const uint32_t kRenderableHeight = 2;
  SrcToDest renderable(types::RectangleF({.x = 6,
                                          .y = 3,
                                          .width = static_cast<float>(kRenderableWidth),
                                          .height = static_cast<float>(kRenderableHeight)}));
  SrcToDest transparent_renderable(
      types::RectangleF({.x = 7,
                         .y = 3,
                         .width = static_cast<float>(kRenderableWidth),
                         .height = static_cast<float>(kRenderableHeight)}));

  // Have the client write white pixel values to image backing the above two renderables.
  MapHostPointer(client_collection_info, renderable_texture.metadata.vmo_index,
                 HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Create a red opaque pixel.
                   const uint8_t kNumWrites = 4;
                   const uint8_t kWriteValues[] = {/*red*/ 255U, /*green*/ 255U, /*blue*/ 255U,
                                                   /*alpha*/ 255U};
                   memcpy(vmo_host, kWriteValues, sizeof(kWriteValues));
                 });

  // Render the renderable to the render target.
  renderer->Render(
      render_target,
      MakeLayers({renderable, transparent_renderable}, {renderable_texture, transparent_texture}),
      {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target
  // and read its values. This should show that the renderable was rendered to the center
  // of the render target, with its associated texture.
  MapHostPointer(
      client_target_info, render_target.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

        // Different platforms have slightly different sRGB<->linear conversions, so use
        // fuzzy matching. Offset for Intel Gen:
        constexpr uint32_t kLoOfs = -1;
        // Offset for ARM Mali:
        constexpr uint32_t kHiOfs = +1;
        auto kMultiLowVal = glm::ivec4(127 + kLoOfs, 127 + kLoOfs, 0, 255);
        auto kMultiHighVal = glm::ivec4(127 + kHiOfs, 127 + kHiOfs, 0, 255);
        auto kGreenLowVal = glm::ivec4(0, 127 + kLoOfs, 0, 128);
        auto kGreenHighVal = glm::ivec4(0, 127 + kHiOfs, 0, 128);

        // Make sure the pixels are in the right order give that we rotated
        // the rectangle.
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 6, 3), glm::ivec4(255, 0, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), kTargetWidth, 6, 4), glm::ivec4(255, 0, 0, 255));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 7, 3),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 7, 4),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 8, 3),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 8, 4),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 9, 3),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 9, 4),
                    InRange(kMultiLowVal, kMultiHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 10, 3),
                    InRange(kGreenLowVal, kGreenHighVal));
        EXPECT_THAT(GetPixel(linear_vals.data(), kTargetWidth, 10, 4),
                    InRange(kGreenLowVal, kGreenHighVal));

        // Make sure the remaining pixels are black.
        CHECK_BLACK_PIXELS(vmo_host, kTargetWidth, kTargetHeight, 10U);
      });
}

INSTANTIATE_TEST_SUITE_P(BlendModes, VulkanRendererParameterizedMultiplyColorTest,
                         ::testing::Values(BlendMode::kPremultipliedAlpha(),
                                           BlendMode::kStraightAlpha()));

// Probes whether the Vulkan ICD itself accepts `fuchsia.images2/PixelFormat::kYv12` in
// `vkSetBufferCollectionImageConstraintsFUCHSIA`, independent of `VkRenderer`'s format list.
// Tests skip only when the GPU driver lacks `YV12` support (for example, Qualcomm Adreno or
// Lavapipe), so regressions in Scenic's `YV12` constraints fail instead of silently skipping.
static bool DeviceSupportsSysmemYv12(
    const escher::VulkanDeviceQueues& vk_device_queues,
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator) {
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  fidl::Arena arena;
  if (!sysmem_allocator
           ->AllocateSharedCollection(
               fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
                   .token_request(std::move(token_server))
                   .Build())
           .ok()) {
    return false;
  }
  if (!fidl::WireCall(token_client)->Sync().ok()) {
    return false;
  }

  vk::Device vk_device = vk_device_queues.vk_device();
  const auto& vk_loader = vk_device_queues.dispatch_loader();
  vk::BufferCollectionCreateInfoFUCHSIA bc_create_info;
  bc_create_info.collectionToken = token_client.TakeChannel().release();
  auto create_res = vk_device.createBufferCollectionFUCHSIA(bc_create_info, nullptr, vk_loader);
  if (create_res.result != vk::Result::eSuccess) {
    return false;
  }
  vk::BufferCollectionFUCHSIA vk_collection = create_res.value;
  auto destroy_collection = fit::defer(
      [&] { vk_device.destroyBufferCollectionFUCHSIA(vk_collection, nullptr, vk_loader); });

  vk::ImageCreateInfo image_create_info = escher::RectangleCompositor::GetDefaultImageConstraints(
      vk::Format::eG8B8R83Plane420Unorm, escher::RectangleCompositor::kTextureUsageFlags);
  vk::ImageFormatConstraintsInfoFUCHSIA format_info =
      escher::GetDefaultImageFormatConstraintsInfo(image_create_info);
  format_info.setSysmemPixelFormat(fidl::ToUnderlying(fuchsia_images2::PixelFormat::kYv12));
  vk::ImageConstraintsInfoFUCHSIA constraints_info;
  constraints_info.setFormatConstraintsCount(1)
      .setPFormatConstraints(&format_info)
      .setBufferCollectionConstraints(
          vk::BufferCollectionConstraintsInfoFUCHSIA().setMinBufferCount(1u));

  return vk_device.setBufferCollectionImageConstraintsFUCHSIA(vk_collection, constraints_info,
                                                              vk_loader) == vk::Result::eSuccess;
}

static void FillPlanarYuv420Vmo(const fuchsia_sysmem2::BufferCollectionInfo& collection_info,
                                uint32_t vmo_index, uint32_t width, uint32_t height,
                                fuchsia_images2::PixelFormat pixel_format,
                                const std::array<uint8_t, 3>& yuv_values) {
  FX_DCHECK(pixel_format == fuchsia_images2::PixelFormat::kI420 ||
            pixel_format == fuchsia_images2::PixelFormat::kYv12);
  const size_t bytes_per_row = utils::GetBytesPerRow(collection_info.settings().value(), width);
  const size_t uv_bytes_per_row = (bytes_per_row + 1) / 2;
  const size_t uv_height = (height + 1) / 2;
  const size_t plane1_offset = bytes_per_row * height;
  const size_t plane2_offset = plane1_offset + (uv_bytes_per_row * uv_height);
  // `I420` stores Y, U, V; `YV12` stores Y, V, U.
  const uint8_t plane1_val =
      pixel_format == fuchsia_images2::PixelFormat::kYv12 ? yuv_values[2] : yuv_values[1];
  const uint8_t plane2_val =
      pixel_format == fuchsia_images2::PixelFormat::kYv12 ? yuv_values[1] : yuv_values[2];

  MapHostPointer(collection_info, vmo_index, HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t num_bytes) {
                   ASSERT_GE(num_bytes, plane2_offset + (uv_bytes_per_row * uv_height));
                   for (size_t y = 0; y < height; ++y) {
                     std::memset(vmo_host + (y * bytes_per_row), yuv_values[0], width);
                   }
                   for (size_t y = 0; y < uv_height; ++y) {
                     std::memset(vmo_host + plane1_offset + (y * uv_bytes_per_row), plane1_val,
                                 (width + 1) / 2);
                     std::memset(vmo_host + plane2_offset + (y * uv_bytes_per_row), plane2_val,
                                 (width + 1) / 2);
                   }
                 });
}

class VulkanRendererParameterizedYuvTest
    : public VulkanRendererTest,
      public ::testing::WithParamInterface<fuchsia_images2::PixelFormat> {};

// This test actually renders a YUV format texture using the VKRenderer. We create a single
// rectangle, with a fuchsia texture. The render target and the rectangle are 32x32.
VK_TEST_P(VulkanRendererParameterizedYuvTest, YuvTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  // TODO(https://fxbug.dev/321072153)
  SKIP_TEST_IF_ESCHER_USES_DEVICE(SoftwareGpu);

  async::TestLoop loop;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  if (GetParam() == fuchsia_images2::PixelFormat::kYv12 &&
      !DeviceSupportsSysmemYv12(
          *escher::test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanDevice(),
          sysmem_allocator)) {
    GTEST_SKIP() << "Vulkan ICD does not support sysmem YV12.";
  }

  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();

  // Create a pair of tokens for the Image allocation.
  auto image_tokens = SysmemTokens::Create(sysmem_allocator);

  // Register the Image token with the renderer.
  auto image_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto gpu_col =
      renderer->CreateGpuCollection(image_collection_id, std::move(image_tokens.dup_token));
  ASSERT_TRUE(gpu_col.is_ok());

  const uint32_t kTargetWidth = 32;
  const uint32_t kTargetHeight = 32;

  // Set the local constraints for the Image.
  fuchsia_images2::PixelFormat pixel_format = GetParam();
  auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
  auto image_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(image_tokens.local_token),
      /*image_count*/ 1,
      /*width*/ kTargetWidth,
      /*height*/ kTargetHeight, buffer_usage, pixel_format, std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));

  // Wait for buffers allocated so it can populate its information struct with the vmo data.
  fuchsia_sysmem2::BufferCollectionInfo image_collection_info;
  {
    auto wait_result = image_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    image_collection_info = std::move(wait_result->buffer_collection_info().value());
    EXPECT_EQ(image_collection_info.settings()
                  .value()
                  .image_format_constraints()
                  .value()
                  .pixel_format()
                  .value(),
              pixel_format);
  }
  const uint64_t per_buffer_bytes =
      image_collection_info.settings()->buffer_settings()->raw_vmo_size().value();
  ScopedClientCollection client_collection = ScopedClientCollection::CreateFromAllocated(
      image_collection_id, std::move(gpu_col.value()), per_buffer_bytes);

  // Create the image meta data for the Image and import.
  ImageMetadata image_metadata = {.collection_id = image_collection_id,
                                  .identifier = allocation::GenerateUniqueImageId(),
                                  .vmo_index = 0,
                                  .width = kTargetWidth,
                                  .height = kTargetHeight};
  ImportedImage* imported_yuv_image = client_collection.ImportImage(renderer.get(), image_metadata);

  // Create a pair of tokens for the render target allocation.
  auto render_target_tokens = SysmemTokens::Create(sysmem_allocator);

  // Register the render target tokens with the renderer.
  auto render_target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto promise3 = renderer->ImportBufferCollection(
      render_target_collection_id, sysmem_allocator, std::move(render_target_tokens.dup_token),
      BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));

  // Create a client-side handle to the render target's buffer collection and set the client
  // constraints.
  auto render_target_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(render_target_tokens.local_token),
      /*image_count*/ 1,
      /*width*/ kTargetWidth,
      /*height*/ kTargetHeight, buffer_usage, fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));

  // Wait for buffers allocated so it can populate its information struct with the vmo data.
  fuchsia_sysmem2::BufferCollectionInfo render_target_collection_info;
  {
    auto wait_result = render_target_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    render_target_collection_info = std::move(wait_result->buffer_collection_info().value());
  }

  // Create the render_target image metadata and import.
  ImageMetadata render_target_metadata = {.collection_id = render_target_collection_id,
                                          .identifier = allocation::GenerateUniqueImageId(),
                                          .vmo_index = 0,
                                          .width = kTargetWidth,
                                          .height = kTargetHeight};
  auto promise4 =
      renderer->ImportBufferImage(render_target_metadata, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise4)));

  // Create a renderable where the upper-left hand corner should be at position (0,0) with a
  // width/height of (32,32).
  SrcToDest image_renderable(types::RectangleF({.x = 0,
                                                .y = 0,
                                                .width = static_cast<float>(kTargetWidth),
                                                .height = static_cast<float>(kTargetHeight)}));

  const uint32_t num_pixels = kTargetWidth * kTargetHeight;
  const uint8_t kFuchsiaYuvValues[] = {110U, 192U, 192U};
  const uint8_t kFuchsiaRgbaValues[] = {228U, 68U, 246U, 255U};
  // Have the client write pixel values to the renderable Image's texture.
  if (GetParam() == fuchsia_images2::PixelFormat::kI420 ||
      GetParam() == fuchsia_images2::PixelFormat::kYv12) {
    FillPlanarYuv420Vmo(image_collection_info, image_metadata.vmo_index, kTargetWidth,
                        kTargetHeight, GetParam(),
                        {kFuchsiaYuvValues[0], kFuchsiaYuvValues[1], kFuchsiaYuvValues[2]});
  } else {
    FX_DCHECK(GetParam() == fuchsia_images2::PixelFormat::kNv12);
    MapHostPointer(image_collection_info, image_metadata.vmo_index,
                   HostPointerAccessMode::kWriteOnly,
                   [&](uint8_t* vmo_host, uint32_t num_bytes) mutable {
                     for (uint32_t i = 0; i < num_pixels; ++i) {
                       vmo_host[i] = kFuchsiaYuvValues[0];
                     }
                     for (uint32_t i = num_pixels; i < num_pixels + num_pixels / 2; i += 2) {
                       vmo_host[i] = kFuchsiaYuvValues[1];
                       vmo_host[i + 1] = kFuchsiaYuvValues[2];
                     }
                   });
  }

  // Render the renderable to the render target.
  renderer->Render(render_target_metadata,
                   MakeLayers({image_renderable}, {TestLayerInfo{.metadata = image_metadata,
                                                                 .image = imported_yuv_image}}),
                   {});
  renderer->WaitIdle();

  // Get a raw pointer from the client collection's vmo that represents the render target and read
  // its values. This should show that the renderable was rendered with expected BGRA colors.
  MapHostPointer(render_target_collection_info, render_target_metadata.vmo_index,
                 HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   // Make sure the pixels are fuchsia.
                   for (uint32_t y = 0; y < kTargetHeight; y++) {
                     for (uint32_t x = 0; x < kTargetWidth; x++) {
                       EXPECT_EQ(GetPixel(vmo_host, kTargetWidth, x, y),
                                 glm::ivec4(kFuchsiaRgbaValues[0], kFuchsiaRgbaValues[1],
                                            kFuchsiaRgbaValues[2], kFuchsiaRgbaValues[3]));
                     }
                   }
                 });
}

INSTANTIATE_TEST_SUITE_P(YuvPixelFormats, VulkanRendererParameterizedYuvTest,
                         ::testing::Values(fuchsia_images2::PixelFormat::kNv12,
                                           fuchsia_images2::PixelFormat::kI420,
                                           fuchsia_images2::PixelFormat::kYv12));

// Verifies that `I420` (Y, U, V) and `YV12` (Y, V, U) textures rendered together in the same
// prewarmed `VkRenderer` sample their U and V chroma planes without swapping red and blue or
// colliding in `SamplerCache`. `YuvTest` above uses `U == V` (fuchsia), which would pass even
// if chroma planes were swapped.
VK_TEST_F(VulkanRendererTest, YuvI420AndYv12ChromaPlaneOrdering) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  // TODO(https://fxbug.dev/321072153)
  SKIP_TEST_IF_ESCHER_USES_DEVICE(SoftwareGpu);

  async::TestLoop loop;
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  if (!DeviceSupportsSysmemYv12(
          *escher::test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanDevice(),
          sysmem_allocator)) {
    GTEST_SKIP() << "Vulkan ICD does not support sysmem YV12.";
  }

  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();

  constexpr uint32_t kTileWidth = 16;
  constexpr uint32_t kTileHeight = 16;
  constexpr uint32_t kTargetWidth = 32;
  constexpr uint32_t kTargetHeight = 32;
  // Strictly in-range ITU-R BT.709 narrow-range YUV values (`Y` in [16, 235], `U`/`V` in [16, 240],
  // `U != V`) whose raw BT.709 RGB outputs are all non-negative so `flat_main.frag`'s squaring of
  // unclamped YCbCr values on hardware ICDs produces pure blue `(0, 0, 255, 255)` and pure red
  // `(255, 0, 0, 255)`, whereas swapped chroma planes flip red and blue by >220 LSB.
  constexpr std::array<uint8_t, 3> kBlueYuv = {33U, 240U, 118U};
  constexpr std::array<uint8_t, 3> kRedYuv = {64U, 102U, 240U};

  auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();

  struct PlanarCollection {
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> sysmem_collection;
    fuchsia_sysmem2::BufferCollectionInfo info;
    ScopedClientCollection client_collection;
    ImageMetadata blue_metadata;
    ImageMetadata red_metadata;
    ImportedImage* blue_image = nullptr;
    ImportedImage* red_image = nullptr;
  };

  auto allocate_planar = [&](fuchsia_images2::PixelFormat format, PlanarCollection* out) {
    auto tokens = SysmemTokens::Create(sysmem_allocator);
    const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
    auto gpu_col = renderer->CreateGpuCollection(collection_id, std::move(tokens.dup_token));
    ASSERT_TRUE(gpu_col.is_ok());

    auto sysmem_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator, std::move(tokens.local_token), /*image_count=*/2, kTileWidth, kTileHeight,
        buffer_usage, format, std::make_optional(memory_constraints),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    auto wait_result = sysmem_collection->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
    auto info = std::move(wait_result->buffer_collection_info().value());
    EXPECT_EQ(info.settings()->image_format_constraints()->pixel_format().value(), format);

    const uint64_t per_buffer_bytes = info.settings()->buffer_settings()->raw_vmo_size().value();
    ScopedClientCollection client_collection = ScopedClientCollection::CreateFromAllocated(
        collection_id, std::move(gpu_col.value()), per_buffer_bytes);

    FillPlanarYuv420Vmo(info, /*vmo_index=*/0, kTileWidth, kTileHeight, format, kBlueYuv);
    FillPlanarYuv420Vmo(info, /*vmo_index=*/1, kTileWidth, kTileHeight, format, kRedYuv);

    ImageMetadata blue_metadata = {.collection_id = collection_id,
                                   .identifier = allocation::GenerateUniqueImageId(),
                                   .vmo_index = 0,
                                   .width = kTileWidth,
                                   .height = kTileHeight};
    ImageMetadata red_metadata = {.collection_id = collection_id,
                                  .identifier = allocation::GenerateUniqueImageId(),
                                  .vmo_index = 1,
                                  .width = kTileWidth,
                                  .height = kTileHeight};
    ImportedImage* blue_image = client_collection.ImportImage(renderer.get(), blue_metadata);
    ImportedImage* red_image = client_collection.ImportImage(renderer.get(), red_metadata);
    *out = PlanarCollection{
        .sysmem_collection = std::move(sysmem_collection),
        .info = std::move(info),
        .client_collection = std::move(client_collection),
        .blue_metadata = blue_metadata,
        .red_metadata = red_metadata,
        .blue_image = blue_image,
        .red_image = red_image,
    };
  };

  PlanarCollection i420;
  PlanarCollection yv12;
  ASSERT_NO_FATAL_FAILURE(allocate_planar(fuchsia_images2::PixelFormat::kI420, &i420));
  ASSERT_NO_FATAL_FAILURE(allocate_planar(fuchsia_images2::PixelFormat::kYv12, &yv12));

  auto render_target_tokens = SysmemTokens::Create(sysmem_allocator);
  const auto render_target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(render_target_collection_id, sysmem_allocator,
                                             std::move(render_target_tokens.dup_token),
                                             BufferCollectionUsage::kRenderTarget, std::nullopt)));
  auto render_target_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(render_target_tokens.local_token), /*image_count=*/1,
      kTargetWidth, kTargetHeight, buffer_usage, fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  auto rt_wait = render_target_collection->WaitForAllBuffersAllocated();
  ASSERT_TRUE(rt_wait.is_ok());
  auto render_target_info = std::move(rt_wait->buffer_collection_info().value());

  ImageMetadata render_target_metadata = {.collection_id = render_target_collection_id,
                                          .identifier = allocation::GenerateUniqueImageId(),
                                          .vmo_index = 0,
                                          .width = kTargetWidth,
                                          .height = kTargetHeight};
  ASSERT_TRUE(RunPromise(loop, renderer->ImportBufferImage(render_target_metadata,
                                                           BufferCollectionUsage::kRenderTarget)));

  // Quadrants:
  //   top-left:     I420 blue    | top-right:    YV12 red
  //   bottom-left:  YV12 blue    | bottom-right: I420 red
  const types::RectangleF tile_src({.x = 0, .y = 0, .width = kTileWidth, .height = kTileHeight});
  std::vector<SrcToDest> rects = {
      SrcToDest(tile_src, types::RectangleF({.x = 0, .y = 0, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
      SrcToDest(tile_src, types::RectangleF({.x = 16, .y = 0, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
      SrcToDest(tile_src, types::RectangleF({.x = 0, .y = 16, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
      SrcToDest(tile_src, types::RectangleF({.x = 16, .y = 16, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
  };
  std::vector<TestLayerInfo> layer_infos = {
      {.metadata = i420.blue_metadata, .image = i420.blue_image},
      {.metadata = yv12.red_metadata, .image = yv12.red_image},
      {.metadata = yv12.blue_metadata, .image = yv12.blue_image},
      {.metadata = i420.red_metadata, .image = i420.red_image},
  };

  renderer->Render(render_target_metadata, MakeLayers(rects, layer_infos), {});
  renderer->WaitIdle();

  const glm::ivec4 kExpectedBlue(0, 0, 255, 255);
  const glm::ivec4 kExpectedRed(255, 0, 0, 255);
  const uint32_t target_stride =
      utils::GetPixelsPerRow(render_target_info.settings().value(), kTargetWidth);
  MapHostPointer(render_target_info, render_target_metadata.vmo_index,
                 HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   for (uint32_t y = 0; y < kTargetHeight; ++y) {
                     for (uint32_t x = 0; x < kTargetWidth; ++x) {
                       const glm::ivec4 actual = GetPixel(vmo_host, target_stride, x, y);
                       const glm::ivec4 expected = (x < 16) ? kExpectedBlue : kExpectedRed;
                       EXPECT_NEAR(actual.r, expected.r, 1) << "at (" << x << ", " << y << ")";
                       EXPECT_NEAR(actual.g, expected.g, 1) << "at (" << x << ", " << y << ")";
                       EXPECT_NEAR(actual.b, expected.b, 1) << "at (" << x << ", " << y << ")";
                       EXPECT_EQ(actual.a, expected.a) << "at (" << x << ", " << y << ")";
                     }
                   }
                 });
}

// Verifies that `VkRenderer::SetConstraintsAndCreateVulkanBufferCollection()` wires the exact
// `(format, sysmemPixelFormat)` constraints for `kClientImage` (trailing `kYv12`, all earlier `0`),
// `kRenderTarget`, and `kReadback` (omitting `kYv12`, all `0`) regardless of whether the ICD
// supports `YV12`.
VK_TEST_F(VulkanRendererTest, VulkanImageFormatConstraintsSetSysmemPixelFormat) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  auto make_token = [&] {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    EXPECT_TRUE(
        sysmem_allocator
            ->AllocateSharedCollection(
                fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
                    .token_request(std::move(token_server))
                    .Build())
            .ok());
    EXPECT_TRUE(fidl::WireCall(token_client)->Sync().ok());
    return std::move(token_client);
  };

  auto& dispatch_loader =
      const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());
  ScopedSetBufferCollectionImageConstraintsHook hook(dispatch_loader,
                                                     /*or_in_protected_optional=*/false);

  const auto client_col_id = allocation::GenerateUniqueBufferCollectionId();
  auto gpu_col = renderer->CreateGpuCollection(client_col_id, make_token());
  ASSERT_TRUE(gpu_col.is_ok());
  EXPECT_EQ(hook.call_count(), 1u);

  const auto expected_client_formats = SupportedClientImageFormats();
  ASSERT_EQ(hook.last_observed_format_constraints().size(), expected_client_formats.size());
  for (size_t i = 0; i < expected_client_formats.size(); ++i) {
    SCOPED_TRACE(::testing::Message() << "client constraint index=" << i);
    const auto [vk_format, sysmem_pixel_format] = hook.last_observed_format_constraints()[i];
    EXPECT_EQ(vk_format, expected_client_formats[i].vk_format);
    if (i + 1 == expected_client_formats.size()) {
      EXPECT_EQ(vk_format, vk::Format::eG8B8R83Plane420Unorm);
      EXPECT_EQ(sysmem_pixel_format, fidl::ToUnderlying(fuchsia_images2::PixelFormat::kYv12));
    } else {
      EXPECT_EQ(sysmem_pixel_format, 0u);
    }
  }

  const std::vector<std::pair<vk::Format, uint32_t>> kExpectedRgbOnlyConstraints = {
      {vk::Format::eR8G8B8A8Srgb, 0u},
      {vk::Format::eB8G8R8A8Srgb, 0u},
  };

  const auto rt_col_id = allocation::GenerateUniqueBufferCollectionId();
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(rt_col_id, sysmem_allocator, make_token(),
                                             BufferCollectionUsage::kRenderTarget, std::nullopt)));
  EXPECT_EQ(hook.call_count(), 2u);
  EXPECT_EQ(hook.last_observed_format_constraints(), kExpectedRgbOnlyConstraints);

  const auto rb_col_id = allocation::GenerateUniqueBufferCollectionId();
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(rb_col_id, sysmem_allocator, make_token(),
                                             BufferCollectionUsage::kReadback, std::nullopt)));
  EXPECT_EQ(hook.call_count(), 3u);
  EXPECT_EQ(hook.last_observed_format_constraints(), kExpectedRgbOnlyConstraints);
}

// Verifies that `VkRenderer::CreateGpuImage()` and `WrapGpuImage()` pass reported
// `samplerYcbcrConversionComponents` (including explicit `{eB, eG, eR, eA}`) to `SamplerCache`
// for YUV images with zero lazy pipeline creation under `VkRenderer::WarmPipelineCache()`
// (`eLinear`), while ignoring non-identity reported components on non-YUV images.
VK_TEST_F(VulkanRendererTest, YuvSamplerUsesReportedYcbcrComponents) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  // TODO(https://fxbug.dev/321072153)
  SKIP_TEST_IF_ESCHER_USES_DEVICE(SoftwareGpu);

  const auto vk_device =
      escher::test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanDevice();
  if (!vk_device->caps().allow_ycbcr ||
      !escher::impl::IsYuvConversionSupported(vk_device->vk_physical_device(),
                                              vk::Format::eG8B8R83Plane420Unorm)) {
    GTEST_SKIP() << "3-plane 4:2:0 YCbCr conversion not supported on this device.";
  }

  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  constexpr uint32_t kTileWidth = 16;
  constexpr uint32_t kTileHeight = 16;
  constexpr uint32_t kTargetWidth = 32;
  constexpr uint32_t kTargetHeight = 16;

  auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();

  // Allocate and import the render target before installing the properties hook so only the two
  // client image collections are intercepted.
  auto rt_tokens = SysmemTokens::Create(sysmem_allocator);
  const auto rt_collection_id = allocation::GenerateUniqueBufferCollectionId();
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferCollection(rt_collection_id, sysmem_allocator,
                                             std::move(rt_tokens.dup_token),
                                             BufferCollectionUsage::kRenderTarget, std::nullopt)));
  auto rt_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(rt_tokens.local_token), /*image_count=*/1, kTargetWidth,
      kTargetHeight, buffer_usage, fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  auto rt_wait = rt_collection->WaitForAllBuffersAllocated();
  ASSERT_TRUE(rt_wait.is_ok());
  auto rt_info = std::move(rt_wait->buffer_collection_info().value());
  const ImageMetadata rt_metadata = {.collection_id = rt_collection_id,
                                     .identifier = allocation::GenerateUniqueImageId(),
                                     .vmo_index = 0,
                                     .width = kTargetWidth,
                                     .height = kTargetHeight};
  ASSERT_TRUE(RunPromise(
      loop, renderer->ImportBufferImage(rt_metadata, BufferCollectionUsage::kRenderTarget)));

  // Allocate an `I420` collection filled with an asymmetric-chroma BT.709 color whose raw RGB
  // channels are strictly inside `(0.15, 0.96)` both unswapped and swapped:
  //   unswapped (Y=110, U=192, V=96) -> sRGB `(58, 122, 246, 255)`
  //   swapped   (Y=110, U=96, V=192) -> sRGB `(228, 91, 46, 255)`
  constexpr std::array<uint8_t, 3> kAsymmetricYuv = {110U, 192U, 96U};
  auto i420_tokens = SysmemTokens::Create(sysmem_allocator);
  const auto i420_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto i420_gpu_col =
      renderer->CreateGpuCollection(i420_collection_id, std::move(i420_tokens.dup_token));
  ASSERT_TRUE(i420_gpu_col.is_ok());
  auto i420_sysmem_col = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(i420_tokens.local_token), /*image_count=*/1, kTileWidth,
      kTileHeight, buffer_usage, fuchsia_images2::PixelFormat::kI420,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  auto i420_wait = i420_sysmem_col->WaitForAllBuffersAllocated();
  ASSERT_TRUE(i420_wait.is_ok());
  auto i420_info = std::move(i420_wait->buffer_collection_info().value());
  const uint64_t i420_per_buffer_bytes =
      i420_info.settings()->buffer_settings()->raw_vmo_size().value();
  ScopedClientCollection i420_client_col = ScopedClientCollection::CreateFromAllocated(
      i420_collection_id, std::move(i420_gpu_col.value()), i420_per_buffer_bytes);
  FillPlanarYuv420Vmo(i420_info, /*vmo_index=*/0, kTileWidth, kTileHeight,
                      fuchsia_images2::PixelFormat::kI420, kAsymmetricYuv);

  // Allocate an `RGBA` collection filled with solid blue `(0, 0, 255, 255)`.
  constexpr uint8_t kSolidBlueRgba[4] = {0U, 0U, 255U, 255U};
  auto rgba_tokens = SysmemTokens::Create(sysmem_allocator);
  const auto rgba_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto rgba_gpu_col =
      renderer->CreateGpuCollection(rgba_collection_id, std::move(rgba_tokens.dup_token));
  ASSERT_TRUE(rgba_gpu_col.is_ok());
  auto rgba_sysmem_col = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(rgba_tokens.local_token), /*image_count=*/1, kTileWidth,
      kTileHeight, buffer_usage, fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  auto rgba_wait = rgba_sysmem_col->WaitForAllBuffersAllocated();
  ASSERT_TRUE(rgba_wait.is_ok());
  auto rgba_info = std::move(rgba_wait->buffer_collection_info().value());
  const uint64_t rgba_per_buffer_bytes =
      rgba_info.settings()->buffer_settings()->raw_vmo_size().value();
  ScopedClientCollection rgba_client_col = ScopedClientCollection::CreateFromAllocated(
      rgba_collection_id, std::move(rgba_gpu_col.value()), rgba_per_buffer_bytes);
  MapHostPointer(rgba_info, /*vmo_index=*/0, HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t /*num_bytes*/) {
                   const uint32_t pixels_per_row =
                       utils::GetPixelsPerRow(rgba_info.settings().value(), kTileWidth);
                   for (uint32_t y = 0; y < kTileHeight; ++y) {
                     for (uint32_t x = 0; x < kTileWidth; ++x) {
                       std::memcpy(
                           &vmo_host[((size_t{y} * pixels_per_row) + x) * kBytesPerRGBAPixel],
                           kSolidBlueRgba, kBytesPerRGBAPixel);
                     }
                   }
                 });

  const ImageMetadata i420_metadata = {.collection_id = i420_collection_id,
                                       .identifier = allocation::GenerateUniqueImageId(),
                                       .vmo_index = 0,
                                       .width = kTileWidth,
                                       .height = kTileHeight};
  const ImageMetadata rgba_metadata = {.collection_id = rgba_collection_id,
                                       .identifier = allocation::GenerateUniqueImageId(),
                                       .vmo_index = 0,
                                       .width = kTileWidth,
                                       .height = kTileHeight};

  // Inject `{eB, eG, eR, eA}` into `vkGetBufferCollectionPropertiesFUCHSIA` while importing both
  // client images so `VkRenderer::CreateGpuImage()` observes it on both YUV and RGBA paths.
  ImportedImage* i420_image = nullptr;
  ImportedImage* rgba_image = nullptr;
  {
    auto& dispatch_loader =
        const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());
    const VkComponentMapping kInjectedYv12Swizzle = {
        .r = VK_COMPONENT_SWIZZLE_B,
        .g = VK_COMPONENT_SWIZZLE_G,
        .b = VK_COMPONENT_SWIZZLE_R,
        .a = VK_COMPONENT_SWIZZLE_A,
    };
    ScopedGetBufferCollectionPropertiesHook hook(dispatch_loader, kInjectedYv12Swizzle);
    i420_image = i420_client_col.ImportImage(renderer.get(), i420_metadata);
    rgba_image = rgba_client_col.ImportImage(renderer.get(), rgba_metadata);
    EXPECT_EQ(hook.call_count(), 2u);
  }

  // Left half: `I420` with injected `{eB, eG, eR, eA}` -> swapped red-ish `(228, 91, 46, 255)`.
  // Right half: `RGBA` ignoring the injected swizzle -> solid blue `(0, 0, 255, 255)`.
  const types::RectangleF tile_src({.x = 0, .y = 0, .width = kTileWidth, .height = kTileHeight});
  std::vector<SrcToDest> rects = {
      SrcToDest(tile_src, types::RectangleF({.x = 0, .y = 0, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
      SrcToDest(tile_src, types::RectangleF({.x = 16, .y = 0, .width = 16, .height = 16}),
                types::RotateFlip::kIdentity()),
  };
  std::vector<TestLayerInfo> layer_infos = {
      {.metadata = i420_metadata, .image = i420_image},
      {.metadata = rgba_metadata, .image = rgba_image},
  };

  renderer->Render(rt_metadata, MakeLayers(rects, layer_infos), {});
  renderer->WaitIdle();

  const glm::ivec4 kExpectedSwappedYuv(228, 91, 46, 255);
  const glm::ivec4 kExpectedRgbaBlue(0, 0, 255, 255);
  const uint32_t target_stride = utils::GetPixelsPerRow(rt_info.settings().value(), kTargetWidth);
  MapHostPointer(
      rt_info, rt_metadata.vmo_index, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t /*num_bytes*/) {
        for (uint32_t y = 0; y < kTargetHeight; ++y) {
          for (uint32_t x = 0; x < kTargetWidth; ++x) {
            const glm::ivec4 actual = GetPixel(vmo_host, target_stride, x, y);
            if (x < kTileWidth) {
              EXPECT_NEAR(actual.r, kExpectedSwappedYuv.r, 3) << "at (" << x << ", " << y << ")";
              EXPECT_NEAR(actual.g, kExpectedSwappedYuv.g, 3) << "at (" << x << ", " << y << ")";
              EXPECT_NEAR(actual.b, kExpectedSwappedYuv.b, 3) << "at (" << x << ", " << y << ")";
              EXPECT_EQ(actual.a, kExpectedSwappedYuv.a) << "at (" << x << ", " << y << ")";
            } else {
              EXPECT_EQ(actual, kExpectedRgbaBlue) << "at (" << x << ", " << y << ")";
            }
          }
        }
      });
}

// Verifies that `SupportedClientImageFormats()` preserves preference order by placing `YV12` after
// `I420` and `NV12`, and that `SupportedClientYuvImageFormats()` equals the exact YUV subset of
// `SupportedClientImageFormats()` (covering `I420`, `NV12`, and `YV12`).
TEST(ImageFormatsTest, Yv12FollowsI420AndNv12) {
  const auto all_formats = SupportedClientImageFormats();
  const auto yuv_formats = SupportedClientYuvImageFormats();

  auto find_index = [&](vk::Format vk_format, fuchsia_images2::PixelFormat sysmem_format) {
    for (size_t i = 0; i < all_formats.size(); ++i) {
      if (all_formats[i].vk_format == vk_format &&
          all_formats[i].sysmem_pixel_format == sysmem_format) {
        return i;
      }
    }
    return all_formats.size();
  };

  const size_t i420_idx =
      find_index(vk::Format::eG8B8R83Plane420Unorm, fuchsia_images2::PixelFormat::kInvalid);
  const size_t nv12_idx =
      find_index(vk::Format::eG8B8R82Plane420Unorm, fuchsia_images2::PixelFormat::kInvalid);
  const size_t yv12_idx =
      find_index(vk::Format::eG8B8R83Plane420Unorm, fuchsia_images2::PixelFormat::kYv12);

  ASSERT_LT(i420_idx, all_formats.size());
  ASSERT_LT(nv12_idx, all_formats.size());
  ASSERT_LT(yv12_idx, all_formats.size());
  EXPECT_LT(i420_idx, yv12_idx);
  EXPECT_LT(nv12_idx, yv12_idx);

  std::vector<VulkanSysmemFormat> expected_yuv_formats;
  for (const auto& fmt : all_formats) {
    if (escher::image_utils::IsYuvFormat(fmt.vk_format)) {
      expected_yuv_formats.push_back(fmt);
    }
  }
  ASSERT_EQ(yuv_formats.size(), expected_yuv_formats.size());
  ASSERT_EQ(yuv_formats.size(), 3u);
  for (size_t i = 0; i < expected_yuv_formats.size(); ++i) {
    SCOPED_TRACE(::testing::Message()
                 << "index=" << i << " vk_format="
                 << vk::to_string(expected_yuv_formats[i].vk_format) << " sysmem_pixel_format="
                 << fidl::ToUnderlying(expected_yuv_formats[i].sysmem_pixel_format));
    EXPECT_EQ(yuv_formats[i].vk_format, expected_yuv_formats[i].vk_format);
    EXPECT_EQ(yuv_formats[i].sysmem_pixel_format, expected_yuv_formats[i].sysmem_pixel_format);
  }
  EXPECT_EQ(yuv_formats[0].vk_format, vk::Format::eG8B8R83Plane420Unorm);
  EXPECT_EQ(yuv_formats[0].sysmem_pixel_format, fuchsia_images2::PixelFormat::kInvalid);
  EXPECT_EQ(yuv_formats[1].vk_format, vk::Format::eG8B8R82Plane420Unorm);
  EXPECT_EQ(yuv_formats[1].sysmem_pixel_format, fuchsia_images2::PixelFormat::kInvalid);
  EXPECT_EQ(yuv_formats[2].vk_format, vk::Format::eG8B8R83Plane420Unorm);
  EXPECT_EQ(yuv_formats[2].sysmem_pixel_format, fuchsia_images2::PixelFormat::kYv12);
}

// Verifies that `ImmutableSamplersForShaderWarmup()` prewarms both identity (`I420`) and
// `r`/`b`-swapped (`YV12`) immutable samplers for `kRec709` and `kRec601Ntsc`, and that querying
// explicit-identity-channel `YV12` swizzles hits the prewarmed cache entries without growing it.
VK_TEST_F(VulkanRendererTest, ImmutableSamplersForShaderWarmupIncludesYv12) {
  auto env = escher::test::EscherEnvironment::GetGlobalTestEnvironment();
  auto escher = std::make_unique<escher::Escher>(env->GetVulkanDevice(), env->GetFilesystem(),
                                                 /*gpu_allocator=*/nullptr);
  if (!escher->allow_ycbcr() ||
      !escher::impl::IsYuvConversionSupported(escher->vk_physical_device(),
                                              vk::Format::eG8B8R83Plane420Unorm)) {
    GTEST_SKIP() << "3-plane 4:2:0 YCbCr conversion not supported on this device.";
  }

  const auto samplers =
      utils::ImmutableSamplersForShaderWarmup(escher->GetWeakPtr(), vk::Filter::eNearest);
  const size_t warmed_cache_size = escher->sampler_cache()->size();

  const vk::ComponentMapping kYv12ExplicitGA{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eG,
                                             vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eA};
  constexpr std::array<std::pair<escher::ColorSpace, const char*>, 2> kWarmupColorSpaces = {{
      {escher::ColorSpace::kRec709, "kRec709"},
      {escher::ColorSpace::kRec601Ntsc, "kRec601Ntsc"},
  }};
  for (const auto& [color_space, color_space_name] : kWarmupColorSpaces) {
    SCOPED_TRACE(color_space_name);
    auto i420_sampler = escher->sampler_cache()->ObtainYuvSampler(
        vk::Format::eG8B8R83Plane420Unorm, vk::Filter::eNearest, color_space);
    auto yv12_sampler = escher->sampler_cache()->ObtainYuvSampler(
        vk::Format::eG8B8R83Plane420Unorm, vk::Filter::eNearest, color_space, kYv12ExplicitGA);
    EXPECT_NE(i420_sampler, yv12_sampler);
    EXPECT_NE(std::ranges::find(samplers, i420_sampler), samplers.end());
    EXPECT_NE(std::ranges::find(samplers, yv12_sampler), samplers.end());
  }
  EXPECT_EQ(escher->sampler_cache()->size(), warmed_cache_size);
}

// This test actually renders a protected memory backed image using the VKRenderer.
VK_TEST_F(VulkanRendererTest, ProtectedMemoryTest) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);

  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer(/*use_protected_memory=*/true);
  if (!escher) {
    FX_LOGS(WARNING) << "Protected memory not supported. Test skipped.";
    GTEST_SKIP();
  }
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Create a pair of tokens for the Image allocation.
  auto image_tokens = SysmemTokens::Create(sysmem_allocator);

  // Register the Image token with the renderer.
  auto image_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto gpu_col =
      renderer->CreateGpuCollection(image_collection_id, std::move(image_tokens.dup_token));
  ASSERT_TRUE(gpu_col.is_ok());

  const uint32_t kTargetWidth = 32;
  const uint32_t kTargetHeight = 32;

  // Set the local constraints for the Image.
  fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kB8G8R8A8;
  const fuchsia_sysmem2::BufferMemoryConstraints memory_constraints = [] {
    fuchsia_sysmem2::BufferMemoryConstraints memory_constraints;
    memory_constraints.secure_required(true);
    memory_constraints.cpu_domain_supported(false);
    memory_constraints.ram_domain_supported(false);
    memory_constraints.inaccessible_domain_supported(true);
    return memory_constraints;
  }();
  const fuchsia_sysmem2::BufferUsage buffer_usage = [] {
    fuchsia_sysmem2::BufferUsage usage;
    usage.vulkan(fuchsia_sysmem2::kVulkanImageUsageTransferSrc);
    return usage;
  }();
  auto image_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(image_tokens.local_token),
      /*image_count*/ 1,
      /*width*/ kTargetWidth,
      /*height*/ kTargetHeight, buffer_usage, pixel_format, std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));

  // Wait for buffers allocated so it can populate its information struct with the vmo data.
  fuchsia_sysmem2::BufferCollectionInfo image_collection_info;
  {
    auto wait_result = image_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    image_collection_info = std::move(wait_result->buffer_collection_info().value());
    EXPECT_EQ(image_collection_info.settings()
                  .value()
                  .image_format_constraints()
                  .value()
                  .pixel_format()
                  .value(),
              pixel_format);
    EXPECT_TRUE(
        image_collection_info.settings().value().buffer_settings().value().is_secure().value());
  }
  const uint64_t per_buffer_bytes =
      image_collection_info.settings()->buffer_settings()->raw_vmo_size().value();
  ScopedClientCollection client_collection = ScopedClientCollection::CreateFromAllocated(
      image_collection_id, std::move(gpu_col.value()), per_buffer_bytes);

  // Create the image meta data for the Image and import.
  ImageMetadata image_metadata = {.collection_id = image_collection_id,
                                  .identifier = allocation::GenerateUniqueImageId(),
                                  .vmo_index = 0,
                                  .width = kTargetWidth,
                                  .height = kTargetHeight};
  ImportedImage* imported_protected_image =
      client_collection.ImportImage(renderer.get(), image_metadata);

  // Create a pair of tokens for the render target allocation.
  auto render_target_tokens = SysmemTokens::Create(sysmem_allocator);

  // Register the render target tokens with the renderer.
  auto render_target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto promise3 = renderer->ImportBufferCollection(
      render_target_collection_id, sysmem_allocator, std::move(render_target_tokens.dup_token),
      BufferCollectionUsage::kRenderTarget, std::nullopt);
  EXPECT_TRUE(RunPromise(loop, std::move(promise3)));

  // Create a client-side handle to the render target's buffer collection and set the client
  // constraints.
  auto render_target_collection = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(render_target_tokens.local_token),
      /*image_count*/ 1,
      /*width*/ kTargetWidth,
      /*height*/ kTargetHeight, buffer_usage, fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(memory_constraints),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));

  // Wait for buffers allocated so it can populate its information struct with the vmo data.
  fuchsia_sysmem2::BufferCollectionInfo render_target_collection_info;
  {
    auto wait_result = render_target_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    render_target_collection_info = std::move(wait_result->buffer_collection_info().value());
    EXPECT_TRUE(render_target_collection_info.settings()
                    .value()
                    .buffer_settings()
                    .value()
                    .is_secure()
                    .value());
  }

  // Create the render_target image metadata and import.
  ImageMetadata render_target_metadata = {.collection_id = render_target_collection_id,
                                          .identifier = allocation::GenerateUniqueImageId(),
                                          .vmo_index = 0,
                                          .width = kTargetWidth,
                                          .height = kTargetHeight};
  auto promise4 =
      renderer->ImportBufferImage(render_target_metadata, BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(loop, std::move(promise4)));

  // Create a renderable where the upper-left hand corner should be at position (0,0) with a
  // width/height of (32,32).
  SrcToDest image_renderable(types::RectangleF({.x = 0,
                                                .y = 0,
                                                .width = static_cast<float>(kTargetWidth),
                                                .height = static_cast<float>(kTargetHeight)}));
  // Render the renderable to the render target.
  renderer->Render(
      render_target_metadata,
      MakeLayers({image_renderable},
                 {TestLayerInfo{.metadata = image_metadata, .image = imported_protected_image}}),
      {});
  renderer->WaitIdle();

  // Note that we cannot read pixel values from either buffer because protected memory does not
  // allow that.
}

// Tests VkRenderer's readback path. This test is enabled on virtual gpu.
VK_TEST_F(VulkanRendererTest, ReadbackTest) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Setup the render target collection.
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;
  allocation::GlobalBufferCollectionId target_id = allocation::GenerateUniqueBufferCollectionId();
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);
  auto promise1 = renderer->ImportBufferCollection(
      target_id, sysmem_allocator, std::move(dup_token), BufferCollectionUsage::kRenderTarget,
      std::optional<fuchsia_math::SizeU>({kTargetWidth, kTargetHeight}));
  ASSERT_TRUE(RunPromise(loop, std::move(promise1)));
  auto [target_client_end, target_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(local_token))
          .buffer_collection_request(std::move(target_server_end))
          .Build());
  ASSERT_TRUE(result.ok());
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr(std::move(target_client_end));

  auto set_constraints_result =
      target_ptr->SetConstraints(fuchsia_sysmem2::BufferCollectionSetConstraintsRequest{});
  ASSERT_TRUE(set_constraints_result.is_ok());
  {
    auto wait_result = target_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
  }
  auto release_result = target_ptr->Release();
  EXPECT_TRUE(release_result.is_ok());

  // Setup the readback collection.
  fuchsia_sysmem2::BufferCollectionInfo readback_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> readback_ptr;
  auto readback_id =
      SetupBufferCollection(loop, 1, 60, 40, BufferCollectionUsage::kReadback, renderer.get(),
                            sysmem_allocator, &readback_info, readback_ptr, target_id);
  EXPECT_EQ(target_id, readback_id);

  // Create the render_target image metadata and import.
  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};
  auto promise2 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise2)));
  auto promise3 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kReadback);
  ASSERT_TRUE(RunPromise(loop, std::move(promise3)));

  // Create the image metadata for the solid color renderable.
  const auto blend_mode = BlendMode::kPremultipliedAlpha();
  const std::array<float, 4> multiply_color = {1.f, 0.4f, 0.f, 1.f};
  SrcToDest renderable(types::RectangleF({.x = 0,
                                          .y = 0,
                                          .width = static_cast<float>(kTargetWidth),
                                          .height = static_cast<float>(kTargetHeight)}));

  // Render the renderable to the render target.
  ResolvedLayer layer = {
      .geometry = renderable,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.4f, 0.f, 1.f}},
  };
  renderer->Render(render_target, std::span<const ResolvedLayer>(&layer, 1), {});
  renderer->WaitIdle();

  // Get a raw pointer from the readback collection's vmo that represents the copied render target
  // and read its values.
  MapHostPointer(readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);

                   // Make sure the pixels are in the right order give that we rotated
                   // the rectangle. Values are BGRA.
                   for (uint32_t i = 0; i < kTargetWidth; i++) {
                     for (uint32_t j = 0; j < kTargetHeight; j++) {
                       auto pixel = GetPixel(linear_vals.data(), kTargetWidth, i, j);
                       // The sRGB conversion function provides slightly different results depending
                       // on the platform.
                       EXPECT_TRUE(pixel == glm::ivec4(255, 101, 0, 255) ||
                                   pixel == glm::ivec4(255, 102, 0, 255));
                     }
                   }
                 });
}

VK_TEST_F(VulkanRendererTest, PartialDamagePreservesOutsidePixels) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  PartialDamageTestTarget target;
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target));
  const uint32_t tile_w = target.tile_w;
  const uint32_t tile_h = target.tile_h;

  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target.target_width),
                         .height = static_cast<float>(target.target_height)}));

  // Frame 1: full-frame solid red.
  ResolvedLayer red_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1), {});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eUndefined);
  renderer->WaitIdle();

  // Frame 2: full-screen green layer, but damage restricted to the top-left tile.
  ResolvedLayer green_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 1.f, 0.f, 1.f}},
  };
  const std::array<types::Rectangle, 1> damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.damage_rects = damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eGeneral);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        // Inside damage rect: updated to green.
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        // Far outside damage rect: preserved as red from frame 1.
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(255, 0, 0, 255));
      });

  // Frame 3: disjoint rects - top-left has no layer (must clear to black), bottom-right has blue,
  // untouched outside probe `(2 * tile_w, 2 * tile_h)` must remain red from frame 1.
  ResolvedLayer blue_corner = {
      .geometry = SrcToDest(types::RectangleF({.x = static_cast<float>(3 * tile_w),
                                               .y = static_cast<float>(3 * tile_h),
                                               .width = static_cast<float>(tile_w),
                                               .height = static_cast<float>(tile_h)})),
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 0.f, 1.f, 1.f}},
  };
  const std::array<types::Rectangle, 2> disjoint_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
      types::Rectangle({.x = static_cast<int32_t>(3 * tile_w),
                        .y = static_cast<int32_t>(3 * tile_h),
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&blue_corner, 1),
                   {.damage_rects = disjoint_damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eGeneral);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 0, 0, 0));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(0, 0, 255, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
      });

  // Frame 4: initialize color conversion full-frame with R<->G swap on `green_layer`, turning the
  // entire target solid red `(255, 0, 0, 255)` (distinct from Frame 3's top-left and bottom-right).
  renderer->SetColorConversionValues(/*coefficients=*/{0, 1, 0, 1, 0, 0, 0, 0, 1},
                                     /*preoffsets=*/{0, 0, 0},
                                     /*postoffsets=*/{0, 0, 0});
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.apply_color_conversion = true});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eUndefined);
  renderer->WaitIdle();

  // Frame 5: dual-pass color conversion partial update across both disjoint rects (R<->G swap).
  // Drawing red produces green in both damaged rects while preserving outside red.
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = true, .damage_rects = disjoint_damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eGeneral);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
      });
}

VK_TEST_F(VulkanRendererTest, PartialDamageExceedingThresholdFallsBackToFullFrame) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  PartialDamageTestTarget target;
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target));
  const uint32_t tile_w = target.tile_w;
  const uint32_t tile_h = target.tile_h;
  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target.target_width),
                         .height = static_cast<float>(target.target_height)}));

  // Frame 1: full-screen red to initialize the target.
  ResolvedLayer red_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1), {});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eUndefined);
  renderer->WaitIdle();

  // Frame 2: damage covers 75% (> 70% threshold), forcing a full-frame render.
  ResolvedLayer green_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 1.f, 0.f, 1.f}},
  };
  const std::array<types::Rectangle, 1> large_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(4 * tile_w),
                        .height = static_cast<int32_t>(3 * tile_h)}),
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.damage_rects = large_damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eUndefined);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 2 * tile_w,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
      });
}

VK_TEST_F(VulkanRendererTest, PartialDamageUninitializedTargetFallsBackToFullFrame) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  PartialDamageTestTarget target;
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target));
  const uint32_t tile_w = target.tile_w;
  const uint32_t tile_h = target.tile_h;
  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target.target_width),
                         .height = static_cast<float>(target.target_height)}));
  const std::array<types::Rectangle, 1> small_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };

  // Frame 1: first render on an uninitialized target must ignore `damage_rects` and render full
  // frame so outside pixels are valid on subsequent partial updates.
  ResolvedLayer red_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.damage_rects = small_damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eUndefined);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(255, 0, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(255, 0, 0, 255));
      });

  // Frame 2: target is now initialized, so partial damage preserves outside pixels.
  ResolvedLayer green_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 1.f, 0.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.damage_rects = small_damage});
  EXPECT_EQ(renderer->last_acquire_old_layout_for_testing(), vk::ImageLayout::eGeneral);
  renderer->WaitIdle();

  MapHostPointer(
      target.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
      });
}

VK_TEST_F(VulkanRendererTest, PartialDamageDisabledWithDisplayFrameNumber) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  PartialDamageTestTarget target;
  // `VkRenderer::Render()` blits the debug frame counter at `x_offset = (width - 28)/2 + 100`,
  // which requires `width >= 228` so the blit stays within the render target bounds.
  ASSERT_NO_FATAL_FAILURE(SetupPartialDamageTestTarget(
      loop, escher.get(), renderer.get(), sysmem_allocator, &target, /*min_tile_size=*/64u));
  const uint32_t tile_w = target.tile_w;
  const uint32_t tile_h = target.tile_h;
  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target.target_width),
                         .height = static_cast<float>(target.target_height)}));

  // Frame 1: full-screen red to initialize the target.
  ResolvedLayer red_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1), {});
  renderer->WaitIdle();

  // Frame 2: `display_frame_number` disables partial rendering so the full target updates to green.
  ResolvedLayer green_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 1.f, 0.f, 1.f}},
  };
  const std::array<types::Rectangle, 1> small_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.display_frame_number = 1, .damage_rects = small_damage});
  renderer->WaitIdle();

  const uint32_t x_offset = (target.target_width - 28) / 2 + 100;
  MapHostPointer(target.readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   // Probe outside both `small_damage` and the debug font blit band (y = 40..68).
                   EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px,
                                      3 * tile_w + tile_w / 2, 3 * tile_h + tile_h / 2),
                             glm::ivec4(0, 255, 0, 255));
                   // Verify the debug frame-counter overlay actually blitted pixels outside
                   // `small_damage`.
                   bool found_overlay_pixel = false;
                   for (uint32_t y = 40; y < 68; ++y) {
                     for (uint32_t x = x_offset; x < x_offset + 28; ++x) {
                       if (GetPixel(linear_vals.data(), target.readback_stride_px, x, y) !=
                           glm::ivec4(0, 255, 0, 255)) {
                         found_overlay_pixel = true;
                       }
                     }
                   }
                   EXPECT_TRUE(found_overlay_pixel);
                 });

  // Frame 3: omitting `display_frame_number` with `small_damage` must still run a full-frame render
  // to clear the debug overlay digits blitted outside `small_damage` in Frame 2.
  ResolvedLayer blue_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 0.f, 1.f, 1.f}},
  };
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&blue_layer, 1),
                   {.damage_rects = small_damage});
  renderer->WaitIdle();

  MapHostPointer(target.readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px,
                                      3 * tile_w + tile_w / 2, 3 * tile_h + tile_h / 2),
                             glm::ivec4(0, 0, 255, 255));
                   for (uint32_t y = 40; y < 68; ++y) {
                     for (uint32_t x = x_offset; x < x_offset + 28; ++x) {
                       ASSERT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px, x, y),
                                 glm::ivec4(0, 0, 255, 255))
                           << "at (" << x << ", " << y << ")";
                     }
                   }
                 });
}

VK_TEST_F(VulkanRendererTest, PartialDamageInvalidatedOnColorConversionChange) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  PartialDamageTestTarget target;
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target));
  const uint32_t tile_w = target.tile_w;
  const uint32_t tile_h = target.tile_h;
  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target.target_width),
                         .height = static_cast<float>(target.target_height)}));
  const ResolvedLayer red_layer = {
      .geometry = full_rect,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kReplace(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };
  const std::array<types::Rectangle, 1> small_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };

  // Frame 1: full-frame solid red without color conversion.
  renderer->SetColorConversionValues(/*coefficients=*/{0, 1, 0, 1, 0, 0, 0, 0, 1},
                                     /*preoffsets=*/{0, 0, 0},
                                     /*postoffsets=*/{0, 0, 0});
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = false});
  renderer->WaitIdle();

  // Frame 2: enabling `apply_color_conversion` with `small_damage` must invalidate the target and
  // update the outside probe to green (R<->G swap).
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = true, .damage_rects = small_damage});
  renderer->WaitIdle();

  MapHostPointer(target.readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px,
                                      3 * tile_w + tile_w / 2, 3 * tile_h + tile_h / 2),
                             glm::ivec4(0, 255, 0, 255));
                 });

  // Frame 3: updating color conversion values with `small_damage` must invalidate the target and
  // update the outside probe to blue (R<->B swap).
  renderer->SetColorConversionValues(/*coefficients=*/{0, 0, 1, 0, 1, 0, 1, 0, 0},
                                     /*preoffsets=*/{0, 0, 0},
                                     /*postoffsets=*/{0, 0, 0});
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = true, .damage_rects = small_damage});
  renderer->WaitIdle();

  MapHostPointer(target.readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px,
                                      3 * tile_w + tile_w / 2, 3 * tile_h + tile_h / 2),
                             glm::ivec4(0, 0, 255, 255));
                 });

  // Frame 4: disabling `apply_color_conversion` with `small_damage` must invalidate the target and
  // update the outside probe back to red.
  renderer->Render(target.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = false, .damage_rects = small_damage});
  renderer->WaitIdle();

  MapHostPointer(target.readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   EXPECT_EQ(GetPixel(linear_vals.data(), target.readback_stride_px,
                                      3 * tile_w + tile_w / 2, 3 * tile_h + tile_h / 2),
                             glm::ivec4(255, 0, 0, 255));
                 });
}

VK_TEST_F(VulkanRendererTest, PartialDamageMultiBufferedTargets) {
  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Import both targets before any `Render()` so they share matching dimensions/format for
  // `CanShareTransientImage()`.
  PartialDamageTestTarget target0;
  PartialDamageTestTarget target1;
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target0));
  ASSERT_NO_FATAL_FAILURE(
      SetupPartialDamageTestTarget(loop, escher.get(), renderer.get(), sysmem_allocator, &target1));
  const uint32_t tile_w = target0.tile_w;
  const uint32_t tile_h = target0.tile_h;
  const SrcToDest full_rect(
      types::RectangleF({.x = 0,
                         .y = 0,
                         .width = static_cast<float>(target0.target_width),
                         .height = static_cast<float>(target0.target_height)}));
  const auto make_layer = [&](std::array<float, 4> color) {
    return ResolvedLayer{
        .geometry = full_rect,
        .multiply_color = {1.f, 1.f, 1.f, 1.f},
        .blend_mode = BlendMode::kReplace(),
        .content = ResolvedLayer::SolidColorContent{.color = color},
    };
  };
  const ResolvedLayer red_layer = make_layer({1.f, 0.f, 0.f, 1.f});
  const ResolvedLayer green_layer = make_layer({0.f, 1.f, 0.f, 1.f});
  const ResolvedLayer blue_layer = make_layer({0.f, 0.f, 1.f, 1.f});
  const ResolvedLayer yellow_layer = make_layer({1.f, 1.f, 0.f, 1.f});

  const std::array<types::Rectangle, 1> top_left_damage = {
      types::Rectangle({.x = 0,
                        .y = 0,
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };
  const std::array<types::Rectangle, 1> bottom_right_damage = {
      types::Rectangle({.x = static_cast<int32_t>(3 * tile_w),
                        .y = static_cast<int32_t>(3 * tile_h),
                        .width = static_cast<int32_t>(tile_w),
                        .height = static_cast<int32_t>(tile_h)}),
  };

  // Frame 1 (`target0`): full-frame solid red initializes only `target0`.
  renderer->Render(target0.render_target, std::span<const ResolvedLayer>(&red_layer, 1), {});
  renderer->WaitIdle();

  // Frame 2 (`target1`): uninitialized target must fall back to full-frame despite `damage_rects`.
  renderer->Render(target1.render_target, std::span<const ResolvedLayer>(&blue_layer, 1),
                   {.damage_rects = top_left_damage});
  renderer->WaitIdle();

  MapHostPointer(
      target1.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 0, 255, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(0, 0, 255, 255));
      });

  // Frame 3 (`target0`): partial green update in top-left preserves red outside.
  renderer->Render(target0.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.damage_rects = top_left_damage});
  renderer->WaitIdle();

  MapHostPointer(
      target0.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target0.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target0.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
      });

  // Frame 4 (`target1`): partial yellow update in bottom-right preserves blue elsewhere.
  renderer->Render(target1.render_target, std::span<const ResolvedLayer>(&yellow_layer, 1),
                   {.damage_rects = bottom_right_damage});
  renderer->WaitIdle();

  MapHostPointer(
      target1.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(255, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 0, 255, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(0, 0, 255, 255));
      });

  // Color conversion with shared `transient_image` across both targets (R<->G swap).
  renderer->SetColorConversionValues(/*coefficients=*/{0, 1, 0, 1, 0, 0, 0, 0, 1},
                                     /*preoffsets=*/{0, 0, 0},
                                     /*postoffsets=*/{0, 0, 0});
  renderer->Render(target0.render_target, std::span<const ResolvedLayer>(&green_layer, 1),
                   {.apply_color_conversion = true});
  renderer->Render(target1.render_target, std::span<const ResolvedLayer>(&blue_layer, 1),
                   {.apply_color_conversion = true});
  renderer->WaitIdle();

  renderer->Render(target0.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = true, .damage_rects = top_left_damage});
  renderer->WaitIdle();

  MapHostPointer(
      target0.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target0.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target0.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(255, 0, 0, 255));
      });

  renderer->Render(target1.render_target, std::span<const ResolvedLayer>(&red_layer, 1),
                   {.apply_color_conversion = true, .damage_rects = bottom_right_damage});
  renderer->WaitIdle();

  MapHostPointer(
      target1.readback_info, 0, HostPointerAccessMode::kReadOnly,
      [&](const uint8_t* vmo_host, uint32_t num_bytes) {
        std::vector<uint8_t> linear_vals(num_bytes);
        sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, 3 * tile_w + tile_w / 2,
                           3 * tile_h + tile_h / 2),
                  glm::ivec4(0, 255, 0, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, tile_w / 2, tile_h / 2),
                  glm::ivec4(0, 0, 255, 255));
        EXPECT_EQ(GetPixel(linear_vals.data(), target1.readback_stride_px, 2 * tile_w, 2 * tile_h),
                  glm::ivec4(0, 0, 255, 255));
      });
}

// Check that rendering a list of layers that includes an image layer with a failed GPU import
// (`ImportState::kFailed`) does not cause vector size mismatch crashes in
// `RectangleCompositor::DrawBatch` and omits the failed layer without drawing it.
VK_TEST_F(VulkanRendererTest, UnresolvableImageLayerFiltered) {
  async::TestLoop loop;
  utils::ScopedThreadDispatcherSetter dispatcher_setter(loop.dispatcher(), loop.dispatcher());
  auto [escher, renderer] = CreateEscherAndPrewarmedRenderer();
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Setup the render target collection.
  const uint32_t kTargetWidth = 16;
  const uint32_t kTargetHeight = 8;
  allocation::GlobalBufferCollectionId target_id = allocation::GenerateUniqueBufferCollectionId();
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);
  auto promise1 = renderer->ImportBufferCollection(
      target_id, sysmem_allocator, std::move(dup_token), BufferCollectionUsage::kRenderTarget,
      std::optional<fuchsia_math::SizeU>({kTargetWidth, kTargetHeight}));
  ASSERT_TRUE(RunPromise(loop, std::move(promise1)));
  auto [target_client_end, target_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(local_token))
          .buffer_collection_request(std::move(target_server_end))
          .Build());
  ASSERT_TRUE(result.ok());
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr(std::move(target_client_end));

  auto set_constraints_result =
      target_ptr->SetConstraints(fuchsia_sysmem2::BufferCollectionSetConstraintsRequest{});
  ASSERT_TRUE(set_constraints_result.is_ok());
  {
    auto wait_result = target_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
  }
  auto release_result = target_ptr->Release();
  EXPECT_TRUE(release_result.is_ok());

  // Setup the readback collection to verify that layer2 was filtered out.
  fuchsia_sysmem2::BufferCollectionInfo readback_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> readback_ptr;
  auto readback_id = SetupBufferCollection(
      loop, 1, kTargetWidth, kTargetHeight, BufferCollectionUsage::kReadback, renderer.get(),
      sysmem_allocator, &readback_info, readback_ptr, target_id);
  EXPECT_EQ(target_id, readback_id);

  ImageMetadata render_target = {.collection_id = target_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};
  auto promise2 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kRenderTarget);
  ASSERT_TRUE(RunPromise(loop, std::move(promise2)));
  auto promise3 = renderer->ImportBufferImage(render_target, BufferCollectionUsage::kReadback);
  ASSERT_TRUE(RunPromise(loop, std::move(promise3)));

  // Layer 1: Solid red layer (valid).
  SrcToDest rect1(types::RectangleF({.x = 0,
                                     .y = 0,
                                     .width = static_cast<float>(kTargetWidth),
                                     .height = static_cast<float>(kTargetHeight)}));
  ResolvedLayer layer1 = {
      .geometry = rect1,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .content = ResolvedLayer::SolidColorContent{.color = {1.f, 0.f, 0.f, 1.f}},
  };

  // Layer 2: Image content layer with a failed GPU import, covering full screen.
  SrcToDest rect2(types::RectangleF({.x = 0,
                                     .y = 0,
                                     .width = static_cast<float>(kTargetWidth),
                                     .height = static_cast<float>(kTargetHeight)}));
  ImageMetadata missing_image = {.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .width = kTargetWidth,
                                 .height = kTargetHeight};
  auto failed_imported_image = std::make_shared<ImportedImage>(
      missing_image, ImageReadinessPolicy::kWaitForImports, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*failed_imported_image);
  ResolvedLayer layer2 = {
      .geometry = rect2,
      .multiply_color = {1.f, 1.f, 1.f, 1.f},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .content = ResolvedLayer::ImageContent{
          .image_id = missing_image.identifier,
          .width = missing_image.width,
          .height = missing_image.height,
          .image = failed_imported_image.get(),
      },
  };

  ResolvedLayer layers[] = {layer1, layer2};
  // Rendering should filter out layer2 gracefully without crashing in DrawBatch.
  renderer->Render(render_target, std::span<const ResolvedLayer>(layers, 2), {});
  renderer->WaitIdle();

  // Read back pixels and verify layer2 (failed image) was completely filtered out,
  // leaving layer1 (solid red) intact across the entire render target.
  MapHostPointer(readback_info, 0, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t num_bytes) mutable {
                   std::vector<uint8_t> linear_vals(num_bytes);
                   sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                   for (uint32_t i = 0; i < kTargetWidth; i++) {
                     for (uint32_t j = 0; j < kTargetHeight; j++) {
                       auto pixel = GetPixel(linear_vals.data(), kTargetWidth, i, j);
                       EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
                     }
                   }
                 });
  ImageImportTestPeer::ClearForDestruction(*failed_imported_image);
}

class VulkanRendererParameterizedAFBCTest
    : public VulkanRendererTest,
      public ::testing::WithParamInterface<allocation::BufferCollectionUsage> {};

// Test ARM Framebuffer compression. As the name implies, this only runs on specific ARM platforms.
VK_TEST_P(VulkanRendererParameterizedAFBCTest, EnablesAFBC) {
  async::TestLoop loop;
  auto env = escher::test::EscherEnvironment::GetGlobalTestEnvironment();

  // Run test on ARM/Mali only.
  if (env->GetVulkanDevice()->vk_physical_device().getProperties().vendorID != 0x13B5) {
    GTEST_SKIP();
  }

  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  // Create renderer.
  auto unique_escher = std::make_unique<escher::Escher>(
      env->GetVulkanDevice(), env->GetFilesystem(), /*gpu_allocator*/ nullptr);
  VkRenderer renderer(unique_escher->GetWeakPtr());

  // Create a pair of tokens for the render target allocation.
  auto [local_token, dup_token] = SysmemTokens::Create(sysmem_allocator);

  // Register the render target tokens with the renderer.
  auto render_target_collection_id = allocation::GenerateUniqueBufferCollectionId();
  const uint32_t kTargetWidth = 1024;
  const uint32_t kTargetHeight = 600;
  const allocation::BufferCollectionUsage usage = GetParam();
  std::unique_ptr<Renderer::GpuCollection> client_gpu_collection;
  if (usage == allocation::BufferCollectionUsage::kClientImage) {
    auto gpu_col = renderer.CreateGpuCollection(render_target_collection_id, std::move(dup_token));
    ASSERT_TRUE(gpu_col.is_ok());
    client_gpu_collection = std::move(gpu_col.value());
  } else {
    auto promise = renderer.ImportBufferCollection(
        render_target_collection_id, sysmem_allocator, std::move(dup_token), usage,
        std::optional<fuchsia_math::SizeU>({{kTargetWidth, kTargetHeight}}));
    ASSERT_TRUE(RunPromise(loop, std::move(promise)));
  }

  // Create a client-side handle to the render target's buffer collection and set the client
  // constraints.
  auto [render_target_collection_client_end, render_target_collection_server_end] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(local_token))
          .buffer_collection_request(std::move(render_target_collection_server_end))
          .Build());
  ASSERT_TRUE(result.ok());
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> render_target_collection(
      std::move(render_target_collection_client_end));
  auto set_constraints_result = render_target_collection->SetConstraints(
      fuchsia_sysmem2::BufferCollectionSetConstraintsRequest{});
  ASSERT_TRUE(set_constraints_result.is_ok());

  // Wait for buffers allocated so it can populate its information struct with the vmo data.
  fuchsia_sysmem2::BufferCollectionInfo render_target_collection_info;
  {
    auto wait_result = render_target_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    render_target_collection_info = std::move(wait_result->buffer_collection_info().value());
  }

  ASSERT_TRUE(render_target_collection_info.settings()
                  .value()
                  .image_format_constraints()
                  .value()
                  .pixel_format_modifier()
                  .has_value());
  const fuchsia_images2::PixelFormatModifier format_modifier =
      render_target_collection_info.settings()
          .value()
          .image_format_constraints()
          .value()
          .pixel_format_modifier()
          .value();

  // The format modifier should not be linear.
  EXPECT_NE(format_modifier, fuchsia_images2::PixelFormatModifier::kArmLinearTe);
  EXPECT_NE(format_modifier, fuchsia_images2::PixelFormatModifier::kLinear);

  // We also need to make sure that the format is still a type of AFBC, which is indicated by the
  // top byte being equal to 0x08.
  const uint64_t afbc_mask = 0x0800000000000000;
  const bool afbc_enabled = ((static_cast<uint64_t>(format_modifier) & afbc_mask) == afbc_mask);
  EXPECT_TRUE(afbc_enabled) << "Format modifier: " << static_cast<uint64_t>(format_modifier);
}

INSTANTIATE_TEST_SUITE_P(BufferCollectionUsages, VulkanRendererParameterizedAFBCTest,
                         ::testing::Values(allocation::BufferCollectionUsage::kRenderTarget,
                                           allocation::BufferCollectionUsage::kClientImage));

TEST(VkRendererTest, GetNormalizedUvRect) {
  constexpr uint32_t kImageWidth = 20;
  constexpr uint32_t kImageHeight = 40;
  const ResolvedLayer::ImageContent content = {
      .image_id = allocation::GlobalImageId(1),
      .width = kImageWidth,
      .height = kImageHeight,
  };

  const types::RectangleF dest({.x = 10.f, .y = 20.f, .width = 30.f, .height = 40.f});
  const types::RectangleF src({.x = 2.f, .y = 4.f, .width = 6.f, .height = 8.f});

  // u0 = 2/20 = 0.1, u1 = (2+6)/20 = 0.4
  // v0 = 4/40 = 0.1, v1 = (4+8)/40 = 0.3
  const float u0 = 0.1f;
  const float u1 = 0.4f;
  const float v0 = 0.1f;
  const float v1 = 0.3f;

  struct TestCase {
    types::RotateFlip transform;
    std::array<glm::vec2, 4> expected_uvs;
  };

  const TestCase test_cases[] = {
      {types::RotateFlip::kIdentity(),
       {glm::vec2(u0, v0), glm::vec2(u1, v0), glm::vec2(u1, v1), glm::vec2(u0, v1)}},
      {types::RotateFlip::kReflectX(),
       {glm::vec2(u0, v1), glm::vec2(u1, v1), glm::vec2(u1, v0), glm::vec2(u0, v0)}},
      {types::RotateFlip::kReflectY(),
       {glm::vec2(u1, v0), glm::vec2(u0, v0), glm::vec2(u0, v1), glm::vec2(u1, v1)}},
      {types::RotateFlip::kRotateCcw180(),
       {glm::vec2(u1, v1), glm::vec2(u0, v1), glm::vec2(u0, v0), glm::vec2(u1, v0)}},
      {types::RotateFlip::kRotateCcw90(),
       {glm::vec2(u1, v0), glm::vec2(u1, v1), glm::vec2(u0, v1), glm::vec2(u0, v0)}},
      {types::RotateFlip::kRotateCcw90ReflectX(),
       {glm::vec2(u0, v0), glm::vec2(u0, v1), glm::vec2(u1, v1), glm::vec2(u1, v0)}},
      {types::RotateFlip::kRotateCcw90ReflectY(),
       {glm::vec2(u1, v1), glm::vec2(u1, v0), glm::vec2(u0, v0), glm::vec2(u0, v1)}},
      {types::RotateFlip::kRotateCcw270(),
       {glm::vec2(u0, v1), glm::vec2(u0, v0), glm::vec2(u1, v0), glm::vec2(u1, v1)}},
  };

  for (const auto& tc : test_cases) {
    ResolvedLayer layer = {
        .geometry = SrcToDest(src, dest, tc.transform),
        .content = content,
    };
    escher::Rectangle2D uv_rect = GetNormalizedUvRect(layer);
    EXPECT_EQ(uv_rect.origin, glm::vec2(10.f, 20.f));
    EXPECT_EQ(uv_rect.extent, glm::vec2(30.f, 40.f));
    for (size_t i = 0; i < 4; ++i) {
      EXPECT_FLOAT_EQ(uv_rect.clockwise_uvs[i].x, tc.expected_uvs[i].x);
      EXPECT_FLOAT_EQ(uv_rect.clockwise_uvs[i].y, tc.expected_uvs[i].y);
    }
  }

  // Also test default empty source rect falls back to full image (0,0)-(1,1).
  {
    ResolvedLayer layer = {
        .geometry = SrcToDest(dest),
        .content = content,
    };
    escher::Rectangle2D uv_rect = GetNormalizedUvRect(layer);
    EXPECT_EQ(uv_rect.origin, glm::vec2(10.f, 20.f));
    EXPECT_EQ(uv_rect.extent, glm::vec2(30.f, 40.f));
    EXPECT_EQ(uv_rect.clockwise_uvs[0], glm::vec2(0.f, 0.f));
    EXPECT_EQ(uv_rect.clockwise_uvs[1], glm::vec2(1.f, 0.f));
    EXPECT_EQ(uv_rect.clockwise_uvs[2], glm::vec2(1.f, 1.f));
    EXPECT_EQ(uv_rect.clockwise_uvs[3], glm::vec2(0.f, 1.f));
  }
}

TEST(VkRendererTest, ComputeAlignedDamageRenderAreasAlignmentAndClamping) {
  // Non-unit asymmetric granularity snapping.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 5, .y = 7, .width = 10, .height = 10}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{16, 8});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {16, 24})));
  }

  // Non-multiple non-square `fb_extent` clamps the snapped right/bottom edges to `fb_extent`.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 90, .y = 62, .width = 10, .height = 10}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 70}, vk::Extent2D{16, 8});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({80, 56}, {20, 14})));
  }

  // Zero-component granularities are treated as 1 along the zero axis.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 5, .y = 7, .width = 10, .height = 12}),
    };
    EXPECT_THAT(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{0, 0}),
        testing::ElementsAre(vk::Rect2D({5, 7}, {10, 12})));
    EXPECT_THAT(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{0, 8}),
        testing::ElementsAre(vk::Rect2D({5, 0}, {10, 24})));
    EXPECT_THAT(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{8, 0}),
        testing::ElementsAre(vk::Rect2D({0, 7}, {16, 12})));
  }

  // Zero `fb_extent` dimensions or empty `damage_rects` return empty.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 10, .height = 10}),
    };
    EXPECT_TRUE(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{0, 0}, vk::Extent2D{1, 1})
            .empty());
    EXPECT_TRUE(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{0, 200}, vk::Extent2D{1, 1})
            .empty());
    EXPECT_TRUE(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 0}, vk::Extent2D{1, 1})
            .empty());
    EXPECT_TRUE(
        ComputeAlignedDamageRenderAreasForTest({}, vk::Extent2D{200, 200}, vk::Extent2D{1, 1})
            .empty());
  }

  // Negative origin clamped to 0 and snapped outward.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = -10, .y = -5, .width = 25, .height = 20}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 200}, vk::Extent2D{8, 8});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {16, 16})));
  }

  // Partially-in-bounds rect extending past non-square `fb_extent` is clamped to `fb_extent`.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 190, .y = 140, .width = 30, .height = 30}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{16, 8});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({176, 136}, {24, 14})));
  }

  // Zero extents and all-offscreen rects (including Y-only offscreen above and below) return empty.
  {
    const std::array<types::Rectangle, 6> damage = {
        types::Rectangle({.x = 10, .y = 10, .width = 0, .height = 10}),
        types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 0}),
        types::Rectangle({.x = -50, .y = -50, .width = 20, .height = 20}),
        types::Rectangle({.x = 200, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 10, .y = -50, .width = 20, .height = 20}),
        types::Rectangle({.x = 10, .y = 200, .width = 10, .height = 10}),
    };
    EXPECT_TRUE(
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 200}, vk::Extent2D{1, 1})
            .empty());
  }

  // Invalid (zero-extent and offscreen, including Y-only offscreen) rects are skipped without
  // aborting valid rects.
  {
    const std::array<types::Rectangle, 7> damage = {
        types::Rectangle({.x = 10, .y = 10, .width = 0, .height = 10}),
        types::Rectangle({.x = -50, .y = -50, .width = 20, .height = 20}),
        types::Rectangle({.x = 10, .y = -50, .width = 20, .height = 20}),
        types::Rectangle({.x = 20, .y = 12, .width = 10, .height = 10}),
        types::Rectangle({.x = 10, .y = 10, .width = 10, .height = 0}),
        types::Rectangle({.x = 200, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 10, .y = 150, .width = 10, .height = 10}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 150}, vk::Extent2D{16, 8});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({16, 8}, {16, 16})));
  }

  // Result vector uses the caller-provided PMR memory resource.
  {
    std::byte buffer[4096];
    std::pmr::monotonic_buffer_resource stack_resource(buffer, sizeof(buffer));
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 8, .y = 8, .width = 16, .height = 16}),
    };
    const auto areas = ComputeAlignedDamageRenderAreas(damage, vk::Extent2D{200, 200},
                                                       vk::Extent2D{8, 8}, &stack_resource);
    EXPECT_EQ(areas.get_allocator().resource(), &stack_resource);
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({8, 8}, {16, 16})));
  }
}

TEST(VkRendererTest, ComputeAlignedDamageRenderAreasOverlapAndAdjacency) {
  // Overlapping rects merge into their union.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
        types::Rectangle({.x = 20, .y = 20, .width = 20, .height = 20}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 200}, vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({10, 10}, {30, 30})));
  }

  // Transitive cascading merge: `A` overlaps `B`, and `union(A, B)` overlaps `C`.
  {
    const std::array<types::Rectangle, 3> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 20, .height = 20}),
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
        types::Rectangle({.x = 25, .y = 0, .width = 10, .height = 10}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 200}, vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {35, 30})));
  }

  // Exact full-edge adjacent strips merge with zero waste.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 64, .height = 32}),
        types::Rectangle({.x = 0, .y = 32, .width = 64, .height = 32}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{256, 256}, vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {64, 64})));
  }

  // Corner-touching disjoint rects stay separate.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 64, .height = 64}),
        types::Rectangle({.x = 64, .y = 64, .width = 64, .height = 64}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{256, 256}, vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {64, 64}),
                                                     vk::Rect2D({64, 64}, {64, 64})));
  }

  // L-shaped partial-edge-touching rects stay separate instead of inflating to full screen.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 1080, .height = 64}),
        types::Rectangle({.x = 0, .y = 64, .width = 64, .height = 2000}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{1080, 2064},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {1080, 64}),
                                                     vk::Rect2D({0, 64}, {64, 2000})));
  }

  // Non-unit granularity snaps disjoint rects into the same tile before merging.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 2, .y = 2, .width = 4, .height = 4}),
        types::Rectangle({.x = 10, .y = 2, .width = 4, .height = 4}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{200, 200},
                                                              vk::Extent2D{16, 16});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {16, 16})));
  }
}

TEST(VkRendererTest, ComputeAlignedDamageRenderAreasCoalescingAndLargeN) {
  // 4 disjoint rects where one pair has strictly smallest merge waste coalesce to 3 rects.
  {
    const std::array<types::Rectangle, 4> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 12, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 500, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 0, .y = 500, .width = 10, .height = 10}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{1000, 1000},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {22, 10}),
                                                     vk::Rect2D({500, 0}, {10, 10}),
                                                     vk::Rect2D({0, 500}, {10, 10})));
  }

  // Post-union re-merge with `best_i == last` after popping `best_j`: merging the unique
  // lowest-waste pair `[3]` and `[4]` (waste 40) causes their union `[0,24)x[0,10)` to overlap
  // `[0]` (`k != last`, relocating `idx` from `last` to `0`), and that union overlaps `[1]`.
  {
    const std::array<types::Rectangle, 5> damage = {
        types::Rectangle({.x = 11, .y = 2, .width = 2, .height = 100}),
        types::Rectangle({.x = 18, .y = 90, .width = 10, .height = 10}),
        types::Rectangle({.x = 500, .y = 500, .width = 10, .height = 10}),
        types::Rectangle({.x = 0, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 14, .y = 0, .width = 10, .height = 10}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{1000, 1000},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {28, 102}),
                                                     vk::Rect2D({500, 500}, {10, 10})));
  }

  // Cascading incremental ingestion: the 4th rect enters at `idx == last`, absorbs `k = 0`
  // (`k != last`, relocating `idx` to `0`), then absorbs `k = 1` on the second iteration.
  {
    const std::array<types::Rectangle, 4> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 20, .height = 20}),
        types::Rectangle({.x = 25, .y = 0, .width = 10, .height = 10}),
        types::Rectangle({.x = 500, .y = 500, .width = 10, .height = 10}),
        types::Rectangle({.x = 10, .y = 10, .width = 20, .height = 20}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{1000, 1000},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {35, 30}),
                                                     vk::Rect2D({500, 500}, {10, 10})));
  }

  // Incremental merge avoids overflow when > 64 input rects collapse into two disjoint clusters.
  {
    std::vector<types::Rectangle> damage;
    damage.reserve(80);
    for (int32_t i = 0; i < 40; ++i) {
      damage.emplace_back(types::Rectangle({.x = i, .y = 0, .width = 16, .height = 16}));
    }
    for (int32_t i = 0; i < 40; ++i) {
      damage.emplace_back(types::Rectangle({.x = 1000 + i, .y = 500, .width = 16, .height = 16}));
    }
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{2560, 1440},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::UnorderedElementsAre(vk::Rect2D({0, 0}, {55, 16}),
                                                     vk::Rect2D({1000, 500}, {55, 16})));
  }

  // Large-N (> 64) cap: 65 disjoint rects in the top-left quadrant collapse to 1 bounding box.
  {
    std::vector<types::Rectangle> damage;
    damage.reserve(65);
    for (int32_t row = 0; row < 5; ++row) {
      for (int32_t col = 0; col < 13; ++col) {
        damage.emplace_back(
            types::Rectangle({.x = col * 32, .y = row * 32, .width = 16, .height = 16}));
      }
    }
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{2560, 1440},
                                                              vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {400, 144})));
  }

  // Large-N (> 64) cap with bounding box > 70% returns empty even when individual area sum < 70%.
  {
    std::vector<types::Rectangle> damage;
    damage.reserve(65);
    for (int32_t i = 0; i < 64; ++i) {
      const int32_t row = i / 16;
      const int32_t col = i % 16;
      damage.emplace_back(
          types::Rectangle({.x = col * 32, .y = row * 32, .width = 16, .height = 16}));
    }
    damage.emplace_back(types::Rectangle({.x = 2544, .y = 1424, .width = 16, .height = 16}));
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{2560, 1440},
                                                              vk::Extent2D{1, 1});
    EXPECT_TRUE(areas.empty());
  }

  // Large-N (> 64) allocation stays bounded regardless of input count.
  {
    class CountingMemoryResource : public std::pmr::memory_resource {
     public:
      explicit CountingMemoryResource(std::pmr::memory_resource* upstream) : upstream_(upstream) {}
      size_t total_allocated_bytes() const { return total_allocated_bytes_; }

     private:
      void* do_allocate(size_t bytes, size_t alignment) override {
        total_allocated_bytes_ += bytes;
        return upstream_->allocate(bytes, alignment);
      }
      void do_deallocate(void* p, size_t bytes, size_t alignment) override {
        upstream_->deallocate(p, bytes, alignment);
      }
      bool do_is_equal(const std::pmr::memory_resource& other) const noexcept override {
        return this == &other;
      }

      std::pmr::memory_resource* upstream_;
      size_t total_allocated_bytes_ = 0;
    };

    std::vector<types::Rectangle> damage;
    damage.reserve(500);
    for (int32_t row = 0; row < 25; ++row) {
      for (int32_t col = 0; col < 20; ++col) {
        damage.emplace_back(
            types::Rectangle({.x = col * 32, .y = row * 32, .width = 16, .height = 16}));
      }
    }
    CountingMemoryResource counting_resource(std::pmr::get_default_resource());
    const auto areas = ComputeAlignedDamageRenderAreas(damage, vk::Extent2D{2560, 1440},
                                                       vk::Extent2D{1, 1}, &counting_resource);
    EXPECT_LE(counting_resource.total_allocated_bytes(), 2048u);
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {624, 784})));
  }
}

TEST(VkRendererTest, ComputeAlignedDamageRenderAreasAreaThreshold) {
  // Exact 70% coverage is kept.
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 70, .height = 100}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 100}, vk::Extent2D{1, 1});
    EXPECT_THAT(areas, testing::ElementsAre(vk::Rect2D({0, 0}, {70, 100})));
  }

  // Over 70% coverage falls back to full frame (empty).
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 71, .height = 100}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 100}, vk::Extent2D{1, 1});
    EXPECT_TRUE(areas.empty());
  }

  // Multiple disjoint rects whose combined area exceeds 70% fall back to full frame.
  {
    const std::array<types::Rectangle, 2> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 40, .height = 100}),
        types::Rectangle({.x = 60, .y = 0, .width = 40, .height = 100}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 100}, vk::Extent2D{1, 1});
    EXPECT_TRUE(areas.empty());
  }

  // Post-coalescing area exceeding 70% (initial 64% -> 72% after first merge) exits to full frame.
  {
    const std::array<types::Rectangle, 4> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 40, .height = 40}),
        types::Rectangle({.x = 60, .y = 0, .width = 40, .height = 40}),
        types::Rectangle({.x = 0, .y = 60, .width = 40, .height = 40}),
        types::Rectangle({.x = 60, .y = 60, .width = 40, .height = 40}),
    };
    const auto areas =
        ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 100}, vk::Extent2D{1, 1});
    EXPECT_TRUE(areas.empty());
  }

  // Non-unit granularity alignment pushing a rect from <= 70% (65%) to > 70% (80%) falls back
  // to full frame (empty).
  {
    const std::array<types::Rectangle, 1> damage = {
        types::Rectangle({.x = 0, .y = 0, .width = 65, .height = 100}),
    };
    const auto areas = ComputeAlignedDamageRenderAreasForTest(damage, vk::Extent2D{100, 100},
                                                              vk::Extent2D{16, 16});
    EXPECT_TRUE(areas.empty());
  }
}

class VkRendererGpuSlotTest : public RendererTest {
 protected:
  static constexpr uint32_t kDefaultTargetWidth = 32;
  static constexpr uint32_t kDefaultTargetHeight = 16;
  // Vulkan drivers require a minimum extent (commonly 60x40) for render targets
  // to satisfy image view and framebuffer creation constraints across all test platforms.
  static constexpr uint32_t kMinRenderTargetWidth = 60;
  static constexpr uint32_t kMinRenderTargetHeight = 40;

  struct AllocatedClientCollection {
    allocation::GlobalBufferCollectionId id = allocation::kInvalidId;
    std::unique_ptr<Renderer::GpuCollection> gpu_collection;
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection_ptr;
    fuchsia_sysmem2::BufferCollectionInfo info;
    uint64_t per_buffer_bytes = 0;
  };

  static fuchsia_sysmem2::BufferMemoryConstraints ProtectedMemoryConstraints() {
    fuchsia_sysmem2::BufferMemoryConstraints c;
    c.secure_required(true);
    c.cpu_domain_supported(false);
    c.ram_domain_supported(false);
    c.inaccessible_domain_supported(true);
    return c;
  }

  static fuchsia_sysmem2::BufferUsage ProtectedBufferUsage() {
    fuchsia_sysmem2::BufferUsage u;
    u.vulkan(fuchsia_sysmem2::kVulkanImageUsageTransferSrc);
    return u;
  }

  void TearDown() override {
    for (auto& img : armed_images_) {
      if (img) {
        ImageImportTestPeer::ClearForDestruction(*img);
      }
    }
    armed_images_.clear();
    for (auto& col : armed_collections_) {
      if (col) {
        ImageImportTestPeer::ClearCollectionForDestruction(*col);
      }
    }
    armed_collections_.clear();
    renderer_.reset();
    escher_.reset();
    extra_collections_.clear();
    RendererTest::TearDown();
  }

  bool InitRenderer(bool use_protected_memory = false, bool prewarm_pipelines = true) {
    auto [escher, renderer] = prewarm_pipelines
                                  ? CreateEscherAndPrewarmedRenderer(use_protected_memory)
                                  : CreateEscherAndRenderer(use_protected_memory);
    if (!escher) {
      return false;
    }
    escher_ = std::move(escher);
    renderer_ = std::move(renderer);
    sysmem_allocator_ = CreateSysmemAllocatorClient(loop_.dispatcher());
    return true;
  }

  void SetupRenderTarget(uint32_t width = kDefaultTargetWidth,
                         uint32_t height = kDefaultTargetHeight) {
    const uint32_t alloc_width = std::max(width, kMinRenderTargetWidth);
    const uint32_t alloc_height = std::max(height, kMinRenderTargetHeight);
    const auto target_id = SetupBufferCollection(
        loop_, 1, alloc_width, alloc_height, BufferCollectionUsage::kRenderTarget, renderer_.get(),
        sysmem_allocator_, &target_info_, target_ptr_);
    render_target_ = {
        .collection_id = target_id,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = width,
        .height = height,
    };
    ASSERT_TRUE(RunPromise(
        loop_, renderer_->ImportBufferImage(render_target_, BufferCollectionUsage::kRenderTarget)));
  }

  void SetupProtectedRenderTarget(uint32_t width, uint32_t height, ImageMetadata* out_rt) {
    const uint32_t alloc_width = std::max(width, kMinRenderTargetWidth);
    const uint32_t alloc_height = std::max(height, kMinRenderTargetHeight);
    auto [rt_dup, rt_local] = SysmemTokens::Create(sysmem_allocator_);
    const auto protected_rt_col_id = allocation::GenerateUniqueBufferCollectionId();
    ASSERT_TRUE(RunPromise(loop_, renderer_->ImportBufferCollection(
                                      protected_rt_col_id, sysmem_allocator_, std::move(rt_dup),
                                      BufferCollectionUsage::kRenderTarget, std::nullopt)));
    auto protected_rt_col_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator_, std::move(rt_local), /*image_count=*/1, alloc_width, alloc_height,
        ProtectedBufferUsage(), fuchsia_images2::PixelFormat::kR8G8B8A8,
        std::make_optional(ProtectedMemoryConstraints()),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    auto wait_result = protected_rt_col_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
    ASSERT_TRUE(
        wait_result->buffer_collection_info()->settings()->buffer_settings()->is_secure().value());
    extra_collections_.push_back(std::move(protected_rt_col_ptr));

    *out_rt = {.collection_id = protected_rt_col_id,
               .identifier = allocation::GenerateUniqueImageId(),
               .vmo_index = 0,
               .width = width,
               .height = height};
    ASSERT_TRUE(RunPromise(
        loop_, renderer_->ImportBufferImage(*out_rt, BufferCollectionUsage::kRenderTarget)));
  }

  void SetupProtectedClientImage(AllocatedClientCollection* out_col, uint32_t width,
                                 uint32_t height, std::shared_ptr<ImportedImage>* out_image) {
    const auto client_col_id = allocation::GenerateUniqueBufferCollectionId();
    auto [client_dup, client_local] = SysmemTokens::Create(sysmem_allocator_);
    auto gpu_col_res = renderer_->CreateGpuCollection(client_col_id, std::move(client_dup));
    ASSERT_TRUE(gpu_col_res.is_ok());

    auto client_col_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator_, std::move(client_local), /*image_count=*/1, width, height,
        ProtectedBufferUsage(), fuchsia_images2::PixelFormat::kB8G8R8A8,
        std::make_optional(ProtectedMemoryConstraints()),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    auto client_wait = client_col_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(client_wait.is_ok());
    const auto& client_info = client_wait->buffer_collection_info().value();
    ASSERT_TRUE(client_info.settings()->buffer_settings()->is_secure().value());
    const uint64_t per_buffer_bytes =
        client_info.settings()->buffer_settings()->raw_vmo_size().value();

    const ImageMetadata protected_meta = {.collection_id = client_col_id,
                                          .identifier = allocation::GenerateUniqueImageId(),
                                          .vmo_index = 0,
                                          .width = width,
                                          .height = height};
    auto slot_res =
        renderer_->CreateGpuImage(protected_meta, *gpu_col_res.value(), per_buffer_bytes);
    ASSERT_TRUE(slot_res.is_ok());

    *out_col = {
        .id = client_col_id,
        .gpu_collection = std::move(gpu_col_res.value()),
        .collection_ptr = std::move(client_col_ptr),
        .info = std::move(client_wait->buffer_collection_info().value()),
        .per_buffer_bytes = per_buffer_bytes,
    };
    auto imported_collection = MakeGpuOnlyCollection(*out_col);
    *out_image = MakeReadyImage(protected_meta, std::move(imported_collection),
                                std::move(slot_res.value()), ImageReadinessPolicy::kOptimistic);
  }

  std::shared_ptr<ImportedCollection> MakeGpuOnlyCollection(AllocatedClientCollection& client_col) {
    auto collection = std::make_shared<ImportedCollection>(client_col.id);
    ImageImportTestPeer::SetGpuCollection(*collection, std::move(client_col.gpu_collection));
    ImageImportTestPeer::SetCollectionState(
        *collection, ImportedCollection::State::kGpuOnly,
        fuchsia_hardware_display_types::wire::kImageTilingTypeLinear, client_col.per_buffer_bytes);
    armed_collections_.push_back(collection);
    return collection;
  }

  std::shared_ptr<ImportedImage> MakeReadyImage(
      const ImageMetadata& metadata, std::shared_ptr<ImportedCollection> collection,
      std::unique_ptr<Renderer::GpuImage> gpu_image,
      ImageReadinessPolicy policy = ImageReadinessPolicy::kWaitForImports) {
    auto image = std::make_shared<ImportedImage>(metadata, policy, nullptr, nullptr);
    ImageImportTestPeer::SetCollection(*image, std::move(collection));
    ImageImportTestPeer::SetReadyGpuImage(*image, std::move(gpu_image));
    armed_images_.push_back(image);
    return image;
  }

  static ResolvedLayer MakeImageLayer(ImportedImage* image, float x, float y, float width,
                                      float height) {
    return ResolvedLayer{
        .geometry =
            SrcToDest(types::RectangleF({.x = x, .y = y, .width = width, .height = height})),
        .blend_mode = BlendMode::kReplace(),
        .content = ResolvedLayer::ImageContent{
            .image_id = image ? image->id() : allocation::kInvalidImageId,
            .width = static_cast<uint32_t>(width),
            .height = static_cast<uint32_t>(height),
            .image = image,
        },
    };
  }

  void AllocateClientCollection(
      AllocatedClientCollection* out, uint32_t image_count, uint32_t width, uint32_t height,
      fuchsia_images2::PixelFormat format = fuchsia_images2::PixelFormat::kR8G8B8A8) {
    out->id = allocation::GenerateUniqueBufferCollectionId();
    auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator_);
    ASSERT_TRUE(dup_token.is_valid());
    ASSERT_TRUE(local_token.is_valid());

    auto gpu_collection_result = renderer_->CreateGpuCollection(out->id, std::move(dup_token));
    ASSERT_TRUE(gpu_collection_result.is_ok());
    out->gpu_collection = std::move(gpu_collection_result.value());

    auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
    out->collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator_, std::move(local_token), image_count, width, height,
        std::move(buffer_usage), format, std::make_optional(std::move(memory_constraints)),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    ASSERT_TRUE(out->collection_ptr.is_valid());

    auto wait_result = out->collection_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
    out->info = std::move(wait_result->buffer_collection_info().value());
    out->per_buffer_bytes = out->info.settings()->buffer_settings()->raw_vmo_size().value();
  }

  static void FillSolidRgbaBuffer(fuchsia_sysmem2::BufferCollectionInfo& info, uint32_t vmo_index,
                                  uint32_t width, uint32_t height, const uint8_t rgba[4]) {
    MapHostPointer(info, vmo_index, HostPointerAccessMode::kWriteOnly,
                   [&](uint8_t* vmo_host, uint32_t /*num_bytes*/) {
                     const uint32_t pixels_per_row =
                         utils::GetPixelsPerRow(info.settings().value(), width);
                     for (uint32_t y = 0; y < height; ++y) {
                       for (uint32_t x = 0; x < width; ++x) {
                         memcpy(&vmo_host[(y * pixels_per_row + x) * kBytesPerRGBAPixel], rgba,
                                kBytesPerRGBAPixel);
                       }
                     }
                   });
  }

  void ForEachLinearTargetPixel(
      const std::function<void(uint32_t x, uint32_t y, glm::ivec4 pixel)>& check) {
    MapHostPointer(target_info_, render_target_.vmo_index, HostPointerAccessMode::kReadOnly,
                   [&](const uint8_t* vmo_host, uint32_t num_bytes) {
                     std::vector<uint8_t> linear_vals(num_bytes);
                     sRGBtoLinear(vmo_host, linear_vals.data(), num_bytes);
                     const uint32_t target_stride = utils::GetPixelsPerRow(
                         target_info_.settings().value(), render_target_.width);
                     for (uint32_t y = 0; y < render_target_.height; ++y) {
                       for (uint32_t x = 0; x < render_target_.width; ++x) {
                         SCOPED_TRACE(::testing::Message() << "x=" << x << " y=" << y);
                         check(x, y, GetPixel(linear_vals.data(), target_stride, x, y));
                       }
                     }
                   });
  }

  async::TestLoop loop_;
  utils::ScopedThreadDispatcherSetter dispatcher_setter_{loop_.dispatcher(), loop_.dispatcher()};
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  std::unique_ptr<escher::Escher> escher_;
  std::unique_ptr<VkRenderer> renderer_;
  fuchsia_sysmem2::BufferCollectionInfo target_info_;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> target_ptr_;
  std::vector<fidl::SyncClient<fuchsia_sysmem2::BufferCollection>> extra_collections_;
  ImageMetadata render_target_;
  std::vector<std::shared_ptr<ImportedImage>> armed_images_;
  std::vector<std::shared_ptr<ImportedCollection>> armed_collections_;
};

VK_TEST_F(VkRendererGpuSlotTest, CreateGpuImageOffMainConcurrentWithRenderWrapsAndRendersPixels) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer());
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/1, /*width=*/60, /*height=*/40));

  constexpr uint32_t kTexWidth = 4;
  constexpr uint32_t kTexHeight = 2;
  const uint8_t kRed[] = {255u, 0u, 0u, 255u};
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/0, kTexWidth, kTexHeight, kRed);

  const ImageMetadata client_metadata = {.collection_id = client_col.id,
                                         .identifier = allocation::GenerateUniqueImageId(),
                                         .vmo_index = 0,
                                         .width = kTexWidth,
                                         .height = kTexHeight};

  // Run `CreateGpuImage()` on a worker thread concurrently with `Render()` on the main thread.
  fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> worker_result =
      fit::error(ImportImageError::kGpuImportFailed);
  std::thread worker([&] {
    worker_result = renderer_->CreateGpuImage(client_metadata, *client_col.gpu_collection,
                                              client_col.per_buffer_bytes);
  });

  TestLayerInfo warmup_solid = {
      .metadata = {.identifier = allocation::kInvalidImageId},
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .multiply_color = {0.f, 0.f, 1.f, 1.f},
  };
  SrcToDest warmup_rect(types::RectangleF({.x = 0, .y = 0, .width = 2.f, .height = 2.f}));
  renderer_->Render(render_target_, MakeLayers({warmup_rect}, {warmup_solid}), {});
  renderer_->WaitIdle();

  worker.join();
  ASSERT_TRUE(worker_result.is_ok());
  std::unique_ptr<Renderer::GpuImage> gpu_image = std::move(worker_result.value());
  ASSERT_NE(gpu_image, nullptr);
  EXPECT_FALSE(gpu_image->WasSampled());

  auto imported_collection = MakeGpuOnlyCollection(client_col);
  auto imported_image = MakeReadyImage(client_metadata, imported_collection, std::move(gpu_image));

  // Reference the same `ImportedImage*` across two layers in one frame to verify lazy texture
  // wrapping, `WasSampled()`, and deduplicated layout transitions on the first frame.
  ResolvedLayer layer_a =
      MakeImageLayer(imported_image.get(), 2.f, 2.f, static_cast<float>(kTexWidth),
                     static_cast<float>(kTexHeight));
  ResolvedLayer layer_b =
      MakeImageLayer(imported_image.get(), 10.f, 2.f, static_cast<float>(kTexWidth),
                     static_cast<float>(kTexHeight));
  std::vector<ResolvedLayer> layers = {layer_a, layer_b};

  ASSERT_TRUE(escher_->Cleanup());
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();
  const uint64_t first_seq = escher_->command_buffer_pool()->OldestPendingSequenceNumber();
  EXPECT_GT(first_seq, 0u);
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 1u);
  ASSERT_NE(imported_image->gpu_image(), nullptr);
  EXPECT_TRUE(imported_image->gpu_image()->WasSampled());

  const auto expect_two_red_rects = [&](uint32_t x1, uint32_t y1, uint32_t x2, uint32_t y2) {
    uint32_t red_pixels = 0;
    uint32_t black_pixels = 0;
    ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
      const bool in_rect_a = (x >= x1 && x < x1 + kTexWidth && y >= y1 && y < y1 + kTexHeight);
      const bool in_rect_b = (x >= x2 && x < x2 + kTexWidth && y >= y2 && y < y2 + kTexHeight);
      if (in_rect_a || in_rect_b) {
        EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
        ++red_pixels;
      } else if (pixel == glm::ivec4(0, 0, 0, 0)) {
        ++black_pixels;
      }
    });
    EXPECT_EQ(red_pixels, 2 * kTexWidth * kTexHeight);
    EXPECT_EQ(black_pixels, kDefaultTargetWidth * kDefaultTargetHeight - red_pixels);
  };
  expect_two_red_rects(2, 2, 10, 2);

  // Move both layers and render a second time to verify cached `escher::Texture` reuse.
  layers[0].geometry = SrcToDest(types::RectangleF({.x = 4.f,
                                                    .y = 8.f,
                                                    .width = static_cast<float>(kTexWidth),
                                                    .height = static_cast<float>(kTexHeight)}));
  layers[1].geometry = SrcToDest(types::RectangleF({.x = 14.f,
                                                    .y = 8.f,
                                                    .width = static_cast<float>(kTexWidth),
                                                    .height = static_cast<float>(kTexHeight)}));
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), first_seq + 1);
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 1u);
  expect_two_red_rects(4, 8, 14, 8);
}

VK_TEST_F(VkRendererGpuSlotTest, RenderDoesNotTransitionUnusedRenderTarget) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer(/*use_protected_memory=*/false, /*prewarm_pipelines=*/false));

  constexpr uint32_t kDim = 32;
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget(kDim, kDim));

  fuchsia_sysmem2::BufferCollectionInfo unused_rt_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> unused_rt_ptr;
  const auto unused_rt_col_id = SetupBufferCollection(
      loop_, 1, kMinRenderTargetWidth, kMinRenderTargetHeight, BufferCollectionUsage::kRenderTarget,
      renderer_.get(), sysmem_allocator_, &unused_rt_info, unused_rt_ptr);
  const ImageMetadata unused_rt = {.collection_id = unused_rt_col_id,
                                   .identifier = allocation::GenerateUniqueImageId(),
                                   .vmo_index = 0,
                                   .width = kDim,
                                   .height = kDim};
  ASSERT_TRUE(RunPromise(
      loop_, renderer_->ImportBufferImage(unused_rt, BufferCollectionUsage::kRenderTarget)));

  EXPECT_EQ(renderer_->render_target_layout_for_testing(render_target_.identifier),
            vk::ImageLayout::eUndefined);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(unused_rt.identifier),
            vk::ImageLayout::eUndefined);

  renderer_->Render(render_target_, {}, {});
  renderer_->WaitIdle();
  EXPECT_EQ(renderer_->render_target_layout_for_testing(render_target_.identifier),
            vk::ImageLayout::eGeneral);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(unused_rt.identifier),
            vk::ImageLayout::eUndefined);
}

VK_TEST_F(VkRendererGpuSlotTest, CreateGpuImageValidatesBoundsAndDestroysUnwrappedSlotCleanly) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer(/*use_protected_memory=*/false, /*prewarm_pipelines=*/false));

  // Invalid `CreateGpuCollection()` arguments return `kCollectionFailed`.
  auto [unused_dup, unused_local] = SysmemTokens::Create(sysmem_allocator_);
  auto bad_col_id = renderer_->CreateGpuCollection(allocation::kInvalidId, std::move(unused_dup));
  ASSERT_TRUE(bad_col_id.is_error());
  EXPECT_EQ(bad_col_id.error_value(), ImportImageError::kCollectionFailed);
  EXPECT_EQ(fidl::WireCall(unused_local)->Release().status(), ZX_OK);

  auto bad_col_token =
      renderer_->CreateGpuCollection(allocation::GenerateUniqueBufferCollectionId(),
                                     fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>{});
  ASSERT_TRUE(bad_col_token.is_error());
  EXPECT_EQ(bad_col_token.error_value(), ImportImageError::kCollectionFailed);

  // A closed/unwriteable token channel makes `SetConstraintsAndCreateVulkanBufferCollection()`
  // fail and return `kCollectionFailed`.
  auto [closed_client, closed_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  closed_server.reset();
  zx::channel unwriteable_channel;
  ASSERT_EQ(closed_client.channel().replace(ZX_RIGHT_READ, &unwriteable_channel), ZX_OK);
  auto bad_vk_col = renderer_->CreateGpuCollection(
      allocation::GenerateUniqueBufferCollectionId(),
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>(std::move(unwriteable_channel)));
  ASSERT_TRUE(bad_vk_col.is_error());
  EXPECT_EQ(bad_vk_col.error_value(), ImportImageError::kCollectionFailed);

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/1, /*width=*/32, /*height=*/32));

  const ImageMetadata valid_meta = {.collection_id = client_col.id,
                                    .identifier = allocation::GenerateUniqueImageId(),
                                    .vmo_index = 0,
                                    .width = 16,
                                    .height = 16};

  // Invalid `ImageMetadata` returns `kGpuImportFailed` (tested one field at a time).
  const struct {
    const char* name;
    ImageMetadata meta;
  } invalid_meta_cases[] = {
      {"invalid_collection_id",
       {.collection_id = allocation::kInvalidId,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 16,
        .height = 16}},
      {"invalid_identifier",
       {.collection_id = client_col.id,
        .identifier = allocation::kInvalidImageId,
        .vmo_index = 0,
        .width = 16,
        .height = 16}},
      {"zero_width",
       {.collection_id = client_col.id,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 0,
        .height = 16}},
      {"zero_height",
       {.collection_id = client_col.id,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 16,
        .height = 0}},
  };
  for (const auto& test_case : invalid_meta_cases) {
    SCOPED_TRACE(test_case.name);
    auto bad_meta_res = renderer_->CreateGpuImage(test_case.meta, *client_col.gpu_collection,
                                                  client_col.per_buffer_bytes);
    ASSERT_TRUE(bad_meta_res.is_error());
    EXPECT_EQ(bad_meta_res.error_value(), ImportImageError::kGpuImportFailed);
  }

  // `vmo_index` >= `bufferCount` is rejected before image creation.
  const ImageMetadata bad_index = {.collection_id = client_col.id,
                                   .identifier = allocation::GenerateUniqueImageId(),
                                   .vmo_index = 1,
                                   .width = 16,
                                   .height = 16};
  auto bad_index_result =
      renderer_->CreateGpuImage(bad_index, *client_col.gpu_collection, client_col.per_buffer_bytes);
  ASSERT_TRUE(bad_index_result.is_error());
  EXPECT_EQ(bad_index_result.error_value(), ImportImageError::kInvalidVmoIndex);

  // `per_buffer_bytes == 0` fails immediately before `vkCreateImage()`.
  auto zero_bytes_res =
      renderer_->CreateGpuImage(valid_meta, *client_col.gpu_collection, /*per_buffer_bytes=*/0);
  ASSERT_TRUE(zero_bytes_res.is_error());
  EXPECT_EQ(zero_bytes_res.error_value(), ImportImageError::kImageTooLarge);

  // Valid `CreateGpuImage()` destroyed on main without ever calling `Render()` exercises the
  // `!WasSampled()` raw-Vulkan cleanup path under validation layers.
  auto unwrapped_result = renderer_->CreateGpuImage(valid_meta, *client_col.gpu_collection,
                                                    client_col.per_buffer_bytes);
  ASSERT_TRUE(unwrapped_result.is_ok());
  EXPECT_NE(unwrapped_result.value(), nullptr);
  EXPECT_FALSE(unwrapped_result.value()->WasSampled());
  unwrapped_result.value().reset();

  // Destroying an unsampled `VkGpuImage` slot on a worker thread (where
  // `async_get_default_dispatcher() == nullptr`) is safe and touches no main-only state.
  auto off_main_result = renderer_->CreateGpuImage(valid_meta, *client_col.gpu_collection,
                                                   client_col.per_buffer_bytes);
  ASSERT_TRUE(off_main_result.is_ok());
  ASSERT_NE(off_main_result.value(), nullptr);
  EXPECT_FALSE(off_main_result.value()->WasSampled());
  std::thread off_main_reaper(
      [slot = std::move(off_main_result.value())]() mutable { slot.reset(); });
  off_main_reaper.join();
}

VK_TEST_F(VkRendererGpuSlotTest, RenderSkipsFailedGpuImportAndRecordsOmittedLayerCount) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer());
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  auto failed_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = allocation::GenerateUniqueBufferCollectionId(),
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kWaitForImports, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*failed_image);

  ResolvedLayer failed_layer = {
      .geometry = SrcToDest(types::RectangleF({.x = 0.f, .y = 0.f, .width = 4.f, .height = 4.f})),
      .content = ResolvedLayer::ImageContent{
          .image_id = failed_image->id(),
          .width = 4,
          .height = 4,
          .image = failed_image.get(),
      },
  };
  ResolvedLayer solid_green_layer = {
      .geometry = SrcToDest(types::RectangleF({.x = 8.f, .y = 4.f, .width = 4.f, .height = 4.f})),
      .blend_mode = BlendMode::kPremultipliedAlpha(),
      .content = ResolvedLayer::SolidColorContent{.color = {0.f, 1.f, 0.f, 1.f}},
  };

  OmittedLayerTracker::ReasonCounts counts{};
  const std::vector<ResolvedLayer> layers = {failed_layer, solid_green_layer};
  renderer_->Render(render_target_, layers, {.omitted_layer_counts = &counts});
  renderer_->WaitIdle();

  EXPECT_EQ(counts[OmittedLayerTracker::ReasonIndex(OmittedLayerReason::kGpuImportFailed)], 1u);
  EXPECT_FALSE(failed_image->ClaimGpuOmissionLog());

  // Default `RenderArgs{}` leaves `omitted_layer_counts` null and must not crash.
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();

  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x >= 8 && x < 12 && y >= 4 && y < 8) {
      EXPECT_EQ(pixel, glm::ivec4(0, 255, 0, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });

  ImageImportTestPeer::ClearForDestruction(*failed_image);
}

VK_TEST_F(VkRendererGpuSlotTest, RenderSkipsReleasedGpuImageWithoutCounting) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer());
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/2, /*width=*/16, /*height=*/16));
  const uint8_t kRed[] = {255u, 0u, 0u, 255u};
  const uint8_t kBlue[] = {0u, 0u, 255u, 255u};
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/0, 4, 4, kRed);
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/1, 4, 4, kBlue);

  const ImageMetadata valid_meta = {.collection_id = client_col.id,
                                    .identifier = allocation::GenerateUniqueImageId(),
                                    .vmo_index = 0,
                                    .width = 4,
                                    .height = 4};
  const ImageMetadata released_ready_meta = {.collection_id = client_col.id,
                                             .identifier = allocation::GenerateUniqueImageId(),
                                             .vmo_index = 1,
                                             .width = 4,
                                             .height = 4};
  auto valid_slot = renderer_->CreateGpuImage(valid_meta, *client_col.gpu_collection,
                                              client_col.per_buffer_bytes);
  ASSERT_TRUE(valid_slot.is_ok());
  auto released_ready_slot = renderer_->CreateGpuImage(
      released_ready_meta, *client_col.gpu_collection, client_col.per_buffer_bytes);
  ASSERT_TRUE(released_ready_slot.is_ok());

  auto imported_collection = MakeGpuOnlyCollection(client_col);
  auto valid_image = MakeReadyImage(valid_meta, imported_collection, std::move(valid_slot.value()),
                                    ImageReadinessPolicy::kOptimistic);

  // Case 1: `ClearForDestruction()` (`gpu == kReleased`, `released == true`).
  auto cleared_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::ClearForDestruction(*cleared_image);

  // Case 2: `gpu == kReleased` with `released == false` (isolates the `word.gpu == kReleased`
  // guard).
  auto gpu_released_only = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetWord(*gpu_released_only, ImportWord{.display = ImportState::kReleased,
                                                              .gpu = ImportState::kReleased,
                                                              .released = false,
                                                              .allocated = true});

  // Case 3: `released == true` while `gpu == kReady` (released before main-thread cleanup runs).
  auto released_while_ready =
      MakeReadyImage(released_ready_meta, imported_collection,
                     std::move(released_ready_slot.value()), ImageReadinessPolicy::kOptimistic);
  ImportWord released_ready_word = released_while_ready->word();
  released_ready_word.released = true;
  ImageImportTestPeer::SetWord(*released_while_ready, released_ready_word);

  // Case 4: `released == true` while `gpu == kQueued` (released before import ran).
  auto released_while_queued = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetWord(*released_while_queued, ImportWord{.display = ImportState::kQueued,
                                                                  .gpu = ImportState::kQueued,
                                                                  .released = true,
                                                                  .allocated = false});

  // Case 5: `released == true` while `gpu == kFailed` (must not increment omitted-layer counts).
  auto released_while_failed = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*released_while_failed);
  ImportWord released_failed_word = released_while_failed->word();
  released_failed_word.released = true;
  ImageImportTestPeer::SetWord(*released_while_failed, released_failed_word);

  const std::vector<ResolvedLayer> layers = {
      MakeImageLayer(cleared_image.get(), 0.f, 0.f, 4.f, 4.f),
      MakeImageLayer(gpu_released_only.get(), 4.f, 0.f, 4.f, 4.f),
      MakeImageLayer(released_while_ready.get(), 8.f, 0.f, 4.f, 4.f),
      MakeImageLayer(valid_image.get(), 12.f, 0.f, 4.f, 4.f),
      MakeImageLayer(released_while_queued.get(), 16.f, 0.f, 4.f, 4.f),
      MakeImageLayer(released_while_failed.get(), 20.f, 0.f, 4.f, 4.f),
  };
  EXPECT_FALSE(renderer_->RequiresRenderInProtected(layers));

  OmittedLayerTracker::ReasonCounts vk_counts{};
  renderer_->Render(render_target_, layers, {.omitted_layer_counts = &vk_counts});
  renderer_->WaitIdle();
  EXPECT_THAT(vk_counts, ::testing::Each(0u));
  EXPECT_FALSE(released_while_ready->gpu_image()->WasSampled());

  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x >= 12 && x < 16 && y < 4) {
      EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });

  ImageImportTestPeer::ClearForDestruction(*released_while_failed);
}

VK_TEST_F(VkRendererGpuSlotTest,
          RequiresRenderInProtectedHandlesUnprotectedReadyReleasedAndFailedImages) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer(/*use_protected_memory=*/false, /*prewarm_pipelines=*/false));

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/1, /*width=*/16, /*height=*/16));
  const ImageMetadata valid_meta = {.collection_id = client_col.id,
                                    .identifier = allocation::GenerateUniqueImageId(),
                                    .vmo_index = 0,
                                    .width = 4,
                                    .height = 4};
  auto slot = renderer_->CreateGpuImage(valid_meta, *client_col.gpu_collection,
                                        client_col.per_buffer_bytes);
  ASSERT_TRUE(slot.is_ok());

  auto imported_collection = MakeGpuOnlyCollection(client_col);
  auto ready_image = MakeReadyImage(valid_meta, imported_collection, std::move(slot.value()),
                                    ImageReadinessPolicy::kOptimistic);

  auto failed_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*failed_image);

  auto released_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = client_col.id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::ClearForDestruction(*released_image);

  const std::vector<ResolvedLayer> layers = {
      MakeImageLayer(ready_image.get(), 0.f, 0.f, 4.f, 4.f),
      MakeImageLayer(failed_image.get(), 0.f, 0.f, 4.f, 4.f),
      MakeImageLayer(released_image.get(), 0.f, 0.f, 4.f, 4.f),
  };
  EXPECT_FALSE(renderer_->RequiresRenderInProtected(layers));
}

VK_TEST_F(VkRendererGpuSlotTest,
          ProtectedImportedImageRequiresProtectedAndUnprotectedRenderEmitsBlackWithoutSampling) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  if (!InitRenderer(/*use_protected_memory=*/true)) {
    FX_LOGS(WARNING) << "Protected memory not supported. Test skipped.";
    GTEST_SKIP();
  }

  constexpr uint32_t kDim = 32;
  AllocatedClientCollection protected_col;
  std::shared_ptr<ImportedImage> protected_image;
  ASSERT_NO_FATAL_FAILURE(SetupProtectedClientImage(&protected_col, kDim, kDim, &protected_image));

  const ResolvedLayer protected_layer = MakeImageLayer(
      protected_image.get(), 0.f, 0.f, static_cast<float>(kDim), static_cast<float>(kDim));
  const std::vector<ResolvedLayer> layers = {protected_layer};
  EXPECT_TRUE(renderer_->RequiresRenderInProtected(layers));

  // A protected image whose `released` bit is set does not force the frame into protected mode.
  ImportWord orig_word = protected_image->word();
  ImportWord released_word = orig_word;
  released_word.released = true;
  ImageImportTestPeer::SetWord(*protected_image, released_word);
  EXPECT_FALSE(renderer_->RequiresRenderInProtected(layers));
  ImageImportTestPeer::SetWord(*protected_image, orig_word);

  // Unprotected `Render()` emits opaque black without wrapping or layout-transitioning the slot.
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget(kDim, kDim));
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_FALSE(protected_image->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 0u);
  ForEachLinearTargetPixel([](uint32_t /*x*/, uint32_t /*y*/, glm::ivec4 pixel) {
    EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 255));
  });

  // Protected `Render()` wraps and renders the protected slot cleanly without submitting an
  // unprotected command buffer.
  ImageMetadata protected_rt;
  ASSERT_NO_FATAL_FAILURE(SetupProtectedRenderTarget(kDim, kDim, &protected_rt));
  renderer_->Render(protected_rt, layers, {});
  renderer_->WaitIdle();
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  EXPECT_GT(escher_->protected_command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_TRUE(protected_image->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 1u);
}

VK_TEST_F(VkRendererGpuSlotTest, ProtectedRenderTransitionsMixedSlotsWithoutCrossModeBarriers) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  if (!InitRenderer(/*use_protected_memory=*/true)) {
    FX_LOGS(WARNING) << "Protected memory not supported. Test skipped.";
    GTEST_SKIP();
  }

  constexpr uint32_t kDim = 32;

  // Preallocate both unprotected and protected render targets before any `Render()` call, matching
  // `DisplayCompositor::AddDisplay()`, to verify that unprotected `Render()` does not record a
  // barrier on an unrendered protected render target (and vice versa).
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget(kDim, kDim));
  ImageMetadata protected_rt;
  ASSERT_NO_FATAL_FAILURE(SetupProtectedRenderTarget(kDim, kDim, &protected_rt));

  // Render an empty unprotected frame while `protected_rt` is registered and unrendered.
  renderer_->Render(render_target_, {}, {});
  renderer_->WaitIdle();
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 0u);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(render_target_.identifier),
            vk::ImageLayout::eGeneral);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(protected_rt.identifier),
            vk::ImageLayout::eUndefined);

  // Import a second unprotected render target that remains unrendered during the protected frame.
  fuchsia_sysmem2::BufferCollectionInfo unused_unprotected_rt_info;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> unused_unprotected_rt_ptr;
  const auto unused_unprotected_rt_col_id = SetupBufferCollection(
      loop_, 1, kMinRenderTargetWidth, kMinRenderTargetHeight, BufferCollectionUsage::kRenderTarget,
      renderer_.get(), sysmem_allocator_, &unused_unprotected_rt_info, unused_unprotected_rt_ptr);
  const ImageMetadata unused_unprotected_rt = {.collection_id = unused_unprotected_rt_col_id,
                                               .identifier = allocation::GenerateUniqueImageId(),
                                               .vmo_index = 0,
                                               .width = kDim,
                                               .height = kDim};
  ASSERT_TRUE(RunPromise(loop_, renderer_->ImportBufferImage(
                                    unused_unprotected_rt, BufferCollectionUsage::kRenderTarget)));

  // Allocate a protected client image.
  AllocatedClientCollection protected_col;
  std::shared_ptr<ImportedImage> protected_image;
  ASSERT_NO_FATAL_FAILURE(SetupProtectedClientImage(&protected_col, kDim, kDim, &protected_image));

  // Allocate two distinct unprotected client images that have never been sampled yet.
  AllocatedClientCollection unprotected_col;
  ASSERT_NO_FATAL_FAILURE(AllocateClientCollection(&unprotected_col, /*image_count=*/2,
                                                   /*width=*/kDim, /*height=*/kDim));
  constexpr uint32_t kOverlaySize = 4;
  const uint8_t kGreen[] = {0u, 255u, 0u, 255u};
  const uint8_t kBlue[] = {0u, 0u, 255u, 255u};
  FillSolidRgbaBuffer(unprotected_col.info, /*vmo_index=*/0, kOverlaySize, kOverlaySize, kGreen);
  FillSolidRgbaBuffer(unprotected_col.info, /*vmo_index=*/1, kOverlaySize, kOverlaySize, kBlue);
  const ImageMetadata unprotected_meta_a = {.collection_id = unprotected_col.id,
                                            .identifier = allocation::GenerateUniqueImageId(),
                                            .vmo_index = 0,
                                            .width = kOverlaySize,
                                            .height = kOverlaySize};
  const ImageMetadata unprotected_meta_b = {.collection_id = unprotected_col.id,
                                            .identifier = allocation::GenerateUniqueImageId(),
                                            .vmo_index = 1,
                                            .width = kOverlaySize,
                                            .height = kOverlaySize};
  auto unprot_slot_a_res = renderer_->CreateGpuImage(
      unprotected_meta_a, *unprotected_col.gpu_collection, unprotected_col.per_buffer_bytes);
  ASSERT_TRUE(unprot_slot_a_res.is_ok());
  auto unprot_slot_b_res = renderer_->CreateGpuImage(
      unprotected_meta_b, *unprotected_col.gpu_collection, unprotected_col.per_buffer_bytes);
  ASSERT_TRUE(unprot_slot_b_res.is_ok());
  auto imported_unprotected_col = MakeGpuOnlyCollection(unprotected_col);
  auto unprotected_image_a = MakeReadyImage(unprotected_meta_a, imported_unprotected_col,
                                            std::move(unprot_slot_a_res.value()));
  auto unprotected_image_b = MakeReadyImage(unprotected_meta_b, imported_unprotected_col,
                                            std::move(unprot_slot_b_res.value()));
  EXPECT_FALSE(unprotected_image_a->gpu_image()->WasSampled());
  EXPECT_FALSE(unprotected_image_b->gpu_image()->WasSampled());

  // First-sample `unprotected_image_a` across two layers and `unprotected_image_b` alongside
  // `protected_image` during a protected frame. Both distinct unprotected slots must be batched
  // into one shared unprotected command buffer submitted immediately before the protected frame.
  const ResolvedLayer protected_layer = MakeImageLayer(
      protected_image.get(), 0.f, 0.f, static_cast<float>(kDim), static_cast<float>(kDim));
  const ResolvedLayer unprotected_layer_a1 =
      MakeImageLayer(unprotected_image_a.get(), 2.f, 2.f, static_cast<float>(kOverlaySize),
                     static_cast<float>(kOverlaySize));
  const ResolvedLayer unprotected_layer_a2 =
      MakeImageLayer(unprotected_image_a.get(), 10.f, 2.f, static_cast<float>(kOverlaySize),
                     static_cast<float>(kOverlaySize));
  const ResolvedLayer unprotected_layer_b =
      MakeImageLayer(unprotected_image_b.get(), 18.f, 2.f, static_cast<float>(kOverlaySize),
                     static_cast<float>(kOverlaySize));
  const std::vector<ResolvedLayer> mixed_layers = {protected_layer, unprotected_layer_a1,
                                                   unprotected_layer_a2, unprotected_layer_b};
  EXPECT_TRUE(renderer_->RequiresRenderInProtected(mixed_layers));

  // Inject a submit failure on the unprotected transition command buffer first. `Render()` must
  // roll back `layout_transitioned` (without underflowing on the duplicated `unprotected_image_a`
  // slot) and return before creating a protected frame. `WrapGpuImage()` already ran during
  // display-list assembly (and `TransitionImageLayout()` registered the unprotected images with
  // `CommandBuffer::KeepAlive()`), so `WasSampled()` stays true while `layout_transitioned` is
  // cleared for retry on the next `Render()`.
  renderer_->set_fail_unprotected_transition_submit_for_testing(true);
  renderer_->Render(protected_rt, mixed_layers, {});
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 0u);
  EXPECT_EQ(escher_->protected_command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  EXPECT_TRUE(protected_image->gpu_image()->WasSampled());
  EXPECT_TRUE(unprotected_image_a->gpu_image()->WasSampled());
  EXPECT_TRUE(unprotected_image_b->gpu_image()->WasSampled());
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  renderer_->set_fail_unprotected_transition_submit_for_testing(false);

  renderer_->Render(protected_rt, mixed_layers, {});
  renderer_->WaitIdle();
  const uint64_t unprot_seq = escher_->command_buffer_pool()->OldestPendingSequenceNumber();
  const uint64_t prot_seq = escher_->protected_command_buffer_pool()->OldestPendingSequenceNumber();
  EXPECT_GT(unprot_seq, 0u);
  EXPECT_EQ(prot_seq, unprot_seq + 1);
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_TRUE(protected_image->gpu_image()->WasSampled());
  EXPECT_TRUE(unprotected_image_a->gpu_image()->WasSampled());
  EXPECT_TRUE(unprotected_image_b->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 3u);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(protected_rt.identifier),
            vk::ImageLayout::eGeneral);
  EXPECT_EQ(renderer_->render_target_layout_for_testing(unused_unprotected_rt.identifier),
            vk::ImageLayout::eUndefined);

  // A steady-state protected frame with the same layers performs zero additional transitions and
  // submits no unprotected command buffer.
  renderer_->Render(protected_rt, mixed_layers, {});
  renderer_->WaitIdle();
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  EXPECT_GT(escher_->protected_command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  ASSERT_TRUE(escher_->Cleanup());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 3u);

  // A subsequent unprotected frame samples both unprotected images directly without
  // re-transitioning and produces the expected green and blue overlay pixels.
  const std::vector<ResolvedLayer> unprotected_layers = {unprotected_layer_a1, unprotected_layer_b};
  renderer_->Render(render_target_, unprotected_layers, {});
  renderer_->WaitIdle();
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 3u);
  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x >= 2 && x < 2 + kOverlaySize && y >= 2 && y < 2 + kOverlaySize) {
      EXPECT_EQ(pixel, glm::ivec4(0, 255, 0, 255));
    } else if (x >= 18 && x < 18 + kOverlaySize && y >= 2 && y < 2 + kOverlaySize) {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 255, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });
}

VK_TEST_F(VkRendererGpuSlotTest, ProtectedReadbackCollectionIsRejected) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  if (!InitRenderer(/*use_protected_memory=*/true, /*prewarm_pipelines=*/false)) {
    FX_LOGS(WARNING) << "Protected memory not supported. Test skipped.";
    GTEST_SKIP();
  }

  constexpr uint32_t kDim = 32;
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget(kDim, kDim));

  auto& dispatch_loader =
      const_cast<vk::detail::DispatchLoaderDynamic&>(escher_->device()->dispatch_loader());

  // Gate 1: `SetConstraintsAndCreateVulkanBufferCollection()` must omit `eProtectedOptional` for
  // `kReadback` so sysmem fails allocation when the client requests protected memory.
  {
    ScopedSetBufferCollectionImageConstraintsHook hook(dispatch_loader,
                                                       /*or_in_protected_optional=*/false);
    auto [rb_dup, rb_local] = SysmemTokens::Create(sysmem_allocator_);
    const auto readback_col_id = allocation::GenerateUniqueBufferCollectionId();
    ASSERT_TRUE(RunPromise(loop_, renderer_->ImportBufferCollection(
                                      readback_col_id, sysmem_allocator_, std::move(rb_dup),
                                      BufferCollectionUsage::kReadback, std::nullopt)));
    EXPECT_EQ(hook.call_count(), 1u);
    EXPECT_EQ(hook.last_observed_flags() & VK_IMAGE_CONSTRAINTS_INFO_PROTECTED_OPTIONAL_FUCHSIA,
              0u);
    auto readback_col_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator_, std::move(rb_local), /*image_count=*/1, kMinRenderTargetWidth,
        kMinRenderTargetHeight, ProtectedBufferUsage(), fuchsia_images2::PixelFormat::kR8G8B8A8,
        std::make_optional(ProtectedMemoryConstraints()),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    auto wait_result = readback_col_ptr->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_error());

    const ImageMetadata readback_meta = {.collection_id = readback_col_id,
                                         .identifier = render_target_.identifier,
                                         .vmo_index = 0,
                                         .width = kDim,
                                         .height = kDim};
    EXPECT_FALSE(RunPromise(
        loop_, renderer_->ImportBufferImage(readback_meta, BufferCollectionUsage::kReadback)));
  }

  // Gate 2: Even if a protected `kReadback` buffer is allocated (simulated by OR-ing in
  // `eProtectedOptional` in the constraints hook), `ImportReadbackImage()` must still reject it.
  {
    ScopedSetBufferCollectionImageConstraintsHook hook(dispatch_loader,
                                                       /*or_in_protected_optional=*/true);
    auto [rb_dup, rb_local] = SysmemTokens::Create(sysmem_allocator_);
    const auto readback_col_id = allocation::GenerateUniqueBufferCollectionId();
    ASSERT_TRUE(RunPromise(loop_, renderer_->ImportBufferCollection(
                                      readback_col_id, sysmem_allocator_, std::move(rb_dup),
                                      BufferCollectionUsage::kReadback, std::nullopt)));
    EXPECT_EQ(hook.call_count(), 1u);
    auto readback_col_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
        sysmem_allocator_, std::move(rb_local), /*image_count=*/1, kMinRenderTargetWidth,
        kMinRenderTargetHeight, ProtectedBufferUsage(), fuchsia_images2::PixelFormat::kR8G8B8A8,
        std::make_optional(ProtectedMemoryConstraints()),
        std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
    auto wait_result = readback_col_ptr->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());

    const ImageMetadata readback_meta = {.collection_id = readback_col_id,
                                         .identifier = render_target_.identifier,
                                         .vmo_index = 0,
                                         .width = kDim,
                                         .height = kDim};
    EXPECT_FALSE(RunPromise(
        loop_, renderer_->ImportBufferImage(readback_meta, BufferCollectionUsage::kReadback)));
  }

  // Rendering to the unprotected render target sharing `render_target_.identifier` must succeed
  // with zero Vulkan validation errors because no protected readback image was registered.
  renderer_->Render(render_target_, {}, {});
  renderer_->WaitIdle();
}

VK_TEST_F(VkRendererGpuSlotTest, ImportBufferImageRejectsProtectedRenderTargetPairedWithReadback) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  if (!InitRenderer(/*use_protected_memory=*/true, /*prewarm_pipelines=*/false)) {
    FX_LOGS(WARNING) << "Protected memory not supported. Test skipped.";
    GTEST_SKIP();
  }

  constexpr uint32_t kDim = 32;

  // Order 1: protected `kRenderTarget` imported first, then unprotected `kReadback` under the same
  // `GlobalImageId` must be rejected by `ImportReadbackImage()`.
  ImageMetadata protected_rt;
  ASSERT_NO_FATAL_FAILURE(SetupProtectedRenderTarget(kDim, kDim, &protected_rt));
  {
    fuchsia_sysmem2::BufferCollectionInfo rb_info;
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> rb_ptr;
    const auto rb_col_id = SetupBufferCollection(
        loop_, 1, kMinRenderTargetWidth, kMinRenderTargetHeight, BufferCollectionUsage::kReadback,
        renderer_.get(), sysmem_allocator_, &rb_info, rb_ptr);
    const ImageMetadata mismatched_rb = {.collection_id = rb_col_id,
                                         .identifier = protected_rt.identifier,
                                         .vmo_index = 0,
                                         .width = kDim,
                                         .height = kDim};
    EXPECT_FALSE(RunPromise(
        loop_, renderer_->ImportBufferImage(mismatched_rb, BufferCollectionUsage::kReadback)));
  }

  // Rendering to `protected_rt` must succeed with zero validation errors because no mismatched
  // readback image was registered.
  renderer_->Render(protected_rt, {}, {});
  renderer_->WaitIdle();

  // Order 2: unprotected `kReadback` imported first, then protected `kRenderTarget` under the same
  // `GlobalImageId` must be rejected by `ImportRenderTargetImage()`.
  const auto shared_id = allocation::GenerateUniqueImageId();
  fuchsia_sysmem2::BufferCollectionInfo rb_info_2;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> rb_ptr_2;
  const auto rb_col_id_2 = SetupBufferCollection(
      loop_, 1, kMinRenderTargetWidth, kMinRenderTargetHeight, BufferCollectionUsage::kReadback,
      renderer_.get(), sysmem_allocator_, &rb_info_2, rb_ptr_2);
  const ImageMetadata valid_rb = {.collection_id = rb_col_id_2,
                                  .identifier = shared_id,
                                  .vmo_index = 0,
                                  .width = kDim,
                                  .height = kDim};
  ASSERT_TRUE(
      RunPromise(loop_, renderer_->ImportBufferImage(valid_rb, BufferCollectionUsage::kReadback)));

  auto [rt_dup, rt_local] = SysmemTokens::Create(sysmem_allocator_);
  const auto prot_rt_col_id = allocation::GenerateUniqueBufferCollectionId();
  ASSERT_TRUE(RunPromise(loop_, renderer_->ImportBufferCollection(
                                    prot_rt_col_id, sysmem_allocator_, std::move(rt_dup),
                                    BufferCollectionUsage::kRenderTarget, std::nullopt)));
  auto prot_rt_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator_, std::move(rt_local), /*image_count=*/1, kMinRenderTargetWidth,
      kMinRenderTargetHeight, ProtectedBufferUsage(), fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(ProtectedMemoryConstraints()),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  ASSERT_TRUE(prot_rt_ptr->WaitForAllBuffersAllocated().is_ok());

  const ImageMetadata mismatched_prot_rt = {.collection_id = prot_rt_col_id,
                                            .identifier = shared_id,
                                            .vmo_index = 0,
                                            .width = kDim,
                                            .height = kDim};
  EXPECT_FALSE(RunPromise(loop_, renderer_->ImportBufferImage(
                                     mismatched_prot_rt, BufferCollectionUsage::kRenderTarget)));
}

VK_TEST_F(VkRendererGpuSlotTest, NullColorConversionFramebufferReturnsEarlyAndRecovers) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);

  // Delegating allocator that can independently fail `AllocateImage()` (causing
  // `ObtainDepthTexture()` to return null) or `AllocateMemory()` (causing
  // `RectangleCompositor::CreateColorConversionFramebuffer()` to fail when allocating its
  // transient image).
  class FailingMemoryGpuAllocator final : public escher::GpuAllocator {
   public:
    explicit FailingMemoryGpuAllocator(const escher::VulkanContext& context) : inner_(context) {}

    void set_fail_allocate_image(bool fail) { fail_allocate_image_ = fail; }
    void set_fail_allocate_memory(bool fail) { fail_allocate_memory_ = fail; }

    escher::GpuMemPtr AllocateMemory(vk::MemoryRequirements reqs,
                                     vk::MemoryPropertyFlags memory_property_flags) override {
      if (fail_allocate_memory_) {
        return nullptr;
      }
      return inner_.AllocateMemory(reqs, memory_property_flags);
    }

    escher::BufferPtr AllocateBuffer(escher::ResourceManager* manager, vk::DeviceSize size,
                                     vk::BufferUsageFlags usage_flags,
                                     vk::MemoryPropertyFlags memory_property_flags,
                                     escher::GpuMemPtr* out_ptr) override {
      return inner_.AllocateBuffer(manager, size, usage_flags, memory_property_flags, out_ptr);
    }

    escher::ImagePtr AllocateImage(escher::ResourceManager* manager, const escher::ImageInfo& info,
                                   escher::GpuMemPtr* out_ptr) override {
      if (fail_allocate_image_) {
        return nullptr;
      }
      return inner_.AllocateImage(manager, info, out_ptr);
    }

    size_t GetTotalBytesAllocated() const override { return inner_.GetTotalBytesAllocated(); }
    size_t GetUnusedBytesAllocated() const override { return inner_.GetUnusedBytesAllocated(); }

   private:
    escher::VmaGpuAllocator inner_;
    bool fail_allocate_image_ = false;
    bool fail_allocate_memory_ = false;
  };

  auto* env = escher::test::EscherEnvironment::GetGlobalTestEnvironment();
  auto allocator =
      std::make_shared<FailingMemoryGpuAllocator>(env->GetVulkanDevice()->GetVulkanContext());
  escher_ =
      std::make_unique<escher::Escher>(env->GetVulkanDevice(), env->GetFilesystem(), allocator);
  renderer_ = std::make_unique<VkRenderer>(escher_->GetWeakPtr());
  sysmem_allocator_ = CreateSysmemAllocatorClient(loop_.dispatcher());

  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(AllocateClientCollection(&client_col, /*image_count=*/1,
                                                   /*width=*/16, /*height=*/16));
  constexpr uint32_t kTexSize = 4;
  const uint8_t kRed[] = {255u, 0u, 0u, 255u};
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/0, kTexSize, kTexSize, kRed);
  const ImageMetadata client_meta = {.collection_id = client_col.id,
                                     .identifier = allocation::GenerateUniqueImageId(),
                                     .vmo_index = 0,
                                     .width = kTexSize,
                                     .height = kTexSize};
  auto slot_res = renderer_->CreateGpuImage(client_meta, *client_col.gpu_collection,
                                            client_col.per_buffer_bytes);
  ASSERT_TRUE(slot_res.is_ok());
  auto imported_col = MakeGpuOnlyCollection(client_col);
  auto client_image = MakeReadyImage(client_meta, imported_col, std::move(slot_res.value()));
  const ResolvedLayer layer = MakeImageLayer(
      client_image.get(), 2.f, 2.f, static_cast<float>(kTexSize), static_cast<float>(kTexSize));

  ASSERT_TRUE(escher_->Cleanup());

  // Fail depth-texture image allocation so `CreateDepthTexture()` returns null and `Render()`
  // skips `CreateColorConversionFramebuffer()`, returning before `WrapGpuImage()`, layout
  // transitions, and `escher_->NewFrame()`.
  allocator->set_fail_allocate_image(true);
  renderer_->Render(render_target_, std::span<const ResolvedLayer>(&layer, 1),
                    {.apply_color_conversion = true});
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  EXPECT_FALSE(client_image->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 0u);
  allocator->set_fail_allocate_image(false);

  // Fail transient-image memory allocation so `CreateColorConversionFramebuffer()` returns null.
  // `Render()` must return before `WrapGpuImage()`, layout transitions, and `escher_->NewFrame()`.
  allocator->set_fail_allocate_memory(true);
  renderer_->Render(render_target_, std::span<const ResolvedLayer>(&layer, 1),
                    {.apply_color_conversion = true});
  EXPECT_EQ(escher_->command_buffer_pool()->OldestPendingSequenceNumber(), 0u);
  EXPECT_FALSE(client_image->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 0u);

  // Re-enable memory allocation and verify the next color-conversion `Render()` succeeds.
  allocator->set_fail_allocate_memory(false);
  renderer_->Render(render_target_, std::span<const ResolvedLayer>(&layer, 1),
                    {.apply_color_conversion = true});
  renderer_->WaitIdle();
  EXPECT_TRUE(client_image->gpu_image()->WasSampled());
  EXPECT_EQ(renderer_->layout_transitions_for_testing(), 1u);
  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x >= 2 && x < 2 + kTexSize && y >= 2 && y < 2 + kTexSize) {
      EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });
}

VK_TEST_F(VkRendererGpuSlotTest, ConcurrentCreateGpuImageOnSameCollectionSucceedsAndRendersBoth) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer());
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/2, /*width=*/16, /*height=*/16));
  constexpr uint32_t kTexSize = 4;
  const uint8_t kRed[] = {255u, 0u, 0u, 255u};
  const uint8_t kGreen[] = {0u, 255u, 0u, 255u};
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/0, kTexSize, kTexSize, kRed);
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/1, kTexSize, kTexSize, kGreen);

  const ImageMetadata meta_0 = {.collection_id = client_col.id,
                                .identifier = allocation::GenerateUniqueImageId(),
                                .vmo_index = 0,
                                .width = kTexSize,
                                .height = kTexSize};
  const ImageMetadata meta_1 = {.collection_id = client_col.id,
                                .identifier = allocation::GenerateUniqueImageId(),
                                .vmo_index = 1,
                                .width = kTexSize,
                                .height = kTexSize};

  fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> res_0 =
      fit::error(ImportImageError::kGpuImportFailed);
  fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> res_1 =
      fit::error(ImportImageError::kGpuImportFailed);
  std::latch start_gate(2);
  std::thread t0([&] {
    start_gate.arrive_and_wait();
    res_0 =
        renderer_->CreateGpuImage(meta_0, *client_col.gpu_collection, client_col.per_buffer_bytes);
  });
  std::thread t1([&] {
    start_gate.arrive_and_wait();
    res_1 =
        renderer_->CreateGpuImage(meta_1, *client_col.gpu_collection, client_col.per_buffer_bytes);
  });
  t0.join();
  t1.join();
  ASSERT_TRUE(res_0.is_ok());
  ASSERT_TRUE(res_1.is_ok());

  auto imported_collection = MakeGpuOnlyCollection(client_col);
  auto img_0 = MakeReadyImage(meta_0, imported_collection, std::move(res_0.value()),
                              ImageReadinessPolicy::kOptimistic);
  auto img_1 = MakeReadyImage(meta_1, imported_collection, std::move(res_1.value()),
                              ImageReadinessPolicy::kOptimistic);

  const std::vector<ResolvedLayer> layers = {
      MakeImageLayer(img_0.get(), 0.f, 0.f, 4.f, 4.f),
      MakeImageLayer(img_1.get(), 8.f, 0.f, 4.f, 4.f),
  };
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();

  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x < 4 && y < 4) {
      EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
    } else if (x >= 8 && x < 12 && y < 4) {
      EXPECT_EQ(pixel, glm::ivec4(0, 255, 0, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });
}

VK_TEST_F(VkRendererGpuSlotTest, CreateGpuImageImportsAndRenders1x1Image) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer());
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget());

  // Vulkan's memory requirements for a 1x1 image can exceed sysmem's `size_bytes` (e.g. 256 vs 64
  // bytes on Intel and Lavapipe). The import must succeed because the image still fits in the VMO.
  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/1, /*width=*/1, /*height=*/1));
  EXPECT_EQ(client_col.per_buffer_bytes % zx_system_get_page_size(), 0u);
  EXPECT_GE(client_col.per_buffer_bytes,
            client_col.info.settings()->buffer_settings()->size_bytes().value());
  const uint8_t kRed[] = {255u, 0u, 0u, 255u};
  FillSolidRgbaBuffer(client_col.info, /*vmo_index=*/0, /*width=*/1, /*height=*/1, kRed);

  const ImageMetadata meta = {.collection_id = client_col.id,
                              .identifier = allocation::GenerateUniqueImageId(),
                              .vmo_index = 0,
                              .width = 1,
                              .height = 1};
  auto res =
      renderer_->CreateGpuImage(meta, *client_col.gpu_collection, client_col.per_buffer_bytes);
  ASSERT_TRUE(res.is_ok()) << "error " << static_cast<uint32_t>(res.error_value());

  auto imported_collection = MakeGpuOnlyCollection(client_col);
  auto img = MakeReadyImage(meta, imported_collection, std::move(res.value()));

  const std::vector<ResolvedLayer> layers = {MakeImageLayer(img.get(), 0.f, 0.f, 4.f, 4.f)};
  renderer_->Render(render_target_, layers, {});
  renderer_->WaitIdle();

  ForEachLinearTargetPixel([&](uint32_t x, uint32_t y, glm::ivec4 pixel) {
    if (x < 4 && y < 4) {
      EXPECT_EQ(pixel, glm::ivec4(255, 0, 0, 255));
    } else {
      EXPECT_EQ(pixel, glm::ivec4(0, 0, 0, 0));
    }
  });
}

VK_TEST_F(VkRendererGpuSlotTest, CreateGpuImageWrapsAndRendersNv12WithYuvSampler) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  // TODO(https://fxbug.dev/321072153): Enable on SoftwareGpu once Lavapipe supports multiplane YUV
  // images.
  SKIP_TEST_IF_ESCHER_USES_DEVICE(SoftwareGpu);
  ASSERT_TRUE(InitRenderer());

  constexpr uint32_t kDim = 32;
  ASSERT_NO_FATAL_FAILURE(SetupRenderTarget(kDim, kDim));

  AllocatedClientCollection yuv_col;
  ASSERT_NO_FATAL_FAILURE(AllocateClientCollection(&yuv_col, /*image_count=*/1, kDim, kDim,
                                                   fuchsia_images2::PixelFormat::kNv12));

  constexpr uint32_t kNumPixels = kDim * kDim;
  const uint8_t kFuchsiaYuvValues[] = {110u, 192u, 192u};
  const uint8_t kFuchsiaRgbaValues[] = {228u, 68u, 246u, 255u};
  MapHostPointer(yuv_col.info, /*vmo_index=*/0, HostPointerAccessMode::kWriteOnly,
                 [&](uint8_t* vmo_host, uint32_t /*num_bytes*/) {
                   for (uint32_t i = 0; i < kNumPixels; ++i) {
                     vmo_host[i] = kFuchsiaYuvValues[0];
                   }
                   for (uint32_t i = kNumPixels; i < kNumPixels + kNumPixels / 2; i += 2) {
                     vmo_host[i] = kFuchsiaYuvValues[1];
                     vmo_host[i + 1] = kFuchsiaYuvValues[2];
                   }
                 });

  const ImageMetadata yuv_meta = {.collection_id = yuv_col.id,
                                  .identifier = allocation::GenerateUniqueImageId(),
                                  .vmo_index = 0,
                                  .width = kDim,
                                  .height = kDim};
  auto slot_res =
      renderer_->CreateGpuImage(yuv_meta, *yuv_col.gpu_collection, yuv_col.per_buffer_bytes);
  ASSERT_TRUE(slot_res.is_ok());

  auto imported_collection = MakeGpuOnlyCollection(yuv_col);
  auto yuv_image = MakeReadyImage(yuv_meta, imported_collection, std::move(slot_res.value()),
                                  ImageReadinessPolicy::kOptimistic);

  const ResolvedLayer yuv_layer =
      MakeImageLayer(yuv_image.get(), 0.f, 0.f, static_cast<float>(kDim), static_cast<float>(kDim));
  renderer_->Render(render_target_, std::span<const ResolvedLayer>(&yuv_layer, 1), {});
  renderer_->WaitIdle();

  MapHostPointer(target_info_, render_target_.vmo_index, HostPointerAccessMode::kReadOnly,
                 [&](const uint8_t* vmo_host, uint32_t /*num_bytes*/) {
                   const uint32_t target_stride =
                       utils::GetPixelsPerRow(target_info_.settings().value(), kDim);
                   for (uint32_t y = 0; y < kDim; ++y) {
                     for (uint32_t x = 0; x < kDim; ++x) {
                       SCOPED_TRACE(::testing::Message() << "x=" << x << " y=" << y);
                       EXPECT_EQ(GetPixel(vmo_host, target_stride, x, y),
                                 glm::ivec4(kFuchsiaRgbaValues[0], kFuchsiaRgbaValues[1],
                                            kFuchsiaRgbaValues[2], kFuchsiaRgbaValues[3]));
                     }
                   }
                 });
}

// Repro for b/590424391: weak sysmem BufferCollection whose strong VMOs are dropped after
// allocation succeeds, before `CreateGpuImage()` runs (both before and after properties are
// cached).
VK_TEST_F(VkRendererGpuSlotTest, WeakCollectionStrongVmosDroppedBeforeCreateGpuImage) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer(/*use_protected_memory=*/false, /*prewarm_pipelines=*/false));

  constexpr uint32_t kDim = 16;

  auto make_weak_allocated_collection =
      [&](uint32_t image_count, AllocatedClientCollection* out,
          fidl::SyncClient<fuchsia_sysmem2::BufferCollection>* weak_observer_out) {
        out->id = allocation::GenerateUniqueBufferCollectionId();
        auto [dup_token, local_token] = SysmemTokens::Create(sysmem_allocator_);
        ASSERT_TRUE(dup_token.is_valid());
        ASSERT_TRUE(local_token.is_valid());

        // Mirror Android gralloc/composer_client: mark Scenic's token weak + weak-ok for child
        // nodes, and duplicate a sibling weak observer so we can wait deterministically for
        // sysmem's `FailRootNode()` to close weak channels after strong VMOs drop.
        fidl::SyncClient<fuchsia_sysmem2::BufferCollectionToken> weak_token(std::move(dup_token));
        ASSERT_TRUE(weak_token->SetWeak().is_ok());
        fuchsia_sysmem2::NodeSetWeakOkRequest weak_ok_req;
        weak_ok_req.for_child_nodes_also() = true;
        ASSERT_TRUE(weak_token->SetWeakOk(std::move(weak_ok_req)).is_ok());

        auto [obs_token_client, obs_token_server] =
            fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
        fuchsia_sysmem2::BufferCollectionTokenDuplicateRequest dup_req;
        dup_req.rights_attenuation_mask() = ZX_RIGHT_SAME_RIGHTS;
        dup_req.token_request() = std::move(obs_token_server);
        ASSERT_TRUE(weak_token->Duplicate(std::move(dup_req)).is_ok());
        ASSERT_TRUE(weak_token->Sync().is_ok());
        dup_token = weak_token.TakeClientEnd();

        auto [obs_col_client, obs_col_server] =
            fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
        fidl::Arena arena;
        auto bind_res = sysmem_allocator_.sync()->BindSharedCollection(
            fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
                .token(std::move(obs_token_client))
                .buffer_collection_request(std::move(obs_col_server))
                .Build());
        ASSERT_TRUE(bind_res.ok());
        *weak_observer_out =
            fidl::SyncClient<fuchsia_sysmem2::BufferCollection>(std::move(obs_col_client));
        ASSERT_TRUE((*weak_observer_out)->SetConstraints({}).is_ok());

        auto gpu_collection_result = renderer_->CreateGpuCollection(out->id, std::move(dup_token));
        ASSERT_TRUE(gpu_collection_result.is_ok());
        out->gpu_collection = std::move(gpu_collection_result.value());

        auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
        out->collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
            sysmem_allocator_, std::move(local_token), image_count, kDim, kDim,
            std::move(buffer_usage), fuchsia_images2::PixelFormat::kR8G8B8A8,
            std::make_optional(std::move(memory_constraints)),
            std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
        ASSERT_TRUE(out->collection_ptr.is_valid());

        auto wait_result = out->collection_ptr->WaitForAllBuffersAllocated();
        ASSERT_TRUE(wait_result.is_ok());
        out->info = std::move(wait_result->buffer_collection_info().value());
        out->per_buffer_bytes = out->info.settings()->buffer_settings()->raw_vmo_size().value();
      };

  auto drop_strong_vmos_and_wait_closed =
      [](AllocatedClientCollection& col,
         fidl::SyncClient<fuchsia_sysmem2::BufferCollection>& weak_observer) {
        ASSERT_TRUE(col.collection_ptr->Release().is_ok());
        col.collection_ptr = {};
        col.info = {};
        // Wait deterministically for sysmem to observe `ZX_VMO_ZERO_CHILDREN` and close weak
        // collection channels via `FailRootNode()`.
        zx_signals_t observed = 0;
        ASSERT_EQ(weak_observer.client_end().channel().wait_one(
                      ZX_CHANNEL_PEER_CLOSED, zx::deadline_after(zx::sec(5)), &observed),
                  ZX_OK);
        EXPECT_TRUE((observed & ZX_CHANNEL_PEER_CLOSED) != 0);
      };

  // Case A: Drop all strong VMOs + close strong BufferCollection before the FIRST
  // `CreateGpuImage()` on this collection -> hits `vkGetBufferCollectionPropertiesFUCHSIA`
  // failure (`ErrorOutOfHostMemory` on PowerVR).
  {
    AllocatedClientCollection col;
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> weak_observer;
    ASSERT_NO_FATAL_FAILURE(
        make_weak_allocated_collection(/*image_count=*/1, &col, &weak_observer));
    ASSERT_NO_FATAL_FAILURE(drop_strong_vmos_and_wait_closed(col, weak_observer));

    const ImageMetadata meta = {.collection_id = col.id,
                                .identifier = allocation::GenerateUniqueImageId(),
                                .vmo_index = 0,
                                .width = kDim,
                                .height = kDim};
    auto res = renderer_->CreateGpuImage(meta, *col.gpu_collection, col.per_buffer_bytes);
    EXPECT_TRUE(res.is_error());
    if (res.is_error()) {
      EXPECT_EQ(res.error_value(), ImportImageError::kGpuImportFailed);
    }
  }

  // Case B: Import vmo_index 0 while strong VMOs are alive (caching `vk_collection.properties`),
  // then drop strong VMOs before importing vmo_index 1 -> hits `vkAllocateMemory` failure
  // (`ErrorUnknown` on PowerVR).
  // Skip on CPU/Lavapipe (`SoftwareGpu`): Lavapipe's `lvp_image_create()` leaks its `vk_image`
  // allocation when `lvp_image_params_from_buffer_collection()` fails on a closed collection
  // (`third_party/mesa-migrating/src/src/gallium/frontends/lavapipe/lvp_image.c:222-223`),
  // tripping LeakSanitizer on ASan bots.
  if (escher_->vk_physical_device().getProperties().deviceType != vk::PhysicalDeviceType::eCpu) {
    AllocatedClientCollection col;
    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> weak_observer;
    ASSERT_NO_FATAL_FAILURE(
        make_weak_allocated_collection(/*image_count=*/2, &col, &weak_observer));

    const ImageMetadata meta0 = {.collection_id = col.id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kDim,
                                 .height = kDim};
    auto res0 = renderer_->CreateGpuImage(meta0, *col.gpu_collection, col.per_buffer_bytes);
    ASSERT_TRUE(res0.is_ok());

    ASSERT_NO_FATAL_FAILURE(drop_strong_vmos_and_wait_closed(col, weak_observer));

    const ImageMetadata meta1 = {.collection_id = col.id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 1,
                                 .width = kDim,
                                 .height = kDim};
    auto res1 = renderer_->CreateGpuImage(meta1, *col.gpu_collection, col.per_buffer_bytes);
    EXPECT_TRUE(res1.is_error());
    if (res1.is_error()) {
      EXPECT_EQ(res1.error_value(), ImportImageError::kGpuImportFailed);
    }
  }
}

VK_TEST_F(VkRendererGpuSlotTest, CreateGpuImageRejectsMemoryRequirementsExceedingPerBufferBytes) {
  SKIP_TEST_IF_ESCHER_USES_DEVICE(VirtualGpu);
  ASSERT_TRUE(InitRenderer(/*use_protected_memory=*/false, /*prewarm_pipelines=*/false));

  constexpr uint32_t kWidth = 16;
  constexpr uint32_t kHeight = 16;
  AllocatedClientCollection client_col;
  ASSERT_NO_FATAL_FAILURE(
      AllocateClientCollection(&client_col, /*image_count=*/1, kWidth, kHeight));

  auto& dispatch_loader =
      const_cast<vk::detail::DispatchLoaderDynamic&>(escher_->device()->dispatch_loader());

  const ImageMetadata meta = {.collection_id = client_col.id,
                              .identifier = allocation::GenerateUniqueImageId(),
                              .vmo_index = 0,
                              .width = kWidth,
                              .height = kHeight};

  // Observe the driver's real `vkGetImageMemoryRequirements().size` for this image.
  uint64_t actual_mem_req_size = 0;
  {
    ScopedGetImageMemoryRequirementsHook observe_hook(dispatch_loader, std::nullopt,
                                                      &actual_mem_req_size);
    auto ok_res =
        renderer_->CreateGpuImage(meta, *client_col.gpu_collection, client_col.per_buffer_bytes);
    ASSERT_TRUE(ok_res.is_ok()) << "error " << static_cast<uint32_t>(ok_res.error_value());
    EXPECT_NE(ok_res.value(), nullptr);
  }
  ASSERT_GT(actual_mem_req_size, 1u);
  ASSERT_LE(actual_mem_req_size, client_col.per_buffer_bytes);

  // Without inflating `memory_requirements.size`, the real VMO fits the image so
  // `vkAllocateMemory()` would succeed if reached. Passing `actual_mem_req_size - 1` proves the
  // pre-`vkAllocateMemory()` guard rejects it with `kImageTooLarge`.
  {
    auto under_limit =
        renderer_->CreateGpuImage(meta, *client_col.gpu_collection, actual_mem_req_size - 1);
    ASSERT_TRUE(under_limit.is_error());
    EXPECT_EQ(under_limit.error_value(), ImportImageError::kImageTooLarge);
  }

  // Inflating `vkGetImageMemoryRequirements().size` past `client_col.per_buffer_bytes` is also
  // rejected with `kImageTooLarge`.
  {
    ScopedGetImageMemoryRequirementsHook inflate_hook(dispatch_loader,
                                                      client_col.per_buffer_bytes + 1);
    auto res =
        renderer_->CreateGpuImage(meta, *client_col.gpu_collection, client_col.per_buffer_bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value(), ImportImageError::kImageTooLarge);
  }

  // With the normal `vkGetImageMemoryRequirements()` restored, the exact boundary
  // `actual_mem_req_size` succeeds.
  auto exact_limit =
      renderer_->CreateGpuImage(meta, *client_col.gpu_collection, actual_mem_req_size);
  ASSERT_TRUE(exact_limit.is_ok()) << "error " << static_cast<uint32_t>(exact_limit.error_value());
  EXPECT_NE(exact_limit.value(), nullptr);
}

TEST(NullRendererGpuSlotTest, CreateGpuCollectionCreateGpuImageAndRenderErrorAndReadyPaths) {
  async::TestLoop loop;
  utils::ScopedThreadDispatcherSetter dispatcher_setter(loop.dispatcher(), loop.dispatcher());

  NullRenderer renderer;

  // `CreateGpuCollection()` invalid ID, invalid token, and valid token.
  auto [dup_for_bad_id, server_for_bad_id] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  auto bad_id = renderer.CreateGpuCollection(allocation::kInvalidId, std::move(dup_for_bad_id));
  ASSERT_TRUE(bad_id.is_error());
  EXPECT_EQ(bad_id.error_value(), ImportImageError::kCollectionFailed);

  auto bad_token =
      renderer.CreateGpuCollection(allocation::GenerateUniqueBufferCollectionId(),
                                   fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken>{});
  ASSERT_TRUE(bad_token.is_error());
  EXPECT_EQ(bad_token.error_value(), ImportImageError::kCollectionFailed);

  const auto col_id = allocation::GenerateUniqueBufferCollectionId();
  auto [valid_client, valid_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  auto col_res = renderer.CreateGpuCollection(col_id, std::move(valid_client));
  ASSERT_TRUE(col_res.is_ok());
  ASSERT_NE(col_res.value(), nullptr);

  // Assert `CreateGpuCollection()` sent `Release()` on the token.
  fidl_message_header_t release_header{};
  uint32_t actual_bytes = 0;
  uint32_t actual_handles = 0;
  EXPECT_EQ(valid_server.channel().read(0, &release_header, nullptr, sizeof(release_header), 0,
                                        &actual_bytes, &actual_handles),
            ZX_OK);
  EXPECT_GE(actual_bytes, sizeof(fidl_message_header_t));
  EXPECT_EQ(release_header.ordinal, fuchsia_sysmem2::BufferCollectionToken::Release::kOrdinal);

  // An unwriteable token causes `Release()` to fail.
  auto [bad_client, bad_server] = fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  zx::channel unwriteable_channel;
  ASSERT_EQ(bad_client.channel().replace(ZX_RIGHT_READ, &unwriteable_channel), ZX_OK);
  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> unwriteable_token(
      std::move(unwriteable_channel));
  auto bad_status_res = renderer.CreateGpuCollection(allocation::GenerateUniqueBufferCollectionId(),
                                                     std::move(unwriteable_token));
  ASSERT_TRUE(bad_status_res.is_error());
  EXPECT_EQ(bad_status_res.error_value(), ImportImageError::kCollectionFailed);

  const ImageMetadata valid_meta = {.collection_id = col_id,
                                    .identifier = allocation::GenerateUniqueImageId(),
                                    .vmo_index = 0,
                                    .width = 8,
                                    .height = 8};

  // Test invalid metadata checks one field at a time.
  const struct {
    const char* name;
    ImageMetadata meta;
  } invalid_meta_cases[] = {
      {"invalid_collection_id",
       {.collection_id = allocation::kInvalidId,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 8,
        .height = 8}},
      {"invalid_identifier",
       {.collection_id = col_id,
        .identifier = allocation::kInvalidImageId,
        .vmo_index = 0,
        .width = 8,
        .height = 8}},
      {"zero_width",
       {.collection_id = col_id,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 0,
        .height = 8}},
      {"zero_height",
       {.collection_id = col_id,
        .identifier = valid_meta.identifier,
        .vmo_index = 0,
        .width = 8,
        .height = 0}},
  };
  for (const auto& test_case : invalid_meta_cases) {
    SCOPED_TRACE(test_case.name);
    auto bad_meta_res = renderer.CreateGpuImage(test_case.meta, *col_res.value(),
                                                /*per_buffer_bytes=*/4096);
    ASSERT_TRUE(bad_meta_res.is_error());
    EXPECT_EQ(bad_meta_res.error_value(), ImportImageError::kGpuImportFailed);
  }

  auto zero_bytes = renderer.CreateGpuImage(valid_meta, *col_res.value(), /*per_buffer_bytes=*/0);
  ASSERT_TRUE(zero_bytes.is_error());
  EXPECT_EQ(zero_bytes.error_value(), ImportImageError::kImageTooLarge);

  auto img_res = renderer.CreateGpuImage(valid_meta, *col_res.value(), /*per_buffer_bytes=*/4096);
  ASSERT_TRUE(img_res.is_ok());
  ASSERT_NE(img_res.value(), nullptr);

  // `Render()` on `kReady` and `kFailed` layers (both with and without `omitted_layer_counts`).
  auto imported_collection = std::make_shared<ImportedCollection>(col_id);
  ImageImportTestPeer::SetGpuCollection(*imported_collection, std::move(col_res.value()));
  ImageImportTestPeer::SetCollectionState(
      *imported_collection, ImportedCollection::State::kGpuOnly,
      fuchsia_hardware_display_types::wire::kImageTilingTypeLinear, 4096);

  auto ready_image = std::make_shared<ImportedImage>(valid_meta, ImageReadinessPolicy::kOptimistic,
                                                     nullptr, nullptr);
  ImageImportTestPeer::SetCollection(*ready_image, imported_collection);
  ImageImportTestPeer::SetReadyGpuImage(*ready_image, std::move(img_res.value()));

  auto failed_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = col_id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 8,
                    .height = 8},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*failed_image);

  auto disarm = fit::defer([&] {
    ImageImportTestPeer::ClearForDestruction(*failed_image);
    ImageImportTestPeer::ClearForDestruction(*ready_image);
    ImageImportTestPeer::ClearCollectionForDestruction(*imported_collection);
  });

  const std::vector<ResolvedLayer> layers = {
      ResolvedLayer{
          .geometry =
              SrcToDest(types::RectangleF({.x = 0.f, .y = 0.f, .width = 8.f, .height = 8.f})),
          .content = ResolvedLayer::ImageContent{
              .image_id = ready_image->id(),
              .width = 8,
              .height = 8,
              .image = ready_image.get(),
          },
      },
      ResolvedLayer{
          .geometry =
              SrcToDest(types::RectangleF({.x = 8.f, .y = 0.f, .width = 8.f, .height = 8.f})),
          .content = ResolvedLayer::ImageContent{
              .image_id = failed_image->id(),
              .width = 8,
              .height = 8,
              .image = failed_image.get(),
          },
      },
  };
  EXPECT_FALSE(renderer.RequiresRenderInProtected(layers));
  EXPECT_FALSE(ready_image->gpu_image()->WasSampled());

  zx::event release_fence;
  ASSERT_EQ(zx::event::create(0, &release_fence), ZX_OK);
  OmittedLayerTracker::ReasonCounts counts{};
  renderer.Render(
      ImageMetadata{}, layers,
      {.release_fences = std::span<zx::event>(&release_fence, 1), .omitted_layer_counts = &counts});
  EXPECT_EQ(counts[OmittedLayerTracker::ReasonIndex(OmittedLayerReason::kGpuImportFailed)], 1u);
  EXPECT_FALSE(failed_image->ClaimGpuOmissionLog());
  EXPECT_EQ(release_fence.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr), ZX_OK);
  EXPECT_TRUE(ready_image->gpu_image()->WasSampled());

  // Default `RenderArgs{}` leaves `omitted_layer_counts` null and must not crash.
  renderer.Render(ImageMetadata{}, layers, {});
}

TEST(NullRendererGpuSlotTest, RenderSkipsReleasedGpuImageWithoutCounting) {
  async::TestLoop loop;
  utils::ScopedThreadDispatcherSetter dispatcher_setter(loop.dispatcher(), loop.dispatcher());

  NullRenderer null_renderer;
  const auto col_id = allocation::GenerateUniqueBufferCollectionId();
  auto [valid_client, valid_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  auto col_res = null_renderer.CreateGpuCollection(col_id, std::move(valid_client));
  ASSERT_TRUE(col_res.is_ok());

  const ImageMetadata valid_meta = {.collection_id = col_id,
                                    .identifier = allocation::GenerateUniqueImageId(),
                                    .vmo_index = 0,
                                    .width = 4,
                                    .height = 4};
  const ImageMetadata released_ready_meta = {.collection_id = col_id,
                                             .identifier = allocation::GenerateUniqueImageId(),
                                             .vmo_index = 1,
                                             .width = 4,
                                             .height = 4};
  auto valid_slot =
      null_renderer.CreateGpuImage(valid_meta, *col_res.value(), /*per_buffer_bytes=*/4096);
  ASSERT_TRUE(valid_slot.is_ok());
  auto released_ready_slot = null_renderer.CreateGpuImage(released_ready_meta, *col_res.value(),
                                                          /*per_buffer_bytes=*/4096);
  ASSERT_TRUE(released_ready_slot.is_ok());

  auto imported_collection = std::make_shared<ImportedCollection>(col_id);
  ImageImportTestPeer::SetGpuCollection(*imported_collection, std::move(col_res.value()));
  ImageImportTestPeer::SetCollectionState(
      *imported_collection, ImportedCollection::State::kGpuOnly,
      fuchsia_hardware_display_types::wire::kImageTilingTypeLinear, 4096);

  auto valid_image = std::make_shared<ImportedImage>(valid_meta, ImageReadinessPolicy::kOptimistic,
                                                     nullptr, nullptr);
  ImageImportTestPeer::SetCollection(*valid_image, imported_collection);
  ImageImportTestPeer::SetReadyGpuImage(*valid_image, std::move(valid_slot.value()));

  auto cleared_image = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = col_id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::ClearForDestruction(*cleared_image);

  auto gpu_released_only = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = col_id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetWord(*gpu_released_only, ImportWord{.display = ImportState::kReleased,
                                                              .gpu = ImportState::kReleased,
                                                              .released = false,
                                                              .allocated = true});

  auto released_while_ready = std::make_shared<ImportedImage>(
      released_ready_meta, ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetCollection(*released_while_ready, imported_collection);
  ImageImportTestPeer::SetReadyGpuImage(*released_while_ready,
                                        std::move(released_ready_slot.value()));
  ImportWord released_ready_word = released_while_ready->word();
  released_ready_word.released = true;
  ImageImportTestPeer::SetWord(*released_while_ready, released_ready_word);

  auto released_while_queued = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = col_id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetWord(*released_while_queued, ImportWord{.display = ImportState::kQueued,
                                                                  .gpu = ImportState::kQueued,
                                                                  .released = true,
                                                                  .allocated = false});

  auto released_while_failed = std::make_shared<ImportedImage>(
      ImageMetadata{.collection_id = col_id,
                    .identifier = allocation::GenerateUniqueImageId(),
                    .vmo_index = 0,
                    .width = 4,
                    .height = 4},
      ImageReadinessPolicy::kOptimistic, nullptr, nullptr);
  ImageImportTestPeer::SetGpuFailed(*released_while_failed);
  ImportWord released_failed_word = released_while_failed->word();
  released_failed_word.released = true;
  ImageImportTestPeer::SetWord(*released_while_failed, released_failed_word);

  auto disarm = fit::defer([&] {
    ImageImportTestPeer::ClearForDestruction(*released_while_failed);
    ImageImportTestPeer::ClearForDestruction(*released_while_ready);
    ImageImportTestPeer::ClearForDestruction(*valid_image);
    ImageImportTestPeer::ClearCollectionForDestruction(*imported_collection);
  });

  const auto make_layer = [](ImportedImage* image, float x) {
    return ResolvedLayer{
        .geometry = SrcToDest(types::RectangleF({.x = x, .y = 0.f, .width = 4.f, .height = 4.f})),
        .blend_mode = BlendMode::kReplace(),
        .content = ResolvedLayer::ImageContent{
            .image_id = image->id(),
            .width = 4,
            .height = 4,
            .image = image,
        },
    };
  };

  const std::vector<ResolvedLayer> layers = {
      make_layer(cleared_image.get(), 0.f),          make_layer(gpu_released_only.get(), 4.f),
      make_layer(released_while_ready.get(), 8.f),   make_layer(valid_image.get(), 12.f),
      make_layer(released_while_queued.get(), 16.f), make_layer(released_while_failed.get(), 20.f),
  };
  EXPECT_FALSE(null_renderer.RequiresRenderInProtected(layers));

  OmittedLayerTracker::ReasonCounts null_counts{};
  null_renderer.Render(ImageMetadata{}, layers, {.omitted_layer_counts = &null_counts});
  EXPECT_THAT(null_counts, ::testing::Each(0u));
  EXPECT_TRUE(valid_image->gpu_image()->WasSampled());
  EXPECT_FALSE(released_while_ready->gpu_image()->WasSampled());
}

VK_TEST_F(VulkanRendererTest, CreateGpuCollectionOptsInToOplockAndRevokesOnDestroy) {
  // Runs without a thread-default dispatcher (`async_get_default_dispatcher() == nullptr`),
  // verifying that `VkRenderer::CreateGpuCollection()` does not require one for oplock opt-in.
  ASSERT_EQ(async_get_default_dispatcher(), nullptr);

  auto [escher, renderer] = CreateEscherAndRenderer();
  ASSERT_NE(renderer, nullptr);

  class FakeOplockTokenServer final
      : public fidl::testing::TestBase<fuchsia_sysmem2::BufferCollectionToken> {
   public:
    void NotImplemented_(const std::string& name, fidl::CompleterBase& /*completer*/) override {
      ADD_FAILURE() << "Unexpected BufferCollectionToken method: " << name;
    }
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_sysmem2::BufferCollectionToken> metadata,
        fidl::UnknownMethodCompleter::Sync& /*completer*/) override {
      ADD_FAILURE() << "Unexpected unknown BufferCollectionToken ordinal: "
                    << metadata.method_ordinal;
    }

    void OptInToConstraintsOplock(OptInToConstraintsOplockRequest& request,
                                  OptInToConstraintsOplockCompleter::Sync& /*completer*/) override {
      ++opt_in_count_;
      if (auto& server_end = request.server_end();
          server_end.has_value() && server_end->is_valid()) {
        peer_ = std::move(*server_end);
      }
    }

    size_t opt_in_count() const { return opt_in_count_; }
    zx::eventpair TakePeer() { return std::move(peer_); }

   private:
    size_t opt_in_count_ = 0;
    zx::eventpair peer_;
  };

  struct HookState {
    zx::unowned_channel server_channel;
    bool called = false;
    bool opt_in_queued_before_vulkan = false;
  };
  static HookState* active_hook_state = nullptr;

  struct ScopedCreateBufferCollectionHook {
    vk::detail::DispatchLoaderDynamic& loader;
    PFN_vkCreateBufferCollectionFUCHSIA original;
    ScopedCreateBufferCollectionHook(vk::detail::DispatchLoaderDynamic& l,
                                     PFN_vkCreateBufferCollectionFUCHSIA replacement)
        : loader(l), original(l.vkCreateBufferCollectionFUCHSIA) {
      loader.vkCreateBufferCollectionFUCHSIA = replacement;
    }
    ~ScopedCreateBufferCollectionHook() { loader.vkCreateBufferCollectionFUCHSIA = original; }
  };

  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  HookState hook_state{.server_channel = server_end.channel().borrow()};
  {
    active_hook_state = &hook_state;
    auto clear_hook_state = fit::defer([] { active_hook_state = nullptr; });
    auto& dispatch_loader =
        const_cast<vk::detail::DispatchLoaderDynamic&>(escher->device()->dispatch_loader());
    ScopedCreateBufferCollectionHook hook(
        dispatch_loader,
        [](VkDevice /*device*/, const VkBufferCollectionCreateInfoFUCHSIA* pCreateInfo,
           const VkAllocationCallbacks* /*pAllocator*/,
           VkBufferCollectionFUCHSIA* pCollection) -> VkResult {
          if (active_hook_state != nullptr) {
            active_hook_state->called = true;
            active_hook_state->opt_in_queued_before_vulkan =
                active_hook_state->server_channel->wait_one(
                    ZX_CHANNEL_READABLE, zx::time::infinite_past(), nullptr) == ZX_OK;
          }
          if (pCreateInfo && pCreateInfo->collectionToken != ZX_HANDLE_INVALID) {
            zx_handle_close(pCreateInfo->collectionToken);
          }
          if (pCollection) {
            *pCollection = VK_NULL_HANDLE;
          }
          return VK_ERROR_INITIALIZATION_FAILED;
        });

    auto result = renderer->CreateGpuCollection(allocation::GenerateUniqueBufferCollectionId(),
                                                std::move(client_end));
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ImportImageError::kCollectionFailed);
  }

  ASSERT_TRUE(hook_state.called);
  EXPECT_TRUE(hook_state.opt_in_queued_before_vulkan);

  async::Loop server_loop(&kAsyncLoopConfigNeverAttachToThread);
  FakeOplockTokenServer token_server;
  fidl::ServerBinding<fuchsia_sysmem2::BufferCollectionToken> binding(
      server_loop.dispatcher(), std::move(server_end), &token_server, fidl::kIgnoreBindingClosure);
  ASSERT_EQ(server_loop.RunUntilIdle(), ZX_OK);

  EXPECT_EQ(token_server.opt_in_count(), 1u);
  zx::eventpair peer = token_server.TakePeer();
  ASSERT_TRUE(peer.is_valid());
  zx_signals_t observed = 0;
  EXPECT_EQ(peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
            ZX_ERR_TIMED_OUT);

  // Destroying `VkRenderer` closes its revocation token, signaling `ZX_EVENTPAIR_PEER_CLOSED`.
  renderer.reset();
  EXPECT_EQ(peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed), ZX_OK);
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);
}

VK_TEST_F(VulkanRendererTest, CreateGpuCollectionActivatesRealSysmemOplockAndRevokesOnDestroy) {
  // TODO(https://fxbug.dev/598473589): Gate to VirtualGpu (Gfxstream) until sysmem's
  // `has_extent_dependent_constraints()` supports Lavapipe (`min_bytes_per_row > 0`) and Turnip
  // (`min_bytes_per_row > 0` + 32-aligned height), and hardware ICD constraints are validated.
  if (!escher::test::GlobalEscherUsesVirtualGpu()) {
    GTEST_SKIP() << "Real sysmem oplock activation with VkRenderer currently requires VirtualGpu "
                    "(Gfxstream); see https://fxbug.dev/598473589.";
  }

  async::TestLoop loop;
  auto [escher, renderer] = CreateEscherAndRenderer();
  ASSERT_NE(renderer, nullptr);
  auto sysmem_allocator = CreateSysmemAllocatorClient(loop.dispatcher());

  auto tokens = flatland::SysmemTokens::Create(sysmem_allocator);
  ASSERT_TRUE(tokens.local_token.is_valid());
  ASSERT_TRUE(tokens.dup_token.is_valid());

  auto [oplock_client, oplock_server] =
      fidl::Endpoints<fuchsia_sysmem2::ConstraintsOplock>::Create();
  {
    fidl::Arena arena;
    fidl::OneWayStatus attach_status =
        fidl::WireCall(tokens.dup_token)
            ->AttachSpeculativeOplock(
                fuchsia_sysmem2::wire::BufferCollectionTokenAttachSpeculativeOplockRequest::Builder(
                    arena)
                    .oplock_request(std::move(oplock_server))
                    .Build());
    ASSERT_TRUE(attach_status.ok()) << attach_status.FormatDescription();
  }

  auto gpu_col = renderer->CreateGpuCollection(allocation::GenerateUniqueBufferCollectionId(),
                                               std::move(tokens.dup_token));
  ASSERT_TRUE(gpu_col.is_ok());

  auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
  auto collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
      sysmem_allocator, std::move(tokens.local_token), /*image_count=*/1, /*width=*/64,
      /*height=*/64, std::move(buffer_usage), fuchsia_images2::PixelFormat::kR8G8B8A8,
      std::make_optional(std::move(memory_constraints)),
      std::make_optional(fuchsia_images2::PixelFormatModifier::kLinear));
  ASSERT_TRUE(collection_ptr.is_valid());

  auto wait_result = collection_ptr->WaitForAllBuffersAllocated();
  ASSERT_TRUE(wait_result.is_ok()) << wait_result.error_value().FormatDescription();

  // Oplock stays open after allocation succeeds.
  ASSERT_TRUE(fidl::WireCall(oplock_client)->Sync().ok());

  // Destroying the GpuCollection alone must not revoke VkRenderer's oplock.
  gpu_col.value().reset();
  ASSERT_TRUE(fidl::WireCall(oplock_client)->Sync().ok());

  // Destroying VkRenderer closes its revocation eventpair, causing sysmem to close the oplock.
  renderer.reset();
  zx_signals_t observed = 0;
  EXPECT_EQ(
      oplock_client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed),
      ZX_OK);
  EXPECT_NE(observed & ZX_CHANNEL_PEER_CLOSED, 0u);

  (void)collection_ptr->Release();
}

}  // namespace flatland
