# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the Fuchsia driver rules (`cc_driver()`, `rust_driver()`, and `driver_component()`)."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_build_info//:args.bzl", "target_cpu")
load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentInfo",
    "FuchsiaComponentManifestInfo",
)
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:rust_common.bzl", "rust_common")
load("//build/bazel/aspects:assert_no_deps.bzl", "assert_no_deps_aspect")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load("//build/bazel/rules/bind:providers.bzl", "DriverDmlBindInfo")
load("//build/bazel/rules/components:cml_shard.bzl", "FuchsiaCmlShardInfo")
load("//build/bazel/rules/drivers:providers.bzl", "DmlConstantsInfo", "DriverBinaryInfo")
load("//build/bazel/rules/testing:fx_test.bzl", "FuchsiaTestInfo")

visibility(["//build/bazel/rules/drivers/tests/..."])

def _end_or_fail_build(env):
    # `analysistest` normally reports failures only when the test is run, so
    # also fail analysis directly if built via `fx build`.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _has_flag_value(argv, flag, value):
    for i in range(len(argv) - 1):
        if argv[i] == flag and argv[i + 1] == value:
            return True
    return False

_DmlcConstantsActionsInfo = provider(
    doc = "Captures `DmlcGenerateConstants` actions from a target and its `hdrs` or `srcs`.",
    fields = {
        "actions": "List of structs containing `argv`, `inputs`, and `outputs` for each `DmlcGenerateConstants` action.",
    },
)

def _dmlc_constants_actions_aspect_impl(target, ctx):
    collected = [
        struct(
            argv = a.argv,
            inputs = a.inputs,
            outputs = a.outputs,
        )
        for a in target.actions
        if a.mnemonic == "DmlcGenerateConstants"
    ]
    for attr_name in ("hdrs", "srcs"):
        deps = getattr(ctx.rule.attr, attr_name, None)
        if type(deps) == "list":
            for dep in deps:
                if _DmlcConstantsActionsInfo in dep:
                    collected.extend(dep[_DmlcConstantsActionsInfo].actions)
    return [_DmlcConstantsActionsInfo(actions = collected)]

_dmlc_constants_actions_aspect = aspect(
    implementation = _dmlc_constants_actions_aspect_impl,
    attr_aspects = ["hdrs", "srcs"],
    provides = [_DmlcConstantsActionsInfo],
)

def _dml_constants_src_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = [f.short_path for f in target[DefaultInfo].files.to_list()]
    asserts.equals(env, [ctx.file.expected_src.short_path], files)

    asserts.true(
        env,
        DmlConstantsInfo in target,
        "Expected DmlConstantsInfo provider on `dml_constants_library()` primary target.",
    )
    if DmlConstantsInfo in target:
        transitive_paths = sorted([
            f.short_path
            for f in target[DmlConstantsInfo].transitive_sources.to_list()
        ])
        expected_transitive = sorted([
            f.short_path
            for f in ([ctx.file.expected_src] + ctx.files.expected_transitive_sources)
        ])
        asserts.equals(env, expected_transitive, transitive_paths)
    return _end_or_fail_build(env)

dml_constants_src_info_test = analysistest.make(
    _dml_constants_src_info_test_impl,
    doc = "Checks `DefaultInfo` and `DmlConstantsInfo` of a `dml_constants_library()` primary target.",
    attrs = {
        "expected_src": attr.label(
            doc = "Expected `.dml` source file exposed in `DefaultInfo.files`.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "expected_transitive_sources": attr.label_list(
            doc = "Additional transitive `.dml` files expected in `DmlConstantsInfo.transitive_sources`.",
            allow_files = [".dml"],
        ),
    },
)

_DmlcConstantsAttrsInfo = provider(
    doc = "Captures `tags` and `package_metadata` from a target and any underlying `DmlcGenerateConstants` generator targets.",
    fields = {
        "tags": "Tags on the target itself.",
        "metadata_labels": "List of Label objects in `package_metadata` on the target itself.",
        "gen_tags": "List of tag lists from underlying `_dmlc_generate_constants` targets.",
        "gen_metadata_labels": "List of `package_metadata` label lists from underlying `_dmlc_generate_constants` targets.",
    },
)

