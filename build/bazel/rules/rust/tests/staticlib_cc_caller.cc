// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

extern "C" int rustc_staticlib_test_entry();

// Exported so that the reference to the Rust staticlib is kept.
extern "C" __attribute__((visibility("default"))) int rustc_staticlib_test_caller() {
  return rustc_staticlib_test_entry();
}
