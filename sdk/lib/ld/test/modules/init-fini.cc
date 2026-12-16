// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/ld/abi.h>
#include <lib/ld/module.h>
#include <stdint.h>

#include "test-start.h"

namespace {

int a;

void test(int n, int o) {
  int* ap = &a;
  __asm__("" : "=r"(ap) : "0"(ap));
  if (std::exchange(*ap, n) != o) {
    __builtin_trap();
  }
}

template <int New, int Old>
[[gnu::constructor(100 + New)]] void ctor() {
  test(New, Old);
}

template <int New, int Old>
[[gnu::destructor(105 - New)]] void dtor() {
  test(New, Old);
}

template void ctor<1, 0>();
template void ctor<2, 1>();

template void dtor<3, 2>();
template void dtor<4, 3>();

}  // namespace

extern "C" int64_t TestStart() {
  const auto& executable_module = *ld::abi::_ld_abi.loaded_modules.get();

  if (executable_module.init.size() != 2) {
    return 1;
  }
  executable_module.init.callable_init(executable_module.link_map.addr)();
  if (a != 2) {
    return 2;
  }

  if (executable_module.fini.size() != 2) {
    return 3;
  }
  executable_module.fini.callable_fini(executable_module.link_map.addr)();
  if (a != 4) {
    return 4;
  }

  return 17;
}
