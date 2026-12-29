# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for collecting licenses for a given target and its transitive closure.

How it works
============
1. The `fuchsia_licenses_collection` rule depends on the `_collect_licenses` aspect.
2. The aspect visits all targets in the build graph and collects:
   1. `LicenseInfo` providers from the 'applicable_licenses' attribute.
   2. `_UnlicensedTargetInfo` providers for each dependent target that should have a license.
3. The aspect recursively aggregates these providers all the way up to the `root_target`
   that is under analysis. However, it ignores dependencies through rules, attributes, and other
   targets that match `IGNORE_POLICY` from `@fuchsia_rules_common//licenses:collection_policy.bzl`
   plus SDK-specific ignore entries. It also ignores tool dependencies.
4. The results for `root_target` are serialized into JSON and passed to verify_licenses_collection.py.
5. verify_licenses_collection.py performs further analysis and may issue build failures if licenses
   are missing.
6. The verified JSON is passed as an output, which is then read by `fuchsia_licenses_spdx`.
"""

load(
    "@fuchsia_rules_common//licenses:collection.bzl",
    "VisitedTargetInfo",
    "make_collect_licenses_aspect",
    "write_licenses_collection_json",
)
load("@fuchsia_rules_common//licenses:common.bzl", "to_package_str")
load("providers.bzl", "LicensesCollectionInfo")

_collect_licenses = make_collect_licenses_aspect(
    extra_ignore_targets = [
        str(Label("@fuchsia_sdk//:meta/manifest.json")),  # SDK metadata, not shipping to clients.
    ],
    extra_ignore_workspaces = [
        Label("@fuchsia_clang").repo_name,  # TODO(https://fxbug.dev/42177702): clang bazel defs should provide licenses.
        Label("@fuchsia_sdk").repo_name,  # TODO(https://fxbug.dev/42081016): sdk atoms should provide licenses.
        Label("@rules_fuchsia").repo_name,  # TODO(https://fxbug.dev/42081016): sdk rules should provide licenses.
    ],
    extra_ignore_packages = [
        to_package_str(Label("@rules_fuchsia//fuchsia/tools")),
    ],
)

def _fuchsia_licenses_collection_impl(ctx):
    gathered_licenses_info = ctx.attr.root_target[VisitedTargetInfo]

    licenses_collection_file = ctx.actions.declare_file("%s.licenses_collection.json" % ctx.attr.name)
    write_licenses_collection_json(
        ctx,
        root_target_label = ctx.attr.root_target.label,
        gathered_licenses_info = gathered_licenses_info,
        output_file = licenses_collection_file,
    )

    verified_licenses_collection_file = ctx.actions.declare_file("%s.verified_licenses_collection.json" % ctx.attr.name)

    # Verification is performed as an action (Execution phase) rather than in Starlark (Analysis phase).
    # Otherwise, any verification failure prevents Bazel graph analysis from successful completion,
    # severely impacting infra integration and usability (e.g. can't even run `bazel query`).
    ctx.actions.run(
        progress_message = "Verifying license collection %s" % licenses_collection_file.path,
        inputs = [licenses_collection_file],
        outputs = [verified_licenses_collection_file],
        mnemonic = "FuchsiaLicensesCollectionVerify",
        executable = ctx.executable._verify_collection_tool,
        arguments = [
            "--licenses_collection_input=%s" % licenses_collection_file.path,
            "--verified_licenses_collection_output=%s" % verified_licenses_collection_file.path,
        ],
    )

    return [LicensesCollectionInfo(
        json_file = verified_licenses_collection_file,
        license_files = depset([i.license_text for i in gathered_licenses_info.license_infos.to_list()]),
    )]

fuchsia_licenses_collection = rule(
    doc = """
Collects all licenses in the transitive closure of `root_target`,
while making sure that all prebuilts and third-party dependencies
have associated licenses. Tool dependencies are ignored.
""",
    implementation = _fuchsia_licenses_collection_impl,
    provides = [LicensesCollectionInfo],
    attrs = {
        "root_target": attr.label(
            doc = "The target to collect the licenses from, including its transitive dependencies.",
            mandatory = True,
            aspects = [_collect_licenses],
        ),
        "_verify_collection_tool": attr.label(
            executable = True,
            cfg = "exec",
            default = "//fuchsia/tools/licenses:verify_licenses_collection",
        ),
    },
)
