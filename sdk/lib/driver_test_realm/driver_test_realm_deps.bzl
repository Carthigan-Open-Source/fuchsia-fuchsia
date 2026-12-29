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

# DRIVER_TEST_REALM_COMPONENTS without the C++ driver manager, for packages that
# provide another `driver_manager_test` component (e.g.
# `//sdk/lib/driver_test_realm:driver_manager_test_rust`).
DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER = [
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

# Components that DriverTestRealm launches by relative `#meta/` URL, so every
# package that runs DriverTestRealm must contain them. The `expect_includes()`
# targets that DriverTestRealm clients depend on require them (or
# DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER) through
# `required_package_components`, so `fx_package()` fails analysis if one is
# missing.
DRIVER_TEST_REALM_COMPONENTS = [
    "//sdk/lib/driver_test_realm:driver_manager_test",
] + DRIVER_TEST_REALM_COMPONENTS_NO_DRIVER_MANAGER

# Not checked at build time: `required_package_components` only covers
# components.
DRIVER_TEST_REALM_RESOURCES = [
    "//src/devices/bin/driver_manager:driver_shared_libraries",
]
