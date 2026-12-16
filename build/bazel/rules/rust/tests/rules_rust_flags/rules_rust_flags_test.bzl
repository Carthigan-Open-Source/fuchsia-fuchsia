# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for patched `@rules_rust` compiler, clippy, and test flag behavior."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//build_flags:providers.bzl", "BUILD_FLAGS_FEATURE_NAME")
load("@rules_rust//rust:defs.bzl", "rust_analyzer_aspect", "rust_clippy_aspect", "rust_doc", "rust_doc_test", "rust_library", "rust_lint_config", "rust_proc_macro", "rust_test")
load("@rules_rust//rust:rust_common.bzl", "rust_common")

visibility("private")

def _write_text_file_impl(ctx):
    output = ctx.actions.declare_file(ctx.attr.filename)
    ctx.actions.write(
        output = output,
        content = ctx.attr.content,
    )
    providers = [DefaultInfo(files = depset([output]))]
    if ctx.attr.cfgs:
        providers.append(
            platform_common.TemplateVariableInfo({"RUSTC_FLAGS_FILE_CFGS": "\n".join(ctx.attr.cfgs)}),
        )
    return providers

write_text_file = rule(
    doc = "Writes a deterministic test response or environment file.",
    implementation = _write_text_file_impl,
    attrs = {
        "cfgs": attr.string_list(default = [], doc = "Cfg names exposed via TemplateVariableInfo."),
        "content": attr.string(default = "", doc = "Text written to the output file."),
        "filename": attr.string(mandatory = True, doc = "Output filename declared in the package."),
    },
)

def _mock_build_flags_target_impl(ctx):
    default_files = []
    target_files = []
    if ctx.attr.default_filename:
        f = ctx.actions.declare_file(ctx.attr.default_filename)
        ctx.actions.write(output = f, content = ctx.attr.default_content)
        default_files.append(f)
    if ctx.attr.target_filename:
        f = ctx.actions.declare_file(ctx.attr.target_filename)
        ctx.actions.write(output = f, content = ctx.attr.target_content)
        target_files.append(f)
    tv = {}
    if ctx.attr.default_cfgs:
        tv["RUSTC_DEFAULT_FLAGS_CFGS"] = "\n".join(ctx.attr.default_cfgs)
    if ctx.attr.target_cfgs:
        tv["RUSTC_TARGET_FLAGS_CFGS"] = "\n".join(ctx.attr.target_cfgs)
    if ctx.attr.default_env:
        tv["RUSTC_DEFAULT_ENV_JSON"] = json.encode(ctx.attr.default_env)
    if ctx.attr.target_env:
        tv["RUSTC_TARGET_ENV_JSON"] = json.encode(ctx.attr.target_env)
    return [
        DefaultInfo(files = depset(default_files + target_files)),
        OutputGroupInfo(
            rust_default_compile = depset(default_files),
            rust_compile = depset(target_files),
        ),
        platform_common.TemplateVariableInfo(tv),
    ]

_mock_build_flags_target = rule(
    doc = "Mock rustc_build_flags_target exposing OutputGroupInfo and TemplateVariableInfo.",
    implementation = _mock_build_flags_target_impl,
    attrs = {
        "default_cfgs": attr.string_list(default = [], doc = "Default cfg names."),
        "default_content": attr.string(default = "", doc = "Default response file content."),
        "default_env": attr.string_dict(default = {}, doc = "Default rustenv entries."),
        "default_filename": attr.string(default = "", doc = "Default response filename."),
        "target_cfgs": attr.string_list(default = [], doc = "Target cfg names."),
        "target_content": attr.string(default = "", doc = "Target response file content."),
        "target_env": attr.string_dict(default = {}, doc = "Target rustenv entries."),
        "target_filename": attr.string(default = "", doc = "Target response filename."),
    },
)

def _mock_wrapper_impl(ctx):
    actual = ctx.attr.actual
    providers = [actual[DefaultInfo]]
    if rust_common.crate_info in actual:
        providers.append(actual[rust_common.crate_info])
    if rust_common.dep_info in actual:
        providers.append(actual[rust_common.dep_info])
    return providers

_mock_rust_wrapper = rule(
    doc = "Minimal forwarding wrapper with an `actual` attribute for aspect propagation tests.",
    implementation = _mock_wrapper_impl,
    attrs = {
        "actual": attr.label(mandatory = True, doc = "Underlying Rust target."),
    },
    provides = [rust_common.crate_info, rust_common.dep_info],
)

def _mock_crate_group_wrapper_impl(ctx):
    actual = ctx.attr.actual
    if rust_common.crate_group_info in actual:
        return [actual[DefaultInfo], actual[rust_common.crate_group_info]]
    return [
        actual[DefaultInfo],
        rust_common.crate_group_info(
            dep_variant_infos = depset([
                rust_common.dep_variant_info(
                    build_info = None,
                    cc_info = None,
                    crate_group_info = None,
                    crate_info = actual[rust_common.crate_info],
                    dep_info = actual[rust_common.dep_info],
                ),
            ]),
        ),
    ]

_mock_crate_group_wrapper = rule(
    doc = "Minimal forwarding wrapper exposing CrateGroupInfo (like _rustc_dylib_link_boundary).",
    implementation = _mock_crate_group_wrapper_impl,
    attrs = {
        "actual": attr.label(mandatory = True, doc = "Underlying Rust target or CrateGroupInfo wrapper."),
    },
    provides = [rust_common.crate_group_info],
)

def _alt_target_transition_impl(_settings, _attr):
    return {
        "//command_line_option:extra_toolchains": [
            str(Label("//build/bazel/rules/rust/tests/rules_rust_flags:mock_alt_target_rust_toolchain")),
        ],
    }

_alt_target_transition = transition(
    implementation = _alt_target_transition_impl,
    inputs = [],
    outputs = ["//command_line_option:extra_toolchains"],
)

def _mock_transition_wrapper_impl(ctx):
    actual = ctx.attr.actual[0]
    providers = [actual[DefaultInfo]]
    if rust_common.crate_info in actual:
        providers.append(actual[rust_common.crate_info])
    if rust_common.dep_info in actual:
        providers.append(actual[rust_common.dep_info])
    return providers

_mock_transition_rust_wrapper = rule(
    doc = "1:1 configuration-transition forwarding wrapper switching the Rust toolchain target triple.",
    implementation = _mock_transition_wrapper_impl,
    attrs = {
        "actual": attr.label(
            cfg = _alt_target_transition,
            mandatory = True,
            doc = "Underlying Rust target built under the transitioned toolchain.",
        ),
    },
    provides = [rust_common.crate_info, rust_common.dep_info],
)

