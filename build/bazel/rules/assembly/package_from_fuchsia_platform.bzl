# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule to use a platform-built Fuchsia package from the `fuchsia_sdk` configuration."""

load("@fuchsia_rules_common//debug_symbols:providers.bzl", "FuchsiaDebugSymbolInfo")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load(
    "//build/bazel/platforms:validation.bzl",
    "SDK_TO_PLATFORM_TRANSITION_ATTRS",
    "validate_fuchsia_sdk_only",
)
load("//build/bazel/platforms/transitions:transitions.bzl", "sdk_to_platform_transition")

visibility([
    "//products/...",
    "//src/developer/ffx/lib/e2e_emu",
    "//tools/emulator/emulatortest",
    "//vendor/google/products/...",
])

def _package_from_fuchsia_platform_impl(ctx):
    # Product configurations are built in the `fuchsia_sdk` Bazel platform,
    # whereas non-SDK-based packages (`fx_package()`) must be built in the
    # `fuchsia_platform` configuration.
    validate_fuchsia_sdk_only(
        ctx,
        "package_from_fuchsia_platform",
        platform_alternative = (
            "Depend on the underlying `fuchsia_platform` target directly when " +
            "already in `fuchsia_platform`."
        ),
    )

    actual = ctx.attr.package[0]
    providers = [
        DefaultInfo(
            files = actual[DefaultInfo].files,
            runfiles = actual[DefaultInfo].default_runfiles,
        ),
        actual[FuchsiaPackageInfo],
    ]
    if FuchsiaDebugSymbolInfo in actual:
        providers.append(actual[FuchsiaDebugSymbolInfo])
    if OutputGroupInfo in actual:
        providers.append(actual[OutputGroupInfo])
    return providers

package_from_fuchsia_platform = rule(
    doc = """Builds a non-SDK-based Fuchsia package in the `fuchsia_platform` configuration, for use from `fuchsia_sdk` rules.

    Product configurations (e.g. `fuchsia_product_configuration()`) are built
    in the `fuchsia_sdk` Bazel platform, where non-SDK-based packages with
    platform C/C++/Rust dependencies cannot be compiled. Wrap such a package
    with this rule and reference the wrapper from the product configuration
    instead.

    Example usage:

    ```
    package_from_fuchsia_platform(
        name = "my_package",
        package = "//src/my_component:my_package",
    )
    ```
    """,
    implementation = _package_from_fuchsia_platform_impl,
    provides = [FuchsiaPackageInfo],
    attrs = {
        "package": attr.label(
            doc = "The Fuchsia package to build in the `fuchsia_platform` configuration.",
            mandatory = True,
            providers = [DefaultInfo, FuchsiaPackageInfo],
            cfg = sdk_to_platform_transition,
        ),
    } | SDK_TO_PLATFORM_TRANSITION_ATTRS,
)
