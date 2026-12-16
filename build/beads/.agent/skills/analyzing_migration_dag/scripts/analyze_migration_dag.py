#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Recursive Dependency & Unit Test Topological Sort Analyzer for Bazel Migration.

Usage:
  python3 build/beads/.agent/skills/analyzing_migration_dag/scripts/analyze_migration_dag.py \
    "//tools/shush:shush"
  python3 build/beads/.agent/skills/analyzing_migration_dag/scripts/analyze_migration_dag.py \
    "//tools/shush/BUILD.gn"
"""

from __future__ import annotations

import argparse
import ast
import dataclasses
import functools
import json
import os
import pathlib
import posixpath
import re
import shutil
import subprocess
import sys
from collections import defaultdict, deque
from collections.abc import Callable
from typing import Any

# GN build-system plumbing, toolchain,allowlist, and E2E emulator prefixes that
# do not correspond to migratable library/binary/unit-test targets in BUILD.bazel.
IGNORED_GN_PREFIXES = (
    # SDK metadata, atom schemas, and manifest verification plumbing.
    "//build/sdk:",
    # Legacy Zircon build glue and sysroot/libc shims provided by the Bazel SDK.
    "//build/zircon:",
    # Visibility-only allowlist group for deprecated zx_wrapper targets.
    "//build:deprecated_zx_wrapper_allowlist",
    # Compiler flags, sanitizer configs, and visibility groups (handled via Bazel toolchains/copts).
    "//build/config",
    # Python interpreter/venv build plumbing handled by rules_python in Bazel.
    "//build/python:",
    # Rust toolchain/clippy/rustc_library infrastructure plumbing handled by rules_rust.
    "//build/rust:",
    # GN toolchain definitions and variant selectors.
    "//build/toolchain",
    # Low-level kernel/physmem targets not migrated via standard bazel2gn workflows.
    "//zircon/kernel",
    # Full-system ffx emulator E2E test library that pulls in complete OS product bundles.
    "//src/developer/ffx/lib/e2e_emu",
)

# Target label substrings for full-system E2E tests that depend on complete
# product bundles/system images and are out of scope for unit-test migrations.
IGNORED_GN_SUBSTRINGS = ("_e2e_test",)

# Known custom GN templates that lack 1:1 Bazel migration macros or require special handling
CUSTOM_BLOCKER_GNI = {
    "third_party_icu_headers": (
        "//build/icu/third_party_icu_headers.gni "
        "(generates header via gn write_file; depends on //src/lib/icu:lib & //src/lib/icu:data)"
    ),
    "kernel_rust_mod": (
        "//zircon/kernel/kernel_rust_mod.gni "
        "(GN-only kernel Rust module template; no Bazel equivalent)"
    ),
    "kernel_rust_mod_crate_root": (
        "//zircon/kernel/kernel_rust_mod.gni "
        "(GN-only kernel Rust crate root template; no Bazel equivalent)"
    ),
    "kernel_rust_crate": (
        "//zircon/kernel/kernel_rust_crate.gni "
        "(GN-only kernel Rust crate template; no Bazel equivalent)"
    ),
    "kernel_bindgen_crate": (
        "//zircon/kernel/kernel_bindgen_crate.gni "
        "(GN-only kernel bindgen crate template; no Bazel equivalent)"
    ),
}

# Implicit dependencies injected by custom GN templates
IMPLICIT_TEMPLATE_DEPS = {
    "third_party_icu_headers": [
        "//src/lib/icu:lib",
        "//src/lib/icu:data",
    ],
}

# GN target attributes that carry production dependencies (shared between
# file-scope variable filtering and rule-body dependency extraction).
GN_PROD_DEP_ATTRS = (
    "deps",
    "public_deps",
    "data_deps",
    "non_rust_deps",
    "proc_macro_deps",
    "libraries",
    "library_deps",
    "test_data_deps",
    "subpackages",
    "package_deps",
    "test_components",
    "non_go_deps",
    "public_non_go_deps",
    "non_sdk_deps",
    "embed",
    "args_deps",
    "plugin_deps",
    "host_deps",
)
GN_TEST_DEP_ATTRS = ("test_deps",)
GN_NON_DEP_LIST_ATTRS = (
    "sources",
    "public",
    "configs",
    "public_configs",
    "outputs",
    "driver_components",
)
GN_RESERVED_LIST_ATTRS = frozenset(
    GN_PROD_DEP_ATTRS + GN_TEST_DEP_ATTRS + GN_NON_DEP_LIST_ATTRS
)

# Built-in GN string variables with known default values in Fuchsia builds.
GN_DEFAULT_STRING_VARS: dict[str, str] = {
    "icu_root": "//third_party/icu/default",
}

# GN build-directory variables that expand to generated output paths inside the
# build directory rather than cross-package source paths.
GN_BUILD_DIR_VARS = frozenset(
    (
        "target_gen_dir",
        "target_out_dir",
        "root_gen_dir",
        "root_out_dir",
        "root_build_dir",
    )
)

# Non-target GN syntax blocks that use `keyword(...) { ... }` syntax.
GN_NON_TARGET_BLOCKS = frozenset(
    (
        "if",
        "foreach",
        "template",
        "config",
        "compiler_config",
        "set_defaults",
        "toolchain",
        "declare_args",
        "pool",
    )
)

# GN rule types and canonical target names that represent unit/host test targets.
GN_TEST_RULE_TYPES = frozenset(
    (
        "go_test",
        "fidlgentest_go_test",
        "rustc_test",
        "test",
        "cc_test_executable",
        "host_test",
        "host_test_data",
        "python_host_test",
        "python_mobly_test",
        "golden_files",
        "fuchsia_test",
        "fuchsia_unittest_package",
        "fuchsia_unittest_component",
        "fuchsia_test_package",
        "fuchsia_test_component",
        "fuchsia_test_component_with_expectations",
        "fuchsia_test_with_expectations_package",
    )
)
GN_TEST_TARGET_NAMES = frozenset(
    (
        "tests",
        "test_files",
        "host_tests",
        "kernel-tests",
        "phys-tests",
        "boot_tests",
    )
)
# Conventional `group(...)` names that aggregate tests of a directory and all
# of its subdirectories. Test discovery never follows these, since they would
# pull in tests of unrelated siblings and downstream consumers.
GN_TEST_AGGREGATOR_NAMES = frozenset(
    ("tests", "host_tests", "kernel-tests", "phys-tests", "boot_tests")
)

# GN templates that wrap targets already defined in BUILD.bazel.
GN_BAZEL_WRAPPER_TEMPLATES = frozenset(
    (
        "bazel_host_tool",
        "bazel_py_host_tool",
        "bazel_ffx_tool",
        "bazel_fuchsia_package",
        "bazel_fuchsia_test_package",
        "bazel_driver_package",
        "bazel_product_bundle",
        "bazel_test_product_bundle",
        "bazel_product_configuration",
        "bazel_product_image",
        "bazel_board_configuration",
        "bazel_board_input_bundle",
        "bazel_board_input_bundle_set",
        "bazel_shared_library",
        "bazel_test_suite",
    )
)

# GN templates that export GN-built artifacts into Bazel's `@gn_targets//`
# repository rather than wrapping already-migrated Bazel targets.
GN_BRIDGE_EXPORT_TEMPLATES = frozenset(
    (
        "export_fuchsia_package_to_bazel",
        "bazel_input_file",
        "bazel_input_directory",
    )
)

# GN IDK/SDK packaging templates that assemble SDK/IDK atoms or molecules
# rather than standard platform targets.
GN_SDK_IDK_TEMPLATES = frozenset(
    (
        "sdk_host_tool",
        "sdk_molecule",
    )
)

# GN templates mapped in `//build/tools/bazel2gn/constants.go` whose backing
# Bazel `.bzl` rule file must exist in the checkout before they can be
# considered migratable (e.g., rules whose `.bzl` implementation was reverted
# or is conditionally present).
GN_TEMPLATE_REQUIRED_BZL_FILES: dict[str, str] = {
    "aidl": "build/bazel/rules/aidl/aidl.bzl",
    "aidl_cpp": "build/bazel/rules/aidl/aidl.bzl",
    "aidl_ndk": "build/bazel/rules/aidl/aidl.bzl",
    "aidl_rust": "build/bazel/rules/aidl/aidl.bzl",
}

# Statuses that block migration of a target and its transitive dependents.
BLOCKER_STATUSES = frozenset(("HARD_BLOCKER", "SDK_BRIDGE_BLOCKER"))

# Bazel repository and load prefixes that identify GN-to-Bazel bridges or
# Fuchsia Bazel SDK targets rather than in-tree platform targets.
GN_TARGETS_REPO_PREFIX = "@gn_targets//"
SDK_LOAD_PREFIXES = (
    "@rules_fuchsia//",
    "@fuchsia_sdk//",
    "@internal_sdk//",
    "//build/bazel/bazel_sdk:",
    "//build/bazel/bazel_sdk/",
    "//sdk/lib/driver/dml:dml_parser_sdk_cc_library.bzl",
)
SDK_DEP_PREFIXES = (
    "@fuchsia_sdk//",
    "@internal_sdk//",
    "@rules_fuchsia//",
)
BAZEL_DEP_ATTRS = frozenset(
    (
        "actual",
        "archive",
        "binary",
        "bind_bytecode",
        "cm_label",
        "components",
        "crate",
        "data",
        "deps",
        "dml",
        "driver_components",
        "driver_lib",
        "dynamic_deps",
        "files",
        "gn_target",
        "implementation_deps",
        "inputs",
        "link_deps",
        "manifest",
        "package",
        "packages",
        "proc_macro_deps",
        "src",
        "srcs",
        "subpackages",
        "target",
        "targets",
        "tests",
        "tools",
        "unit_tests",
    )
)
_IS_FUCHSIA_PLATFORM_CONDITION = "//build/bazel/platforms:is_fuchsia_platform"
_IS_FUCHSIA_WITH_SDK_RULES_CONDITION = (
    "//build/bazel/platforms:is_fuchsia_with_sdk_rules"
)
_FUCHSIA_OS_CONDITION = "@platforms//os:fuchsia"
_CONDITIONS_DEFAULT = "//conditions:default"

# Non-target metadata/configuration calls in BUILD.bazel that do not represent
# migrated platform build targets.
BAZEL_METADATA_RULES = frozenset(
    (
        "load",
        "package",
        "exports_files",
        "licenses",
        "license",
        "config_setting",
        "package_group",
        "platform",
        "constraint_setting",
        "constraint_value",
    )
)

# Rules shared between SDK and platform BUILD.bazel files that do not by
# themselves mark an SDK/bridge file as hosting migrated platform rules.
BAZEL_SDK_NEUTRAL_RULES = frozenset(
    (
        "dml_outputs",
        "filegroup",
    )
)

# Bazel rules that synthesize FIDL backend subtargets (`<name>_cpp`, etc.).
BAZEL_FIDL_RULES = frozenset(
    (
        "fidl_library",
        "zither_fidl_library",
        "fuchsia_fidl_library",
    )
)

BAZEL2GN_CONFIG_FILENAME = ".bazel2gn.json"
BAZEL2GN_NO_GN_EQUIVALENT = "__NO_GN_EQUIVALENT__"

# Built-in GN target types and standard Fuchsia GN templates with known Bazel
# platform equivalents (via bazel2gn or //build/bazel/rules/). Unknown/custom GN
# templates without a `.bazel2gn.json` mapping are reported as HARD_BLOCKER.
KNOWN_MIGRATABLE_GN_TEMPLATES = frozenset(
    (
        # Built-in GN target types
        "action",
        "copy",
        "executable",
        "generated_file",
        "group",
        "loadable_module",
        "shared_library",
        "source_set",
        "static_library",
        # C++ / Zircon / Vulkan / Fuzzing
        "cc_test_executable",
        "cpp_fuzzer",
        "fuchsia_cc_dso",
        "ifs_shared_library",
        "library_headers",
        "test",
        "vulkan_executable",
        "vulkan_test",
        "zx_library",
        # Rust
        "fuchsia_rust_dso",
        "rust_proto_library",
        "rustc_binary",
        "rustc_bindgen_golden",
        "rustc_cdylib",
        "rustc_dylib",
        "rustc_fuzzer",
        "rustc_library",
        "rustc_library_with_features",
        "rustc_macro",
        "rustc_staticlib",
        "rustc_test",
        # Go
        "fidlgentest_go_test",
        "go_binary",
        "go_library",
        "go_test",
        # Python
        "install_python_tool",
        "python_binary",
        "python_c_extension",
        "python_host_test",
        "python_library",
        "python_mobly_test",
        # FIDL / AIDL / Bind
        "aidl",
        "aidl_cpp",
        "aidl_ndk",
        "aidl_rust",
        "bind_library",
        "driver_bind_rules",
        "fidl",
        "fostr_fidl",
        "measure_tape",
        # Drivers & Devicetree
        "devicetree",
        "devicetree_fragment",
        "devicetree_visitor",
        "dml_constants_library",
        "dml_parsed",
        "dtb",
        "fuchsia_board_dml",
        "fuchsia_cc_driver",
        "fuchsia_driver_component",
        "fuchsia_driver_dml",
        "fuchsia_driver_dml_cpp_parser",
        "fuchsia_driver_dml_rust_parser",
        "fuchsia_driver_package",
        "fuchsia_rust_driver",
        # Components, Packages, Structured Config & Tests
        "bootfs_files_for_assembly",
        "bootfs_test",
        "cm",
        "cmc_merge",
        "ctf_fuchsia_package",
        "expect_includes",
        "fuchsia_component",
        "fuchsia_component_manifest",
        "fuchsia_component_manifest_with_expectations",
        "fuchsia_expectations",
        "fuchsia_fuzzer_component",
        "fuchsia_fuzzer_package",
        "fuchsia_package",
        "fuchsia_package_with_single_component",
        "fuchsia_structured_config_cpp_elf_lib",
        "fuchsia_structured_config_rust_lib",
        "fuchsia_structured_config_values",
        "fuchsia_test",
        "fuchsia_test_component",
        "fuchsia_test_component_with_expectations",
        "fuchsia_test_package",
        "fuchsia_test_with_expectations_package",
        "fuchsia_unittest_component",
        "fuchsia_unittest_package",
        "generated_expectations_file",
        "golden_files",
        "host_test",
        "host_test_data",
        "renamed_binary",
        # Host Tools / FFX / IDK
        "compiled_action",
        "ffx_plugin",
        "ffx_tool",
        "install_host_tools",
        "sdk_atom",
        "sdk_data",
        "sdk_executable_host_tool",
        "sdk_go_binary_host_tool",
        "sdk_rustc_binary_host_tool",
        "sdk_shared_library",
        "sdk_source_set",
        "sdk_static_library",
        # Resources / Misc Platform Rules
        "cipd_prebuilt",
        "gzip",
        "linux_resource",
        "metrics_registry",
        "power_config",
        "prebuilt_package",
        "resource",
        "resource_group",
        "resource_tree",
        # ICU & Internationalization
        "icu_executable",
        "icu_fuchsia_component",
        "icu_fuchsia_package",
        "icu_group",
        "icu_renamed_binary",
        "icu_resource",
        "icu_rustc_binary",
        "icu_rustc_library",
        "icu_rustc_staticlib",
        "icu_source_set",
        "intl_strings",
    )
)

# Language-binding subtarget suffixes generated by the GN `fidl()` template.
# In Bazel, `fidl_library(name = "<lib>")` is a single macro invocation in
# BUILD.bazel that synthesizes these backend targets automatically.
FIDL_BACKEND_SUFFIXES = (
    "_rust",
    "_rust_next",
    "_rust_common",
    "_rust_flex",
    "_rust_fdomain",
    "_rust_fdomain_flex",
    "_fdomain",
    "_cpp",
    "_cpp_wire",
    "_cpp_natural_ostream",
    "_cpp_driver",
    "_cpp_driver_wire",
    "_cpp_testing",
    "_cpp_hlcpp_conversion",
    "_hlcpp",
    "_bindlib",
    "_banjo_rust",
    "_banjo_cpp",
    "_banjo_c",
    "_zither.rust",
    "_zither.c",
    "_zither.asm",
    "_zither.go",
)

# Subtarget suffixes generated by the `ffx_plugin()` / `ffx_tool()` templates.
FFX_PLUGIN_SUFFIXES = (
    "_suite",
    "_args",
    "_config",
    "_sub_command",
)


def find_fuchsia_root(explicit_dir: str | None = None) -> pathlib.Path:
    """Resolves the Fuchsia checkout root directory."""
    if explicit_dir:
        return pathlib.Path(explicit_dir).resolve()
    env_dir = os.environ.get("FUCHSIA_DIR")
    if env_dir and os.path.isdir(env_dir):
        return pathlib.Path(env_dir).resolve()

    # Walk up from script location and current working directory
    for start in (pathlib.Path(__file__).resolve().parent, pathlib.Path.cwd()):
        curr = start
        while curr != curr.parent:
            if (curr / ".jiri_root").exists() or (
                curr / "build/tools/bazel2gn"
            ).exists():
                return curr
            curr = curr.parent

    # Fallback: relative to //build/beads/.agent/skills/analyzing_migration_dag/scripts/
    return pathlib.Path(__file__).resolve().parents[5]


def normalize_label(label: str, current_pkg: str = "") -> str:
    """Normalizes a GN label into canonical `//pkg/path:target_name` form.

    Strips toolchain suffixes `(//build/toolchain:...)`, resolves relative
    package paths (`..`, `.`, shorthand `:foo`, or `//a/b` without a colon),
    and strips `.actual` subtarget suffixes.
    """
    label = label.split("(")[0].strip()
    if not label:
        return ""
    explicit_target: str | None = None
    if label.startswith(":"):
        pkg_part = current_pkg
        explicit_target = label[1:]
    elif not label.startswith("//"):
        if ":" in label:
            subpath, explicit_target = label.split(":", 1)
            pkg_part = f"{current_pkg}/{subpath}" if current_pkg else subpath
        else:
            pkg_part = f"{current_pkg}/{label}" if current_pkg else label
    elif ":" in label:
        pkg_part, explicit_target = label.split(":", 1)
    else:
        pkg_part = label

    norm_rel = os.path.normpath(pkg_part.lstrip("/")).lstrip("/")
    if norm_rel in ("", "."):
        norm_pkg = "//"
    else:
        norm_pkg = f"//{norm_rel}"

    target_part = (
        explicit_target
        if explicit_target is not None
        else norm_pkg.rstrip("/").split("/")[-1]
    )
    # GN SDK/Zircon wrapper templates (e.g. zx_library, sdk_source_set, fidl)
    # synthesize internal `.actual` subtargets that correspond to the base
    # target name in BUILD.bazel.
    if target_part.endswith(".actual"):
        target_part = target_part[: -len(".actual")]
    return f"{norm_pkg}:{target_part}"


def split_label(label: str) -> tuple[str, str]:
    """Splits a GN label into `(canonical_pkg, target_name)`."""
    norm = normalize_label(label)
    if not norm or ":" not in norm:
        return "", ""
    pkg, target = norm.split(":", 1)
    return pkg, target


@functools.lru_cache(maxsize=8)
def load_third_party_map(fuchsia_root: pathlib.Path) -> frozenset[str]:
    """Loads the set of normalized GN third-party target labels mapped in bazel2gn."""
    map_path = fuchsia_root / "build/tools/bazel2gn/third_party_target_map.json"
    if map_path.exists():
        with open(map_path) as f:
            data = json.load(f)
            return frozenset(
                normalize_label(v) for v in data.values() if normalize_label(v)
            )
    return frozenset()


def is_ignored_gn_target(label: str, from_pkg: str | None = None) -> bool:
    """Returns True if `label` is build-system plumbing or an out-of-scope E2E test.

    When `from_pkg` is outside `//zircon/kernel`, `//zircon/kernel` deps (from
    `if (is_kernel)` branches in dual-mode userland libraries) are ignored.
    When analyzing a package inside `//zircon/kernel`, real `//zircon/kernel`
    library/module dependencies are preserved while kernel switch/config
    plumbing (`//zircon/kernel/switch:`) remains ignored.
    """
    in_kernel_pkg = from_pkg is not None and (
        from_pkg == "//zircon/kernel" or from_pkg.startswith("//zircon/kernel/")
    )
    for prefix in IGNORED_GN_PREFIXES:
        if prefix == "//zircon/kernel" and in_kernel_pkg:
            if label.startswith("//zircon/kernel/switch:"):
                return True
            continue
        if label.startswith(prefix):
            return True
    for substr in IGNORED_GN_SUBSTRINGS:
        if substr in label:
            return True
    return False


_GN_VAR_INTERP_RE = re.compile(
    r"\$\{([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)?)\}"
    r"|\$([A-Za-z_][A-Za-z0-9_]*)"
)


@functools.lru_cache(maxsize=8)
def _find_gn_command(fuchsia_root: pathlib.Path) -> tuple[str, ...]:
    """Locates the `gn` command prefix for `gn format --dump-tree=json`."""
    env_gn = os.environ.get("GN_BIN")
    if env_gn:
        cand = pathlib.Path(env_gn)
        if cand.is_file():
            return (str(cand),)

    runtime_tools = os.environ.get("FX_RUNTIME_TOOLS_DIR")
    if runtime_tools:
        cand = pathlib.Path(runtime_tools) / "gn"
        if cand.is_file():
            return (str(cand),)

    # Staged test data when running under Bazel `host_py_test` / `fx test`.
    test_data_gn = pathlib.Path("test_data/gn/gn")
    if test_data_gn.is_file():
        return (str(test_data_gn.resolve()),)

    which_gn = shutil.which("gn")
    if which_gn:
        return (which_gn,)

    for root in (fuchsia_root, find_fuchsia_root()):
        for rel_fx in (".jiri_root/bin/fx", "scripts/fx"):
            cand = root / rel_fx
            if cand.is_file():
                return (str(cand), "gn")

    which_fx = shutil.which("fx")
    if which_fx:
        return (which_fx, "gn")

    raise FileNotFoundError(
        "Could not locate `gn` or `fx` (checked --gn-bin / $GN_BIN, "
        "$FX_RUNTIME_TOOLS_DIR/gn, test_data/gn/gn, and $PATH)."
    )


def _parse_gn_ast(
    fuchsia_root: pathlib.Path, build_gn_path: pathlib.Path
) -> dict[str, Any] | None:
    """Parses `build_gn_path` into a JSON AST via `gn format --dump-tree=json`."""
    gn_cmd = _find_gn_command(fuchsia_root)
    res = subprocess.run(
        [*gn_cmd, "format", "--dump-tree=json", str(build_gn_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    try:
        tree = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None
    return tree if isinstance(tree, dict) else None


def _substitute_gn_vars(
    text: str,
    var_strings: dict[str, str],
    var_scopes: dict[str, dict[str, Any]] | None = None,
) -> str:
    """Expands unambiguous `$var`, `${var}`, and `${scope.field}` interpolations."""
    if "$" not in text:
        return text
    cur = text
    for _ in range(3):
        if "$" not in cur:
            break

        def _replace(m: re.Match[str], source: str = cur) -> str:
            bs = 0
            i = m.start() - 1
            while i >= 0 and source[i] == "\\":
                bs += 1
                i -= 1
            if bs % 2 == 1:
                return m.group(0)
            braced = m.group(1)
            if braced is not None:
                if "." in braced:
                    scope_name, field = braced.split(".", 1)
                    val = (var_scopes or {}).get(scope_name, {}).get(field)
                    if isinstance(val, str):
                        return val
                if braced in var_strings:
                    return var_strings[braced]
                return m.group(0)
            ident = m.group(2)
            if ident in var_strings:
                return var_strings[ident]
            return m.group(0)

        nxt = _GN_VAR_INTERP_RE.sub(_replace, cur)
        if nxt == cur:
            break
        cur = nxt
    return cur


def _non_comment_children(node: dict[str, Any]) -> list[dict[str, Any]]:
    """Returns non-comment child AST nodes of `node`."""
    return [
        c for c in node.get("child", []) if c.get("type") != "BLOCK_COMMENT"
    ]


def _member_accessor_parts(node: dict[str, Any]) -> tuple[str, str] | None:
    """Returns `(base, field)` for a member `ACCESSOR` node (`base.field`), else `None`."""
    if node.get("type") != "ACCESSOR" or node.get("accessor_kind") != "member":
        return None
    base = node.get("value", "")
    children = _non_comment_children(node)
    if base and len(children) == 1 and children[0].get("type") == "IDENTIFIER":
        field = children[0].get("value", "")
        if field:
            return base, field
    return None


def _eval_gn_string_node(
    node: dict[str, Any],
    var_strings: dict[str, str],
    var_scopes: dict[str, dict[str, Any]],
) -> str | None:
    """Evaluates a simple GN string AST node (literals, vars, scope fields, `+`, builtins)."""
    ntype = node.get("type")
    if ntype == "LITERAL":
        raw = node.get("value", "")
        if len(raw) >= 2 and raw[0] == '"' and raw[-1] == '"':
            expanded = _substitute_gn_vars(raw[1:-1], var_strings, var_scopes)
            return re.sub(r'\\(["\\])', r"\1", expanded)
        return None

    if ntype == "IDENTIFIER":
        return var_strings.get(node.get("value", ""))

    if ntype == "ACCESSOR":
        parts = _member_accessor_parts(node)
        if parts is not None:
            val = var_scopes.get(parts[0], {}).get(parts[1])
            return val if isinstance(val, str) else None
        return None

    if ntype == "BINARY" and node.get("value") == "+":
        children = _non_comment_children(node)
        if len(children) == 2:
            left = _eval_gn_string_node(children[0], var_strings, var_scopes)
            right = _eval_gn_string_node(children[1], var_strings, var_scopes)
            if left is not None and right is not None:
                return left + right
        return None

    if ntype == "FUNCTION":
        func_name = node.get("value", "")
        children = _non_comment_children(node)
        if not children or children[0].get("type") != "LIST":
            return None
        args = _non_comment_children(children[0])
        if func_name == "get_path_info" and len(args) == 2:
            arg_val = _eval_gn_string_node(args[0], var_strings, var_scopes)
            kind_val = _eval_gn_string_node(args[1], var_strings, var_scopes)
            if arg_val is not None and "$" not in arg_val and kind_val:
                if kind_val == "name":
                    return posixpath.splitext(posixpath.basename(arg_val))[0]
                if kind_val == "file":
                    return posixpath.basename(arg_val)
                if kind_val == "dir":
                    return posixpath.dirname(arg_val) or "."
                if kind_val == "extension":
                    return posixpath.splitext(arg_val)[1].lstrip(".")
        elif func_name == "string_replace" and len(args) == 3:
            src_val = _eval_gn_string_node(args[0], var_strings, var_scopes)
            old_val = _eval_gn_string_node(args[1], var_strings, var_scopes)
            new_val = _eval_gn_string_node(args[2], var_strings, var_scopes)
            if (
                src_val is not None
                and old_val is not None
                and new_val is not None
                and "$" not in src_val
                and "$" not in old_val
                and "$" not in new_val
            ):
                return src_val.replace(old_val, new_val)
        return None

    return None


def _is_gn_list_node(node: dict[str, Any], scope: _GnScope) -> bool:
    """Returns True if `node` represents a GN list or scope-list expression."""
    ntype = node.get("type")
    if ntype == "LIST":
        return True
    if ntype == "BINARY" and node.get("value") in ("+", "-"):
        children = _non_comment_children(node)
        return any(_is_gn_list_node(c, scope) for c in children)
    if ntype == "IDENTIFIER":
        name = node.get("value", "")
        return name in scope.var_lists or name in scope.var_scope_lists
    if ntype == "ACCESSOR":
        parts = _member_accessor_parts(node)
        if parts is not None:
            flat = f"{parts[0]}.{parts[1]}"
            if flat in scope.var_lists or flat in scope.var_scope_lists:
                return True
            return isinstance(
                scope.var_scopes.get(parts[0], {}).get(parts[1]), list
            )
    return False


def _parse_gn_scope_block(
    block_node: dict[str, Any], scope: _GnScope
) -> dict[str, Any]:
    """Parses a GN scope literal `BLOCK` (`{ k = "v", deps = [...] }`) into field values."""
    fields: dict[str, Any] = {}
    unambig = scope.unambiguous_strings()
    for stmt in _non_comment_children(block_node):
        if stmt.get("type") != "BINARY":
            continue
        op = stmt.get("value")
        if op not in ("=", "+="):
            continue
        children = _non_comment_children(stmt)
        if len(children) != 2 or children[0].get("type") != "IDENTIFIER":
            continue
        field_name = children[0].get("value", "")
        rhs = children[1]
        if _is_gn_list_node(rhs, scope) or op == "+=":
            str_items, _ = _extract_gn_list_or_scopes_node(rhs, scope)
            if op == "+=" and isinstance(fields.get(field_name), list):
                fields[field_name].extend(str_items)
            else:
                fields[field_name] = list(str_items)
        else:
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None:
                fields[field_name] = sval
            elif rhs.get("type") == "LITERAL":
                raw = rhs.get("value", "")
                if raw:
                    fields[field_name] = raw
    return fields


def _extract_gn_list_or_scopes_node(
    node: dict[str, Any], scope: _GnScope
) -> tuple[list[str], list[dict[str, Any]]]:
    """Extracts string items and/or scope dicts from a GN list AST node."""
    ntype = node.get("type")
    if ntype == "BINARY":
        op = node.get("value")
        children = _non_comment_children(node)
        if len(children) == 2 and op in ("+", "-"):
            l_strs, l_scopes = _extract_gn_list_or_scopes_node(
                children[0], scope
            )
            r_strs, r_scopes = _extract_gn_list_or_scopes_node(
                children[1], scope
            )
            if op == "+":
                return l_strs + r_strs, l_scopes + r_scopes
            rem = set(r_strs)
            return [s for s in l_strs if s not in rem], l_scopes
        return [], []

    if ntype == "LIST":
        unambig = scope.unambiguous_strings()
        str_items: list[str] = []
        scope_items: list[dict[str, Any]] = []
        for elem in _non_comment_children(node):
            if elem.get("type") == "BLOCK":
                scope_items.append(_parse_gn_scope_block(elem, scope))
            else:
                sval = _eval_gn_string_node(elem, unambig, scope.var_scopes)
                if sval is not None:
                    str_items.append(sval)
        return str_items, scope_items

    if ntype == "IDENTIFIER":
        name = node.get("value", "")
        return (
            list(scope.var_lists.get(name, [])),
            list(scope.var_scope_lists.get(name, [])),
        )

    if ntype == "ACCESSOR":
        parts = _member_accessor_parts(node)
        if parts is not None:
            flat = f"{parts[0]}.{parts[1]}"
            if flat in scope.var_lists or flat in scope.var_scope_lists:
                return (
                    list(scope.var_lists.get(flat, [])),
                    list(scope.var_scope_lists.get(flat, [])),
                )
            field_val = scope.var_scopes.get(parts[0], {}).get(parts[1])
            if isinstance(field_val, list):
                return [v for v in field_val if isinstance(v, str)], []

    return [], []


@dataclasses.dataclass
class _GnScope:
    """Tracks GN variables (string candidates, lists, scope lists, and loop scopes)."""

    var_lists: dict[str, list[str]]
    var_scope_lists: dict[str, list[dict[str, Any]]]
    var_string_candidates: dict[str, set[str] | None]
    var_scopes: dict[str, dict[str, Any]]

    @classmethod
    def root_scope(cls) -> _GnScope:
        return cls(
            var_lists={},
            var_scope_lists={},
            var_string_candidates={
                k: {v} for k, v in GN_DEFAULT_STRING_VARS.items()
            },
            var_scopes={},
        )

    def copy(self) -> _GnScope:
        return _GnScope(
            var_lists={k: list(v) for k, v in self.var_lists.items()},
            var_scope_lists={
                k: list(v) for k, v in self.var_scope_lists.items()
            },
            var_string_candidates={
                k: (set(v) if v is not None else None)
                for k, v in self.var_string_candidates.items()
            },
            var_scopes={k: dict(v) for k, v in self.var_scopes.items()},
        )

    def unambiguous_strings(self) -> dict[str, str]:
        return {
            k: next(iter(v))
            for k, v in self.var_string_candidates.items()
            if v is not None and len(v) == 1
        }

    def bind_string(self, name: str, value: str) -> None:
        self.var_string_candidates[name] = {value}
        self.var_scopes.pop(name, None)

    def bind_unknown_string(self, name: str) -> None:
        self.var_string_candidates[name] = None
        self.var_scopes.pop(name, None)

    def bind_scope(self, name: str, fields: dict[str, Any]) -> None:
        self.var_scopes[name] = dict(fields)
        self.var_string_candidates.pop(name, None)
        for field_name, field_val in fields.items():
            if isinstance(field_val, list):
                self.var_lists[f"{name}.{field_name}"] = [
                    v for v in field_val if isinstance(v, str)
                ]

    def assign_node(self, lhs: str, op: str, rhs_node: dict[str, Any]) -> None:
        """Applies a GN AST assignment `lhs (=|+=|-=) rhs_node` to this scope."""
        if op == "-=":
            if lhs in self.var_lists:
                rem_strs, _ = _extract_gn_list_or_scopes_node(rhs_node, self)
                rem_set = set(rem_strs)
                self.var_lists[lhs] = [
                    x for x in self.var_lists[lhs] if x not in rem_set
                ]
            return

        if op == "+=" or _is_gn_list_node(rhs_node, self):
            str_items, scope_items = _extract_gn_list_or_scopes_node(
                rhs_node, self
            )
            if op == "+=":
                if str_items:
                    self.var_lists.setdefault(lhs, []).extend(str_items)
                if scope_items:
                    self.var_scope_lists.setdefault(lhs, []).extend(scope_items)
            else:
                if scope_items:
                    self.var_scope_lists[lhs] = list(scope_items)
                    self.var_lists.pop(lhs, None)
                else:
                    self.var_lists[lhs] = list(str_items)
                    self.var_scope_lists.pop(lhs, None)
            self.var_string_candidates[lhs] = None
            return

        if rhs_node.get("type") == "BLOCK":
            self.bind_scope(lhs, _parse_gn_scope_block(rhs_node, self))
            return

        sval = _eval_gn_string_node(
            rhs_node, self.unambiguous_strings(), self.var_scopes
        )
        if sval is not None:
            self.bind_string(lhs, sval)
        else:
            self.bind_unknown_string(lhs)

    def merge_branches(self, branches: list[_GnScope], has_else: bool) -> None:
        """Merges variable states from an `if / else if / else` chain into `self`."""
        all_str_keys: set[str] = set(self.var_string_candidates.keys())
        for br in branches:
            all_str_keys.update(br.var_string_candidates.keys())

        merged_strings: dict[str, set[str] | None] = {}
        for k in all_str_keys:
            candidates: set[str] = set()
            is_unknown = False
            if not has_else and k in self.var_string_candidates:
                base_val = self.var_string_candidates[k]
                if base_val is None:
                    is_unknown = True
                else:
                    candidates.update(base_val)
            for br in branches:
                if k not in br.var_string_candidates:
                    continue
                bval = br.var_string_candidates[k]
                if bval is None:
                    is_unknown = True
                else:
                    candidates.update(bval)
            if is_unknown:
                merged_strings[k] = None
            elif candidates:
                merged_strings[k] = candidates
        self.var_string_candidates = merged_strings

        for br in branches:
            for k, items in br.var_lists.items():
                existing = self.var_lists.setdefault(k, [])
                for item in items:
                    if item not in existing:
                        existing.append(item)
            for k, sitems in br.var_scope_lists.items():
                existing_s = self.var_scope_lists.setdefault(k, [])
                for sitem in sitems:
                    if sitem not in existing_s:
                        existing_s.append(sitem)


def _is_ignored_unresolved_dep(raw_label: str) -> bool:
    """Returns True if an unresolved `$var` dep matches ignored GN prefixes/substrings."""
    for prefix in IGNORED_GN_PREFIXES:
        if raw_label.startswith(prefix):
            return True
    for substr in IGNORED_GN_SUBSTRINGS:
        if substr in raw_label:
            return True
    return False


def _is_build_dir_path(raw_path: str) -> bool:
    """Returns True if `raw_path` starts with a GN build-output directory variable."""
    for v in GN_BUILD_DIR_VARS:
        if raw_path.startswith((f"${v}", f"${{{v}}}")):
            return True
    return False


def _resolve_gn_dep_items(
    raw_items: list[str],
    var_strings: dict[str, str],
    var_scopes: dict[str, dict[str, Any]],
    pkg: str,
    require_label_shape: bool = False,
) -> tuple[set[str], set[str]]:
    """Resolves GN dep strings into `(normalized_deps, unresolved_interpolated_deps)`."""
    resolved_deps: set[str] = set()
    unresolved_deps: set[str] = set()
    for raw in raw_items:
        label_part = raw.split("(", 1)[0].strip()
        if not label_part:
            continue
        expanded = _substitute_gn_vars(label_part, var_strings, var_scopes)
        if require_label_shape and (
            _is_build_dir_path(expanded)
            or not (expanded.startswith((":", "//", "$")) or ":" in expanded)
        ):
            continue
        if "$" in expanded:
            if not _is_ignored_unresolved_dep(expanded):
                unresolved_deps.add(expanded)
            continue
        norm = normalize_label(expanded, pkg)
        if norm and not is_ignored_gn_target(norm, from_pkg=pkg):
            resolved_deps.add(norm)
    return resolved_deps, unresolved_deps


def _resolve_cross_package_source_dep(
    fuchsia_root: pathlib.Path, raw_path: str, pkg: str
) -> str | None:
    """Returns the cross-package file label (e.g. `//pkg:file.py`) if `raw_path` crosses packages."""
    cleaned = raw_path.strip()
    if not cleaned or "$" in cleaned:
        return None
    if cleaned.startswith("//"):
        rel_file = posixpath.normpath(cleaned[2:])
    else:
        rel_pkg = pkg.lstrip("/")
        joined = f"{rel_pkg}/{cleaned}" if rel_pkg else cleaned
        rel_file = posixpath.normpath(joined)
    if not rel_file or rel_file.startswith("..") or rel_file == ".":
        return None

    parent = posixpath.dirname(rel_file)
    owner_rel: str | None = None
    curr = parent
    while curr and curr != ".":
        if (fuchsia_root / curr / "BUILD.gn").is_file() or (
            fuchsia_root / curr / "BUILD.bazel"
        ).is_file():
            owner_rel = curr
            break
        next_curr = posixpath.dirname(curr)
        if next_curr == curr:
            break
        curr = next_curr

    if owner_rel is None:
        owner_rel = parent

    owner_pkg = "//" if owner_rel in ("", ".") else f"//{owner_rel}"
    if owner_pkg == pkg or owner_pkg == "//":
        return None
    file_rel = posixpath.relpath(rel_file, owner_rel)
    if not file_rel or file_rel.startswith(".."):
        return None
    label = f"{owner_pkg}:{file_rel}"
    if not is_ignored_gn_target(label, from_pkg=pkg):
        return label
    return None


@dataclasses.dataclass
class _TargetBodyAccum:
    """Accumulates attributes extracted while walking a GN target body."""

    deps: set[str] = dataclasses.field(default_factory=set)
    test_deps: set[str] = dataclasses.field(default_factory=set)
    unresolved_deps: set[str] = dataclasses.field(default_factory=set)
    unresolved_test_deps: set[str] = dataclasses.field(default_factory=set)
    args_deps: set[str] = dataclasses.field(default_factory=set)
    plugin_deps: set[str] = dataclasses.field(default_factory=set)
    alt_names: set[str] = dataclasses.field(default_factory=set)
    sources: set[str] = dataclasses.field(default_factory=set)
    with_unit_tests: bool = False


def _flatten_condition(
    cond_node: dict[str, Any],
) -> tuple[list[dict[str, Any]], bool]:
    """Flattens nested GN `CONDITION` AST nodes into `(branch_blocks, has_else)`."""
    blocks: list[dict[str, Any]] = []
    has_else = False
    cur: dict[str, Any] | None = cond_node
    while cur is not None and cur.get("type") == "CONDITION":
        children = _non_comment_children(cur)
        if len(children) >= 2 and children[1].get("type") == "BLOCK":
            blocks.append(children[1])
        if len(children) >= 3:
            else_node = children[2]
            if else_node.get("type") == "CONDITION":
                cur = else_node
                continue
            if else_node.get("type") == "BLOCK":
                blocks.append(else_node)
                has_else = True
        cur = None
    return blocks, has_else


def _run_foreach_node(
    func_node: dict[str, Any],
    scope: _GnScope,
    on_body: Callable[[dict[str, Any], _GnScope, bool], None],
) -> None:
    """Expands a GN `foreach(loop_var, iter_expr) { body }` AST node."""
    children = _non_comment_children(func_node)
    if (
        len(children) < 2
        or children[0].get("type") != "LIST"
        or children[-1].get("type") != "BLOCK"
    ):
        return
    args = _non_comment_children(children[0])
    if len(args) != 2 or args[0].get("type") != "IDENTIFIER":
        return
    loop_var = args[0].get("value", "")
    iter_node = args[1]
    body_block = children[-1]
    str_items, scope_items = _extract_gn_list_or_scopes_node(iter_node, scope)

    def _run_iter(iter_scope: _GnScope, is_dynamic: bool) -> None:
        base_lens = {k: len(v) for k, v in scope.var_lists.items()}
        on_body(body_block, iter_scope, is_dynamic)
        for k, base_len in base_lens.items():
            extra = iter_scope.var_lists.get(k, [])[base_len:]
            if extra:
                scope.var_lists[k].extend(extra)

    if scope_items:
        for sc_dict in scope_items:
            iter_scope = scope.copy()
            iter_scope.bind_scope(loop_var, sc_dict)
            _run_iter(iter_scope, False)
    elif str_items:
        for s_val in str_items:
            iter_scope = scope.copy()
            iter_scope.bind_string(loop_var, s_val)
            _run_iter(iter_scope, False)
    else:
        iter_scope = scope.copy()
        iter_scope.bind_unknown_string(loop_var)
        _run_iter(iter_scope, True)


def _scan_target_body_node(
    block_node: dict[str, Any],
    scope: _GnScope,
    accum: _TargetBodyAccum,
    fuchsia_root: pathlib.Path,
    pkg: str,
    rule_type: str,
    depth: int = 0,
) -> None:
    """Walks a GN target body `BLOCK` AST node, expanding `if`/`else`/`foreach` and deps."""
    if depth > 8:
        return
    for stmt in _non_comment_children(block_node):
        stype = stmt.get("type")
        if stype == "CONDITION":
            branch_blocks, has_else = _flatten_condition(stmt)
            branch_scopes: list[_GnScope] = []
            for br_block in branch_blocks:
                br_scope = scope.copy()
                _scan_target_body_node(
                    br_block,
                    br_scope,
                    accum,
                    fuchsia_root,
                    pkg,
                    rule_type,
                    depth + 1,
                )
                branch_scopes.append(br_scope)
            scope.merge_branches(branch_scopes, has_else=has_else)
            continue

        if stype == "FUNCTION" and stmt.get("value") == "foreach":
            _run_foreach_node(
                stmt,
                scope,
                lambda lb, sc, _dyn: _scan_target_body_node(
                    lb, sc, accum, fuchsia_root, pkg, rule_type, depth + 1
                ),
            )
            continue

        if stype != "BINARY":
            continue
        op = stmt.get("value")
        if op not in ("=", "+=", "-="):
            continue
        children = _non_comment_children(stmt)
        if len(children) != 2 or children[0].get("type") != "IDENTIFIER":
            continue
        lhs = children[0].get("value", "")
        rhs = children[1]

        if op == "-=":
            if lhs not in GN_RESERVED_LIST_ATTRS:
                scope.assign_node(lhs, op, rhs)
            continue

        unambig = scope.unambiguous_strings()

        if lhs in GN_PROD_DEP_ATTRS:
            str_items, _ = _extract_gn_list_or_scopes_node(rhs, scope)
            deps, unres = _resolve_gn_dep_items(
                str_items, unambig, scope.var_scopes, pkg
            )
            accum.deps.update(deps)
            accum.unresolved_deps.update(unres)
            if lhs == "args_deps":
                accum.args_deps.update(deps)
            elif lhs == "plugin_deps":
                accum.plugin_deps.update(deps)
        elif lhs in GN_TEST_DEP_ATTRS:
            str_items, _ = _extract_gn_list_or_scopes_node(rhs, scope)
            tdeps, tunres = _resolve_gn_dep_items(
                str_items, unambig, scope.var_scopes, pkg
            )
            accum.test_deps.update(tdeps)
            accum.unresolved_test_deps.update(tunres)
        elif lhs == "driver_components":
            str_items, _ = _extract_gn_list_or_scopes_node(rhs, scope)
            deps, unres = _resolve_gn_dep_items(
                str_items,
                unambig,
                scope.var_scopes,
                pkg,
                require_label_shape=(rule_type != "fuchsia_driver_package"),
            )
            accum.deps.update(deps)
            accum.unresolved_deps.update(unres)
        elif lhs == "sources":
            str_items, _ = _extract_gn_list_or_scopes_node(rhs, scope)
            # host_test_data rules that copy "${icu_root}/common/icudtl.dat" via
            # `sources` (without a `deps` entry) implicitly depend on ICU data.
            if rule_type == "host_test_data" and any(
                "${icu_root}" in s or "//third_party/icu/default" in s
                for s in str_items
            ):
                accum.deps.add("//third_party/icu/default:icudata")
            accum.sources.update(s for s in str_items if not s.startswith("$"))
        elif lhs == "binary":
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None:
                deps, unres = _resolve_gn_dep_items(
                    [sval],
                    unambig,
                    scope.var_scopes,
                    pkg,
                    require_label_shape=(rule_type != "install_python_tool"),
                )
                accum.deps.update(deps)
                accum.unresolved_deps.update(unres)
        elif lhs == "main_source":
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None:
                if "$" in sval:
                    if not _is_build_dir_path(sval) and "/" in sval:
                        if not _is_ignored_unresolved_dep(sval):
                            accum.unresolved_deps.add(sval)
                else:
                    cross_dep = _resolve_cross_package_source_dep(
                        fuchsia_root, sval, pkg
                    )
                    if cross_dep:
                        accum.deps.add(cross_dep)
                    else:
                        accum.sources.add(sval)
        elif (
            lhs == "package" and rule_type == "export_fuchsia_package_to_bazel"
        ):
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None:
                deps, unres = _resolve_gn_dep_items(
                    [sval], unambig, scope.var_scopes, pkg
                )
                accum.deps.update(deps)
                accum.unresolved_deps.update(unres)
        elif lhs == "generator" and rule_type in (
            "bazel_input_file",
            "bazel_input_directory",
        ):
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None:
                deps, unres = _resolve_gn_dep_items(
                    [sval], unambig, scope.var_scopes, pkg
                )
                accum.deps.update(deps)
                accum.unresolved_deps.update(unres)
        elif lhs in ("output_name", "name", "bazel_target"):
            sval = _eval_gn_string_node(rhs, unambig, scope.var_scopes)
            if sval is not None and "$" not in sval:
                raw_alt = sval.split(":")[-1]
                if raw_alt:
                    accum.alt_names.add(raw_alt)
        elif lhs == "with_unit_tests":
            if rhs.get("type") == "LITERAL" and rhs.get("value") == "true":
                accum.with_unit_tests = True
        elif lhs not in GN_RESERVED_LIST_ATTRS:
            scope.assign_node(lhs, op, rhs)


def _record_gn_target_node(
    results: dict[str, dict[str, Any]],
    fuchsia_root: pathlib.Path,
    pkg: str,
    rule_type: str,
    target_name: str,
    body_block: dict[str, Any],
    scope: _GnScope,
    is_placeholder: bool = False,
) -> None:
    """Extracts deps/metadata for a single GN target AST node and records it in `results`."""
    target_scope = scope.copy()
    if not is_placeholder:
        target_scope.bind_string("target_name", target_name)

    accum = _TargetBodyAccum(
        deps=set(IMPLICIT_TEMPLATE_DEPS.get(rule_type, []))
    )
    _scan_target_body_node(
        body_block, target_scope, accum, fuchsia_root, pkg, rule_type
    )

    full_label = f"{pkg}:{target_name}"
    accum.deps.discard(full_label)
    accum.test_deps.discard(full_label)
    is_test = (
        rule_type in GN_TEST_RULE_TYPES or target_name in GN_TEST_TARGET_NAMES
    )
    if full_label in results:
        existing = results[full_label]
        # The same name can legitimately appear more than once when a
        # target is defined in mutually exclusive `if/else` branches (same
        # rule type, or a concrete rule on one side and a `group` stub on
        # the other). Different wrapper templates can also reuse a name
        # argument while generating *different* labels, e.g. in
        # //src/storage/fxfs/BUILD.gn `rustc_binary("fxfs")`,
        # `fs_test_config("fxfs")` and `fs_test_suite("fxfs")`. Merging
        # those would attach test-suite deps to the binary and create false
        # cycles, so only merge in the if/else cases and otherwise keep the
        # first concrete definition.
        existing_type = existing["rule_type"]
        if existing_type == "group" and rule_type != "group":
            existing["rule_type"] = rule_type
        elif not (
            existing_type == rule_type or "group" in (existing_type, rule_type)
        ):
            return
        existing["deps"].update(accum.deps)
        existing["test_deps"].update(accum.test_deps)
        existing["unresolved_deps"].update(accum.unresolved_deps)
        existing["unresolved_test_deps"].update(accum.unresolved_test_deps)
        existing["alt_names"].update(accum.alt_names)
        existing["sources"].update(accum.sources)
        existing["with_unit_tests"] = (
            existing["with_unit_tests"] or accum.with_unit_tests
        )
        existing["is_test"] = existing["is_test"] or is_test
    else:
        results[full_label] = {
            "rule_type": rule_type,
            "target_name": target_name,
            "deps": accum.deps,
            "test_deps": accum.test_deps,
            "unresolved_deps": accum.unresolved_deps,
            "unresolved_test_deps": accum.unresolved_test_deps,
            "alt_names": accum.alt_names,
            "sources": accum.sources,
            "with_unit_tests": accum.with_unit_tests,
            "is_test": is_test,
            "is_foreach_placeholder": is_placeholder,
        }

    # `ffx_plugin("foo")` (//src/developer/ffx/build/ffx_plugin.gni) also
    # generates a standalone `rustc_library("foo_args")` built only from
    # `args_deps` (plus `<d>_args` for each `plugin_deps` entry). Other
    # crates often depend on just `:foo_args`, so model it as its own node:
    # aliasing it to the whole plugin would add the plugin's deps and can
    # create false cycles (e.g. `target_formatter` -> `ffx_list_args`).
    if rule_type == "ffx_plugin" and not is_placeholder:
        args_label = f"{full_label}_args"
        if args_label not in results:
            args_deps = set(accum.args_deps) | {
                f"{d}_args" for d in accum.plugin_deps
            }
            results[args_label] = {
                "rule_type": "rustc_library",
                "target_name": f"{target_name}_args",
                "deps": args_deps,
                "test_deps": set(),
                "unresolved_deps": set(),
                "unresolved_test_deps": set(),
                "alt_names": set(),
                "sources": set(),
                "with_unit_tests": False,
                "is_test": False,
                "is_foreach_placeholder": False,
            }


def _scan_gn_block_node(
    block_node: dict[str, Any],
    scope: _GnScope,
    results: dict[str, dict[str, Any]],
    fuchsia_root: pathlib.Path,
    pkg: str,
    in_dynamic_foreach: bool = False,
    depth: int = 0,
) -> None:
    """Recursively walks a GN `BLOCK` AST node, extracting variables, loops, and targets."""
    if depth > 8:
        return
    for stmt in _non_comment_children(block_node):
        stype = stmt.get("type")
        if stype == "CONDITION":
            branch_blocks, has_else = _flatten_condition(stmt)
            branch_scopes: list[_GnScope] = []
            for br_block in branch_blocks:
                br_scope = scope.copy()
                _scan_gn_block_node(
                    br_block,
                    br_scope,
                    results,
                    fuchsia_root,
                    pkg,
                    in_dynamic_foreach=in_dynamic_foreach,
                    depth=depth + 1,
                )
                branch_scopes.append(br_scope)
            scope.merge_branches(branch_scopes, has_else=has_else)
            continue

        if stype == "FUNCTION":
            func_name = stmt.get("value", "")
            children = _non_comment_children(stmt)
            if (
                len(children) < 2
                or children[0].get("type") != "LIST"
                or children[-1].get("type") != "BLOCK"
            ):
                continue
            if func_name == "foreach":
                _run_foreach_node(
                    stmt,
                    scope,
                    lambda lb, sc, is_dyn: _scan_gn_block_node(
                        lb,
                        sc,
                        results,
                        fuchsia_root,
                        pkg,
                        in_dynamic_foreach=in_dynamic_foreach or is_dyn,
                        depth=depth + 1,
                    ),
                )
                continue
            if func_name in GN_NON_TARGET_BLOCKS:
                continue

            args = _non_comment_children(children[0])
            body_block = children[-1]
            unambig = scope.unambiguous_strings()

            if func_name == "target":
                if len(args) < 2:
                    continue
                resolved_rule = _eval_gn_string_node(
                    args[0], unambig, scope.var_scopes
                )
                rule_type = (
                    resolved_rule.strip()
                    if (
                        resolved_rule is not None
                        and "$" not in resolved_rule
                        and resolved_rule.strip()
                    )
                    else "target"
                )
                name_node: dict[str, Any] | None = args[1]
            else:
                rule_type = func_name
                name_node = args[0] if args else None

            resolved_name = (
                _eval_gn_string_node(name_node, unambig, scope.var_scopes)
                if name_node is not None
                else None
            )
            if (
                resolved_name is not None
                and "$" not in resolved_name
                and resolved_name.strip()
            ):
                target_name = resolved_name.strip()
                is_placeholder = False
            else:
                prefix = "__foreach_" if in_dynamic_foreach else "__dynamic_"
                base_name = f"{prefix}{rule_type}"
                target_name = base_name
                suffix_idx = 2
                while f"{pkg}:{target_name}" in results:
                    target_name = f"{base_name}_{suffix_idx}"
                    suffix_idx += 1
                is_placeholder = True

            _record_gn_target_node(
                results,
                fuchsia_root,
                pkg,
                rule_type,
                target_name,
                body_block,
                scope,
                is_placeholder=is_placeholder,
            )
            continue

        if stype == "BINARY" and stmt.get("value") in ("=", "+=", "-="):
            children = _non_comment_children(stmt)
            if len(children) == 2 and children[0].get("type") == "IDENTIFIER":
                scope.assign_node(
                    children[0].get("value", ""),
                    stmt["value"],
                    children[1],
                )


@functools.lru_cache(maxsize=512)
def parse_build_gn_targets_and_tests(
    fuchsia_root: pathlib.Path, pkg: str
) -> dict[str, dict[str, Any]]:
    """Parses <pkg>/BUILD.gn via `gn format --dump-tree=json` to extract targets and deps."""
    rel_dir = pkg.lstrip("/")
    build_gn_path = fuchsia_root / rel_dir / "BUILD.gn"
    results: dict[str, dict[str, Any]] = {}
    if not build_gn_path.exists():
        return results

    tree = _parse_gn_ast(fuchsia_root, build_gn_path)
    if tree is None:
        return results

    root_scope = _GnScope.root_scope()
    _scan_gn_block_node(tree, root_scope, results, fuchsia_root, pkg)

    # Resolve implicit `:<name>_test` subtargets generated by `with_unit_tests = true`
    implicit_test_map: dict[str, str] = {}
    for full_label, info in results.items():
        if info["with_unit_tests"]:
            implicit_test_label = f"{full_label}_test"
            if implicit_test_label not in results:
                implicit_test_map[implicit_test_label] = full_label

    if implicit_test_map:
        for full_label, info in results.items():
            info["deps"] = {
                implicit_test_map.get(d, d)
                for d in info["deps"]
                if implicit_test_map.get(d, d) != full_label
            }
            info["test_deps"] = {
                implicit_test_map.get(d, d)
                for d in info["test_deps"]
                if implicit_test_map.get(d, d) != full_label
            }

    return results


# Characters that GN templates use to join an invocation name with a generated
# subtarget suffix (e.g. `foo_rust`, `foo-component`, `foo.actual`).
GENERATED_SUBTARGET_SEPARATORS = ("_", "-", ".")


def resolve_generated_subtarget(
    label: str, pkg_targets: dict[str, dict[str, Any]]
) -> str:
    """Maps a template-generated subtarget label onto its defining invocation.

    GN templates synthesize labels that never appear literally in BUILD.gn,
    e.g. `fidl("foo")` -> `:foo_rust` / `:foo_cpp` / `:foo_banjo_c`,
    `ffx_plugin("foo")` -> `:foo_tests` / `:foo_args`, or
    `rustc_library("foo") { with_unit_tests = true }` -> `:foo_test`.
    Without this mapping such labels become edge-less leaf nodes that lose the
    template's deps. If `label` is not defined in `pkg_targets`, returns the
    defined target in the same package whose name is the longest prefix of
    `label`'s name followed by a separator; otherwise returns `label` unchanged.
    """
    if label in pkg_targets:
        return label
    pkg, target = split_label(label)
    # File labels (such as cross-package `main_source` references like
    # `//build/fidl:gen_fidldocs.py` or `sub/file.py`) are not GN-generated
    # subtargets and must not collapse onto a prefix-matching target name.
    if "/" in target or target.endswith(".py"):
        return label
    best_label, best_len = label, 0
    for cand_label, info in pkg_targets.items():
        if info.get("is_foreach_placeholder"):
            continue
        name = info["target_name"]
        if (
            len(name) > best_len
            and len(target) > len(name)
            and target.startswith(name)
            and target[len(name)] in GENERATED_SUBTARGET_SEPARATORS
            and cand_label.startswith(f"{pkg}:")
        ):
            best_label, best_len = cand_label, len(name)
    return best_label


@dataclasses.dataclass(frozen=True)
class BazelTargetInfo:
    """Parsed classification of a single named target in BUILD.bazel."""

    name: str
    rule_name: str
    exported_rule: str
    load_module: str | None
    kind: str  # "platform", "gn_targets_bridge", or "sdk"
    has_unit_tests: bool = False


@dataclasses.dataclass(frozen=True)
class BazelFileInfo:
    """Parsed target and SDK/bridge metadata for a BUILD.bazel file."""

    targets: dict[str, BazelTargetInfo]
    loads_sdk: bool
    has_gn_targets_bridge: bool
    has_sdk_targets: bool
    has_platform_targets: bool
    has_unit_tests_attr: bool
    exported_files: frozenset[str] = frozenset()

    @property
    def is_bridge_or_sdk_only(self) -> bool:
        """True if this BUILD.bazel only wraps @gn_targets// or uses SDK rules."""
        return (
            self.has_gn_targets_bridge or self.loads_sdk or self.has_sdk_targets
        ) and not self.has_platform_targets


