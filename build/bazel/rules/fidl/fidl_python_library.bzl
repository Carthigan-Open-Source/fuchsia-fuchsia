# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A py_library backed by a FIDL library."""

load("@fuchsia_build_config//:defs.bzl", "build_config")
load("@rules_python//python:py_library.bzl", "py_library")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")

visibility("private")

# LINT.IfChange(runtime_deps)
# The FIDL Python runtime imported by the generated bindings.
# TODO(https://fxbug.dev/394425397): Move these next to fidlgen_python.
_RUNTIME_DEPS = [
    "//src/developer/fuchsia-controller:fidl_bindings",
    "//src/developer/fuchsia-controller:fuchsia_controller_py",
]
# LINT.ThenChange(//build/python/fidl_python.gni:runtime_deps)

def fidl_python_library(
        *,
        name,
        fidl_library_name,
        fidl_ir_json,
        deps,
        testonly,
        visibility):
    """Generates a `py_library()` providing the Python bindings for a FIDL library.

    Like GN `fidl_python()`, the bindings are importable as
    `fidl_<fidl_library_name with "." replaced by "_">`, and depend on the
    bindings of the FIDL libraries that the library depends on.

    Unlike GN `fidl_python()`, the bindings carry no FIDL IR or ffx runtime
    data: the generated code does not load FIDL IR at runtime,
    `fuchsia_controller_py` brings the shared library of its C extension, and
    tests that need ffx provide it themselves.

    Args:
        name: String base name of the FIDL library target. The `py_library()`
            is named `<name>_python`.
        fidl_library_name: String name of the FIDL library for which bindings
            are generated.
        fidl_ir_json: `Label` pointing to a single file containing the FIDL IR
            representation of the `fidl_library_name` library.
        deps: List of `Label`s for FIDL libraries that the `fidl_library_name`
            library depends on.
        testonly: usual meaning.
        visibility: usual meaning.
    """
    python_label = name + "_python"
    generate_label = python_label + "_generate"

    # Generate the bindings in a directory named after the target, so that the
    # output stays in the namespace of the `fidl_library()` symbolic macro and
    # cannot cross into a subpackage (e.g. a `gen/` subpackage).
    gen_dir = "%s_python_gen" % name
    module_name = "fidl_" + fidl_library_name.replace(".", "_")

    # Like in GN, the bindings are only generated when something depends on
    # them, and wildcard builds skip them: fidlgen_python does not support
    # every FIDL library yet (e.g. string arrays, or some dangerous
    # identifiers).
    tags = ["manual"]

    _fidlgen_python(
        name = generate_label,
        fidl_ir_json = fidl_ir_json,
        out = "%s/%s/__init__.py" % (gen_dir, module_name),
        tags = tags,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    py_library(
        name = python_label,
        srcs = [":" + generate_label],
        imports = [gen_dir],
        # TODO(https://fxbug.dev/575968075): Make fidlgen_python generate code
        # that passes Pyrefly, and remove "no-pyrefly". The generated code is
        # only type checked with mypy, by GN `fidl_python()`.
        tags = tags + ["no-pyrefly"],
        # The FIDL Python runtime is only available on the host.
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = testonly,
        visibility = visibility,
        deps = _RUNTIME_DEPS + [
            dep.same_package_label(dep.name + "_python")
            for dep in deps
        ],
    )

def _fidlgen_python_impl(ctx):
    ir = ctx.file.fidl_ir_json
    black = ctx.file._black
    pyproject_toml = ctx.file._pyproject_toml

    inputs = [ir]
    tools = []
    arguments = [
        "--fidl-ir-json",
        ir.path,
        "--output",
        ctx.outputs.out.path,
        "--black",
        black.path if black else "",
        # Passed explicitly so that black formats the generated code the
        # same way wherever the action runs.
        "--pyproject-toml",
        pyproject_toml.path,
    ]
    if black:
        inputs.append(pyproject_toml)
        tools.append(black)

    ctx.actions.run(
        executable = ctx.executable._fidlgen_tool,
        arguments = arguments,
        inputs = inputs,
        tools = tools,
        outputs = [ctx.outputs.out],
        mnemonic = "FidlGenPython",
        progress_message = "Generating FIDL Python bindings %{output}",
    )

    return [
        DefaultInfo(files = depset([ctx.outputs.out])),
    ]

_fidlgen_python = rule(
    implementation = _fidlgen_python_impl,
    doc = "Generates the Python bindings of a FIDL library with fidlgen_python.",
    attrs = {
        "fidl_ir_json": attr.label(
            doc = "The FIDL IR for which to generate code.",
            allow_single_file = True,
            mandatory = True,
        ),
        "out": attr.output(
            doc = "Output filename.",
            mandatory = True,
        ),
        "_fidlgen_tool": attr.label(
            doc = "fidlgen_python tool.",
            executable = True,
            cfg = "exec",
            default = "@//tools/fidl/fidlgen_python",
        ),
        "_black": attr.label(
            doc = "black formatter used to format the generated code.",
            allow_single_file = True,
            cfg = "exec",
            # The CIPD black package is only available for linux-x64. On other
            # hosts, fidlgen_python treats `--black ""` as a no-op formatter.
            default = (
                "@//build/prebuilt/third_party/black" if build_config.host_tag == "linux-x64" else None
            ),
        ),
        "_pyproject_toml": attr.label(
            doc = "pyproject.toml holding the black configuration.",
            allow_single_file = True,
            default = "@//:pyproject.toml",
        ),
    },
)
