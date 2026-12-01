// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <mid_shlib/mid_shlib.h>
#include <static_lib/static_lib.h>
#include <top_shlib/top_shlib.h>

__attribute__((visibility("default"))) int TopSharedValue() {
  return StaticLibValue() + MidSharedValue();
}
