# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the `validations` attribute of package resource rules."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//:utils.bzl",
    "make_resource_struct",
)
load(
    "@fuchsia_rules_common//licenses:collection.bzl",
    "VisitedTargetInfo",
    "collect_licenses_aspect",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageInfo",
    "FuchsiaPackageResourcesInfo",
)

visibility("private")

def _create_stamp_action(ctx, stamp, should_fail, failure_message):
    if should_fail:
        ctx.actions.run_shell(
            outputs = [stamp],
            arguments = [failure_message],
            command = 'echo "$1" >&2; exit 1',
            mnemonic = "FakeResourceValidationFail",
        )
    else:
        ctx.actions.run_shell(
            outputs = [stamp],
            arguments = [stamp.path],
            command = 'printf "ok\\n" > "$1"',
            mnemonic = "FakeResourceValidationPass",
        )

def _fake_validation_target_impl(ctx):
    default_files = []
    validation_files = []

    if ctx.attr.mode in ("default_output", "both"):
        stamp = ctx.actions.declare_file(ctx.label.name + ".default.stamp")
        _create_stamp_action(ctx, stamp, ctx.attr.should_fail, ctx.attr.failure_message)
        default_files.append(stamp)

    if ctx.attr.mode in ("validation_group", "both"):
        stamp = ctx.actions.declare_file(ctx.label.name + ".validation.stamp")
        _create_stamp_action(ctx, stamp, ctx.attr.should_fail, ctx.attr.failure_message)
        validation_files.append(stamp)

    providers = [DefaultInfo(files = depset(default_files))]
    if validation_files:
        providers.append(OutputGroupInfo(_validation = depset(validation_files)))

    if ctx.attr.emit_leaked_resource:
        leaked = ctx.actions.declare_file(ctx.label.name + ".leaked.txt")
        ctx.actions.write(leaked, content = "must not be packaged\n")
        providers.append(
            FuchsiaPackageResourcesInfo(
                resources = [
                    make_resource_struct(
                        src = leaked,
                        dest = "data/leaked_from_validation.txt",
                    ),
                ],
            ),
        )

    return providers

fake_validation_target = rule(
    doc = "Fixture rule producing stamp files in `DefaultInfo.files`, `OutputGroupInfo._validation`, or both.",
    implementation = _fake_validation_target_impl,
    attrs = {
        "mode": attr.string(
            doc = "Where to expose stamp outputs: `default_output`, `validation_group`, or `both`.",
            default = "default_output",
            values = ["default_output", "validation_group", "both"],
        ),
        "should_fail": attr.bool(
            doc = "If True, the validation action fails at execution time.",
            default = False,
        ),
        "failure_message": attr.string(
            doc = "Diagnostic message emitted to stderr when `should_fail` is True.",
            default = "fake resource validation failed",
        ),
        "emit_leaked_resource": attr.bool(
            doc = "If True, also emits a `FuchsiaPackageResourcesInfo` to verify packages ignore it.",
            default = False,
        ),
        "non_exec_input": attr.label(
            doc = "Optional non-executable input (such as a schema or golden file) for license-isolation tests.",
            allow_single_file = True,
        ),
    },
)

def _resource_validations_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actual_dests = sorted([
        r.dest
        for r in target[FuchsiaPackageResourcesInfo].resources
    ])
    asserts.equals(
        env,
        sorted(ctx.attr.expected_resource_dests),
        actual_dests,
        "Unexpected resource destinations in `FuchsiaPackageResourcesInfo`.",
    )

    actual_symlink_paths = sorted([
        s.path
        for s in target[DefaultInfo].default_runfiles.root_symlinks.to_list()
    ])
    asserts.equals(
        env,
        sorted(ctx.attr.expected_resource_dests),
        actual_symlink_paths,
        "Unexpected root_symlinks in `DefaultInfo.default_runfiles`.",
    )

    has_validation_group = (
        OutputGroupInfo in target and
        hasattr(target[OutputGroupInfo], "_validation")
    )
    if not ctx.attr.expected_validation_basenames:
        asserts.false(
            env,
            has_validation_group,
            "Expected no `_validation` output group when `validations` is empty.",
        )
    else:
        asserts.true(
            env,
            has_validation_group,
            "Expected `_validation` output group on target with `validations`.",
        )
        if has_validation_group:
            actual_validations = sorted([
                f.basename
                for f in target[OutputGroupInfo]._validation.to_list()
            ])
            asserts.equals(
                env,
                sorted(ctx.attr.expected_validation_basenames),
                actual_validations,
                "Unexpected files in `OutputGroupInfo._validation`.",
            )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

