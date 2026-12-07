# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common board input bundle attributes and implementation."""

load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageInfo")
load("@fuchsia_rules_common//packages:utils.bzl", "get_driver_component_manifests")
load(":providers.bzl", "FuchsiaBoardInputBundleInfo")

INCLUDE_IN = struct(
    ALL = "all",
    ENG = "eng",
    USER_AND_USERDEBUG = "user_and_userdebug",
)

# Attributes required by `board_input_bundle_common_impl()`.
BOARD_INPUT_BUNDLE_COMMON_ATTRS = {
    "base_driver_packages": attr.label_list(
        doc = "Base-driver packages to include in board.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "bootfs_driver_packages": attr.label_list(
        doc = "Bootfs-driver packages to include in board.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "bootfs_or_base_driver_packages": attr.label_list(
        doc = "Driver packages to include in board which are placed in boot or base package set based on product.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "base_packages": attr.label_list(
        doc = "Base packages to include in board.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "bootfs_packages": attr.label_list(
        doc = "Bootfs packages to include in board.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "bootfs_or_base_packages": attr.label_list(
        doc = "Bootfs-or-base packages to include in board.",
        providers = [FuchsiaPackageInfo],
        default = [],
    ),
    "energy_model_config": attr.label(
        doc = "Path to energy model configuration",
        allow_single_file = True,
    ),
    "battery_manager_config": attr.label(
        doc = "Path to battery_manager configuration",
        allow_single_file = True,
    ),
    "cpu_manager_config": attr.label(
        doc = "Path to cpu_manager configuration",
        allow_single_file = True,
    ),
    "power_manager_config": attr.label(
        doc = "Path to power_manager configuration",
        allow_single_file = True,
    ),
    "power_metrics_recorder_config": attr.label(
        doc = "Path to power_metrics_recorder configuration",
        allow_single_file = True,
    ),
    "system_power_mode_config": attr.label(
        doc = "Path to system power mode configuration",
        allow_single_file = True,
    ),
    "thermal_config": attr.label(
        doc = "Path to thermal configuration",
        allow_single_file = True,
    ),
    "thread_roles": attr.label_list(
        doc = "Path to thread role configuration files",
        default = [],
        allow_files = True,
    ),
    "triage_detect_configs": attr.label_list(
        doc = "Paths to triage-detect configuration files for board-specific drivers",
        default = [],
        allow_files = True,
    ),
    "sysmem_format_costs_config": attr.label_list(
        doc = "Path to sysmem format costs files",
        default = [],
        allow_files = True,
    ),
    "tee_realm_url": attr.string(
        doc = "Absolute component URL of the board-provided proprietary TEE realm.",
    ),
    "include_in": attr.string(
        doc = "Which build types to include this BIB",
        default = INCLUDE_IN.ALL,
        values = [INCLUDE_IN.ALL, INCLUDE_IN.ENG, INCLUDE_IN.USER_AND_USERDEBUG],
    ),
    "version": attr.string(
        doc = "Release version string",
        default = "__unset",
    ),
    "version_file": attr.label(
        doc = "Path to a file containing the current release version.",
        allow_single_file = True,
    ),
    "repo": attr.string(
        doc = "Name of the release repository.",
    ),
}

