# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule and provider for Fuchsia device tests."""

load(
    "@fuchsia_rules_common//:local_actions.bzl",
    "LOCAL_ONLY_ACTION_KWARGS",
)
load("@fuchsia_rules_common//:utils.bzl", "stub_executable")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageInfo",
)
load(
    "//build/bazel/debug_symbols:aspects.bzl",
    "DebugSymbolManifestInfo",
    "collect_debug_symbols_manifest_aspect",
)
load(
    "//build/bazel/rules:current_platform_info.bzl",
    "CURRENT_PLATFORM_INFO_ATTRS",
    "get_current_platform_info",
)
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "resolve_test_type_realm",
)
load(":fx_test_environment.bzl", "FxTestEnvironmentInfo")

# The repository that test packages are published to. This matches the default
# used by the GN `fuchsia_test_package()` template.
_PACKAGE_REPOSITORY = "fuchsia.com"

_FUCHSIA_TEST_INFO_FIELDS = {
    "test_label": "The canonical Bazel label of the fx_test() or fx_bootfs_test() target. Used as " +
                  "the test's label in tests.json (and by `fx test` to rebuild fx_test() targets on demand).",
    "os": "The OS of the test, using Fuchsia conventions (always `fuchsia`).",
    "cpu": "The CPU of the test, using Fuchsia conventions.",
    "environments": "A list of environment dicts describing the target environments " +
                    "in which the test should run, or an empty list to use the build's " +
                    "default environments.",
    "build_only": "True if the test should only be built, not run.",
    "unstripped_binaries": "A depset of File values for the unstripped ELF binaries of the test.",
    # Exactly one of the fields below is set, depending on the type of test.
    "packaged_test": """For `fx_test()` targets, a struct with the following fields, otherwise None:

        package_name: The name of the Fuchsia package.
        package_manifest: A File value for the package manifest. Its blob source
            paths are relative to the manifest itself, so it can be published
            from any working directory.
        package_deps: A list of File values for runtime dependency package
            manifests. Their blob source paths may be relative to the manifest
            or to the Bazel execroot; `bazel_test_packages.py` rewrites them
            on export.
        test_components: A list of structs describing each test component in
            the package, with `component_name`, `package_url`, and `realm`
            fields. `realm` is the non-hermetic test realm moniker to run the
            component in, or None if the test is hermetic.
        create_no_exception_channel: True if the test runner should not create
            an exception channel on the test's job.
        max_log_severity: The maximum log severity allowed before the test fails.
        min_log_severity: The minimum severity of logs for the test's components
            to emit, or an empty string to use the components' defaults.
        parallel: The maximum number of test cases to run concurrently, or 0 to
            use the runner's default.
        package_resolution_timeout_secs: The timeout in seconds to resolve the
            test package, or 0 to use the runner's default.
    """,
    "bootfs_test": """For `fx_bootfs_test()` targets, a struct with the following fields, otherwise None:

        test_path: The path of the test binary on the device, e.g. `/boot/test/<name>`.
    """,
}

_TEST_TYPE_FIELDS = ("packaged_test", "bootfs_test")

def _fuchsia_test_info_init(**kwargs):
    # FuchsiaTestInfo.cquery reads every common field, and reading an unset
    # provider field makes cquery skip the target while still exiting 0, so
    # require all fields up front to fail analysis instead.
    missing = [
        field
        for field in _FUCHSIA_TEST_INFO_FIELDS
        if field not in kwargs and field not in _TEST_TYPE_FIELDS
    ]
    if missing:
        fail("FuchsiaTestInfo is missing required fields: {}".format(", ".join(missing)))
    test_types = [field for field in _TEST_TYPE_FIELDS if kwargs.get(field) != None]
    if len(test_types) != 1:
        fail("FuchsiaTestInfo requires exactly one of {} to be set, got: {}".format(
            ", ".join(_TEST_TYPE_FIELDS),
            ", ".join(test_types) or "none",
        ))
    return {field: kwargs.get(field) for field in _TEST_TYPE_FIELDS} | kwargs

