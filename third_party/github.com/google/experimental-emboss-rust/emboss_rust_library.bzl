# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel equivalent of GN `emboss_rust_library()` in //third_party/github.com/google/experimental-emboss-rust/build_defs.gni."""

load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility([
    "//build/bazel/rules/rust/tests",
    "//src/connectivity/bluetooth/sunstone/...",
])

_EMBOSS_RUNTIME_LABEL = Label("//third_party/github.com/google/experimental-emboss-rust:emboss_runtime")
_EMBOSSC_LABEL = Label("//third_party/github.com/google/experimental-emboss-rust:embossc")

def _sanitize_ident(value):
    return value.replace("/", "_").replace(".", "_").replace("-", "_")

def _resolve_import_dir(ctx, import_dir):
    if import_dir.startswith("//"):
        path = import_dir[2:].rstrip("/")
        return path if path else "."
    if import_dir.startswith("/"):
        fail("`import_dirs` entries must be package-relative or start with \"//\", got %r" % import_dir)
    parts = [p for p in [ctx.label.workspace_root, ctx.label.package, import_dir.rstrip("/")] if p and p != "."]
    return "/".join(parts) if parts else "."

def _emboss_rust_codegen_impl(ctx):
    src = ctx.file.src
    out = ctx.actions.declare_file(ctx.attr.output_name)

    args = ctx.actions.args()
    args.add("--generate", "rust")
    args.add("--no-experimental-warning")
    args.add("--output-path", ".")
    args.add("--output-file", out.path)
    args.add("--import-dir", src.dirname if src.dirname else ".")
    for import_dir in ctx.attr.import_dirs:
        args.add("--import-dir", _resolve_import_dir(ctx, import_dir))
    args.add(src)

    inputs = depset(direct = [src], transitive = [target.files for target in ctx.attr.imports])
    ctx.actions.run(
        executable = ctx.executable._embossc,
        arguments = [args],
        inputs = inputs,
        outputs = [out],
        mnemonic = "EmbossRust",
        progress_message = "Generating Rust Emboss bindings %{label}",
    )
    return [DefaultInfo(files = depset([out]))]

_emboss_rust_codegen = rule(
    doc = "Compiles a single `.emb` file into a Rust source file using `embossc`.",
    implementation = _emboss_rust_codegen_impl,
    attrs = {
        "src": attr.label(
            doc = "The `.emb` file to compile.",
            allow_single_file = [".emb"],
            mandatory = True,
        ),
        "imports": attr.label_list(
            doc = "Imported `.emb` files needed for sandboxed code generation.",
            allow_files = [".emb"],
        ),
        "import_dirs": attr.string_list(
            doc = "Directories to search for imported `.emb` files, package-relative or starting with \"//\".",
        ),
        "output_name": attr.string(
            doc = "Output path of the generated `.rs` file relative to the package bin dir.",
            mandatory = True,
        ),
        "_embossc": attr.label(
            default = _EMBOSSC_LABEL,
            executable = True,
            cfg = "exec",
        ),
    },
)

def _emboss_rust_library_impl(
        name,
        visibility,
        srcs,
        imports,
        import_dirs,
        crate_name,
        edition,
        deps,
        disable_clippy,
        rustc_flags,
        testonly):
    if len(srcs) != 1:
        fail("emboss_rust_library() requires exactly one file in `srcs`, got %d" % len(srcs))

    src = srcs[0]
    sub_name = name + "_" + _sanitize_ident(src.name)
    _emboss_rust_codegen(
        name = sub_name,
        src = src,
        imports = imports,
        import_dirs = import_dirs,
        output_name = name + ".rs",
        testonly = testonly,
        visibility = ["//visibility:private"],
    )
    generated_target = ":" + sub_name
    derived_crate_name = _sanitize_ident(crate_name if crate_name else name)

    rustc_library(
        name = name,
        srcs = [generated_target],
        crate_name = derived_crate_name,
        crate_root = generated_target,
        disable_clippy = disable_clippy,
        edition = edition,
        rustc_flags = rustc_flags,
        testonly = testonly,
        visibility = visibility,
        deps = [_EMBOSS_RUNTIME_LABEL] + deps,
    )

emboss_rust_library = macro(
    doc = """Compiles a single `.emb` file into a Rust library.

Equivalent to the GN `emboss_rust_library()` template in
//third_party/github.com/google/experimental-emboss-rust/build_defs.gni, which
bazel2gn generates from this macro via a local `.bazel2gn.json`.

The generated crate name defaults to `name` (with `.`, `/`, and `-` replaced
by `_`), matching the GN template and the `use <file>_emb` imports emitted by
the experimental Emboss Rust backend.
""",
    implementation = _emboss_rust_library_impl,
    attrs = {
        "srcs": attr.label_list(
            doc = "A single Emboss (`.emb`) source file to compile.",
            allow_files = [".emb"],
            mandatory = True,
            configurable = False,
        ),
        "imports": attr.label_list(
            doc = "Imported `.emb` files needed for sandboxed code generation and GN dependency tracking.",
            allow_files = [".emb"],
            default = [],
            configurable = False,
        ),
        "import_dirs": attr.string_list(
            doc = "Directories to search for imported `.emb` files, relative to the current package or starting with \"//\".",
            default = [],
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Name of the generated Rust crate. Defaults to `name` with `.`, `/`, and `-` replaced by `_`.",
            configurable = False,
        ),
        "edition": attr.string(
            doc = "Rust edition to compile the generated crate with.",
            default = "2024",
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = "Additional Rust dependencies forwarded to `rustc_library()` (such as imported `emboss_rust_library()` targets).",
            default = [],
        ),
        "disable_clippy": attr.bool(
            doc = "If true, disables clippy lints on the generated Rust library.",
            default = False,
            configurable = False,
        ),
        "rustc_flags": attr.string_list(
            doc = "Additional flags passed to `rustc`.",
            default = [],
        ),
        "testonly": attr.bool(
            doc = "Whether the targets are testonly.",
            default = False,
            configurable = False,
        ),
    },
)
