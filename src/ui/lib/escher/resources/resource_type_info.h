// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_RESOURCES_RESOURCE_TYPE_INFO_H_
#define SRC_UI_LIB_ESCHER_RESOURCES_RESOURCE_TYPE_INFO_H_

#include <cstdint>

#include "src/ui/lib/escher/base/type_info.h"

namespace escher {

// All subclasses of Resource are represented here.
enum class ResourceType : uint32_t {
  // Abstract base classes.
  kResource = 1u,

  // Concrete subclasses.
  kImage = 1u << 2u,
  kImageView = 1u << 3u,
  kSampler = 1u << 4u,
  kTexture = 1u << 5u,
  kFramebuffer = 1u << 6u,
  kBuffer = 1u << 7u,
  kMesh = 1u << 8u,
  kRenderPass = 1u << 9u,
  kPipelineLayout = 1u << 10u,
  kShaderProgram = 1u << 11u,
  kFrame = 1u << 12u,

  // Resources defined in escher::impl namespace.
  kImplModelPipelineCache = 1u << 27u,
  kImplModelDisplayList = 1u << 28u,
  kImplDescriptorSetAllocation = 1u << 29u,
  kImplFramebuffer = 1u << 30u,
  kImplRenderPass = 1u << 31u,
};

using ResourceTypeInfo = TypeInfo<ResourceType>;

}  // namespace escher

#endif  // SRC_UI_LIB_ESCHER_RESOURCES_RESOURCE_TYPE_INFO_H_
