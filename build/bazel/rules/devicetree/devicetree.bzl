# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for compiling a devicetree into a `.dtb` blob and verifying its decompiled `.dts` golden."""

load("@fuchsia_build_info//:args.bzl", "update_goldens")
load(
    ":dts_common.bzl",
    "DTB_COMPILE_ATTRS",
    "compile_dtb",
    "decompile_dtb",
)

visibility([
    "//boards/...",
    "//build/bazel/rules/devicetree/...",
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

def _verify_golden_dts(ctx, *, candidate_dts, golden_dts):
    golden_stamp = ctx.actions.declare_file(
        ctx.label.name + "/" + ctx.label.name + ".golden.verified",
    )
    comparisons = ctx.actions.declare_file(
        ctx.label.name + "/" + ctx.label.name + ".comparisons.json",
    )
    ctx.actions.write(
        output = comparisons,
        content = json.encode_indent(
            [{"candidate": candidate_dts.path, "golden": golden_dts.path}],
            indent = "  ",
        ),
    )

    verify_args = ctx.actions.args()
    verify_args.add("--stamp-file", golden_stamp)
    verify_args.add("--source-root", ".")
    verify_args.add("--label", ctx.label)
    verify_args.add("--comparisons", comparisons)
    verify_args.add("--paths-relative-to-source-root")

    execution_requirements = {}
    if update_goldens:
        verify_args.add("--bless")

        # Updating the checked-in golden file requires writing outside the
        # sandbox, so disable sandboxing, remoting, and caching.
        execution_requirements = {
            "no-cache": "1",
            "no-remote": "1",
            "no-sandbox": "1",
        }

    ctx.actions.run(
        executable = ctx.executable._verify_script,
        arguments = [verify_args],
        inputs = [candidate_dts, golden_dts, comparisons],
        outputs = [golden_stamp],
        mnemonic = "VerifyGoldenFiles",
        progress_message = "Verifying devicetree golden %{label}",
        execution_requirements = execution_requirements,
    )
    return golden_stamp

def _devicetree_impl(ctx):
    output_dtb = compile_dtb(
        ctx,
        rule_name = "devicetree",
        output_basename = ctx.label.name + ".dtb",
    )

    decompiled_dts = ctx.actions.declare_file(
        ctx.label.name + "/" + ctx.label.name + ".decompiled.dts",
    )
    decompile_dtb(
        ctx,
        dtb_file = output_dtb,
        output_dts = decompiled_dts,
    )

    golden_stamp = _verify_golden_dts(
        ctx,
        candidate_dts = decompiled_dts,
        golden_dts = ctx.file.golden,
    )

    return [
        DefaultInfo(
            files = depset([output_dtb]),
            runfiles = ctx.runfiles(files = [output_dtb]),
        ),
        OutputGroupInfo(
            decompiled_dts = depset([decompiled_dts]),
            _validation = depset([golden_stamp]),
        ),
    ]

# LINT.IfChange(devicetree_rule)
devicetree = rule(
    doc = """Compiles a devicetree source into `<name>.dtb` and verifies its decompiled `.dts` against a golden.

    Equivalent to GN `devicetree()` in //build/devicetree/devicetree.gni.
    Provides `<name>.dtb` as its single `DefaultInfo` output file (suitable for
    board configurations and `resource()` targets) while running decompilation
    and golden verification automatically via the `_validation` output group.
    """,
    implementation = _devicetree_impl,
    attrs = DTB_COMPILE_ATTRS | {
        "golden": attr.label(
            doc = "Checked-in golden `.dts` file compared against the decompiled `.dtb`.",
            allow_single_file = True,
            mandatory = True,
        ),
        # LINT.ThenChange(//tools/devshell/contrib/check-goldens.py:bazel_golden_rules)
        "gn_release_output": attr.bool(
            doc = "Unused in Bazel. `bazel2gn` converts it to GN `release_output` (`exported_files` build API).",
            default = False,
        ),
        "_verify_script": attr.label(
            default = "//build/testing:verify_golden_files",
            executable = True,
            cfg = "exec",
        ),
    },
)
