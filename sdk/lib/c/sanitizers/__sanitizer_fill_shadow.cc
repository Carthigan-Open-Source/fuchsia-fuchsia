// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "__sanitizer_fill_shadow.h"

#include <lib/zircon-internal/unique-backtrace.h>
#include <zircon/sanitizer.h>
#include <zircon/syscalls.h>

#include <cstddef>
#include <cstdint>

#include "shadow-traits.h"
#include "shadow.h"
#include "src/__support/common.h"

namespace LIBC_NAMESPACE_DECL {
namespace {

template <bool = kHaveShadow>
void decommit_if_zero(uintptr_t page) {
  const uint64_t* ptr = reinterpret_cast<const uint64_t*>(page);
  for (size_t i = 0; i < _zx_system_get_page_size() / sizeof(uint64_t); i++) {
    if (ptr[i] != 0)
      return;
  }

  zx_status_t status =
      _zx_vmo_op_range(gShadowVmo, ZX_VMO_OP_DECOMMIT, page - gShadowBounds.shadow_base,
                       _zx_system_get_page_size(), nullptr, 0);
  if (status != ZX_OK) {
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
}

template <int ShadowShift = kShadowShift>
void FillShadow(uintptr_t base, size_t size, uint8_t value, size_t threshold) {
  const uintptr_t shadow_base = base >> ShadowShift;
  if (shadow_base < gShadowBounds.shadow_base) {
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
  const size_t shadow_size = size >> ShadowShift;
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
    zx_status_t status =
        _zx_vmo_op_range(gShadowVmo, ZX_VMO_OP_DECOMMIT, page_start - gShadowBounds.shadow_base,
                         page_end - page_start, nullptr, 0);
    if (status != ZX_OK) {
      CRASH_WITH_UNIQUE_BACKTRACE();
    }
  } else {
    __unsanitized_memset(reinterpret_cast<void*>(shadow_base), value, shadow_size);
  }
}

}  // namespace

LLVM_LIBC_FUNCTION(void, __sanitizer_fill_shadow,
                   (uintptr_t base, size_t size, uint8_t value, size_t threshold)) {
  if constexpr (kHaveShadow) {
    FillShadow(base, size, value, threshold);
  } else {
    __sanitizer_log_write(kBadDepsMessage.data(), kBadDepsMessage.size());
    CRASH_WITH_UNIQUE_BACKTRACE();
  }
}

}  // namespace LIBC_NAMESPACE_DECL