def _dmlc_constants_attrs_aspect_impl(target, ctx):
    tags = list(getattr(ctx.rule.attr, "tags", []))
    metadata_labels = [dep.label for dep in getattr(ctx.rule.attr, "package_metadata", [])]
    is_gen = any([a.mnemonic == "DmlcGenerateConstants" for a in target.actions])
    gen_tags = [tags] if is_gen else []
    gen_metadata_labels = [metadata_labels] if is_gen else []
    for attr_name in ("hdrs", "srcs"):
        deps = getattr(ctx.rule.attr, attr_name, None)
        if type(deps) == "list":
            for dep in deps:
                if _DmlcConstantsAttrsInfo in dep:
                    gen_tags.extend(dep[_DmlcConstantsAttrsInfo].gen_tags)
                    gen_metadata_labels.extend(dep[_DmlcConstantsAttrsInfo].gen_metadata_labels)
    return [_DmlcConstantsAttrsInfo(
        tags = tags,
        metadata_labels = metadata_labels,
        gen_tags = gen_tags,
        gen_metadata_labels = gen_metadata_labels,
    )]

_dmlc_constants_attrs_aspect = aspect(
    implementation = _dmlc_constants_attrs_aspect_impl,
    attr_aspects = ["hdrs", "srcs"],
    provides = [_DmlcConstantsAttrsInfo],
)

def _dml_constants_attrs_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_DmlcConstantsAttrsInfo]
    expected_license = ctx.attr.expected_license.label

    for tag in ctx.attr.expected_tags:
        asserts.true(
            env,
            tag in info.tags,
            "Expected tag '{}' in target tags: {}".format(tag, info.tags),
        )
    asserts.false(
        env,
        "manual" in info.tags,
        "Unexpected 'manual' tag on public target: {}".format(info.tags),
    )
    asserts.true(
        env,
        expected_license in info.metadata_labels,
        "Expected license '{}' in target package_metadata: {}".format(
            expected_license,
            info.metadata_labels,
        ),
    )

    if ctx.attr.expect_gen_target:
        asserts.equals(env, 1, len(info.gen_tags), "Expected 1 underlying generator target.")
        if info.gen_tags:
            for tag in ctx.attr.expected_tags + ["manual"]:
                asserts.true(
                    env,
                    tag in info.gen_tags[0],
                    "Expected tag '{}' in generator target tags: {}".format(tag, info.gen_tags[0]),
                )
            asserts.true(
                env,
                expected_license in info.gen_metadata_labels[0],
                "Expected license '{}' in generator package_metadata: {}".format(
                    expected_license,
                    info.gen_metadata_labels[0],
                ),
            )
    return _end_or_fail_build(env)

dml_constants_attrs_test = analysistest.make(
    _dml_constants_attrs_test_impl,
    doc = "Checks `tags` and `package_metadata` forwarding on `dml_constants_library()` targets.",
    extra_target_under_test_aspects = [_dmlc_constants_attrs_aspect],
    attrs = {
        "expected_tags": attr.string_list(
            doc = "Tags expected on the public target and its private generator helper.",
            mandatory = True,
        ),
        "expected_license": attr.label(
            doc = "License target expected in `package_metadata`.",
            mandatory = True,
        ),
        "expect_gen_target": attr.bool(
            doc = "Whether an underlying `DmlcGenerateConstants` generator target is expected (True for `_cpp` and `_rust`, False for primary target).",
            default = False,
        ),
    },
)

def _assert_dmlc_common(env, action, label, expected_files):
    argv = action.argv
    asserts.true(
        env,
        _has_flag_value(argv, "--includeroot", "."),
        "Expected `--includeroot .` in {} argv: {}".format(label, argv),
    )
    asserts.true(
        env,
        _has_flag_value(argv, "--includepath", "sdk/lib"),
        "Expected `--includepath sdk/lib` in {} argv: {}".format(label, argv),
    )

    input_paths = [f.path for f in action.inputs.to_list()]
    for expected_file in expected_files:
        asserts.true(
            env,
            expected_file.path in input_paths,
            "Expected input '{}' in {} inputs: {}".format(
                expected_file.path,
                label,
                input_paths,
            ),
        )

