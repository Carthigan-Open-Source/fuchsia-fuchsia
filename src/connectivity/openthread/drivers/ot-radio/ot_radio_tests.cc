// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <gtest/gtest.h>

#include "ot_radio.h"

namespace {

TEST(OtRadioTestCase, ResetRetryWithoutFidlBindingTest) {
  ot::OtRadioDevice dev(nullptr);
  dev.BeginResetRetryTimer();
  ASSERT_TRUE(dev.IsHardResetting());

  // While `inbound_frame_available_` is false and the retry timer has not
  // expired, `ShouldRetryReset()` returns false and keeps the timer active.
  ASSERT_FALSE(dev.ShouldRetryReset());
  ASSERT_TRUE(dev.IsHardResetting());

  // Simulate an inbound frame arriving before any FIDL client has bound
  // `fidl_binding_` via `SetChannel()`. `HandleResetRetry()` must clear the
  // reset retry timer without aborting on an unbound `fidl_binding_`.
  dev.SetInboundFrameAvailableForTest(true);
  dev.HandleResetRetry();
  ASSERT_FALSE(dev.IsHardResetting());
}

}  // namespace
