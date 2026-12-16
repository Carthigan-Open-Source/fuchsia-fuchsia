# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A macro for defining a Rust proc-macro with optional unit tests."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "resolve_exclude_toolchain_tags",
)
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "BUILD_FLAGS_RUST_MACRO_ATTRS",
    "wrap_rust_macro_args_with_build_flags",
)
load("@rules_rust//rust:defs.bzl", "rust_proc_macro")
load(
    "//build/bazel/rules/rust:common.bzl",
    "with_fuchsia_rust_link_exec_properties",
    "with_fuchsia_rust_tags",
    "with_fuchsia_rustc_flags",
    "wrap_fuchsia_rust_executable_build_flags",
)
load("//build/bazel/rules/rust:generate_unit_tests.bzl", "generate_unit_tests")
load(
    "//build/bazel/rules/rust:transition.bzl",
    "add_manual_tag",
    "wrap_rust_target_with_transition",
)

def _rustc_proc_macro_impl(
        name,
        with_host_unit_tests,
        with_unit_tests,
        test_deps,
        lint_config,
        disable_clippy,
        rustc_flags,
        build_flags,
        disable_build_flags,
        visibility,
        **kwargs):
    if lint_config == None:
        lint_config = (
            "//build/config/rust/lints:clippy_warn_default" if kwargs.get("testonly") else "//build/config/rust/lints:clippy_warn_production"
        )
        test_lint_config = "//build/config/rust/lints:clippy_warn_default"
    else:
        test_lint_config = lint_config

    kwargs["tags"] = with_fuchsia_rust_tags(kwargs.get("tags"), disable_clippy)
    kwargs["rustc_flags"] = with_fuchsia_rustc_flags(rustc_flags)

    proc_macro_exclude_tags = resolve_exclude_toolchain_tags(
        exclude_toolchain_tags = ["lto"],
        disable_instrumentation = True,
    )
    has_crate_build_flags = bool(build_flags or disable_build_flags)

    # Match GN's rust_proc_macro() template (BUILDCONFIG.gn): always compile
    # proc-macros in the uninstrumented, non-LTO base toolchain so prebuilt
    # rustc can dlopen them safely without sanitizer or LTO ABI mismatches.
    # See //build/config/lto/README.md ("Disabling LTO for Host, Proc-Macro,
    # and Exec Targets").
    inner_name = name + ".actual"
    outer_tags = kwargs.get("tags")
    proc_macro_raw_kwargs = dict(kwargs)
    proc_macro_raw_kwargs["crate_name"] = proc_macro_raw_kwargs.get("crate_name") or name.replace("-", "_")
    proc_macro_raw_kwargs["tags"] = add_manual_tag(outer_tags)

    proc_macro_kwargs = wrap_rust_macro_args_with_build_flags(
        kwargs = proc_macro_raw_kwargs,
        name = inner_name,
        rust_rule_name = "rust_proc_macro",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "rust_proc_macro",
    )

    # Preserve `CARGO_PKG_NAME` as the public target `name` rather than
    # `<name>.actual`, while still allowing callers to override it.
    existing_rustc_env = proc_macro_kwargs.get("rustc_env")
    proc_macro_kwargs["rustc_env"] = (
        {"CARGO_PKG_NAME": name} if existing_rustc_env == None else {"CARGO_PKG_NAME": name} | existing_rustc_env
    )

    rust_proc_macro(
        name = inner_name,
        lint_config = lint_config,
        visibility = ["//{}:__pkg__".format(native.package_name())],
        **(proc_macro_kwargs | {
            "exec_properties": with_fuchsia_rust_link_exec_properties(proc_macro_kwargs.get("exec_properties")),
        })
    )

    wrap_rust_target_with_transition(
        kind = "shared_library",
        name = name,
        actual = ":" + inner_name,
        exclude_toolchain_tags = proc_macro_exclude_tags,
        include_packaging_info = False,
        kwargs = kwargs,
        tags = outer_tags,
        visibility = visibility,
    )

    if with_host_unit_tests or with_unit_tests:
        test_kwargs = wrap_fuchsia_rust_executable_build_flags(
            kwargs = kwargs,
            name = "{}_test".format(name),
            rust_rule_name = "rust_test",
            build_flags = [],
            disable_build_flags = disable_build_flags,
            wrapped_crate = ":" + inner_name if has_crate_build_flags else None,
        )
        generate_unit_tests(
            name = name,
            with_host_unit_tests = with_host_unit_tests,
            with_unit_tests = with_unit_tests,
            test_deps = test_deps,
            crate = ":" + inner_name,
            lint_config = test_lint_config,
            visibility = visibility,
            **test_kwargs
        )

rustc_proc_macro = macro(
    doc = """`rust_proc_macro` wrapper with Fuchsia-specific features.

Applies Fuchsia-specific Rust flags.

Generate a test target when either of with_host_unit_tests or
with_unit_tests is enabled. The test target will be named "<name>_test"
and will include extra dependencies from test_deps.
Standalone `rustc_test()` targets testing this crate directly should set
`crate = ":<name>.actual"`, as `:<name>` is a transition wrapper rule that
isolates the proc-macro from LTO and instrumentation variants.

The default lint_config value is //build/config/rust/lints:clippy_warn_production
for non-testonly targets, and //build/config/rust/lints:clippy_warn_default when
testonly = True is set on the target or for the generated test target.
If specified by the caller, lint_config is applied to both main and test targets.

Also used to allow easier syncing between Bazel and GN targets.
See details in https://fxbug.dev/407441714.
""",
    implementation = _rustc_proc_macro_impl,
    inherit_attrs = rust_proc_macro,
    attrs = {
        "with_host_unit_tests": attr.bool(
            doc = "If true, a `host_rustc_test` target will be created. Incompatible with with_unit_tests.",
            default = False,
            configurable = False,
        ),
        "with_unit_tests": attr.bool(
            doc = "If true, a `rustc_test` target will be created. Incompatible with with_host_unit_tests.",
            default = False,
            configurable = False,
        ),
        "test_deps": attr.label_list(
            doc = "Extra dependencies for the test target.",
            default = [],
        ),
        "disable_clippy": attr.bool(
            doc = "If true, disables clippy lints on this target.",
            default = False,
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Optional name of the crate.",
            default = "",
            configurable = False,
        ),
    } | BUILD_FLAGS_RUST_MACRO_ATTRS,
)
