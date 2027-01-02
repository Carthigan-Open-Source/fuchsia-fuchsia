// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS___SANITIZER_SHADOW_BOUNDS_H_
#define LIB_C_SANITIZERS___SANITIZER_SHADOW_BOUNDS_H_

#include <zircon/sanitizer.h>

#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

sanitizer_shadow_bounds_t __sanitizer_shadow_bounds();

}  // namespace LIBC_NAMESPACE_DECL

#endif  // LIB_C_SANITIZERS___SANITIZER_SHADOW_BOUNDS_H_
