// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS_SHADOW_H_
#define LIB_C_SANITIZERS_SHADOW_H_

#include <zircon/sanitizer.h>
#include <zircon/types.h>

#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

#if __has_feature(address_sanitizer)
#define ASAN_SHADOW_SHIFT 3
#define SHADOW_VMO_NAME "asan-shadow"
#elif __has_feature(hwaddress_sanitizer)
// This represents the granule size. For every 2^4 bytes of data, we will have one byte of shadow
// for recording the tag.
#define ASAN_SHADOW_SHIFT 4
#define SHADOW_VMO_NAME "hwasan-shadow"
#endif

inline constexpr char kBadDepsMessage[] =
    "module compiled with -fsanitize=[hw]address loaded in process without it";

// Shared shadow state defined in __asan_early_init.cc (in .data.rel.ro).
extern sanitizer_shadow_bounds_t shadow_bounds;
extern zx_handle_t shadow_vmo;

}  // namespace LIBC_NAMESPACE_DECL

#endif  // LIB_C_SANITIZERS_SHADOW_H_
