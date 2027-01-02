// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS_NO_SHADOW_SHADOW_TRAITS_H_
#define LIB_C_SANITIZERS_NO_SHADOW_SHADOW_TRAITS_H_

#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

inline constexpr bool kHaveShadow = false;
inline constexpr int kShadowShift = 0;

}  // namespace LIBC_NAMESPACE_DECL

#endif  // LIB_C_SANITIZERS_NO_SHADOW_SHADOW_TRAITS_H_
