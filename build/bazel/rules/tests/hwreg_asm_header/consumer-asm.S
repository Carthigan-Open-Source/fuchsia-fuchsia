// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sub/nested_regs.h>

#include "flat_regs.h"

#if TEST_REG_OFFSET != 20
#error "Unexpected TEST_REG_OFFSET in assembly"
#endif

#if TEST_REG_EXTRA != 0x2a
#error "Unexpected TEST_REG_EXTRA in assembly"
#endif

#if FLAT_REG_MAGIC != 0x99
#error "Unexpected FLAT_REG_MAGIC in assembly"
#endif
