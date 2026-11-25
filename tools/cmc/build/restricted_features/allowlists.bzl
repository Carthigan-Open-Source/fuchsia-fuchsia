# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Allowlists of restricted CML features for Bazel `fx_component_manifest()`.

These mirror the GN `group()` allowlists in
//tools/cmc/build/restricted_features/BUILD.gn, which GN enforces through the
`visibility` of the group that `cm()` depends on for each requested feature.
Bazel can't enforce target-level visibility (Bazel visibility is per package),
so `fx_component_manifest()` instead matches its own label against these
lists, which use the same GN visibility syntax as BUILD.gn:

*   `"*"`: any target (a GN group without `visibility`).
*   `"//foo/bar:*"`: any target in `//foo/bar`.
*   `"//foo/bar/*"`: any target in `//foo/bar` or a subdirectory.
*   `"//foo/bar:baz"`: only `//foo/bar:baz`.

Features that do not have a Bazel user yet map to `None`. Allowlists owned by
the security team are in
//tools/cmc/build/restricted_features/security_owned/allowlists.bzl.
"""

load(
    "//tools/cmc/build/restricted_features/security_owned:allowlists.bzl",
    "SECURITY_OWNED_RESTRICTED_FEATURE_ALLOWLISTS",
)

visibility(["//build/bazel/rules/components/..."])

RESTRICTED_FEATURE_ALLOWLISTS = SECURITY_OWNED_RESTRICTED_FEATURE_ALLOWLISTS | {
    # Available to all components in fuchsia.git.
    "structured_config": ["*"],
    # LINT.IfChange(dynamic_dictionaries)
    "dynamic_dictionaries": [
        # Tests of the Bazel `fx_component_manifest(restricted_features = ...)`.
        "//build/bazel/rules/packages/tests:example_compiled_manifest",
        "//build/bazel/rules/packages/tests:example_dynamic_dictionaries_manifest",
        "//examples/components/dictionaries/*",
        "//src/bringup/bin/kernel-args-forwarder:*",
        "//src/diagnostics/archivist:*",
        "//src/diagnostics/archivist/tests/integration/realm_factory:*",
        "//src/diagnostics/persistence:*",
        "//src/diagnostics/persistence/tests:*",
        "//src/security/tests/pkg_test/*",
        "//src/sys/component_manager:dispatcher_cm",
        "//src/sys/component_manager/tests/*",
        "//src/sys/pkg/tests/pkg-cache-as-base-resolver/as-a-component-resolver/*",
    ],
    # LINT.ThenChange(//tools/cmc/build/restricted_features/BUILD.gn:dynamic_dictionaries)
    # Available to all components in fuchsia.git.
    "enable_allow_non_hermetic_packages_feature": ["*"],
    # Available to all components in fuchsia.git.
    "restrict_test_type_in_facets": ["*"],
    # LINT.IfChange(allow_non_hermetic_packages)
    # Vendor allowlist entries from BUILD.gn are omitted because public Fuchsia
    # Bazel files cannot reference vendor subpaths (`bazel_vendor_paths`).
    "allow_non_hermetic_packages": [
        "//src/chromium/web_runner_tests:*",
        "//src/connectivity/bluetooth/lib/fuchsia-audio-codec:*",
        "//src/connectivity/bluetooth/profiles/bt-a2dp:*",
        "//src/connectivity/bluetooth/profiles/bt-hfp-audio-gateway:*",
        "//src/connectivity/bluetooth/profiles/tests/bt-a2dp-loopback:*",
        "//src/connectivity/bluetooth/profiles/tests/bt-a2dp-source-integration-tests:*",
        "//src/connectivity/network/testing/netemul/runner/tests:*",
        "//src/graphics/tests/vkvalidation:*",
        "//src/identity/tests/account_manager_integration:*",
        "//src/media/codec/examples:*",
        "//src/media/stream_processors/test:*",
        "//src/recovery/integration/ota:*",
        "//src/sys/pkg/tests/isolated-ota:*",
        "//src/sys/run_test_suite/tests:*",
        "//src/sys/test_manager/tests:*",
        "//src/sys/test_manager/tests/nonhermetic_packaged_tests:*",
        "//src/sys/test_runners/elf/tests:*",
        "//src/sys/test_runners/fuzz/tests:*",
        "//src/sys/test_runners/gtest/tests:*",
        "//src/sys/test_runners/gunit/tests:*",
        "//src/sys/test_runners/rust/tests:*",
        "//src/sys/test_runners/stress_test/tests:*",
        "//src/testing/system-validation/web:*",
        "//src/tests/intl/timezone:*",
        "//src/ui/a11y/lib/semantics/tests:*",
        "//src/ui/tests/integration_graphics_tests/web-pixel-tests:*",
        "//src/ui/tests/integration_input_tests/mouse:*",
        "//src/ui/tests/integration_input_tests/text-input:*",
        "//src/ui/tests/integration_input_tests/touch:*",
        "//src/ui/tests/integration_input_tests/virtual-keyboard:*",
        "//src/ui/tests/integration_input_tests/web-touch-input:*",
    ],
    # LINT.ThenChange(//tools/cmc/build/restricted_features/BUILD.gn:allow_non_hermetic_packages)

    # GN-known restricted features that do not have a Bazel user yet.
    # When a Bazel component needs one of these, mirror its allowlist from
    # //tools/cmc/build/restricted_features/BUILD.gn here. Mirror allowlists
    # from //tools/cmc/build/restricted_features/security_owned/BUILD.gn in
    # //tools/cmc/build/restricted_features/security_owned/allowlists.bzl.
    "allow_long_names": None,
}
