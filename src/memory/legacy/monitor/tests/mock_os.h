// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_OS_H_
#define SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_OS_H_

#include <memory>

#include "src/memory/legacy/metrics/tests/test_utils.h"

namespace monitor::test {

// Returns a memory::MockOS that reports fixed kernel memory statistics and
// kernel memory compression statistics, and no processes, so that every capture
// taken by a monitor::Monitor running on top of it has the same content.
std::unique_ptr<memory::MockOS> CreateMockOS();

}  // namespace monitor::test

#endif  // SRC_MEMORY_LEGACY_MONITOR_TESTS_MOCK_OS_H_
