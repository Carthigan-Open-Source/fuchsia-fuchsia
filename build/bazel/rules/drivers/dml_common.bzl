# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Package-private rule implementation helpers for compiling DML files with dmlc."""

load("//build/bazel/rules/components:cml_shard.bzl", "FuchsiaCmlShardInfo")
load(":providers.bzl", "DmlConstantsInfo")

visibility("private")

def _partition_includes(ctx, targets, *, allow_cml = False):
    dml_transitive = []
    cml_deps = []
    for dep in targets:
        if DmlConstantsInfo in dep:
            dml_transitive.append(dep[DmlConstantsInfo].transitive_sources)
        elif allow_cml and FuchsiaCmlShardInfo in dep:
            cml_deps.append(dep)
        elif dep.label.name.endswith(".dml"):
            dml_transitive.append(dep[DefaultInfo].files)
        elif allow_cml and dep.label.name.endswith(".cml"):
            cml_deps.append(dep)
        else:
            expected = (
                "a `.cml` file, `cml_shard()` target (`FuchsiaCmlShardInfo`), `.dml` file, or `dml_constants_library()` target (`DmlConstantsInfo`)" if allow_cml else "a `.dml` file or `dml_constants_library()` target (`DmlConstantsInfo`)"
            )
            fail(
                "{}: unsupported target '{}' in `includes`: expected {}.".format(
                    ctx.label,
                    dep.label,
                    expected,
                ),
            )
    return struct(
        dml = depset(transitive = dml_transitive),
        cml_deps = cml_deps,
    )

def collect_dml_includes(ctx, targets, *, allow_cml = False):
    """Collects `.dml` Files from `includes` targets as a `depset` without flattening.

    Args:
      ctx: The rule context (for error reporting).
      targets: List of Target objects from an `includes` attribute.
      allow_cml: Whether `.cml` files and `FuchsiaCmlShardInfo` targets are
        permitted in `targets` (and skipped).

    Returns:
      A `depset` of `.dml` Files.
    """
    return _partition_includes(ctx, targets, allow_cml = allow_cml).dml

def filter_cml_shard_includes(ctx, targets):
    """Filters `.dml` / `DmlConstantsInfo` targets out of `includes`, returning CML shard targets.

    Fails if any entry has neither `FuchsiaCmlShardInfo` nor `DmlConstantsInfo`
    and does not end in `.cml` or `.dml`.

    Args:
      ctx: The rule context (for error reporting).
      targets: List of Target objects from an `includes` attribute.

    Returns:
      List of Target objects that contribute `.cml` shards.
    """
    return _partition_includes(ctx, targets, allow_cml = True).cml_deps

def dmlc_compile_driver(
        ctx,
        *,
        dmlc,
        dml,
        driver_name,
        cml_basename,
        includes = None,
        namespace = None,
        generate_bind = True,
        generate_rust = False,
        mnemonic = "DmlcCompileDriver"):
    """Declares a rule action that runs `dmlc compile-driver` on a driver's DML file.

    Shared by `dml_outputs()` and the SDK-based `dml_cc_library()` rules.

    Args:
      ctx: The rule context.
      dmlc: The dmlc executable.
      dml: The `.dml` File.
      driver_name: Name of the driver, used for the generated file names.
      cml_basename: Name of the generated component manifest file.
      includes: Optional `depset` of additional `.dml` Files included by `dml`,
        added as sandbox inputs.
      namespace: C++ namespace of the generated parser (`dmlc`'s default if None).
      generate_bind: Whether to generate `{driver_name}.bind`.
      generate_rust: Whether to generate the Rust parser `{driver_name}_parser.rs`.
      mnemonic: The mnemonic of the action.

    Returns:
      A struct with the generated Files: `cml`, `bind` (None if
      `generate_bind` is False), `parser_h`, `parser_cc`, and `parser_rs` (None
      if `generate_rust` is False).
    """
    cml = ctx.actions.declare_file(cml_basename)
    parser_h = ctx.actions.declare_file(driver_name + "_parser.h")
    parser_cc = ctx.actions.declare_file(driver_name + "_parser.cc")
    outputs = [cml, parser_h, parser_cc]

    args = ctx.actions.args()
    args.add("compile-driver")
    args.add(dml)
    args.add("--cml-output", cml)
    args.add("--h-output", parser_h)
    args.add("--cc-output", parser_cc)
    args.add("--includeroot", ".")
    args.add("--includepath", "sdk/lib")

    bind = None
    if generate_bind:
        bind = ctx.actions.declare_file(driver_name + ".bind")
        outputs.append(bind)
        args.add("--bind-output", bind)

    parser_rs = None
    if generate_rust:
        parser_rs = ctx.actions.declare_file(driver_name + "_parser.rs")
        outputs.append(parser_rs)
        args.add("--rs-output", parser_rs)

    if namespace:
        args.add("--namespace", namespace)

    ctx.actions.run(
        executable = dmlc,
        arguments = [args],
        inputs = depset(
            direct = [dml],
            transitive = [includes] if includes else [],
        ),
        outputs = outputs,
        mnemonic = mnemonic,
        progress_message = "Compiling DML for %{label}",
    )
    return struct(
        cml = cml,
        bind = bind,
        parser_h = parser_h,
        parser_cc = parser_cc,
        parser_rs = parser_rs,
    )

