// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_SANITIZERS_HWASAN_SHADOW_TRAITS_H_
#define LIB_C_SANITIZERS_HWASAN_SHADOW_TRAITS_H_

#include <string_view>

#include "src/__support/macros/config.h"

namespace LIBC_NAMESPACE_DECL {

inline constexpr bool kHaveShadow = true;
// This represents the granule size. For every 2^4 bytes of data, we will have
// one byte of shadow for recording the tag.
inline constexpr int kShadowShift = 4;
inline constexpr std::string_view kShadowVmoName = "hwasan-shadow";

}  // namespace LIBC_NAMESPACE_DECL

#endif  // LIB_C_SANITIZERS_HWASAN_SHADOW_TRAITS_H_
