// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdint.h>

#define EXPORT __attribute__((__visibility__("default")))

// NOLINTNEXTLINE(misc-use-internal-linkage)
EXPORT uint32_t vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t* supported_version) { return 0; }

// NOLINTNEXTLINE(misc-use-internal-linkage)
EXPORT void vk_icdGetInstanceProcAddr(void* instance, const char* name) {}

// NOLINTNEXTLINE(misc-use-internal-linkage)
EXPORT void vk_icdGetPhysicalDeviceProcAddr(void* instance, const char* name) {}

// NOLINTNEXTLINE(misc-use-internal-linkage)
EXPORT void vk_icdInitializeOpenInNamespaceCallback(void* callback) {}