def _wrapper_aspects_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # Wrapper itself must NOT register a duplicate Clippy action; it forwards
    # the underlying target's clippy_checks output group instead.
    wrapper_clippy_actions = [a for a in target.actions if a.mnemonic == "Clippy"]
    asserts.equals(
        env,
        0,
        len(wrapper_clippy_actions),
        "Expected 0 Clippy actions registered directly on forwarding wrapper.",
    )
    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "clippy_checks"),
        "Expected forwarded clippy_checks output group on wrapper.",
    )
    if OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "clippy_checks"):
        checks = target[OutputGroupInfo].clippy_checks.to_list()
        asserts.equals(env, 1, len(checks), "Expected 1 forwarded clippy check marker: {}".format(checks))

    # rust_analyzer_aspect must emit a crate spec for the wrapper's own label
    # (not `.actual`), including build_flags cfgs, root_module, and env.
    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "rust_analyzer_crate_spec"),
        "Expected rust_analyzer_crate_spec output group on wrapper.",
    )
    if OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "rust_analyzer_crate_spec"):
        specs = target[OutputGroupInfo].rust_analyzer_crate_spec.to_list()
        spec_basenames = [f.basename for f in specs]
        asserts.true(
            env,
            "mock_wrapped_bf_outer.rust_analyzer_crate_spec.json" in spec_basenames,
            "Expected outer wrapper crate spec in {}".format(spec_basenames),
        )
        asserts.false(
            env,
            "mock_bf_lib_fixture.rust_analyzer_crate_spec.json" in spec_basenames,
            "Did not expect inner target crate spec in {}".format(spec_basenames),
        )

    spec_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FileWrite" and any(
            [f.basename == "mock_wrapped_bf_outer.rust_analyzer_crate_spec.json" for f in a.outputs.to_list()],
        )
    ]
    asserts.equals(env, 1, len(spec_actions), "Expected 1 FileWrite action for wrapper crate spec.")
    if spec_actions:
        spec = json.decode(spec_actions[0].content)
        for expected_cfg in ("bf_lib_default", "bf_lib_target", "from_crate_target"):
            asserts.true(
                env,
                expected_cfg in spec["cfg"],
                "Expected cfg '{}' in wrapper rust-analyzer spec: {}".format(expected_cfg, spec["cfg"]),
            )
        asserts.true(
            env,
            spec["root_module"].startswith("__WORKSPACE__/") and spec["root_module"].endswith("/lib_wrapped_test.rs"),
            "Expected workspace root_module ending in lib_wrapped_test.rs, got {}.".format(spec["root_module"]),
        )
        spec_env = spec.get("env", {})
        for k, v in {
            "BF_TARGET_ENV": "from_lib_bf_target",
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "SHARED_ENV": "from_lib_bf_target",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        }.items():
            asserts.equals(
                env,
                v,
                spec_env.get(k),
                "Expected env {}={} in wrapper rust-analyzer spec: {}".format(k, repr(v), spec_env),
            )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_MOCK_TOOLCHAIN_CONFIG_SETTINGS = {
    "//command_line_option:extra_toolchains": [
        str(Label("//build/bazel/rules/rust/tests/rules_rust_flags:mock_rust_toolchain")),
    ],
}

_wrapper_aspects_test = analysistest.make(
    _wrapper_aspects_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:collect_cfgs")): True,
    },
    extra_target_under_test_aspects = [rust_clippy_aspect, rust_analyzer_aspect],
)

def _nested_crate_group_wrapper_rust_analyzer_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "rust_analyzer_crate_spec"),
        "Expected rust_analyzer_crate_spec output group on nested CrateGroupInfo forwarding wrapper.",
    )
    if OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "rust_analyzer_crate_spec"):
        spec_basenames = [f.basename for f in target[OutputGroupInfo].rust_analyzer_crate_spec.to_list()]
        expected_name = target.label.name + ".rust_analyzer_crate_spec.json"
        asserts.true(
            env,
            expected_name in spec_basenames,
            "Expected outer wrapper crate spec '{}' in {}.".format(expected_name, spec_basenames),
        )

    spec_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FileWrite" and any(
            [f.basename == target.label.name + ".rust_analyzer_crate_spec.json" for f in a.outputs.to_list()],
        )
    ]
    asserts.equals(env, 1, len(spec_actions), "Expected 1 FileWrite action for nested wrapper crate spec.")
    if spec_actions:
        spec = json.decode(spec_actions[0].content)
        asserts.equals(
            env,
            "//" + target.label.package + ":" + target.label.name,
            spec.get("build", {}).get("label"),
            "Expected build.label to point to outer nested wrapper.",
        )
        asserts.true(
            env,
            "bf_lib_target" in spec.get("cfg", []),
            "Expected inner crate cfg 'bf_lib_target' in nested wrapper spec: {}.".format(spec.get("cfg")),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_nested_crate_group_wrapper_rust_analyzer_test = analysistest.make(
    _nested_crate_group_wrapper_rust_analyzer_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:collect_cfgs")): True,
    },
    extra_target_under_test_aspects = [rust_analyzer_aspect],
)