def _normalize_repo_prefix(label: str) -> str:
    """Normalizes Bzlmod canonical `@@repo//` and main-repo `@@//` prefixes."""
    if label.startswith("@@//"):
        return label[2:]
    if label.startswith("@//"):
        return label[1:]
    if label.startswith("@@"):
        return label[1:]
    return label


def _is_sdk_load_module(module_label: str | None) -> bool:
    """Returns True if `module_label` loads Fuchsia Bazel SDK rules."""
    if not module_label:
        return False
    norm = _normalize_repo_prefix(module_label)
    return norm.startswith(SDK_LOAD_PREFIXES)


def _expr_has_gn_targets_ref(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str] = frozenset(),
) -> bool:
    """Returns True if `expr` references `@gn_targets//` directly or via a variable."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        return _normalize_repo_prefix(expr.value).startswith(
            GN_TARGETS_REPO_PREFIX
        )
    if isinstance(expr, ast.Name):
        if expr.id in var_exprs and expr.id not in seen_vars:
            return _expr_has_gn_targets_ref(
                var_exprs[expr.id], var_exprs, seen_vars | {expr.id}
            )
        return False
    for child in ast.iter_child_nodes(expr):
        if isinstance(child, ast.expr) and _expr_has_gn_targets_ref(
            child, var_exprs, seen_vars
        ):
            return True
    return False


def _resolve_var_expr(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str],
) -> tuple[ast.expr, frozenset[str]]:
    """Follows top-level `ast.Name` references in `var_exprs` with cycle protection."""
    while (
        isinstance(expr, ast.Name)
        and expr.id in var_exprs
        and expr.id not in seen_vars
    ):
        seen_vars = seen_vars | {expr.id}
        expr = var_exprs[expr.id]
    return expr, seen_vars


def _resolve_select_dict(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str],
) -> tuple[ast.Dict | None, frozenset[str]]:
    """Resolves a `select(...)` argument (literal dict, variable, or `|` union) to `ast.Dict`."""
    resolved, next_seen = _resolve_var_expr(expr, var_exprs, seen_vars)
    if isinstance(resolved, ast.Dict):
        return resolved, next_seen
    if isinstance(resolved, ast.BinOp) and isinstance(resolved.op, ast.BitOr):
        left_dict, left_seen = _resolve_select_dict(
            resolved.left, var_exprs, next_seen
        )
        right_dict, right_seen = _resolve_select_dict(
            resolved.right, var_exprs, left_seen
        )
        if left_dict is not None and right_dict is not None:
            return (
                ast.Dict(
                    keys=list(left_dict.keys) + list(right_dict.keys),
                    values=list(left_dict.values) + list(right_dict.values),
                ),
                right_seen,
            )
    return None, next_seen


def _select_dict_branch_info(
    dict_node: ast.Dict,
) -> tuple[tuple[str | None, ...], frozenset[str], bool]:
    """Returns `(normalized_keys, skip_keys, is_dual_mode_platform)` for a `select()` dict."""
    normalized_keys = tuple(
        _normalize_repo_prefix(key_node.value)
        if isinstance(key_node, ast.Constant)
        and isinstance(key_node.value, str)
        else None
        for key_node in dict_node.keys
    )
    has_platform_branch = _IS_FUCHSIA_PLATFORM_CONDITION in normalized_keys
    has_sdk_rules_branch = (
        _IS_FUCHSIA_WITH_SDK_RULES_CONDITION in normalized_keys
    )
    has_fuchsia_os_branch = _FUCHSIA_OS_CONDITION in normalized_keys
    has_default_branch = _CONDITIONS_DEFAULT in normalized_keys

    if has_platform_branch:
        return (
            normalized_keys,
            frozenset(
                (
                    _IS_FUCHSIA_WITH_SDK_RULES_CONDITION,
                    _FUCHSIA_OS_CONDITION,
                    _CONDITIONS_DEFAULT,
                )
            ),
            True,
        )
    if has_sdk_rules_branch and (has_default_branch or has_fuchsia_os_branch):
        return (
            normalized_keys,
            frozenset((_IS_FUCHSIA_WITH_SDK_RULES_CONDITION,)),
            True,
        )
    return normalized_keys, frozenset(), False


def _select_dict_has_sdk_dep(
    dict_node: ast.Dict,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str],
) -> bool:
    """Returns True if `dict_node` in `select(...)` pulls an SDK dep on platform builds."""
    normalized_keys, skip_keys, _ = _select_dict_branch_info(dict_node)
    for norm_key, value_node in zip(
        normalized_keys, dict_node.values, strict=True
    ):
        if norm_key in skip_keys:
            continue
        if _expr_has_sdk_dep(value_node, var_exprs, seen_vars):
            return True
    return False


def _expr_has_sdk_dep(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str] = frozenset(),
) -> bool:
    """Returns True if `expr` references an SDK dep outside dual-mode select() branches."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        return _normalize_repo_prefix(expr.value).startswith(SDK_DEP_PREFIXES)
    if isinstance(expr, ast.Name):
        if expr.id in var_exprs and expr.id not in seen_vars:
            return _expr_has_sdk_dep(
                var_exprs[expr.id], var_exprs, seen_vars | {expr.id}
            )
        return False
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "select"
    ):
        if expr.args:
            sel_dict, next_seen = _resolve_select_dict(
                expr.args[0], var_exprs, seen_vars
            )
            if sel_dict is not None:
                return _select_dict_has_sdk_dep(sel_dict, var_exprs, next_seen)
        return any(
            _expr_has_sdk_dep(arg, var_exprs, seen_vars) for arg in expr.args
        )
    if isinstance(expr, ast.Dict):
        return any(
            _expr_has_sdk_dep(val, var_exprs, seen_vars) for val in expr.values
        )
    if isinstance(expr, (ast.List, ast.Tuple, ast.Set)):
        return any(
            _expr_has_sdk_dep(elt, var_exprs, seen_vars) for elt in expr.elts
        )
    if isinstance(expr, ast.BinOp) and isinstance(
        expr.op, (ast.Add, ast.BitOr)
    ):
        return _expr_has_sdk_dep(
            expr.left, var_exprs, seen_vars
        ) or _expr_has_sdk_dep(expr.right, var_exprs, seen_vars)
    if isinstance(expr, ast.BoolOp):
        return any(
            _expr_has_sdk_dep(val, var_exprs, seen_vars) for val in expr.values
        )
    if isinstance(expr, ast.IfExp):
        return _expr_has_sdk_dep(
            expr.body, var_exprs, seen_vars
        ) or _expr_has_sdk_dep(expr.orelse, var_exprs, seen_vars)
    if isinstance(expr, ast.ListComp):
        return _expr_has_sdk_dep(expr.elt, var_exprs, seen_vars) or any(
            _expr_has_sdk_dep(gen.iter, var_exprs, seen_vars)
            for gen in expr.generators
        )
    return False


