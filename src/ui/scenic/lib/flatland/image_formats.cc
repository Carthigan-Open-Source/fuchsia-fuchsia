// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/image_formats.h"

#include <array>

namespace flatland {

namespace {

// This list includes some exotic formats based on product needs - for example, to prevent nasty
// gralloc errors in system logs. Entries are ordered by sysmem preference: `YV12` is placed after
// `I420` and `NV12` so multi-format clients (such as Android `YCBCR_420_888`) keep their existing
// preference order, while `YV12`-only clients (such as software video decoders) can negotiate
// `YV12` on Vulkan ICDs that support it. ICDs that do not support `YV12` skip the `YV12`
// constraint entry when setting buffer collection constraints.
constexpr std::array<VulkanSysmemFormat, 8> kSupportedClientImageFormats = {{
    {.vk_format = vk::Format::eR8G8B8A8Srgb},
    {.vk_format = vk::Format::eB8G8R8A8Srgb},
    {.vk_format = vk::Format::eA2B10G10R10UnormPack32},
    {.vk_format = vk::Format::eR8Unorm},
    {.vk_format = vk::Format::eG8B8R83Plane420Unorm},
    {.vk_format = vk::Format::eR5G6B5UnormPack16},
    {.vk_format = vk::Format::eG8B8R82Plane420Unorm},
    {
        .vk_format = vk::Format::eG8B8R83Plane420Unorm,
        .sysmem_pixel_format = fuchsia_images2::PixelFormat::kYv12,
    },
}};

constexpr std::array<VulkanSysmemFormat, 3> kSupportedClientYuvImageFormats = {{
    {.vk_format = vk::Format::eG8B8R83Plane420Unorm},
    {.vk_format = vk::Format::eG8B8R82Plane420Unorm},
    {
        .vk_format = vk::Format::eG8B8R83Plane420Unorm,
        .sysmem_pixel_format = fuchsia_images2::PixelFormat::kYv12,
    },
}};

}  // namespace

std::span<const VulkanSysmemFormat> SupportedClientImageFormats() {
  return kSupportedClientImageFormats;
}

std::span<const VulkanSysmemFormat> SupportedClientYuvImageFormats() {
  return kSupportedClientYuvImageFormats;
}

}  // namespace flatland