FuchsiaTestInfo, _new_fuchsia_test_info = provider(
    doc = "Provider for Bazel device tests listed in tests.json for the Fuchsia test runners.",
    fields = _FUCHSIA_TEST_INFO_FIELDS,
    init = _fuchsia_test_info_init,
)

# `attr.label_list` can't tell an omitted `environments` apart from
# `environments = []`, so the default is this placeholder instead. That way an
# explicit `[]` (e.g. from a `select()`) fails rather than silently running the
# test in the default environments. The placeholder doesn't provide
# FxTestEnvironmentInfo, which is why `environments` checks providers here
# rather than with `providers = [...]`.
_DEFAULT_ENVIRONMENTS = Label("//build/bazel/rules/testing:default_environments")

# The attributes read by `collect_test_environments()`, shared by the device
# test rules.
TEST_ENVIRONMENT_ATTRS = {
    "environments": attr.label_list(
        doc = "The infra test environments that the test should run in, " +
              "such as `//build/testing/environments:emu_env` or an " +
              "`fx_test_environment()` target. If omitted, the test runs " +
              "in the build's default test environments, exactly like GN " +
              "tests that don't set `environments`.",
        default = [_DEFAULT_ENVIRONMENTS],
    ),
    "build_only": attr.bool(
        doc = "True if the test should only be built, not run. Environments must not be specified if this is true.",
        default = False,
    ),
}

def collect_test_environments(ctx):
    """Collects and deduplicates `FxTestEnvironmentInfo` dicts from `ctx.attr.environments`.

    Args:
        ctx: Rule context with the attributes of `TEST_ENVIRONMENT_ATTRS`.

    Returns:
        A list of resolved environment dicts, or an empty list to use default environments.
    """
    if [t.label for t in ctx.attr.environments] == [_DEFAULT_ENVIRONMENTS]:
        return []
    if ctx.attr.build_only:
        fail("build_only tests should not specify environments")

    # GN's test_spec() rejects empty environments too.
    if not ctx.attr.environments:
        fail("`environments` is empty. Use `build_only = True` if the test " +
             "shouldn't run in this configuration, or omit `environments` to " +
             "use the default environments.")

    environments = []
    seen = {}
    for target in ctx.attr.environments:
        if FxTestEnvironmentInfo not in target:
            fail("`environments` entry {} is not an `fx_test_environment()`.".format(
                target.label,
            ))
        env = target[FxTestEnvironmentInfo].environment

        # build_tests_json.py dedupes too, but deduping here keeps
        # FuchsiaTestInfo readable when e.g. both `:emu_env` and `:aemu_env`
        # are listed.
        key = json.encode(env)
        if key not in seen:
            seen[key] = True
            environments.append(env)
    return environments

