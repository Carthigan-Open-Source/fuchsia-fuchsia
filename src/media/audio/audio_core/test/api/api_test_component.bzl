# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for defining an audio_core API integration test component."""

load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("//build/bazel/rules/components:cmc_merge.bzl", "cmc_merge")
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component_manifest",
    "fx_test_component",
)
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")

visibility("private")

_API_TEST_MANIFEST_INCLUDES = [
    Label("//sdk/lib/driver_test_realm/realm_builder:client.shard"),
    Label("//sdk/lib/inspect:client.shard"),
    Label("//sdk/lib/sys/component:realm_builder.shard"),
    Label("//sdk/lib/syslog:client.shard"),
    Label("//sdk/lib/trace:client.shard"),
    Label("//src/media/audio/audio_core/testing/integration:meta/shard.cml"),
    Label("//src/sys/test_runners/gtest:default.shard.cml"),
]

_BASE_MANIFEST = Label("meta/audio-core-api-tests.cml")

def _audio_core_api_test_component_impl(
        name,
        visibility,
        binary,
        testonly,
        tags):
    if testonly != None and not testonly:
        fail("`audio_core_api_test_component()` targets are always testonly.")

    tags = tags or []
    binary_name = name + "-bin"

    packaged_bin_name = name + "_packaged_bin"
    fx_packaged_binary(
        name = packaged_bin_name,
        testonly = True,
        binary = binary,
        binary_name = binary_name,
        tags = tags + ["manual"],
    )

    program_name = name + ".program"
    write_file(
        name = program_name,
        out = name + ".program.json",
        content = [
            json.encode_indent(
                {"program": {"binary": "bin/" + binary_name}},
                indent = "    ",
            ),
            "",
        ],
        testonly = True,
        tags = tags + ["manual"],
    )

    merged_manifest_name = name + ".merged_cml"
    cmc_merge(
        name = merged_manifest_name,
        testonly = True,
        output_name = name + ".cml",
        srcs = [
            _BASE_MANIFEST,
            ":" + program_name,
        ],
        tags = tags + ["manual"],
    )

    manifest_name = name + "_manifest"
    fx_component_manifest(
        name = manifest_name,
        testonly = True,
        component_name = name,
        includes = _API_TEST_MANIFEST_INCLUDES,
        manifest = ":" + merged_manifest_name,
        tags = tags + ["manual"],
    )

    fx_test_component(
        name = name,
        compiled_manifest = ":" + manifest_name,
        test_type = "system",
        deps = [":" + packaged_bin_name],
        testonly = True,
        visibility = visibility,
        tags = tags,
    )

audio_core_api_test_component = macro(
    doc = """Defines an audio_core API integration test component and manifest.

    Wraps `binary` with `fx_packaged_binary()`, merges the shared
    `meta/audio-core-api-tests.cml` manifest with the per-test
    `{"program": {"binary": "bin/<name>-bin"}}` fragment, compiles it with
    `fx_component_manifest()`, and creates an `fx_test_component(name = name)`
    with `test_type = "system"`.
    """,
    implementation = _audio_core_api_test_component_impl,
    attrs = {
        "binary": attr.label(
            doc = "The `fx_cc_test_binary()` target to package as `bin/<name>-bin`.",
            mandatory = True,
        ),
        "testonly": attr.bool(
            doc = "Always True for `audio_core_api_test_component()` targets.",
            default = True,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Tags forwarded to the test component.",
            default = [],
            configurable = False,
        ),
    },
)
