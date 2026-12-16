# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for host tests."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load(
    ":host_test_impl.bzl",
    _FuchsiaHostTestInfo = "FuchsiaHostTestInfo",
    _host_test = "host_test",
)

visibility(["//..."])

FuchsiaHostTestInfo = _FuchsiaHostTestInfo

def _host_test_impl(name, visibility, target_compatible_with, **kwargs):
    if target_compatible_with == None:
        target_compatible_with = HOST_OS_CONSTRAINTS
    _host_test(
        name = name,
        visibility = visibility,
        target_compatible_with = target_compatible_with,
        **kwargs
    )

host_test = macro(
    implementation = _host_test_impl,
    inherit_attrs = _host_test,
    doc = """Create a Bazel host test for Fuchsia.

    Wraps the underlying `host_test` rule to default `target_compatible_with`
    to `HOST_OS_CONSTRAINTS` unless explicitly overridden.
    """,
)
