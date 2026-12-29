// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <gtest/gtest.h>

#include "src/ui/scenic/lib/display/display.h"

namespace display::test {
namespace {

TEST(DisplayDeathTest, AddVsyncCallbackNull) {
  Display display(WireDisplayId{.value = 1}, 640, 480, 1);
  EXPECT_DEATH(display.AddVsyncCallback(nullptr), "callback");
}

TEST(DisplayDeathTest, AddConfigLatchedCallbackNull) {
  Display display(WireDisplayId{.value = 1}, 640, 480, 1);
  EXPECT_DEATH(display.AddConfigLatchedCallback(nullptr), "callback");
}

}  // namespace
}  // namespace display::test
