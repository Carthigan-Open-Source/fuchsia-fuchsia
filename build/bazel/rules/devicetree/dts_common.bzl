# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared attributes and action helpers for platform devicetree Bazel rules."""

load("@fuchsia_rules_common//devicetree:preprocess.bzl", "preprocess_dts")
load("@fuchsia_rules_common//devicetree:providers.bzl", "FuchsiaDeviceTreeSegmentInfo")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility("private")

# Common attributes for rules that preprocess devicetree sources with Clang
# (`devicetree_fragment`, `dtb`, and `devicetree`), required by
# `collect_dts_deps()` and `preprocess_dts_source()`.
DTS_PREPROCESS_ATTRS = {
    "hdrs": attr.label_list(
        doc = "Optional header or `.dtsi` files included directly by `srcs`. Their directories are not added to the `dtc` include path; model `.dtsi` files in other directories as `devicetree_fragment()` deps instead.",
        allow_files = True,
        default = [],
    ),
    "deps": attr.label_list(
        doc = "Dependencies providing C headers (`CcInfo`) or devicetree fragments (`FuchsiaDeviceTreeSegmentInfo`).",
        providers = [[CcInfo], [FuchsiaDeviceTreeSegmentInfo]],
        default = [],
    ),
    "_preprocessor": attr.label(
        default = "@prebuilt_clang//:bin/clang-cpp",
        executable = True,
        allow_single_file = True,
        cfg = "exec",
    ),
}

# Common attributes for rules that compile `.dts` or `.dts.S` sources into `.dtb`
# blobs (`dtb` and `devicetree`), required by `compile_dtb()` and
# `decompile_dtb()`.
DTB_COMPILE_ATTRS = DTS_PREPROCESS_ATTRS | {
    "srcs": attr.label_list(
        doc = "Singleton list containing the `.dts` or `.dts.S` source file to compile.",
        allow_files = [".dts", ".dts.S"],
        mandatory = True,
    ),
    "dtcflags": attr.string_list(
        doc = "Additional flags passed to `dtc`.",
        default = [],
    ),
    "_dtc": attr.label(
        default = "//build/prebuilt/third_party/dtc",
        allow_single_file = True,
        cfg = "exec",
    ),
    "_dtc_py": attr.label(
        default = "//build/devicetree:dtc_py",
        executable = True,
        cfg = "exec",
    ),
}

def collect_dts_deps(*, deps):
    """Collects C++ compilation context and devicetree fragment providers from `deps`.

    Args:
        deps: List of `Target` dependencies from `ctx.attr.deps`.

    Returns:
        A `struct` with lists of transitive `depset`s for `cc_includes`,
        `cc_quote_includes`, `cc_system_includes`, `cc_defines`, `cc_headers`,
        `fragment_includes`, and `fragment_files`.
    """
    cc_includes = []
    cc_quote_includes = []
    cc_system_includes = []
    cc_defines = []
    cc_headers = []
    fragment_includes = []
    fragment_files = []

    for dep in deps:
        if FuchsiaDeviceTreeSegmentInfo in dep:
            fragment_includes.append(dep[FuchsiaDeviceTreeSegmentInfo].includes)
            fragment_files.append(dep[FuchsiaDeviceTreeSegmentInfo].files)
        if CcInfo in dep:
            cc_ctx = dep[CcInfo].compilation_context
            cc_includes.append(cc_ctx.includes)
            cc_quote_includes.append(cc_ctx.quote_includes)
            cc_system_includes.append(cc_ctx.system_includes)
            cc_defines.append(cc_ctx.defines)
            cc_headers.append(cc_ctx.headers)

    return struct(
        cc_includes = cc_includes,
        cc_quote_includes = cc_quote_includes,
        cc_system_includes = cc_system_includes,
        cc_defines = cc_defines,
        cc_headers = cc_headers,
        fragment_includes = fragment_includes,
        fragment_files = fragment_files,
    )

def preprocess_dts_source(ctx, *, source, output_file, deps_info):
    """Preprocesses a `.dts.S` or `.dtsi.S` source file with Clang.

    Callers must include `DTS_PREPROCESS_ATTRS` in their rule `attrs`.

    Args:
        ctx: Rule context.
        source: Input `.dts.S` or `.dtsi.S` `File`.
        output_file: Declared output `.dts` or `.dtsi` `File`.
        deps_info: Struct returned by `collect_dts_deps()`.

    Returns:
        The preprocessed `output_file`.
    """
    return preprocess_dts(
        ctx,
        preprocessor = ctx.executable._preprocessor,
        source = source,
        output_file = output_file,
        extra_include_dirs = [".", ctx.bin_dir.path],
        includes = depset(
            transitive = deps_info.cc_includes + deps_info.fragment_includes,
        ),
        quote_includes = depset(
            direct = [h.dirname or "." for h in ctx.files.hdrs],
            transitive = deps_info.cc_quote_includes,
        ),
        system_includes = depset(transitive = deps_info.cc_system_includes),
        defines = depset(transitive = deps_info.cc_defines),
        inputs = depset(
            direct = ctx.files.hdrs,
            transitive = deps_info.cc_headers + deps_info.fragment_files,
        ),
        mnemonic = "DtsPreprocess",
        progress_message = "Preprocessing devicetree %{label}",
    )

