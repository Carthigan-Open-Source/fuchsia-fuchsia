# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Private rule to extract pydantic_core from a CIPD prebuilt wheel directory."""

visibility("private")

def _extract_pydantic_core_impl(ctx):
    init_py = ctx.actions.declare_file("pydantic_core/__init__.py")
    core_schema_py = ctx.actions.declare_file("pydantic_core/core_schema.py")
    so_file = ctx.actions.declare_file("pydantic_core/_pydantic_core.so")

    args = ctx.actions.args()
    args.add("--wheel-dir", ctx.file.wheel_dir.path)
    args.add("--output-init", init_py)
    args.add("--output-core-schema", core_schema_py)
    args.add("--output-so", so_file)
    args.add("--shlib-dir", ctx.attr.shlib_dir)

    ctx.actions.run(
        executable = ctx.executable._extractor,
        arguments = [args],
        inputs = [ctx.file.wheel_dir],
        outputs = [init_py, core_schema_py, so_file],
        mnemonic = "ExtractPydanticCore",
        progress_message = "Extracting pydantic_core wheel %{label}",
    )

    return [
        DefaultInfo(files = depset([init_py, core_schema_py, so_file])),
        OutputGroupInfo(
            py_srcs = depset([init_py, core_schema_py]),
            shared_library = depset([so_file]),
        ),
    ]

extract_pydantic_core = rule(
    implementation = _extract_pydantic_core_impl,
    doc = """Extracts pydantic_core sources and native extension from a wheel directory.

    Exposes `py_srcs` (`pydantic_core/__init__.py`, `pydantic_core/core_schema.py`)
    and `shared_library` (`pydantic_core/_pydantic_core.so`) output groups for
    consumption by `py_library`.
    """,
    attrs = {
        "wheel_dir": attr.label(
            doc = "Directory target (such as `cipd_prebuilt_directory()`) containing `pydantic_core-*.whl`.",
            allow_single_file = True,
            mandatory = True,
        ),
        "shlib_dir": attr.string(
            doc = "Build-directory-relative directory containing `_pydantic_core.so` at runtime for `.pyz` zipapps.",
            mandatory = True,
        ),
        "_extractor": attr.label(
            default = ":extract_pydantic_core_tool",
            executable = True,
            cfg = "exec",
        ),
    },
)