def _expr_has_dual_mode_platform_select(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str] = frozenset(),
) -> bool:
    """Returns True if `expr` contains a dual-mode select() with an in-tree platform branch."""
    if isinstance(expr, ast.Name):
        if expr.id in var_exprs and expr.id not in seen_vars:
            return _expr_has_dual_mode_platform_select(
                var_exprs[expr.id], var_exprs, seen_vars | {expr.id}
            )
        return False
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "select"
        and expr.args
    ):
        sel_dict, _ = _resolve_select_dict(expr.args[0], var_exprs, seen_vars)
        if sel_dict is not None:
            _, _, is_dual_mode = _select_dict_branch_info(sel_dict)
            if is_dual_mode:
                return True
    for child in ast.iter_child_nodes(expr):
        if isinstance(child, ast.expr) and _expr_has_dual_mode_platform_select(
            child, var_exprs, seen_vars
        ):
            return True
    return False


def _extract_local_target_name(raw_label: str, pkg: str) -> str | None:
    """Extracts a same-package Bazel target name from `raw_label`, if local to `pkg`."""
    norm = _normalize_repo_prefix(raw_label).strip()
    if not norm:
        return None
    if norm.startswith(":"):
        return norm[1:] or None
    if pkg:
        if norm.startswith(f"{pkg}:"):
            return norm[len(pkg) + 1 :] or None
        if norm == pkg:
            return pkg.rstrip("/").rsplit("/", 1)[-1] or None
    if not norm.startswith(("/", "@")) and ":" not in norm:
        return norm
    return None


