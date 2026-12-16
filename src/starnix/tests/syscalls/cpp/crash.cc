// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdio.h>

#include <gtest/gtest.h>

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

TEST(CrashTest, Crash) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGSEGV);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] { *reinterpret_cast<volatile char*>(0x0) = 0; });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(CrashTest, CrashFromSighandler) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGSEGV);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    test_helper::ScopedSigAction scoped_sigquit(
        SIGQUIT, [](int signum) { *reinterpret_cast<volatile char*>(0x0) = 0; });
    raise(SIGQUIT);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