def _transition_wrapper_target_rust_analyzer_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    spec_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FileWrite" and any(
            [f.basename == target.label.name + ".rust_analyzer_crate_spec.json" for f in a.outputs.to_list()],
        )
    ]
    asserts.equals(env, 1, len(spec_actions), "Expected 1 FileWrite action for transition wrapper crate spec.")
    if spec_actions:
        spec = json.decode(spec_actions[0].content)
        asserts.equals(
            env,
            "aarch64-unknown-fuchsia",
            spec.get("target"),
            "Expected transitioned inner target triple in wrapper rust-analyzer spec, got {}.".format(spec.get("target")),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_transition_wrapper_target_rust_analyzer_test = analysistest.make(
    _transition_wrapper_target_rust_analyzer_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [rust_analyzer_aspect],
)

def _wrapper_generated_srcs_rust_analyzer_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    spec_actions = [
        a
        for a in target.actions
        if a.mnemonic == "FileWrite" and any(
            [f.basename.endswith(".rust_analyzer_crate_spec.json") for f in a.outputs.to_list()],
        )
    ]
    asserts.equals(env, 1, len(spec_actions), "Expected 1 FileWrite action for wrapper crate spec.")
    if spec_actions:
        spec = json.decode(spec_actions[0].content)
        asserts.true(
            env,
            spec["root_module"].startswith("__WORKSPACE__/"),
            "Expected workspace-remapped root_module on wrapper, got {}.".format(spec["root_module"]),
        )
        include_dirs = spec["source"]["include_dirs"]
        asserts.true(
            env,
            any([d.startswith("__WORKSPACE__/") for d in include_dirs]) and any([d.startswith("__EXEC_ROOT__/") for d in include_dirs]),
            "Expected both __WORKSPACE__ and __EXEC_ROOT__ include_dirs on wrapper, got {}.".format(include_dirs),
        )
        asserts.true(
            env,
            "build" in spec and spec["build"]["label"] == "//" + target.label.package + ":" + target.label.name,
            "Expected build.label matching target on workspace-remapped spec, got {}.".format(spec.get("build")),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_wrapper_generated_srcs_rust_analyzer_test = analysistest.make(
    _wrapper_generated_srcs_rust_analyzer_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [rust_analyzer_aspect],
)

_MOCK_CC_FEATURE_TOOLCHAIN_CONFIG_SETTINGS = {
    "//command_line_option:extra_toolchains": [
        str(Label("//build/bazel/rules/rust/tests/rules_rust_flags:mock_cc_feature_rust_toolchain")),
    ],
}

_CcFeatureActionsInfo = provider(
    doc = "Captures Rustc/Rustdoc action argvs for baseline, inherited-opt-out, and explicit-opt-out targets.",
    fields = ["argvs_by_mnemonic", "baseline", "explicit", "inherited"],
)

def _cc_feature_actions_aspect_impl(target, ctx):
    if hasattr(ctx.rule.attr, "baseline"):
        return [
            _CcFeatureActionsInfo(
                argvs_by_mnemonic = {},
                baseline = ctx.rule.attr.baseline[_CcFeatureActionsInfo].argvs_by_mnemonic,
                inherited = ctx.rule.attr.inherited[_CcFeatureActionsInfo].argvs_by_mnemonic,
                explicit = ctx.rule.attr.explicit[_CcFeatureActionsInfo].argvs_by_mnemonic,
            ),
        ]
    by_mnemonic = {}
    for action in target.actions:
        if action.mnemonic in ("Rustc", "Rustdoc"):
            by_mnemonic.setdefault(action.mnemonic, []).append(action.argv)
    return [
        _CcFeatureActionsInfo(
            argvs_by_mnemonic = by_mnemonic,
            baseline = {},
            inherited = {},
            explicit = {},
        ),
    ]

_cc_feature_actions_aspect = aspect(
    implementation = _cc_feature_actions_aspect_impl,
    attr_aspects = ["baseline", "inherited", "explicit"],
    provides = [_CcFeatureActionsInfo],
)

def _cc_feature_target_triple_impl(_ctx):
    return [DefaultInfo()]

_cc_feature_target_triple = rule(
    doc = "Groups baseline, inherited-opt-out, and explicit-opt-out targets for cc_toolchain feature suppression tests.",
    implementation = _cc_feature_target_triple_impl,
    attrs = {
        "baseline": attr.label(mandatory = True, doc = "Target wrapping a crate with default features enabled."),
        "explicit": attr.label(mandatory = True, doc = "Target explicitly disabling the feature via `features`."),
        "inherited": attr.label(mandatory = True, doc = "Target inheriting opt-out solely from its wrapped `crate`."),
    },
)

def _cc_feature_suppression_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_CcFeatureActionsInfo]
    mnemonic = ctx.attr.mnemonic

    baseline_argvs = info.baseline.get(mnemonic, [])
    inherited_argvs = info.inherited.get(mnemonic, [])
    explicit_argvs = info.explicit.get(mnemonic, [])

    asserts.equals(env, 1, len(baseline_argvs), "Expected 1 baseline {} action.".format(mnemonic))
    asserts.equals(env, 1, len(inherited_argvs), "Expected 1 inherited-opt-out {} action.".format(mnemonic))
    asserts.equals(env, 1, len(explicit_argvs), "Expected 1 explicit-opt-out {} action.".format(mnemonic))

    if baseline_argvs and inherited_argvs and explicit_argvs:
        baseline_link_args = [a for a in baseline_argvs[0] if a.startswith("--codegen=link-arg=")]
        inherited_link_args = [a for a in inherited_argvs[0] if a.startswith("--codegen=link-arg=")]
        explicit_link_args = [a for a in explicit_argvs[0] if a.startswith("--codegen=link-arg=")]

        asserts.equals(
            env,
            explicit_link_args,
            baseline_link_args,
            "Expected baseline {} cc_toolchain link-args to unconditionally suppress `extra_rustc_flags_feature` and match explicit `-fuchsia_default_build_flags`.".format(mnemonic),
        )
        asserts.equals(
            env,
            explicit_link_args,
            inherited_link_args,
            "Expected inherited opt-out {} cc_toolchain link-args to match explicit `-fuchsia_default_build_flags`.".format(mnemonic),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cc_feature_suppression_test = analysistest.make(
    _cc_feature_suppression_test_impl,
    config_settings = _MOCK_CC_FEATURE_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [_cc_feature_actions_aspect],
    attrs = {
        "mnemonic": attr.string(mandatory = True, doc = "Action mnemonic to inspect (`Rustc` or `Rustdoc`)."),
    },
)

def _cc_feature_control_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_CcFeatureActionsInfo]
    mnemonic = ctx.attr.mnemonic

    baseline_argvs = info.baseline.get(mnemonic, [])
    explicit_argvs = info.explicit.get(mnemonic, [])

    asserts.equals(env, 1, len(baseline_argvs), "Expected 1 baseline control {} action.".format(mnemonic))
    asserts.equals(env, 1, len(explicit_argvs), "Expected 1 explicit-opt-out control {} action.".format(mnemonic))

    if baseline_argvs and explicit_argvs:
        baseline_link_args = [a for a in baseline_argvs[0] if a.startswith("--codegen=link-arg=")]
        explicit_link_args = [a for a in explicit_argvs[0] if a.startswith("--codegen=link-arg=")]
        dropped = [a for a in baseline_link_args if a not in explicit_link_args]
        asserts.true(
            env,
            len(dropped) > 0,
            "Expected cc_toolchain fuchsia_default_build_flags to emit at least one link-arg on {} baseline ({}) vs explicit opt-out ({}).".format(
                mnemonic,
                baseline_link_args,
                explicit_link_args,
            ),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_cc_feature_control_test = analysistest.make(
    _cc_feature_control_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [_cc_feature_actions_aspect],
    attrs = {
        "mnemonic": attr.string(mandatory = True, doc = "Action mnemonic to inspect (`Rustc` or `Rustdoc`)."),
    },
)

_ProcMacroActionsInfo = provider(
    doc = "Captures Rustc action argv lists from exec-configured proc_macro_deps.",
    fields = ["proc_macro_argvs"],
)

def _proc_macro_actions_aspect_impl(target, ctx):
    if ctx.rule.kind == "rust_proc_macro":
        return [
            _ProcMacroActionsInfo(
                proc_macro_argvs = [a.argv for a in target.actions if a.mnemonic == "Rustc"],
            ),
        ]
    collected = []
    for dep in getattr(ctx.rule.attr, "proc_macro_deps", []):
        if _ProcMacroActionsInfo in dep:
            collected.extend(dep[_ProcMacroActionsInfo].proc_macro_argvs)
    return [_ProcMacroActionsInfo(proc_macro_argvs = collected)]

_proc_macro_actions_aspect = aspect(
    implementation = _proc_macro_actions_aspect_impl,
    attr_aspects = ["proc_macro_deps"],
    provides = [_ProcMacroActionsInfo],
)

def _exec_proc_macro_crate_type_flags_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    proc_macro_argvs = target[_ProcMacroActionsInfo].proc_macro_argvs
    asserts.equals(env, 1, len(proc_macro_argvs), "Expected 1 exec proc-macro Rustc action.")
    if proc_macro_argvs:
        pm_argv = proc_macro_argvs[0]
        asserts.true(
            env,
            "--cfg=exec_proc_macro_flag" in pm_argv,
            "Expected '--cfg=exec_proc_macro_flag' in exec proc-macro argv: {}".format(pm_argv),
        )
        asserts.true(
            env,
            "--cfg=from_extra_exec_rustc_flags" in pm_argv,
            "Expected '--cfg=from_extra_exec_rustc_flags' in exec proc-macro argv: {}".format(pm_argv),
        )
        asserts.true(
            env,
            "--cfg=from_default_exec_pm_flags" in pm_argv,
            "Expected '--cfg=from_default_exec_pm_flags' in exec proc-macro argv: {}".format(pm_argv),
        )
        asserts.false(
            env,
            "--cfg=non_exec_proc_macro_flag" in pm_argv,
            "Did not expect non-exec proc-macro flag in exec proc-macro argv: {}".format(pm_argv),
        )
        asserts.false(
            env,
            "--cap-lints=allow" in pm_argv,
            "Did not expect --cap-lints=allow in root-workspace exec proc-macro argv: {}".format(pm_argv),
        )

    # When built directly for the target/host configuration, the consumer rlib
    # must receive non-exec crate-type and extra flags. Under `build_for_host`,
    # the entire test suite runs in `-exec`.
    if "-exec" not in ctx.genfiles_dir.path:
        rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
        asserts.equals(env, 1, len(rustc_actions), "Expected 1 consumer Rustc action.")
        if rustc_actions:
            lib_argv = rustc_actions[0].argv
            asserts.true(
                env,
                "--cfg=non_exec_rlib_flag" in lib_argv,
                "Expected '--cfg=non_exec_rlib_flag' in rlib argv: {}".format(lib_argv),
            )
            asserts.true(
                env,
                "--cfg=from_extra_rustc_flags" in lib_argv,
                "Expected '--cfg=from_extra_rustc_flags' in rlib argv: {}".format(lib_argv),
            )
            asserts.true(
                env,
                "--cfg=from_default_rlib_flags" in lib_argv,
                "Expected '--cfg=from_default_rlib_flags' in rlib argv: {}".format(lib_argv),
            )
            asserts.false(
                env,
                "--cfg=exec_proc_macro_flag" in lib_argv,
                "Did not expect exec proc-macro flag in rlib argv: {}".format(lib_argv),
            )
            asserts.false(
                env,
                "--cap-lints=allow" in lib_argv,
                "Did not expect --cap-lints=allow in root-workspace rlib argv: {}".format(lib_argv),
            )
            asserts.equals(
                env,
                "from_default",
                target[rust_common.crate_info].rustc_env.get("DEFAULT_TOOLCHAIN_ENV"),
                "Expected CrateInfo.rustc_env to retain DEFAULT_TOOLCHAIN_ENV for rust-analyzer.",
            )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_exec_proc_macro_crate_type_flags_test = analysistest.make(
    _exec_proc_macro_crate_type_flags_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [_proc_macro_actions_aspect],
)

_DepRustcActionsInfo = provider(
    doc = "Captures (label, Rustc action argv list) pairs for a target and its deps.",
    fields = ["target_argvs", "dep_argvs"],
)

def _dep_rustc_actions_aspect_impl(target, ctx):
    own_argvs = [a.argv for a in target.actions if a.mnemonic == "Rustc"]
    dep_entries = []
    for dep in getattr(ctx.rule.attr, "deps", []):
        if _DepRustcActionsInfo in dep:
            dep_entries.extend(dep[_DepRustcActionsInfo].target_argvs)
            dep_entries.extend(dep[_DepRustcActionsInfo].dep_argvs)
    return [
        _DepRustcActionsInfo(
            target_argvs = [(str(target.label), own_argvs)],
            dep_argvs = dep_entries,
        ),
    ]

_dep_rustc_actions_aspect = aspect(
    implementation = _dep_rustc_actions_aspect_impl,
    attr_aspects = ["deps"],
    provides = [_DepRustcActionsInfo],
)

def _external_rules_rust_cap_lints_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    info = target[_DepRustcActionsInfo]
    own_argvs = [a.argv for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(own_argvs), "Expected 1 Rustc action on process_wrapper.")
    if own_argvs:
        asserts.true(
            env,
            "--cap-lints=allow" in own_argvs[0],
            "Expected '--cap-lints=allow' in @rules_rust//util/process_wrapper argv: {}".format(own_argvs[0]),
        )

    dep_rustc_entries = [(label, argv) for label, argvs in info.dep_argvs for argv in argvs]
    asserts.true(
        env,
        len(dep_rustc_entries) >= 1,
        "Expected at least 1 transitive Rustc dependency under @rules_rust//util/process_wrapper.",
    )
    for label, dep_argv in dep_rustc_entries:
        asserts.true(
            env,
            "--cap-lints=allow" in dep_argv,
            "Expected '--cap-lints=allow' in {} argv: {}".format(label, dep_argv),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_external_rules_rust_cap_lints_test = analysistest.make(
    _external_rules_rust_cap_lints_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS,
    extra_target_under_test_aspects = [_dep_rustc_actions_aspect],
)

def _assert_arg_contains(env, items, substring, label):
    matched = any([substring in item for item in items])
    asserts.true(
        env,
        matched,
        "Expected '{}' in {}: {}".format(substring, label, items),
    )

def _assert_arg_not_contains(env, items, substring, label):
    matched = any([substring in item for item in items])
    asserts.false(
        env,
        matched,
        "Did not expect '{}' in {}: {}".format(substring, label, items),
    )

def _wrapped_rust_test_crate_files_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action.")
    if rustc_actions:
        argv = rustc_actions[0].argv
        action_env = rustc_actions[0].env
        inputs = [f.basename for f in rustc_actions[0].inputs.to_list()]
        is_exec = "-exec" in ctx.genfiles_dir.path
        expected_argv = (
            ctx.attr.expected_exec_argv_substrings if (is_exec and ctx.attr.expected_exec_argv_substrings) else ctx.attr.expected_argv_substrings
        )
        unexpected_argv = (
            ctx.attr.unexpected_exec_argv_substrings if (is_exec and ctx.attr.unexpected_exec_argv_substrings) else ctx.attr.unexpected_argv_substrings
        )
        for s in expected_argv:
            _assert_arg_contains(env, argv, s, "Rustc argv")
        for s in unexpected_argv:
            _assert_arg_not_contains(env, argv, s, "Rustc argv")
        for k, v in ctx.attr.expected_env.items():
            asserts.equals(
                env,
                v,
                action_env.get(k),
                "Expected env {}={} in Rustc env: {}".format(k, repr(v), action_env),
            )
        for k in ctx.attr.unexpected_env_keys:
            asserts.false(
                env,
                k in action_env,
                "Did not expect env key '{}' in Rustc env: {}".format(k, action_env),
            )
        for name in ctx.attr.expected_input_basenames:
            asserts.true(
                env,
                name in inputs,
                "Expected input '{}' in Rustc inputs: {}".format(name, inputs),
            )
        for name in ctx.attr.unexpected_input_basenames:
            asserts.false(
                env,
                name in inputs,
                "Did not expect input '{}' in Rustc inputs: {}".format(name, inputs),
            )

    crate_info = target[rust_common.crate_info]
    cfgs = crate_info.cfgs
    for k, v in ctx.attr.expected_env.items():
        asserts.equals(
            env,
            v,
            crate_info.rustc_env.get(k),
            "Expected env {}={} in CrateInfo.rustc_env: {}".format(k, repr(v), crate_info.rustc_env),
        )
    for k in ctx.attr.unexpected_env_keys:
        asserts.false(
            env,
            k in crate_info.rustc_env,
            "Did not expect env key '{}' in CrateInfo.rustc_env: {}".format(k, crate_info.rustc_env),
        )
    for cfg in ctx.attr.expected_cfgs:
        asserts.true(env, cfg in cfgs, "Expected cfg '{}' in CrateInfo.cfgs: {}".format(cfg, cfgs))
    for cfg in ctx.attr.unexpected_cfgs:
        asserts.false(env, cfg in cfgs, "Did not expect cfg '{}' in CrateInfo.cfgs: {}".format(cfg, cfgs))

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_wrapped_rust_test_crate_files_test = analysistest.make(
    _wrapped_rust_test_crate_files_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:collect_cfgs")): True,
    },
    attrs = {
        "expected_argv_substrings": attr.string_list(default = []),
        "expected_cfgs": attr.string_list(default = []),
        "expected_env": attr.string_dict(default = {}),
        "expected_exec_argv_substrings": attr.string_list(default = []),
        "expected_input_basenames": attr.string_list(default = []),
        "unexpected_argv_substrings": attr.string_list(default = []),
        "unexpected_cfgs": attr.string_list(default = []),
        "unexpected_env_keys": attr.string_list(default = []),
        "unexpected_exec_argv_substrings": attr.string_list(default = []),
        "unexpected_input_basenames": attr.string_list(default = []),
    },
)

_wrapped_rust_test_crate_files_with_cli_env_test = analysistest.make(
    _wrapped_rust_test_crate_files_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:collect_cfgs")): True,
        str(Label("@rules_rust//rust/settings:extra_exec_rustc_env")): ["ENV_TIER_4_5=from_cli_extra"],
        str(Label("@rules_rust//rust/settings:extra_rustc_env")): ["ENV_TIER_4_5=from_cli_extra"],
    },
    attrs = {
        "expected_argv_substrings": attr.string_list(default = []),
        "expected_cfgs": attr.string_list(default = []),
        "expected_env": attr.string_dict(default = {}),
        "expected_exec_argv_substrings": attr.string_list(default = []),
        "expected_input_basenames": attr.string_list(default = []),
        "unexpected_argv_substrings": attr.string_list(default = []),
        "unexpected_cfgs": attr.string_list(default = []),
        "unexpected_env_keys": attr.string_list(default = []),
        "unexpected_exec_argv_substrings": attr.string_list(default = []),
        "unexpected_input_basenames": attr.string_list(default = []),
    },
)

def _clippy_flag_order_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    clippy_actions = [a for a in target.actions if a.mnemonic == "Clippy"]
    asserts.equals(env, 1, len(clippy_actions), "Expected 1 Clippy action.")
    if clippy_actions:
        argv = clippy_actions[0].argv

        # `build_for_host` runs the suite under `-exec`, where `collect_extra_rustc_flags`
        # emits `extra_exec_rustc_flags` instead of `extra_rustc_flags`.
        is_exec = "-exec" in ctx.genfiles_dir.path
        expected = (
            ctx.attr.expected_exec_ordered_substrings if (is_exec and ctx.attr.expected_exec_ordered_substrings) else ctx.attr.expected_ordered_substrings
        )
        unexpected = (
            ctx.attr.unexpected_exec_substrings if is_exec else ctx.attr.unexpected_substrings
        )
        prev_idx = -1
        prev_pattern = None
        for pattern in expected:
            matched_idx = -1
            for i in range(prev_idx + 1, len(argv)):
                if pattern in argv[i]:
                    matched_idx = i
                    break
            asserts.true(
                env,
                matched_idx >= 0,
                "Expected '{}' after '{}' (index {}) in Clippy argv: {}".format(
                    pattern,
                    prev_pattern,
                    prev_idx,
                    argv,
                ),
            )
            if matched_idx >= 0:
                prev_idx = matched_idx
                prev_pattern = pattern
        for pattern in unexpected:
            _assert_arg_not_contains(env, argv, pattern, "Clippy argv")

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_clippy_flag_order_test = analysistest.make(
    _clippy_flag_order_test_impl,
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:clippy_flag")): [],
    },
    extra_target_under_test_aspects = [rust_clippy_aspect],
    attrs = {
        "expected_exec_ordered_substrings": attr.string_list(default = []),
        "expected_ordered_substrings": attr.string_list(mandatory = True),
        "unexpected_exec_substrings": attr.string_list(default = []),
        "unexpected_substrings": attr.string_list(default = []),
    },
)

