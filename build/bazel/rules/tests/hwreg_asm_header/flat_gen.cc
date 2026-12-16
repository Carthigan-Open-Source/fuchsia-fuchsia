// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <hwreg/asm.h>

int main(int argc, char** argv) {
  return hwreg::AsmHeader().Macro("FLAT_REG_MAGIC", 0x99).Main(argc, argv);
}
