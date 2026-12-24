// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/vk/vulkan_device_queues.h"

#include <algorithm>
#include <cstdint>

#include "src/ui/lib/escher/test/common/gtest_escher.h"

namespace {
using namespace escher;

using VulkanDeviceQueuesTest = escher::test::TestWithVkValidationLayer;

VulkanDeviceQueues::Params MakeBaseDeviceParams() {
  VulkanDeviceQueues::Params params;
  params.required_extension_names = {
      VK_KHR_MAINTENANCE1_EXTENSION_NAME,
      VK_KHR_BIND_MEMORY_2_EXTENSION_NAME,
      VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME,
  };
  params.flags = VulkanDeviceQueues::Params::kDisableQueueFilteringForPresent;
  return params;
}

uint32_t QueryMaintenance6MaxDescriptorCount(vk::PhysicalDevice physical_device) {
  vk::StructureChain<vk::PhysicalDeviceProperties2, vk::PhysicalDeviceMaintenance6Properties> props;
  physical_device.getProperties2(&props.get<vk::PhysicalDeviceProperties2>());
  return std::max(
      1u,
      props.get<vk::PhysicalDeviceMaintenance6Properties>().maxCombinedImageSamplerDescriptorCount);
}

VK_TEST_F(VulkanDeviceQueuesTest, MaxCombinedImageSamplerDescriptorCount) {
  EXPECT_EQ(VulkanDeviceQueues::Caps().max_combined_image_sampler_descriptor_count, 1u);

  VulkanInstancePtr instance =
      test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanInstance();
  ASSERT_TRUE(instance);

  // Without YCbCr enabled, `max_combined_image_sampler_descriptor_count` stays 1 even when
  // `VK_KHR_maintenance6` or Vulkan 1.4 is available.
  {
    VulkanDeviceQueues::Params params = MakeBaseDeviceParams();
    params.desired_extension_names.insert(VK_KHR_MAINTENANCE_6_EXTENSION_NAME);
    VulkanDeviceQueuesPtr device = VulkanDeviceQueues::New(instance, params);
    ASSERT_TRUE(device);
    EXPECT_EQ(VulkanDeviceQueues::Caps(device->vk_physical_device())
                  .max_combined_image_sampler_descriptor_count,
              1u);
    EXPECT_FALSE(device->caps().allow_ycbcr);
    EXPECT_EQ(device->caps().max_combined_image_sampler_descriptor_count, 1u);
  }

  // With YCbCr enabled and without `VK_KHR_maintenance6`, only Vulkan 1.4+ queries
  // `maxCombinedImageSamplerDescriptorCount`.
  {
    VulkanDeviceQueues::Params params = MakeBaseDeviceParams();
    params.desired_extension_names.insert(VK_KHR_SAMPLER_YCBCR_CONVERSION_EXTENSION_NAME);
    VulkanDeviceQueuesPtr device = VulkanDeviceQueues::New(instance, params);
    ASSERT_TRUE(device);
    EXPECT_FALSE(device->caps().extensions.contains(VK_KHR_MAINTENANCE_6_EXTENSION_NAME));

    const uint32_t max_api_version =
        std::min(device->vk_physical_device().getProperties().apiVersion, instance->api_version());
    const uint32_t expected =
        (device->caps().allow_ycbcr && max_api_version >= VK_API_VERSION_1_4)
            ? QueryMaintenance6MaxDescriptorCount(device->vk_physical_device())
            : 1u;
    EXPECT_EQ(device->caps().max_combined_image_sampler_descriptor_count, expected);
  }

  // With YCbCr and `VK_KHR_maintenance6` desired, `maxCombinedImageSamplerDescriptorCount` is
  // queried whenever Vulkan 1.4+ or Vulkan 1.1+ with `VK_KHR_maintenance6` is active.
  {
    VulkanDeviceQueues::Params params = MakeBaseDeviceParams();
    params.desired_extension_names.insert(VK_KHR_SAMPLER_YCBCR_CONVERSION_EXTENSION_NAME);
    params.desired_extension_names.insert(VK_KHR_MAINTENANCE_6_EXTENSION_NAME);
    VulkanDeviceQueuesPtr device = VulkanDeviceQueues::New(instance, params);
    ASSERT_TRUE(device);

    const uint32_t max_api_version =
        std::min(device->vk_physical_device().getProperties().apiVersion, instance->api_version());
    const bool has_maintenance6 =
        max_api_version >= VK_API_VERSION_1_4 ||
        (max_api_version >= VK_API_VERSION_1_1 &&
         device->caps().extensions.contains(VK_KHR_MAINTENANCE_6_EXTENSION_NAME));
    const uint32_t expected =
        (device->caps().allow_ycbcr && has_maintenance6)
            ? QueryMaintenance6MaxDescriptorCount(device->vk_physical_device())
            : 1u;
    EXPECT_EQ(device->caps().max_combined_image_sampler_descriptor_count, expected);
  }
}

}  // namespace
