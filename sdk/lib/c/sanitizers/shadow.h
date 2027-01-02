// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS_SHADOW_H_
#define LIB_C_SANITIZERS_SHADOW_H_

#include <zircon/sanitizer.h>
#include <zircon/types.h>

#include <string_view>

#include "../asm-linkage.h"
#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

inline constexpr std::string_view kBadDepsMessage =
    "module compiled with -fsanitize=[hw]address loaded in process without it";

// Shared shadow state defined in __asan_early_init.cc and referenced across
// hermetic basic_abi targets via asm linkage.
extern sanitizer_shadow_bounds_t gShadowBounds LIBC_ASM_LINKAGE_DECLARE(gShadowBounds);
extern zx_handle_t gShadowVmo LIBC_ASM_LINKAGE_DECLARE(gShadowVmo);

void SanitizerShadowEarlyInit() LIBC_ASM_LINKAGE_DECLARE(SanitizerShadowEarlyInit);

}  // namespace LIBC_NAMESPACE_DECL

// Legacy entry point called from musl's dynlink.c (defined only in shadow
// sanitizer builds).
extern "C" void __asan_early_init();

#endif  // LIB_C_SANITIZERS_SHADOW_H_
