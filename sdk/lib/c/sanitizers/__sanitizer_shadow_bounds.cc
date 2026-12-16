// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zircon-internal/unique-backtrace.h>
#include <zircon/compiler.h>

#include "shadow.h"

__EXPORT
sanitizer_shadow_bounds_t __sanitizer_shadow_bounds(void) {
#ifdef SHADOW_VMO_NAME
  return LIBC_NAMESPACE::shadow_bounds;
#else
  // This should never be called in the unsanitized runtime.
  // But it's still part of the ABI.
  __sanitizer_log_write(LIBC_NAMESPACE::kBadDepsMessage,
                        sizeof(LIBC_NAMESPACE::kBadDepsMessage) - 1);
  CRASH_WITH_UNIQUE_BACKTRACE();
#endif
}