def _fx_test_impl(ctx):
    # Test rules default to `testonly = True`, so this only rejects an explicit
    # `testonly = False`, which would let non-test targets depend on this one.
    if not ctx.attr.testonly:
        fail("`fx_test()` targets are always testonly.")

    # Requiring the package to be in the same `BUILD.bazel` file lets the
    # `bazel_fx_test_unique_package` shac check see every `fx_test()` that
    # wraps it.
    package_label = ctx.attr.package.label
    if (package_label.repo_name, package_label.package) != (
        ctx.label.repo_name,
        ctx.label.package,
    ):
        fail(
            "`package` ({}) must be defined in the same BUILD.bazel file as ".format(
                package_label,
            ) + "the `fx_test()`, since each `fx_package()` can only be " +
            "wrapped by one `fx_test()`.",
        )

    if ctx.attr.parallel < 0:
        fail("`parallel` must be non-negative, got {}.".format(ctx.attr.parallel))

    if ctx.attr.package_resolution_timeout_secs < 0:
        fail("`package_resolution_timeout_secs` must be non-negative, got {}.".format(
            ctx.attr.package_resolution_timeout_secs,
        ))

    package_info = ctx.attr.package[FuchsiaPackageInfo]
    current_platform = get_current_platform_info(ctx)

    test_components = [
        component
        for component in package_info.packaged_components
        if component.component_info.is_test
    ]
    if not test_components:
        fail(
            "`fx_test()` requires `package` ({}) to have at least one ".format(
                ctx.attr.package.label,
            ) + "`test_components` entry.",
        )

    package_realm = resolve_test_type_realm(ctx.attr.test_type)
    test_component_entries = []
    for component in test_components:
        component_realm = getattr(component.component_info, "test_realm", None)
        if component_realm and package_realm and component_realm != package_realm:
            fail(
                "Conflicting `test_type` on `fx_test()` ({}) and `fx_test_component()` ({}) for component '{}'.".format(
                    package_realm,
                    component_realm,
                    component.component_info.name,
                ),
            )
        test_component_entries.append(
            struct(
                component_name = component.component_info.name,
                package_url = "fuchsia-pkg://{}/{}#{}".format(
                    _PACKAGE_REPOSITORY,
                    package_info.package_name,
                    component.dest,
                ),
                realm = component_realm or package_realm,
            ),
        )

    # The package manifest generated by `package-tool` refers to blobs with
    # paths relative to the Bazel execroot. Rebase them to be relative to the
    # manifest itself so that the manifest can be consumed from the Ninja build
    # directory, or from an infra test bot.
    #
    # TODO(https://fxbug.dev/564574581): This does not rebase the blob paths
    # within a subpackage's own manifest, so a test package with subpackages
    # can still only be published from the execroot.
    package_manifest = ctx.actions.declare_file(ctx.label.name + ".package_manifest.json")
    ctx.actions.run(
        outputs = [package_manifest],
        inputs = package_info.files,
        executable = ctx.executable._rebase_package_manifest,
        arguments = [
            "--package-manifest",
            package_info.package_manifest.path,
            "--updated-package-manifest",
            package_manifest.path,
        ],
        mnemonic = "RebaseTestPackageManifest",
        progress_message = "Rebasing package manifest for %{label}",
        **LOCAL_ONLY_ACTION_KWARGS
    )

    dep_manifests = []
    dep_files = []
    seen_dep_labels = {package_label: True}
    for dep in ctx.attr.package_deps:
        if dep.label in seen_dep_labels:
            continue
        seen_dep_labels[dep.label] = True
        dep_info = dep[FuchsiaPackageInfo]
        dep_manifests.append(dep_info.package_manifest)
        dep_files.extend(dep_info.files)

    unstripped_binaries = ctx.attr.package[DebugSymbolManifestInfo].unstripped_binaries

    return [
        # Include `unstripped_binaries` in `DefaultInfo.files` so that building
        # an `fx_test()` target on demand (e.g. `fx build --fuchsia_platform`
        # during `fx test` or `fx coverage`) downloads the unstripped ELF
        # binaries under `--remote_download_outputs=toplevel` without running
        # `GenerateDebugSymbols`.
        DefaultInfo(
            files = depset(
                direct = [package_manifest] + dep_manifests + package_info.files + dep_files,
                transitive = [unstripped_binaries],
            ),
            executable = stub_executable(ctx),
        ),
        FuchsiaTestInfo(
            test_label = ctx.label,
            os = current_platform.os,
            cpu = current_platform.cpu,
            environments = collect_test_environments(ctx),
            build_only = ctx.attr.build_only,
            unstripped_binaries = unstripped_binaries,
            packaged_test = struct(
                package_name = package_info.package_name,
                package_manifest = package_manifest,
                package_deps = dep_manifests,
                test_components = test_component_entries,
                create_no_exception_channel = ctx.attr.create_no_exception_channel,
                max_log_severity = ctx.attr.max_log_severity,
                min_log_severity = ctx.attr.min_log_severity,
                parallel = ctx.attr.parallel,
                package_resolution_timeout_secs = ctx.attr.package_resolution_timeout_secs,
            ),
        ),
        # Found by //build/bazel/debug_symbols:aspects.bzl so that
        # //build/bazel/target_tests can export the symbols to the GN build.
        ctx.attr.package[FuchsiaDebugSymbolInfo],
    ]

