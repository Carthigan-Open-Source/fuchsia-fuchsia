# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for the rules and macros in shared_library.bzl."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")

visibility("private")

def _end_or_fail_build(env):
    # `analysistest` normally reports failures only when the test is run, so
    # also fail analysis directly if built via `fx build`.
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

def _cc_link_stub_from_ifs_file_name_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # The stub is imported as an interface library because the test targets
    # use `system_provided = True`. Tools such as @rules_rust derive
    # `-l<name>` from this file, so it must be named `lib<name>.so`.
    linker_inputs = [
        linker_input
        for linker_input in target[CcInfo].linking_context.linker_inputs.to_list()
        if any([library.interface_library for library in linker_input.libraries])
    ]
    basenames = [
        library.interface_library.basename
        for linker_input in linker_inputs
        for library in linker_input.libraries
        if library.interface_library
    ]
    asserts.equals(env, [ctx.attr.expected_stub_basename], basenames)

    additional_input_files = [
        f
        for linker_input in linker_inputs
        for f in linker_input.additional_inputs
    ]
    additional_inputs = [f.basename for f in additional_input_files]
    if not ctx.attr.expected_dynamic_link_for_side_effects:
        asserts.equals(env, [ctx.attr.expected_stub_basename], additional_inputs)
        write_actions = [
            action
            for action in analysistest.target_actions(env)
            if action.mnemonic == "FileWrite"
        ]
        asserts.equals(env, 1, len(write_actions))
        if write_actions and additional_input_files:
            expected_directive = 'INPUT(AS_NEEDED("' + additional_input_files[0].path + '"))'
            asserts.true(
                env,
                expected_directive in write_actions[0].content,
                "Expected `{}` in wrapper script, got: {}".format(
                    expected_directive,
                    write_actions[0].content,
                ),
            )
    else:
        asserts.equals(env, [], additional_inputs)

    return _end_or_fail_build(env)

cc_link_stub_from_ifs_file_name_test = analysistest.make(
    _cc_link_stub_from_ifs_file_name_test_impl,
    doc = "Checks the file name and `dynamic_link_for_side_effects` wiring of a `cc_link_stub_from_ifs_file(system_provided = True)` target.",
    attrs = {
        "expected_dynamic_link_for_side_effects": attr.bool(
            doc = "Whether the target is expected to link the raw ELF stub directly without `INPUT(AS_NEEDED(...))`.",
            default = False,
        ),
        "expected_stub_basename": attr.string(
            doc = "Expected basename of the link stub `.so` file.",
            mandatory = True,
        ),
    },
)

def _cc_shared_library_transitive_features_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # The transition wrapper is non-executable and should forward the
    # transitioned DefaultInfo directly without creating an outer-config symlink.
    asserts.equals(
        env,
        [],
        target.actions,
        "Expected no wrapper symlink actions on transitioned shared library.",
    )
    asserts.true(
        env,
        CcSharedLibraryInfo in target,
        "Expected CcSharedLibraryInfo on transitioned shared library.",
    )
    asserts.true(
        env,
        OutputGroupInfo in target and hasattr(target[OutputGroupInfo], "main_shared_library_output"),
        "Expected OutputGroupInfo with main_shared_library_output on transitioned shared library.",
    )

    default_files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(default_files), "Expected 1 output .so file.")
    if default_files and CcSharedLibraryInfo in target:
        asserts.true(
            env,
            default_files[0].root.path != ctx.bin_dir.path,
            "Expected DefaultInfo output in transitioned config root distinct from {}, got {}.".format(
                ctx.bin_dir.path,
                default_files[0].root.path,
            ),
        )
        shlib_libs = target[CcSharedLibraryInfo].linker_input.libraries
        asserts.equals(
            env,
            1,
            len(shlib_libs),
            "Expected 1 library entry in CcSharedLibraryInfo.linker_input.libraries.",
        )
        if shlib_libs:
            asserts.equals(
                env,
                shlib_libs[0].resolved_symlink_dynamic_library.path,
                default_files[0].path,
                "Expected DefaultInfo output to match transitioned CcSharedLibraryInfo File.",
            )
        default_runfiles = target[DefaultInfo].default_runfiles.files.to_list()
        data_runfiles = target[DefaultInfo].data_runfiles.files.to_list()
        asserts.true(
            env,
            default_files[0] in default_runfiles,
            "Expected {} in default_runfiles, got {}.".format(
                default_files[0],
                default_runfiles,
            ),
        )
        asserts.true(
            env,
            default_files[0] in data_runfiles,
            "Expected {} in data_runfiles, got {}.".format(
                default_files[0],
                data_runfiles,
            ),
        )

    return _end_or_fail_build(env)

cc_shared_library_transitive_features_test = analysistest.make(
    _cc_shared_library_transitive_features_test_impl,
    doc = "Checks that fx_cc_shared_library_only(transitive_features = ...) " +
          "forwards the transitioned File and runfiles directly and preserves providers.",
)