def _exec_groups_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    mnemonics = [a.mnemonic for a in target.actions]
    for expected in ctx.attr.expected_mnemonics:
        asserts.true(
            env,
            expected in mnemonics,
            "Expected action mnemonic '{}' in {}.".format(expected, mnemonics),
        )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_exec_groups_test = analysistest.make(
    _exec_groups_test_impl,
    # Enable pipelined compilation so `rlib` targets also create the
    # `RustcMetadata` action, which uses the "rustc" execution group.
    config_settings = _MOCK_TOOLCHAIN_CONFIG_SETTINGS | {
        str(Label("@rules_rust//rust/settings:pipelined_compilation")): True,
    },
    extra_target_under_test_aspects = [rust_clippy_aspect],
    attrs = {
        "expected_mnemonics": attr.string_list(mandatory = True),
    },
)

# `rust_doc_test` only creates the `RustdocTestCompile` action (which uses the
# "rustdoc" execution group) on nightly toolchains with compiled doctests
# enabled.
_compiled_doctest_exec_groups_test = analysistest.make(
    _exec_groups_test_impl,
    config_settings = {
        "//command_line_option:extra_toolchains": [
            str(Label("//build/bazel/rules/rust/tests/rules_rust_flags:mock_rust_nightly_toolchain")),
        ],
        str(Label("@rules_rust//rust/settings:experimental_compile_rustdoc_tests")): True,
    },
    attrs = {
        "expected_mnemonics": attr.string_list(mandatory = True),
    },
)