def _assert_dmlc_generate_constants(env, target, expected_files):
    actions = target[_DmlcConstantsActionsInfo].actions
    asserts.equals(env, 1, len(actions), "Expected 1 DmlcGenerateConstants action.")
    if not actions:
        return None

    action = actions[0]
    argv = action.argv
    asserts.true(
        env,
        len(argv) >= 2 and argv[1] == "generate-constants",
        "Expected `generate-constants` subcommand in argv: {}".format(argv),
    )
    _assert_dmlc_common(env, action, "DmlcGenerateConstants", expected_files)

    outputs = action.outputs.to_list()
    asserts.equals(env, 1, len(outputs), "Expected 1 output file from DmlcGenerateConstants.")
    return struct(
        argv = argv,
        output = outputs[0] if outputs else None,
    )

def _dml_constants_cpp_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(env, CcInfo in target, "Expected CcInfo provider on `dml_constants_library()` `_cpp` target.")
    if CcInfo in target:
        header_short_paths = [
            h.short_path
            for h in target[CcInfo].compilation_context.direct_public_headers
        ]
        expected_suffix = "/" + ctx.attr.expected_header_path
        asserts.true(
            env,
            any([p.endswith(expected_suffix) for p in header_short_paths]),
            "Expected direct public header ending with '{}', got {}".format(
                expected_suffix,
                header_short_paths,
            ),
        )

    gen = _assert_dmlc_generate_constants(
        env,
        target,
        [ctx.file.expected_src] + ctx.files.expected_includes,
    )
    if gen:
        argv = gen.argv
        asserts.true(
            env,
            _has_flag_value(argv, "--header-path", ctx.attr.expected_header_path),
            "Expected `--header-path {}` in argv: {}".format(ctx.attr.expected_header_path, argv),
        )
        asserts.true(
            env,
            _has_flag_value(argv, "--namespace", ctx.attr.expected_namespace),
            "Expected `--namespace {}` in argv: {}".format(ctx.attr.expected_namespace, argv),
        )
        asserts.false(
            env,
            "--rs-output" in argv,
            "Unexpected `--rs-output` flag in C++ constants action argv: {}".format(argv),
        )
        if gen.output:
            out_path = gen.output.path
            asserts.true(
                env,
                out_path.endswith("/" + ctx.attr.expected_header_path),
                "Expected output header ending with '/{}', got '{}'".format(
                    ctx.attr.expected_header_path,
                    out_path,
                ),
            )
            asserts.true(
                env,
                _has_flag_value(argv, "--h-output", out_path),
                "Expected `--h-output {}` in argv: {}".format(out_path, argv),
            )

    return _end_or_fail_build(env)

dml_constants_cpp_info_test = analysistest.make(
    _dml_constants_cpp_info_test_impl,
    doc = "Checks `CcInfo` and `DmlcGenerateConstants` action arguments of a `dml_constants_library()` `_cpp` target.",
    extra_target_under_test_aspects = [_dmlc_constants_actions_aspect],
    attrs = {
        "expected_src": attr.label(
            doc = "Expected primary `.dml` source file in action inputs.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "expected_includes": attr.label_list(
            doc = "Additional `.dml` shards expected in action inputs.",
            allow_files = [".dml"],
        ),
        "expected_header_path": attr.string(
            doc = "Expected logical C++ header path passed to `--header-path` and exposed in `CcInfo`.",
            mandatory = True,
        ),
        "expected_namespace": attr.string(
            doc = "Expected outer C++ namespace passed to `--namespace`.",
            mandatory = True,
        ),
    },
)

