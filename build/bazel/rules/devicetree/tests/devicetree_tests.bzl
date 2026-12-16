# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis and build verification rules for devicetree Bazel rules."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@fuchsia_rules_common//devicetree:providers.bzl", "FuchsiaDeviceTreeSegmentInfo")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)

visibility("private")

def _assert_preprocess_flags(env, preprocess_action, expected_flags):
    pp_argv = preprocess_action.argv
    asserts.true(env, "-undef" in pp_argv, "Expected -undef in DtsPreprocess argv: %s" % pp_argv)
    asserts.true(env, "-P" in pp_argv, "Expected -P in DtsPreprocess argv: %s" % pp_argv)
    for flag in expected_flags:
        tokens = flag.split(" ")
        found = any([
            pp_argv[i:i + len(tokens)] == tokens
            for i in range(len(pp_argv) - len(tokens) + 1)
        ])
        asserts.true(
            env,
            found,
            "Expected flag %r in DtsPreprocess argv: %s" % (flag, pp_argv),
        )

def _dtb_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(files))
    asserts.equals(env, ctx.attr.expected_output_short_path, files[0].short_path)

    actions = analysistest.target_actions(env)
    preprocess_actions = [a for a in actions if a.mnemonic == "DtsPreprocess"]
    compile_actions = [a for a in actions if a.mnemonic == "DtbCompile"]

    asserts.equals(env, 1 if ctx.attr.expect_preprocess else 0, len(preprocess_actions))
    asserts.equals(env, 1, len(compile_actions))

    if ctx.attr.expect_preprocess:
        _assert_preprocess_flags(env, preprocess_actions[0], ctx.attr.expected_preprocess_flags)

    compile_argv = compile_actions[0].argv
    asserts.equals(env, "compile", compile_argv[1])
    for flag in ctx.attr.expected_dtcflags:
        asserts.true(
            env,
            flag in compile_argv,
            "Expected dtcflag %r in DtbCompile argv: %s" % (flag, compile_argv),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

dtb_actions_test = analysistest.make(
    _dtb_actions_test_impl,
    doc = "Verifies actions and outputs of a `dtb()` target.",
    attrs = {
        "expected_output_short_path": attr.string(
            doc = "Expected short_path of the compiled `.dtb` output.",
            mandatory = True,
        ),
        "expect_preprocess": attr.bool(
            doc = "Whether a `DtsPreprocess` action is expected.",
            default = False,
        ),
        "expected_preprocess_flags": attr.string_list(
            doc = "Flags expected to appear in `DtsPreprocess` argv.",
            default = [],
        ),
        "expected_dtcflags": attr.string_list(
            doc = "Flags expected to appear in `DtbCompile` argv.",
            default = [],
        ),
    },
)

def _devicetree_fragment_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        FuchsiaDeviceTreeSegmentInfo in target,
        "Expected FuchsiaDeviceTreeSegmentInfo on %s" % target.label,
    )
    segment = target[FuchsiaDeviceTreeSegmentInfo]
    includes = segment.includes.to_list()
    segment_files = [f.basename for f in segment.files.to_list()]

    for basename in ctx.attr.expected_segment_file_basenames:
        asserts.true(
            env,
            basename in segment_files,
            "Expected %r in FuchsiaDeviceTreeSegmentInfo.files, got %s" % (basename, segment_files),
        )
    for basename in ctx.attr.unexpected_segment_file_basenames:
        asserts.false(
            env,
            basename in segment_files,
            "Did not expect %r in FuchsiaDeviceTreeSegmentInfo.files, got %s" % (basename, segment_files),
        )
    asserts.true(
        env,
        len(includes) >= 2,
        "Expected root and directory entries in FuchsiaDeviceTreeSegmentInfo.includes, got %s" % includes,
    )
    for inc in ctx.attr.unexpected_segment_includes:
        asserts.false(
            env,
            inc in includes,
            "Did not expect %r in FuchsiaDeviceTreeSegmentInfo.includes, got %s" % (inc, includes),
        )

    actions = analysistest.target_actions(env)
    preprocess_actions = [a for a in actions if a.mnemonic == "DtsPreprocess"]
    asserts.equals(env, 1 if ctx.attr.expect_preprocess else 0, len(preprocess_actions))

    if ctx.attr.expect_preprocess:
        _assert_preprocess_flags(env, preprocess_actions[0], ctx.attr.expected_preprocess_flags)

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

devicetree_fragment_actions_test = analysistest.make(
    _devicetree_fragment_actions_test_impl,
    doc = "Verifies providers and actions of a `devicetree_fragment()` target.",
    attrs = {
        "expect_preprocess": attr.bool(
            doc = "Whether a `DtsPreprocess` action is expected.",
            default = False,
        ),
        "expected_preprocess_flags": attr.string_list(
            doc = "Flags expected to appear in `DtsPreprocess` argv.",
            default = [],
        ),
        "expected_segment_file_basenames": attr.string_list(
            doc = "File basenames expected in `FuchsiaDeviceTreeSegmentInfo.files`.",
            default = [],
        ),
        "unexpected_segment_file_basenames": attr.string_list(
            doc = "File basenames that must not appear in `FuchsiaDeviceTreeSegmentInfo.files`.",
            default = [],
        ),
        "unexpected_segment_includes": attr.string_list(
            doc = "Include directories that must not appear in `FuchsiaDeviceTreeSegmentInfo.includes`.",
            default = [],
        ),
    },
)