def rules_rust_flags_analysis_test_suite(name, *, visibility = None):
    """Defines fixtures and analysis tests for `@rules_rust` flag ordering and opt-out.

    Args:
        name: Name of the generated `test_suite` target.
        visibility: Visibility of the generated `test_suite` target.
    """
    write_text_file(
        name = "exec_pm_allow_unused_rsp",
        content = "-Aunused_variables\n-Aclippy::redundant_clone\n",
        filename = "exec_pm_allow_unused.rsp",
        visibility = ["//visibility:private"],
    )

    rust_proc_macro(
        name = "exec_proc_macro_fixture",
        srcs = ["proc_macro_noop.rs"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "exec_proc_macro_consumer_fixture",
        srcs = ["lib_clippy_override.rs"],
        edition = "2024",
        proc_macro_deps = [":exec_proc_macro_fixture"],
        rustc_flags_files = [":exec_pm_allow_unused_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _exec_proc_macro_crate_type_flags_test(
        name = "exec_proc_macro_crate_type_flags_test",
        target_under_test = ":exec_proc_macro_consumer_fixture",
        visibility = ["//visibility:private"],
    )

    _external_rules_rust_cap_lints_test(
        name = "external_rules_rust_cap_lints_test",
        target_under_test = "@rules_rust//util/process_wrapper",
        visibility = ["//visibility:private"],
    )

    write_text_file(
        name = "mock_crate_default_rsp",
        cfgs = ["from_crate_default"],
        content = "--cfg=from_crate_default\n",
        filename = "mock_crate_default.rsp",
        visibility = ["//visibility:private"],
    )
    write_text_file(
        name = "mock_crate_target_rsp",
        cfgs = ["from_crate_target"],
        content = "--cfg=from_crate_target\n",
        filename = "mock_crate_target.rsp",
        visibility = ["//visibility:private"],
    )
    write_text_file(
        name = "mock_crate_env",
        content = "ENV_KEY=crate\n",
        filename = "mock_crate.env",
        visibility = ["//visibility:private"],
    )
    write_text_file(
        name = "mock_test_default_rsp",
        cfgs = ["from_test_default"],
        content = "--cfg=from_test_default\n",
        filename = "mock_test_default.rsp",
        visibility = ["//visibility:private"],
    )
    write_text_file(
        name = "mock_test_target_rsp",
        cfgs = ["from_test_target"],
        content = "--cfg=from_test_target\n",
        filename = "mock_test_target.rsp",
        visibility = ["//visibility:private"],
    )
    write_text_file(
        name = "mock_test_env",
        content = "ENV_KEY=test\n",
        filename = "mock_test.env",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_wrapped_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        default_rustc_flags_files = [":mock_crate_default_rsp"],
        edition = "2024",
        rustc_env_files = [":mock_crate_env"],
        rustc_flags_files = [":mock_crate_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_wrapped_keep_files_fixture",
        crate = ":mock_wrapped_lib_fixture",
        default_rustc_flags_files = [":mock_test_default_rsp"],
        features = ["-opt_out_extra_flags"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "wrapped_test_preserves_crate_files_by_default_test",
        expected_argv_substrings = [
            "--cfg=from_extra_rustc_flags",
            "mock_test_default.rsp",
            "mock_crate_target.rsp",
        ],
        expected_cfgs = [
            "from_test_default",
            "from_crate_target",
        ],
        expected_env = {
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        expected_exec_argv_substrings = [
            "--cfg=from_extra_exec_rustc_flags",
            "mock_test_default.rsp",
            "mock_crate_target.rsp",
        ],
        expected_input_basenames = [
            "mock_test_default.rsp",
            "mock_crate_target.rsp",
            "mock_crate.env",
        ],
        target_under_test = ":mock_wrapped_keep_files_fixture",
        unexpected_argv_substrings = [
            "mock_crate_default.rsp",
            "--cfg=from_default_rustc_flags",
            "--cfg=from_default_exec_rustc_flags",
        ],
        unexpected_cfgs = ["from_crate_default"],
        unexpected_env_keys = ["DEFAULT_TOOLCHAIN_ENV"],
        unexpected_exec_argv_substrings = [
            "mock_crate_default.rsp",
            "--cfg=from_default_rustc_flags",
            "--cfg=from_default_exec_rustc_flags",
        ],
        unexpected_input_basenames = ["mock_crate_default.rsp"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_default_flags_enabled_fixture",
        crate = ":mock_wrapped_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "default_flags_enabled_test",
        expected_argv_substrings = [
            "--cfg=from_default_rustc_flags",
            "--cfg=from_extra_rustc_flags",
            "mock_crate_default.rsp",
            "mock_crate_target.rsp",
        ],
        expected_env = {
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        expected_exec_argv_substrings = [
            "--cfg=from_default_exec_rustc_flags",
            "--cfg=from_extra_exec_rustc_flags",
            "mock_crate_default.rsp",
            "mock_crate_target.rsp",
        ],
        target_under_test = ":mock_default_flags_enabled_fixture",
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_wrapped_replace_files_fixture",
        crate = ":mock_wrapped_lib_fixture",
        default_rustc_flags_files = [":mock_test_default_rsp"],
        features = ["-opt_out_extra_flags"],
        replace_crate_rustc_flags_files = True,
        rustc_env_files = [":mock_test_env"],
        rustc_flags_files = [":mock_test_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "wrapped_test_replace_crate_files_opt_in_test",
        expected_argv_substrings = [
            "mock_test_default.rsp",
            "mock_test_target.rsp",
        ],
        expected_cfgs = [
            "from_test_default",
            "from_test_target",
        ],
        expected_input_basenames = [
            "mock_test_default.rsp",
            "mock_test_target.rsp",
            "mock_test.env",
        ],
        target_under_test = ":mock_wrapped_replace_files_fixture",
        unexpected_argv_substrings = [
            "mock_crate_default.rsp",
            "mock_crate_target.rsp",
            "--cfg=from_default_rustc_flags",
            "--cfg=from_default_exec_rustc_flags",
        ],
        unexpected_cfgs = [
            "from_crate_default",
            "from_crate_target",
        ],
        unexpected_input_basenames = [
            "mock_crate_default.rsp",
            "mock_crate_target.rsp",
            "mock_crate.env",
        ],
        visibility = ["//visibility:private"],
    )

    rust_lint_config(
        name = "clippy_order_lints",
        clippy = {
            "redundant_clone": "deny",
        },
        rustc = {
            "unused_variables": "deny",
        },
        visibility = ["//visibility:private"],
    )

    write_text_file(
        name = "clippy_default_allow_warnings_rsp",
        content = "-Awarnings\n",
        filename = "clippy_default_allow_warnings.rsp",
        visibility = ["//visibility:private"],
    )

    write_text_file(
        name = "clippy_target_allow_rsp",
        content = "-Aunused_variables\n",
        filename = "clippy_target_allow.rsp",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "clippy_order_lint_config_fixture",
        srcs = ["lib_clippy_override.rs"],
        default_rustc_flags_files = [":clippy_default_allow_warnings_rsp"],
        edition = "2024",
        lint_config = ":clippy_order_lints",
        rustc_flags = ["-Aclippy::redundant_clone"],
        rustc_flags_files = [":clippy_target_allow_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "clippy_order_default_dwarnings_fixture",
        srcs = ["lib_clippy_override.rs"],
        default_rustc_flags_files = [":clippy_default_allow_warnings_rsp"],
        edition = "2024",
        rustc_flags = ["-Aclippy::redundant_clone"],
        rustc_flags_files = [":clippy_target_allow_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _clippy_flag_order_test(
        name = "clippy_lint_config_precedence_test",
        expected_exec_ordered_substrings = [
            "clippy_default_allow_warnings.rsp",
            "--cfg=from_extra_exec_rustc_flags",
            "--deny=unused_variables",
            "clippy_target_allow.rsp",
            "-Aclippy::redundant_clone",
        ],
        expected_ordered_substrings = [
            "clippy_default_allow_warnings.rsp",
            "--cfg=from_extra_rustc_flags",
            "--deny=unused_variables",
            "clippy_target_allow.rsp",
            "-Aclippy::redundant_clone",
        ],
        target_under_test = ":clippy_order_lint_config_fixture",
        unexpected_exec_substrings = ["--cfg=from_extra_rustc_flags"],
        unexpected_substrings = ["--cfg=from_extra_exec_rustc_flags"],
        visibility = ["//visibility:private"],
    )

    _clippy_flag_order_test(
        name = "clippy_default_dwarnings_precedence_test",
        expected_exec_ordered_substrings = [
            "clippy_default_allow_warnings.rsp",
            "--cfg=from_extra_exec_rustc_flags",
            "-Dwarnings",
            "clippy_target_allow.rsp",
            "-Aclippy::redundant_clone",
        ],
        expected_ordered_substrings = [
            "clippy_default_allow_warnings.rsp",
            "--cfg=from_extra_rustc_flags",
            "-Dwarnings",
            "clippy_target_allow.rsp",
            "-Aclippy::redundant_clone",
        ],
        target_under_test = ":clippy_order_default_dwarnings_fixture",
        unexpected_exec_substrings = ["--cfg=from_extra_rustc_flags"],
        unexpected_substrings = ["--cfg=from_extra_exec_rustc_flags"],
        visibility = ["//visibility:private"],
    )

    # Setting exec_group-prefixed exec_properties fails analysis with
    # InvalidExecGroupException unless the rule declares that execution group.
    rust_library(
        name = "exec_groups_lib_fixture",
        srcs = ["lib_clippy_override.rs"],
        edition = "2024",
        exec_properties = {"rustc.test_exec_group_prop": "1"},
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_doc(
        name = "exec_groups_doc_fixture",
        crate = ":exec_groups_lib_fixture",
        exec_properties = {"rustdoc.test_exec_group_prop": "1"},
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_doc_test(
        name = "exec_groups_doc_test_fixture",
        crate = ":exec_groups_lib_fixture",
        exec_properties = {"rustdoc.test_exec_group_prop": "1"},
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _exec_groups_test(
        name = "rustc_exec_group_test",
        expected_mnemonics = [
            "Clippy",
            "Rustc",
            "RustcMetadata",
        ],
        target_under_test = ":exec_groups_lib_fixture",
        visibility = ["//visibility:private"],
    )

    _exec_groups_test(
        name = "rustdoc_exec_group_test",
        expected_mnemonics = ["Rustdoc"],
        target_under_test = ":exec_groups_doc_fixture",
        visibility = ["//visibility:private"],
    )

    _compiled_doctest_exec_groups_test(
        name = "rustdoc_test_exec_group_test",
        expected_mnemonics = ["RustdocTestCompile"],
        target_under_test = ":exec_groups_doc_test_fixture",
        visibility = ["//visibility:private"],
    )

    _mock_build_flags_target(
        name = "mock_lib_bf",
        default_cfgs = ["bf_lib_default"],
        default_content = "--cfg=bf_lib_default\n",
        default_env = {
            "BF_DEFAULT_ENV": "from_lib_bf_default",
            "ENV_TIER_1_2": "from_lib_bf_default",
            "ENV_TIER_2_3": "from_lib_bf_default",
            "SHARED_ENV": "from_lib_bf_default",
        },
        default_filename = "mock_lib_bf_default.rsp",
        target_cfgs = ["bf_lib_target"],
        target_content = "--cfg=bf_lib_target\n",
        target_env = {
            "BF_TARGET_ENV": "from_lib_bf_target",
            "ENV_TIER_2_3": "from_lib_bf_target",
            "ENV_TIER_3_4": "from_lib_bf_target",
            "SHARED_ENV": "from_lib_bf_target",
            "TARGET_WINS_ENV": "from_lib_bf_target",
        },
        target_filename = "mock_lib_bf_target.rsp",
        visibility = ["//visibility:private"],
    )

    _mock_build_flags_target(
        name = "mock_test_bf",
        default_cfgs = ["bf_test_default"],
        default_content = "--cfg=bf_test_default\n",
        default_env = {
            "BF_DEFAULT_ENV": "from_test_bf_default",
        },
        default_filename = "mock_test_bf_default.rsp",
        target_cfgs = ["bf_test_target"],
        target_content = "--cfg=bf_test_target\n",
        target_env = {
            "BF_TARGET_ENV": "from_test_bf_target",
        },
        target_filename = "mock_test_bf_target.rsp",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_bf_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        rustc_build_flags_target = ":mock_lib_bf",
        rustc_env = {
            # Matches toolchain.default_rustc_env value to verify own_rustc_env
            # preserves explicit target env when a test opts out of defaults.
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "ENV_TIER_3_4": "from_lib_rustc_env",
            "ENV_TIER_4_5": "from_lib_rustc_env",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
        },
        rustc_env_files = [":mock_crate_env"],
        rustc_flags_files = [":mock_crate_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_with_cli_env_test(
        name = "build_flags_target_env_precedence_test",
        expected_argv_substrings = [
            "mock_lib_bf_default.rsp",
            "mock_lib_bf_target.rsp",
            "mock_crate_target.rsp",
        ],
        expected_cfgs = [
            "bf_lib_default",
            "bf_lib_target",
            "from_crate_target",
        ],
        expected_env = {
            "BF_TARGET_ENV": "from_lib_bf_target",
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "ENV_TIER_1_2": "from_default_tc",
            "ENV_TIER_2_3": "from_lib_bf_target",
            "ENV_TIER_3_4": "from_lib_rustc_env",
            "ENV_TIER_4_5": "from_cli_extra",
            "SHARED_ENV": "from_lib_bf_target",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        target_under_test = ":mock_bf_lib_fixture",
        unexpected_env_keys = ["BF_DEFAULT_ENV"],
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_bf_opt_out_env_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        features = ["-opt_out_extra_flags"],
        rustc_build_flags_target = ":mock_lib_bf",
        rustc_env = {
            "ENV_TIER_3_4": "from_lib_rustc_env",
            "ENV_TIER_4_5": "from_lib_rustc_env",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
        },
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_with_cli_env_test(
        name = "build_flags_target_opt_out_env_precedence_test",
        expected_env = {
            "BF_DEFAULT_ENV": "from_lib_bf_default",
            "BF_TARGET_ENV": "from_lib_bf_target",
            "ENV_TIER_1_2": "from_lib_bf_default",
            "ENV_TIER_2_3": "from_lib_bf_target",
            "ENV_TIER_3_4": "from_lib_rustc_env",
            "ENV_TIER_4_5": "from_cli_extra",
            "SHARED_ENV": "from_lib_bf_target",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        target_under_test = ":mock_bf_opt_out_env_lib_fixture",
        unexpected_env_keys = ["DEFAULT_TOOLCHAIN_ENV"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_bf_wrapped_test_fixture",
        crate = ":mock_bf_lib_fixture",
        features = ["-opt_out_extra_flags"],
        rustc_build_flags_target = ":mock_test_bf",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "build_flags_target_test_replaces_bf_preserves_user_files_test",
        expected_argv_substrings = [
            "mock_test_bf_default.rsp",
            "mock_test_bf_target.rsp",
            "mock_crate_target.rsp",
        ],
        expected_cfgs = [
            "bf_test_default",
            "bf_test_target",
            "from_crate_target",
        ],
        expected_env = {
            "BF_DEFAULT_ENV": "from_test_bf_default",
            "BF_TARGET_ENV": "from_test_bf_target",
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "TARGET_WINS_ENV": "from_lib_rustc_env",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        expected_input_basenames = [
            "mock_test_bf_default.rsp",
            "mock_test_bf_target.rsp",
            "mock_crate_target.rsp",
            "mock_crate.env",
        ],
        target_under_test = ":mock_bf_wrapped_test_fixture",
        unexpected_argv_substrings = [
            "mock_lib_bf_default.rsp",
            "mock_lib_bf_target.rsp",
        ],
        unexpected_cfgs = [
            "bf_lib_default",
            "bf_lib_target",
        ],
        unexpected_env_keys = ["SHARED_ENV"],
        unexpected_input_basenames = [
            "mock_lib_bf_default.rsp",
            "mock_lib_bf_target.rsp",
        ],
        visibility = ["//visibility:private"],
    )

    _mock_build_flags_target(
        name = "mock_lib_bf_overlapping_cfg",
        default_cfgs = ["bf_lib_default"],
        default_content = "--cfg=bf_lib_default\n",
        default_env = {
            "BF_DEFAULT_ENV": "from_lib_bf_default",
        },
        default_filename = "mock_lib_bf_overlap_default.rsp",
        # Deliberately includes `from_crate_target` (which also appears in
        # `:mock_crate_target_rsp`) to verify wrapped rust_test preserves user
        # cfgs even when the crate's rustc_build_flags_target had the same cfg.
        target_cfgs = ["bf_lib_target", "from_crate_target"],
        target_content = "--cfg=bf_lib_target\n--cfg=from_crate_target\n",
        target_env = {
            "BF_TARGET_ENV": "from_lib_bf_target",
        },
        target_filename = "mock_lib_bf_overlap_target.rsp",
        visibility = ["//visibility:private"],
    )

    _mock_build_flags_target(
        name = "mock_test_target_only_bf",
        target_cfgs = ["bf_test_target_only"],
        target_content = "--cfg=bf_test_target_only\n",
        target_env = {
            "BF_TARGET_ENV": "from_test_target_only_bf",
        },
        target_filename = "mock_test_target_only_bf.rsp",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_bf_opt_out_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        features = ["-opt_out_extra_flags"],
        rustc_build_flags_target = ":mock_lib_bf_overlapping_cfg",
        rustc_flags_files = [":mock_crate_target_rsp"],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_bf_target_only_wrapped_test_fixture",
        crate = ":mock_bf_opt_out_lib_fixture",
        rustc_build_flags_target = ":mock_test_target_only_bf",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "build_flags_target_only_test_preserves_crate_bf_defaults_test",
        expected_argv_substrings = [
            "mock_lib_bf_overlap_default.rsp",
            "mock_test_target_only_bf.rsp",
            "mock_crate_target.rsp",
        ],
        expected_cfgs = [
            "bf_lib_default",
            "bf_test_target_only",
            "from_crate_target",
        ],
        expected_env = {
            "BF_DEFAULT_ENV": "from_lib_bf_default",
            "BF_TARGET_ENV": "from_test_target_only_bf",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        expected_input_basenames = [
            "mock_lib_bf_overlap_default.rsp",
            "mock_test_target_only_bf.rsp",
            "mock_crate_target.rsp",
        ],
        target_under_test = ":mock_bf_target_only_wrapped_test_fixture",
        unexpected_argv_substrings = [
            "mock_lib_bf_overlap_target.rsp",
            "--cfg=from_default_rustc_flags",
            "--cfg=from_default_exec_rustc_flags",
        ],
        unexpected_cfgs = [
            "bf_lib_target",
        ],
        unexpected_env_keys = ["DEFAULT_TOOLCHAIN_ENV"],
        unexpected_input_basenames = [
            "mock_lib_bf_overlap_target.rsp",
        ],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_replace_re_enables_defaults_fixture",
        crate = ":mock_bf_opt_out_lib_fixture",
        replace_crate_rustc_flags_files = True,
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "wrapped_test_replace_crate_files_re_enables_defaults_test",
        expected_argv_substrings = [
            "--cfg=from_default_rustc_flags",
        ],
        expected_env = {
            "DEFAULT_TOOLCHAIN_ENV": "from_default",
            "ENV_TIER_1_2": "from_default_tc",
            "UNCONDITIONAL_TOOLCHAIN_ENV": "from_extra",
        },
        expected_exec_argv_substrings = [
            "--cfg=from_default_exec_rustc_flags",
        ],
        target_under_test = ":mock_replace_re_enables_defaults_fixture",
        unexpected_argv_substrings = [
            "mock_lib_bf_overlap_default.rsp",
            "mock_lib_bf_overlap_target.rsp",
            "mock_crate_target.rsp",
        ],
        unexpected_env_keys = [
            "BF_DEFAULT_ENV",
            "BF_TARGET_ENV",
        ],
        visibility = ["//visibility:private"],
    )

    _mock_rust_wrapper(
        name = "mock_wrapped_bf_outer",
        actual = ":mock_bf_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapper_aspects_test(
        name = "wrapper_aspects_propagation_test",
        target_under_test = ":mock_wrapped_bf_outer",
        visibility = ["//visibility:private"],
    )

    _mock_crate_group_wrapper(
        name = "mock_crate_group_inner",
        actual = ":mock_bf_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _mock_crate_group_wrapper(
        name = "mock_nested_crate_group_outer",
        actual = ":mock_crate_group_inner",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _nested_crate_group_wrapper_rust_analyzer_test(
        name = "nested_crate_group_wrapper_rust_analyzer_test",
        target_under_test = ":mock_nested_crate_group_outer",
        visibility = ["//visibility:private"],
    )

    _mock_transition_rust_wrapper(
        name = "mock_transition_target_outer",
        actual = ":mock_bf_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _transition_wrapper_target_rust_analyzer_test(
        name = "transition_wrapper_target_rust_analyzer_test",
        target_under_test = ":mock_transition_target_outer",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_gen_compile_data_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        compile_data = [":mock_crate_default_rsp"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _mock_rust_wrapper(
        name = "mock_wrapped_gen_outer",
        actual = ":mock_gen_compile_data_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapper_generated_srcs_rust_analyzer_test(
        name = "wrapper_generated_srcs_rust_analyzer_test",
        target_under_test = ":mock_wrapped_gen_outer",
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_empty_srcs_gen_wrapped_test_fixture",
        crate = ":mock_gen_compile_data_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapper_generated_srcs_rust_analyzer_test(
        name = "empty_srcs_wrapped_test_generated_srcs_rust_analyzer_test",
        target_under_test = ":mock_empty_srcs_gen_wrapped_test_fixture",
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_cc_feature_default_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_cc_feature_opted_out_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        features = ["-" + BUILD_FLAGS_FEATURE_NAME],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_cc_feature_baseline_test_fixture",
        crate = ":mock_cc_feature_default_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_cc_feature_inherited_test_fixture",
        crate = ":mock_cc_feature_opted_out_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_cc_feature_explicit_test_fixture",
        crate = ":mock_cc_feature_opted_out_lib_fixture",
        features = ["-" + BUILD_FLAGS_FEATURE_NAME],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _cc_feature_target_triple(
        name = "mock_cc_feature_wrapped_test_triple",
        testonly = True,
        baseline = ":mock_cc_feature_baseline_test_fixture",
        explicit = ":mock_cc_feature_explicit_test_fixture",
        inherited = ":mock_cc_feature_inherited_test_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _cc_feature_suppression_test(
        name = "wrapped_test_cc_feature_suppression_test",
        mnemonic = "Rustc",
        target_under_test = ":mock_cc_feature_wrapped_test_triple",
        visibility = ["//visibility:private"],
    )

    _cc_feature_control_test(
        name = "wrapped_test_cc_feature_control_test",
        mnemonic = "Rustc",
        target_under_test = ":mock_cc_feature_wrapped_test_triple",
        visibility = ["//visibility:private"],
    )

    rust_doc(
        name = "mock_cc_feature_baseline_doc_fixture",
        crate = ":mock_cc_feature_default_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_doc(
        name = "mock_cc_feature_inherited_doc_fixture",
        crate = ":mock_cc_feature_opted_out_lib_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_doc(
        name = "mock_cc_feature_explicit_doc_fixture",
        crate = ":mock_cc_feature_opted_out_lib_fixture",
        features = ["-" + BUILD_FLAGS_FEATURE_NAME],
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _cc_feature_target_triple(
        name = "mock_cc_feature_rust_doc_triple",
        baseline = ":mock_cc_feature_baseline_doc_fixture",
        explicit = ":mock_cc_feature_explicit_doc_fixture",
        inherited = ":mock_cc_feature_inherited_doc_fixture",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _cc_feature_suppression_test(
        name = "rust_doc_cc_feature_suppression_test",
        mnemonic = "Rustdoc",
        target_under_test = ":mock_cc_feature_rust_doc_triple",
        visibility = ["//visibility:private"],
    )

    _cc_feature_control_test(
        name = "rust_doc_cc_feature_control_test",
        mnemonic = "Rustdoc",
        target_under_test = ":mock_cc_feature_rust_doc_triple",
        visibility = ["//visibility:private"],
    )

    _mock_build_flags_target(
        name = "mock_cargo_env_bf",
        default_env = {
            "CARGO_PKG_HOMEPAGE": "https://default-bf.example",
        },
        target_env = {
            "CARGO_PKG_DESCRIPTION": "target-bf-desc",
        },
        visibility = ["//visibility:private"],
    )

    rust_library(
        name = "mock_cargo_env_lib_fixture",
        srcs = ["lib_wrapped_test.rs"],
        edition = "2024",
        features = ["-opt_out_extra_flags"],
        rustc_build_flags_target = ":mock_cargo_env_bf",
        rustc_env = {
            "CARGO_PKG_AUTHORS": "target-authors",
        },
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    rust_test(
        name = "mock_cargo_env_wrapped_test_fixture",
        crate = ":mock_cargo_env_lib_fixture",
        features = ["-opt_out_extra_flags"],
        rustc_build_flags_target = ":mock_cargo_env_bf",
        tags = ["manual"],
        visibility = ["//visibility:private"],
    )

    _wrapped_rust_test_crate_files_test(
        name = "wrapped_test_preserves_bf_and_toolchain_cargo_env_test",
        expected_env = {
            "CARGO_PKG_HOMEPAGE": "https://default-bf.example",
            "CARGO_PKG_DESCRIPTION": "target-bf-desc",
            "CARGO_PKG_AUTHORS": "target-authors",
        },
        target_under_test = ":mock_cargo_env_wrapped_test_fixture",
        visibility = ["//visibility:private"],
    )

    native.test_suite(
        name = name,
        tests = [
            ":build_flags_target_env_precedence_test",
            ":build_flags_target_only_test_preserves_crate_bf_defaults_test",
            ":build_flags_target_opt_out_env_precedence_test",
            ":build_flags_target_test_replaces_bf_preserves_user_files_test",
            ":clippy_default_dwarnings_precedence_test",
            ":clippy_lint_config_precedence_test",
            ":default_flags_enabled_test",
            ":empty_srcs_wrapped_test_generated_srcs_rust_analyzer_test",
            ":exec_proc_macro_crate_type_flags_test",
            ":external_rules_rust_cap_lints_test",
            ":nested_crate_group_wrapper_rust_analyzer_test",
            ":rust_doc_cc_feature_control_test",
            ":rust_doc_cc_feature_suppression_test",
            ":rustc_exec_group_test",
            ":rustdoc_exec_group_test",
            ":rustdoc_test_exec_group_test",
            ":transition_wrapper_target_rust_analyzer_test",
            ":wrapped_test_cc_feature_control_test",
            ":wrapped_test_cc_feature_suppression_test",
            ":wrapped_test_preserves_bf_and_toolchain_cargo_env_test",
            ":wrapped_test_preserves_crate_files_by_default_test",
            ":wrapped_test_replace_crate_files_opt_in_test",
            ":wrapped_test_replace_crate_files_re_enables_defaults_test",
            ":wrapper_aspects_propagation_test",
            ":wrapper_generated_srcs_rust_analyzer_test",
        ],
        visibility = visibility,
    )
