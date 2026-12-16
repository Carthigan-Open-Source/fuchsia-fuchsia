// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/tests/hwreg_asm_header/consumer.h"

#include <sub/nested_regs.h>

#include "flat_regs.h"

#ifdef TEST_TOOL_DEFINE
#error "Generator tool defines must not leak to consumers"
#endif

uint32_t GetNestedOffset() { return TEST_REG_OFFSET; }
uint32_t GetNestedExtra() { return TEST_REG_EXTRA; }
uint32_t GetFlatMagic() { return FLAT_REG_MAGIC; }
