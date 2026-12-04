// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_DIAGNOSTICS_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_DIAGNOSTICS_H_

#include <lib/elfldltl/diagnostics.h>

namespace elfldltl::testing {

// This returns a Diagnostics object that silently ignores every error and
// warning and always says to keep going, so that fuzzed input gets as far
// through the code under test as possible.
constexpr auto FuzzerDiagnostics() {
  constexpr auto ignore = [](auto&&... args) -> bool { return true; };
  return Diagnostics(ignore, DiagnosticsFlags{.multiple_errors = true});
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_DIAGNOSTICS_H_