def board_input_bundle_common_impl(ctx, *, assembly_config_binary, repo_name = ""):
    """Common implementation for generating a Board Input Bundle.

    Callers must include `BOARD_INPUT_BUNDLE_COMMON_ATTRS` in their rule `attrs`.

    Args:
        ctx: Rule context.
        assembly_config_binary: Executable File for the `assembly_config` tool.
        repo_name: Default release repository string used when `ctx.attr.repo` is unset.

    Returns:
        List of providers (`DefaultInfo`, `FuchsiaBoardInputBundleInfo`, `OutputGroupInfo`).
    """
    board_input_bundle_dir = ctx.actions.declare_directory(ctx.label.name)
    args = ctx.actions.args()
    args.add_all([
        "generate",
        "board-input-bundle",
        "--name",
        ctx.label.name,
        "--include-in",
        ctx.attr.include_in,
        "--output",
        board_input_bundle_dir.path,
    ])

    driver_entries = []
    creation_inputs = []
    build_id_dirs = []

    for (pkg_set, deps) in [
        ("base", ctx.attr.base_driver_packages),
        ("bootfs", ctx.attr.bootfs_driver_packages),
        ("bootfs_or_base", ctx.attr.bootfs_or_base_driver_packages),
    ]:
        for dep in deps:
            driver_entries.append(
                {
                    "package": dep[FuchsiaPackageInfo].package_manifest.path,
                    "components": get_driver_component_manifests(dep),
                    "set": pkg_set,
                },
            )
            creation_inputs += dep[FuchsiaPackageInfo].files
            build_id_dirs += dep[FuchsiaPackageInfo].build_id_dirs

    driver_list = {"drivers": driver_entries}
    driver_list_file = ctx.actions.declare_file(ctx.label.name + "_driver.list")
    creation_inputs.append(driver_list_file)
    ctx.actions.write(driver_list_file, json.encode_indent(driver_list, indent = "  "))
    args.add("--drivers", driver_list_file)

    # Ensure that exactly one of "version" and "version_file" is set.
    # Note: an empty string "" is acceptable: non-official builds may not
    # have access to a version number. The config generator tool will convert
    # the empty string to "unversioned".
    if ((ctx.attr.version != "__unset") == (ctx.attr.version_file != None)):
        fail("Exactly one of \"version\" or \"version_file\" must be set.")

    if ctx.attr.version != "__unset":
        args.add("--version", ctx.attr.version)
    elif ctx.file.version_file:
        args.add("--version-file", ctx.file.version_file)
        creation_inputs.append(ctx.file.version_file)

    # TODO(https://b.corp.google.com/issues/416239346): Make "repo" field
    # required.
    repo = ctx.attr.repo or repo_name
    if repo:
        args.add("--repo", repo)

    for (arg, file_attr) in [
        ("--battery-manager-config", "battery_manager_config"),
        ("--energy-model-config", "energy_model_config"),
        ("--cpu-manager-config", "cpu_manager_config"),
        ("--power-manager-config", "power_manager_config"),
        ("--power-metrics-recorder-config", "power_metrics_recorder_config"),
        ("--system-power-mode-config", "system_power_mode_config"),
        ("--thermal-config", "thermal_config"),
    ]:
        config_file = getattr(ctx.file, file_attr)
        if config_file:
            creation_inputs.append(config_file)
            args.add(arg, config_file)

    for (arg, files_attr) in [
        ("--thread-roles", "thread_roles"),
        ("--sysmem-format-costs-config", "sysmem_format_costs_config"),
        ("--triage-detect-configs", "triage_detect_configs"),
    ]:
        config_files = getattr(ctx.files, files_attr)
        if config_files:
            for config_file in config_files:
                creation_inputs.append(config_file)
                args.add(arg, config_file)

    if ctx.attr.tee_realm_url:
        args.add("--tee-realm-url", ctx.attr.tee_realm_url)

    for (arg, deps) in [
        ("--base-packages", ctx.attr.base_packages),
        ("--bootfs-packages", ctx.attr.bootfs_packages),
        ("--bootfs-or-base-packages", ctx.attr.bootfs_or_base_packages),
    ]:
        for dep in deps:
            args.add(arg, dep[FuchsiaPackageInfo].package_manifest)
            creation_inputs += dep[FuchsiaPackageInfo].files
            build_id_dirs += dep[FuchsiaPackageInfo].build_id_dirs

    ctx.actions.run(
        executable = assembly_config_binary,
        arguments = [args],
        inputs = creation_inputs,
        outputs = [board_input_bundle_dir],
        progress_message = "Creating board input bundle for %s" % ctx.label.name,
        mnemonic = "CreateBIB",
        **LOCAL_ONLY_ACTION_KWARGS
    )

    return [
        DefaultInfo(
            files = depset([board_input_bundle_dir]),
        ),
        FuchsiaBoardInputBundleInfo(
            directory = board_input_bundle_dir.path,
            build_id_dirs = build_id_dirs,
        ),
        OutputGroupInfo(
            build_id_dirs = depset(transitive = build_id_dirs),
        ),
    ]