def _dml_constants_rust_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        rust_common.crate_info in target,
        "Expected CrateInfo provider on `dml_constants_library()` `_rust` target.",
    )
    if rust_common.crate_info in target:
        crate_info = target[rust_common.crate_info]
        asserts.equals(env, ctx.attr.expected_crate_name, crate_info.name)
        asserts.equals(env, "2024", crate_info.edition)

    gen = _assert_dmlc_generate_constants(
        env,
        target,
        [ctx.file.expected_src] + ctx.files.expected_includes,
    )
    if gen:
        argv = gen.argv
        for forbidden_flag in ("--h-output", "--header-path", "--namespace"):
            asserts.false(
                env,
                forbidden_flag in argv,
                "Unexpected `{}` flag in Rust constants action argv: {}".format(
                    forbidden_flag,
                    argv,
                ),
            )
        if gen.output:
            asserts.equals(env, ctx.attr.expected_output_basename, gen.output.basename)
            asserts.true(
                env,
                _has_flag_value(argv, "--rs-output", gen.output.path),
                "Expected `--rs-output {}` in argv: {}".format(gen.output.path, argv),
            )

    return _end_or_fail_build(env)

dml_constants_rust_info_test = analysistest.make(
    _dml_constants_rust_info_test_impl,
    doc = "Checks `CrateInfo` and `DmlcGenerateConstants` action arguments of a `dml_constants_library()` `_rust` target.",
    extra_target_under_test_aspects = [_dmlc_constants_actions_aspect],
    attrs = {
        "expected_src": attr.label(
            doc = "Expected primary `.dml` source file in action inputs.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "expected_includes": attr.label_list(
            doc = "Additional `.dml` shards expected in action inputs.",
            allow_files = [".dml"],
        ),
        "expected_crate_name": attr.string(
            doc = "Expected Rust crate name in `CrateInfo`.",
            mandatory = True,
        ),
        "expected_output_basename": attr.string(
            doc = "Expected basename of the generated `.rs` file.",
            mandatory = True,
        ),
    },
)

def assert_dmlc_includes(env, mnemonic, expected_files):
    """Asserts that the target registers one `mnemonic` dmlc action with expected inputs and flags.

    Args:
      env: The `analysistest` environment.
      mnemonic: Action mnemonic to inspect (e.g. `"DmlcCompileDriver"` or
        `"DmlcCompileBoard"`).
      expected_files: List of `.dml` Files expected in the action's inputs.
    """
    actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic == mnemonic
    ]
    asserts.equals(env, 1, len(actions))
    if not actions:
        return

    action = actions[0]
    _assert_dmlc_common(env, action, mnemonic, expected_files)

    input_files = action.inputs.to_list()
    input_paths = [f.path for f in input_files]
    for f in input_files:
        asserts.false(
            env,
            f.extension == "cml",
            "Unexpected `.cml` file '{}' in {} inputs: {}".format(
                f.path,
                mnemonic,
                input_paths,
            ),
        )

def _dml_outputs_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dml_info = target[DriverDmlBindInfo]
    groups = target[OutputGroupInfo]
    asserts.equals(env, ctx.attr.expected_has_bind, dml_info.bind != None)
    asserts.equals(env, 1, len(groups.cml.to_list()))
    asserts.equals(env, 1 if ctx.attr.expected_has_bind else 0, len(groups.bind.to_list()))
    asserts.equals(env, 1, len(groups.parser_hdrs.to_list()))
    asserts.equals(env, 1, len(groups.parser_srcs.to_list()))
    asserts.equals(env, 1, len(groups.parser_rs.to_list()))
    asserts.false(env, hasattr(groups, "_validation"), "Expected no `_validation` output group.")
    assert_dmlc_includes(env, "DmlcCompileDriver", ctx.files.expected_dml_includes)
    return _end_or_fail_build(env)

dml_outputs_info_test = analysistest.make(
    _dml_outputs_info_test_impl,
    doc = "Checks `DriverDmlBindInfo`, `OutputGroupInfo`, and `DmlcCompileDriver` action arguments of a `dml_outputs()` target.",
    attrs = {
        "expected_has_bind": attr.bool(
            doc = "Whether `DriverDmlBindInfo.bind` is expected to be non-None.",
            mandatory = True,
        ),
        "expected_dml_includes": attr.label_list(
            doc = "Shared `.dml` constant shards expected in `DmlcCompileDriver` action inputs.",
            allow_files = [".dml"],
        ),
    },
)