def _extract_expr_local_deps(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    pkg: str,
    seen_vars: frozenset[str] = frozenset(),
) -> set[str]:
    """Extracts same-package Bazel target references outside skipped SDK select() branches."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        local_name = _extract_local_target_name(expr.value, pkg)
        return {local_name} if local_name else set()
    if isinstance(expr, ast.Name):
        if expr.id in var_exprs and expr.id not in seen_vars:
            return _extract_expr_local_deps(
                var_exprs[expr.id], var_exprs, pkg, seen_vars | {expr.id}
            )
        return set()
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "select"
    ):
        deps: set[str] = set()
        if expr.args:
            sel_dict, next_seen = _resolve_select_dict(
                expr.args[0], var_exprs, seen_vars
            )
            if sel_dict is not None:
                normalized_keys, skip_keys, _ = _select_dict_branch_info(
                    sel_dict
                )
                for norm_key, value_node in zip(
                    normalized_keys, sel_dict.values, strict=True
                ):
                    if norm_key in skip_keys:
                        continue
                    deps |= _extract_expr_local_deps(
                        value_node, var_exprs, pkg, next_seen
                    )
                return deps
        for arg in expr.args:
            deps |= _extract_expr_local_deps(arg, var_exprs, pkg, seen_vars)
        return deps
    if isinstance(expr, ast.Dict):
        deps = set()
        for val in expr.values:
            deps |= _extract_expr_local_deps(val, var_exprs, pkg, seen_vars)
        return deps
    if isinstance(expr, (ast.List, ast.Tuple, ast.Set)):
        deps = set()
        for elt in expr.elts:
            deps |= _extract_expr_local_deps(elt, var_exprs, pkg, seen_vars)
        return deps
    if isinstance(expr, ast.BinOp) and isinstance(
        expr.op, (ast.Add, ast.BitOr)
    ):
        return _extract_expr_local_deps(
            expr.left, var_exprs, pkg, seen_vars
        ) | _extract_expr_local_deps(expr.right, var_exprs, pkg, seen_vars)
    if isinstance(expr, ast.BoolOp):
        deps = set()
        for val in expr.values:
            deps |= _extract_expr_local_deps(val, var_exprs, pkg, seen_vars)
        return deps
    if isinstance(expr, ast.IfExp):
        return _extract_expr_local_deps(
            expr.body, var_exprs, pkg, seen_vars
        ) | _extract_expr_local_deps(expr.orelse, var_exprs, pkg, seen_vars)
    if isinstance(expr, ast.ListComp):
        deps = _extract_expr_local_deps(expr.elt, var_exprs, pkg, seen_vars)
        for gen in expr.generators:
            deps |= _extract_expr_local_deps(
                gen.iter, var_exprs, pkg, seen_vars
            )
        return deps
    return set()


def _call_local_deps(
    call: ast.Call, var_exprs: dict[str, ast.expr], pkg: str
) -> set[str]:
    """Returns same-package target references from `call`'s dependency attributes."""
    deps: set[str] = set()
    for kw in call.keywords:
        if kw.arg in BAZEL_DEP_ATTRS:
            deps |= _extract_expr_local_deps(kw.value, var_exprs, pkg)
    return deps


def _call_has_gn_targets_ref(
    call: ast.Call, var_exprs: dict[str, ast.expr]
) -> bool:
    """Returns True if any argument of `call` references `@gn_targets//`."""
    for arg in call.args:
        if _expr_has_gn_targets_ref(arg, var_exprs):
            return True
    for kw in call.keywords:
        if _expr_has_gn_targets_ref(kw.value, var_exprs):
            return True
    return False


