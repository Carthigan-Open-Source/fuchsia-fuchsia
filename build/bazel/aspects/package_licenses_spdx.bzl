# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Aspect for generating an SPDX license document for a Fuchsia package."""

load(
    "@fuchsia_rules_common//licenses:collection.bzl",
    "VisitedTargetInfo",
    "collect_licenses_aspect",
    "write_licenses_collection_json",
)
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")

visibility(["//build/bazel/aspects/..."])

_CROSS_REFS_BASE_URL = "https://cs.opensource.google/fuchsia/fuchsia/+/main:"

def _generate_package_licenses_spdx_impl(target, actx):
    if FuchsiaPackageInfo not in target:
        return [OutputGroupInfo()]

    gathered_licenses_info = target[VisitedTargetInfo]

    licenses_collection_file = actx.actions.declare_file(
        "%s.package_licenses_collection.json" % target.label.name,
    )
    write_licenses_collection_json(
        actx,
        root_target_label = target.label,
        gathered_licenses_info = gathered_licenses_info,
        output_file = licenses_collection_file,
    )

    license_files = (
        [] if gathered_licenses_info.is_ignored else [
            i.license_text
            for i in gathered_licenses_info.license_infos.to_list()
        ]
    )

    spdx_output = actx.actions.declare_file(
        "%s.package_licenses.spdx.json" % target.label.name,
    )
    package_name = getattr(target[FuchsiaPackageInfo], "package_name", None) or target.label.name

    # Generate the SPDX directly from `licenses_collection_file` without running
    # `verify_licenses_collection` here. Batched `bazel_action()` builds apply
    # this aspect to all top-level targets in the batch (including non-shipping
    # tools and testonly packages), so unlicensed-target enforcement is deferred
    # to GN's `generated_licenses_spdx_tool`, which inspects
    # `licenses_collection_file` only for packages actually consumed by a
    # `generated_licenses_spdx()` target.
    actx.actions.run(
        progress_message = "Generating SPDX for %s" % target.label,
        inputs = [licenses_collection_file] + license_files,
        outputs = [spdx_output],
        mnemonic = "FuchsiaPackageLicensesSpdxGen",
        executable = actx.executable._generate_licenses_spdx_tool,
        arguments = [
            "--licenses_used=%s" % licenses_collection_file.path,
            "--spdx_output=%s" % spdx_output.path,
            "--root_package_name=%s" % package_name,
            "--root_package_homepage=https://fuchsia.dev",
            "--document_namespace=%s%s" % (_CROSS_REFS_BASE_URL, target.label.package),
            "--licenses_cross_refs_base_url=%s" % _CROSS_REFS_BASE_URL,
            "--quiet",
        ],
    )

    return [
        OutputGroupInfo(
            fuchsia_package_licenses_spdx = depset([spdx_output]),
            fuchsia_package_licenses_collection = depset([licenses_collection_file]),
        ),
    ]

generate_package_licenses_spdx = aspect(
    doc = "Generates an SPDX license document and collection JSON for a target providing FuchsiaPackageInfo.",
    implementation = _generate_package_licenses_spdx_impl,
    # Does not propagate; runs only on top-level FuchsiaPackageInfo targets.
    requires = [collect_licenses_aspect],
    required_aspect_providers = [VisitedTargetInfo],
    provides = [OutputGroupInfo],
    attrs = {
        "_generate_licenses_spdx_tool": attr.label(
            executable = True,
            cfg = "exec",
            default = "@fuchsia_rules_common//licenses/tools:generate_licenses_spdx",
        ),
    },
)