def _devicetree_actions_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    files = target[DefaultInfo].files.to_list()
    asserts.equals(env, 1, len(files))
    asserts.equals(env, ctx.attr.expected_output_short_path, files[0].short_path)

    output_groups = target[OutputGroupInfo]
    validation_files = [f.basename for f in output_groups._validation.to_list()]
    asserts.equals(env, [ctx.attr.expected_validation_basename], validation_files)

    decompiled_files = [f.basename for f in output_groups.decompiled_dts.to_list()]
    asserts.equals(env, [ctx.attr.expected_decompiled_basename], decompiled_files)

    actions = analysistest.target_actions(env)
    preprocess_actions = [a for a in actions if a.mnemonic == "DtsPreprocess"]
    compile_actions = [a for a in actions if a.mnemonic == "DtbCompile"]
    decompile_actions = [a for a in actions if a.mnemonic == "DtbDecompile"]
    golden_actions = [a for a in actions if a.mnemonic == "VerifyGoldenFiles"]

    asserts.equals(env, 1 if ctx.attr.expect_preprocess else 0, len(preprocess_actions))
    asserts.equals(env, 1, len(compile_actions))
    asserts.equals(env, 1, len(decompile_actions))
    asserts.equals(env, 1, len(golden_actions))

    if ctx.attr.expect_preprocess:
        _assert_preprocess_flags(env, preprocess_actions[0], ctx.attr.expected_preprocess_flags)

    compile_argv = compile_actions[0].argv
    asserts.equals(env, "compile", compile_argv[1])
    decompile_argv = decompile_actions[0].argv
    asserts.equals(env, "decompile", decompile_argv[1])
    for flag in ctx.attr.expected_dtcflags:
        asserts.true(
            env,
            flag in compile_argv,
            "Expected dtcflag %r in DtbCompile argv: %s" % (flag, compile_argv),
        )
        asserts.true(
            env,
            flag in decompile_argv,
            "Expected dtcflag %r in DtbDecompile argv: %s" % (flag, decompile_argv),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

devicetree_actions_test = analysistest.make(
    _devicetree_actions_test_impl,
    doc = "Verifies providers, output groups, and actions of a `devicetree()` target.",
    attrs = {
        "expected_output_short_path": attr.string(
            doc = "Expected short_path of the compiled `<name>.dtb` output.",
            mandatory = True,
        ),
        "expected_decompiled_basename": attr.string(
            doc = "Expected basename of the decompiled `.dts` file in `OutputGroupInfo.decompiled_dts`.",
            mandatory = True,
        ),
        "expected_validation_basename": attr.string(
            doc = "Expected basename of the golden verification stamp in `OutputGroupInfo._validation`.",
            mandatory = True,
        ),
        "expect_preprocess": attr.bool(
            doc = "Whether a `DtsPreprocess` action is expected.",
            default = False,
        ),
        "expected_preprocess_flags": attr.string_list(
            doc = "Flags expected to appear in `DtsPreprocess` argv.",
            default = [],
        ),
        "expected_dtcflags": attr.string_list(
            doc = "Flags expected to appear in both `DtbCompile` and `DtbDecompile` argv.",
            default = [],
        ),
    },
)

def _visitor_link_action_test_impl(ctx):
    env = analysistest.begin(ctx)

    link_actions = [
        a
        for a in analysistest.target_actions(env)
        if a.mnemonic == "CppLink"
    ]
    asserts.equals(env, 1, len(link_actions))
    argv = link_actions[0].argv
    asserts.true(
        env,
        any(["--version-script," in arg and arg.endswith("visitor.ld") for arg in argv]),
        "Expected --version-script,...visitor.ld in CppLink argv: %s" % argv,
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

visitor_link_action_test = analysistest.make(
    _visitor_link_action_test_impl,
    doc = "Verifies that a devicetree visitor's `.so` target links with `visitor.ld`.",
)

def _verify_devicetree_package_impl(ctx):
    pkg_info = ctx.attr.package[FuchsiaPackageInfo]
    actual_dests = sorted([r.dest for r in pkg_info.package_resources])
    for expected_dest in ctx.attr.expected_dests:
        if expected_dest not in actual_dests:
            fail("Expected %r in package_resources of %s, got %s" % (
                expected_dest,
                ctx.attr.package.label,
                actual_dests,
            ))

    debug_info = ctx.attr.package[DebugSymbolManifestInfo]
    if not debug_info.unstripped_binaries.to_list():
        fail("Expected unstripped binaries in DebugSymbolManifestInfo for %s" % ctx.attr.package.label)

    stamp = ctx.actions.declare_file(ctx.label.name + ".stamp")
    ctx.actions.write(output = stamp, content = "ok\n")
    return [DefaultInfo(files = depset([stamp]))]

verify_devicetree_package = rule(
    doc = "Verifies that `fx_package` contains the expected devicetree visitor `.so` and `.dtb` resources.",
    implementation = _verify_devicetree_package_impl,
    attrs = {
        "package": attr.label(
            doc = "The `fx_package()` target to inspect.",
            providers = [FuchsiaPackageInfo],
            aspects = [collect_debug_symbols_manifest_aspect],
            mandatory = True,
        ),
        "expected_dests": attr.string_list(
            doc = "Resource destinations expected in `FuchsiaPackageInfo.package_resources`.",
            mandatory = True,
        ),
    },
)