def _call_has_sdk_dep(call: ast.Call, var_exprs: dict[str, ast.expr]) -> bool:
    """Returns True if `call` has an SDK dep outside dual-mode select() branches."""
    for kw in call.keywords:
        if kw.arg in BAZEL_DEP_ATTRS and _expr_has_sdk_dep(kw.value, var_exprs):
            return True
    return False


def _call_has_dual_mode_platform_branch(
    call: ast.Call, var_exprs: dict[str, ast.expr]
) -> bool:
    """Returns True if `call` selects an in-tree platform branch in its deps."""
    for kw in call.keywords:
        if kw.arg in BAZEL_DEP_ATTRS and _expr_has_dual_mode_platform_select(
            kw.value, var_exprs
        ):
            return True
    return False


@functools.lru_cache(maxsize=512)
def _read_clean_bazel_file(bazel_path: pathlib.Path) -> str | None:
    """Reads `<pkg>/BUILD.bazel` and strips `#` comments, caching the result."""
    if not bazel_path.exists():
        return None
    with open(bazel_path) as f:
        return "\n".join(
            line.split("#", 1)[0] for line in f.read().splitlines()
        )


def _extract_expr_strings(
    expr: ast.expr,
    var_exprs: dict[str, ast.expr],
    seen_vars: frozenset[str] = frozenset(),
) -> set[str]:
    """Extracts string literals from a simple Bazel list/string expression."""
    if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
        return {expr.value}
    if isinstance(expr, ast.Name):
        if expr.id in var_exprs and expr.id not in seen_vars:
            return _extract_expr_strings(
                var_exprs[expr.id], var_exprs, seen_vars | {expr.id}
            )
        return set()
    if isinstance(expr, (ast.List, ast.Tuple, ast.Set)):
        vals: set[str] = set()
        for elt in expr.elts:
            vals |= _extract_expr_strings(elt, var_exprs, seen_vars)
        return vals
    if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        return _extract_expr_strings(
            expr.left, var_exprs, seen_vars
        ) | _extract_expr_strings(expr.right, var_exprs, seen_vars)
    return set()


def _normalize_exported_file_name(raw_name: str) -> str:
    """Normalizes a package-local file path from `exports_files(...)`."""
    cleaned = raw_name.strip().lstrip(":")
    if not cleaned:
        return ""
    norm = posixpath.normpath(cleaned)
    return "" if norm in ("", ".") or norm.startswith("..") else norm


def _parse_bazel_file_fallback(
    bazel_path: pathlib.Path,
) -> BazelFileInfo | None:
    """Regex fallback if a BUILD.bazel file fails Python AST parsing."""
    bcontent = _read_clean_bazel_file(bazel_path)
    if bcontent is None:
        return None
    has_gn_targets = GN_TARGETS_REPO_PREFIX in bcontent or (
        "@@gn_targets//" in bcontent
    )
    loads_sdk = any(
        prefix in bcontent or f"@{prefix}" in bcontent
        for prefix in SDK_LOAD_PREFIXES
    )
    has_unit_tests_attr = (
        "with_host_unit_tests" in bcontent or "with_unit_tests" in bcontent
    )
    default_kind = (
        "gn_targets_bridge"
        if has_gn_targets
        else ("sdk" if loads_sdk else "platform")
    )
    targets: dict[str, BazelTargetInfo] = {}
    for m in re.finditer(r'\bname\s*=\s*"([^"]+)"', bcontent):
        tname = m.group(1)
        if tname not in targets:
            targets[tname] = BazelTargetInfo(
                name=tname,
                rule_name="unknown",
                exported_rule="unknown",
                load_module=None,
                kind=default_kind,
                has_unit_tests=has_unit_tests_attr,
            )
    exported_files: set[str] = set()
    for em in re.finditer(
        r"\bexports_files\s*\(\s*(?:srcs\s*=\s*)?\[([^\]]*)\]", bcontent
    ):
        for fname in re.findall(r'"([^"]+)"', em.group(1)):
            norm_f = _normalize_exported_file_name(fname)
            if norm_f:
                exported_files.add(norm_f)
    return BazelFileInfo(
        targets=targets,
        loads_sdk=loads_sdk,
        has_gn_targets_bridge=has_gn_targets,
        has_sdk_targets=loads_sdk and not has_gn_targets,
        has_platform_targets=default_kind == "platform" and bool(targets),
        has_unit_tests_attr=has_unit_tests_attr,
        exported_files=frozenset(exported_files),
    )


def _resolve_local_bazel_target(
    dep_name: str, targets: dict[str, BazelTargetInfo]
) -> BazelTargetInfo | None:
    """Resolves a same-package target name (or FIDL backend subtarget) in `targets`."""
    direct = targets.get(dep_name)
    if direct is not None:
        return direct
    for fidl_suffix in FIDL_BACKEND_SUFFIXES:
        if dep_name.endswith(fidl_suffix):
            base_info = targets.get(dep_name[: -len(fidl_suffix)])
            if (
                base_info is not None
                and base_info.exported_rule in BAZEL_FIDL_RULES
            ):
                return base_info
    return None


@functools.lru_cache(maxsize=512)
def _parse_bazel_file(
    bazel_path: pathlib.Path, pkg: str = ""
) -> BazelFileInfo | None:
    """Parses `<pkg>/BUILD.bazel` to classify each target and file-level SDK/bridge usage."""
    if not bazel_path.exists():
        return None
    try:
        raw_content = bazel_path.read_text(encoding="utf-8")
        tree = ast.parse(raw_content, filename=str(bazel_path))
    except OSError:
        return None
    except SyntaxError:
        return _parse_bazel_file_fallback(bazel_path)

    loaded_symbols: dict[str, tuple[str, str]] = {}
    var_exprs: dict[str, ast.expr] = {}
    loads_sdk = False
    targets: dict[str, BazelTargetInfo] = {}
    exported_files: set[str] = set()
    local_dep_targets: dict[str, set[str]] = defaultdict(set)
    has_gn_targets_bridge = False
    has_unit_tests_attr = False

    def _process_stmts(stmts: list[ast.stmt]) -> None:
        nonlocal loads_sdk, has_gn_targets_bridge, has_unit_tests_attr
        for node in stmts:
            if (
                isinstance(node, ast.Assign)
                and len(node.targets) == 1
                and isinstance(node.targets[0], ast.Name)
            ):
                var_exprs[node.targets[0].id] = node.value
            elif isinstance(node, ast.AugAssign) and isinstance(
                node.target, ast.Name
            ):
                vname = node.target.id
                prev = var_exprs.get(vname)
                if prev is not None and isinstance(
                    node.op, (ast.Add, ast.BitOr)
                ):
                    var_exprs[vname] = ast.BinOp(
                        left=prev, op=node.op, right=node.value
                    )
                else:
                    var_exprs[vname] = node.value
            elif isinstance(node, ast.If):
                _process_stmts(node.body)
                _process_stmts(node.orelse)
            elif isinstance(node, ast.For):
                _process_stmts(node.body)
                _process_stmts(node.orelse)
            elif isinstance(node, ast.Expr) and isinstance(
                node.value, ast.Call
            ):
                call = node.value
                if not isinstance(call.func, ast.Name):
                    continue
                func_name = call.func.id
                if (
                    func_name == "load"
                    and call.args
                    and isinstance(call.args[0], ast.Constant)
                    and isinstance(call.args[0].value, str)
                ):
                    mod = _normalize_repo_prefix(call.args[0].value)
                    if _is_sdk_load_module(mod):
                        loads_sdk = True
                    for arg in call.args[1:]:
                        if isinstance(arg, ast.Constant) and isinstance(
                            arg.value, str
                        ):
                            loaded_symbols[arg.value] = (mod, arg.value)
                    for kw in call.keywords:
                        if (
                            kw.arg
                            and isinstance(kw.value, ast.Constant)
                            and isinstance(kw.value.value, str)
                        ):
                            loaded_symbols[kw.arg] = (mod, kw.value.value)
                    continue

                if func_name == "exports_files":
                    srcs_expr: ast.expr | None = (
                        call.args[0] if call.args else None
                    )
                    if srcs_expr is None:
                        for kw in call.keywords:
                            if kw.arg == "srcs":
                                srcs_expr = kw.value
                                break
                    if srcs_expr is not None:
                        for raw_f in _extract_expr_strings(
                            srcs_expr, var_exprs
                        ):
                            norm_f = _normalize_exported_file_name(raw_f)
                            if norm_f:
                                exported_files.add(norm_f)
                    continue

                if func_name in BAZEL_METADATA_RULES:
                    continue

                call_has_gn_targets = _call_has_gn_targets_ref(call, var_exprs)
                if call_has_gn_targets:
                    has_gn_targets_bridge = True

                kw_map = {kw.arg: kw.value for kw in call.keywords if kw.arg}
                name_node = kw_map.get("name")
                if not (
                    isinstance(name_node, ast.Constant)
                    and isinstance(name_node.value, str)
                ):
                    continue
                tname = name_node.value

                load_module, exported_rule = loaded_symbols.get(
                    func_name, (None, func_name)
                )
                target_has_unit_tests = any(
                    isinstance(val, ast.Constant) and val.value is True
                    for val in (
                        kw_map.get("with_unit_tests"),
                        kw_map.get("with_host_unit_tests"),
                    )
                )
                if target_has_unit_tests:
                    has_unit_tests_attr = True

                if call_has_gn_targets:
                    kind = "gn_targets_bridge"
                elif _is_sdk_load_module(load_module):
                    # Dual-mode `fuchsia_cc_library` wrappers with an in-tree
                    # platform select() branch (e.g. FIDL C++ forwarding
                    # wrappers) are usable by platform builds; all other SDK
                    # rules are SDK-only.
                    if (
                        exported_rule == "fuchsia_cc_library"
                        and _call_has_dual_mode_platform_branch(call, var_exprs)
                        and not _call_has_sdk_dep(call, var_exprs)
                    ):
                        kind = "platform"
                    else:
                        kind = "sdk"
                elif _call_has_sdk_dep(call, var_exprs):
                    kind = "sdk"
                else:
                    kind = "platform"

                local_dep_targets[tname].update(
                    _call_local_deps(call, var_exprs, pkg)
                )

                if tname not in targets:
                    targets[tname] = BazelTargetInfo(
                        name=tname,
                        rule_name=func_name,
                        exported_rule=exported_rule,
                        load_module=load_module,
                        kind=kind,
                        has_unit_tests=target_has_unit_tests,
                    )

    _process_stmts(tree.body)

    # Propagate bridge/SDK classification across same-package dependencies
    # (including `alias`, `filegroup`, and intra-package `deps` chains).
    changed = True
    while changed:
        changed = False
        for tname, dep_names in local_dep_targets.items():
            tinfo = targets.get(tname)
            if tinfo is None or tinfo.kind == "gn_targets_bridge":
                continue
            propagated_kind = tinfo.kind
            for dep_name in dep_names:
                if dep_name == tname:
                    continue
                dest = _resolve_local_bazel_target(dep_name, targets)
                if dest is None:
                    continue
                if dest.kind == "gn_targets_bridge":
                    propagated_kind = "gn_targets_bridge"
                    break
                if dest.kind == "sdk" and propagated_kind == "platform":
                    propagated_kind = "sdk"
            if propagated_kind != tinfo.kind:
                targets[tname] = dataclasses.replace(
                    tinfo, kind=propagated_kind
                )
                changed = True

    has_sdk_targets = any(t.kind == "sdk" for t in targets.values())
    has_gn_targets_bridge = has_gn_targets_bridge or any(
        t.kind == "gn_targets_bridge" for t in targets.values()
    )
    has_platform_targets = any(
        t.kind == "platform" and t.exported_rule not in BAZEL_SDK_NEUTRAL_RULES
        for t in targets.values()
    )

    return BazelFileInfo(
        targets=targets,
        loads_sdk=loads_sdk,
        has_gn_targets_bridge=has_gn_targets_bridge,
        has_sdk_targets=has_sdk_targets,
        has_platform_targets=has_platform_targets,
        has_unit_tests_attr=has_unit_tests_attr,
        exported_files=frozenset(exported_files),
    )


def _missing_required_bzl_file(
    fuchsia_root: pathlib.Path, rule_type: str
) -> str | None:
    """Returns the missing backing `.bzl` path for `rule_type`, if required and absent."""
    req_bzl = GN_TEMPLATE_REQUIRED_BZL_FILES.get(rule_type)
    if req_bzl and not (fuchsia_root / req_bzl).is_file():
        return req_bzl
    return None


@functools.lru_cache(maxsize=8)
def load_known_bazel2gn_gn_templates(
    fuchsia_root: pathlib.Path,
) -> frozenset[str]:
    """Returns built-in migratable GN templates, augmented from bazel2gn constants.go.

    Templates listed in `GN_TEMPLATE_REQUIRED_BZL_FILES` are excluded when
    their backing `.bzl` rule file does not exist under `fuchsia_root`.
    """
    templates: set[str] = set(KNOWN_MIGRATABLE_GN_TEMPLATES)
    constants_path = fuchsia_root / "build/tools/bazel2gn/constants.go"
    if constants_path.is_file():
        try:
            content = constants_path.read_text(encoding="utf-8")
        except OSError:
            content = ""
        match = re.search(
            r"var\s+bazelRuleToGNTemplate\s*=\s*map\[string\]string\s*\{(.*?)\n\}",
            content,
            re.S,
        )
        if match:
            map_body = re.sub(r"//[^\n]*", "", match.group(1))
            templates.update(
                tmpl
                for tmpl in re.findall(r':\s*"([A-Za-z0-9_]+)"', map_body)
                if tmpl not in ("package", BAZEL2GN_NO_GN_EQUIVALENT)
                and tmpl not in CUSTOM_BLOCKER_GNI
                and tmpl not in GN_BRIDGE_EXPORT_TEMPLATES
                and tmpl not in GN_SDK_IDK_TEMPLATES
            )

    return frozenset(
        tmpl
        for tmpl in templates
        if _missing_required_bzl_file(fuchsia_root, tmpl) is None
    )


@functools.lru_cache(maxsize=512)
def load_bazel2gn_config_gn_templates(
    fuchsia_root: pathlib.Path, pkg: str
) -> frozenset[str]:
    """Loads mapped GN template names from `.bazel2gn.json` along the hierarchy
    from `fuchsia_root` down to `fuchsia_root / pkg`.

    Mirrors `//build/tools/bazel2gn/config.go` (`LoadConfigForDir`): child
    configs override parent configs for the same Bazel rule key, and entries
    mapped to `__NO_GN_EQUIVALENT__` (Bazel-only skip rules) do not map a GN
    template.
    """
    rel_dir = pkg.lstrip("/")
    dirs_to_check: list[pathlib.Path] = [fuchsia_root]
    if rel_dir and rel_dir != ".":
        curr = fuchsia_root
        for part in pathlib.PurePosixPath(rel_dir).parts:
            if part in ("", "."):
                continue
            if part == "..":
                return frozenset()
            curr = curr / part
            dirs_to_check.append(curr)

    merged_rules: dict[str, str] = {}
    for directory in dirs_to_check:
        cfg_path = directory / BAZEL2GN_CONFIG_FILENAME
        if not cfg_path.is_file():
            continue
        try:
            with open(cfg_path) as f:
                data = json.load(f)
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(data, dict):
            continue
        rules = data.get("rules")
        if not isinstance(rules, dict):
            continue
        for bazel_rule, rule_cfg in rules.items():
            if not isinstance(bazel_rule, str) or not isinstance(
                rule_cfg, dict
            ):
                continue
            gn_tmpl = rule_cfg.get("gn_template")
            if isinstance(gn_tmpl, str):
                merged_rules[bazel_rule] = gn_tmpl.strip()

    return frozenset(
        gn_tmpl
        for gn_tmpl in merged_rules.values()
        if gn_tmpl and gn_tmpl != BAZEL2GN_NO_GN_EQUIVALENT
    )


