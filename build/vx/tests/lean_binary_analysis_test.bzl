# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `lean_binary`, `lean_test`, and `lean_axiom_test` action wiring."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

visibility(["//build/vx/tests"])

_LeanBinaryActionsInfo = provider(
    doc = "Collected Lean binary actions, validation outputs, and transitive action mnemonics.",
    fields = {
        "binary_actions": "List of action structs (`mnemonic`, `argv`, `inputs`, `outputs`) from the target `_lean_binary`.",
        "validation_files": "List of `_validation` `OutputGroupInfo` `File`s from the target `_lean_binary`.",
        "all_mnemonics": "Depset of all action mnemonics across the target and its transitive `binary`/`deps` closure.",
    },
)

def _lean_binary_actions_aspect_impl(target, ctx):
    own_mnemonics = [a.mnemonic for a in target.actions]
    transitive_mnemonics = []

    binary_target = getattr(ctx.rule.attr, "binary", None)
    if binary_target != None and _LeanBinaryActionsInfo in binary_target:
        bin_info = binary_target[_LeanBinaryActionsInfo]
        binary_actions = bin_info.binary_actions
        validation_files = bin_info.validation_files
        transitive_mnemonics.append(bin_info.all_mnemonics)
    else:
        binary_actions = [
            struct(
                mnemonic = a.mnemonic,
                argv = a.argv,
                inputs = a.inputs,
                outputs = a.outputs,
            )
            for a in target.actions
        ]
        validation_files = (
            target[OutputGroupInfo]._validation.to_list() if (OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "_validation")) else []
        )

    for dep in getattr(ctx.rule.attr, "deps", []):
        if _LeanBinaryActionsInfo in dep:
            transitive_mnemonics.append(dep[_LeanBinaryActionsInfo].all_mnemonics)

    return [
        _LeanBinaryActionsInfo(
            binary_actions = binary_actions,
            validation_files = validation_files,
            all_mnemonics = depset(direct = own_mnemonics, transitive = transitive_mnemonics),
        ),
    ]

_lean_binary_actions_aspect = aspect(
    implementation = _lean_binary_actions_aspect_impl,
    attr_aspects = ["binary", "deps"],
    provides = [_LeanBinaryActionsInfo],
)

