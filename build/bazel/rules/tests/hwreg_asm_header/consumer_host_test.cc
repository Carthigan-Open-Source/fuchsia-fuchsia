// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/tests/hwreg_asm_header/consumer.h"

int main() {
  if (GetNestedOffset() != 20) {
    return 1;
  }
  if (GetNestedExtra() != 0x2a) {
    return 2;
  }
  if (GetFlatMagic() != 0x99) {
    return 3;
  }
  return 0;
}