# LINT.IfChange(fx_test_rule_kind)
fx_test = rule(
    # LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:test_rule_kinds)
    doc = """Exposes the test components of a Fuchsia package to the Fuchsia test runners (`fx test` and infra).

    Every component in the `package`'s `test_components` becomes a separate
    test, which is run on a Fuchsia device or emulator as
    `fuchsia-pkg://fuchsia.com/<package_name>#meta/<component_name>.cm`.
    Since tests are named after that URL, each package can only be wrapped by
    one `fx_test()`.

    `fx test` can run an unexported `fx_test()` target if passed its Bazel
    label (use `@//...` if a GN target with the same label is already in
    `tests.json`) or a matching target pattern, but to run it by name or on
    infra builders the target must also be listed in a GN `bazel_test_suite()`
    target reachable from the build graph. See
    //docs/development/build/bazel_concepts/tests.md.

    This is a test rule so that these targets can be grouped with
    `test_suite()` and found with the `tests()` query function, exactly like
    `host_test()` targets. Its executable is a stub that always fails, because
    Fuchsia device tests cannot be run with `bazel test`; they must be run
    with `fx test` or by infra.

    Example usage:
    ```bazel
    fx_package(
        name = "pkg_tests_package",
        package_name = "pkg_tests",
        test_components = [":pkg_test_component"],
        ...
    )

    fx_test(
        name = "pkg_tests",
        package = ":pkg_tests_package",
        environments = [
            "//build/testing/environments:aemu_env",
            "//build/testing/environments:nuc11_env",
        ],
    )
    ```
    """,
    implementation = _fx_test_impl,
    test = True,
    attrs = {
        "package": attr.label(
            doc = "The `fx_package()` target containing the test components, " +
                  "defined in the same BUILD.bazel file.",
            providers = [
                FuchsiaPackageInfo,
                FuchsiaDebugSymbolInfo,
            ],
            aspects = [collect_debug_symbols_manifest_aspect],
            mandatory = True,
        ),
        "package_deps": attr.label_list(
            doc = "Runtime dependency packages to export and publish alongside this test package. " +
                  "Their manifests are passed through unmodified; `bazel_test_packages.py` rewrites " +
                  "blob paths on export. Duplicates and `package` itself are ignored.",
            providers = [FuchsiaPackageInfo],
        ),
        "create_no_exception_channel": attr.bool(
            doc = "True if the test runner should not create an exception channel on the test's job. Defaults to False.",
            default = False,
        ),
        "max_log_severity": attr.string(
            doc = "The maximum log severity allowed before the test fails. Defaults to `WARN`.",
            default = "WARN",
            values = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"],
        ),
        "min_log_severity": attr.string(
            doc = "The minimum severity of logs for the test's components to " +
                  "emit, overriding the components' defaults (usually `INFO`). " +
                  "Messages below this severity aren't printed. If omitted, " +
                  "the components' defaults are used.",
            values = ["", "TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"],
        ),
        "parallel": attr.int(
            doc = "The maximum number of test cases to run concurrently, or 0 to use the runner's default.",
            default = 0,
        ),
        "package_resolution_timeout_secs": attr.int(
            doc = "The timeout in seconds to resolve the test package, or 0 to use the runner's default.",
            default = 0,
        ),
        "test_type": attr.string(
            doc = "The non-hermetic test realm type to run the test components " +
                  "in (e.g. `starnix` or `system`). Can also be specified per " +
                  "component on `fx_test_component()`. Must be a key of " +
                  "`_TYPE_MONIKER_MAP` in //build/bazel/rules/components/fx_component.bzl. " +
                  "If omitted, tests run in the default hermetic test realm " +
                  "unless overridden on `fx_test_component()`. See " +
                  "https://fuchsia.dev/fuchsia-src/development/testing/components/test_runner_framework#non-hermetic_tests " +
                  "for valid types.",
        ),
        "_rebase_package_manifest": attr.label(
            default = "@fuchsia_rules_common//packages:rebase_package_manifest",
            executable = True,
            cfg = "exec",
        ),
    } | TEST_ENVIRONMENT_ATTRS | CURRENT_PLATFORM_INFO_ATTRS,
)
