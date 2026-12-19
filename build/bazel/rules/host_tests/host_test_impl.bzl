# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Private rule implementation and provider for host tests.

Do not load `host_test` from this file directly; use the `host_test` macro in
`host_test.bzl` instead, which defaults `target_compatible_with` to
`HOST_OS_CONSTRAINTS`.
"""

load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "TransitionedBinaryInfo",
)
load(
    "@rules_cc//cc/common:debug_package_info.bzl",
    "DebugPackageInfo",
)
load("@rules_rust//rust:rust_common.bzl", "CrateInfo", "TestCrateInfo")
load(
    "//build/bazel/rules:current_platform_info.bzl",
    "CURRENT_PLATFORM_INFO_ATTRS",
    "get_current_platform_info",
)
load(
    "//build/bazel/rules/host_tests:host_test_data.bzl",
    "CollectedFuchsiaHostTestDataInfo",
    "collect_fuchsia_host_test_data_aspect",
)
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")
load(
    "//build/bazel/rules/python:py_toolchain.bzl",
    "PY_TOOLCHAIN_ATTRS",
    "generate_python_build_action",
)
load(
    "//build/bazel/rules/testing:fx_test_environment.bzl",
    "FxTestEnvironmentInfo",
)

visibility([
    "//build/bazel/rules/host_tests",
    # Checks FuchsiaHostTestInfo.
    "//build/bazel/rules/host_tests/tests/environments",
])

FuchsiaHostTestInfo = provider(
    doc = "Provider for Bazel host tests visible to Fuchsia test runners (`fx test` and `botanist`).",
    fields = {
        "test_label": "The canonical Bazel label of the host_test() target. Used by `fx test` " +
                      "to rebuild the test on demand.",
        "test_launcher": "A File value for the test launcher script.",
        "test_runtime_dir": "A string path the test runtime directory.",
        "test_runtime_deps_json": "A File value for the runtime_deps.json file for the test.",
        "unstripped_binary": "A File value for the unstripped binary (or None).",
        "os": "The OS of the test, using Fuchsia conventions",
        "cpu": "The CPU of the test, using Fuchsia conventions.",
        "list_cases_argument": "Optional command line argument to list test cases.",
        "timeout_secs": "Optional test timeout in seconds for Fuchsia test runners (0 means use runner default).",
        "skipped_test_exit_code": "Optional non-zero exit code indicating the test was skipped (0 disables exit-code-based skip detection).",
        # The fields below are written to tests.json, like the GN test_spec()
        # fields of the same names.
        "environments": "A list of environment dicts, in the form tests.json expects, " +
                        "describing the devices the test runs against, or an empty list " +
                        "for a host-only test.",
        "expects_ssh": "Whether the test expects to reach the device over SSH, i.e. " +
                       "whether any of its `environments` has a `device_type`.",
        "product_bundle": "The name of the product bundle the test runs against, or an " +
                          "empty string for the build's default product bundle.",
    },
)

def _collect_environments(ctx):
    environments = []
    seen = {}
    for target in ctx.attr.environments:
        env = target[FxTestEnvironmentInfo].environment

        # Like fx_test(), dedupe identical environments.
        key = json.encode(env)
        if key not in seen:
            seen[key] = True
            environments.append(env)
    return environments

def _host_test_impl(ctx):
    # This generates three outputs:
    #
    #  - a `foo` launcher shell script, which changes the current directory to `foo.runtime_dir`
    #    then invokes the entry point (foo.runtime_dir/<binary>) with the test arguments.
    #
    #  - a `foo.runtime_dir` directory that contains symlinks to the binary entry point and
    #    its runfiles. However, the runfiles manifest in it has been adjusted to contain
    #    target paths that are relative to `foo.runtime_dir`.
    #
    #  - a `foo.runtime_deps.json` file that contains the runtime dependencies of the test,
    #    where all paths are relative to the Ninja build directory. This will be used by the
    #    tests.json entry for this test.

    launcher = ctx.actions.declare_file(ctx.attr.name)
    runtime_dir = ctx.actions.declare_directory(ctx.attr.name + ".runtime_dir")
    test_runtime_deps_json = ctx.actions.declare_file(ctx.attr.name + ".runtime_deps.json")

    outputs = [launcher, runtime_dir, test_runtime_deps_json]

    binary_info = ctx.attr.binary[DefaultInfo]
    binary_runfiles_manifest = binary_info.files_to_run.runfiles_manifest
    binary_repo_mapping_manifest = binary_info.files_to_run.repo_mapping_manifest

    # Get the FuchsiaHostTestDataInfo from the aspect on the binary and the data dependencies,
    # and write them to a single file. This will be processed to add new runtime dependencies
    # that do not appear in the test's runfiles manifest, as they should be accessed directly
    # by the test binaries, with paths relative to the test runtime directory.
    #
    # Collect the source files to add them to this target's runfiles though, to allow
    # running it with `bazel run` and `bazel test` properly.
    host_test_data_manifest = ctx.actions.declare_file(ctx.attr.name + ".host_test_data_manifest.json")

    # host_test_data_info is a list of FuchsiaHostTestDataInfo providers from the binary
    # and the test's data dependencies.
    host_test_data_infos = depset(transitive = [
        target[CollectedFuchsiaHostTestDataInfo].infos
        for target in [ctx.attr.binary] + ctx.attr.data
        if CollectedFuchsiaHostTestDataInfo in target
    ]).to_list()

    host_test_data_sources = set()
    for info in host_test_data_infos:
        host_test_data_sources.update(info.files.values())
    host_test_data_runtime_files = sorted(host_test_data_sources)

    ctx.actions.write(
        output = host_test_data_manifest,
        content = json.encode([
            {
                "label": str(info.label),
                "files": {
                    dest_path: source.path
                    for dest_path, source in info.files.items()
                },
            }
            for info in host_test_data_infos
        ]),
        #mnemonic = "FuchsiaHostTestDataManifest",
    )

    host_test_wrapper_template = ctx.file.host_test_wrapper_template

    runfiles = ctx.runfiles(
        files = ctx.files.data,
    ).merge_all(
        [binary_info.default_runfiles] +
        [target[DefaultInfo].default_runfiles for target in ctx.attr.data],
    )

    # The wrapper generator symlinks every runfile (including those of `data`
    # targets, not just the binary) into the runtime directory, so they must
    # all be inputs. Otherwise this action, which runs locally without a
    # sandbox, can race with the actions producing them and leave dangling
    # symlinks in the runtime directory tree artifact.
    inputs = (
        binary_info.files.to_list() +
        runfiles.files.to_list() +
        ctx.files._python_modules +
        host_test_data_runtime_files
    ) + [
        binary_runfiles_manifest,
        binary_repo_mapping_manifest,
        host_test_data_manifest,
        host_test_wrapper_template,
    ] + ctx.files.host_test_wrapper_generator_deps

    entry_point = binary_info.files_to_run.executable

    # `args` is always added implicitly by Bazel for any rule whose name ends with `_test`.
    # However, because these values are treated specially (i.e. they are not stored in providers)
    # do not use them here, in favor of `test_args`.
    if ctx.attr.args:
        fail("Do not use `args` for this rule. Use `test_args` instead.")

    test_args = []
    for arg in ctx.attr.test_args:
        loc_expanded = ctx.expand_location(arg, ctx.attr.data)
        test_args.append(ctx.expand_make_variables(
            "args",
            loc_expanded,
            {},
        ))

    # Ensure $(location <label>) expressions are expanded for the generator arguments.
    generator_args = [
        ctx.expand_location(arg, ctx.attr.host_test_wrapper_generator_deps)
        for arg in ctx.attr.host_test_wrapper_generator_args
    ]

    test_label = Label(ctx.attr.test_label) if ctx.attr.test_label else ctx.label

    generate_python_build_action(
        ctx = ctx,
        py_script = ctx.file._generate_host_test_wrapper,
        arguments = [
            "--entry-point={}".format(entry_point.path),
            "--entry-runfiles-manifest={}".format(binary_runfiles_manifest.path),
            "--test-label={}".format(test_label),
            "--output-launcher={}".format(launcher.path),
            "--output-runtime-dir={}".format(runtime_dir.path),
            "--output-test-runtime-deps-json={}".format(test_runtime_deps_json.path),
            "--bazel-execroot={}".format(ctx.label.workspace_root),
            "--host-test-data-manifest={}".format(host_test_data_manifest.path),
            "--host-test-wrapper-template={}".format(host_test_wrapper_template.path),
        ] + [
            "--data-runfile={}".format(f.path)
            for f in runfiles.files.to_list()
        ] + [
            "--test-arg={}".format(arg)
            for arg in test_args
        ] + generator_args,
        outputs = outputs,
        inputs = inputs,
        # Don't run in a sandbox to ensure the current path is the execroot. This is required
        # to compute the path to the Ninja build directory inside the script.
        execution_requirements = {
            "local": "1",
            "no-sandbox": "1",
        },
    )

    runfiles = ctx.runfiles(
        files = [launcher, runtime_dir] + host_test_data_runtime_files,
    ).merge(runfiles)

    current_platform = get_current_platform_info(ctx)

    unstripped_target = ctx.attr.unstripped_binary or ctx.attr.binary
    if TransitionedBinaryInfo in unstripped_target:
        inner_unstripped = unstripped_target[TransitionedBinaryInfo].binary
    else:
        inner_unstripped = unstripped_target

    unstripped_file = None
    if DebugPackageInfo in inner_unstripped:
        unstripped_file = inner_unstripped[DebugPackageInfo].unstripped_file
    elif CrateInfo in inner_unstripped:
        unstripped_file = inner_unstripped[CrateInfo].output
    elif TestCrateInfo in inner_unstripped:
        unstripped_file = inner_unstripped[TestCrateInfo].crate.output
    elif ctx.attr.unstripped_binary:
        unstripped_file = inner_unstripped[DefaultInfo].files.to_list()[0]

    default_outputs = outputs + ([unstripped_file] if unstripped_file else [])

    if ctx.attr.timeout_secs < 0:
        fail("timeout_secs must be non-negative, got: {}".format(ctx.attr.timeout_secs))

    if ctx.attr.timeout_secs > 0:
        allowlist = ctx.attr._per_test_timeout_allowlist[PackageSpecificationInfo]
        if not allowlist.contains(ctx.label):
            fail(
                (
                    "Target {} sets timeout_secs = {}, but its package is not in " +
                    "//build/testing/timeouts:per_test_timeout_allowlist. " +
                    "Per-test timeout overrides require infrastructure owner approval; " +
                    "see //build/testing/timeouts/BUILD.gn for details."
                ).format(
                    ctx.label,
                    ctx.attr.timeout_secs,
                ),
            )

    if ctx.attr.skipped_test_exit_code < 0:
        fail("skipped_test_exit_code must be non-negative, got: {}".format(ctx.attr.skipped_test_exit_code))

    environments = _collect_environments(ctx)

    # Like `fx test`, only environments with a `device_type` run against a
    # device. Others, e.g. with only `tags` or a `service_account`, are custom
    # environments for host-only tests.
    runs_against_device = any([
        "device_type" in env.get("dimensions", {})
        for env in environments
    ])
    if ctx.attr.require_environments and not runs_against_device:
        fail("`environments` must include a device environment (with a " +
             "`device_type`), since this test runs against a device.")
    if runs_against_device and E2E_TAG not in ctx.attr.tags:
        fail("Host tests with device environments must include the " +
             "`{}` tag (or use `python_mobly_test()`).".format(E2E_TAG))
    if ctx.attr.product_bundle and not runs_against_device:
        fail("`product_bundle` requires a device environment (with a " +
             "`device_type`), since only tests that run against a device use a " +
             "product bundle.")

    return [
        DefaultInfo(
            files = depset(default_outputs),
            runfiles = runfiles,
            executable = launcher,
        ),
        FuchsiaHostTestInfo(
            test_label = test_label,
            test_launcher = launcher,
            test_runtime_dir = runtime_dir.path,
            test_runtime_deps_json = test_runtime_deps_json,
            unstripped_binary = unstripped_file,
            os = current_platform.os,
            cpu = current_platform.cpu,
            list_cases_argument = ctx.attr.list_cases_argument,
            timeout_secs = ctx.attr.timeout_secs,
            skipped_test_exit_code = ctx.attr.skipped_test_exit_code,
            environments = environments,
            # Host tests that run against a device always reach it over SSH,
            # like GN host tests with device environments.
            expects_ssh = runs_against_device,
            product_bundle = ctx.attr.product_bundle,
        ),
    ]

# LINT.IfChange(host_test_rule_kind)
host_test = rule(
    # LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:test_rule_kinds)
    implementation = _host_test_impl,
    doc = """Create a Bazel host test for Fuchsia.

    Do not use this rule directly; use the `host_test` macro in `host_test.bzl`
    instead, which defaults `target_compatible_with` to `HOST_OS_CONSTRAINTS`.
    This rule keeps the name `host_test` so its Bazel rule class remains
    `"host_test"` for `bazel query` (`kind("^host_test rule$", ...)`).

    Regular Bazel test targets are designed to be run from the Bazel execroot only, while the
    Fuchsia test runners invoke the tests from the Ninja build directory, or its equivalent on
    infra test bots. Another issue is that Bazel test attributes (passed through the `args`
    attribute of test rules like `cc_test()` or `py_test()`) are not stored in the generated
    test artifacts. Instead `bazel run` or `bazel test` extract them from the build definition
    before invoking the corresponding test entry point. And regretably there is no way to
    properly query for these arguments (these are never stored in providers).

    This rule solves both problems by ensuring that it produces a test artifact that can be
    invoked from any location, and which hard-codes the test arguments passed in the build
    definition. It also generates an auxiliary file required by the Fuchsia test runners to
    locate the test's runtime dependencies.

    The resulting target *is* also a Bazel test that can be invoked locally using
    `fx bazel test --config=host <label>`.

    Runtime dependencies are specified with the 'data' attribute. As a convenience, any
    data dependencies declared through `host_test_data_xxx()` targets will appear at a fixed
    path in the test's runtime directory. This lets the test binary to access them easily.

    Otherwise, test binaries can still rely on runfiles to access their runtime dependencies,
    but this requires linking a third-party runfiles library, and using hard-coded rlocation
    paths.

    Both ways to declare and access runtime dependencies are supported both with
    `bazel test` and with Fuchsia test runners.
    """,
    test = True,
    executable = True,
    attrs = {
        "binary": attr.label(
            doc = "The test binary to wrap. This can be any executable target, including a Bazel " +
                  "test target, as long as it doesn't have its own `args` attribute values.",
            mandatory = True,
            aspects = [collect_fuchsia_host_test_data_aspect],
        ),
        "unstripped_binary": attr.label(
            doc = "Optional label to the unstripped test binary (if different from binary).",
            allow_single_file = True,
        ),
        "test_label": attr.string(
            doc = "The test label as it will appear in tests.json. This defaults to the current " +
                  "target's label, and should only be overriden for specific edge cases, for " +
                  "example if foo_test is an alias() target that uses select() to choose a " +
                  "different test target based on the current build configuration. The aliased " +
                  "targets should set test_label to 'foo_test' for readability and to avoid " +
                  "breaking existing workflows. " +
                  "IMPORTANT: This attribute must be a string to avoid dependency cycles. It " +
                  "will always be expanded as a full label by the rule though.",
        ),
        "test_args": attr.string_list(
            doc = "Arguments to pass to the test binary. Do *not* use `args` for this purpose.",
            default = [],
        ),
        "data": attr.label_list(
            doc = "Data files to include at runtime. Collected from runfiles and " +
                  "host_test_data_xxx() target definitions reachable from this label list.",
            default = [],
            allow_files = True,
            aspects = [collect_fuchsia_host_test_data_aspect],
        ),
        "list_cases_argument": attr.string(
            doc = "Optional command argument to list test cases. Only used by host_py_test()",
            default = "",
        ),
        "timeout_secs": attr.int(
            doc = """Optional test timeout in seconds for Fuchsia test runners (`fx test` and `botanist`).
            When 0 (the default), `timeout_secs` is omitted from `tests.json` and the runner's
            default timeout applies. Setting a positive value requires the target's package to be
            listed in `//build/testing/timeouts:per_test_timeout_allowlist`.
            """,
            default = 0,
        ),
        "skipped_test_exit_code": attr.int(
            doc = """Optional non-zero exit code indicating that this host test was skipped (for example,
            77 per Autotools/Meson convention). When 0 (the default), exit-code-based skip
            detection is disabled and `skipped_test_exit_code` is omitted from `tests.json`.
            Note that `fx bazel test` treats any non-zero exit code as a failure; `fx test` and
            `testrunner` map a matching non-timeout exit code to skipped.
            """,
            default = 0,
        ),
        "_per_test_timeout_allowlist": attr.label(
            default = "//build/testing/timeouts:per_test_timeout_allowlist",
            providers = [PackageSpecificationInfo],
        ),
        "environments": attr.label_list(
            doc = "The `fx_test_environment()` targets where the test runs, like GN's " +
                  "`environments`. End-to-end tests that drive a Fuchsia device from the " +
                  "host list device environments, with a `device_type` (e.g. " +
                  "//build/testing/environments:emu_env). Host-only tests can leave it " +
                  "empty, or list custom host environments without a `device_type`.",
            default = [],
            providers = [FxTestEnvironmentInfo],
        ),
        "require_environments": attr.bool(
            doc = "Whether to fail if `environments` has no device environment (with a " +
                  "`device_type`), e.g. from a `select()`, for tests that always run " +
                  "against a device, like python_mobly_test().",
            default = False,
        ),
        "product_bundle": attr.string(
            doc = "The name of the product bundle that the test runs against, like GN's " +
                  "`product_bundle`. Defaults to the build's default product bundle. " +
                  "Requires a device environment.",
            default = "",
        ),
        "_generate_host_test_wrapper": attr.label(
            doc = "Internal script used to generate the final test wrapper script.",
            default = "//build/bazel/scripts:generate_host_test_wrapper.py",
            allow_single_file = True,
        ),
        "host_test_wrapper_template": attr.label(
            doc = "Template file for the generated test wrapper script.",
            default = "//build/bazel:templates/template.host_test_wrapper.sh",
            allow_single_file = True,
        ),
        "host_test_wrapper_generator_args": attr.string_list(
            doc = "Extra arguments to pass to the test wrapper generator script. " +
                  "This can include $(location <label>) expressions, if these are labels " +
                  "listed in host_test_wrapper_generator_deps.",
            default = [],
        ),
        "host_test_wrapper_generator_deps": attr.label_list(
            doc = "Dependencies of the test wrapper generator invocation.",
            default = [],
        ),
        "_python_modules": attr.label_list(
            doc = "Python modules imported by _host_test_wrapper.",
            allow_files = True,
            default = [
                "//build/bazel/scripts:build_utils.py",
                "//build/bazel/scripts:runfiles_utils.py",
            ],
        ),
    } | PY_TOOLCHAIN_ATTRS | CURRENT_PLATFORM_INFO_ATTRS,
)
