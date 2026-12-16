# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_assembly_input_bundle() symbolic macro definition."""

load(
    "@fuchsia_icu_config//:constants.bzl",
    "icu_flavors",
)
load(
    "//build/bazel/rules/assembly:assembly_input_bundle.bzl",
    "assembly_input_bundle",
)
load(
    ":icu_names.bzl",
    "icu_flavored_label",
    "icu_flavored_name",
)

visibility([
    "//build/bazel/rules/icu/...",
    "//bundles/assembly/...",
])

def _icu_assembly_input_bundle_impl(
        name,
        visibility,
        base_packages,
        cache_packages,
        icu_base_packages,
        icu_cache_packages,
        **kwargs):
    # The "standard" version of the AIB.
    assembly_input_bundle(
        name = name,
        base_packages = base_packages + icu_base_packages,
        cache_packages = cache_packages + icu_cache_packages,
        visibility = visibility,
        **kwargs
    )

    for icu_flavor in icu_flavors:
        assembly_input_bundle(
            name = icu_flavored_name(name, icu_flavor),
            base_packages = base_packages + [
                icu_flavored_label(pkg, icu_flavor)
                for pkg in icu_base_packages
            ],
            cache_packages = cache_packages + [
                icu_flavored_label(pkg, icu_flavor)
                for pkg in icu_cache_packages
            ],
            visibility = visibility,
            **kwargs
        )

def _string_list(doc):
    return attr.string_list(doc = doc, default = [], configurable = False)

def _label_list(doc):
    return attr.label_list(doc = doc, default = [], configurable = False)

def _label(doc):
    return attr.label(doc = doc, default = None, configurable = False)

icu_assembly_input_bundle = macro(
    doc = """Creates an Assembly Input Bundle plus one ICU-flavored copy per ICU flavor.

    Generates a standard AIB `<name>` and `<name>.icu_<flavor>_<commit>` for
    each configured ICU flavor. `icu_base_packages` and `icu_cache_packages`
    are added unflavored to `<name>` and as `<label>.icu_<flavor>_<commit>` to
    each flavored AIB.

    All other attributes are forwarded to `assembly_input_bundle()` (see its
    documentation). The JSON-encoded `shell_commands`, `compiled_packages`,
    `drivers`, and `config_data` arguments are not supported; use
    `assembly_input_bundle()` directly for bundles that need them.
    """,
    implementation = _icu_assembly_input_bundle_impl,
    attrs = {
        "icu_base_packages": _label_list(
            "ICU-flavored package targets to include in the base package set.",
        ),
        "icu_cache_packages": _label_list(
            "ICU-flavored package targets to include in the cache package set.",
        ),

        # Attributes forwarded to `assembly_input_bundle()`.
        "allowed_in": _string_list(
            "Feature set + build type combinations this AIB is allowed in.",
        ),
        "scrutiny_required": _string_list(
            "Feature set + build type combinations whose scrutiny goldens require this AIB.",
        ),
        "auto_include_in": _string_list(
            "Feature set + build type combinations that automatically include this AIB.",
        ),
        "experimental": attr.bool(
            doc = "Whether this AIB is experimental (excluded from scrutiny goldens).",
            default = False,
            configurable = False,
        ),
        "base_packages": _label_list("Package targets to include in the base package set."),
        "cache_packages": _label_list("Package targets to include in the cache package set."),
        "flexible_packages": _label_list(
            "Package targets that assembly may put in base, cache, or elsewhere.",
        ),
        "system_packages": _label_list("Package targets to include in the system package set."),
        "bootfs_packages": _label_list("Package targets to include in the bootfs package set."),
        "bootfs_or_base_packages": _label_list(
            "Package targets to include in the bootfs_or_base package set.",
        ),
        "on_demand_packages": _label_list(
            "Package targets to include in the on-demand package set.",
        ),
        "anchored_automatic_packages": _label_list(
            "Package targets to include in the anchored automatic package set.",
        ),
        "anchored_on_demand_packages": _label_list(
            "Package targets to include in the anchored on-demand package set.",
        ),
        "kernel_cmdline": _string_list("Kernel cmdline arguments."),
        "memory_buckets": _label_list("Memory bucket config files for memory monitor."),
        "bootstrap_shards": _label_list("CML shards added to the `bootstrap` component."),
        "core_shards": _label_list("CML shards added to the `core` component."),
        "root_shards": _label_list("CML shards added to the `root` component."),
        "toolbox_shards": _label_list("CML shards added to the `toolbox` component."),
        "bootfs_files_package": _label("Package target containing bootfs files."),
        "qemu_kernel": _label("Single file to use as the QEMU kernel."),
        "kernel": _label("Single file to use as the kernel."),
    },
)
