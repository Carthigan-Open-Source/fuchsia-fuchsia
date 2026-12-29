// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_FORMATS_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_FORMATS_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>

#include <span>

#include <vulkan/vulkan.hpp>

namespace flatland {

// Pairs a Vulkan image format with an optional explicit sysmem pixel format override. When
// `sysmem_pixel_format` is `fuchsia_images2::PixelFormat::kInvalid` (0),
// `VkImageFormatConstraintsInfoFUCHSIA::sysmemPixelFormat` is left unset so the Vulkan ICD selects
// its default sysmem mapping for `vk_format`. Set `sysmem_pixel_format` explicitly when multiple
// sysmem formats share one `vk::Format` (for example, `I420` and `YV12` both use
// `vk::Format::eG8B8R83Plane420Unorm`).
struct VulkanSysmemFormat {
  vk::Format vk_format = vk::Format::eUndefined;
  fuchsia_images2::PixelFormat sysmem_pixel_format = fuchsia_images2::PixelFormat::kInvalid;
};

// The full list of supported formats for client images, in sysmem preference order.
std::span<const VulkanSysmemFormat> SupportedClientImageFormats();

// Subset of `SupportedClientImageFormats()` containing only the YUV formats.
std::span<const VulkanSysmemFormat> SupportedClientYuvImageFormats();

// The list of supported vk::Formats for images that are used as render targets or readback targets
// for screenshots depend on the implementation details of the renderer. They are defined internally
// under renderer implementations, i.e. VkRenderer, NullRenderer.

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_FORMATS_H_