def _lean_binary_audit_wiring_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_LeanBinaryActionsInfo]

    audit_actions = [a for a in info.binary_actions if a.mnemonic == "LeanEnvAudit"]
    link_actions = [a for a in info.binary_actions if a.mnemonic == "LeanLink"]
    compile_actions = [a for a in info.binary_actions if a.mnemonic == "LeanCompile"]
    c_compile_actions = [a for a in info.binary_actions if a.mnemonic == "LeanCCompile"]

    asserts.equals(env, 1, len(audit_actions), "Expected exactly one LeanEnvAudit action.")
    asserts.equals(env, 1, len(link_actions), "Expected exactly one LeanLink action.")
    asserts.equals(env, 1, len(compile_actions), "Expected exactly one LeanCompile action.")
    asserts.equals(env, 1, len(c_compile_actions), "Expected exactly one LeanCCompile action.")

    if c_compile_actions:
        c_cmd = " ".join(c_compile_actions[0].argv)
        for expected_flag in (
            'export LEAN_SYSROOT="$lean_dir"',
            "-ffile-compilation-dir=.",
            "-no-canonical-prefixes",
            "-ffile-prefix-map=$PWD/=",
        ):
            asserts.true(
                env,
                expected_flag in c_cmd,
                "Expected LeanCCompile command to contain '{}'.".format(expected_flag),
            )

    if audit_actions and link_actions:
        audit_outputs = audit_actions[0].outputs.to_list()
        asserts.equals(env, 1, len(audit_outputs), "Expected one LeanEnvAudit stamp output.")
        audit_stamp = audit_outputs[0]
        asserts.true(
            env,
            audit_stamp.basename.endswith("_env_audit.ok"),
            "Expected audit stamp ending in _env_audit.ok, got: " + audit_stamp.basename,
        )

        link_inputs = link_actions[0].inputs.to_list()
        asserts.true(
            env,
            audit_stamp in link_inputs,
            "Expected LeanLink inputs to include {}.".format(audit_stamp.short_path),
        )
        asserts.true(
            env,
            audit_stamp in info.validation_files,
            "Expected _validation output group to include {}.".format(audit_stamp.short_path),
        )

        audit_argv = audit_actions[0].argv
        actual_modules = sorted([arg for arg in audit_argv if arg.startswith("--module=")])
        expected_modules = sorted(["--module=" + m for m in ctx.attr.expected_modules])
        asserts.equals(
            env,
            expected_modules,
            actual_modules,
            "Expected LeanEnvAudit --module flags to cover every transitive dep and main module.",
        )

    if compile_actions:
        compile_outputs = [f.basename for f in compile_actions[0].outputs.to_list()]
        asserts.true(
            env,
            any([name.endswith(".c") for name in compile_outputs]),
            "Expected single-pass LeanCompile to emit .c output, got: " + str(compile_outputs),
        )

    all_mnemonics = info.all_mnemonics.to_list()
    asserts.false(
        env,
        "LeanEmitC" in all_mnemonics,
        "Expected no separate LeanEmitC action in transitive closure.",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

lean_binary_audit_wiring_test = analysistest.make(
    _lean_binary_audit_wiring_test_impl,
    doc = "Verifies that `lean_binary` / `lean_test` wires `LeanEnvAudit` over all transitive deps into `LeanLink` and emits `.c` in a single pass.",
    extra_target_under_test_aspects = [_lean_binary_actions_aspect],
    attrs = {
        "expected_modules": attr.string_list(
            mandatory = True,
            doc = "Expected `<module>:<role>` pairs passed to `LeanEnvAudit`.",
        ),
    },
)

def _lean_binary_analysis_failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _lean_axiom_audit_wiring_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    info = target[_LeanBinaryActionsInfo]

    audit_actions = [a for a in info.binary_actions if a.mnemonic == "LeanEnvAudit"]
    asserts.equals(env, 1, len(audit_actions), "Expected exactly one LeanEnvAudit action.")
    if audit_actions:
        audit_argv = audit_actions[0].argv
        actual_modules = sorted([arg for arg in audit_argv if arg.startswith("--module=")])
        expected_modules = sorted(["--module=" + m for m in ctx.attr.expected_modules])
        asserts.equals(
            env,
            expected_modules,
            actual_modules,
            "Expected LeanEnvAudit --module flags to cover every transitive dep.",
        )
        actual_theorems = sorted([arg for arg in audit_argv if arg.startswith("--require-theorem=")])
        expected_theorems = sorted(["--require-theorem=" + t for t in ctx.attr.expected_theorems])
        asserts.equals(
            env,
            expected_theorems,
            actual_theorems,
            "Expected LeanEnvAudit --require-theorem flags to match `theorems`.",
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

lean_axiom_audit_wiring_test = analysistest.make(
    _lean_axiom_audit_wiring_test_impl,
    doc = "Verifies that `lean_axiom_test` wires `LeanEnvAudit` over all transitive deps and required theorems.",
    extra_target_under_test_aspects = [_lean_binary_actions_aspect],
    attrs = {
        "expected_modules": attr.string_list(
            mandatory = True,
            doc = "Expected `<module>:<role>` pairs passed to `LeanEnvAudit`.",
        ),
        "expected_theorems": attr.string_list(
            default = [],
            doc = "Expected theorem names passed to `LeanEnvAudit` via `--require-theorem=`.",
        ),
    },
)

lean_binary_analysis_failure_test = analysistest.make(
    _lean_binary_analysis_failure_test_impl,
    doc = "Verifies that an invalid `lean_binary` configuration fails at analysis time.",
    expect_failure = True,
    attrs = {
        "expected_message": attr.string(mandatory = True),
    },
)
