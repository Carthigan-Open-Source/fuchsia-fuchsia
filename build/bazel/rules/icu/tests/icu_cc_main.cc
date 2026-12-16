// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/icu/tests/icu_cpp_lib.h"

int main() { return icu_rules_test::GetRuntimeIcuMajorVersion() >= 70 ? 0 : 1; }