def _dml_cml_shards_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    shard_paths = [f.path for f in target[FuchsiaCmlShardInfo].transitive_shards.to_list()]
    for expected_file in ctx.files.expected_transitive_shards:
        asserts.true(
            env,
            expected_file.path in shard_paths,
            "Expected file '{}' in FuchsiaCmlShardInfo.transitive_shards: {}".format(
                expected_file.path,
                shard_paths,
            ),
        )
    for forbidden_file in ctx.files.forbidden_transitive_shards:
        asserts.false(
            env,
            forbidden_file.path in shard_paths,
            "Unexpected file '{}' in FuchsiaCmlShardInfo.transitive_shards: {}".format(
                forbidden_file.path,
                shard_paths,
            ),
        )
    return _end_or_fail_build(env)

dml_cml_shards_test = analysistest.make(
    _dml_cml_shards_test_impl,
    doc = "Checks that a `dml_outputs()` or `board_dml_outputs()` `.cml` subtarget retains `.cml` shards and excludes `.dml` constant files in `FuchsiaCmlShardInfo.transitive_shards`.",
    attrs = {
        "expected_transitive_shards": attr.label_list(
            doc = "Files expected to appear in `FuchsiaCmlShardInfo.transitive_shards`.",
            allow_files = True,
        ),
        "forbidden_transitive_shards": attr.label_list(
            doc = "Files that must not appear in `FuchsiaCmlShardInfo.transitive_shards`.",
            allow_files = True,
        ),
    },
)

def _dml_outputs_filegroup_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    basenames = [f.basename for f in target[DefaultInfo].files.to_list()]
    asserts.equals(env, [ctx.attr.expected_basename], basenames)
    return _end_or_fail_build(env)

dml_outputs_filegroup_test = analysistest.make(
    _dml_outputs_filegroup_test_impl,
    doc = "Checks that a `dml_outputs()` helper subtarget (such as `<name>.cml`) exposes the expected single file.",
    attrs = {
        "expected_basename": attr.string(
            doc = "Expected basename of the single file exposed by the helper subtarget.",
            mandatory = True,
        ),
    },
)

def _dml_manifest_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    manifest_info = target[FuchsiaComponentManifestInfo]
    asserts.equals(env, ctx.attr.expected_component_name, manifest_info.component_name)
    asserts.equals(
        env,
        "meta/{}.cvf".format(ctx.attr.expected_component_name),
        manifest_info.config_package_path,
    )
    return _end_or_fail_build(env)

dml_manifest_info_test = analysistest.make(
    _dml_manifest_info_test_impl,
    doc = "Checks `FuchsiaComponentManifestInfo` of a `{name}_manifest` target generated by `dml_outputs()`.",
    attrs = {
        "expected_component_name": attr.string(
            doc = "Expected component name of `{name}_manifest`.",
            mandatory = True,
        ),
    },
)

def _driver_binary_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    info = target[DriverBinaryInfo]
    asserts.equals(env, ctx.attr.expected_binary_file_name, info.binary_name)
    asserts.equals(env, ctx.attr.expected_is_legacy_dfv1, info.is_legacy_dfv1)
    asserts.equals(env, ctx.attr.expected_is_rust, info.is_rust)
    return _end_or_fail_build(env)

driver_binary_info_test = analysistest.make(
    _driver_binary_info_test_impl,
    doc = "Checks the `DriverBinaryInfo` of a `cc_driver()` or `rust_driver()`.",
    attrs = {
        "expected_binary_file_name": attr.string(
            doc = "Expected `.so` file name of the driver in `driver/`.",
            mandatory = True,
        ),
        "expected_is_legacy_dfv1": attr.bool(
            doc = "Whether the driver is expected to be a legacy DFv1 driver.",
            default = False,
        ),
        "expected_is_rust": attr.bool(
            doc = "Whether the driver is expected to be a Rust driver.",
            default = False,
        ),
    },
)