def check_bazel_status(
    fuchsia_root: pathlib.Path,
    label: str,
    third_party_map: frozenset[str] | set[str],
    gn_info: dict[str, Any] | None,
) -> tuple[str, str]:
    """Classifies a target into:
    - MIGRATED_READY
    - UNMIGRATED_IN_SCOPE
    - SDK_BRIDGE_BLOCKER
    - HARD_BLOCKER
    """
    pkg, target = split_label(label)
    rel_dir = pkg.lstrip("/")
    rule_type: str | None = gn_info.get("rule_type") if gn_info else None

    # Check custom blocker templates in GN.
    if rule_type in CUSTOM_BLOCKER_GNI:
        return (
            "HARD_BLOCKER",
            f"Uses custom GN template `{rule_type}` ({CUSTOM_BLOCKER_GNI[rule_type]})",
        )

    # Targets wrapped with bazel_* shim templates in BUILD.gn are already migrated to Bazel.
    if rule_type in GN_BAZEL_WRAPPER_TEMPLATES:
        return (
            "MIGRATED_READY",
            f"Wrapped by {rule_type} in {pkg}/BUILD.gn",
        )

    # GN templates that export GN-built artifacts into Bazel's @gn_targets//
    # repository require unwinding rather than direct platform migration.
    if rule_type in GN_BRIDGE_EXPORT_TEMPLATES:
        return (
            "SDK_BRIDGE_BLOCKER",
            f"Uses GN-to-Bazel bridge template `{rule_type}` in {pkg}/BUILD.gn "
            f"(exports GN outputs to {GN_TARGETS_REPO_PREFIX}; unwind bridge during migration)",
        )

    # Vendored third-party Rust crates (//third_party/rust_crates:*) and Go
    # libraries (//third_party/golibs:*) have auto-generated Bazel targets
    # mapped natively by bazel2gn (see //build/tools/bazel2gn/constants.go).
    # For subpackages under //third_party/rust_crates/* (such as forks/ or
    # intree/), only fast-path if they are in the root rust_crates package or
    # already have a BUILD.bazel file.
    if pkg == "//third_party/rust_crates":
        return (
            "MIGRATED_READY",
            "Available in //third_party/rust_crates/vendor",
        )
    if pkg.startswith("//third_party/golibs"):
        return ("MIGRATED_READY", "Available in //third_party/golibs")
    if label in third_party_map:
        return ("MIGRATED_READY", "Mapped in third_party_target_map.json")

    bazel_path = fuchsia_root / rel_dir / "BUILD.bazel"
    binfo = _parse_bazel_file(bazel_path, pkg)
    if binfo is not None:
        direct_candidates: list[str] = [target]
        for fidl_suffix in FIDL_BACKEND_SUFFIXES:
            if target.endswith(fidl_suffix):
                base = target[: -len(fidl_suffix)]
                base_info = binfo.targets.get(base)
                if (
                    base_info is not None
                    and base_info.exported_rule in BAZEL_FIDL_RULES
                    and base not in direct_candidates
                ):
                    direct_candidates.append(base)
        for ffx_suffix in FFX_PLUGIN_SUFFIXES:
            if target.endswith(ffx_suffix):
                base = target[: -len(ffx_suffix)]
                if base not in direct_candidates:
                    direct_candidates.append(base)
        # If target is an implicit `:<name>_test` generated by `with_unit_tests = true` in GN
        # and the corresponding BUILD.bazel target enables `with_unit_tests` / `with_host_unit_tests`:
        if target.endswith("_test") and binfo.has_unit_tests_attr:
            base = target[: -len("_test")]
            base_info = binfo.targets.get(base)
            if (
                base_info is not None
                and base_info.has_unit_tests
                and base not in direct_candidates
            ):
                direct_candidates.append(base)

        secondary_candidates: list[str] = []
        if gn_info and gn_info.get("alt_names"):
            for alt in sorted(gn_info["alt_names"]):
                if (
                    alt not in direct_candidates
                    and alt not in secondary_candidates
                ):
                    secondary_candidates.append(alt)
        # Also if target is a GN forwarding group (e.g. group("rust") { public_deps = [ ":fuchsia-inspect" ] })
        # in a package that already has BUILD.bazel containing the target's same-package dep:
        if rule_type == "group" and gn_info:
            for dep_label in sorted(gn_info.get("deps", set())):
                dep_pkg, dep_target = split_label(dep_label)
                if (
                    dep_pkg == pkg
                    and dep_target not in direct_candidates
                    and dep_target not in secondary_candidates
                ):
                    secondary_candidates.append(dep_target)

        # Only treat a BUILD.bazel target as MIGRATED_READY when it is a
        # platform target (not a @gn_targets// bridge or SDK-only target).
        for cand in direct_candidates + secondary_candidates:
            tinfo = binfo.targets.get(cand)
            if tinfo is not None and tinfo.kind == "platform":
                return (
                    "MIGRATED_READY",
                    f"Defined in {pkg}/BUILD.bazel (:{cand})",
                )

        # Source files explicitly exported via `exports_files(...)` in
        # BUILD.bazel are directly consumable by cross-package Bazel targets.
        if target in binfo.exported_files:
            return (
                "MIGRATED_READY",
                f"Exported via exports_files in {pkg}/BUILD.bazel (:{target})",
            )

        # Flag direct matches to @gn_targets// bridge wrappers or SDK-only
        # targets as SDK_BRIDGE_BLOCKER instead of skipping them.
        for cand in direct_candidates:
            tinfo = binfo.targets.get(cand)
            if tinfo is None:
                continue
            if tinfo.kind == "gn_targets_bridge":
                return (
                    "SDK_BRIDGE_BLOCKER",
                    f"Wrapped by `{GN_TARGETS_REPO_PREFIX}` bridge target `:{cand}` "
                    f"(`{tinfo.rule_name}`) in {pkg}/BUILD.bazel; requires "
                    "SDK/assembly bridge unwinding before platform migration",
                )
            if tinfo.kind == "sdk":
                src_desc = (
                    f"from `{tinfo.load_module}`"
                    if _is_sdk_load_module(tinfo.load_module)
                    else "with SDK dependencies"
                )
                return (
                    "SDK_BRIDGE_BLOCKER",
                    f"Defined only as an SDK target `:{cand}` (`{tinfo.rule_name}` "
                    f"{src_desc}) in {pkg}/BUILD.bazel; requires SDK/platform "
                    "reconciliation before platform migration",
                )

    # GN IDK/SDK packaging templates (`sdk_host_tool`, `sdk_molecule`) assemble
    # IDK atoms/molecules rather than standard platform targets.
    if rule_type in GN_SDK_IDK_TEMPLATES:
        return (
            "SDK_BRIDGE_BLOCKER",
            f"Uses GN IDK/SDK packaging template `{rule_type}` in {pkg}/BUILD.gn "
            "(requires IDK/SDK migration rather than standard platform bazel2gn)",
        )

    # Flag unknown/custom GN templates that have neither a built-in Bazel
    # equivalent nor a `.bazel2gn.json` mapping, or mapped templates whose
    # backing `.bzl` rule file is absent from the checkout.
    if rule_type:
        known_templates = load_known_bazel2gn_gn_templates(fuchsia_root)
        if rule_type not in known_templates:
            mapped_templates = load_bazel2gn_config_gn_templates(
                fuchsia_root, pkg
            )
            if rule_type not in mapped_templates:
                missing_bzl = _missing_required_bzl_file(
                    fuchsia_root, rule_type
                )
                if missing_bzl is not None:
                    return (
                        "HARD_BLOCKER",
                        f"Uses GN template `{rule_type}` whose backing Bazel "
                        f"rule file `//{missing_bzl}` does not exist in the "
                        "checkout",
                    )
                return (
                    "HARD_BLOCKER",
                    f"Uses custom GN template `{rule_type}` with no built-in "
                    "Bazel equivalent or `.bazel2gn.json` mapping",
                )

    # If not in BUILD.bazel and under //third_party/, check if it's an external git repo / blocker.
    if pkg.startswith("//third_party/"):
        return (
            "HARD_BLOCKER",
            f"Third-party target `{label}` has no BUILD.bazel and is not in third_party_target_map.json",
        )

    # If the package's BUILD.bazel only defines @gn_targets// bridge wrappers or
    # @rules_fuchsia// / @fuchsia_sdk// SDK targets (with no platform targets),
    # block unmatched GN targets so wave planners do not mix platform rules into
    # SDK/bridge files.
    if binfo is not None and binfo.is_bridge_or_sdk_only:
        reasons: list[str] = []
        if binfo.has_gn_targets_bridge:
            reasons.append(f"wraps `{GN_TARGETS_REPO_PREFIX}`")
        if binfo.loads_sdk or binfo.has_sdk_targets:
            reasons.append(
                "uses `@rules_fuchsia//` / `@fuchsia_sdk//` SDK rules"
            )
        detail = " and ".join(reasons)
        return (
            "SDK_BRIDGE_BLOCKER",
            f"{pkg}/BUILD.bazel is an SDK/bridge-only file ({detail}) with no "
            "platform targets; unwind SDK/assembly bridge instead of mixing "
            "platform rules into it",
        )

    return ("UNMIGRATED_IN_SCOPE", f"No Bazel target yet in {pkg}/BUILD.bazel")


def build_full_dag_with_tests(
    fuchsia_root: pathlib.Path,
    start_labels: list[str],
    max_depth: int = -1,
    include_upstream_tests: bool = False,
) -> tuple[
    dict[str, set[str]],
    dict[str, dict[str, Any]],
    dict[str, tuple[str, str]],
    dict[str, int],
    set[str],
]:
    """Recursively discovers production deps (+ unit test deps for root pkg, or all pkgs if
    include_upstream_tests=True), pruning at MIGRATED_READY nodes and stopping expansion
    when max_depth >= 0 and depth >= max_depth.
    Depth is measured in cross-package hops (same-package targets share the package's depth).
    """
    third_party_map = load_third_party_map(fuchsia_root)
    edges: dict[str, set[str]] = defaultdict(set)
    nodes: set[str] = set(start_labels)
    depths: dict[str, int] = {lbl: 0 for lbl in start_labels}
    truncated_at_depth: set[str] = set()
    statuses: dict[str, tuple[str, str]] = {}

    gn_cache: dict[str, dict[str, dict[str, Any]]] = {}
    all_gn_info: dict[str, dict[str, Any]] = {}

    def get_pkg_gn(pkg: str) -> dict[str, dict[str, Any]]:
        """Returns cached parsed BUILD.gn target metadata for `pkg` and merges it into `all_gn_info`."""
        if pkg not in gn_cache:
            gn_cache[pkg] = parse_build_gn_targets_and_tests(fuchsia_root, pkg)
            all_gn_info.update(gn_cache[pkg])
        return gn_cache[pkg]

    queue: deque[tuple[str, int]] = deque([(lbl, 0) for lbl in start_labels])
    visited_nodes: set[str] = set()
    root_pkg, _ = split_label(start_labels[0])

    def is_same_pkg_family(pkg_a: str, pkg_b: str) -> bool:
        """Returns True if pkg_a and pkg_b are the same GN package or one is the
        companion `tests/` or `test/` subdirectory of the other (e.g. `//foo` and
        `//foo/tests`). Companion test subdirectories are treated as part of the
        same logical package so they share the same cross-package hop depth and
        unit-test expansion scope.
        """
        return (
            pkg_a == pkg_b
            or pkg_b == f"{pkg_a}/tests"
            or pkg_b == f"{pkg_a}/test"
            or pkg_a == f"{pkg_b}/tests"
            or pkg_a == f"{pkg_b}/test"
        )

    def enqueue_node(
        target_label: str, next_depth: int, same_pkg_hop: bool
    ) -> None:
        """Enqueues `target_label` using 0-1 BFS ordering (`appendleft` for 0-cost
        same-package hops, `append` for +1 cross-package hops) and re-expands if
        a shorter path improves a previously truncated node's depth.
        """
        improved = (
            target_label not in depths or next_depth < depths[target_label]
        )
        if improved:
            depths[target_label] = next_depth
            if target_label in truncated_at_depth:
                truncated_at_depth.discard(target_label)
                visited_nodes.discard(target_label)
        if target_label not in nodes or (
            improved and target_label not in visited_nodes
        ):
            nodes.add(target_label)
            if same_pkg_hop:
                queue.appendleft((target_label, next_depth))
            else:
                queue.append((target_label, next_depth))

    test_index_cache: dict[str, dict[str, set[str]]] = {}

    def is_test_aggregator(info: dict[str, Any]) -> bool:
        """Returns True for `group("tests")`-style targets that only aggregate
        other tests (often of unrelated subdirectories) rather than testing a
        specific library."""
        return (
            info["rule_type"] == "group"
            and info["target_name"] in GN_TEST_AGGREGATOR_NAMES
        )

    def family_test_index(pkg: str) -> dict[str, set[str]]:
        """Maps each production target in `pkg`'s package family to the test
        targets in `<pkg>`, `<pkg>/tests`, or `<pkg>/test` that exercise it.

        A test "exercises" a production target if either:
          - it depends on it directly or through a chain of other test targets
            in the same family (e.g. `fuchsia_unittest_package` -> `:foo_test`
            -> `:foo`, or `rustc_test` -> `group("test_files")` ->
            `host_test_data` -> `:foo`), or
          - it is defined in the same BUILD.gn and compiles some of the same
            `sources` (e.g. `rustc_test("foo_test") { sources = _sources }`
            next to `rustc_binary("foo") { sources = _sources }`).
        Aggregator groups are never followed, so a root `group("tests")` that
        collects tests from child directories does not pull in downstream
        consumers or unrelated siblings of the analyzed target.
        """
        if pkg in test_index_cache:
            return test_index_cache[pkg]
        index: dict[str, set[str]] = defaultdict(set)
        test_index_cache[pkg] = index
        if pkg.startswith("//third_party/"):
            return index
        family_targets: dict[str, dict[str, Any]] = {}
        for fam_pkg in (pkg, f"{pkg}/tests", f"{pkg}/test"):
            family_targets.update(get_pkg_gn(fam_pkg))

        for t_label, t_info in sorted(family_targets.items()):
            if not t_info["is_test"] or is_test_aggregator(t_info):
                continue
            t_pkg, _ = split_label(t_label)
            if "e2e" in t_info["target_name"] and t_pkg != root_pkg:
                continue
            if t_info["sources"]:
                for p_label, p_info in family_targets.items():
                    if (
                        not p_info["is_test"]
                        and split_label(p_label)[0] == t_pkg
                        and t_info["sources"] & p_info["sources"]
                    ):
                        index[p_label].add(t_label)
            seen = {t_label}
            stack = [t_label]
            while stack:
                cur_info = family_targets[stack.pop()]
                for d in sorted(cur_info["deps"] | cur_info["test_deps"]):
                    d_pkg, _ = split_label(d)
                    if d_pkg.startswith("//third_party/"):
                        continue
                    d = resolve_generated_subtarget(d, get_pkg_gn(d_pkg))
                    if d in seen or d not in family_targets:
                        continue
                    seen.add(d)
                    d_info = family_targets[d]
                    if is_test_aggregator(d_info):
                        continue
                    if d_info["is_test"]:
                        stack.append(d)
                    else:
                        index[d].add(t_label)
        return index

    def expand_unit_tests_for(target: str, curr_depth: int) -> None:
        """Enqueues the test targets in `target`'s package family that exercise it."""
        t_pkg, _ = split_label(target)
        for t_label in sorted(family_test_index(t_pkg).get(target, set())):
            enqueue_node(t_label, curr_depth, True)

    while queue:
        curr, curr_depth = queue.popleft()
        if curr in visited_nodes:
            continue
        visited_nodes.add(curr)

        pkg, _ = split_label(curr)
        include_tests_here = include_upstream_tests or is_same_pkg_family(
            pkg, root_pkg
        )

        # Fast-path prune before parsing BUILD.gn only for vendored or mapped
        # third-party repos and third-party HARD_BLOCKER targets without
        # BUILD.bazel. All other packages parse BUILD.gn first so same-named
        # Bazel targets cannot shadow GN bridge exports or custom blockers, and
        # third-party SDK/bridge targets still inspect GN wrappers and expand
        # upstream GN dependencies.
        is_vendored_or_mapped_3p = (
            pkg == "//third_party/rust_crates"
            or pkg.startswith("//third_party/golibs")
            or curr in third_party_map
        )
        if is_vendored_or_mapped_3p or pkg.startswith("//third_party/"):
            fast_status = check_bazel_status(
                fuchsia_root, curr, third_party_map, None
            )
            if is_vendored_or_mapped_3p and fast_status[0] == "MIGRATED_READY":
                statuses[curr] = fast_status
                # If the root package's production target is already migrated,
                # still discover unmigrated tests that exercise it.
                if curr_depth == 0 and include_tests_here:
                    expand_unit_tests_for(curr, curr_depth)
                continue
            if fast_status[0] == "HARD_BLOCKER" and pkg.startswith(
                "//third_party/"
            ):
                statuses[curr] = fast_status
                continue

        pkg_targets = get_pkg_gn(pkg)
        status = check_bazel_status(
            fuchsia_root, curr, third_party_map, pkg_targets.get(curr)
        )
        statuses[curr] = status

        # Prune already-migrated targets!
        if status[0] == "MIGRATED_READY":
            if curr_depth == 0 and include_tests_here:
                expand_unit_tests_for(curr, curr_depth)
            continue

        curr_deps: set[str] = set()
        if curr in pkg_targets:
            curr_deps = set(pkg_targets[curr]["deps"])
            if include_tests_here:
                curr_deps |= pkg_targets[curr]["test_deps"]

        # Check if we hit max_depth (only truncate cross-package expansion at max_depth)
        if max_depth >= 0 and curr_depth >= max_depth:
            if curr_deps:
                truncated_at_depth.add(curr)
            continue

        # Expand curr's dependencies from BUILD.gn
        # Same-package targets stay at curr_depth; cross-package targets increment depth by 1
        for d in sorted(curr_deps):
            d_pkg, d_target = split_label(d)
            # Map template-generated subtargets (e.g. `<fidl>_rust`,
            # `<plugin>_tests`, `<name>_test`) onto the template invocation
            # that defines them, so they inherit its deps and status. Skip
            # collapsing files explicitly exported via `exports_files(...)`.
            if not d_pkg.startswith("//third_party/"):
                d_binfo = _parse_bazel_file(
                    fuchsia_root / d_pkg.lstrip("/") / "BUILD.bazel", d_pkg
                )
                if d_binfo is None or d_target not in d_binfo.exported_files:
                    d = resolve_generated_subtarget(d, get_pkg_gn(d_pkg))
            if d != curr:
                edges[curr].add(d)
            same_family = is_same_pkg_family(pkg, d_pkg)
            next_depth = curr_depth if same_family else curr_depth + 1
            enqueue_node(d, next_depth, same_family)

        # Pull in the tests that exercise `curr` (root package family only, or
        # every in-tree package when include_upstream_tests is set).
        if include_tests_here:
            expand_unit_tests_for(curr, curr_depth)

    for n in sorted(nodes):
        if n not in statuses:
            statuses[n] = check_bazel_status(
                fuchsia_root, n, third_party_map, all_gn_info.get(n)
            )

    return edges, all_gn_info, statuses, depths, truncated_at_depth


