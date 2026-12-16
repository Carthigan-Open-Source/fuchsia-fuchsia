// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cstdlib>
#include <iostream>
#include <string_view>
#include <vector>

#include "src/storage/bin/dd/dd.h"

int main(int argc, const char** argv) {
  std::vector<std::string_view> args(argv, argv + argc);
  return dd::Run(args, std::cout, std::cerr).is_ok() ? EXIT_SUCCESS : EXIT_FAILURE;
}
