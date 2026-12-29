# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Subpackages required by Starnix tests using `starnix_test_common.shard.cml`."""

visibility([
    "//src/connectivity/network/tests/benchmarks/socket-loopback",
    "//src/developer/debug/e2e_tests/inferiors",
    "//src/starnix/...",
    "//src/tests/microbenchmarks",
    "//vendor/google/...",
])

# The subpackages a Starnix test including `starnix_test_common.shard.cml` needs
# to boot a container.
# LINT.IfChange(starnix_test_subpackages)
STARNIX_TEST_SUBPACKAGES = [
    "//src/connectivity/network/netstack3:package-for-tests",
    "//src/connectivity/network/tun/network-tun",
    "//src/devices/haptics/testing/fake_haptics_service:package",
    "//src/media/audio/services/device_registry/testing/stub_adr:stub_adr_pkg",
    "//src/power/broker:package",
    "//src/power/system-activity-governor:config-no-suspender",
    "//src/power/system-activity-governor:config-use-suspender",
    "//src/power/system-activity-governor:package",
    "//src/power/testing/fake-shutdown-shim:package",
    "//src/starnix/kernel:starnix_kernel_package",
    "//src/starnix/runner:starnix_package",
    "//src/storage/erofs/component:erofs",
    "//src/storage/fxfs/test-fxfs:test-fxfs-package",
    "//src/sys/time/timekeeper:timekeeper-with-config-for-starnix-tests",
    "//src/sys/time/testing/utc-handle-vendor:pkg",
    "//src/sys/time/testing/fake-hrtimer:pkg",
    "//src/sys/time/testing/dev_time_source:pkg",

    # Timekeeper needs.
    "//src/cobalt/bin/testing/fake_cobalt",
]
# LINT.ThenChange(starnix_test_subpackages.gni:starnix_test_subpackages)
