// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <ctype.h>
#include <stdio.h>

#include <vector>

#include "build/bazel/debug_symbols/tests/a_library.h"
#include "build/bazel/debug_symbols/tests/generated_header.h"

int main() {
  char buffer[16] = "Hello world!";
  for (char& ch : buffer) {
    ch = static_cast<char>(::toupper(static_cast<unsigned char>(ch)));
  }
  std::vector<int> values = {
      a_function(),
      a_header_offset(static_cast<unsigned char>(buffer[1])),
      generated_header_value(static_cast<unsigned char>(buffer[0])),
  };
  fprintf(stdout, "%s (%s): %s (%d)\n", __FILE__, a_library_file(), buffer,
          values[0] + values[1] + values[2]);
  return 0;
}
