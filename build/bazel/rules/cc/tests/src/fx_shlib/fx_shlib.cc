// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fx_shlib/fx_shlib.h>
#include <mid_shlib/mid_shlib.h>
#include <static_lib/static_lib.h>

#ifndef FX_SHLIB_BUILD_FLAGS_DEFINE
#error "Expected FX_SHLIB_BUILD_FLAGS_DEFINE from build_flags"
#endif

extern "C" __attribute__((visibility("default"))) int FxShlibValue() {
  return StaticLibValue() + MidSharedValue() + FX_SHLIB_LOCAL_DEFINE + FX_SHLIB_BUILD_FLAGS_DEFINE;
}

__attribute__((visibility("default"))) int FxShlibHiddenByVersionScript() { return 99; }