def dmlc_compile_board(
        ctx,
        *,
        dmlc,
        dml,
        board_name,
        out_dir,
        srcs = [],
        includes = None,
        mnemonic = "DmlcCompileBoard"):
    """Declares a rule action that runs `dmlc compile-board` on a board's DML file.

    Args:
      ctx: The rule context.
      dmlc: The dmlc executable.
      dml: The root `.dml` File.
      board_name: Name of the board, used for generated `.cml` and `.bind` file names.
      out_dir: Package-relative output subdirectory isolating generated files per target.
      srcs: Additional `.dml` shard Files included by `dml`.
      includes: Optional `depset` of additional `.dml` Files included by `dml`,
        added as sandbox inputs.
      mnemonic: The mnemonic of the action.

    Returns:
      A struct with the generated Files: `board_config`, `bind`, and `cml`.
    """
    board_config = ctx.actions.declare_file(out_dir + "/board-config.fidl")
    bind = ctx.actions.declare_file(out_dir + "/" + board_name + ".bind")
    cml = ctx.actions.declare_file(out_dir + "/" + board_name + ".cml")

    args = ctx.actions.args()
    args.add("compile-board")
    args.add(dml)
    args.add("--fidl-output", board_config)
    args.add("--bind-output", bind)
    args.add("--cml-output", cml)
    args.add("--includeroot", ".")
    args.add("--includepath", "sdk/lib")

    ctx.actions.run(
        executable = dmlc,
        arguments = [args],
        inputs = depset(
            direct = [dml] + srcs,
            transitive = [includes] if includes else [],
        ),
        outputs = [board_config, bind, cml],
        mnemonic = mnemonic,
        progress_message = "Compiling board DML for %{label}",
    )
    return struct(
        board_config = board_config,
        bind = bind,
        cml = cml,
    )

def dmlc_generate_constants(
        ctx,
        *,
        dmlc,
        src,
        language,
        out_path,
        header_path = None,
        namespace = None,
        includes = None,
        mnemonic = "DmlcGenerateConstants"):
    """Declares a rule action that runs `dmlc generate-constants` on a DML constants file.

    Args:
      ctx: The rule context.
      dmlc: The dmlc executable.
      src: The `.dml` constants File.
      language: Target language (`"cpp"` or `"rust"`).
      out_path: Package-relative output path for the generated file.
      header_path: Logical C++ header include path for deriving the include
        guard (C++ only).
      namespace: Outer C++ namespace, or `""` for no outer namespace wrapper
        (C++ only; `dmlc`'s default if None).
      includes: Optional `depset` of additional `.dml` Files transitively
        included by `src`, added as sandbox inputs.
      mnemonic: The mnemonic of the action.

    Returns:
      The generated File.
    """
    out = ctx.actions.declare_file(out_path)

    args = ctx.actions.args()
    args.add("generate-constants")
    args.add(src)
    args.add("--includeroot", ".")
    args.add("--includepath", "sdk/lib")
    if language == "cpp":
        args.add("--h-output", out)
        if header_path:
            args.add("--header-path", header_path)
        if namespace != None:
            args.add("--namespace", namespace)
    elif language == "rust":
        args.add("--rs-output", out)
    else:
        fail("Unsupported language: {}".format(language))

    ctx.actions.run(
        executable = dmlc,
        arguments = [args],
        inputs = depset(
            direct = [src],
            transitive = [includes] if includes else [],
        ),
        outputs = [out],
        mnemonic = mnemonic,
        progress_message = "Generating DML constants (" + language + ") for %{label}",
    )
    return out