_RustDriverRustcArgvInfo = provider(
    doc = "Captures Rustc action argv from a `rust_driver()`'s underlying `rustc_cdylib()` target.",
    fields = {"argv": "List[str]: argv of the Rustc action."},
)

def _rust_driver_rustc_argv_aspect_impl(target, ctx):
    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    if rustc_actions:
        return [_RustDriverRustcArgvInfo(argv = rustc_actions[0].argv)]
    for attr_name in ("binary", "shared_library", "actual"):
        dep = getattr(ctx.rule.attr, attr_name, None)
        if dep == None:
            continue
        deps = dep if type(dep) == "list" else [dep]
        for d in deps:
            if _RustDriverRustcArgvInfo in d:
                return [d[_RustDriverRustcArgvInfo]]
    return []

_rust_driver_rustc_argv_aspect = aspect(
    doc = "Collects Rustc action argv across `driver_binary`, `fx_packaged_binary`, and `rustc_cdylib` wrappers.",
    implementation = _rust_driver_rustc_argv_aspect_impl,
    attr_aspects = ["binary", "shared_library", "actual"],
    provides = [_RustDriverRustcArgvInfo],
)

def _rust_driver_soname_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        _RustDriverRustcArgvInfo in target,
        "Expected _RustDriverRustcArgvInfo on {}.".format(target.label),
    )
    argv = target[_RustDriverRustcArgvInfo].argv if _RustDriverRustcArgvInfo in target else []
    default_flag = "-Clink-arg=-Wl,-soname={}".format(ctx.attr.expected_default_soname)
    driver_flag = "-Clink-arg=-Wl,-soname={}".format(ctx.attr.expected_driver_soname)

    asserts.true(
        env,
        default_flag in argv,
        "Expected default soname '{}' in Rustc argv for {}: {}".format(default_flag, target.label, argv),
    )
    asserts.true(
        env,
        driver_flag in argv,
        "Expected driver soname '{}' in Rustc argv for {}: {}".format(driver_flag, target.label, argv),
    )
    if default_flag in argv and driver_flag in argv:
        default_idx = argv.index(default_flag)
        driver_idx = argv.index(driver_flag)
        asserts.true(
            env,
            default_idx < driver_idx,
            "Expected default soname '{}' (index {}) before driver soname '{}' (index {}).".format(
                default_flag,
                default_idx,
                driver_flag,
                driver_idx,
            ),
        )
    return _end_or_fail_build(env)

rust_driver_soname_test = analysistest.make(
    _rust_driver_soname_test_impl,
    doc = "Verifies that `rust_driver()` overrides `rustc_cdylib()`'s default SONAME with `binary_name`.",
    extra_target_under_test_aspects = [_rust_driver_rustc_argv_aspect],
    attrs = {
        "expected_default_soname": attr.string(
            doc = "Expected default SONAME emitted by `rustc_cdylib()`.",
            mandatory = True,
        ),
        "expected_driver_soname": attr.string(
            doc = "Expected driver SONAME emitted after the default by `rust_driver()`.",
            mandatory = True,
        ),
    },
)

def _driver_component_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    comp_info = target[FuchsiaComponentInfo]
    asserts.equals(env, ctx.attr.expected_component_name, comp_info.name)
    asserts.equals(env, ctx.attr.expected_component_name + ".cm", comp_info.manifest.basename)
    if ctx.attr.expected_manifest_label != None:
        asserts.equals(env, ctx.attr.expected_manifest_label.label, comp_info.manifest.owner)
    asserts.true(env, comp_info.is_driver, "Driver component must have is_driver = True.")
    asserts.false(env, comp_info.is_test, "Driver component must have is_test = False.")
    return _end_or_fail_build(env)

driver_component_info_test = analysistest.make(
    _driver_component_info_test_impl,
    doc = "Checks the `FuchsiaComponentInfo` of a `driver_component()`.",
    attrs = {
        "expected_component_name": attr.string(
            doc = "Expected component name (without `.cm`).",
            mandatory = True,
        ),
        "expected_manifest_label": attr.label(
            doc = "Optional `fx_component_manifest()` target expected to own the compiled `.cm` file.",
        ),
    },
)

