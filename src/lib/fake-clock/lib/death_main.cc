// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/syscalls.h>
#include <zircon/utc.h>

#include <string_view>

int main(int argc, char** argv) {
  if (argc > 1 && std::string_view(argv[1]) == "get_monotonic") {
    // Expected to crash when launched without a /svc directory through which
    // to connect to fuchsia.testing.FakeClock.
    static_cast<void>(zx_clock_get_monotonic());
    return 0;
  }
  // Expected to crash when the binary is instrumented with fake-clock without
  // any special affordances.
  zx_utc_reference_get();
}
