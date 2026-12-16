# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `fuzzer_package()`, a Fuchsia package and smoke-test target for fuzzers."""

load(
    "@fuchsia_rules_common//components:providers.bzl",
    "FuchsiaComponentInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "FUCHSIA_PLATFORM_ONLY_ATTRS",
    "validate_fuchsia_platform_only",
)
load("//build/bazel/rules/packages:fx_package.bzl", "fx_package")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
load(":providers.bzl", "FuzzerBinaryInfo")

visibility(["//..."])

_FuzzerComponentLanguageInfo = provider(
    doc = "Carries `FuzzerBinaryInfo` providers from a component's `deps` for `fuzzer_package()` validation.",
    fields = {
        "fuzzer_binaries": "List of `FuzzerBinaryInfo` providers in the component's direct `deps`.",
    },
)

def _collect_fuzzer_component_language_aspect_impl(_target, aspect_ctx):
    if not hasattr(aspect_ctx.rule.attr, "deps"):
        return [_FuzzerComponentLanguageInfo(fuzzer_binaries = [])]
    return [
        _FuzzerComponentLanguageInfo(
            fuzzer_binaries = [
                dep[FuzzerBinaryInfo]
                for dep in aspect_ctx.rule.attr.deps
                if FuzzerBinaryInfo in dep
            ],
        ),
    ]

_collect_fuzzer_component_language_aspect = aspect(
    doc = "Collects `FuzzerBinaryInfo` from direct `deps` of fuzzer components.",
    implementation = _collect_fuzzer_component_language_aspect_impl,
)

def _validate_component_list(pkg_label, components, *, expect_rust, attr_name, other_attr_name):
    for comp in components:
        if FuchsiaComponentInfo not in comp or not comp[FuchsiaComponentInfo].is_test:
            fail(
                "`{}` entry '{}' in `{}` is not a test component; use `fuzzer_component()`.".format(
                    attr_name,
                    comp.label,
                    pkg_label,
                ),
            )
        fuzzer_bins = comp[_FuzzerComponentLanguageInfo].fuzzer_binaries
        if len(fuzzer_bins) != 1:
            fail(
                "`{}` entry '{}' in `{}` does not wrap a `cc_fuzzer()` or `rustc_fuzzer()`; use `fuzzer_component()`.".format(
                    attr_name,
                    comp.label,
                    pkg_label,
                ),
            )
        if fuzzer_bins[0].is_rust != expect_rust:
            lang = "Rust" if fuzzer_bins[0].is_rust else "C++"
            fail(
                "`{}` entry '{}' in `{}` wraps a {} fuzzer; list it in `{}` instead.".format(
                    attr_name,
                    comp.label,
                    pkg_label,
                    lang,
                    other_attr_name,
                ),
            )

def _check_fuzzer_package_components_impl(ctx):
    validate_fuchsia_platform_only(ctx, "fuzzer_package")
    _validate_component_list(
        ctx.attr.package_label,
        ctx.attr.cpp_fuzzer_components,
        expect_rust = False,
        attr_name = "cpp_fuzzer_components",
        other_attr_name = "rust_fuzzer_components",
    )
    _validate_component_list(
        ctx.attr.package_label,
        ctx.attr.rust_fuzzer_components,
        expect_rust = True,
        attr_name = "rust_fuzzer_components",
        other_attr_name = "cpp_fuzzer_components",
    )
    return [DefaultInfo(), FuchsiaPackageResourcesInfo(resources = [])]

_check_fuzzer_package_components = rule(
    doc = "Validates `cpp_fuzzer_components` and `rust_fuzzer_components` of a `fuzzer_package()`.",
    implementation = _check_fuzzer_package_components_impl,
    attrs = {
        "cpp_fuzzer_components": attr.label_list(
            doc = "`fuzzer_component()` targets expected to wrap C++ fuzzers.",
            aspects = [_collect_fuzzer_component_language_aspect],
            default = [],
        ),
        "package_label": attr.string(
            doc = "Label of the `fuzzer_package()` target for error reporting.",
            mandatory = True,
        ),
        "rust_fuzzer_components": attr.label_list(
            doc = "`fuzzer_component()` targets expected to wrap Rust fuzzers.",
            aspects = [_collect_fuzzer_component_language_aspect],
            default = [],
        ),
    } | FUCHSIA_PLATFORM_ONLY_ATTRS,
)

