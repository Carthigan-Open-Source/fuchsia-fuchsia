// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zircon-internal/unique-backtrace.h>
#include <limits.h>
#include <zircon/process.h>
#include <zircon/syscalls.h>

#include <atomic>

#include "shadow-traits.h"
#include "shadow.h"

namespace LIBC_NAMESPACE_DECL {

sanitizer_shadow_bounds_t gShadowBounds;
zx_handle_t gShadowVmo;

void SanitizerShadowEarlyInit() {
  zx_info_vmar_t info;
  zx_status_t status = _zx_object_get_info(_zx_vmar_root_self(), ZX_INFO_VMAR, &info, sizeof(info),
                                           nullptr, nullptr);
  if (status != ZX_OK)
    CRASH_WITH_UNIQUE_BACKTRACE();

  // Find the top of the accessible address space.
  uintptr_t top = info.base + info.len;

  // Round it up to a power-of-two size.  There may be some pages at
  // the top that can't actually be mapped, but for purposes of the
  // shadow, we'll pretend they could be.
  // TODO(https://fxbug.dev/297311726): Use std::bit_ceil once this is moved to
  // a hermetic_source_set.
  int bit = (sizeof(uintptr_t) * CHAR_BIT) - __builtin_clzl(top - 1);
  top = uintptr_t{1} << bit;

  // The shadow is a fraction of the address space at the bottom.
  size_t shadow_virtual_size = top >> kShadowShift;

  // The shadow of the shadow is never used, so it'll be left unmapped.
  size_t shadow_shadow_size = shadow_virtual_size >> kShadowShift;

  // The VMAR reserved for the shadow covers the region from the
  // lowest permitted mapping address (info.base) up to the notional
  // top of the shadow (shadow_virtual_size).
  zx_handle_t shadow_vmar;
  uintptr_t shadow_addr;
  status = _zx_vmar_allocate(
      _zx_vmar_root_self(),
      ZX_VM_SPECIFIC | ZX_VM_CAN_MAP_SPECIFIC | ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE, 0,
      shadow_virtual_size - info.base, &shadow_vmar, &shadow_addr);
  if (status != ZX_OK || shadow_addr != info.base)
    CRASH_WITH_UNIQUE_BACKTRACE();

  // The actual shadow that needs to be mapped starts at the top of
  // the shadow of the shadow, and has a page of shadow for each
  // (1<<kShadowShift) pages that can actually be mapped.
  const size_t kPageSize = _zx_system_get_page_size();
  size_t shadow_used_size =
      ((((info.base + info.len) >> kShadowShift) + kPageSize - 1) & -kPageSize) -
      shadow_shadow_size;

  // Now we're ready to allocate and map the actual shadow. We keep the VMO
  // to allow decommit of shadow memory later, see __sanitizer_fill_shadow().
  status = _zx_vmo_create(shadow_used_size, 0, &gShadowVmo);
  if (status != ZX_OK)
    CRASH_WITH_UNIQUE_BACKTRACE();
  _zx_object_set_property(gShadowVmo, ZX_PROP_NAME, kShadowVmoName.data(), kShadowVmoName.size());

  status =
      _zx_vmar_map(shadow_vmar, ZX_VM_SPECIFIC | ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                   shadow_shadow_size - info.base, gShadowVmo, 0, shadow_used_size, &shadow_addr);
  if (status != ZX_OK || shadow_addr != shadow_shadow_size)
    CRASH_WITH_UNIQUE_BACKTRACE();

  // Drop the VMAR handle.
  // The mappings in the shadow region can never be changed.
  status = _zx_handle_close(shadow_vmar);
  if (status != ZX_OK)
    CRASH_WITH_UNIQUE_BACKTRACE();

  // Store the values to be exported to the sanitizer runtime library.
  gShadowBounds.shadow_base = shadow_shadow_size;
  gShadowBounds.shadow_limit = shadow_virtual_size;
  gShadowBounds.memory_limit = top;

  // There's nothing here that the compiler should think it could move
  // around much, so this almost certainly doesn't actually do anything.
  // But the notion is that after this point, it's OK to run ASanified
  // functions whereas before now it wasn't.  So doing this expresses
  // explicitly the intent that everything before here must be well and
  // truly done before anything after here is safe to run.
  std::atomic_signal_fence(std::memory_order_seq_cst);
}

}  // namespace LIBC_NAMESPACE_DECL

decltype(__asan_early_init) __asan_early_init
    [[gnu::alias(LIBC_ASM_LINKAGE_STRING(SanitizerShadowEarlyInit))]];
