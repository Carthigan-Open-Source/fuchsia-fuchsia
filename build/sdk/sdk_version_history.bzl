# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A Bazel rule and symbolic macro for preprocessing and defining version_history.json for SDK.

In practice, there will probably only be one instance of this rule, at
//sdk:version_history, but we'll give it its own macro for tidiness.
"""

load("//build/bazel/rules/idk/private:idk_atom.bzl", "ConfigurableInfo", "idk_atom")
load(
    "//build/bazel/rules/idk/private:idk_common.bzl",
    "json_encode_dict_values",
)

def _sdk_version_history_gen_impl(ctx):
    output_file = ctx.actions.declare_file(ctx.label.name + ".json")

    args = ctx.actions.args()
    args.add("--input", ctx.file.source)
    args.add("--build-info-json", ctx.file._build_info_json)
    args.add("--output", output_file)

    ctx.actions.run(
        inputs = [
            ctx.file.source,
            ctx.file._build_info_json,
        ],
        outputs = [output_file],
        executable = ctx.executable._tool,
        arguments = [args],
        mnemonic = "SdkVersionHistory",
        progress_message = "Preprocessing SDK version history for {}".format(ctx.label),
    )

    additional_prebuild_info_values = {
        "source": ctx.file.source.path,
        "build_info_json": "build_info_config.json",
    }

    return [
        DefaultInfo(
            files = depset([output_file]),
        ),
        ConfigurableInfo(
            api_contents_map = {},
            api_contents_map_files = [],
            files_map = {"version_history.json": output_file},
            additional_prebuild_info_values = json_encode_dict_values(additional_prebuild_info_values),
        ),
    ]

_sdk_version_history_gen = rule(
    implementation = _sdk_version_history_gen_impl,
    attrs = {
        "source": attr.label(
            doc = "The version_history.json file to preprocess.",
            mandatory = True,
            allow_single_file = True,
        ),
        "_build_info_json": attr.label(
            doc = "The build_info_config.json file containing daily commit hash and timestamp.",
            default = "//build/info:build_info_config_json",
            allow_single_file = True,
        ),
        "_tool": attr.label(
            default = "//build/sdk/generate_version_history:generate_version_history_bin",
            cfg = "exec",
            executable = True,
        ),
    },
)

def _sdk_version_history_impl(name, source, category, id, visibility):
    # The compile target matches the macro name so other rules can consume it directly.
    _sdk_version_history_gen(
        name = name,
        source = source,
        visibility = visibility,
    )

    idk_atom(
        name = name + "_idk",
        idk_name = name,
        id = id,
        meta_dest = "version_history.json",
        type = "version_history",
        category = category,
        stable = True,
        api_area = "Unknown",
        configurable_info = ":" + name,
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = visibility,
    )

sdk_version_history = macro(
    doc = """Defines a preprocessing target and an SDK/IDK atom for version_history.json.

    Args:
        name: Target name for the preprocessed output.
        source: Label of the un-preprocessed version_history.json.
        category: Publication category of the atom in the IDK.
        id: Canonical identifier of the element in the IDK.
    """,
    implementation = _sdk_version_history_impl,
    attrs = {
        "source": attr.label(
            doc = "The version_history.json file to preprocess.",
            mandatory = True,
            allow_single_file = True,
        ),
        "category": attr.string(
            doc = "Publication category of the atom in the IDK.",
            mandatory = True,
            values = ["partner"],
            configurable = False,
        ),
        "id": attr.string(
            doc = "Canonical identifier of the element in the IDK.",
            default = "sdk://version_history",
            configurable = False,
        ),
    },
)
