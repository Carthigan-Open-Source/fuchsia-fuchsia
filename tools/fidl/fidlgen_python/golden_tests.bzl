# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Golden file verification targets for fidlgen_python."""

load("//build/bazel/rules:golden_files.bzl", "verify_golden_files")
load("//tools/fidl/fidlc/testdata:info.bzl", "fidl_testdata_info")

visibility("private")

# //build/prebuilt/third_party/black is only available on linux-x64, and
# goldens/*.py.golden are black-formatted. Restrict targets to linux-x64 so
# non-linux-x64 hosts never attempt unformatted golden comparisons.
_LINUX_X64_CONSTRAINTS = [
    "@platforms//cpu:x86_64",
    "@platforms//os:linux",
]

_FIDL_TESTDATA_INFO = [
    info
    for info in fidl_testdata_info
    if "fidlgen_python" not in info["denylist"]
]

def _fidlgen_python_golden_impl(ctx):
    ir = ctx.file.fidl_ir_json
    black = ctx.file._black
    pyproject_toml = ctx.file._pyproject_toml

    args = ctx.actions.args()
    args.add("--fidl-ir-json", ir)
    args.add("--output", ctx.outputs.out)
    args.add("--black", black)

    # Passed explicitly so that black formats the generated code the
    # same way wherever the action runs.
    args.add("--pyproject-toml", pyproject_toml)

    ctx.actions.run(
        executable = ctx.executable.tool,
        arguments = [args],
        inputs = [ir, pyproject_toml],
        tools = [black],
        outputs = [ctx.outputs.out],
        mnemonic = "FidlGenGoldenPython",
        progress_message = "Generating Python FIDL golden candidate %{output}",
    )

    return [DefaultInfo(files = depset([ctx.outputs.out]))]

_fidlgen_python_golden = rule(
    doc = "Runs fidlgen_python with black to produce a golden candidate.",
    implementation = _fidlgen_python_golden_impl,
    attrs = {
        "tool": attr.label(
            doc = "The fidlgen_python executable to invoke.",
            executable = True,
            cfg = "exec",
            mandatory = True,
        ),
        "fidl_ir_json": attr.label(
            doc = "The FIDL IR JSON file for which to generate code.",
            allow_single_file = True,
            mandatory = True,
        ),
        "out": attr.output(
            doc = "Generated candidate Python source file.",
            mandatory = True,
        ),
        "_black": attr.label(
            doc = "black formatter used to format the generated code.",
            allow_single_file = True,
            cfg = "exec",
            default = Label("//build/prebuilt/third_party/black"),
        ),
        "_pyproject_toml": attr.label(
            doc = "pyproject.toml holding the black configuration.",
            allow_single_file = True,
            default = Label("//:pyproject.toml"),
        ),
    },
)

def _fidlgen_python_golden_tests_impl(name, visibility, golden_files):
    candidate_files = []

    for info in _FIDL_TESTDATA_INFO:
        gen_name = "%s_generate_golden_%s" % (name, info["name"])
        _fidlgen_python_golden(
            name = gen_name,
            testonly = True,
            fidl_ir_json = info["target"],
            out = "%s_golden_candidates/%s.py" % (name, info["name"]),
            target_compatible_with = _LINUX_X64_CONSTRAINTS,
            tool = ":fidlgen_python",
            visibility = ["//visibility:private"],
        )
        candidate_files.append(":" + gen_name)

    # Add dynsuite as a golden since we can't otherwise test with it.
    clientsuite_gen_name = "%s_generate_golden_clientsuite" % name
    _fidlgen_python_golden(
        name = clientsuite_gen_name,
        testonly = True,
        fidl_ir_json = "//src/tests/fidl/dynsuite/client_suite/fidl:fidl.clientsuite",
        out = "%s_golden_candidates/clientsuite.py" % name,
        target_compatible_with = _LINUX_X64_CONSTRAINTS,
        tool = ":fidlgen_python",
        visibility = ["//visibility:private"],
    )
    candidate_files.append(":" + clientsuite_gen_name)

    verify_golden_files(
        name = name,
        testonly = True,
        candidate_files = candidate_files,
        golden_files = golden_files,
        formatter_executable = "//build/prebuilt/third_party/black",
        formatter_args = [
            "--quiet",
            "--config",
            "$(execpath //:pyproject.toml)",
            "-",
        ],
        formatter_inputs = ["//:pyproject.toml"],
        target_compatible_with = _LINUX_X64_CONSTRAINTS,
        visibility = visibility,
    )

# Symbolic macro enforcing name-prefixed subtargets and visibility isolation.
# Golden source files are passed via `golden_files` from the thin wrapper below
# so Bazel registers their input file targets in the caller package without
# `exports_files()` on subdirectory paths.
_fidlgen_python_golden_tests = macro(
    doc = "Defines golden file verification targets for fidlgen_python.",
    implementation = _fidlgen_python_golden_tests_impl,
    attrs = {
        "golden_files": attr.label_list(
            doc = "Checked-in golden files paired in order with generated candidates.",
            allow_files = True,
            configurable = False,
            mandatory = True,
        ),
    },
)

def fidlgen_python_golden_tests(*, name, visibility = None):
    """Defines golden file verification targets for fidlgen_python.

    Args:
        name: Name of the `verify_golden_files` target.
        visibility: Visibility of the `verify_golden_files` target.
    """
    golden_files = [
        "goldens/%s.py.golden" % info["name"]
        for info in _FIDL_TESTDATA_INFO
    ] + [
        "goldens/clientsuite.py.golden",
    ]
    _fidlgen_python_golden_tests(
        name = name,
        golden_files = golden_files,
        visibility = visibility,
    )
