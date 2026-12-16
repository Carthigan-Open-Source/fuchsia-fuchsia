# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Component and resource lists for embedding DriverTestRealm in Bazel packages."""

visibility([
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

DRIVER_TEST_REALM_COMPONENTS = [
    "//sdk/lib/driver_test_realm:driver_manager_test",
    "//sdk/lib/driver_test_realm:driver_test_realm_component",
    "//sdk/lib/driver_test_realm:dtr_support_component",
    "//sdk/lib/driver_test_realm:fake_resolver",
    "//sdk/lib/driver_test_realm:manifest_provider",
    "//src/devices/bin/devfs:component-for-test",
    "//src/devices/bin/driver-host:component",
    "//src/devices/bin/driver-host:next_component",
    "//src/devices/bin/driver-index:component",
    "//src/devices/bin/driver_manager/devfs:component",
    "//src/lib/fuchsia-component-test/realm_builder_server:realm_builder_server_component",
]

DRIVER_TEST_REALM_RESOURCES = [
    "//src/devices/bin/driver_manager:driver_shared_libraries",
]
