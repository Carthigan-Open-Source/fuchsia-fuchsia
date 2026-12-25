# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared license-collection aspect and JSON writer for Fuchsia Bazel rules."""

load("@rules_license//rules:providers.bzl", "LicenseInfo")
load("collection_policy.bzl", "is_3p_target", "make_ignore_policy")
load(
    "common.bzl",
    "bool_dict",
    "check_is_target",
    "is_same_package",
    "is_target",
    "to_file_path",
    "to_label_str",
    "to_package_str",
)

visibility("public")

VisitedTargetInfo = provider(
    doc = "Information about a target visited by the collecting aspect.",
    fields = {
        "is_ignored": "Whether the target was ignored.",
        "license_infos": "Depset of LicenseInfo instances.",
        "unlicensed_target_infos": "Depset of _UnlicensedTargetInfo instances.",
    },
)

_UnlicensedTargetInfo = provider(
    doc = "Target without associated license.",
    fields = {
        "label": "Target's Label object.",
        "build_file_path": "The build file where the target resides.",
        "rule_kind": "The target's rule kind (e.g. `cc_library`).",
        "unlicensed_resources": "The Depset of the resources that need licenses.",
        "rule_attr_names": "The names of the rule attributes where the resources are referenced.",
    },
)

def _is_target_in_ignore_policy(target, policy):
    check_is_target(target)
    label = target.label
    workspace_name = label.workspace_name

    # Repos created by the root module have canonical names starting with "+"
    # (the root module's own name is empty), e.g. "+_repo_rules<N>+internal_sdk".
    # Direct Bzlmod module dependencies not visible in the caller's repo
    # mapping (e.g. "rules_rust") have canonical names "<module_name>+".
    # Only those are matched by apparent/module name, so a same-named repo
    # from some other module isn't silently exempted from license checks.
    if (
        workspace_name in policy.workspaces or
        (workspace_name.startswith("+") and workspace_name.split("+")[-1] in policy.workspaces) or
        (workspace_name.endswith("+") and workspace_name.removesuffix("+") in policy.workspaces)
    ):
        return True
    extension_repos = policy.extension_repos
    if extension_repos and "+" in workspace_name:
        parts = workspace_name.split("+")
        if len(parts) >= 3 and parts[0] in extension_repos and parts[-1] in extension_repos[parts[0]]:
            return True
    label_str = to_label_str(label)
    if label_str in policy.targets:
        return True
    package_str = to_package_str(label)
    if package_str in policy.packages:
        return True
    return False

def _is_rule_in_ignore_policy(rule, policy):
    return rule.kind in policy.rules

def _is_rule_exempt_from_self_license(rule, policy):
    return rule.kind in policy.rules_without_self_license

def _does_target_need_license(target, policy, optional_rule = None):
    check_is_target(target)
    if _is_target_in_ignore_policy(target, policy):
        return False
    elif optional_rule and (_is_rule_in_ignore_policy(optional_rule, policy) or _is_rule_exempt_from_self_license(optional_rule, policy)):
        return False
    elif is_3p_target(target):
        return True
    else:
        return False

def _does_target_need_visiting(target, policy, optional_rule = None):
    check_is_target(target)
    if _is_target_in_ignore_policy(target, policy):
        return False
    elif optional_rule and _is_rule_in_ignore_policy(optional_rule, policy):
        return False
    else:
        return True

_APPLICABLE_LICENSES_ATTR = "applicable_licenses"  # Bazel <= 7.x
_PACKAGE_METADATA_ATTR = "package_metadata"  # Bazel >= 8.x

def _visit_target(target, ctx, policy):
    if not _does_target_need_visiting(target, policy, optional_rule = ctx.rule):
        return [VisitedTargetInfo(
            is_ignored = True,
            license_infos = depset(),
            unlicensed_target_infos = depset(),
        )]

    license_infos = []
    unlicensed_target_infos = []
    transitive_providers = []

    has_applicable_licenses = False
    for license_dep in getattr(ctx.rule.attr, _APPLICABLE_LICENSES_ATTR, []):
        # This target has applicable_licenses. Lets collect the licenses.
        has_applicable_licenses = True
        if LicenseInfo in license_dep:
            license_infos.append(license_dep[LicenseInfo])
        else:
            # applicable_licenses must reference a `license` target, which is a provider of LicenseInfo.
            fail("No LicenseInfo provided for %s. Is this target a `license` target?" % license_dep)

    for metadata_dep in getattr(ctx.rule.attr, _PACKAGE_METADATA_ATTR, []):
        if LicenseInfo in metadata_dep:
            has_applicable_licenses = True
            license_infos.append(metadata_dep[LicenseInfo])

    target_needs_license = not has_applicable_licenses and _does_target_need_license(target, policy, optional_rule = ctx.rule)

    unlicensed_resources = []
    unlicensed_resources_attributes = {}

    def visit_dependency(attr_name, dep):
        if not is_target(dep):
            return

        if VisitedTargetInfo in dep:
            transitive_provider = dep[VisitedTargetInfo]
            if not transitive_provider.is_ignored:
                transitive_providers.append(transitive_provider)
        else:
            # Aspects don't visit local files (same package) or files used via exports_files
            # (See https://github.com/bazelbuild/rules_license/issues/107)
            if not is_same_package(target, dep):
                dep_needs_licenses = not has_applicable_licenses and _does_target_need_license(dep, policy)
                if dep_needs_licenses:
                    unlicensed_resources.append(dep)
                    if attr_name not in unlicensed_resources_attributes:
                        unlicensed_resources_attributes[attr_name] = True

    def visit_attributes(attribute_names):
        ignore_attrs_by_rule = policy.rule_attributes[ctx.rule.kind] if ctx.rule.kind in policy.rule_attributes else []
        ignore_attrs = policy.attributes | bool_dict(ignore_attrs_by_rule + [_APPLICABLE_LICENSES_ATTR, _PACKAGE_METADATA_ATTR] + [e for e in dir(ctx.rule.executable)])

        for attr_name in attribute_names:
            if attr_name in ignore_attrs:
                continue
            attr_value = getattr(ctx.rule.attr, attr_name)
            if type(attr_value) == type([]):
                # Handle label_list attributes:
                for v in attr_value:
                    visit_dependency(attr_name, v)
            elif type(attr_value) == type(dict):
                # Handle label_keyed_string_dict:
                for k in attr_value.keys():
                    visit_dependency(attr_name, k)
            else:
                # label attribute
                visit_dependency(attr_name, attr_value)

    visit_attributes(dir(ctx.rule.attr))

    if target_needs_license or unlicensed_resources:
        unlicensed_target_infos.append(_UnlicensedTargetInfo(
            label = target.label,
            rule_kind = ctx.rule.kind,
            build_file_path = ctx.build_file_path,
            unlicensed_resources = depset(unlicensed_resources) if not target_needs_license else None,
            rule_attr_names = ",".join(sorted(unlicensed_resources_attributes.keys())) if not target_needs_license else None,
        ))

    return [VisitedTargetInfo(
        is_ignored = False,
        license_infos = depset(license_infos, transitive = [p.license_infos for p in transitive_providers]),
        unlicensed_target_infos = depset(unlicensed_target_infos, transitive = [p.unlicensed_target_infos for p in transitive_providers]),
    )]

