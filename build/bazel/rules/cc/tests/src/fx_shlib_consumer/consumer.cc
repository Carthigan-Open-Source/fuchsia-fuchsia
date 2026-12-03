// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fx_shlib/fx_shlib.h>

#ifdef FX_SHLIB_LOCAL_DEFINE
#error "Did not expect FX_SHLIB_LOCAL_DEFINE to propagate to dependents"
#endif

#ifdef FX_SHLIB_BUILD_FLAGS_DEFINE
#error "Did not expect private build_flags defines to propagate to dependents"
#endif

int main() {
  return (FxShlibValue() + FxShlibUnreferencedValue() + FxShlibInlineValue()) == 69 ? 0 : 1;
}
