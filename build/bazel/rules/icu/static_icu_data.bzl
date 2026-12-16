# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""`static_icu_data()` rule definition."""

visibility([
    "//build/bazel/rules/icu/...",
    "//src/lib/icu/tzdata",
])

PREBUILT_TZRES_FILES = [
    Label("//build/prebuilt/third_party/tzres:meta_zones"),
    Label("//build/prebuilt/third_party/tzres:timezone_types"),
    Label("//build/prebuilt/third_party/tzres:zoneinfo64"),
]

def _static_icu_data_impl(ctx):
    tzres_files = ctx.files._tzres_files
    if not tzres_files:
        fail("static_icu_data() requires non-empty tzres files")
    tz_res_dir = tzres_files[0].dirname
    for f in tzres_files[1:]:
        if f.dirname != tz_res_dir:
            fail("All tzres files must live in the same directory; got %r and %r" % (tz_res_dir, f.dirname))

    out = ctx.outputs.output
    args = ctx.actions.args()
    args.add("--icu-data-file=%s" % ctx.file._icudtl.path)
    args.add("--tz-res-dir=%s" % tz_res_dir)
    args.add(ctx.attr.command)
    args.add("--output=%s" % out.path)
    args.add_all(ctx.attr.command_args)

    ctx.actions.run(
        executable = ctx.executable._tool,
        inputs = [ctx.file._icudtl] + tzres_files,
        outputs = [out],
        arguments = [args],
        mnemonic = "StaticIcuData",
        progress_message = "Extracting static ICU data (%s) into %%{output}" % ctx.attr.command,
    )
    return [DefaultInfo(files = depset([out]))]

static_icu_data = rule(
    implementation = _static_icu_data_impl,
    doc = """Generates static ICU data via `//src/lib/icu/tools/extractor:icu_data_extractor`.

    Bazel counterpart of `static_icu_data()` in `//src/lib/icu/tools/static_icu_data.gni`.
    """,
    attrs = {
        "command": attr.string(
            doc = "The `icu_data_extractor` subcommand (e.g. `tz-version`, `tz-ids`).",
            mandatory = True,
        ),
        "command_args": attr.string_list(
            doc = "Optional extra arguments passed to `icu_data_extractor`.",
            default = [],
        ),
        "output": attr.output(
            doc = "Output file path relative to the current package.",
            mandatory = True,
        ),
        "_tool": attr.label(
            default = Label("//src/lib/icu/tools/extractor:icu_data_extractor"),
            executable = True,
            cfg = "exec",
        ),
        "_icudtl": attr.label(
            default = Label("@fuchsia_icu_config//default:icudtl.dat"),
            allow_single_file = True,
        ),
        "_tzres_files": attr.label_list(
            default = PREBUILT_TZRES_FILES,
            allow_files = True,
        ),
    },
)