def make_collect_licenses_aspect(
        *,
        extra_ignore_targets = [],
        extra_ignore_workspaces = [],
        extra_ignore_packages = [],
        extra_ignore_extension_repos = {}):
    """Creates a license-collection aspect with additional ignore-policy entries.

    Callers must assign the returned aspect to a top-level global variable in a
    `.bzl` file so Bazel can export it.

    Args:
        extra_ignore_targets: Additional canonical target label strings to ignore.
        extra_ignore_workspaces: Additional canonical workspace names (or
            root/module apparent names) to ignore.
        extra_ignore_packages: Additional canonical package strings (`@repo//pkg`)
            to ignore.
        extra_ignore_extension_repos: Optional dict mapping a Bzlmod module name
            to repository names created by its extensions to ignore.

    Returns:
        An `aspect` providing `VisitedTargetInfo`.
    """
    policy = make_ignore_policy(
        extra_targets = extra_ignore_targets,
        extra_workspaces = extra_ignore_workspaces,
        extra_packages = extra_ignore_packages,
        extra_extension_repos = extra_ignore_extension_repos,
    )

    def _impl(target, ctx):
        return _visit_target(target, ctx, policy)

    return aspect(
        doc = "Aspect for analyzing the build graph for license information.",
        implementation = _impl,
        attr_aspects = ["*"],  # Traverse all graph edges.
        attrs = {},
        provides = [VisitedTargetInfo],
        apply_to_generating_rules = True,
    )

# Default license-collection aspect for callers outside `@rules_fuchsia` (such
# as in-tree platform aspects) that cannot resolve `@rules_fuchsia`,
# `@fuchsia_sdk`, or `@fuchsia_clang` via `Label()`. `@rules_fuchsia` builds
# its own aspect with `make_collect_licenses_aspect()` and `Label()` resolution
# so out-of-tree `override_repo()` and cross-module extensions are honored.
collect_licenses_aspect = make_collect_licenses_aspect(
    extra_ignore_workspaces = [
        "rules_fuchsia",  # TODO(https://fxbug.dev/42081016): sdk rules should provide licenses.
    ],
    extra_ignore_extension_repos = {
        "rules_fuchsia": [
            "fuchsia_clang",  # TODO(https://fxbug.dev/42177702): clang bazel defs should provide licenses.
            "fuchsia_sdk",  # TODO(https://fxbug.dev/42081016): sdk atoms should provide licenses.
        ],
    },
)

def write_licenses_collection_json(ctx, *, root_target_label, gathered_licenses_info, output_file):
    """Serializes collected licenses and unlicensed targets into a JSON file.

    Args:
        ctx: Rule or aspect context used to declare the write action.
        root_target_label: Label of the root target whose licenses were collected.
        gathered_licenses_info: `VisitedTargetInfo` collected for `root_target_label`.
        output_file: Output `File` to write the serialized JSON to.
    """
    licenses = []
    unlicensed_targets = []
    root_target_str = "%s" % root_target_label

    if not gathered_licenses_info.is_ignored:
        for i in gathered_licenses_info.license_infos.to_list():
            licenses.append({
                "package_name": i.package_name,
                "package_url": i.package_url,
                "license_text": to_file_path(i.license_text),
                "copyright_notice": i.copyright_notice,
            })

        for i in gathered_licenses_info.unlicensed_target_infos.to_list():
            unlicensed_target = {
                "label": to_label_str(i.label),
                "build_file_path": i.build_file_path,
                "rule_kind": i.rule_kind,
            }
            if i.unlicensed_resources:
                unlicensed_target.update({
                    "unlicensed_resources": [to_label_str(r) for r in i.unlicensed_resources.to_list()],
                    "rule_attr_names": i.rule_attr_names.split(","),
                })
            unlicensed_targets.append(unlicensed_target)

    # buildifier: disable=attr-licenses
    json_content = {
        "root_target": root_target_str,
        "licenses": licenses,
        "unlicensed_targets": unlicensed_targets,
    }
    ctx.actions.write(output_file, content = json.encode_indent(json_content))
