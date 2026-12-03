// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fx_shlib/fx_shlib.h>

// Compiled in a separate translation unit and never called from `fx_shlib.cc`
// so linking against `FxShlibUnreferencedValue` verifies that
// `cc_shared_library()` links `{name}.cc_library` with whole-archive semantics.
extern "C" __attribute__((visibility("default"))) int FxShlibUnreferencedValue() { return 13; }