resource_validations_test = analysistest.make(
    _resource_validations_test_impl,
    doc = "Verifies `OutputGroupInfo._validation` and `FuchsiaPackageResourcesInfo` on resource rules.",
    attrs = {
        "expected_resource_dests": attr.string_list(
            doc = "Expected package destinations in `FuchsiaPackageResourcesInfo`.",
            mandatory = True,
        ),
        "expected_validation_basenames": attr.string_list(
            doc = "Expected basenames in `OutputGroupInfo._validation` (empty means absent).",
            mandatory = True,
        ),
    },
)

def _package_resource_validation_isolation_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    pkg_info = target[FuchsiaPackageInfo]

    actual_dests = sorted([r.dest for r in pkg_info.package_resources])
    for expected in ctx.attr.expected_dests:
        asserts.true(
            env,
            expected in actual_dests,
            "Expected resource dest '{}' in {}, got {}.".format(
                expected,
                target.label,
                actual_dests,
            ),
        )
    for forbidden in ctx.attr.forbidden_dests:
        asserts.false(
            env,
            forbidden in actual_dests,
            "Did not expect resource dest '{}' in {}, got {}.".format(
                forbidden,
                target.label,
                actual_dests,
            ),
        )

    packaged_basenames = sorted([f.basename for f in pkg_info.files])
    for forbidden_basename in ctx.attr.forbidden_packaged_basenames:
        asserts.false(
            env,
            forbidden_basename in packaged_basenames,
            "Did not expect validation file '{}' in `FuchsiaPackageInfo.files` of {}.".format(
                forbidden_basename,
                target.label,
            ),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

package_resource_validation_isolation_test = analysistest.make(
    _package_resource_validation_isolation_test_impl,
    doc = "Verifies that resource validation stamps and transitive resources under `validations` are excluded from `fx_package()`.",
    attrs = {
        "expected_dests": attr.string_list(
            doc = "Resource destinations expected in `FuchsiaPackageInfo.package_resources`.",
            mandatory = True,
        ),
        "forbidden_dests": attr.string_list(
            doc = "Resource destinations that must not appear in `FuchsiaPackageInfo.package_resources`.",
            default = [],
        ),
        "forbidden_packaged_basenames": attr.string_list(
            doc = "File basenames (such as validation stamps) that must not appear in `FuchsiaPackageInfo.files`.",
            default = [],
        ),
    },
)

def _resource_license_isolation_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    visited = target[VisitedTargetInfo]

    unlicensed = visited.unlicensed_target_infos.to_list()
    if ctx.attr.expect_unlicensed_targets:
        asserts.true(
            env,
            len(unlicensed) > 0,
            "Expected unlicensed targets on {}, got none.".format(target.label),
        )
    else:
        asserts.equals(
            env,
            [],
            [str(u.label) for u in unlicensed],
            "Expected no unlicensed targets on {}, got {}.".format(
                target.label,
                [str(u.label) for u in unlicensed],
            ),
        )

    actual_license_names = sorted([i.package_name for i in visited.license_infos.to_list()])
    for expected in ctx.attr.expected_license_package_names:
        asserts.true(
            env,
            expected in actual_license_names,
            "Expected license package '{}' on {}, got {}.".format(
                expected,
                target.label,
                actual_license_names,
            ),
        )
    for forbidden in ctx.attr.forbidden_license_package_names:
        asserts.false(
            env,
            forbidden in actual_license_names,
            "Did not expect license package '{}' on {}, got {}.".format(
                forbidden,
                target.label,
                actual_license_names,
            ),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

resource_license_isolation_test = analysistest.make(
    _resource_license_isolation_test_impl,
    doc = "Verifies `collect_licenses_aspect` behavior on validation targets and resources with `validations`.",
    extra_target_under_test_aspects = [collect_licenses_aspect],
    attrs = {
        "expect_unlicensed_targets": attr.bool(
            doc = "Whether `VisitedTargetInfo.unlicensed_target_infos` is expected to be non-empty.",
            default = False,
        ),
        "expected_license_package_names": attr.string_list(
            doc = "License `package_name` values expected in `VisitedTargetInfo.license_infos`.",
            default = [],
        ),
        "forbidden_license_package_names": attr.string_list(
            doc = "License `package_name` values that must not appear in `VisitedTargetInfo.license_infos`.",
            default = [],
        ),
    },
)