def kahn_topological_sort(
    edges: dict[str, set[str]], statuses: dict[str, tuple[str, str]]
) -> tuple[list[list[str]], dict[str, set[str]], dict[str, int], bool]:
    """Computes Kahn's topological sort waves over all non-MIGRATED_READY nodes.
    Note: If A depends on B (`B in edges[A]`), B must be migrated BEFORE A.
    So in the migration order graph:
      prerequisite_of[A] = { B | B in edges[A] and B is not MIGRATED_READY }
      in_degree[A] = len(prerequisite_of[A])
    Returns `(waves, prereqs, initial_in_degree, has_cycle)`.
    """
    active_nodes = {
        n for n, (st, _) in statuses.items() if st != "MIGRATED_READY"
    }
    prereqs: dict[str, set[str]] = {
        n: {
            dep
            for dep in edges.get(n, set())
            if dep in active_nodes and dep != n
        }
        for n in active_nodes
    }
    initial_in_degree: dict[str, int] = {
        n: len(prereqs[n]) for n in active_nodes
    }
    current_in_degree: dict[str, int] = dict(initial_in_degree)

    waves: list[list[str]] = []
    remaining = set(active_nodes)
    has_cycle = False

    while remaining:
        zero_nodes = sorted([n for n in remaining if current_in_degree[n] == 0])
        if not zero_nodes:
            has_cycle = True
            waves.append(sorted(list(remaining)))
            break
        waves.append(zero_nodes)
        for z in zero_nodes:
            remaining.remove(z)
        for n in remaining:
            for z in zero_nodes:
                if z in prereqs[n]:
                    current_in_degree[n] -= 1

    return waves, prereqs, initial_in_degree, has_cycle


def _pkg_prefix(pkg: str, parts_count: int = 3) -> str:
    """Returns the leading `parts_count` directory segments of a GN package (e.g. `//src/lib/icu`)."""
    parts = [p for p in pkg.strip("/").split("/") if p]
    return "//" + "/".join(parts[:parts_count])


def _pkg_area(pkg: str) -> str:
    """Returns the subsystem area key of `pkg` per `scoping_changelists.md`.

    - Any package containing `third_party/<proj>` is scoped to its third-party
      project prefix (`//.../third_party/<proj>`) so third-party packages are
      never combined with first-party packages or other third-party projects.
    - First-party packages under `src`, `sdk`, `tools`, or `zircon` use their
      2-segment area prefix (`//src/<area>`, `//sdk/lib`, `//sdk/fidl`, etc.).
    """
    parts = [p for p in pkg.strip("/").split("/") if p]
    if not parts:
        return "//"
    if "third_party" in parts:
        tp_idx = parts.index("third_party")
        return "//" + "/".join(parts[: tp_idx + 2])
    if parts[0] in ("src", "sdk", "tools", "zircon") and len(parts) >= 2:
        return f"//{parts[0]}/{parts[1]}"
    return f"//{parts[0]}"


def _is_direct_test_subdir(pkg_a: str, pkg_b: str) -> bool:
    """True when one package is the direct `/tests` or `/test` subdir of the other."""
    a = pkg_a.rstrip("/")
    b = pkg_b.rstrip("/")
    return a in (f"{b}/tests", f"{b}/test") or b in (f"{a}/tests", f"{a}/test")


def _classify_pkg_target_category(
    pkg: str,
    tlist: list[str],
    all_gn_info: dict[str, dict[str, Any]] | None,
) -> str:
    """Classifies `pkg`'s primary target category per `scoping_changelists.md` Section 3."""
    if not all_gn_info:
        if pkg.startswith("//sdk/fidl/"):
            return "fidl"
        if pkg.startswith("//tools/"):
            return "host_tool"
        return "unknown"
    non_test_rules: set[str] = set()
    test_rules: set[str] = set()
    for t in tlist:
        info = all_gn_info.get(t, {})
        rt = info.get("rule_type", "")
        if not rt or rt == "group":
            continue
        if info.get("is_test", False) or rt in GN_TEST_RULE_TYPES:
            test_rules.add(rt)
        else:
            non_test_rules.add(rt)
    if not non_test_rules:
        return (
            "test"
            if test_rules or pkg.endswith(("/tests", "/test"))
            else "unknown"
        )
    if "fidl" in non_test_rules:
        return "fidl"
    if non_test_rules & {"install_host_tools", "compiled_action"}:
        return "host_tool"
    if non_test_rules & {
        "rustc_library",
        "rustc_binary",
        "rustc_proc_macro",
        "rustc_macro",
        "rustc_staticlib",
        "rustc_dylib",
        "ffx_plugin",
        "ffx_tool",
        "rustc_library_with_features",
    }:
        return "rust"
    if non_test_rules & {
        "source_set",
        "static_library",
        "shared_library",
        "executable",
        "sdk_source_set",
        "sdk_static_library",
        "sdk_shared_library",
        "zx_library",
    }:
        return "cc"
    if non_test_rules & {"go_library", "go_binary"}:
        return "go"
    if non_test_rules & {"python_library", "python_binary"}:
        return "python"
    return sorted(non_test_rules)[0]


def _format_cl_summary(batch_pkgs: list[str]) -> str:
    """Formats a short human-readable summary of package paths for a CL header."""
    short_names = []
    for p in batch_pkgs:
        parts = [x for x in p.strip("/").split("/") if x]
        if len(parts) >= 2:
            short_names.append("/".join(parts[-2:]))
        elif parts:
            short_names.append(parts[-1])
    return ", ".join(f"`{s}`" for s in short_names)


def plan_stacked_cls(
    edges: dict[str, set[str]],
    statuses: dict[str, tuple[str, str]],
    wave_of: dict[str, int],
    max_pkgs_per_cl: int = 5,
    all_gn_info: dict[str, dict[str, Any]] | None = None,
) -> tuple[
    list[tuple[str, list[str]]],
    list[tuple[str, list[str]]],
    dict[str, list[str]],
    dict[str, set[str]],
]:
    """Groups unmigrated targets by BUILD.gn package and packs packages into
    reviewable stacked CLs (up to max_pkgs_per_cl packages per CL) in strict
    topological order and consistent with scoping_changelists.md, partitioned into:
      - Phase A: Unblocked In-Tree Targets (can land immediately)
      - Phase B: Hard Blockers & Blocked Downstream Stack (packed in a single
        topological pass so blockers and blocked targets respect true dependency order)
    """
    pkg_targets: dict[str, list[str]] = defaultdict(list)
    pkg_edges: dict[str, set[str]] = defaultdict(set)

    for u, (st, _) in sorted(statuses.items()):
        if st != "MIGRATED_READY":
            u_pkg, _ = split_label(u)
            pkg_targets[u_pkg].append(u)
            for v in edges.get(u, set()):
                if (
                    statuses.get(v, ("MIGRATED_READY", ""))[0]
                    != "MIGRATED_READY"
                ):
                    v_pkg, _ = split_label(v)
                    if v_pkg != u_pkg:
                        pkg_edges[u_pkg].add(v_pkg)

    # Order targets within each package topologically using wave_of
    for tlist in pkg_targets.values():
        tlist.sort(key=lambda x: (wave_of.get(x, 0), x))

    pkg_is_blocker = {
        p: any(statuses[t][0] in BLOCKER_STATUSES for t in tlist)
        for p, tlist in pkg_targets.items()
    }
    # A package is blocked if it contains a HARD_BLOCKER or can reach one via
    # package edges. Compute this by walking reverse package edges outward from
    # every blocker package. Unlike a memoized recursive DFS, this never caches
    # a provisional answer while inside a package-level cycle, so the result is
    # correct and independent of set iteration order (PYTHONHASHSEED).
    reverse_pkg_edges: dict[str, set[str]] = defaultdict(set)
    for p, dep_pkgs in pkg_edges.items():
        for q in dep_pkgs:
            reverse_pkg_edges[q].add(p)
    blocked_set = {p for p, is_blocker in pkg_is_blocker.items() if is_blocker}
    frontier = deque(sorted(blocked_set))
    while frontier:
        q = frontier.popleft()
        for p in sorted(reverse_pkg_edges.get(q, set())):
            if p not in blocked_set:
                blocked_set.add(p)
                frontier.append(p)
    pkg_blocked: dict[str, bool] = {p: p in blocked_set for p in pkg_targets}
    pkg_category: dict[str, str] = {
        p: _classify_pkg_target_category(p, tlist, all_gn_info)
        for p, tlist in pkg_targets.items()
    }

    def can_group_in_cl(candidate: str, current_batch: list[str]) -> bool:
        """True if `candidate` can be grouped into `current_batch` per `scoping_changelists.md`."""
        b0 = current_batch[0]
        # 1. Same subsystem area (and third_party project isolation)
        if _pkg_area(candidate) != _pkg_area(b0):
            return False
        # 2. Direct test subdirectory (Pattern 2.D) is compatible with its root package
        if any(
            _is_direct_test_subdir(candidate, bp) for bp in current_batch
        ) and (
            len(current_batch) == 1
            or all(
                bp == b0 or bp.startswith(b0.rstrip("/") + "/")
                for bp in current_batch
            )
        ):
            return True
        is_subdir_path = any(
            candidate.startswith(bp.rstrip("/") + "/")
            or bp.startswith(candidate.rstrip("/") + "/")
            for bp in current_batch
        )
        is_tp_bindings_subdir = (
            "third_party" in candidate.strip("/").split("/") and is_subdir_path
        )
        is_subdir_rel = is_subdir_path and (
            is_tp_bindings_subdir
            or any(
                (
                    candidate.startswith(bp.rstrip("/") + "/")
                    or bp.startswith(candidate.rstrip("/") + "/")
                )
                and (
                    bp in pkg_edges.get(candidate, set())
                    or candidate in pkg_edges.get(bp, set())
                )
                for bp in current_batch
            )
        )
        # 3. Same target type category (do not mix FIDL, host tools, C++, Rust, etc.)
        cand_cat = pkg_category.get(candidate, "unknown")
        batch_cats = {
            pkg_category.get(bp, "unknown")
            for bp in current_batch
            if pkg_category.get(bp, "unknown") not in ("unknown", "test")
        }
        if (
            not is_tp_bindings_subdir
            and cand_cat not in ("unknown", "test")
            and batch_cats
            and cand_cat not in batch_cats
        ):
            return False

        # 4. Single cohesive grouping pattern (scoping_changelists.md Section 2):
        #    - Pattern 2.B: root target + helper subdirectory
        #    - Pattern 2.A: target + sole in-scope consumer
        def _has_test_subpkg(p: str) -> bool:
            return any(
                _is_direct_test_subdir(other_p, p) for other_p in pkg_targets
            )

        is_sole_consumer = len(current_batch) == 1 and any(
            (
                reverse_pkg_edges.get(bp, set()) == {candidate}
                and not _has_test_subpkg(bp)
                and not _has_test_subpkg(candidate)
            )
            or (
                reverse_pkg_edges.get(candidate, set()) == {bp}
                and not _has_test_subpkg(candidate)
                and not _has_test_subpkg(bp)
            )
            for bp in current_batch
        )
        has_dep_edge = bool(
            (pkg_edges[candidate] & set(current_batch))
            or any(candidate in pkg_edges[bp] for bp in current_batch)
        )
        batch_has_internal_dep = any(
            bool(pkg_edges[bp] & set(current_batch))
            and not any(
                _is_direct_test_subdir(bp, o)
                for o in (pkg_edges[bp] & set(current_batch))
            )
            for bp in current_batch
        )
        if is_subdir_rel or is_sole_consumer:
            return not (
                len(current_batch) >= 2
                and not batch_has_internal_dep
                and not any(
                    bp.startswith(b0.rstrip("/") + "/")
                    or b0.startswith(bp.rstrip("/") + "/")
                    or _is_direct_test_subdir(bp, b0)
                    for bp in current_batch[1:]
                )
            )
        # Pattern 2.C: cohesive sibling libraries under the same parent
        # directory without mixing dependency chains or root+child/test groups
        parent_dir = os.path.dirname(b0.rstrip("/"))
        same_parent = os.path.dirname(
            candidate.rstrip("/")
        ) == parent_dir and all(
            os.path.dirname(bp.rstrip("/")) == parent_dir
            for bp in current_batch[1:]
        )
        same_known_cat = (cand_cat in batch_cats) or (
            cand_cat == "test"
            and all(pkg_category.get(bp) == "test" for bp in current_batch)
        )
        if (
            is_subdir_path
            or has_dep_edge
            or batch_has_internal_dep
            or not same_parent
            or not same_known_cat
        ):
            return False
        return True

    def affinity_score(
        candidate: str, current_batch: list[str]
    ) -> tuple[int, int, int, int, int, str]:
        """Scores how closely `candidate` belongs in the same CL as `current_batch`."""
        b0 = current_batch[0]
        is_test_sub = (
            0
            if any(
                _is_direct_test_subdir(candidate, bp) for bp in current_batch
            )
            else 1
        )
        same_p3 = 0 if _pkg_prefix(candidate, 3) == _pkg_prefix(b0, 3) else 1
        direct_chain = 0 if (pkg_edges[candidate] & set(current_batch)) else 1
        same_p2 = 0 if _pkg_prefix(candidate, 2) == _pkg_prefix(b0, 2) else 1
        return (
            is_test_sub,
            same_p3,
            direct_chain,
            same_p2,
            len(pkg_edges[candidate]),
            candidate,
        )

    def classify_batch_kind(batch: list[str], default_label: str) -> str:
        """Classifies a packed CL batch for header badge rendering."""
        if default_label == "UNBLOCKED":
            return "UNBLOCKED"
        has_3p_blocker = any(
            statuses[t][0] == "HARD_BLOCKER" and t.startswith("//third_party/")
            for p in batch
            for t in pkg_targets[p]
        )
        if has_3p_blocker:
            return "3P_BLOCKER"
        has_hard_blocker = any(
            statuses[t][0] == "HARD_BLOCKER"
            for p in batch
            for t in pkg_targets[p]
        )
        if has_hard_blocker:
            return "HARD_BLOCKER"
        has_bridge_blocker = any(
            statuses[t][0] == "SDK_BRIDGE_BLOCKER"
            for p in batch
            for t in pkg_targets[p]
        )
        if has_bridge_blocker:
            return "SDK_BRIDGE_BLOCKER"
        return "BLOCKED"

    def pack_phase(
        phase_pkgs: set[str], already_done: set[str], phase_label: str
    ) -> tuple[list[tuple[str, list[str]]], set[str]]:
        """Greedily packs `phase_pkgs` into topological CL batches of size <= `max_pkgs_per_cl`."""
        done = set(already_done)
        remaining = set(phase_pkgs)
        batches: list[list[str]] = []
        while remaining:
            ready = [p for p in remaining if pkg_edges[p].issubset(done)]
            if not ready:
                # Package-level condensation cycle: start with the package that
                # contains the lowest-wave target and fewest unmet package edges.
                ready = sorted(
                    remaining,
                    key=lambda p: (
                        min(
                            (wave_of.get(t, 0) for t in pkg_targets[p]),
                            default=0,
                        ),
                        len(pkg_edges[p] - done),
                        _pkg_prefix(p, 3),
                        p,
                    ),
                )
            else:
                ready.sort(
                    key=lambda p: (_pkg_prefix(p, 3), len(pkg_edges[p]), p)
                )
            batch = [ready[0]]
            while len(batch) < max_pkgs_per_cl:
                candidates = [
                    p
                    for p in remaining
                    if p not in batch
                    and pkg_edges[p].issubset(done | set(batch))
                    and can_group_in_cl(p, batch)
                ]
                # If `batch` has an unresolved package-level cycle with another
                # package in `remaining`, allow pulling that cycle partner into
                # the same CL if its only unmet dependencies are in `batch`.
                if not candidates:
                    unmet_in_batch = {
                        dep_p
                        for bp in batch
                        for dep_p in (pkg_edges[bp] - (done | set(batch)))
                        if dep_p in remaining
                    }
                    candidates = [
                        p
                        for p in unmet_in_batch
                        if (pkg_edges[p] - (done | set(batch))).issubset(
                            unmet_in_batch
                        )
                    ]
                if not candidates:
                    break
                candidates.sort(key=lambda p: affinity_score(p, batch))
                best = candidates[0]
                batch.append(best)
            batches.append(batch)
            done.update(batch)
            remaining -= set(batch)

        # Merge any 1-package batch into the preceding batch if topological order,
        # scoping_changelists.md grouping rules, and max_pkgs allow.
        merged: list[list[str]] = []
        done_so_far = set(already_done)
        for b in batches:
            if (
                len(b) == 1
                and merged
                and len(merged[-1]) + 1 <= max_pkgs_per_cl
                and pkg_edges[b[0]].issubset(done_so_far)
                and classify_batch_kind(b, phase_label)
                == classify_batch_kind(merged[-1], phase_label)
                and can_group_in_cl(b[0], merged[-1])
            ):
                merged[-1].append(b[0])
            else:
                merged.append(b)
            done_so_far.update(b)

        return [(classify_batch_kind(b, phase_label), b) for b in merged], done

    unblocked_pkgs = {p for p in pkg_targets if not pkg_blocked[p]}
    phase_b_pkgs = {p for p in pkg_targets if pkg_blocked[p]}

    phase_a, done_a = pack_phase(unblocked_pkgs, set(), "UNBLOCKED")
    phase_b, _ = pack_phase(phase_b_pkgs, done_a, "BLOCKED")
    return phase_a, phase_b, pkg_targets, pkg_edges


