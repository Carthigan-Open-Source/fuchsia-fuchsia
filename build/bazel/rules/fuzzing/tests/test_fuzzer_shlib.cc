// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/fuzzing/tests/test_fuzzer_shlib.h"

uint32_t TestFuzzerMix(uint32_t value) { return value ^ 0x5a5a5a5au; }
