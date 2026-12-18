# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Build-time FIDL code and proof generation symbolic macros for VX.

Runs `//tools/fidl/fidlgen_curry` on compiled `fidlc` `*.fidl.json` IR targets at
Bazel build time and wires the generated Rust crates, Lean declarative schemas,
coding-table proof modules, Rust-vs-Lean coding-table `.rodata` blob parity
tests, IR-conformance proofs, and `lean_env_audit` tests into Fuchsia's platform
`vx_rust_library`, `lean_library`, `lean_proof_test`, and `host_test` rules.
No generated Rust or Lean file is ever checked into git.
"""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/fidl:providers.bzl", "FidlLibraryInfo")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/vx:lean_library.bzl", "lean_library")
load("//build/vx:lean_proof_test.bzl", "lean_proof_test")
load("//build/vx:vx_rust_library.bzl", "vx_rust_library")

visibility([
    "//build/vx/...",
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//tools/fidl/fidlgen_curry/...",
    "//vendor/...",
])

_SCHEMA_DEP = "//sdk/vx/tcb/fidl:schema"
_IR_DEP = "//sdk/vx/tcb/fidl:ir"
_WIRE_DEP = "//sdk/vx/tcb/fidl:wire"
_CODING_TABLE_MODEL_DEP = "//tools/fidl/fidlgen_curry/codegen/coding_table:model"

_DECODERS_DEPS = [
    "//sdk/vx/tcb/fidl:persist",
    "//sdk/vx/tcb/fidl:schema",
    "//sdk/vx/tcb/fidl:wire",
]

_DEFAULT_VX_RUST_DEPS = [
    "//sdk/vx/curry:curry_abi",
    "//sdk/vx/vx_fidl",
    "//sdk/vx/vx_fidl:vx_fidl_async_client",
    "//sdk/vx/vx_fidl:vx_fidl_codec",
    "//sdk/vx/vx_fidl_wire",
    "//sdk/vx/vx_fidl_wire:vx_fidl_walk",
    "//sdk/vx/vx_types",
    "//sdk/vx/vx_zx",
]

_TAGS_DOC = "Optional Bazel tags applied to generated targets."

def _pkg_out_module(pkg, target_name, stem):
    prefix = (pkg + "/") if pkg else ""
    return (prefix + target_name + "_out/" + stem).replace("/", ".")

def _pkg_schema_module(pkg, target_name):
    return _pkg_out_module(pkg, target_name, "Schema")

def _schema_module(name):
    """Lean module name of `<name>_out/Schema.lean` generated in this package."""
    return _pkg_schema_module(native.package_name(), name)

def _default_namespace(lib_name):
    """Derives `FidlGen.<Pascal.Case>` from a FIDL library target name."""
    parts = []
    for seg in lib_name.split("."):
        parts.append("".join([w[:1].upper() + w[1:] for w in seg.split("_") if w]))
    return "FidlGen." + ".".join(parts)

def _label_schema_module(schema_label):
    """Lean module name of a `fidl_curry_schema` target `Label`."""
    return _pkg_schema_module(schema_label.package, schema_label.name)

def _short_path(f):
    return f.short_path

def _collect_dep_irs(fidl_json_target, explicit_dep_ir_files):
    transitive = (
        [fidl_json_target[FidlLibraryInfo].dep_irs] if FidlLibraryInfo in fidl_json_target else []
    )
    return depset(direct = explicit_dep_ir_files, transitive = transitive)

def _validate_extra_types(extra_types):
    if not extra_types:
        return
    for tok in extra_types:
        if not tok.strip() or "," in tok or "'" in tok:
            fail("fidl_curry_library: invalid extra_types entry {}".format(repr(tok)))

def _fidlgen_curry_run_impl(ctx):
    _validate_extra_types(ctx.attr.extra_types)
    dep_irs = _collect_dep_irs(ctx.attr.fidl_json, ctx.files.dep_irs)
    args = ctx.actions.args()
    args.add("--ir", ctx.file.fidl_json)
    args.add_all(dep_irs, before_each = "--dep-ir")
    if ctx.attr.protocols:
        args.add("--protocols=" + ",".join(ctx.attr.protocols))
    if ctx.attr.extra_types:
        args.add("--extra-types=" + ",".join(ctx.attr.extra_types))
    args.add("--namespace", ctx.attr.namespace)
    if ctx.attr.crate_name:
        args.add("--crate-name", ctx.attr.crate_name)
    if ctx.attr.schema_module:
        args.add("--schema-module", ctx.attr.schema_module)
    if ctx.attr.out_flag:
        args.add(ctx.attr.out_flag, ctx.outputs.outs[0])
    if ctx.attr.emit_out_dir:
        args.add("--out-dir=" + ctx.outputs.outs[0].dirname)
    args.add_all(ctx.attr.extra_args)
    ctx.actions.run(
        executable = ctx.executable._tool,
        arguments = [args],
        inputs = depset(direct = [ctx.file.fidl_json], transitive = [dep_irs]),
        outputs = ctx.outputs.outs,
        mnemonic = "FidlgenCurry",
        progress_message = "Generating VX FIDL outputs for " + str(ctx.label),
    )
    return [DefaultInfo(files = depset(ctx.outputs.outs))]

_fidlgen_curry_run = rule(
    doc = "Invokes `//tools/fidl/fidlgen_curry`, inferring transitive `dep_irs` from `FidlLibraryInfo` when present.",
    implementation = _fidlgen_curry_run_impl,
    attrs = {
        "fidl_json": attr.label(mandatory = True, allow_single_file = True),
        "dep_irs": attr.label_list(default = [], allow_files = True),
        "protocols": attr.string_list(default = []),
        "extra_types": attr.string_list(default = []),
        "namespace": attr.string(mandatory = True),
        "crate_name": attr.string(default = ""),
        "schema_module": attr.string(default = ""),
        "outs": attr.output_list(mandatory = True, allow_empty = False),
        "out_flag": attr.string(default = ""),
        "emit_out_dir": attr.bool(default = False),
        "extra_args": attr.string_list(default = []),
        "_tool": attr.label(
            default = Label("//tools/fidl/fidlgen_curry"),
            executable = True,
            cfg = "exec",
        ),
    },
)

def _fidlgen_ir_verify_runner_impl(ctx):
    dep_irs = _collect_dep_irs(ctx.attr.fidl_json, ctx.files.dep_irs)
    dep_list = ctx.actions.declare_file(ctx.label.name + ".dep_irs")
    dep_list_args = ctx.actions.args()
    dep_list_args.set_param_file_format("multiline")
    dep_list_args.add_all(dep_irs, map_each = _short_path)
    ctx.actions.write(output = dep_list, content = dep_list_args)

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(
        output = runner,
        content = (
            "#!/usr/bin/env bash\n" +
            "set -euo pipefail\n" +
            "export RUNFILES_DIR=\"${{RUNFILES_DIR:-$0.runfiles}}\"\n" +
            "rf=\"$RUNFILES_DIR/{ws}\"\n" +
            "dep_args=()\n" +
            "while IFS= read -r rel; do\n" +
            "  [ -n \"$rel\" ] && dep_args+=(--dep-ir \"$rf/$rel\")\n" +
            "done < \"$rf/{dep_list}\"\n" +
            "exec \"$rf/{tool}\" \"${{dep_args[@]}}\" \"$@\"\n"
        ).format(
            ws = ctx.workspace_name,
            dep_list = dep_list.short_path,
            tool = ctx.executable._tool.short_path,
        ),
        is_executable = True,
    )
    runfiles = ctx.runfiles(
        files = [dep_list, ctx.executable._tool],
        transitive_files = dep_irs,
    ).merge(ctx.attr._tool[DefaultInfo].default_runfiles)
    return [DefaultInfo(executable = runner, runfiles = runfiles)]

_fidlgen_ir_verify_runner = rule(
    doc = "Wraps `verify_ir_literal` with `--dep-ir` flags inferred from `FidlLibraryInfo`.",
    implementation = _fidlgen_ir_verify_runner_impl,
    executable = True,
    attrs = {
        "fidl_json": attr.label(mandatory = True, allow_single_file = True),
        "dep_irs": attr.label_list(default = [], allow_files = True),
        "_tool": attr.label(
            default = Label("//tools/fidl/fidlgen_curry/schema:verify_ir_literal"),
            executable = True,
            cfg = "target",
        ),
    },
)

def _emit_ir_conformance_tests(
        *,
        name,
        ir_conformance_lean,
        schema_target,
        fidl_json,
        dep_irs,
        protocols,
        extra_types,
        namespace,
        tags):
    """Emits `<name>_ir_conformance_test` (`lean_proof_test`) and `<name>_ir_json_verify_test` (`host_test`)."""
    lean_proof_test(
        name = name + "_ir_conformance_test",
        size = "small",
        src = ":" + ir_conformance_lean,
        deps = [schema_target, _SCHEMA_DEP, _IR_DEP],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
    )
    _validate_extra_types(extra_types)
    verify_args = [
        "--ir",
        "$(rootpath {})".format(fidl_json),
    ]
    if protocols:
        verify_args.extend(["--protocols", ",".join(protocols)])
    if extra_types:
        verify_args.extend(["--extra-types", ",".join(extra_types)])
    verify_args.extend([
        "--ir-conformance",
        "$(rootpath :{})".format(ir_conformance_lean),
        "--namespace",
        namespace,
    ])
    runner_name = name + "_ir_json_verify_runner"
    _fidlgen_ir_verify_runner(
        name = runner_name,
        fidl_json = fidl_json,
        dep_irs = dep_irs,
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = True,
    )
    host_test(
        name = name + "_ir_json_verify_test",
        size = "small",
        binary = ":" + runner_name,
        data = [fidl_json, ":" + ir_conformance_lean],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        test_args = verify_args,
    )

def _emit_module_audit_test(
        *,
        gen_name,
        test_name,
        out_lean,
        import_module,
        dep_target,
        tags):
    """Emits a `lean_proof_test` wrapper that runs `leanchecker` + `lean_env_audit` on `dep_target`."""
    native.genrule(
        name = gen_name,
        outs = [out_lean],
        cmd = (
            "printf '%s\\n' " +
            "'-- Copyright 2026 The Fuchsia Authors. All rights reserved.' " +
            "'-- Use of this source code is governed by a BSD-style license that can be' " +
            "'-- found in the LICENSE file.' " +
            "'import {}' > $@"
        ).format(import_module),
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        testonly = True,
    )
    lean_proof_test(
        name = test_name,
        size = "small",
        src = ":" + out_lean,
        deps = [dep_target],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
    )

def _fidl_curry_spec_decoders_impl(
        name,
        visibility,
        fidl_json,
        schema,
        namespace,
        dep_irs,
        protocols,
        extra_types,
        decoders_namespace,
        role,
        testonly,
        tags):
    if role == "trusted":
        fail("fidl_curry_spec_decoders: generated decoder modules must never be trusted")
    decoders_lean = name + "_out/Decoders.lean"
    decoders_audit_lean = name + "_out/DecodersAudit.lean"
    schema_module = _label_schema_module(schema)
    ns_args = ["--decoders-namespace", decoders_namespace] if decoders_namespace else []
    _fidlgen_curry_run(
        name = name + "_gen",
        fidl_json = fidl_json,
        dep_irs = dep_irs,
        protocols = protocols,
        extra_types = extra_types,
        namespace = namespace,
        schema_module = schema_module,
        outs = [decoders_lean],
        out_flag = "--emit-spec-decoders",
        extra_args = ns_args,
        testonly = testonly,
        tags = tags,
    )
    lean_library(
        is_module = False,
        name = name,
        src = ":" + decoders_lean,
        role = role,
        deps = [schema] + _DECODERS_DEPS,
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        testonly = testonly,
    )
    _emit_module_audit_test(
        gen_name = name + "_audit_gen",
        test_name = name + "_audit_test",
        out_lean = decoders_audit_lean,
        import_module = _pkg_out_module(native.package_name(), name, "Decoders"),
        dep_target = ":" + name,
        tags = tags,
    )

fidl_curry_spec_decoders = macro(
    doc = "Generates a definitions-only Lean `Decoders` module of typed protocol ADTs and decoders.",
    implementation = _fidl_curry_spec_decoders_impl,
    attrs = {
        "fidl_json": attr.label(
            mandatory = True,
            configurable = False,
            doc = "Label of the compiled `fidlc` `*.fidl.json` IR target.",
        ),
        "schema": attr.label(
            mandatory = True,
            configurable = False,
            doc = "Label of the `fidl_curry_schema` target providing the base schema.",
        ),
        "namespace": attr.string(
            mandatory = True,
            configurable = False,
            doc = "Lean namespace of the base schema definitions.",
        ),
        "dep_irs": attr.label_list(
            default = [],
            configurable = False,
            doc = "Optional extra dependency `*.fidl.json` IR labels (inferred automatically from `FidlLibraryInfo` when `fidl_json` is a `fidl_library()` target).",
        ),
        "protocols": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified protocol names to include.",
        ),
        "extra_types": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified local type names (`struct`, `table`, `union`, `enum`, or `bits`) to retain (alongside `protocols`, or standalone when `protocols` is empty).",
        ),
        "decoders_namespace": attr.string(
            default = "",
            configurable = False,
            doc = "Optional Lean namespace override for generated decoders.",
        ),
        "role": attr.string(
            default = "spec",
            configurable = False,
            doc = "VX Lean trust role (`'spec'` by default; `'trusted'` is forbidden).",
        ),
        "testonly": attr.bool(
            default = False,
            configurable = False,
            doc = "Whether generated targets are testonly.",
        ),
        "tags": attr.string_list(
            default = [],
            configurable = False,
            doc = _TAGS_DOC,
        ),
    },
)

def _fidl_curry_schema_impl(
        name,
        visibility,
        fidl_json,
        namespace,
        dep_irs,
        protocols,
        extra_types,
        emit_decoders,
        decoders_namespace,
        emit_ir_conformance,
        role,
        testonly,
        tags):
    if role == "trusted":
        fail("fidl_curry_schema: generated schema modules must never be trusted")
    schema_lean = name + "_out/Schema.lean"
    _fidlgen_curry_run(
        name = name + "_gen",
        fidl_json = fidl_json,
        dep_irs = dep_irs,
        protocols = protocols,
        extra_types = extra_types,
        namespace = namespace,
        outs = [schema_lean],
        out_flag = "--out-schema",
        testonly = testonly,
        tags = tags,
    )
    lean_library(
        is_module = False,
        name = name,
        src = ":" + schema_lean,
        role = role,
        deps = [_SCHEMA_DEP],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        testonly = testonly,
    )
    if emit_ir_conformance:
        ir_conformance_lean = name + "_out/IrConformance.lean"
        schema_module = _schema_module(name)
        _fidlgen_curry_run(
            name = name + "_ir_conformance_gen",
            fidl_json = fidl_json,
            dep_irs = dep_irs,
            protocols = protocols,
            extra_types = extra_types,
            namespace = namespace,
            schema_module = schema_module,
            outs = [ir_conformance_lean],
            out_flag = "--emit-ir-conformance",
            testonly = testonly,
            tags = tags,
        )
        _emit_ir_conformance_tests(
            name = name,
            ir_conformance_lean = ir_conformance_lean,
            schema_target = ":" + name,
            fidl_json = fidl_json,
            dep_irs = dep_irs,
            protocols = protocols,
            extra_types = extra_types,
            namespace = namespace,
            tags = tags,
        )
    if emit_decoders:
        decoders_name = name + "_decoders"
        fidl_curry_spec_decoders(
            name = decoders_name,
            fidl_json = fidl_json,
            schema = ":" + name,
            namespace = namespace,
            dep_irs = dep_irs,
            protocols = protocols,
            extra_types = extra_types,
            decoders_namespace = decoders_namespace,
            role = role,
            visibility = visibility,
            testonly = testonly,
            tags = tags,
        )

fidl_curry_schema = macro(
    doc = "Generates a declarative Lean `Schema` target (`role = 'spec'` by default) from `fidlc` IR.",
    implementation = _fidl_curry_schema_impl,
    attrs = {
        "fidl_json": attr.label(
            mandatory = True,
            configurable = False,
            doc = "Label of the compiled `fidlc` `*.fidl.json` IR target.",
        ),
        "namespace": attr.string(
            mandatory = True,
            configurable = False,
            doc = "Lean namespace for generated schema definitions.",
        ),
        "dep_irs": attr.label_list(
            default = [],
            configurable = False,
            doc = "Optional extra dependency `*.fidl.json` IR labels (inferred automatically from `FidlLibraryInfo` when `fidl_json` is a `fidl_library()` target).",
        ),
        "protocols": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified protocol names to include.",
        ),
        "extra_types": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified local type names (`struct`, `table`, `union`, `enum`, or `bits`) to retain (alongside `protocols`, or standalone when `protocols` is empty).",
        ),
        "emit_decoders": attr.bool(
            default = False,
            configurable = False,
            doc = "Whether to also emit `:<name>_decoders`.",
        ),
        "decoders_namespace": attr.string(
            default = "",
            configurable = False,
            doc = "Optional Lean namespace override for `:<name>_decoders`.",
        ),
        "emit_ir_conformance": attr.bool(
            default = True,
            configurable = False,
            doc = "Whether to emit IR-conformance and raw-JSON parity tests.",
        ),
        "role": attr.string(
            default = "spec",
            configurable = False,
            doc = "VX Lean trust role (`'spec'` by default; `'trusted'` is forbidden).",
        ),
        "testonly": attr.bool(
            default = False,
            configurable = False,
            doc = "Whether generated targets are testonly.",
        ),
        "tags": attr.string_list(
            default = [],
            configurable = False,
            doc = _TAGS_DOC,
        ),
    },
)

def _fidl_curry_library_impl(
        name,
        visibility,
        fidl_json,
        namespace,
        schema,
        dep_irs,
        protocols,
        extra_types,
        crate_name,
        fidl_crate_name,
        facets,
        arch,
        role,
        emit_arm64_proofs,
        rustc_flags,
        testonly,
        tags):
    _ = emit_arm64_proofs  # Reserved until AArch64 lifting rules land in-tree.
    if role == "trusted":
        fail("fidl_curry_library: generated libraries must never be trusted")
    if not facets:
        fail("fidl_curry_library: facets must be non-empty")

    lib_name = fidl_json.name
    if not namespace:
        namespace = _default_namespace(lib_name)

    crate = crate_name if crate_name else (name + "_fidl")
    fidl_crate = fidl_crate_name if fidl_crate_name else (
        "fidl_" + (crate[:-5] if crate.endswith("_fidl") else crate)
    )

    out_dir_rel = name + "_out"
    schema_lean = out_dir_rel + "/Schema.lean"
    ir_conformance_lean = out_dir_rel + "/IrConformance.lean"
    fidl_rs = out_dir_rel + "/fidl.rs"
    coding_table_lean = out_dir_rel + "/CodingTable.lean"
    coding_table_audit_lean = out_dir_rel + "/CodingTableAudit.lean"
    manifest_json = out_dir_rel + "/manifest.json"

    inline_schema_name = name + "_schema"
    emit_kinds = []
    outs = []
    if schema != None:
        schema_target = schema
        schema_module = _label_schema_module(schema)
    else:
        schema_target = ":" + inline_schema_name
        schema_module = _schema_module(name)
        emit_kinds += ["schema", "ir-conformance"]
        outs += [schema_lean, ir_conformance_lean]

    emit_kinds += ["unified-rs", "coding-table-lean"]
    outs += [fidl_rs, coding_table_lean, manifest_json]

    _fidlgen_curry_run(
        name = name + "_gen",
        fidl_json = fidl_json,
        dep_irs = dep_irs,
        protocols = protocols,
        extra_types = extra_types,
        namespace = namespace,
        crate_name = fidl_crate,
        schema_module = schema_module,
        outs = outs,
        emit_out_dir = True,
        extra_args = [
            "--fidl-crate-name",
            fidl_crate,
            "--coding-table-sym",
            "CODING_TABLE",
            "--arch=" + arch,
            "--emit=" + ",".join(emit_kinds),
            "--facets=" + ",".join(facets),
        ],
        testonly = testonly,
        tags = tags,
    )

    if schema == None:
        lean_library(
            is_module = False,
            name = inline_schema_name,
            src = ":" + schema_lean,
            role = role,
            deps = [_SCHEMA_DEP],
            tags = tags,
            target_compatible_with = HOST_OS_CONSTRAINTS,
            visibility = visibility,
            testonly = testonly,
        )
        _emit_ir_conformance_tests(
            name = name,
            ir_conformance_lean = ir_conformance_lean,
            schema_target = schema_target,
            fidl_json = fidl_json,
            dep_irs = dep_irs,
            protocols = protocols,
            extra_types = extra_types,
            namespace = namespace,
            tags = tags,
        )

    rust_deps = list(_DEFAULT_VX_RUST_DEPS)
    if "persist" in facets and "//sdk/vx/vx_fidl_wire:vx_fidl_persist" not in rust_deps:
        rust_deps.append("//sdk/vx/vx_fidl_wire:vx_fidl_persist")

    vx_rust_library(
        name = name + "_fidl_rs",
        srcs = [":" + fidl_rs],
        crate_name = fidl_crate,
        crate_root = ":" + fidl_rs,
        proc_macro_deps = ["//sdk/vx/curry"],
        rustc_flags = rustc_flags,
        tags = tags,
        testonly = testonly,
        visibility = visibility,
        deps = rust_deps,
    )

    coding_table_name = name + "_coding_table"
    lean_library(
        is_module = False,
        name = coding_table_name,
        src = ":" + coding_table_lean,
        role = role,
        deps = [
            schema_target,
            _CODING_TABLE_MODEL_DEP,
            _SCHEMA_DEP,
            _WIRE_DEP,
        ],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = visibility,
        testonly = testonly,
    )
    _emit_module_audit_test(
        gen_name = name + "_coding_table_audit_gen",
        test_name = name + "_coding_table_audit_test",
        out_lean = coding_table_audit_lean,
        import_module = _pkg_out_module(native.package_name(), name, "CodingTable"),
        dep_target = ":" + coding_table_name,
        tags = tags,
    )
    host_test(
        name = name + "_coding_table_blob_verify_test",
        size = "small",
        binary = "//tools/fidl/fidlgen_curry/codegen/coding_table:verify_coding_table_blob",
        data = [":" + fidl_rs, ":" + coding_table_lean],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        test_args = [
            "--rust",
            "$(rootpath :{})".format(fidl_rs),
            "--lean",
            "$(rootpath :{})".format(coding_table_lean),
            "--symbol",
            "CODING_TABLE",
        ],
    )

_fidl_curry_library = macro(
    doc = "Generates `#![no_std]` Rust FIDL bindings and Lean coding-table proofs from `fidlc` IR.",
    implementation = _fidl_curry_library_impl,
    attrs = {
        "fidl_json": attr.label(
            mandatory = True,
            configurable = False,
            doc = "Label of the compiled `fidlc` `*.fidl.json` IR target (defaulted to `:<package_basename>` by `fidl_curry_library`).",
        ),
        "namespace": attr.string(
            default = "",
            configurable = False,
            doc = "Lean namespace for generated schema and coding-table modules (defaults to `FidlGen.<PascalCase>` from `fidl_json`).",
        ),
        "schema": attr.label(
            default = None,
            configurable = False,
            doc = "Optional label of an existing `fidl_curry_schema` target to reuse.",
        ),
        "dep_irs": attr.label_list(
            default = [],
            configurable = False,
            doc = "Optional extra dependency `*.fidl.json` IR labels (inferred automatically from `FidlLibraryInfo` when `fidl_json` is a `fidl_library()` target).",
        ),
        "protocols": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified protocol names to include.",
        ),
        "extra_types": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional subset of qualified local type names (`struct`, `table`, `union`, `enum`, or `bits`) to retain (alongside `protocols`, or standalone when `protocols` is empty).",
        ),
        "crate_name": attr.string(
            default = "",
            configurable = False,
            doc = "Optional legacy crate stem used to derive `fidl_crate_name`.",
        ),
        "fidl_crate_name": attr.string(
            default = "",
            configurable = False,
            doc = "Optional Rust crate name override for `:<name>_fidl_rs`.",
        ),
        "facets": attr.string_list(
            default = ["types", "coding_table"],
            configurable = False,
            doc = "Composable Rust facets to emit (`types`, `coding_table`, `server`, `sync_client`, `async_client`, `persist`).",
        ),
        "arch": attr.string(
            default = "arm64",
            configurable = False,
            doc = "Target ABI configuration (`arm64`, `x86_64`, or `riscv64`).",
        ),
        "role": attr.string(
            default = "proof",
            configurable = False,
            doc = "VX Lean trust role (`'proof'` by default; `'trusted'` is forbidden).",
        ),
        "emit_arm64_proofs": attr.bool(
            default = False,
            configurable = False,
            doc = "Reserved toggle for AArch64 lifted binary proof rules.",
        ),
        "rustc_flags": attr.string_list(
            default = [],
            configurable = False,
            doc = "Optional extra `rustc` flags forwarded to `:<name>_fidl_rs`.",
        ),
        "testonly": attr.bool(
            default = False,
            configurable = False,
            doc = "Whether generated targets are testonly.",
        ),
        "tags": attr.string_list(
            default = [],
            configurable = False,
            doc = _TAGS_DOC,
        ),
    },
)

def fidl_curry_library(*, name, fidl_json = None, visibility = None, testonly = False, **kwargs):
    """Generates `#![no_std]` Rust FIDL bindings and Lean coding-table proofs from `fidlc` IR.

    Defaults `fidl_json` to `:<package_basename>` (in the caller's package, so
    Bazel checks visibility against the caller rather than `//build/vx`) and
    `visibility` to `["//sdk/vx:clients"]` when omitted on non-`testonly`
    targets (pass an explicit `visibility`, e.g. `["//visibility:private"]`, for
    restricted FIDL libraries). Wraps `_fidl_curry_library` because Bazel symbolic
    macros bind constructed labels to `//build/vx` and pre-populate omitted
    `visibility` with `[//<pkg>:__pkg__]`, making omission indistinguishable from
    explicit `//visibility:private`.
    """
    if fidl_json == None:
        pkg = native.package_name()
        if not pkg:
            fail("fidl_curry_library: fidl_json is required in the root package")
        fidl_json = ":" + pkg.rsplit("/", 1)[-1]
    if visibility == None and not testonly:
        visibility = ["//sdk/vx:clients"]
    _fidl_curry_library(
        name = name,
        fidl_json = fidl_json,
        visibility = visibility,
        testonly = testonly,
        **kwargs
    )
