# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Package-private rule implementation helper for compiling driver DML files with dmlc."""

visibility("private")

def dmlc_compile_driver(
        ctx,
        *,
        dmlc,
        dml,
        driver_name,
        cml_basename,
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
        inputs = [dml],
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
        mnemonic = "DmlcCompileBoard"):
    """Declares a rule action that runs `dmlc compile-board` on a board's DML file.

    Args:
      ctx: The rule context.
      dmlc: The dmlc executable.
      dml: The root `.dml` File.
      board_name: Name of the board, used for generated `.cml` and `.bind` file names.
      out_dir: Package-relative output subdirectory isolating generated files per target.
      srcs: Additional `.dml` shard Files included by `dml`.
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

    ctx.actions.run(
        executable = dmlc,
        arguments = [args],
        inputs = [dml] + srcs,
        outputs = [board_config, bind, cml],
        mnemonic = mnemonic,
        progress_message = "Compiling board DML for %{label}",
    )
    return struct(
        board_config = board_config,
        bind = bind,
        cml = cml,
    )
