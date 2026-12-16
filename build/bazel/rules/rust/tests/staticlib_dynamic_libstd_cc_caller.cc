// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stddef.h>

extern "C" size_t rustc_staticlib_dynamic_libstd_entry(int value);

extern "C" __attribute__((visibility("default"))) size_t rustc_staticlib_dynamic_libstd_caller() {
  return rustc_staticlib_dynamic_libstd_entry(42);
}
