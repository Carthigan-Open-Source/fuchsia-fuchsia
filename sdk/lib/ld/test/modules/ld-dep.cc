// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/ld/abi.h>
#include <stdint.h>

#include "test-start.h"

extern "C" int64_t TestStart() {
  // Keep a strong volatile pointer reference so the compiler does not fold
  // away `&ld::abi::_ld_abi` and AS_NEEDED still records DT_NEEDED for ld.so.
  const void* volatile ptr = &ld::abi::_ld_abi;
  return ptr ? 17 : 0;
}
