// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS___SANITIZER_FILL_SHADOW_H_
#define LIB_C_SANITIZERS___SANITIZER_FILL_SHADOW_H_

#include <zircon/sanitizer.h>

#include <cstddef>
#include <cstdint>

#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

void __sanitizer_fill_shadow(uintptr_t base, size_t size, uint8_t value, size_t threshold);

}  // namespace LIBC_NAMESPACE_DECL

#endif  // LIB_C_SANITIZERS___SANITIZER_FILL_SHADOW_H_
