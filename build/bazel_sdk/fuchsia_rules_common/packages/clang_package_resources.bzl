# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Clang runtime libraries as Fuchsia package resources.

This provides the get_clang_package_resources() function which
returns a struct describing how and when various Clang runtime
shared libraries (e.g. for libc++ and sanitizer runtimes) should be
installed into Fuchsia packages.

The struct provides various values that can be used to define targets
using the SDK's `fuchsia_package_resource_group()` rule, or using a
similar custom in-tree rule for the "fuchsia_platform" platform.

See documentation comments in get_clang_package_resources() below for
details and an example.
"""

load("@fuchsia_rules_common//build_flags:variant_defs.bzl", "CLANG_RUNTIME_VARIANTS")

_FUCHSIA_CPU_TO_TRIPLE = {
    "arm64": "aarch64-unknown-fuchsia",
    "riscv64": "riscv64-unknown-fuchsia",
    "x64": "x86_64-unknown-fuchsia",
}

_LIBCXX_SHARED_LIBS = (
    "libc++.so.2",
    "libc++abi.so.1",
    "libunwind.so.1",
)

# When adding a variant whose binaries request `<variant>/ld.so.1`, add it to
# `CLANG_RUNTIME_VARIANTS` (and `CLANG_RUNTIME_FEATURE_FLAGS`) in
# `@fuchsia_rules_common//build_flags:variant_defs.bzl` with `dest =
# "lib/<variant>"`. Omitting an entry lets `"//conditions:default"` (`"lib"`)
# build cleanly while placing sysroot `ld.so.1` under `lib/` instead of
# `lib/<variant>/`, causing `ZX_ERR_NOT_FOUND` at launch; set `runtime_lib`
# only if Clang ships a shared `libclang_rt.*.so` runtime.
def _build_libcxx_srcs_map():
    # Only the runtimes listed by the `dist` entries of Clang's runtime.json are
    # installed, like in GN. In particular, the `asan+noexcept` and
    # `hwasan+noexcept` multilibs are only link-time search directories: the
    # dynamic loader resolves `libc++.so.2` and friends from `lib/<variant>/`, so
    # copies of them installed elsewhere would never be loaded (and they are not
    # stripped in the Clang prebuilt).
    result = {}
    for cpu, triple in _FUCHSIA_CPU_TO_TRIPLE.items():
        cpu_map = {}
        for variant in CLANG_RUNTIME_VARIANTS:
            if cpu not in variant.supported_cpus:
                continue
            subdir = "/{}".format(variant.libcxx_subdir) if variant.libcxx_subdir else ""
            cpu_map["{clang_repo}:" + cpu + "_" + variant.name] = [
                "{clang_repo}:lib/" + triple + subdir + "/" + lib
                for lib in _LIBCXX_SHARED_LIBS
            ]
        cpu_map["//conditions:default"] = []
        result[cpu] = cpu_map
    return result

def _build_libcxx_strip_prefix_map():
    result = {}
    for cpu, triple in _FUCHSIA_CPU_TO_TRIPLE.items():
        cpu_map = {}
        for variant in CLANG_RUNTIME_VARIANTS:
            if cpu not in variant.supported_cpus:
                continue
            subdir = "/{}".format(variant.libcxx_subdir) if variant.libcxx_subdir else ""
            cpu_map["{clang_repo}:" + cpu + "_" + variant.name] = "lib/" + triple + subdir
        cpu_map["//conditions:default"] = ""
        result[cpu] = cpu_map
    return result

def _build_sanitizers_srcs_map():
    result = {}
    for cpu, triple in _FUCHSIA_CPU_TO_TRIPLE.items():
        cpu_map = {}
        for variant in CLANG_RUNTIME_VARIANTS:
            if variant.runtime_lib == None or cpu not in variant.supported_cpus:
                continue
            cpu_map["{clang_repo}:" + cpu + "_" + variant.name] = [
                "{clang_repo}:{clang_lib_dir}/" + triple + "/" + variant.runtime_lib,
            ]
        cpu_map["//conditions:default"] = []
        result[cpu] = cpu_map
    return result

def _build_dest_select_map():
    result = {
        "{clang_repo}:" + variant.name: variant.dest
        for variant in CLANG_RUNTIME_VARIANTS
        if variant.name != "novariant"
    }
    result["//conditions:default"] = "lib"
    return result

_LIBCXX_SRCS_MAP = _build_libcxx_srcs_map()
_LIBCXX_STRIP_PREFIX_MAP = _build_libcxx_strip_prefix_map()
_SANITIZERS_SRCS_MAP = _build_sanitizers_srcs_map()
_VARIANT_DEST_SELECT_MAP = _build_dest_select_map()

_SANITIZERS_STRIP_PREFIX_MAP = {
    cpu: {
        "{clang_repo}:" + cpu + "_build": "{clang_lib_dir}/" + triple,
    }
    for cpu, triple in _FUCHSIA_CPU_TO_TRIPLE.items()
}

def _filter_cpu_config_label_map(d, supported_cpus):
    """Filter a { cpu -> { config_label -> value } } map according to a list of valid cpus.

    This is similar to the SDK's fuchsia_cpu_select() function, without
    depending on @rules_fuchsia.

    Args:
        d: A dictionary implementing a `{ cpu -> { config_label -> value } }` map,
           where each `config_label` points to a CPU-specific `config_setting()` target.
           Each `config_label` must be unique across all `cpu` dictionaries.

        supported_cpus: a list or set of cpu names, using Fuchsia conventions.
    Returns:
        A new `{ config_label -> value }` dictionary, where all the `config_label`s
        correspond to cpus from supported_cpus and the input map.
    """
    result = {}
    for cpu in supported_cpus:
        cpu_dict = d.get(cpu, {})
        for config_label, value in cpu_dict.items():
            current = result.setdefault(config_label, value)
            if current != value:
                fail("Cannot use config_setting() label {} twice in input to _filter_cpu_config_label_map()".format(config_label))
    return result

def _filter_and_format_srcs(srcs_map, supported_cpus, **format_kwargs):
    """Filter a sources map by cpu, then format its content."""
    srcs = _filter_cpu_config_label_map(srcs_map, supported_cpus)
    return {
        condition.format(**format_kwargs): [label.format(**format_kwargs) for label in labels]
        for condition, labels in srcs.items()
    }

def _format_dest_selects(dest_select_map, **format_kwargs):
    """Format the content of a dest select map."""
    return {
        condition.format(**format_kwargs): dest_path
        for condition, dest_path in dest_select_map.items()
    }

def _filter_and_format_strip_prefixes(strip_prefixes_map, supported_cpus, **format_kwargs):
    """Filter a strip prefixes map by cpu, then format its content."""
    strip_prefixes = _filter_cpu_config_label_map(strip_prefixes_map, supported_cpus)
    return {
        condition.format(**format_kwargs): prefix.format(**format_kwargs)
        for condition, prefix in strip_prefixes.items()
    }

def get_clang_package_resources(clang_repo_prefix, lib_clang_internal_dir, supported_cpus):
    """Get information about Clang-related Fuchsia package resources.

    This function returns a struct that provides various maps that can be used
    to call fuchsia_package_resource_group() or a similar in-tree custom rule to
    record which Clang-related runtime library files should be installed into Fuchsia
    packages under various conditions.

    This is useful to avoid depending on @fuchsia_sdk within the @fuchsia_clang
    repository. For details see https://fxbug.dev/514679143.

    Args:
        clang_repo_prefix: Either an empty string or a Clang repository prefix
            such as "@fuchsia_clang//".
        lib_clang_internal_dir: The Clang internal directory, relative to
            the clang repo prefix, e.g. "lib/clang/<version>".
        supported_cpus: A list of supported cpu names, using Fuchsia conventions.

    Returns:
        A struct that contains various constant dictionaries that can be used
        to call the fuchsia_package_resource_group() rule, or an equivalent in-tree
        custom platform rule to do the same.

        The following three fields are related to the C++ runtime libraries:

        libcxx_srcs_select_map
            A `{ config_label -> [ file_label ] }` dictionary that can be passed
            to `select()` to compute the value of the `srcs` attribute.

        libcxx_dest_select_map
            A `{ config_label -> install_path }` dictionary, that can be used
            in a `select()` statement for the `dest` attribute, describing where
            the sources from `libcxx_srcs_select_map` should be installed into the
            Fuchsia package.

        libcxx_strip_prefix_select_map
            A `{ config_label : prefix_string }` dictionary. Can be passed to
            `select()` to compute the value of the `strip_prefix` attribute.

        A typical use case would look like this:

        ```
        load("@fuchsia_clang//:generated_constants.bzl", clang_constants = "constants")

        load(
            "@fuchsia_rules_common//packages:clang_package_resources.bzl",
            "get_clang_package_resources",
        )
        load(
            "@fuchsia_rules_common//packages:resources.bzl",
            "fuchsia_package_resource_group",
        )

        SUPPORTED_SDK_CPUS = [ ... ]

        clang_package_resources = get_clang_package_resources(   # <---- CALL THIS FUNCTION HERE
            clang_repo_prefix = "@fuchsia_clang//",
            lib_clang_internal_dir = clang_constants.lib_clang_internal_dir,
            supported_cpus = SUPPORTED_SDK_CPUS,
        )

        fuchsia_package_resource_group(
            name = "libcxx.dist",
            srcs = select(clang_package_resources.libcxx_srcs_select_map),
            dest = select(clang_package_resources.libcxx_dest_select_map),
            strip_prefix = select(clang_package_resources.libcxx_strip_prefix_select_map),
            ...
        )
        ```

        The following three fields are related to sanitizer runtimes, their purpose being
        similar to the libcxx_ ones above.

        sanitizers_srcs_select_map
        sanitizers_dest_select_map
        sanitizers_strip_prefix_select_map
    """
    format_args = {
        "clang_repo": clang_repo_prefix,
        "clang_lib_dir": "{}/lib".format(lib_clang_internal_dir),
    }
    dest_select_map = _format_dest_selects(_VARIANT_DEST_SELECT_MAP, **format_args)
    return struct(
        libcxx_srcs_select_map = _filter_and_format_srcs(_LIBCXX_SRCS_MAP, supported_cpus, **format_args),
        libcxx_dest_select_map = dest_select_map,
        libcxx_strip_prefix_select_map = _filter_and_format_strip_prefixes(_LIBCXX_STRIP_PREFIX_MAP, supported_cpus, **format_args),
        sanitizers_srcs_select_map = _filter_and_format_srcs(_SANITIZERS_SRCS_MAP, supported_cpus, **format_args),
        sanitizers_dest_select_map = dest_select_map,
        sanitizers_strip_prefix_select_map = _filter_and_format_strip_prefixes(_SANITIZERS_STRIP_PREFIX_MAP, supported_cpus, **format_args),
    )

def get_variant_dest_select_map(clang_repo_prefix):
    """Return a select() map choosing the variant library directory (e.g. 'lib/asan' vs 'lib').

    Args:
        clang_repo_prefix: Either an empty string or a Clang repository prefix
            such as "@fuchsia_clang//" or "@fuchsia_clang".
    Returns:
        A `{ config_label -> install_path }` dictionary suitable for `select()`.
    """
    if clang_repo_prefix and not clang_repo_prefix.endswith("//"):
        clang_repo_prefix = clang_repo_prefix + "//"
    return _format_dest_selects(_VARIANT_DEST_SELECT_MAP, clang_repo = clang_repo_prefix)
