// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <hwreg/asm.h>

#include "build/bazel/rules/tests/hwreg_asm_header/gen_helper.h"
#include "helper_inc.h"

#ifndef TEST_TOOL_DEFINE
#error "TEST_TOOL_DEFINE must be forwarded to the generator tool"
#endif

int main(int argc, char** argv) {
  return hwreg::AsmHeader()
      .Macro("TEST_REG_OFFSET", HELPER_INC_BASE + TEST_TOOL_DEFINE)
      .Macro("TEST_REG_EXTRA", hwreg_test_helper::ExtraValue())
      .Main(argc, argv);
}
