// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zircon-internal/unique-backtrace.h>
#include <zircon/compiler.h>
#include <zircon/syscalls.h>

#include "libc.h"
#include "shadow.h"

#ifdef SHADOW_VMO_NAME

NO_ASAN static void decommit_if_zero(uintptr_t page) {
  const uint64_t* ptr = reinterpret_cast<const uint64_t*>(page);
  for (size_t i = 0; i < _zx_system_get_page_size() / sizeof(uint64_t); i++) {
    if (ptr[i] != 0)
      return;
  }

  zx_status_t status = _zx_vmo_op_range(LIBC_NAMESPACE::shadow_vmo, ZX_VMO_OP_DECOMMIT,
                                        page - LIBC_NAMESPACE::shadow_bounds.shadow_base,
                                        _zx_system_get_page_size(), nullptr, 0);
  if (status != ZX_OK) {
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
}

#endif  // SHADOW_VMO_NAME

__EXPORT
NO_ASAN void __sanitizer_fill_shadow(uintptr_t base, size_t size, uint8_t value, size_t threshold) {
#ifdef SHADOW_VMO_NAME
  const uintptr_t shadow_base = base >> ASAN_SHADOW_SHIFT;
  if (shadow_base < LIBC_NAMESPACE::shadow_bounds.shadow_base) {
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
  const size_t shadow_size = size >> ASAN_SHADOW_SHIFT;
  const size_t kPageSize = _zx_system_get_page_size();
  if (!value && shadow_size >= threshold && shadow_size >= kPageSize) {
    // TODO(https://fxbug.dev/42117045): Handle shadow_size < zx_system_get_page_size().
    uintptr_t page_start = (shadow_base + kPageSize - 1) & -kPageSize;
    uintptr_t page_end = (shadow_base + shadow_size) & -kPageSize;
    // Memset the partial pages, and decommit them if they are zero-pages.
    if (page_start - shadow_base > 0) {
      __unsanitized_memset(reinterpret_cast<void*>(shadow_base), 0, page_start - shadow_base);
      decommit_if_zero(page_start - kPageSize);
    }

    if (shadow_base + shadow_size - page_end > 0) {
      __unsanitized_memset(reinterpret_cast<void*>(page_end), 0,
                           shadow_base + shadow_size - page_end);
      decommit_if_zero(page_end);
    }

    // Decommit the whole pages always, so the next time we use them we will get
    // fresh zero-pages.
    zx_status_t status = _zx_vmo_op_range(LIBC_NAMESPACE::shadow_vmo, ZX_VMO_OP_DECOMMIT,
                                          page_start - LIBC_NAMESPACE::shadow_bounds.shadow_base,
                                          page_end - page_start, nullptr, 0);
    if (status != ZX_OK) {
      CRASH_WITH_UNIQUE_BACKTRACE();
    }
  } else {
    __unsanitized_memset(reinterpret_cast<void*>(shadow_base), value, shadow_size);
  }
#else
  __sanitizer_log_write(LIBC_NAMESPACE::kBadDepsMessage,
                        sizeof(LIBC_NAMESPACE::kBadDepsMessage) - 1);
  CRASH_WITH_UNIQUE_BACKTRACE();
#endif
}
