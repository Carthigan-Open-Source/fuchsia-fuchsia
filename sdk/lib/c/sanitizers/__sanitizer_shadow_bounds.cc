// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "__sanitizer_shadow_bounds.h"

#include <lib/zircon-internal/unique-backtrace.h>
#include <zircon/sanitizer.h>

#include "shadow-traits.h"
#include "shadow.h"
#include "src/__support/common.h"

namespace LIBC_NAMESPACE_DECL {

LLVM_LIBC_FUNCTION(sanitizer_shadow_bounds_t, __sanitizer_shadow_bounds, ()) {
  if constexpr (kHaveShadow) {
    return gShadowBounds;
  } else {
    // This should never be called in the unsanitized runtime.
    // But it's still part of the ABI.
    __sanitizer_log_write(kBadDepsMessage.data(), kBadDepsMessage.size());
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
}

}  // namespace LIBC_NAMESPACE_DECL
