// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_ZIRCON_TESTING_STANDALONE_TEST_BOOT_OPTIONS_FFI_H_
#define SRC_ZIRCON_TESTING_STANDALONE_TEST_BOOT_OPTIONS_FFI_H_

#include <cstddef>
#include <cstdint>

// Subset of kernel boot options parsed by Rust and passed back across FFI.
struct StandaloneBootOptionsFfi {
  uint64_t lockup_detector_heartbeat_period_ms;
  uint64_t lockup_detector_fair_starvation_threshold_ms;
  uint64_t lockup_detector_fair_starvation_relief_ms;
  uint64_t lockup_detector_fair_starvation_relief_window_ms;
  uint64_t test_ram_reserve_size;
  uint64_t test_ram_reserve_paddr;
  uint32_t lockup_detector_fair_starvation_relief_percent;
  bool always_use_next_vdso;
  bool lockup_detector_fair_starvation_exception;
  bool has_test_ram_reserve;
  bool has_test_ram_reserve_paddr;
};

// Parses `cmdline` (UTF-8, mutated in place if redaction applies) using the
// Rust `boot_options::BootOptions::set()` implementation and writes the
// extracted fields to `out`. Returns false if `cmdline` is not valid UTF-8 or
// if `out` is null.
extern "C" bool rust_standalone_parse_boot_options(char* cmdline, size_t cmdline_len,
                                                   StandaloneBootOptionsFfi* out);

#endif  // SRC_ZIRCON_TESTING_STANDALONE_TEST_BOOT_OPTIONS_FFI_H_