def main() -> int:
    """CLI entry point for analyzing a GN target or BUILD.gn migration DAG."""
    parser = argparse.ArgumentParser(
        description=(
            "Analyze recursive GN->Bazel dependency & unit-test DAG and compute "
            "topological migration waves and stacked CL plan."
        )
    )
    parser.add_argument(
        "target",
        help=(
            "GN target label (e.g. //src/lib/icu/tools/extractor:icu_data_extractor) "
            "or BUILD.gn path"
        ),
    )
    parser.add_argument(
        "--max-depth",
        type=int,
        default=-1,
        help=(
            "Maximum dependency recursion depth (-1 for unlimited depth, "
            "1 or 2 for fast shallow iteration). Default: -1"
        ),
    )
    parser.add_argument(
        "--include-upstream-tests",
        action="store_true",
        default=False,
        help=(
            "Also expand unit test targets and test_deps for all upstream "
            "packages (by default, only root package tests and upstream "
            "production deps are expanded)."
        ),
    )
    parser.add_argument(
        "--fuchsia-dir",
        default=None,
        help="Optional path to the Fuchsia checkout root directory.",
    )
    parser.add_argument(
        "--gn-bin",
        default=None,
        help="Optional path to the `gn` executable (overrides $GN_BIN / `fx gn`).",
    )
    args = parser.parse_args()

    if args.gn_bin:
        os.environ["GN_BIN"] = args.gn_bin
        _find_gn_command.cache_clear()

    fuchsia_root = find_fuchsia_root(args.fuchsia_dir)
    raw = args.target.strip()
    is_build_gn_arg = raw == "BUILD.gn" or raw.endswith("/BUILD.gn")
    if is_build_gn_arg:
        raw_dir = raw[: -len("BUILD.gn")].rstrip("/")
        norm_dir = os.path.normpath(raw_dir.lstrip("/")).lstrip("/")
        pkg = "//" if norm_dir in ("", ".") else f"//{norm_dir}"
        display_root = f"{pkg.rstrip('/')}/BUILD.gn"
        pkg_targets = parse_build_gn_targets_and_tests(fuchsia_root, pkg)
        non_aggregator_labels = [
            lbl
            for lbl, info in sorted(pkg_targets.items())
            if not (
                info["rule_type"] == "group"
                and info["target_name"] in GN_TEST_AGGREGATOR_NAMES
            )
        ]
        if non_aggregator_labels:
            start_labels = non_aggregator_labels
        elif pkg_targets:
            start_labels = sorted(pkg_targets.keys())
        else:
            start_labels = [normalize_label(pkg)]
    else:
        norm = normalize_label(raw)
        pkg, _ = split_label(norm)
        display_root = norm
        pkg_targets = parse_build_gn_targets_and_tests(fuchsia_root, pkg)
        # Labels generated by a GN template (e.g. `:lib_test` from
        # `with_unit_tests = true`, or `:<fidl>_rust`) are not defined
        # literally in BUILD.gn. Analyze the defining invocation instead of
        # producing a misleading single-node plan.
        start_labels = [resolve_generated_subtarget(norm, pkg_targets)]

    rel_pkg = pkg.lstrip("/")
    gn_file = fuchsia_root / rel_pkg / "BUILD.gn"
    bazel_file = fuchsia_root / rel_pkg / "BUILD.bazel"
    if not gn_file.exists() and not bazel_file.exists():
        print(
            f"ERROR: Neither `{rel_pkg}/BUILD.gn` nor `{rel_pkg}/BUILD.bazel` "
            f"exists under `{fuchsia_root}`.",
            file=sys.stderr,
        )
        return 1

    if not is_build_gn_arg and start_labels[0] != display_root:
        print(
            f"> **Note:** `{display_root}` is generated by the GN template "
            f"invocation `{start_labels[0]}`; analyzing `{start_labels[0]}` "
            "instead.\n"
        )
    elif (
        not is_build_gn_arg
        and gn_file.exists()
        and start_labels[0] not in pkg_targets
    ):
        avail = ", ".join(f"`{k}`" for k in sorted(pkg_targets.keys()))
        print(
            f"> **Note:** Target `{start_labels[0]}` was not found directly in "
            f"`{pkg}/BUILD.gn`. Available targets in `{pkg}/BUILD.gn`: {avail or 'none'}\n"
        )

    (
        edges,
        all_gn_info,
        statuses,
        depths,
        truncated_at_depth,
    ) = build_full_dag_with_tests(
        fuchsia_root,
        start_labels,
        max_depth=args.max_depth,
        include_upstream_tests=args.include_upstream_tests,
    )
    waves, prereqs, initial_in_degree, has_cycle = kahn_topological_sort(
        edges, statuses
    )
    wave_of: dict[str, int] = {
        n: w_idx for w_idx, w in enumerate(waves) for n in w
    }

    # Compute transitive hard blockers for each node by walking reverse
    # prerequisite edges outward from every HARD_BLOCKER. This stays complete
    # even when the final Kahn wave contains a cycle (wave-order propagation
    # would miss nodes whose prerequisites appear later in the same wave).
    dependents_of: dict[str, set[str]] = defaultdict(set)
    for n, n_prereqs in prereqs.items():
        for p in n_prereqs:
            dependents_of[p].add(n)
    transitive_blockers: dict[str, set[str]] = defaultdict(set)
    for blocker in sorted(
        n for n in prereqs if statuses[n][0] in BLOCKER_STATUSES
    ):
        reached = {blocker}
        frontier = deque([blocker])
        while frontier:
            cur = frontier.popleft()
            transitive_blockers[cur].add(blocker)
            for dependent in dependents_of.get(cur, set()):
                if dependent not in reached:
                    reached.add(dependent)
                    frontier.append(dependent)

    depth_str = "unlimited (-1)" if args.max_depth < 0 else str(args.max_depth)
    print(
        f"# Topological Migration Analysis for `{display_root}` (`--max-depth={depth_str}`)\n"
    )

    by_status: dict[str, list[str]] = defaultdict(list)
    for n, (st, _) in sorted(statuses.items()):
        by_status[st].append(n)

    unblocked_in_scope = [
        n
        for n in by_status["UNMIGRATED_IN_SCOPE"]
        if not transitive_blockers.get(n)
    ]
    blocked_in_scope = [
        n
        for n in by_status["UNMIGRATED_IN_SCOPE"]
        if transitive_blockers.get(n)
    ]

    print("## 1. Node Classification Summary")
    print(f"- **Max Depth Setting:** `{depth_str}`")
    print(
        f"- **Total Relevant Nodes (Pruned at Migrated Boundaries):** {len(statuses)}"
    )
    print(
        f"- **`MIGRATED_READY` (Direct Upstream Already in Bazel):** {len(by_status['MIGRATED_READY'])}"
    )
    print(
        f"- **`UNMIGRATED_IN_SCOPE` (In-Tree Targets + Unit Tests to Migrate):** {len(by_status['UNMIGRATED_IN_SCOPE'])}"
    )
    print(
        f"  - ✅ **Unblocked / Migratable without Blockers:** {len(unblocked_in_scope)}"
    )
    print(
        f"  - ⛔ **Transitively Blocked by Blockers:** {len(blocked_in_scope)}"
    )
    print(
        f"- **`SDK_BRIDGE_BLOCKER` (`@gn_targets//` Bridge or `@rules_fuchsia//` SDK Target):** {len(by_status['SDK_BRIDGE_BLOCKER'])}"
    )
    print(
        f"- **`HARD_BLOCKER` (Out-of-Scope / Missing 3p or Custom GN Template):** {len(by_status['HARD_BLOCKER'])}"
    )
    if truncated_at_depth:
        print(
            f"- **`TRUNCATED_AT_MAX_DEPTH` (Unexpanded beyond depth={args.max_depth}):** {len(truncated_at_depth)}\n"
        )
    else:
        print("")

    if by_status["HARD_BLOCKER"] or by_status["SDK_BRIDGE_BLOCKER"]:
        print("## 2. 🚨 BLOCKERS DETECTED (Within Analyzed Depth)")
        for b in by_status["SDK_BRIDGE_BLOCKER"]:
            _, reason = statuses[b]
            print(
                f"- **`{b}`** `[SDK_BRIDGE_BLOCKER]` (depth={depths.get(b, 0)}) -- {reason}"
            )
        for b in by_status["HARD_BLOCKER"]:
            _, reason = statuses[b]
            print(
                f"- **`{b}`** `[HARD_BLOCKER]` (depth={depths.get(b, 0)}) -- {reason}"
            )
        print("")

    root_pkg_for_unres, _ = split_label(start_labels[0])
    unresolved_entries: list[tuple[str, str, list[str]]] = []
    for n in sorted(statuses):
        if statuses[n][0] == "MIGRATED_READY":
            continue
        info = all_gn_info.get(n)
        if not info:
            continue
        unres = set(info.get("unresolved_deps", set()))
        n_pkg, _ = split_label(n)
        if args.include_upstream_tests or n_pkg in (
            root_pkg_for_unres,
            f"{root_pkg_for_unres}/tests",
            f"{root_pkg_for_unres}/test",
        ):
            unres |= set(info.get("unresolved_test_deps", set()))
        if unres:
            unresolved_entries.append(
                (n, info.get("rule_type", "target"), sorted(unres))
            )
    if unresolved_entries:
        print(
            "### ⚠️ Unresolved Interpolated GN Dependencies (Verify with `fx gn desc`)"
        )
        for n, rule, unres_list in unresolved_entries:
            deps_str = ", ".join(f"`{u}`" for u in unres_list)
            print(f"- **`{n}`** (`{rule}`): {deps_str}")
        print("")

    # Section 3: Explicit CL-by-CL Migration Order (Targets in Same Step Packed into Same CL)
    phase_a_cls, phase_b_cls, cl_pkg_targets, cl_pkg_edges = plan_stacked_cls(
        edges,
        statuses,
        wave_of,
        max_pkgs_per_cl=5,
        all_gn_info=all_gn_info,
    )
    all_cls = phase_a_cls + phase_b_cls
    pkg_to_cl: dict[str, int] = {}
    for cl_idx, (_, batch_pkgs) in enumerate(all_cls, 1):
        for p in batch_pkgs:
            pkg_to_cl[p] = cl_idx

    print(
        "## 3. Explicit CL-by-CL Migration Order (Targets in Same Step Packed into Same CL)\n"
    )
    if not all_cls:
        print(
            "✅ All analyzed targets are already migrated and ready in Bazel (`MIGRATED_READY`).\n"
        )
    else:
        print(
            "Every `CL k` below only depends on already-migrated Bazel targets, earlier CLs (`CL < k`), "
            "or targets listed earlier within the same `CL k`.\n"
        )

        def print_cl_list(cl_entries: list[tuple[int, str, list[str]]]) -> None:
            """Prints a numbered list of stacked CLs and their topologically ordered targets."""
            for cl_idx, kind, batch_pkgs in cl_entries:
                all_dep_cls = sorted(
                    {
                        pkg_to_cl[dep_p]
                        for p in batch_pkgs
                        for dep_p in cl_pkg_edges.get(p, set())
                        if dep_p in pkg_to_cl and pkg_to_cl[dep_p] != cl_idx
                    }
                )
                prior_cls = [c for c in all_dep_cls if c < cl_idx]
                forward_cls = [c for c in all_dep_cls if c > cl_idx]
                if prior_cls:
                    req_str = f" *(requires {', '.join(f'CL {c}' for c in prior_cls)})*"
                else:
                    req_str = " *(leaf CL, no prior CL required)*"
                if (
                    len(batch_pkgs) == 2
                    and (
                        batch_pkgs[0] in cl_pkg_edges.get(batch_pkgs[1], set())
                        or batch_pkgs[1]
                        in cl_pkg_edges.get(batch_pkgs[0], set())
                    )
                    and not _is_direct_test_subdir(batch_pkgs[0], batch_pkgs[1])
                    and not batch_pkgs[0].startswith(
                        batch_pkgs[1].rstrip("/") + "/"
                    )
                    and not batch_pkgs[1].startswith(
                        batch_pkgs[0].rstrip("/") + "/"
                    )
                ):
                    req_str += " *(verify sole GN consumer via `fx gn refs` before grouping)*"
                if forward_cls:
                    req_str += (
                        f" *(package-level cycle with {', '.join(f'CL {c}' for c in forward_cls)}; "
                        "split test/subtarget across CLs)*"
                    )
                summary_str = _format_cl_summary(batch_pkgs)
                if kind == "3P_BLOCKER":
                    prefix_tag = "[3P BLOCKER] "
                elif kind == "HARD_BLOCKER":
                    prefix_tag = "[BLOCKER] "
                elif kind == "SDK_BRIDGE_BLOCKER":
                    prefix_tag = "[SDK/BRIDGE BLOCKER] "
                else:
                    prefix_tag = ""
                print(
                    f"- [ ] **CL {cl_idx}: {prefix_tag}{summary_str}**{req_str}"
                )
                # Order all targets across batch_pkgs by wave_of so intra-CL
                # targets are always listed in strict topological order.
                batch_targets = [
                    t for p in batch_pkgs for t in cl_pkg_targets[p]
                ]
                batch_targets.sort(key=lambda t: (wave_of.get(t, 0), t))
                for t in batch_targets:
                    rule = all_gn_info.get(t, {}).get("rule_type", "target")
                    unmig_deps = sorted(prereqs.get(t, set()))
                    dep_note = (
                        f" *(depends on: {', '.join(f'`{d}`' for d in unmig_deps)})*"
                        if unmig_deps
                        else ""
                    )
                    print(f"  - `{t}` (`{rule}`){dep_note}")
                print("")

        if phase_a_cls:
            print(
                f"### Phase A: Unblocked In-Tree Targets (`CL 1` - `CL {len(phase_a_cls)}`, Can Land Immediately)\n"
            )
            indexed_a = [
                (i, kind, b) for i, (kind, b) in enumerate(phase_a_cls, 1)
            ]
            print_cl_list(indexed_a)

        if phase_b_cls:
            start_b = len(phase_a_cls) + 1
            end_b = len(all_cls)
            print(
                f"### Phase B: Blockers & Blocked Downstream Stack (`CL {start_b}` - `CL {end_b}`)\n"
            )
            indexed_b = [
                (i, kind, b) for i, (kind, b) in enumerate(phase_b_cls, start_b)
            ]
            print_cl_list(indexed_b)

    # Check for upstream unit-test-only dependencies (test_deps) when not expanding upstream tests
    if not args.include_upstream_tests and by_status["UNMIGRATED_IN_SCOPE"]:
        tp_map = load_third_party_map(fuchsia_root)
        extra_test_deps: dict[str, list[str]] = defaultdict(list)
        test_cycle_notes: list[str] = []
        for u in sorted(by_status["UNMIGRATED_IN_SCOPE"]):
            tdeps = all_gn_info.get(u, {}).get("test_deps", set())
            u_pkg, _ = split_label(u)
            u_cl = pkg_to_cl.get(u_pkg, 0)
            for td in sorted(tdeps):
                td_pkg, _ = split_label(td)
                td_gn_info = all_gn_info.get(td)
                if td_gn_info is None and not td_pkg.startswith(
                    "//third_party/"
                ):
                    td_gn_info = parse_build_gn_targets_and_tests(
                        fuchsia_root, td_pkg
                    ).get(td)
                td_st, _ = check_bazel_status(
                    fuchsia_root, td, tp_map, td_gn_info
                )
                if td_st == "MIGRATED_READY":
                    continue
                if td not in statuses:
                    extra_test_deps[td].append(u)
                else:
                    td_cl = pkg_to_cl.get(td_pkg, 0)
                    if td_cl > u_cl > 0:
                        test_cycle_notes.append(
                            f"- `{u}` (CL {u_cl}) has `test_deps` on `{td}` (CL {td_cl}); keep `{u}` unit tests in GN until CL {td_cl}."
                        )
        if extra_test_deps or test_cycle_notes:
            print("### Upstream Unit-Test (`test_deps`) Notes\n")
            for td, consumers in sorted(extra_test_deps.items()):
                cons_str = ", ".join(f"`{c}`" for c in consumers)
                print(
                    f"- Additional `test_deps` target `{td}` (used by unit tests of {cons_str})"
                )
            for note in test_cycle_notes:
                print(note)
            print("")

    print("## 4. Topological Migration Waves (Kahn's In-Degree Reference)")
    if not waves:
        print(
            "\n✅ All analyzed targets are already migrated and ready in Bazel (`MIGRATED_READY`)."
        )
    for idx, wave in enumerate(waves):
        if has_cycle and idx == len(waves) - 1:
            print(
                f"\n### Wave {idx} (WARNING: dependency cycle detected among remaining targets)"
            )
        else:
            print(
                f"\n### Wave {idx} (in-degree = 0 when Wave < {idx} complete)"
            )
        for n in wave:
            st, reason = statuses[n]
            rule = all_gn_info.get(n, {}).get("rule_type", "target")
            indeg = initial_in_degree.get(n, 0)
            d_val = depths.get(n, 0)
            wait_list = sorted(prereqs.get(n, set()))
            wait_str = (
                f" (waits on: {', '.join(f'`{w}`' for w in wait_list)})"
                if wait_list
                else " (initial in-degree = 0, leaf)"
            )
            trunc_str = (
                f" ⏸️ [TRUNCATED at depth={args.max_depth}]"
                if n in truncated_at_depth
                else ""
            )
            t_blockers = sorted(transitive_blockers.get(n, set()) - {n})
            if st == "HARD_BLOCKER":
                badge = "🚨 [HARD_BLOCKER]"
            elif st == "SDK_BRIDGE_BLOCKER":
                badge = "🌉 [SDK_BRIDGE_BLOCKER]"
            elif t_blockers:
                badge = (
                    f"⛔ [BLOCKED by {', '.join(f'`{b}`' for b in t_blockers)}]"
                )
            else:
                badge = "✅ [MIGRATABLE]"
            print(
                f"- {badge} `{n}` (`{rule}`, depth={d_val}, initial in-degree={indeg}){wait_str}{trunc_str}"
            )
            print(f"  - Status: {reason}")

    print("\n## 5. Direct Upstream Dependencies Already Migrated (Pruned)")
    migrated_upstream = [
        n for n in by_status["MIGRATED_READY"] if depths.get(n, 0) > 0
    ]
    if not migrated_upstream:
        print("- *(None)*")
    for n in migrated_upstream:
        _, reason = statuses[n]
        print(f"- `{n}` (depth={depths.get(n, 0)}) -- {reason}")

    return 0


if __name__ == "__main__":
    sys.exit(main())