def _shared_library_gn_outputs_novariant_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    pkg_prefix = target.label.package + "/"

    expected_dir = ctx.attr.expected_dir
    base_dir = expected_dir.removesuffix(".novariant")
    expected_mappings = {
        expected_dir + "/" + rel: base_dir + "/" + rel
        for rel in ctx.attr.expected_relative_outputs
    }
    actual_outputs = sorted([
        f.short_path.removeprefix(pkg_prefix)
        for f in target[DefaultInfo].files.to_list()
    ])
    asserts.equals(env, sorted(expected_mappings.keys()), actual_outputs)

    # Every output must be a symlink to the corresponding file built in the
    # transitioned (variant-stripped) configuration rather than the outer
    # `asan` config.
    symlink_actions = [
        action
        for action in analysistest.target_actions(env)
        if action.mnemonic == "Symlink"
    ]
    asserts.equals(env, len(expected_mappings), len(symlink_actions))
    actual_mappings = {}
    for action in symlink_actions:
        inputs = action.inputs.to_list()
        outputs = action.outputs.to_list()
        asserts.equals(env, 1, len(inputs))
        asserts.equals(env, 1, len(outputs))
        if inputs and outputs:
            actual_mappings[outputs[0].short_path.removeprefix(pkg_prefix)] = (
                inputs[0].short_path.removeprefix(pkg_prefix)
            )
            asserts.true(
                env,
                inputs[0].root.path != ctx.bin_dir.path,
                "Expected transitioned input root distinct from {}, got {}.".format(
                    ctx.bin_dir.path,
                    inputs[0].root.path,
                ),
            )
    asserts.equals(env, expected_mappings, actual_mappings)

    return _end_or_fail_build(env)

shared_library_gn_outputs_novariant_test = analysistest.make(
    _shared_library_gn_outputs_novariant_test_impl,
    doc = "Checks that `<name>.novariant` from `shared_library_gn_outputs()` strips active variant features and exposes all four GN outputs under `<name>.novariant/`.",
    attrs = {
        "expected_dir": attr.string(
            doc = "Package-relative directory name of the `.novariant` target.",
            mandatory = True,
        ),
        "expected_relative_outputs": attr.string_list(
            doc = "Expected output paths relative to `expected_dir`.",
            mandatory = True,
        ),
    },
    config_settings = {
        "//command_line_option:features": ["asan"],
        str(Label("@fuchsia_rules_common//build_flags:enabled_features")): ["asan"],
    },
)

def _verify_elf_dt_needed_impl(ctx):
    stamp = ctx.actions.declare_file(ctx.label.name + ".stamp")
    checks = [
        "set -euo pipefail",
        'dynamic=$("$1" -d "$2")',
    ]
    for expected in ctx.attr.expected_needed:
        needle = "Shared library: [%s]" % expected
        checks.append(
            'if [[ "$dynamic" != *%s* ]]; then echo "Missing expected DT_NEEDED %s in $2" >&2; echo "$dynamic" >&2; exit 1; fi' % (
                repr(needle),
                expected,
            ),
        )
    for forbidden in ctx.attr.forbidden_needed:
        needle = "Shared library: [%s]" % forbidden
        checks.append(
            'if [[ "$dynamic" == *%s* ]]; then echo "Found forbidden DT_NEEDED %s in $2" >&2; echo "$dynamic" >&2; exit 1; fi' % (
                repr(needle),
                forbidden,
            ),
        )
    checks.append('printf "ok\\n" > "$3"')

    args = ctx.actions.args()
    args.add(ctx.executable._llvm_readelf)
    args.add(ctx.file.binary)
    args.add(stamp)

    ctx.actions.run_shell(
        inputs = [ctx.file.binary],
        tools = [ctx.executable._llvm_readelf],
        outputs = [stamp],
        command = "\n".join(checks),
        arguments = [args],
        mnemonic = "VerifyElfDtNeeded",
    )

    return [DefaultInfo(files = depset([stamp]))]

verify_elf_dt_needed = rule(
    doc = "Verifies expected and forbidden `DT_NEEDED` entries of an ELF binary at build time.",
    implementation = _verify_elf_dt_needed_impl,
    attrs = {
        "binary": attr.label(
            doc = "ELF binary or shared library target to inspect.",
            allow_single_file = True,
            mandatory = True,
        ),
        "expected_needed": attr.string_list(
            doc = "SONAMEs that must appear as `DT_NEEDED` entries.",
        ),
        "forbidden_needed": attr.string_list(
            doc = "SONAMEs that must not appear as `DT_NEEDED` entries.",
        ),
        "_llvm_readelf": attr.label(
            default = "@prebuilt_clang//:bin/llvm-readelf",
            allow_single_file = True,
            executable = True,
            cfg = "exec",
        ),
    },
)