def _fuzzer_package_impl(
        name,
        visibility,
        package_name,
        cpp_fuzzer_components,
        rust_fuzzer_components,
        components,
        resources,
        subpackages,
        validate_elf_binaries,
        validate_structured_config,
        max_log_severity,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    if testonly != None and not testonly:
        fail("`fuzzer_package()` targets are always testonly.")
    if package_name == name:
        fail(
            "The specified `package_name` (`{}`) matches the default. `package_name` only needs to be specified when overriding `name`.".format(
                package_name,
            ),
        )

    all_fuzzer_components = cpp_fuzzer_components + rust_fuzzer_components
    if not all_fuzzer_components:
        fail(
            "`fuzzer_package()` target '{}' must specify at least one component in `cpp_fuzzer_components` or `rust_fuzzer_components`.".format(
                name,
            ),
        )

    seen = {}
    for comp in all_fuzzer_components:
        if comp in seen:
            fail(
                "Duplicate fuzzer component '{}' in `fuzzer_package()` target '{}'.".format(
                    comp,
                    name,
                ),
            )
        seen[comp] = True

    resolved_tags = tags if tags != None else []
    inner_tags = ["manual"] + resolved_tags
    pkg_compatible_with = (
        target_compatible_with if target_compatible_with != None else ["@platforms//os:fuchsia"]
    )

    check_name = name + ".check_fuzzer_components"
    _check_fuzzer_package_components(
        name = check_name,
        cpp_fuzzer_components = cpp_fuzzer_components,
        rust_fuzzer_components = rust_fuzzer_components,
        package_label = "//{}:{}".format(native.package_name(), name),
        tags = inner_tags,
        target_compatible_with = pkg_compatible_with,
        testonly = True,
    )

    package_target_name = name + ".package"
    fx_package(
        name = package_target_name,
        package_name = package_name if package_name != "" else name,
        components = components,
        test_components = all_fuzzer_components,
        resources = resources + [":" + check_name],
        subpackages = subpackages,
        validate_elf_binaries = validate_elf_binaries,
        validate_structured_config = validate_structured_config,
        tags = inner_tags,
        target_compatible_with = pkg_compatible_with,
        testonly = True,
    )

    fx_test(
        name = name,
        package = ":" + package_target_name,
        max_log_severity = max_log_severity,
        tags = resolved_tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = visibility,
        **kwargs
    )

fuzzer_package = macro(
    doc = """Defines a Fuchsia package of C++ and/or Rust fuzzers and exposes them as smoke tests.

    In Bazel, `fuzzer_package()` packages all `cpp_fuzzer_components` and
    `rust_fuzzer_components` with `fx_package()` and exposes each component as a
    device smoke test via `fx_test()` (defaulting `max_log_severity` to
    `"ERROR"`, matching GN's `fuchsia_fuzzer_package()`).

    `bazel2gn` converts `fuzzer_package()` to GN's `fuchsia_fuzzer_package()`
    (with a `-gn` suffix on `package_name` so both copies can coexist in the
    package repository during dual-build migration), allowing GN's
    `asan-fuzzer` and `ubsan-fuzzer` builders to build and advertise
    sanitizer-instrumented fuzzers (`build_rule = "fuchsia_fuzzer_package"`).
    """,
    implementation = _fuzzer_package_impl,
    inherit_attrs = fx_test,
    attrs = {
        "package_name": attr.string(
            doc = """Optional Fuchsia package name override.

            Defaults to `name`. Only set this when overriding `name`.
            """,
            configurable = False,
        ),
        "cpp_fuzzer_components": attr.label_list(
            doc = "`fuzzer_component()` targets wrapping `cc_fuzzer()` binaries.",
            default = [],
            configurable = False,
        ),
        "rust_fuzzer_components": attr.label_list(
            doc = "`fuzzer_component()` targets wrapping `rustc_fuzzer()` binaries.",
            default = [],
            configurable = False,
        ),
        "components": attr.label_list(
            doc = "Additional non-test `fx_component()` targets to include in the package.",
            default = [],
            configurable = False,
        ),
        "resources": attr.label_list(
            doc = "Additional package resource targets to include in the package.",
            default = [],
            configurable = False,
        ),
        "subpackages": attr.label_list(
            doc = "Subpackage targets to include in the package.",
            default = [],
            configurable = False,
        ),
        "validate_elf_binaries": attr.bool(
            doc = "Whether to run build-time ELF binary verification on the package. Defaults to `True`.",
            default = True,
            configurable = False,
        ),
        "validate_structured_config": attr.bool(
            doc = "Whether to run build-time structured configuration validation on the package. Defaults to `True`.",
            default = True,
            configurable = False,
        ),
        "max_log_severity": attr.string(
            doc = """Maximum log severity allowed before fuzzer smoke tests fail.

            Defaults to `"ERROR"`, matching `fuchsia_fuzzer_package()` in GN
            because fuzzer smoke tests frequently exercise error-logging paths.
            """,
            default = "ERROR",
            values = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"],
        ),
        # Set internally by `fuzzer_package()`.
        "package": None,
        # Set per-component on `fuzzer_component()` (matching GN `fuchsia_fuzzer_component()`).
        "test_type": None,
    },
)
