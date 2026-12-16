// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "asm_func.h"
#include "c_lib.h"
#include "cc_lib.h"

#if !defined(EXAMPLE_MACRO) || EXAMPLE_MACRO != 1
#error "EXAMPLE_MACRO is not properly defined!"
#endif

extern "C" __attribute__((visibility("default"))) int beads_shlib_compute(int a, int b) {
  int sum = c_example_add(a, b);
  int prod = cc_example::Multiply(sum, 4);
  return asm_example_identity(prod);
}