def compile_dtb(ctx, *, rule_name, output_basename = None):
    """Compiles a `.dts` or `.dts.S` source file into a `.dtb` blob.

    Callers must include `DTB_COMPILE_ATTRS` in their rule `attrs`.

    Args:
        ctx: Rule context.
        rule_name: Name of the calling rule for diagnostic messages.
        output_basename: Optional `.dtb` basename. Defaults to `<src_stem>.dtb`.

    Returns:
        The compiled `.dtb` output `File`.
    """
    if len(ctx.files.srcs) != 1:
        fail("%s() requires exactly one `.dts` or `.dts.S` file in `srcs`, got %d." % (
            rule_name,
            len(ctx.files.srcs),
        ))

    source = ctx.files.srcs[0]
    if not (source.basename.endswith(".dts") or source.basename.endswith(".dts.S")):
        fail("%s() `srcs` file must end with `.dts` or `.dts.S`, got `%s`." % (
            rule_name,
            source.basename,
        ))

    deps_info = collect_dts_deps(deps = ctx.attr.deps)

    if source.basename.endswith(".dts.S"):
        preprocessed_dts = ctx.actions.declare_file(
            ctx.label.name + "/" + source.basename.removesuffix(".S"),
        )
        dts_file = preprocess_dts_source(
            ctx,
            source = source,
            output_file = preprocessed_dts,
            deps_info = deps_info,
        )
    else:
        dts_file = source

    dtb_filename = output_basename or (dts_file.basename.removesuffix(".dts") + ".dtb")
    output_dtb = ctx.actions.declare_file(ctx.label.name + "/" + dtb_filename)

    includes_file = ctx.actions.declare_file(
        ctx.label.name + "/" + ctx.label.name + ".includes.txt",
    )
    includes_args = ctx.actions.args()
    includes_args.set_param_file_format("multiline")
    includes_args.add_all(depset(
        direct = [source.dirname or "."] if dts_file != source else [],
        transitive = deps_info.fragment_includes,
    ))
    ctx.actions.write(
        output = includes_file,
        content = includes_args,
    )

    dtc_args = ctx.actions.args()
    dtc_args.add("compile")
    dtc_args.add(ctx.file._dtc)
    dtc_args.add(dts_file)
    dtc_args.add(output_dtb)
    dtc_args.add("-")
    dtc_args.add(includes_file)
    dtc_args.add_all(ctx.attr.dtcflags)

    ctx.actions.run(
        executable = ctx.executable._dtc_py,
        arguments = [dtc_args],
        inputs = depset(
            direct = [dts_file, includes_file] + ctx.files.hdrs,
            transitive = deps_info.fragment_files,
        ),
        tools = [ctx.file._dtc],
        outputs = [output_dtb],
        mnemonic = "DtbCompile",
        progress_message = "Compiling devicetree %{label}",
    )

    return output_dtb

def decompile_dtb(ctx, *, dtb_file, output_dts):
    """Decompiles a `.dtb` blob into a sorted `.dts` source file using `dtc.py`.

    Callers must include `DTB_COMPILE_ATTRS` in their rule `attrs`.

    Args:
        ctx: Rule context.
        dtb_file: Compiled `.dtb` `File` to decompile.
        output_dts: Declared `.dts` output `File`.

    Returns:
        The decompiled `output_dts` `File`.
    """
    dtc_args = ctx.actions.args()
    dtc_args.add("decompile")
    dtc_args.add(ctx.file._dtc)
    dtc_args.add(dtb_file)
    dtc_args.add(output_dts)
    dtc_args.add_all(ctx.attr.dtcflags)

    ctx.actions.run(
        executable = ctx.executable._dtc_py,
        arguments = [dtc_args],
        inputs = [dtb_file],
        tools = [ctx.file._dtc],
        outputs = [output_dts],
        mnemonic = "DtbDecompile",
        progress_message = "Decompiling devicetree %{label}",
    )

    return output_dts