def _driver_package_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    pkg_info = target[FuchsiaPackageInfo]
    asserts.equals(env, ctx.attr.expected_package_name, pkg_info.package_name)
    dests = [r.dest for r in pkg_info.package_resources]
    for expected_dest in ctx.attr.expected_resource_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected resource '{}' in package resources: {}".format(expected_dest, dests),
        )
    for forbidden_dest in ctx.attr.forbidden_resource_dests:
        asserts.false(
            env,
            forbidden_dest in dests,
            "Unexpected resource '{}' in package resources: {}".format(forbidden_dest, dests),
        )
    return _end_or_fail_build(env)

driver_package_info_test = analysistest.make(
    _driver_package_info_test_impl,
    doc = "Checks an `fx_package()` containing a `driver_component()`.",
    attrs = {
        "expected_package_name": attr.string(
            doc = "Expected Fuchsia package name.",
            mandatory = True,
        ),
        "expected_resource_dests": attr.string_list(
            doc = "Expected destination paths inside the package.",
            default = [],
        ),
        "forbidden_resource_dests": attr.string_list(
            doc = "Destination paths that must not appear inside the package.",
            default = [],
        ),
    },
)

def _driver_unittest_package_dests_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dests = [dest for _, dest in target[DebugSymbolManifestInfo].dest_paths.to_list()]
    for expected_dest in ctx.attr.expected_binary_dests:
        asserts.true(
            env,
            expected_dest in dests,
            "Expected binary '{}' in test package dests: {}".format(expected_dest, dests),
        )
    for forbidden_dest in ctx.attr.forbidden_binary_dests:
        asserts.false(
            env,
            forbidden_dest in dests,
            "Unexpected binary '{}' in test package dests: {}".format(forbidden_dest, dests),
        )
    return _end_or_fail_build(env)

driver_unittest_package_dests_test = analysistest.make(
    _driver_unittest_package_dests_test_impl,
    doc = "Checks the packaged binary destination paths of an `fx_unittest_package()`.",
    extra_target_under_test_aspects = [collect_debug_symbols_manifest_aspect],
    attrs = {
        "expected_binary_dests": attr.string_list(
            doc = "Expected binary destination paths inside the test package.",
            default = [],
        ),
        "forbidden_binary_dests": attr.string_list(
            doc = "Binary destination paths that must not appear inside the test package.",
            default = [],
        ),
    },
)

def _expected_failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    return _end_or_fail_build(env)

driver_assert_no_deps_failure_test = analysistest.make(
    _expected_failure_test_impl,
    doc = "Verifies that `target_under_test` fails `assert_no_deps_aspect` with `expected_message`.",
    expect_failure = True,
    extra_target_under_test_aspects = [assert_no_deps_aspect],
    attrs = {
        "expected_message": attr.string(
            doc = "Expected substring in the `assert_no_deps` failure message.",
            mandatory = True,
        ),
    },
)

driver_sdk_platform_failure_test = analysistest.make(
    _expected_failure_test_impl,
    doc = "Verifies that `target_under_test` fails analysis when evaluated under the `fuchsia_sdk` platform.",
    expect_failure = True,
    config_settings = {
        "//command_line_option:platforms": str(Label("//build/bazel/platforms:fuchsia_sdk_" + target_cpu)),
    },
    attrs = {
        "expected_message": attr.string(
            doc = "Expected substring in the platform validation failure message.",
            mandatory = True,
        ),
    },
)

def _build_driver_unittest_package_impl(ctx):
    return [DefaultInfo(files = ctx.attr.test[DefaultInfo].files)]

build_driver_unittest_package = rule(
    doc = "Forwards `DefaultInfo.files` of an `fx_unittest_package()` so `build_only_tests` builds it without placing a test target in `filegroup()`.",
    implementation = _build_driver_unittest_package_impl,
    attrs = {
        "test": attr.label(
            doc = "The `fx_unittest_package()` target to build.",
            providers = [FuchsiaTestInfo],
            mandatory = True,
        ),
    },
)
