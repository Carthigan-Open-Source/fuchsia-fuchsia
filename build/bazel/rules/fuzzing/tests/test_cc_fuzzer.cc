// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stddef.h>
#include <stdint.h>

#include <fuzzer/FuzzedDataProvider.h>

#ifdef __Fuchsia__
#include "build/bazel/rules/fuzzing/tests/test_fuzzer_shlib.h"
#endif

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);
  uint32_t value = provider.ConsumeIntegral<uint32_t>();
#ifdef __Fuchsia__
  value = TestFuzzerMix(value);
#endif
  (void)value;
  [[maybe_unused]] auto text = provider.ConsumeRemainingBytesAsString();
  return 0;
}
