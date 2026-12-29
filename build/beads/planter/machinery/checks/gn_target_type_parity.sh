#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -euo pipefail

# Deterministic check that a migration keeps the type of every GN target it
# converts, and in particular the link semantics of C/C++ libraries. A GN
# source_set links all of its objects into every dependent; a static_library
# (and a Bazel cc_library without `alwayslink = True`) only the objects that
# resolve undefined symbols. Switching silently drops static initializers and
# other unreferenced objects (or links objects that were left out before), which
# builds do not catch.
#
# For each directory of the change whose BUILD.gn existed at
# $PLANTER_CHANGE_BASE, every GN target is compared with what replaces it:
# - If the target still exists in BUILD.gn (bazel2gn, or a GN target kept by
#   hand), its GN type must not change. bazel2gn emits a cc_library or
#   fx_cc_library as `static_library()` unless it sets `alwayslink = True`,
#   which makes it a `source_set()`.
#   1. source_set_became_static_library (error): add `alwayslink = True`
#      (unless the library is header-only with no compiled sources).
#   2. static_library_became_source_set (error): remove `alwayslink = True`.
#   2b. header_only_library_with_alwayslink (error): remove `alwayslink = True`
#      from a header-only `cc_library` or `fx_cc_library` unless it dual-builds
#      a pre-migration GN `source_set()` below `## BAZEL2GN SENTINEL` (where
#      `alwayslink = True` makes `bazel2gn` preserve `source_set()`).
#   3. gn_target_type_changed (error): any other type change (e.g. an
#      sdk_source_set, or a GN-only wrapper template replaced by the rules it
#      generates). Dispute it in the CoderReport if the new type is equivalent.
#      Exception: with `build/bazel/rules/testing/fx_test.bzl` in the checkout, a
#      GN test package (or host test) may become a `bazel_test_suite` of the same
#      name exporting its migrated Bazel tests (C++ and Rust alike: tests move to
#      Bazel and bazel2gn does not translate them). Usually the GN test target is
#      just deleted because an area `bazel_test_suite` pattern covers the package,
#      and deleted test targets are never flagged here. A GN host binary or
#      `install_host_tools` target (`rustc_binary`, `go_binary`, `executable`,
#      `install_host_tools`) may likewise become a `bazel_host_tool` (or a
#      forwarding `group` in a `BUILD.gn` that defines a `bazel_host_tool`), a
#      GN `fuchsia_package` or `fuchsia_package_with_single_component` migrated
#      to `fx_package` in `BUILD.bazel` may become a `bazel_fuchsia_package` of
#      the same name for remaining GN dependents, a GN `fuchsia_test_package`
#      or `fuchsia_unittest_package` cut over to a Bazel test package
#      (`fx_package` + `fx_test`, `fx_unittest_package`, or
#      `fuchsia_test_package`/`fuchsia_unittest_package`) may become a
#      `bazel_fuchsia_package` (non-sentinel cutover only, for remaining GN
#      `subpackages`/`package_deps` consumers) or `bazel_fuchsia_test_package`
#      bridge of the same name, and a
#      `bazel_input_file` or `bazel_input_directory` whose generator moved to
#      Bazel may become an empty `group` for soft transitions, or stay above
#      `## BAZEL2GN SENTINEL` when its generator still syncs below the sentinel
#      as a native GN target or stays above the sentinel as an unmigrated native
#      GN target (for example, a GN package/placeholder imported by a Bazel
#      `fuchsia_prebuilt_*` or `@gn_targets` consumer rule; keeping
#      `bazel_input_file` for a `bazel_host_tool` or Bazel-migrated generator
#      without a native GN generator, or leaving unbacked
#      `@gn_targets//.../<pkg>` references under `build/bazel/`, is an error).
#      A pure single-target forwarding `group("<outer>")` whose sole
#      same-package convertible target `:<inner>` has no external callers may
#      also fold `:<inner>` directly into `<tmpl>("<outer>")`. Conversely, when
#      `BUILD.bazel` defines a `fuchsia_prebuilt_package` (or
#      `fuchsia_prebuilt_test_package`) occupying `"<name>"`, a pre-migration
#      `fuchsia_driver_component("<name>")` or `fuchsia_component("<name>")`
#      may become a pure single-target forwarding `group("<name>")` above
#      `## BAZEL2GN SENTINEL` pointing to the bazel2gn-generated target of the
#      same GN type below the sentinel. A
#      `fuchsia_test_component` without `test_type` and a `testonly`
#      `fuchsia_component` may convert in either direction (helper components
#      become `fuchsia_component` via `fx_component(testonly = True)`, while
#      test roots in `fx_package(test_components = [...])` become
#      `fuchsia_test_component` via `fx_test_component`), because
#      `//build/components/fuchsia_test_component.gni` only adds
#      `testonly = true` and `test_type` metadata to `fuchsia_component`.
#      A GN `fuchsia_library_fuzzer` may become `cpp_fuzzer` emitted by
#      `bazel2gn` for `cc_fuzzer`, because `//build/cpp/cpp_fuzzer.gni`
#      forwards directly to `fuchsia_library_fuzzer` when `is_fuchsia` is true
#      with identical `default_executable_configs` defaults.
#      A C++ umbrella `group()` (forwarding deps/configs with no metadata) may
#      likewise become a sourceless or header-only `source_set()` or
#      `static_library()` generated below `## BAZEL2GN SENTINEL` from a
#      `cc_library` or `fx_cc_library` with no compiled sources in `BUILD.bazel`
#      (headers in `hdrs`/`srcs` matching `HEADER_EXTS` compile zero files),
#      because `bazel2gn` has no C++ rule emitting a multi-dep `group()` with
#      `public_configs` and Bazel requires shared headers to be declared.
#      A GN C++ `test` may become the `cc_test_executable` that bazel2gn emits
#      for `fx_cc_test_binary` (INFO test_became_cc_test_executable: it installs
#      to `bin/` and no longer registers a host test by itself; ERROR
#      host_test_lost when GN built it on host and no hand-written GN
#      `host_test()` in the BUILD.gn runs it anymore). A testonly GN
#      `executable` may likewise become that `cc_test_executable` (INFO
#      executable_became_cc_test_executable).
#      A GN `cc_test_executable` may become the testonly `executable` that
#      bazel2gn emits for `fx_cc_binary(testonly = True)`, but:
#   6. cc_test_executable_lost_lto_config (error): the `executable` lacks the
#      `//build/config/lto:no-fat-lto-objects-linking` config that
#      `cc_test_executable` adds unless `disable_lto = false`; use
#      `fx_cc_test_binary` (or set the config with `build_flags` on the
#      `fx_cc_binary`).
#      A GN Starnix Linux wrapper (`starnix_linux_executable`,
#      `starnix_linux_rustc_binary`, `starnix_linux_loadable_module`) may become
#      the bazel2gn-generated `linux_resource()` paired with its same-package
#      Linux binary target (`executable` / `cc_test_executable` /
#      `loadable_module` / `rustc_binary`), provided `starnix_linux_executable`
#      preserves `exclude_toolchain_tags = [ "instrumented" ]` via
#      `disable_instrumentation = True`.
#      A pre-migration conditional `if (is_fuchsia) { fuchsia_fuzzer_package(...) }
#      else { group(...) }` target may become an unconditional bazel2gn-generated
#      `fuchsia_fuzzer_package()` below `## BAZEL2GN SENTINEL` (since
#      `//build/fuzzing/fuchsia_fuzzer_package.gni` already expands to a forwarding
#      `group()` on non-default toolchains), unless GN at `change_base` referenced
#      `:<name>($host_toolchain)` without preserving the underlying host fuzzer
#      deps (`host_fuzzer_group_lost`).
# - If the GN target is gone (BUILD.gn deleted in a full removal, or the target
#   removed) and BUILD.bazel defines a cc_library or fx_cc_library of the same
#   name, its `alwayslink` must match the GN type:
#   4. source_set_without_alwayslink (error): a former source_set lacks
#      `alwayslink = True`.
#   5. static_library_with_alwayslink (error): a former static_library sets
#      `alwayslink = True`.
# - If a convertible non-test base GN target is missing from both BUILD.bazel
#   and BUILD.gn, emit `missing_migrated_target` (error), unless the dropped
#   target is provably unbuildable dead code (declares pre-existing missing
#   static source files at both change base and working tree, or transitively
#   depends on such a dropped target in the same package, with zero external or
#   live same-package callers), in which case emit
#   `dropped_unbuildable_dead_target` (INFO).

WORKDIR="${PLANTER_WORKDIR:-.}"
TARGET_DIR="${PLANTER_TARGET_DIR:-}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

python3 - "$WORKDIR" "$TARGET_DIR" "$SCRIPT_DIR" <<'PYEOF'
import ast
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, sys.argv[3])
try:
    import planter_check_lib as pcl
except ImportError:
    pcl = None
try:
    import rdeps_lib as _rl
except ImportError:
    _rl = None

workdir = os.path.abspath(sys.argv[1])
target_dir = (
    pcl.normalize_target_dir(sys.argv[2], workdir=workdir)
    if pcl is not None
    else sys.argv[2].strip().strip("/")
)
git_root, repo_prefix = (
    pcl.resolve_git_context(
        workdir, target_dirs=[target_dir] if target_dir else None
    )
    if pcl is not None
    else (workdir, "")
)
# Resolve change_base via planter_check_lib so rebased commits and committed
# migration patchsets compare against the pre-migration base revision.
change_base = (
    os.environ.get("PLANTER_RESOLVED_CHANGE_BASE", "").strip()
    or (
        pcl.resolve_change_base(
            workdir, target_dirs=[target_dir] if target_dir else None
        )
        if pcl is not None
        else ""
    )
    or os.environ.get("PLANTER_CHANGE_BASE", "").strip()
    or "HEAD"
)


def _emit(findings, category, severity, file, line, message, remediation=""):
    d = {
        "source": "gn_target_type_parity",
        "category": category,
        "severity": severity,
        "file": file,
        "line": line,
        "message": message,
    }
    if remediation:
        d["remediation"] = remediation
    findings.append(d)

GN_TARGET = re.compile(r'\b([A-Za-z_]\w*)\(\s*"([^"$]+)"\s*\)\s*\{')
GN_TEMPLATE = re.compile(r'\btemplate\(\s*"([^"$]+)"\s*\)\s*\{')
GN_INNER_TARGET = re.compile(r'\b([A-Za-z_]\w*)\(\s*([^)]+?)\s*\)\s*\{')
TARGET_NAME_ARGS = {
    "target_name",
    '"$target_name"',
    '"${target_name}"',
    "invoker.target_name",
    '"$invoker.target_name"',
    '"${invoker.target_name}"',
}
NOT_TARGETS = {"template", "declare_args", "foreach", "forward_variables_from", "if", "config"}
CC_RULE = re.compile(r'(?<![\w.])(cc_library|fx_cc_library)\s*\(')
BAZEL_NAME = re.compile(r'\bname\s*=\s*"([^"]+)"')
ALWAYSLINK = re.compile(r'\balwayslink\s*=\s*(True|False)\b')
GN_TEST_TEMPLATES = {
    "fuchsia_unittest_package",
    "fuchsia_test_package",
    "fuchsia_unittest_component",
    "fuchsia_test_component",
    "fuchsia_test",
    "bootfs_test",
    "python_host_test",
    "python_mobly_test",
    "python_perf_test",
    "host_test",
    "rustc_test",
    "go_test",
    "test",
}
GN_HOST_TOOL_TEMPLATES = {
    "rustc_binary",
    "go_binary",
    "python_binary",
    "sdk_executable_host_tool",
    "sdk_go_binary_host_tool",
    "sdk_rustc_binary_host_tool",
    "sdk_host_tool",
    "executable",
    "install_host_tools",
    "install_python_tool",
    "ffx_tool",
}
GN_BAZEL_INPUT_TEMPLATES = {
    "bazel_input_file",
    "bazel_input_directory",
}
GN_PACKAGE_TEMPLATES = {
    "fuchsia_package",
    "fuchsia_package_with_single_component",
    "fuchsia_driver_package",
}
GN_TEST_PACKAGE_TEMPLATES = {
    "fuchsia_test_package",
    "fuchsia_unittest_package",
}
BAZEL_TEST_PACKAGE_BRIDGE_TEMPLATES = {
    "bazel_fuchsia_package",
    "bazel_fuchsia_test_package",
}
GN_CONVERTIBLE_SYMMETRY_TEMPLATES = {
    "static_library",
    "source_set",
    "shared_library",
    "library_headers",
    "rustc_library",
    "rustc_macro",
    "go_library",
    "python_library",
    "fidl",
    "fostr_fidl",
    "bind_library",
    "driver_bind_rules",
    "fuchsia_cc_driver",
    "fuchsia_rust_driver",
    "fuchsia_driver_component",
    "fuchsia_driver_dml",
    "fuchsia_driver_dml_cpp_parser",
    "fuchsia_driver_dml_rust_parser",
    "devicetree_visitor",
    "dtb",
    "ffx_plugin",
    "ffx_tool",
    "sdk_source_set",
    "sdk_static_library",
    "sdk_shared_library",
    "zx_library",
}


def is_testonly_target(gn_text, name):
    if not gn_text:
        return False
    code = blank_comments(gn_text)
    pat = re.compile(r'\b[A-Za-z_]\w*\(\s*"' + re.escape(name) + r'"\s*\)\s*\{')
    for m in pat.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        if re.search(r"\btestonly\s*=\s*true\b", body):
            return True
    return False


# Check whether any build file outside `pkg` still references `//<pkg>:<target_name>`.
def has_external_target_refs(pkg, target_name):
    pkg_base = os.path.basename(pkg)
    grep_args = [
        "-l",
        "-F",
        f"{pkg_base}:{target_name}",
        "--",
        "BUILD.gn",
        "BUILD.bazel",
        "*.gni",
        "*.bzl",
        "**/BUILD.gn",
        "**/BUILD.bazel",
    ]
    if pcl is not None:
        hit_files = pcl.git_grep_ws_files(
            workdir, grep_args, git_root=git_root, repo_prefix=repo_prefix
        )
    else:
        try:
            out = subprocess.check_output(
                ["git", "-C", git_root, "grep"] + grep_args,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            hit_files = [r.strip().strip("/") for r in out.splitlines() if r.strip()]
        except Exception:
            return False
    pat = re.compile(
        r'"@?(?://'
        + re.escape(pkg)
        + r"|(?:[^\"\s:]*/)*"
        + re.escape(pkg_base)
        + r"):"
        + re.escape(target_name)
        + r'(?:["(])'
    )
    for rel in hit_files:
        rel = rel.strip().strip("/")
        if not rel or rel == pkg or rel.startswith(pkg + "/"):
            continue
        txt = new_text(rel) or ""
        if pat.search(blank_comments(txt)):
            return True
    return False


# Identify pure single-target forwarding `group("<outer>")` targets in `before` whose
# same-package convertible target `:<inner>` was folded directly into `<outer>`.
def find_folded_forwarding_groups(gn_text, old_map, new_map, bazel_names, pkg):
    folded_from_group = {}
    folded_into_group = {}
    if not gn_text:
        return folded_from_group, folded_into_group
    code = blank_comments(gn_text)
    allowed_group_attrs = {"public_deps", "deps", "visibility", "testonly"}
    convertible = GN_CONVERTIBLE_SYMMETRY_TEMPLATES | {"rustc_library_with_features"}
    for m in GN_TARGET.finditer(code):
        tmpl, outer = m.group(1), m.group(2)
        if tmpl != "group" or old_map.get(outer, (set(), 0))[0] != {"group"}:
            continue
        body = code[m.end() - 1 : call_end(code, m.end() - 1)][1:-1]
        attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", body))
        if not attrs or not (attrs <= allowed_group_attrs):
            continue
        deps = []
        for dm in re.finditer(
            r"(?<![\w.])(?:public_deps|deps)\s*\+?=\s*\[([^\]]*)\]", body
        ):
            deps.extend(re.findall(r'"([^"]+)"', dm.group(1)))
        if len(deps) != 1 or "(" in deps[0]:
            continue
        dep = deps[0].strip()
        if dep.startswith(":"):
            inner = dep[1:]
        elif dep.startswith(f"//{pkg}:"):
            inner = dep[len(f"//{pkg}:") :]
        else:
            continue
        if inner == outer or inner not in old_map:
            continue
        inner_types = old_map[inner][0]
        if not (inner_types <= convertible):
            continue
        if is_testonly_target(gn_text, outer) != is_testonly_target(gn_text, inner):
            continue
        if inner in new_map or inner in bazel_names:
            continue
        if outer not in new_map and outer not in bazel_names:
            continue
        if outer in new_map and new_map[outer][0] == {"group"}:
            continue
        if has_external_target_refs(pkg, inner):
            continue
        folded_from_group[outer] = inner
        folded_into_group[inner] = outer
    return folded_from_group, folded_into_group


BAZEL2GN_SENTINEL_RE = re.compile(r"(?m)^\s*## BAZEL2GN SENTINEL\b")
BAZEL_HOST_WRAPPER_TEMPLATES = {
    "bazel_host_tool",
    "bazel_py_host_tool",
    "bazel_ffx_tool",
}
BAZEL_WRAPPER_TEMPLATES = BAZEL_HOST_WRAPPER_TEMPLATES | {
    "bazel_fuchsia_package",
    "bazel_driver_package",
    "bazel_fuchsia_test_package",
}
PREBUILT_RULE_RE = re.compile(r"(?<![\w.])fuchsia_prebuilt_\w+\s*\(")


# Resolve a same-package GN label (`:foo`, `//<pkg>:foo`, or `//<pkg>`) to its target name.
def resolve_same_pkg_gn_target(label_str, pkg):
    gen = label_str.split("(")[0].strip()
    if gen.startswith(":"):
        return gen[1:]
    if gen.startswith(f"//{pkg}:"):
        return gen[len(f"//{pkg}:") :]
    if gen == f"//{pkg}":
        return os.path.basename(pkg)
    return None


# Map each same-package GN generator referenced by `bazel_input_file` /
# `bazel_input_directory` in `gn_text` to the `@gn_targets` target name(s) it
# exports (`gn_targets_name` if specified, otherwise the generator's name).
def _bazel_input_exports_by_generator(gn_text, pkg):
    exports = {}
    if not gn_text:
        return exports
    code = blank_comments(gn_text)
    input_pat = re.compile(
        r'\b(?:bazel_input_file|bazel_input_directory)\(\s*"([^"$]+)"\s*\)\s*\{'
    )
    for m in input_pat.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        gm = re.search(r'\bgenerator\s*=\s*"([^"]+)"', body)
        if not gm:
            continue
        gname = resolve_same_pkg_gn_target(gm.group(1), pkg)
        if not gname:
            continue
        nm = re.search(r'\bgn_targets_name\s*=\s*"([^"]+)"', body)
        exports.setdefault(gname, set()).add(nm.group(1) if nm else gname)
    return exports


# Collect Bazel target names in `bazel_text` that wrap or import GN outputs
# (e.g. `fuchsia_prebuilt_*` rules, or any rule call referencing
# `@gn_targets//.../<pkg>:<exported>` for its own name or that generator's
# `gn_targets_name`) rather than building a migrated Bazel replacement.
def bazel_gn_targets_wrapper_names(bazel_text, pkg, input_exports_by_gen=None):
    if not bazel_text:
        return set()
    gn_ref_re = re.compile(
        r"^@gn_targets//(?:[^\s\"':]+/)?"
        + re.escape(pkg)
        + r"(?::([^\s\"',)\]]+))?$"
    )
    pkg_default = os.path.basename(pkg)
    wrappers = set()
    try:
        tree = ast.parse(bazel_text)
    except SyntaxError:
        code = blank_comments(bazel_text)
        for m in PREBUILT_RULE_RE.finditer(code):
            body = code[m.end() - 1 : call_end(code, m.end() - 1)]
            nm = BAZEL_NAME.search(body)
            if nm:
                wrappers.add(nm.group(1))
        return wrappers

    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        rule_name = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else (node.func.attr if isinstance(node.func, ast.Attribute) else "")
        )
        tname = None
        for kw in node.keywords:
            if (
                kw.arg == "name"
                and isinstance(kw.value, ast.Constant)
                and isinstance(kw.value.value, str)
            ):
                tname = kw.value.value
                break
        if not tname:
            continue
        if rule_name.startswith("fuchsia_prebuilt_"):
            wrappers.add(tname)
            continue
        expected_refs = {tname} | set((input_exports_by_gen or {}).get(tname, ()))
        for sub in ast.walk(node):
            if isinstance(sub, ast.Constant) and isinstance(sub.value, str):
                rm = gn_ref_re.match(sub.value.strip())
                if rm and (rm.group(1) or pkg_default) in expected_refs:
                    wrappers.add(tname)
                    break
    return wrappers


# Collect `(valid_input_names, exported_gn_targets)` for `bazel_input_*` targets
# kept above `## BAZEL2GN SENTINEL` (or in a sentinel-free `BUILD.gn`) whose
# same-package generator either still syncs below the sentinel as a native GN
# target during a staged `bazel2gn` dual-build migration, or stays above the
# sentinel as an unmigrated native GN target (not wrapped by a Bazel wrapper
# template and not replaced by a non-wrapper target in `BUILD.bazel`).
def active_dual_build_bazel_inputs(
    gn_text, pkg, has_bazel_host_tool, migrated_bazel_names=None
):
    if not gn_text or has_bazel_host_tool:
        return set(), set()
    m_sent = BAZEL2GN_SENTINEL_RE.search(gn_text)
    if m_sent:
        above_raw = gn_text[: m_sent.start()]
        below_raw = "#" + gn_text[m_sent.end() :]
        below_types = gn_types(below_raw)
    else:
        above_raw = gn_text
        below_raw = ""
        below_types = {}
    above_types = gn_types(above_raw)
    migrated = migrated_bazel_names if migrated_bazel_names is not None else set()
    below_native = {
        tname
        for tname, (ttypes, _) in below_types.items()
        if ttypes and not (ttypes & BAZEL_WRAPPER_TEMPLATES)
    }
    above_gn_only_native = {
        tname
        for tname, (ttypes, _) in above_types.items()
        if ttypes
        and not (ttypes & BAZEL_WRAPPER_TEMPLATES)
        and tname not in below_types
        and tname not in migrated
    }
    valid_generators = below_native | above_gn_only_native
    if not valid_generators:
        return set(), set()
    above_code = blank_comments(above_raw)
    below_code = blank_comments(below_raw)
    input_pat = re.compile(
        r'\b(?:bazel_input_file|bazel_input_directory)\(\s*"([^"$]+)"\s*\)\s*\{'
    )
    below_input_names = {m.group(1) for m in input_pat.finditer(below_code)}
    per_name_valid = {}
    per_name_exported = {}
    for m in input_pat.finditer(above_code):
        iname = m.group(1)
        if iname in below_input_names:
            per_name_valid[iname] = False
            continue
        body = above_code[m.end() - 1 : call_end(above_code, m.end() - 1)]
        gm = re.search(r'\bgenerator\s*=\s*"([^"]+)"', body)
        if not gm:
            per_name_valid[iname] = False
            continue
        gname = resolve_same_pkg_gn_target(gm.group(1), pkg)
        if not gname or gname not in valid_generators:
            per_name_valid[iname] = False
            continue
        per_name_valid.setdefault(iname, True)
        nm = re.search(r'\bgn_targets_name\s*=\s*"([^"]+)"', body)
        per_name_exported.setdefault(iname, set()).add(nm.group(1) if nm else gname)
    valid_names = {k for k, ok in per_name_valid.items() if ok}
    exported_targets = {
        t for k in valid_names for t in per_name_exported.get(k, ())
    }
    return valid_names, exported_targets


# Check whether `bazel_input_*("<name>")` wraps a generator that moved to Bazel
# (a non-wrapper target in `BUILD.bazel` or a GN Bazel wrapper template) without
# an active native GN generator kept above or synced below `## BAZEL2GN SENTINEL`.
def bazel_input_generator_migrated(
    gn_text, name, pkg, migrated_bazel_names, new_map, valid_dual_inputs
):
    if not gn_text or name in valid_dual_inputs:
        return False
    code = blank_comments(gn_text)
    pat = re.compile(
        r'\b(?:bazel_input_file|bazel_input_directory)\(\s*"'
        + re.escape(name)
        + r'"\s*\)\s*\{'
    )
    for m in pat.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        gm = re.search(r'\bgenerator\s*=\s*"([^"]+)"', body)
        if not gm:
            continue
        gname = resolve_same_pkg_gn_target(gm.group(1), pkg)
        if not gname:
            continue
        gtypes = new_map.get(gname, (set(), 0))[0]
        if gname in migrated_bazel_names or bool(gtypes & BAZEL_WRAPPER_TEMPLATES):
            return True
    return False


def git_lines(args):
    if pcl is not None:
        return pcl.git_lines(git_root, args)
    try:
        out = subprocess.check_output(
            ["git", "-C", git_root] + args, stderr=subprocess.DEVNULL, text=True
        )
    except Exception:
        return []
    return [l.strip() for l in out.splitlines() if l.strip()]


def git_ws_lines(args):
    if pcl is not None:
        return pcl.git_ws_lines(git_root, args, repo_prefix=repo_prefix)
    return git_lines(args)


def old_text(rel):
    if pcl is not None:
        return pcl.git_show(
            git_root, change_base, rel, repo_prefix=repo_prefix, default=None
        )
    try:
        return subprocess.check_output(
            ["git", "-C", git_root, "show", f"{change_base}:{rel}"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except Exception:
        return None


def new_text(rel):
    try:
        with open(os.path.join(workdir, rel), encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return None


def blank_comments(text):
    """Blanks out `#` comments (GN and Starlark) without moving offsets."""
    out, i, n, quote = [], 0, len(text), None
    while i < n:
        c = text[i]
        if quote:
            if c == "\\":
                out.append(text[i : i + 2])
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
        elif c == "#":
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
            continue
        out.append(c)
        i += 1
    return "".join(out)


def line_of(code, offset):
    return code.count("\n", 0, offset) + 1


def call_end(code, open_paren):
    """Index just past the `)` or `}` closing the `(` or `{` at code[open_paren] (comments are already blank)."""
    depth, quote, i = 0, None, open_paren
    while i < len(code):
        c = code[i]
        if quote:
            if c == "\\":
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return len(code)


def gn_target_body(text, tmpl, name):
    """Returns the `{...}` body of `tmpl("name")` in GN `text` (comments blanked), or None."""
    if not text:
        return None
    code = blank_comments(text)
    m = re.search(r"\b" + re.escape(tmpl) + r'\(\s*"' + re.escape(name) + r'"\s*\)\s*\{', code)
    if not m:
        return None
    return code[m.end() - 1 : call_end(code, m.end() - 1)]


# Check whether a GN component target body (or its enclosing BUILD.gn file scope) sets testonly.
def is_gn_component_testonly(gn_text, comp_body):
    if not comp_body or re.search(r"\btestonly\s*=\s*false\b", comp_body):
        return False
    if re.search(r"\btestonly\s*=\s*true\b", comp_body):
        return True
    if not gn_text:
        return False
    code = blank_comments(gn_text)
    top_chars = []
    depth, quote, i = 0, None, 0
    while i < len(code):
        c = code[i]
        if quote:
            if c == "\\":
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
        elif c == "{":
            depth += 1
        elif c == "}":
            depth = max(0, depth - 1)
        elif depth == 0:
            top_chars.append(c)
        i += 1
    return re.search(r"(?m)^\s*testonly\s*=\s*true\b", "".join(top_chars)) is not None


# Check bidirectional equivalence between `fuchsia_test_component` without `test_type`
# and `testonly` `fuchsia_component` (//build/components/fuchsia_test_component.gni).
def equivalent_test_component_templates(before_gn, after_gn, orig_name, name, old_types, new_types):
    if old_types == {"fuchsia_test_component"} and new_types == {"fuchsia_component"}:
        old_body = gn_target_body(before_gn, "fuchsia_test_component", orig_name)
        new_body = gn_target_body(after_gn, "fuchsia_component", name)
        if (
            old_body is not None
            and new_body is not None
            and not re.search(r"\btest_type\s*=", old_body)
            and is_gn_component_testonly(after_gn, new_body)
        ):
            return ("fuchsia_test_component", "fuchsia_component")
    elif old_types == {"fuchsia_component"} and new_types == {"fuchsia_test_component"}:
        old_body = gn_target_body(before_gn, "fuchsia_component", orig_name)
        new_body = gn_target_body(after_gn, "fuchsia_test_component", name)
        if (
            old_body is not None
            and new_body is not None
            and is_gn_component_testonly(before_gn, old_body)
            and not re.search(r"\btest_type\s*=", new_body)
        ):
            return ("fuchsia_component", "fuchsia_test_component")
    return None


def gn_types(text):
    """Maps each GN target name to the set of templates defining it (resolving file-local templates)."""
    code = blank_comments(text)
    local_templates = {}
    tmpl_spans = []
    for m in GN_TEMPLATE.finditer(code):
        end = call_end(code, m.end() - 1)
        tmpl_spans.append((m.start(), end))
        body = code[m.end() : end - 1]
        # Resolve the primary rule/template invoked with `target_name` even when the
        # template also creates internal helper side-targets (e.g. generated_file or
        # config components).
        nested_tmpl_spans = [
            (nm.start(), call_end(body, nm.end() - 1))
            for nm in GN_TEMPLATE.finditer(body)
        ]
        target_name_tmpls = set()
        for im in GN_INNER_TARGET.finditer(body):
            if any(s <= im.start() < e for s, e in nested_tmpl_spans):
                continue
            inner_tmpl, arg = im.group(1), im.group(2).strip()
            if inner_tmpl in NOT_TARGETS:
                continue
            if arg in TARGET_NAME_ARGS:
                target_name_tmpls.add(inner_tmpl)
        if target_name_tmpls:
            local_templates[m.group(1)] = target_name_tmpls
    for _ in range(len(local_templates)):
        for k, vals in list(local_templates.items()):
            expanded = set()
            for v in vals:
                expanded |= local_templates.get(v, {v})
            local_templates[k] = expanded
    out = {}
    for m in GN_TARGET.finditer(code):
        if any(s <= m.start() < e for s, e in tmpl_spans):
            continue
        tmpl, name = m.group(1), m.group(2)
        if tmpl in NOT_TARGETS:
            continue
        types, line = out.get(name, (set(), line_of(code, m.start())))
        types |= local_templates.get(tmpl, {tmpl})
        out[name] = (types, line)
    return out


def bazel_cc_libraries(text):
    """Maps each cc_library/fx_cc_library name in BUILD.bazel to (rule, alwayslink, line)."""
    code = blank_comments(text)
    out = {}
    for m in CC_RULE.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        name = BAZEL_NAME.search(body)
        if not name:
            continue
        al = ALWAYSLINK.search(body)
        out[name.group(1)] = (m.group(1), bool(al) and al.group(1) == "True", line_of(code, m.start()))
    return out


HEADER_EXTS = (".h", ".hh", ".hpp", ".hxx", ".inc", ".ipp", ".inl", ".h++")
COMPILED_SRC_EXTS = (".c", ".cc", ".cpp", ".cxx", ".c++", ".S", ".s", ".asm", ".m", ".mm")


# Check whether a C/C++ library in GN and Bazel is header-only (declares headers
# and has no compiled C/C++/assembly sources), so `alwayslink = True` is unnecessary
# and bazel2gn's default `static_library()` output is equivalent to `source_set()`.
def is_header_only_cc_library(before_gn, orig_name, bazel_text, name):
    if not bazel_text:
        return False
    code = blank_comments(bazel_text)
    bazel_body = None
    for m in CC_RULE.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        nm = BAZEL_NAME.search(body)
        if nm and nm.group(1) == name:
            bazel_body = body
            break
    if not bazel_body:
        return False
    has_header_srcs = False
    for sm in re.finditer(r"(?<![\w.])srcs\s*=\s*(\[[^\]]*\]|[A-Za-z_]\w*)", bazel_body):
        rhs = sm.group(1).strip()
        if not rhs.startswith("["):
            return False
        items = re.findall(r'"([^"]+)"', rhs)
        if any(not it.endswith(HEADER_EXTS) for it in items):
            return False
        if items:
            has_header_srcs = True
    if re.search(r"(?<![\w.])srcs\s*=\s*select\s*\(", bazel_body):
        return False
    has_bazel_hdrs = has_header_srcs or bool(re.search(r"(?<![\w.])hdrs\s*=", bazel_body))
    if before_gn and orig_name:
        gn_code = blank_comments(before_gn)
        pat = re.compile(r'\b[A-Za-z_]\w*\(\s*"' + re.escape(orig_name) + r'"\s*\)\s*\{')
        for gm in pat.finditer(gn_code):
            gbody = gn_code[gm.end() - 1 : call_end(gn_code, gm.end() - 1)]
            for s_match in re.finditer(
                r"(?<![\w.])(?:sources|public)\s*\+?=\s*\[([^\]]*)\]", gbody
            ):
                for src in re.findall(r'"([^"]+)"', s_match.group(1)):
                    if src.endswith(COMPILED_SRC_EXTS) or not src.endswith(HEADER_EXTS):
                        return False
    return has_bazel_hdrs


# Check whether a header-only C/C++ library dual-builds a pre-migration GN
# `source_set()` below `## BAZEL2GN SENTINEL` (where `alwayslink = True` makes
# `bazel2gn` preserve `source_set()` instead of emitting `static_library()`).
def is_dual_built_header_only_source_set(old_types, after_gn, new_map, name):
    return (
        "source_set" in old_types
        and bool(after_gn and BAZEL2GN_SENTINEL_RE.search(after_gn))
        and name in new_map
    )


UMBRELLA_GROUP_ALLOWED_ATTRS = {
    "public_deps",
    "deps",
    "public_configs",
    "all_dependent_configs",
    "configs",
    "data_deps",
    "data",
    "visibility",
    "testonly",
    "assert_no_deps",
}
UMBRELLA_GROUP_FORWARD_ATTRS = {
    "public_deps",
    "deps",
    "public_configs",
    "all_dependent_configs",
}


# Check that every assignment to `attr_names` in `body` is either an empty list
# or a literal string list containing exclusively header files (`HEADER_EXTS`).
def _attrs_contain_only_headers(body, attr_names):
    names_re = "|".join(attr_names)
    pat = re.compile(rf"(?<![\w.])(?:{names_re})\s*[+-]?=\s*")
    quoted_str_re = r'"[^"$\\]*"' + "|" + r"'[^'$\\]*'"
    quoted_val_re = r'"([^"$\\]*)"' + "|" + r"'([^'$\\]*)'"
    for m in pat.finditer(body):
        pos = m.end()
        if pos >= len(body) or body[pos] != "[":
            return False
        end = call_end(body, pos)
        if end <= pos + 1 or body[end - 1] != "]":
            return False
        if re.match(r"\s*[+-]", body[end:]):
            return False
        list_inner = body[pos + 1 : end - 1]
        # Reject non-literal expressions (`select()`, variables, interpolations).
        stripped = re.sub(quoted_str_re, "", list_inner)
        if re.search(r"[^\s,]", stripped):
            return False
        items = [a if a else b for a, b in re.findall(quoted_val_re, list_inner)]
        if any(not it.endswith(HEADER_EXTS) for it in items):
            return False
    return True


# Check whether a pre-migration C++ umbrella GN `group()` (forwarding deps
# and/or configs without metadata) became a sourceless or header-only
# `source_set()` or `static_library()` generated below `## BAZEL2GN SENTINEL`
# from a `cc_library` or `fx_cc_library` with no compiled sources.
def is_sourceless_umbrella_cc_group(
    before_gn, after_gn, orig_name, name, old_types, new_types, bazel_text, cc_libs
):
    if (
        not before_gn
        or not after_gn
        or not bazel_text
        or name in ("tests", "benchmarks")
        or old_types != {"group"}
        or new_types not in ({"source_set"}, {"static_library"})
        or name not in cc_libs
    ):
        return False
    m_sent = BAZEL2GN_SENTINEL_RE.search(after_gn)
    if not m_sent:
        return False
    below_raw = "#" + after_gn[m_sent.end() :]
    below_types = gn_types(below_raw)
    if name not in below_types or below_types[name][0] != new_types:
        return False
    above_types = gn_types(after_gn[: m_sent.start()])
    if name in above_types:
        return False

    # Verify the Bazel `cc_library`/`fx_cc_library` declares only empty lists or
    # literal header files in `srcs`/`hdrs` (no compiled sources) and forwards
    # at least one dependency or include/config attribute.
    bcode = blank_comments(bazel_text)
    bazel_body = None
    for m in CC_RULE.finditer(bcode):
        body = bcode[m.end() - 1 : call_end(bcode, m.end() - 1)]
        nm = BAZEL_NAME.search(body)
        if nm and nm.group(1) == name:
            bazel_body = body
            break
    if not bazel_body:
        return False
    if not _attrs_contain_only_headers(bazel_body, ("srcs", "hdrs")):
        return False
    if not re.search(
        r"(?<![\w.])(?:deps|implementation_deps|public_configs|includes)\s*=",
        bazel_body,
    ):
        return False

    # Verify every pre-migration `group(orig_name)` definition only uses
    # umbrella forwarding/config attributes (excluding e.g. `metadata`).
    old_code = blank_comments(before_gn)
    old_tmpl_spans = [
        (tm.start(), call_end(old_code, tm.end() - 1))
        for tm in GN_TEMPLATE.finditer(old_code)
    ]
    old_pat = re.compile(r'\bgroup\(\s*"' + re.escape(orig_name) + r'"\s*\)\s*\{')
    old_bodies = []
    for m in old_pat.finditer(old_code):
        if any(s <= m.start() < e for s, e in old_tmpl_spans):
            continue
        full_body = old_code[m.end() - 1 : call_end(old_code, m.end() - 1)]
        inner = full_body[1:-1]
        attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", inner))
        if not attrs or not (attrs <= UMBRELLA_GROUP_ALLOWED_ATTRS):
            return False
        if not (attrs & UMBRELLA_GROUP_FORWARD_ATTRS):
            return False
        old_bodies.append(full_body)
    if not old_bodies:
        return False

    # Verify every bazel2gn-generated target below the sentinel has no compiled
    # `sources`/`public` entries, forwards deps/configs, and keeps `testonly`.
    new_tmpl = next(iter(new_types))
    below_code = blank_comments(below_raw)
    new_pat = re.compile(
        r"\b" + re.escape(new_tmpl) + r'\(\s*"' + re.escape(name) + r'"\s*\)\s*\{'
    )
    new_bodies = []
    for m in new_pat.finditer(below_code):
        full_body = below_code[m.end() - 1 : call_end(below_code, m.end() - 1)]
        inner = full_body[1:-1]
        if not _attrs_contain_only_headers(inner, ("sources", "public")):
            return False
        attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", inner))
        if not (attrs & UMBRELLA_GROUP_FORWARD_ATTRS):
            return False
        new_bodies.append(full_body)
    if not new_bodies:
        return False

    old_testonly = any(is_gn_component_testonly(before_gn, b) for b in old_bodies)
    new_testonly = any(is_gn_component_testonly(after_gn, b) for b in new_bodies)
    return old_testonly == new_testonly


# Check whether a pre-migration GN `action_foreach()` was unrolled into
# per-input `action()` targets (from Bazel `genrule()`, since bazel2gn has no
# `action_foreach` mapping) grouped under a wrapper `source_set()`,
# `static_library()`, or `group()` via `public_deps` covering every original
# input source.
def is_unrolled_action_foreach_wrapper(
    before_gn, after_gn, orig_name, name, old_types, new_types
):
    if (
        not before_gn
        or not after_gn
        or not orig_name
        or not name
        or old_types != {"action_foreach"}
        or not new_types
        or not new_types <= {"source_set", "static_library", "group"}
    ):
        return False
    before_code = blank_comments(before_gn)
    orig_pat = re.compile(
        r'\baction_foreach\(\s*"' + re.escape(orig_name) + r'"\s*\)\s*\{'
    )
    orig_sources = []
    for gm in orig_pat.finditer(before_code):
        gbody = before_code[gm.end() - 1 : call_end(before_code, gm.end() - 1)]
        for sm in re.finditer(r"(?<![\w.])sources\s*\+?=\s*\[([^\]]*)\]", gbody):
            orig_sources.extend(re.findall(r'"([^"]+)"', sm.group(1)))
    if not orig_sources:
        return False
    after_code = blank_comments(after_gn)
    wrap_pat = re.compile(
        r'\b(?:source_set|static_library|group)\(\s*"'
        + re.escape(name)
        + r'"\s*\)\s*\{'
    )
    wrap_match = wrap_pat.search(after_code)
    if not wrap_match:
        return False
    wrap_body = after_code[
        wrap_match.end() - 1 : call_end(after_code, wrap_match.end() - 1)
    ]
    for sm in re.finditer(r"(?<![\w.])sources\s*\+?=\s*\[([^\]]*)\]", wrap_body):
        if re.findall(r'"([^"]+)"', sm.group(1)):
            return False
    pub_deps = []
    for pm in re.finditer(
        r"(?<![\w.])public_deps\s*\+?=\s*\[([^\]]*)\]", wrap_body
    ):
        pub_deps.extend(re.findall(r'"([^"]+)"', pm.group(1)))
    if not pub_deps or any(not d.startswith(":") for d in pub_deps):
        return False
    covered_sources = set()
    for dep in pub_deps:
        dep_name = dep[1:]
        act_pat = re.compile(
            r'\baction\(\s*"' + re.escape(dep_name) + r'"\s*\)\s*\{'
        )
        act_match = act_pat.search(after_code)
        if not act_match:
            return False
        act_body = after_code[
            act_match.end() - 1 : call_end(after_code, act_match.end() - 1)
        ]
        has_outputs = any(
            re.findall(r'"([^"]+)"', om.group(1))
            for om in re.finditer(
                r"(?<![\w.])outputs\s*\+?=\s*\[([^\]]*)\]", act_body
            )
        )
        if not has_outputs:
            return False
        for sm in re.finditer(
            r"(?<![\w.])sources\s*\+?=\s*\[([^\]]*)\]", act_body
        ):
            covered_sources.update(re.findall(r'"([^"]+)"', sm.group(1)))
    return covered_sources == set(orig_sources)


def type_change_finding(label, name, pkg, gn_rel, line, old_types, new_types):
    was, now = "/".join(sorted(old_types)), "/".join(sorted(new_types))
    f = {"source": "gn_target_type_parity", "severity": "ERROR", "file": gn_rel, "line": line}
    if "source_set" in old_types and "source_set" not in new_types and "static_library" in new_types:
        f.update(
            category="source_set_became_static_library",
            message=(
                f"`{label}` was a GN `source_set()` and is now a `static_library()`. A static_library only links "
                "the objects that resolve undefined symbols, so GN dependents silently lose static initializers "
                "and other unreferenced objects of this library."
            ),
            remediation=(
                f"Add `alwayslink = True` to the `{name}` cc_library/fx_cc_library in {pkg}/BUILD.bazel (bazel2gn "
                f"then emits `source_set()`) and run `fx bazel2gn -d {pkg}`."
            ),
        )
    elif "static_library" in old_types and "static_library" not in new_types and "source_set" in new_types:
        f.update(
            category="static_library_became_source_set",
            message=(
                f"`{label}` was a GN `static_library()` and is now a `source_set()`. A source_set links all of its "
                "objects into every dependent, including ones GN left out before (duplicate symbols, larger "
                "binaries, unwanted static initializers)."
            ),
            remediation=(
                f"Remove `alwayslink = True` from the `{name}` cc_library/fx_cc_library in {pkg}/BUILD.bazel and run "
                f"`fx bazel2gn -d {pkg}`."
            ),
        )
    elif "test" in old_types and "test" not in new_types and "executable" in new_types:
        f.update(
            category="test_became_executable",
            message=(
                f"`{label}` was a GN C++ `test()` and is now an `executable()`, usually because BUILD.bazel uses "
                "`fx_cc_binary(testonly = True)`. GN `test()` disables FatLTO linking; `executable()` doesn't."
            ),
            remediation=(
                f"Replace the `{name}` `fx_cc_binary(testonly = True)` in {pkg}/BUILD.bazel with `fx_cc_test_binary` (load "
                "`//build/bazel/rules/cc:fx_cc_test_binary.bzl`, drop `testonly`) so bazel2gn generates "
                f"`cc_test_executable()`, and run `fx bazel2gn -d {pkg}`. Do not dispute this finding."
            ),
        )
    elif (
        bool(old_types)
        and old_types <= GN_TEST_PACKAGE_TEMPLATES
        and new_types == {"bazel_fuchsia_package"}
    ):
        f.update(
            category="gn_target_type_changed",
            message=(
                f"`{label}` changed GN type from `{was}` to "
                "`bazel_fuchsia_package`, which sets `test_components_barrier` "
                "and exports the package archive to GN without registering GN "
                "`test_spec` metadata, and its `bazel_target` does not resolve "
                "to a Bazel test package (`fx_package` wrapped by `fx_test`, "
                "`fx_unittest_package`, or `fuchsia_test_package`)."
            ),
            remediation=(
                f'Point `bazel_target` on `bazel_fuchsia_package("{name}")` '
                f"in `{gn_rel}` at a Bazel test package in "
                f"`{pkg}/BUILD.bazel` (`fx_package` wrapped by `fx_test`, "
                "or `:<name>.package` from `fx_unittest_package`) when cutting "
                "over for remaining GN `subpackages`/`package_deps` consumers, "
                "delete the GN test package when an area `bazel_test_suite` "
                "covers it, or keep a Case 2 dual-build "
                f'`{was}("{name}")` with `package_name = "<pkg>-gn"`.'
            ),
        )
    else:
        f.update(
            category="gn_target_type_changed",
            message=(
                f"`{label}` changed GN type from `{was}` to `{now}`. A migration must keep what GN builds: a "
                "different template can change link semantics, toolchains, SDK publishing or test wiring."
            ),
            remediation=(
                f"Use the Bazel rule and attributes that bazel2gn converts back to `{was}` (keep a GN-only wrapper "
                f"template above the BAZEL2GN SENTINEL if bazel2gn has no equivalent) and run `fx bazel2gn -d {pkg}`. "
                "If the new type is equivalent, dispute this finding in the CoderReport and say why."
            ),
        )
    return f


def alwayslink_finding(label, name, pkg, bazel_rel, rule, alwayslink, line, old_types):
    if "source_set" in old_types and not alwayslink:
        return {
            "source": "gn_target_type_parity",
            "category": "source_set_without_alwayslink",
            "severity": "ERROR",
            "file": bazel_rel,
            "line": line,
            "message": (
                f"`{label}` replaces a GN `source_set()` but the `{rule}` does not set `alwayslink = True`. Without "
                "it, links only pull in the objects that resolve undefined symbols, so dependents silently lose "
                "static initializers and other unreferenced objects the source_set always linked."
            ),
            "remediation": f"Add `alwayslink = True` to `{name}` in {bazel_rel}.",
        }
    if "static_library" in old_types and alwayslink:
        return {
            "source": "gn_target_type_parity",
            "category": "static_library_with_alwayslink",
            "severity": "ERROR",
            "file": bazel_rel,
            "line": line,
            "message": (
                f"`{label}` replaces a GN `static_library()` but the `{rule}` sets `alwayslink = True`, which links "
                "all of its objects into every dependent, including ones GN left out before."
            ),
            "remediation": f"Remove `alwayslink = True` from `{name}` in {bazel_rel}.",
        }
    return None


# Check whether a pre-existing BUILD.bazel outside the migrated target directories was
# only modified to register tests in test_suite(), export files via exports_files(), or
# update target visibility allowlists, without dual-build migrating that package.
_REG_ONLY_PKG_CACHE = {}


def is_registration_only_bazel_pkg(pkg_dir):
    pkg_dir = pkg_dir.strip("/")
    if pkg_dir in _REG_ONLY_PKG_CACHE:
        return _REG_ONLY_PKG_CACHE[pkg_dir]
    target_pkgs = {
        d.strip().lstrip("/").rstrip("/")
        for d in os.environ.get("PLANTER_TARGET_DIRS", "").split()
        if d.strip()
    }
    if target_dir:
        target_pkgs.add(target_dir)
    if not pkg_dir or pkg_dir in target_pkgs:
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False
    gn_rel = f"{pkg_dir}/BUILD.gn"
    gn_cur = new_text(gn_rel)
    if gn_cur and "BAZEL2GN SENTINEL" in gn_cur:
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False
    bazel_rel = f"{pkg_dir}/BUILD.bazel"
    cur_src = new_text(bazel_rel)
    if not cur_src:
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False
    prev_src = None
    for ref in dict.fromkeys([change_base, "HEAD", "HEAD~1"]):
        if not ref:
            continue
        if pcl is not None:
            cand = pcl.git_show(
                git_root, ref, bazel_rel, repo_prefix=repo_prefix, default=None
            )
            if cand is None:
                continue
        else:
            try:
                cand = subprocess.check_output(
                    ["git", "-C", git_root, "show", f"{ref}:{bazel_rel}"],
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
            except Exception:
                continue
        if cand == cur_src and ref != "HEAD~1":
            continue
        prev_src = cand
        break
    if prev_src is None:
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False
    try:
        import ast

        prev_tree = ast.parse(prev_src, filename=bazel_rel)
        cur_tree = ast.parse(cur_src, filename=bazel_rel)
    except Exception:
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False

    def strip_vis_dump(stmt):
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            return None
        call = stmt.value
        kept = [(kw.arg, ast.dump(kw.value)) for kw in call.keywords if kw.arg != "visibility"]
        return (ast.dump(call.func), tuple(ast.dump(a) for a in call.args), tuple(kept))

    prev_dumps = {ast.dump(s) for s in prev_tree.body}
    prev_stripped = {d for d in (strip_vis_dump(s) for s in prev_tree.body) if d is not None}
    for stmt in cur_tree.body:
        if ast.dump(stmt) in prev_dumps:
            continue
        if not (isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call)):
            _REG_ONLY_PKG_CACHE[pkg_dir] = False
            return False
        call = stmt.value
        fn = (
            call.func.id
            if isinstance(call.func, ast.Name)
            else (call.func.attr if isinstance(call.func, ast.Attribute) else "")
        )
        if (
            fn in ("test_suite", "exports_files", "stamp_group", "filegroup")
            or strip_vis_dump(stmt) in prev_stripped
        ):
            continue
        _REG_ONLY_PKG_CACHE[pkg_dir] = False
        return False
    _REG_ONLY_PKG_CACHE[pkg_dir] = True
    return True


EXCLUDED_GLOBAL_DIRS = (
    "bundles/assembly",
    "build/bazel",
    "build/bazel2gn",
    "build/images",
    "build/config/rust/lints",
)

candidate_dirs = {target_dir} if target_dir else set()
_env_changed = os.environ.get("PLANTER_CHANGED_FILES")
changed_all = (
    (
        pcl.normalize_workspace_paths(
            _env_changed.splitlines(),
            workdir,
            git_root=git_root,
            repo_prefix=repo_prefix,
        )
        if pcl is not None
        else [l.strip() for l in _env_changed.splitlines() if l.strip()]
    )
    if _env_changed is not None
    else git_ws_lines(["diff", "--name-only", change_base])
    + git_ws_lines(["ls-files", "--others", "--exclude-standard"])
)
changed_set = set(changed_all)
for p in changed_all:
    if os.path.basename(p) in ("BUILD.bazel", "BUILD.gn"):
        d = os.path.dirname(p).strip("/")
        if d and is_registration_only_bazel_pkg(d):
            continue
        if (
            d
            and d not in ("tools", "src", "sdk", "build")
            and not any(d == ex or d.startswith(ex + "/") for ex in EXCLUDED_GLOBAL_DIRS)
            and not (target_dir and d == os.path.dirname(target_dir) and f"{d}/BUILD.bazel" not in changed_set)
        ):
            candidate_dirs.add(d)

NO_FAT_LTO_LINKING = "//build/config/lto:no-fat-lto-objects-linking"


# GN `cc_test_executable()` (//build/testing/cc_test_executable.gni), and GN `test()` which wraps
# it, add `configs += [ NO_FAT_LTO_LINKING ]` unless `disable_lto = false`. A bazel2gn-generated
# `executable()` only gets it from `build_flags` on the Bazel `fx_cc_binary`, so report a
# conversion that drops it.
def append_lost_lto_config_error(
    findings, before, after, gn_rel, label, name, line, was_tmpl, old_name=None
):
    old_body = gn_target_body(before, was_tmpl, old_name or name)
    if old_body is None or re.search(r"\bdisable_lto\s*=\s*false\b", old_body):
        return
    new_body = gn_target_body(after, "executable", name)
    if new_body is None or NO_FAT_LTO_LINKING in new_body:
        return
    _emit(
        findings,
        "cc_test_executable_lost_lto_config",
        "ERROR",
        gn_rel,
        line,
        f"`{label}` was GN `{was_tmpl}`, which links with `{NO_FAT_LTO_LINKING}`\n"
        "unless it sets `disable_lto = false`, but the bazel2gn-generated `executable`\n"
        "does not, so the migration changes how the test links in GN and Bazel.",
        "Replace the Bazel `fx_cc_binary(testonly = True)` with `fx_cc_test_binary`\n"
        "(load `//build/bazel/rules/cc:fx_cc_test_binary.bzl`, drop `testonly`), which\n"
        "links with that config and makes bazel2gn generate `cc_test_executable()`.",
    )


# Check whether any GN file at `change_base` listed `//<pkg>:<name>($host_toolchain)`
# (in either absolute or relative spelling).
def has_base_host_toolchain_ref(pkg, name):
    grep_args = ["grep", "-n", "-F", f":{name}($host_toolchain)", change_base, "--", "*.gn", "*.gni"]
    lines = [(l, repo_prefix) for l in git_lines(grep_args)]
    if repo_prefix and pcl is not None:
        outer_args = ["grep", "-n", "-F", f":{name}($host_toolchain)", "HEAD", "--", "*.gn", "*.gni"]
        lines.extend((l, "") for l in pcl.git_lines(workdir, outer_args))
    for l, pref in lines:
        parts = l.split(":", 3)  # <rev>:<path>:<line>:<text>
        if len(parts) < 4:
            continue
        ref_rel = (
            pcl.to_workspace_path(parts[1], pref)
            if pcl is not None and pref
            else parts[1]
        )
        ref_dir = os.path.dirname(ref_rel)
        for m in re.finditer(r'"((?://)?[^":]*):' + re.escape(name) + r'\(\$host_toolchain\)"', parts[3]):
            t_dir = m.group(1)
            if t_dir.startswith("//"):
                t_dir = t_dir[2:]
            else:
                t_dir = os.path.normpath(os.path.join(ref_dir, t_dir)) if t_dir else ref_dir
            if t_dir == pkg:
                return True
    return False


# GN `test()` registers a host test when built on host; the `cc_test_executable()` that bazel2gn
# generates for a Bazel `fx_cc_test_binary` doesn't. Returns True when a GN file at the change
# base listed `//<pkg>:<name>($host_toolchain)` (in any spelling) and the current BUILD.gn has no
# hand-written `host_test()` that depends on `:<name>` (or its backing `cc_test_executable`).
def host_test_lost(pkg, name, after, extra_bin_names=()):
    if not has_base_host_toolchain_ref(pkg, name):
        return False
    code = blank_comments(after or "")
    cand_names = {name} | set(extra_bin_names or ())
    for m in re.finditer(r'\bhost_test\(\s*"[^"]+"\s*\)\s*\{', code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        for cname in cand_names:
            if re.search(r'"(?://' + re.escape(pkg) + r')?:' + re.escape(cname) + r'"', body):
                return False
    return True


# Return same-package `cc_test_executable` target names in `after` that back a consolidated
# test package `<name>` (either listed in `deps` of `fuchsia_unittest_package("<name>")` /
# `fuchsia_test_package("<name>")` or setting `output_name = "<name>"`).
def consolidated_cc_test_bins(after, name, new_map):
    if not after:
        return set()
    cc_bins = {
        tname for tname, (ttypes, _) in new_map.items() if "cc_test_executable" in ttypes
    }
    if not cc_bins:
        return set()
    matched = set()
    for pkg_tmpl in ("fuchsia_unittest_package", "fuchsia_test_package"):
        pkg_body = gn_target_body(after, pkg_tmpl, name)
        if not pkg_body:
            continue
        for dm in re.finditer(r'"(?://[^":]+:|:)([^"($]+)', pkg_body):
            if dm.group(1) in cc_bins:
                matched.add(dm.group(1))
    for bname in cc_bins:
        bbody = gn_target_body(after, "cc_test_executable", bname)
        if bbody and re.search(r'\boutput_name\s*=\s*"' + re.escape(name) + r'"', bbody):
            matched.add(bname)
    return matched or cc_bins


# Check whether a pre-migration GN target was a unittest/test component that maps to
# fx_test_component -> fuchsia_test_component when packaged via fx_package(test_components).
def is_test_root_component_in_base(gn_text, name, old_types):
    if old_types == {"fuchsia_unittest_component"}:
        return True
    if old_types != {"fuchsia_component"} or not gn_text:
        return False
    if is_testonly_target(gn_text, name):
        return True
    code = blank_comments(gn_text)
    return bool(
        re.search(
            r"\btest_components\s*\+?=\s*\[[^\]]*\"(?::|//[^\":]+:)"
            + re.escape(name)
            + r"\"",
            code,
        )
    )


# Check whether a renamed Bazel target (`new_name` not in `old_map`) converting a removed
# pre-migration GN `cc_test_executable` (`old_name` not in `new_map`) dropped its LTO config.
def check_renamed_cc_test_executable_lto_config(
    findings, before, after, old_map, new_map, bazel_text, bazel_names, gn_rel
):
    if not bazel_text or not before or not after:
        return
    removed_old = [
        (old_name, old_types)
        for old_name, (old_types, _) in sorted(old_map.items())
        if old_name not in new_map and old_types == {"cc_test_executable"}
    ]
    if not removed_old:
        return
    for new_name, (new_types, new_line) in sorted(new_map.items()):
        if new_name in old_map or new_name not in bazel_names:
            continue
        if new_types == {"executable"} and is_testonly_target(after, new_name):
            for old_name, old_types in removed_old:
                append_lost_lto_config_error(
                    findings,
                    before,
                    after,
                    gn_rel,
                    f"//{os.path.dirname(gn_rel)}:{new_name}",
                    new_name,
                    new_line,
                    next(iter(old_types)),
                    old_name=old_name,
                )


# Check whether `rel_path` existed in git at `ref` (fail closed on git error).
def _git_path_exists_at_ref(ref, rel_path):
    if pcl is not None:
        return pcl.git_cat_file_exists(
            git_root,
            ref,
            rel_path,
            repo_prefix=repo_prefix,
            default_on_error=True,
        )
    try:
        res = subprocess.run(
            ["git", "-C", git_root, "cat-file", "-e", f"{ref}:{rel_path}"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return res.returncode == 0
    except OSError:
        return True


# Return only top-level statements inside a GN target `{...}` body (excluding
# nested `if`/`foreach` blocks) so conditional source lists are ignored.
def _top_level_gn_body_code(body):
    out = []
    depth, in_quote, i = 0, False, 0
    n = len(body)
    while i < n:
        c = body[i]
        if in_quote:
            if depth == 1:
                out.append(c)
            if c == "\\" and i + 1 < n:
                if depth == 1:
                    out.append(body[i + 1])
                i += 2
                continue
            if c == '"':
                in_quote = False
        elif c == '"':
            in_quote = True
            if depth == 1:
                out.append(c)
        elif c == "{":
            depth += 1
            if depth == 1:
                out.append(c)
        elif c == "}":
            if depth == 1:
                out.append(c)
            depth = max(0, depth - 1)
        elif depth == 1:
            out.append(c)
        i += 1
    return "".join(out)


# Return pre-existing missing unconditional static source files declared by base GN
# target `target_name` (absent both in `workdir` and at `change_base`). Returns []
# if any definition of `target_name` has no missing static sources.
def _missing_static_gn_sources(before_gn, pkg, target_name):
    if not before_gn:
        return []
    code = blank_comments(before_gn)
    tmpl_spans = [
        (tm.start(), call_end(code, tm.end() - 1))
        for tm in GN_TEMPLATE.finditer(code)
    ]
    pat = re.compile(
        r'\b([A-Za-z_]\w*)\(\s*"' + re.escape(target_name) + r'"\s*\)\s*\{'
    )
    found_defs = 0
    all_missing = set()
    for m in pat.finditer(code):
        if m.group(1) in NOT_TARGETS or any(s <= m.start() < e for s, e in tmpl_spans):
            continue
        found_defs += 1
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        top = _top_level_gn_body_code(body)
        static_srcs = []
        for sm in re.finditer(
            r"(?<![\w.])(?:sources|public)\s*\+?=\s*\[([^\]]*)\]", top
        ):
            static_srcs.extend(re.findall(r'"([^"]+)"', sm.group(1)))
        for sm in re.finditer(
            r'(?<![\w.])(?:source|source_root|rules)\s*=\s*"([^"]+)"', top
        ):
            static_srcs.append(sm.group(1))
        def_missing = []
        for src in static_srcs:
            src = src.strip()
            if not src or "$" in src or "*" in src or src.startswith("/"):
                continue
            rel_src = os.path.normpath(os.path.join(pkg, src)).replace(os.sep, "/")
            if rel_src.startswith("..") or os.path.isabs(rel_src):
                continue
            abs_src = os.path.join(workdir, rel_src)
            if not os.path.exists(abs_src) and not _git_path_exists_at_ref(
                change_base, rel_src
            ):
                def_missing.append(src)
        if not def_missing:
            return []
        all_missing.update(def_missing)
    return sorted(all_missing) if found_defs > 0 else []


# Check whether target label component `ref_t` names `target_name` or one of its
# generated subtargets (such as `<target>_cpp`), without attributing another live
# target with a shared prefix to `target_name`.
def _matches_target_or_subtarget(ref_t, target_name, live_target_names):
    if not ref_t or ref_t in ("*", "__pkg__", "__subpackages__"):
        return False
    if ref_t == target_name:
        return True
    if any(ref_t.startswith(target_name + sep) for sep in ("_", "-", ".")):
        if ref_t in live_target_names:
            return False
        if any(
            ln != target_name
            and len(ln) > len(target_name)
            and any(ref_t.startswith(ln + sep) for sep in ("_", "-", "."))
            for ln in live_target_names
        ):
            return False
        return True
    return False


# Scan GN or Starlark `text` (at directory `ref_dir`) for label references to
# `//<pkg>:<target_name>` or its generated subtargets.
def _text_refs_target(
    text, ref_dir, pkg, target_name, live_target_names, same_pkg_only=False
):
    if not text:
        return False
    code = blank_comments(text)
    for m in re.finditer(r'"([^"]+)"', code):
        raw = m.group(1).strip()
        if not raw:
            continue
        lbl = raw.split("(", 1)[0].strip()
        if lbl.startswith("@//"):
            lbl = lbl[1:]
        if not lbl or lbl.startswith("@"):
            continue
        if lbl.startswith(":"):
            ref_pkg = ref_dir
            ref_t = lbl[1:]
        elif lbl.startswith("//"):
            rest = lbl[2:]
            if ":" in rest:
                ref_pkg, ref_t = rest.split(":", 1)
            else:
                ref_pkg = rest.strip("/")
                ref_t = os.path.basename(ref_pkg)
        else:
            if same_pkg_only:
                continue
            if ":" not in lbl and "/" not in lbl:
                prefix = code[: m.start()].rstrip()
                if not prefix or prefix[-1] not in "[,":
                    continue
            if ":" in lbl:
                r_pkg, ref_t = lbl.split(":", 1)
                ref_pkg = os.path.normpath(os.path.join(ref_dir, r_pkg)).strip("/")
            else:
                ref_pkg = os.path.normpath(os.path.join(ref_dir, lbl)).strip("/")
                ref_t = os.path.basename(ref_pkg)
        ref_pkg = ref_pkg.strip("/")
        if ref_pkg != pkg:
            continue
        if "$" in ref_t:
            return True
        if _matches_target_or_subtarget(ref_t, target_name, live_target_names):
            return True
    return False


# Check whether base GN target `src_target` references same-package `dst_target`
# (or a generated subtarget such as `:<dst_target>_cpp`).
def _target_body_refs_same_pkg_target(
    before_gn, pkg, src_target, dst_target, live_target_names
):
    if not before_gn:
        return False
    code = blank_comments(before_gn)
    tmpl_spans = [
        (tm.start(), call_end(code, tm.end() - 1))
        for tm in GN_TEMPLATE.finditer(code)
    ]
    pat = re.compile(
        r'\b([A-Za-z_]\w*)\(\s*"' + re.escape(src_target) + r'"\s*\)\s*\{'
    )
    for m in pat.finditer(code):
        if m.group(1) in NOT_TARGETS or any(s <= m.start() < e for s, e in tmpl_spans):
            continue
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        dep_body = re.sub(
            r"(?<![\w.])(?:visibility|friend|assert_no_deps)\s*[+\-]?=\s*\[[^\]]*\]",
            "",
            body,
        )
        if _text_refs_target(
            dep_body, pkg, pkg, dst_target, live_target_names, same_pkg_only=True
        ):
            return True
    return False


# Check whether `//<pkg>:<target_name>` (or a generated subtarget) is referenced
# by remaining same-package targets or by any external build file across the checkout.
def _has_any_live_target_refs(pkg, target_name, after_gn, bazel_text, live_target_names):
    if _text_refs_target(
        after_gn, pkg, pkg, target_name, live_target_names, same_pkg_only=True
    ):
        return True
    if _text_refs_target(
        bazel_text, pkg, pkg, target_name, live_target_names, same_pkg_only=True
    ):
        return True
    pkg_base = os.path.basename(pkg)
    parent_dir = os.path.dirname(pkg)
    pattern_args = ["-e", f"{pkg_base}:{target_name}"]
    if target_name == pkg_base:
        pattern_args.extend(["-e", f"//{pkg}"])
        if parent_dir:
            pattern_args.extend(["-e", f"{os.path.basename(parent_dir)}/{pkg_base}"])
    file_globs = [
        "BUILD.gn",
        "BUILD.bazel",
        "*.gni",
        "*.bzl",
        "**/BUILD.gn",
        "**/BUILD.bazel",
        "**/*.gni",
        "**/*.bzl",
    ]
    candidate_abs = set()
    if _rl is not None:
        candidate_abs.update(_rl.grep_checkout_files(workdir, pattern_args, file_globs))
    elif pcl is not None:
        for ws_rel in pcl.git_grep_ws_files(
            workdir,
            ["--untracked", "-l", "--fixed-strings"]
            + pattern_args
            + ["--"]
            + file_globs,
            git_root=git_root,
            repo_prefix=repo_prefix,
        ):
            candidate_abs.add(os.path.join(workdir, ws_rel))
    else:
        try:
            proc = subprocess.run(
                ["git", "-C", git_root, "grep", "--untracked", "-l", "--fixed-strings"]
                + pattern_args
                + ["--"]
                + file_globs,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            for line in proc.stdout.splitlines():
                if line.strip():
                    candidate_abs.add(os.path.join(git_root, line.strip()))
        except OSError:
            return True
    # Also scan parent, immediate sibling, and immediate child build files to catch
    # bare relative references (`"pkg"`, `"../pkg"`, `"..:target"`).
    nearby_dirs = [os.path.join(workdir, parent_dir) if parent_dir else workdir]
    if parent_dir:
        parent_abs = os.path.join(workdir, parent_dir)
        try:
            for entry in os.listdir(parent_abs):
                if entry.startswith("."):
                    continue
                sib_abs = os.path.join(parent_abs, entry)
                if os.path.isdir(sib_abs):
                    nearby_dirs.append(sib_abs)
        except OSError:
            pass
    pkg_abs = os.path.join(workdir, pkg)
    try:
        for entry in os.listdir(pkg_abs):
            if entry.startswith("."):
                continue
            child_abs = os.path.join(pkg_abs, entry)
            if os.path.isdir(child_abs):
                nearby_dirs.append(child_abs)
    except OSError:
        pass
    for ndir in nearby_dirs:
        for bname in ("BUILD.gn", "BUILD.bazel"):
            cand = os.path.join(ndir, bname)
            if os.path.isfile(cand):
                candidate_abs.add(cand)
    own_files = {f"{pkg}/BUILD.gn", f"{pkg}/BUILD.bazel"}
    for abs_p in sorted(candidate_abs):
        rel = os.path.relpath(abs_p, workdir).replace(os.sep, "/")
        if rel in own_files:
            continue
        try:
            with open(abs_p, encoding="utf-8", errors="replace") as fh:
                txt = fh.read()
        except OSError:
            continue
        ref_dir = os.path.dirname(rel)
        if _text_refs_target(
            txt, ref_dir, pkg, target_name, live_target_names, same_pkg_only=False
        ):
            return True
    return False


# Identify dropped base GN targets that are provably unbuildable dead code:
# they declare pre-existing missing static source files (or transitively depend
# on a same-package dropped target that does) and have zero live or external callers.
def find_dropped_unbuildable_dead_targets(
    pkg, before_gn, after_gn, bazel_text, old_map, new_map, bazel_names
):
    if not before_gn or not bazel_text:
        return {}
    live_target_names = set(new_map.keys()) | set(bazel_names)
    all_target_names = set(old_map.keys()) | live_target_names
    dropped = [
        tname
        for tname in sorted(old_map.keys())
        if tname not in new_map and tname not in bazel_names
    ]
    if not dropped:
        return {}
    unbuildable_reasons = {}
    for tname in dropped:
        missing = _missing_static_gn_sources(before_gn, pkg, tname)
        if missing:
            formatted = ", ".join(f"`{s}`" for s in missing)
            unbuildable_reasons[tname] = (
                f"pre-existing missing source file(s): {formatted}"
            )
    if not unbuildable_reasons:
        return {}
    changed_loop = True
    while changed_loop:
        changed_loop = False
        for tname in dropped:
            if tname in unbuildable_reasons:
                continue
            for dep_t in sorted(unbuildable_reasons.keys()):
                if _target_body_refs_same_pkg_target(
                    before_gn, pkg, tname, dep_t, all_target_names
                ):
                    unbuildable_reasons[tname] = (
                        f"depends on unbuildable dead target `:{dep_t}` "
                        f"({unbuildable_reasons[dep_t]})"
                    )
                    changed_loop = True
                    break
    ext_referenced = {
        tname
        for tname in unbuildable_reasons
        if _has_any_live_target_refs(
            pkg, tname, after_gn, bazel_text, live_target_names
        )
    }
    needed_by_ext = set(ext_referenced)
    ext_changed = True
    while ext_changed:
        ext_changed = False
        for tname in unbuildable_reasons:
            if tname in needed_by_ext:
                continue
            if any(
                _target_body_refs_same_pkg_target(
                    before_gn, pkg, ext_t, tname, all_target_names
                )
                for ext_t in needed_by_ext
            ):
                needed_by_ext.add(tname)
                ext_changed = True
    return {
        tname: reason
        for tname, reason in unbuildable_reasons.items()
        if tname not in needed_by_ext
    }


PREBUILT_PACKAGE_RULE_RE = re.compile(
    r"(?<![\w.])fuchsia_prebuilt_(?:test_)?package\s*\("
)
PREBUILT_COLLISION_COMPONENT_TEMPLATES = {
    "fuchsia_driver_component",
    "fuchsia_component",
}


# Collect target names occupied by `fuchsia_prebuilt_package` or
# `fuchsia_prebuilt_test_package` in `bazel_text`.
def bazel_prebuilt_package_names(bazel_text):
    if not bazel_text:
        return set()
    code = blank_comments(bazel_text)
    names = set()
    for m in PREBUILT_PACKAGE_RULE_RE.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        nm = BAZEL_NAME.search(body)
        if nm:
            names.add(nm.group(1))
    return names


# Check whether a pre-migration GN component target became a pure single-target
# forwarding `group("<name>")` above `## BAZEL2GN SENTINEL` pointing to a
# bazel2gn-generated target of the same GN type below the sentinel because
# `<name>` in `BUILD.bazel` is occupied by a `fuchsia_prebuilt_package`.
def is_prebuilt_collision_forwarding_group(
    before_gn, after_gn, pkg, orig_name, name, old_types, new_types, prebuilt_names
):
    if (
        not after_gn
        or name not in prebuilt_names
        or new_types != {"group"}
        or not old_types
        or not (old_types <= PREBUILT_COLLISION_COMPONENT_TEMPLATES)
    ):
        return False
    m_sent = BAZEL2GN_SENTINEL_RE.search(after_gn)
    if not m_sent:
        return False
    above_code = blank_comments(after_gn[: m_sent.start()])
    below_types = gn_types("#" + after_gn[m_sent.end() :])
    if name in below_types:
        return False
    allowed_attrs = {"public_deps", "deps", "visibility", "testonly"}
    pat = re.compile(r'\bgroup\(\s*"' + re.escape(name) + r'"\s*\)\s*\{')
    matches = list(pat.finditer(above_code))
    if not matches:
        return False
    for m in matches:
        body = above_code[m.end() - 1 : call_end(above_code, m.end() - 1)][1:-1]
        attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", body))
        if not attrs or not (attrs <= allowed_attrs):
            return False
        deps = []
        for dm in re.finditer(
            r"(?<![\w.])(?:public_deps|deps)\s*\+?=\s*\[([^\]]*)\]", body
        ):
            deps.extend(re.findall(r'"([^"]+)"', dm.group(1)))
        if len(deps) != 1 or "(" in deps[0]:
            return False
        inner = resolve_same_pkg_gn_target(deps[0], pkg)
        if not inner or inner == name:
            return False
        inner_types = below_types.get(inner, (set(), 0))[0]
        if inner_types != old_types:
            return False
        old_testonly = is_testonly_target(before_gn, orig_name)
        if (
            is_testonly_target(after_gn, name) != old_testonly
            or is_testonly_target(after_gn, inner) != old_testonly
        ):
            return False
    return True


# GN Starnix wrapper templates that pair a target-Linux binary with a resource
# installation, mapped by `bazel2gn` to `linux_resource()` plus a companion
# binary target in `if (is_linux && !is_host)`.
STARNIX_LINUX_WRAPPER_BIN_TEMPLATES = {
    "starnix_linux_executable": {"executable", "cc_test_executable", "loadable_module"},
    "starnix_linux_rustc_binary": {"rustc_binary"},
    "starnix_linux_loadable_module": {"loadable_module"},
}


# Check whether a pre-migration Starnix Linux wrapper target (such as
# `starnix_linux_executable`) was converted to a bazel2gn-generated
# `linux_resource()` paired with a same-package Linux binary target.
# Returns `("ok", src_bin)`, `("missing_disable_instrumentation", src_bin)`, or
# `(None, None)` when the target is not a valid Starnix `linux_resource` split.
def check_starnix_linux_resource_conversion(
    after_gn, pkg, name, old_types, new_types, new_map, bazel_names
):
    if (
        not after_gn
        or new_types != {"linux_resource"}
        or name not in bazel_names
        or len(old_types) != 1
    ):
        return None, None
    old_tmpl = next(iter(old_types))
    allowed_bin_tmpls = STARNIX_LINUX_WRAPPER_BIN_TEMPLATES.get(old_tmpl)
    if not allowed_bin_tmpls:
        return None, None
    m_sent = BAZEL2GN_SENTINEL_RE.search(after_gn)
    if not m_sent:
        return None, None
    below_raw = "#" + after_gn[m_sent.end() :]
    below_types = gn_types(below_raw)
    if below_types.get(name, (set(), 0))[0] != {"linux_resource"}:
        return None, None
    res_body = gn_target_body(below_raw, "linux_resource", name)
    if not res_body:
        return None, None
    src_m = re.search(r'(?<![\w.])src\s*=\s*"([^"]+)"', res_body)
    if not src_m:
        return None, None
    src_bin = resolve_same_pkg_gn_target(src_m.group(1), pkg)
    if not src_bin or src_bin == name or src_bin not in new_map:
        return None, None
    bin_types = new_map[src_bin][0]
    if not bin_types or not (bin_types <= allowed_bin_tmpls):
        return None, None
    if old_tmpl == "starnix_linux_executable":
        excl_vals = set()
        for bin_tmpl in sorted(bin_types):
            bin_body = gn_target_body(after_gn, bin_tmpl, src_bin) or ""
            for grp in re.findall(
                r"(?<![\w.])exclude_toolchain_tags\s*\+?=\s*\[([^\]]*)\]",
                bin_body,
            ):
                excl_vals.update(re.findall(r'"([^"]+)"', grp))
        if "instrumented" not in excl_vals:
            return "missing_disable_instrumentation", src_bin
    return "ok", src_bin


BAZEL_PACKAGE_RULE_RE = re.compile(
    r"(?<![\w.])(fx_package|fuchsia_package|fx_unittest_package|"
    r"fuchsia_test_package|fuchsia_unittest_package)\s*\("
)
FX_TEST_RULE_RE = re.compile(r"(?<![\w.])fx_test\s*\(")
BAZEL_PACKAGE_ATTR_RE = re.compile(r'\bpackage\s*=\s*"([^"]+)"')
GN_BAZEL_TARGET_ATTR_RE = re.compile(r'\bbazel_target\s*=\s*"([^"]+)"')


# Resolve a GN or Bazel target label relative to `current_pkg` into `(pkg, target_name)`.
def _resolve_label_pkg_and_name(label_str, current_pkg):
    lbl = label_str.split("(", 1)[0].strip()
    if lbl.startswith("@//"):
        lbl = lbl[1:]
    if not lbl or lbl.startswith("@"):
        return None, None
    if lbl.startswith(":"):
        return current_pkg, lbl[1:]
    if lbl.startswith("//"):
        rest = lbl[2:]
        if ":" in rest:
            r_pkg, r_name = rest.split(":", 1)
            return r_pkg.strip("/"), r_name
        r_pkg = rest.strip("/")
        return r_pkg, os.path.basename(r_pkg)
    if ":" not in lbl and "/" not in lbl:
        return current_pkg, lbl
    return None, None


# Check whether `target_bazel_text` (in `target_pkg`) defines the package target
# `target_name` and, when `require_bazel_test` is True, wires it into a Bazel test
# target (`fx_test`, `fx_unittest_package`, `fuchsia_test_package`, or
# `fuchsia_unittest_package`).
def _bazel_defines_bridged_test_package(
    target_bazel_text, target_pkg, target_name, require_bazel_test
):
    if not target_bazel_text or not target_name:
        return False
    code = blank_comments(target_bazel_text)
    has_package_rule = False
    has_self_test_rule = False
    for m in BAZEL_PACKAGE_RULE_RE.finditer(code):
        rule = m.group(1)
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        nm = BAZEL_NAME.search(body)
        if not nm:
            continue
        rname = nm.group(1)
        if rule == "fx_unittest_package":
            if target_name in (f"{rname}.package", rname):
                has_package_rule = True
                has_self_test_rule = True
        elif rule in ("fuchsia_test_package", "fuchsia_unittest_package"):
            if target_name == rname:
                has_package_rule = True
                has_self_test_rule = True
        elif rule in ("fx_package", "fuchsia_package"):
            if target_name == rname:
                has_package_rule = True
    if not has_package_rule:
        return False
    if not require_bazel_test or has_self_test_rule:
        return True
    for m in FX_TEST_RULE_RE.finditer(code):
        body = code[m.end() - 1 : call_end(code, m.end() - 1)]
        pm = BAZEL_PACKAGE_ATTR_RE.search(body)
        if not pm:
            continue
        ref_pkg, ref_name = _resolve_label_pkg_and_name(pm.group(1), target_pkg)
        if ref_pkg == target_pkg and ref_name == target_name:
            return True
    return False


# Check whether a pre-migration GN `fuchsia_test_package` or `fuchsia_unittest_package`
# was cut over to a Bazel test package while retaining a `bazel_fuchsia_package` (non-sentinel
# cutover only, for remaining GN `subpackages`/`package_deps` consumers) or
# `bazel_fuchsia_test_package` bridge of the same name.
def is_bridged_test_package_conversion(
    after_gn, pkg, name, old_types, new_types, bazel_text
):
    if (
        not after_gn
        or not old_types
        or not (old_types <= GN_TEST_PACKAGE_TEMPLATES)
        or len(new_types) != 1
        or not (new_types <= BAZEL_TEST_PACKAGE_BRIDGE_TEMPLATES)
    ):
        return False
    bridge_tmpl = next(iter(new_types))
    if bridge_tmpl == "bazel_fuchsia_package" and BAZEL2GN_SENTINEL_RE.search(after_gn):
        return False
    body = gn_target_body(after_gn, bridge_tmpl, name)
    if body is None:
        return False
    tm = GN_BAZEL_TARGET_ATTR_RE.search(body)
    if tm:
        raw_target = (
            tm.group(1)
            .replace("${target_name}", name)
            .replace("$target_name", name)
        )
    else:
        raw_target = f":{name}"
    target_pkg, target_name = _resolve_label_pkg_and_name(raw_target, pkg)
    if target_pkg is None or not target_name:
        return False
    target_bazel_rel = f"{target_pkg}/BUILD.bazel" if target_pkg else "BUILD.bazel"
    target_bazel_text = (
        bazel_text if target_pkg == pkg else new_text(target_bazel_rel)
    )
    return _bazel_defines_bridged_test_package(
        target_bazel_text,
        target_pkg,
        target_name,
        require_bazel_test=(bridge_tmpl == "bazel_fuchsia_package"),
    )


# Check whether a pre-migration conditional `if (is_fuchsia) { fuchsia_fuzzer_package(...) }
# else { group(...) }` target collapsed to an unconditional bazel2gn-generated
# `fuchsia_fuzzer_package()` below `## BAZEL2GN SENTINEL`.
#
# `fuchsia_fuzzer_package()` (//build/fuzzing/fuchsia_fuzzer_package.gni) already expands to
# a forwarding `group()` on non-default toolchains. Collapsing the `else` `group()` is
# semantically equivalent unless base GN referenced `:<orig_name>($host_toolchain)` without
# preserving direct `($host_toolchain)` wiring to the underlying fuzzer deps.
def check_fuzzer_package_group_collapse(
    before_gn, after_gn, pkg, orig_name, name, old_types, new_types, bazel_names
):
    if (
        not before_gn
        or not after_gn
        or old_types != {"fuchsia_fuzzer_package", "group"}
        or new_types != {"fuchsia_fuzzer_package"}
        or name not in bazel_names
    ):
        return None, []
    m_sent = BAZEL2GN_SENTINEL_RE.search(after_gn)
    if not m_sent:
        return None, []
    below_types = gn_types("#" + after_gn[m_sent.end() :])
    if below_types.get(name, (set(), 0))[0] != {"fuchsia_fuzzer_package"}:
        return None, []
    above_types = gn_types(after_gn[: m_sent.start()])
    if name in above_types:
        return None, []
    old_group_body = gn_target_body(before_gn, "group", orig_name)
    if not old_group_body:
        return None, []
    allowed_group_attrs = {"deps", "public_deps", "data_deps", "testonly", "visibility"}
    inner = old_group_body[1:-1]
    attrs = set(re.findall(r"(?m)^\s*([A-Za-z_]\w*)\s*[+-]?=", inner))
    if not attrs or not (attrs <= allowed_group_attrs):
        return None, []
    if not has_base_host_toolchain_ref(pkg, orig_name):
        return "ok", []
    old_deps = []
    for dm in re.finditer(r"(?<![\w.])(?:public_deps|deps)\s*\+?=\s*\[([^\]]*)\]", inner):
        old_deps.extend(re.findall(r'"([^"]+)"', dm.group(1)))
    after_code = blank_comments(after_gn)
    still_refs_old_host = bool(
        re.search(
            r'"(?://' + re.escape(pkg) + r')?:' + re.escape(orig_name) + r'\(\$host_toolchain\)"',
            after_code,
        )
    )
    missing_deps = []
    for dep in old_deps:
        dep_t = resolve_same_pkg_gn_target(dep, pkg)
        if not dep_t:
            missing_deps.append(dep)
            continue
        if not re.search(
            r'"(?://' + re.escape(pkg) + r')?:' + re.escape(dep_t) + r'\(\$host_toolchain\)"',
            after_code,
        ):
            missing_deps.append(f":{dep_t}")
    if old_deps and not missing_deps and not still_refs_old_host:
        return "ok", []
    return "host_fuzzer_lost", missing_deps


findings = []
for pkg in sorted(candidate_dirs):
    gn_rel, bazel_rel = f"{pkg}/BUILD.gn", f"{pkg}/BUILD.bazel"
    before = old_text(gn_rel)
    if not before:
        continue
    after = new_text(gn_rel)
    old = gn_types(before)
    new = gn_types(after) if after is not None else {}
    bazel_text = new_text(bazel_rel)
    old_bazel_text = old_text(bazel_rel)
    bazel_names = set(BAZEL_NAME.findall(blank_comments(bazel_text))) if bazel_text else set()
    gn_targets_wrapper_names = bazel_gn_targets_wrapper_names(
        bazel_text, pkg, _bazel_input_exports_by_generator(after, pkg)
    )
    migrated_bazel_names = bazel_names - gn_targets_wrapper_names
    prebuilt_names = bazel_prebuilt_package_names(bazel_text)
    bazel_norm_names = {bn.replace("-", "_") for bn in bazel_names}
    cc_libs = bazel_cc_libraries(bazel_text) if bazel_text else {}
    old_cc_libs = bazel_cc_libraries(old_bazel_text) if old_bazel_text else {}
    has_bazel_host_tool = any(
        bool(t & {"bazel_host_tool", "bazel_py_host_tool", "bazel_ffx_tool"})
        for t, _ in new.values()
    )
    had_bazel_input = any(t & GN_BAZEL_INPUT_TEMPLATES for t, _ in old.values())
    valid_dual_inputs, active_gn_target_names = active_dual_build_bazel_inputs(
        after, pkg, has_bazel_host_tool, migrated_bazel_names
    )
    folded_from_group, folded_into_group = find_folded_forwarding_groups(
        before, old, new, bazel_names, pkg
    )
    dropped_unbuildable_dead = find_dropped_unbuildable_dead_targets(
        pkg, before, after, bazel_text, old, new, bazel_names
    )
    for name, (old_types, _) in sorted(old.items()):
        if name in folded_into_group:
            continue
        orig_name = folded_from_group.get(name, name)
        if name in folded_from_group:
            old_types = old[orig_name][0]
        label = f"//{pkg}:{name}"
        is_header_only_cc = (
            name in cc_libs
            and is_header_only_cc_library(before, orig_name, bazel_text, name)
        )
        # Allow `alwayslink = True` when dual-building a GN `source_set()` below
        # `## BAZEL2GN SENTINEL` so `bazel2gn` preserves `source_set()`.
        if (
            is_header_only_cc
            and cc_libs[name][1]
            and not old_cc_libs.get(name, (None, False, 0))[1]
            and not is_dual_built_header_only_source_set(old_types, after, new, name)
        ):
            rule, _, al_line = cc_libs[name]
            remediation_msg = (
                f"Remove `alwayslink = True` from `{name}` in `{bazel_rel}`"
                + (
                    f" and run `fx bazel2gn -d {pkg}`."
                    if after and BAZEL2GN_SENTINEL_RE.search(after)
                    else "."
                )
            )
            _emit(
                findings,
                "header_only_library_with_alwayslink",
                "ERROR",
                bazel_rel,
                al_line,
                f"`{label}` is a header-only library with no compiled sources, so "
                f"`alwayslink = True` on `{rule}` is unnecessary.",
                remediation_msg,
            )
        if name in new:
            new_types, line = new[name]
            # Flag `bazel_input_*` targets whose generator moved to Bazel without remaining
            # kept above or synced below `## BAZEL2GN SENTINEL` as a native GN target.
            if new_types & GN_BAZEL_INPUT_TEMPLATES and (
                has_bazel_host_tool
                or bazel_input_generator_migrated(
                    after, name, pkg, migrated_bazel_names, new, valid_dual_inputs
                )
            ):
                _emit(
                    findings,
                    "stale_bazel_input_target",
                    "ERROR",
                    gn_rel,
                    line,
                    f"`{label}` in `{gn_rel}` still uses `bazel_input_file`/"
                    f"`bazel_input_directory` for a target wrapped by `bazel_host_tool()` "
                    f"or migrated to `{bazel_rel}` without a native GN generator synced "
                    "below `## BAZEL2GN SENTINEL`.",
                    f'Replace `bazel_input_file("{name}")` (and any `else` branch) in '
                    f'`{gn_rel}` with an empty `group("{name}") {{}}` for soft-transitioning '
                    "references in other repositories (or delete it if unreferenced) and "
                    f"update `@gn_targets//.../{pkg}:...` references in `.bzl` or "
                    f"`BUILD.bazel` files to `//{pkg}:<target>` (or, for a staged Case 2 "
                    "dual-build, sync the native GN generator below `## BAZEL2GN SENTINEL` "
                    "via `fx bazel2gn` without `bazel_host_tool()`).",
                )
                continue
            has_bazel_test_suite = any("bazel_test_suite" in t for t, _ in new.values())
            is_test_suite_conversion = (
                (
                    new_types == {"bazel_test_suite"}
                    or (new_types == {"group"} and has_bazel_test_suite)
                )
                and old_types <= GN_TEST_TEMPLATES
            )
            is_host_tool_conversion = (
                has_bazel_host_tool
                and new_types
                <= {"bazel_host_tool", "bazel_py_host_tool", "bazel_ffx_tool", "group"}
                and old_types <= GN_HOST_TOOL_TEMPLATES | GN_BAZEL_INPUT_TEMPLATES | {"group"}
            )
            is_bazel_input_transition = (
                bool(bazel_text)
                and new_types == {"group"}
                and old_types <= GN_BAZEL_INPUT_TEMPLATES | {"group"}
            )
            # Check whether a GN fuchsia_package, fuchsia_package_with_single_component,
            # or fuchsia_driver_package was migrated to fx_package in BUILD.bazel while
            # retaining a thin bazel_fuchsia_package / bazel_driver_package wrapper (or
            # forwarding group) in BUILD.gn.
            is_fuchsia_package_conversion = (
                bool(bazel_text)
                and new_types <= {"bazel_fuchsia_package", "bazel_driver_package", "group"}
                and old_types <= GN_PACKAGE_TEMPLATES | {"group"}
                and any(
                    t & {"bazel_fuchsia_package", "bazel_driver_package"}
                    for t, _ in new.values()
                )
            )
            # In a Case 2 dual-build (`## BAZEL2GN SENTINEL` present), reject
            # replacing a GN test package (`fuchsia_unittest_package` or
            # `fuchsia_test_package`) with `bazel_fuchsia_package`, which sets
            # `test_components_barrier` and emits no `test_spec` metadata.
            if (
                bool(old_types)
                and old_types <= GN_TEST_PACKAGE_TEMPLATES
                and new_types == {"bazel_fuchsia_package"}
                and bool(after and BAZEL2GN_SENTINEL_RE.search(after))
            ):
                was_tmpl = "/".join(sorted(old_types))
                rem = (
                    f'Do not replace `{was_tmpl}("{name}")` with '
                    "`bazel_fuchsia_package`: it sets `test_components_barrier` "
                    "and emits no `test_spec` metadata, dropping the GN test "
                    "from callers and `<build dir>/tests.json`. In a Case 2 "
                    "dual-build (`## BAZEL2GN SENTINEL` present), do not cut "
                    "over the test package to `bazel_fuchsia_package`; either "
                    f'keep `{was_tmpl}("{name}")` above the sentinel with '
                    f'`package_name = "<pkg>-gn"` (e.g. `"{name}-gn"`) wrapping '
                    "the bazel2gn-generated test binary (using `renamed_binary` "
                    "if its `.cml` expects `test/<bin>`) when `# @bazel2gn:skip` "
                    "is needed for untranslatable attributes, or remove "
                    "`# @bazel2gn:skip` so bazel2gn generates the `-gn` copy "
                    "below the sentinel."
                )
                _emit(
                    findings,
                    "gn_target_type_changed",
                    "error",
                    gn_rel,
                    line,
                    f"`{label}` changed GN type from `{was_tmpl}` to "
                    "`bazel_fuchsia_package`. `bazel_fuchsia_package` is for "
                    "non-test packages only and drops GN test wiring "
                    "(`test_spec` metadata).",
                    rem,
                )
                continue
            # Check whether a rustc_library_with_features template expanded into explicit
            # rustc_library targets for the base target and all feature_sets variants.
            is_feature_set_expansion = False
            if old_types == {"rustc_library_with_features"} and new_types == {"rustc_library"}:
                code_before = blank_comments(before)
                pat = re.compile(
                    r'\brustc_library_with_features\(\s*"'
                    + re.escape(orig_name)
                    + r'"\s*\)\s*\{'
                )
                variant_names = set()
                for fm in pat.finditer(code_before):
                    fbody = code_before[fm.end() - 1 : call_end(code_before, fm.end() - 1)]
                    for vm in re.finditer(r'\btarget_name\s*=\s*"([^"$]+)"', fbody):
                        if vm.group(1):
                            variant_names.add(vm.group(1))
                is_feature_set_expansion = all(
                    "rustc_library" in new.get(v, (set(), 0))[0] for v in variant_names
                )
            # Accept a GN cc_test_executable converted from a Bazel fx_cc_binary(testonly = True):
            # bazel2gn maps fx_cc_binary/cc_binary to executable(). The executable must keep
            # cc_test_executable's LTO config (see append_lost_lto_config_error); prefer
            # fx_cc_test_binary, which bazel2gn turns into cc_test_executable().
            is_cc_test_executable_conversion = (
                old_types == {"cc_test_executable"}
                and new_types == {"executable"}
                and name in bazel_names
                and is_testonly_target(after, name)
            )
            if is_cc_test_executable_conversion:
                was_tmpl = next(iter(old_types))
                _emit(
                    findings,
                    "cc_test_executable_converted",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was GN `{was_tmpl}` and is now a bazel2gn-generated\n"
                    "testonly `executable` from a Bazel fx_cc_binary(testonly = True); this type\n"
                    "change is accepted as long as the LTO config is kept.",
                    "None needed for the type change; do not dispute or work around this\n"
                    "INFO. Keep the LTO config (`cc_test_executable_lost_lto_config`), or\n"
                    "use `fx_cc_test_binary`, which keeps GN `cc_test_executable()`.",
                )
                append_lost_lto_config_error(
                    findings, before, after, gn_rel, label, name, line, was_tmpl, old_name=orig_name
                )
            # Accept a GN C++ `test` that becomes the `cc_test_executable` bazel2gn generates
            # for a Bazel `fx_cc_test_binary`. Both link with the no-FatLTO config; the GN copy
            # installs to `bin/` instead of `test/` and doesn't register a host test by itself.
            is_test_to_cc_test_executable = (
                old_types == {"test"}
                and new_types == {"cc_test_executable"}
                and name in bazel_names
            )
            # Accept a GN target name overloaded across `if (is_host)` (`test()` /
            # `cc_test_executable()` / `executable()`) and `else` (`fuchsia_unittest_package()` /
            # `fuchsia_test_package()`) when consolidated into a shared `cc_test_executable()`
            # binary plus the device test package (and a `host_test()` when built on host).
            consolidated_bins = (
                consolidated_cc_test_bins(after, name, new)
                if (
                    old_types
                    <= {
                        "fuchsia_unittest_package",
                        "fuchsia_test_package",
                        "test",
                        "cc_test_executable",
                        "executable",
                    }
                    and bool(old_types & {"fuchsia_unittest_package", "fuchsia_test_package"})
                    and bool(old_types & {"test", "cc_test_executable", "executable"})
                    and new_types <= {"fuchsia_unittest_package", "fuchsia_test_package"}
                    and name in bazel_names
                )
                else set()
            )
            is_consolidated_host_and_device_test_pkg = bool(consolidated_bins)
            if (
                is_test_to_cc_test_executable
                or (is_consolidated_host_and_device_test_pkg and "test" in old_types)
            ) and host_test_lost(pkg, orig_name, after, consolidated_bins):
                _emit(
                    findings,
                    "host_test_lost",
                    "ERROR",
                    gn_rel,
                    line,
                    f"`{label}` was GN `test()`, which GN built on host as a host test\n"
                    "(a GN file listed it with `($host_toolchain)`), but the generated\n"
                    "`cc_test_executable()` doesn't register a host test and no GN `host_test()`\n"
                    "in this BUILD.gn runs it, so GN silently stops running it.",
                    f'Add a Bazel `host_test(name = "{name}_host_test", binary = ":{name}",\n'
                    "target_compatible_with = HOST_OS_CONSTRAINTS)` wrapping the same\n"
                    "fx_cc_test_binary, exported to CQ as in the coder instructions, and a\n"
                    "hand-written GN `host_test()` above the BAZEL2GN SENTINEL with\n"
                    f'`deps = [ ":{name}" ]`, `binary_path` set to the binary and\n'
                    f'`target = get_label_info(":{name}", "label_with_toolchain")`, and point\n'
                    "the GN group at it with `($host_toolchain)`, as in the coder instructions.",
                )
            elif is_test_to_cc_test_executable:
                _emit(
                    findings,
                    "test_became_cc_test_executable",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was GN `test()` and is now the `cc_test_executable()` bazel2gn\n"
                    "generates for a Bazel fx_cc_test_binary, so this type change is expected.\n"
                    "Unlike `test()`, it installs to `bin/<output_name>` in packages and doesn't\n"
                    "register a host test on host.",
                    "None needed for the type change. Custom manifests that run\n"
                    "`test/<output_name>` need `fx_packaged_binary(install_root = \"test/\")` or\n"
                    "`bin/` paths.",
                )
            # Also accept a testonly GN `executable` (e.g. from an earlier
            # fx_cc_binary(testonly = True) migration of a cc_test_executable) that becomes the
            # `cc_test_executable` of a Bazel fx_cc_test_binary: `cc_test_executable()` is an
            # `executable()` that only adds the no-FatLTO link config.
            is_executable_to_cc_test_executable = (
                old_types == {"executable"}
                and new_types == {"cc_test_executable"}
                and name in bazel_names
                and is_testonly_target(before, orig_name)
            )
            if is_executable_to_cc_test_executable:
                _emit(
                    findings,
                    "executable_became_cc_test_executable",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was a testonly GN `executable()` and is now the\n"
                    "`cc_test_executable()` bazel2gn generates for a Bazel fx_cc_test_binary,\n"
                    "which only adds the no-FatLTO link config, so this type change is expected.",
                    "None needed; do not dispute or work around this INFO.",
                )
            # Accept a GN `fuchsia_unittest_package` or `fuchsia_unittest_component` that
            # becomes `fuchsia_test_package` or `fuchsia_test_component` below the sentinel
            # when migrated to `fx_package(test_components = [...])`, `fx_test_component`, or
            # multi-binary `fx_unittest_package` in BUILD.bazel (e.g. for a custom .cml
            # manifest or test_type; fuchsia_unittest_package.gni and
            # fuchsia_unittest_component.gni expand to those templates internally).
            is_unittest_package_unwrap = (
                old_types == {"fuchsia_unittest_package"}
                and new_types == {"fuchsia_test_package"}
                and name in bazel_names
            )
            if is_unittest_package_unwrap:
                _emit(
                    findings,
                    "unittest_package_unwrapped",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was GN `fuchsia_unittest_package` and is now a "
                    "bazel2gn-generated `fuchsia_test_package` (which "
                    "`fuchsia_unittest_package.gni` expands to internally when "
                    "unrolled in Bazel for a custom manifest, test_type, or "
                    "multiple test components).",
                    "None needed; do not dispute or work around this INFO.",
                )
            is_unittest_component_unwrap = (
                is_test_root_component_in_base(before, orig_name, old_types)
                and new_types == {"fuchsia_test_component"}
                and name in bazel_names
            )
            if is_unittest_component_unwrap:
                was_comp_tmpl = next(iter(old_types))
                _emit(
                    findings,
                    "unittest_component_unwrapped",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was GN `{was_comp_tmpl}` and is now a "
                    "bazel2gn-generated `fuchsia_test_component` (required when "
                    "packaged via `fx_package(test_components = [...])` in Bazel).",
                    "None needed; do not dispute or work around this INFO.",
                )
            # Without `test_type`, `fuchsia_test_component` and `testonly` `fuchsia_component`
            # expand identically (//build/components/fuchsia_test_component.gni): helper
            # components migrate to `fx_component(testonly = True)` (`fuchsia_component`),
            # while test roots in `fx_package(test_components = [...])` require
            # `fx_test_component` (`fuchsia_test_component`).
            equiv_test_comp = equivalent_test_component_templates(
                before, after, orig_name, name, old_types, new_types
            )
            # A header-only GN `source_set()` (no compiled C/C++/asm sources) may become
            # the `static_library()` that bazel2gn emits when `alwayslink = True` is
            # omitted on the header-only `cc_library`/`fx_cc_library`: with no object
            # files, GN and Bazel link semantics are identical.
            is_header_only_source_set = (
                is_header_only_cc
                and old_types == {"source_set"}
                and new_types == {"static_library"}
            )
            # A C++ umbrella GN `group()` (forwarding deps/configs without metadata) may
            # become a sourceless `source_set()` or `static_library()` synced below the
            # sentinel from a sourceless `cc_library`/`fx_cc_library`, since bazel2gn has
            # no C++ rule that emits a multi-dep `group()` with `public_configs`.
            is_sourceless_umbrella_group = is_sourceless_umbrella_cc_group(
                before, after, orig_name, name, old_types, new_types, bazel_text, cc_libs
            )
            # `bazel2gn` converts `cc_fuzzer()` to `cpp_fuzzer()`, which forwards
            # directly to `fuchsia_library_fuzzer()` (with identical
            # `default_executable_configs` defaults) when `is_fuchsia` is true.
            is_fuzzer_template_equivalent = (
                old_types == {"fuchsia_library_fuzzer"}
                and new_types == {"cpp_fuzzer"}
                and name in bazel_names
            )
            # A pre-migration component target colliding with a pre-existing
            # `fuchsia_prebuilt_package` in `BUILD.bazel` may stay above the sentinel
            # as a pure forwarding `group` pointing to the bazel2gn-generated component
            # of the same GN type below the sentinel.
            is_prebuilt_collision_forwarding = is_prebuilt_collision_forwarding_group(
                before, after, pkg, orig_name, name, old_types, new_types, prebuilt_names
            )
            # Accept a GN Starnix Linux wrapper template (e.g.
            # `starnix_linux_executable`) converted to a bazel2gn-generated
            # `linux_resource()` paired with its same-package Linux binary target.
            starnix_res_status, starnix_src_bin = (
                check_starnix_linux_resource_conversion(
                    after, pkg, name, old_types, new_types, new, bazel_names
                )
            )
            is_starnix_linux_resource_conversion = starnix_res_status is not None
            if starnix_res_status == "missing_disable_instrumentation":
                _emit(
                    findings,
                    "starnix_linux_executable_missing_disable_instrumentation",
                    "ERROR",
                    gn_rel,
                    line,
                    f"`{label}` was GN `starnix_linux_executable`, which implicitly adds\n"
                    '`exclude_toolchain_tags += [ "instrumented" ]` on its Linux binary,\n'
                    f'but its converted binary `:{starnix_src_bin}` lacks `"instrumented"`\n'
                    "in `exclude_toolchain_tags`.",
                    f'Add `disable_instrumentation = True` to `{starnix_src_bin}` in\n'
                    f"`{bazel_rel}` and run `fx bazel2gn -d {pkg}`.",
                )
            # A GN `fuchsia_test_package` or `fuchsia_unittest_package` cut over to a
            # Bazel test package may keep a `bazel_fuchsia_package` (non-sentinel
            # cutover only, for remaining GN `subpackages`/`package_deps` consumers) or
            # `bazel_fuchsia_test_package` bridge of the same name.
            is_bridged_test_package = is_bridged_test_package_conversion(
                after, pkg, name, old_types, new_types, bazel_text
            )
            # Bazel and bazel2gn have no `action_foreach()` equivalent (`genrule` maps
            # only to single-invocation `action()`), so accept an `action_foreach()`
            # unrolled into per-input `action()` targets grouped via `public_deps` on a
            # wrapper `source_set()`, `static_library()`, or `group()`.
            is_unrolled_action_foreach = is_unrolled_action_foreach_wrapper(
                before, after, orig_name, name, old_types, new_types
            )
            if is_unrolled_action_foreach:
                now_tmpl = "/".join(sorted(new_types))
                _emit(
                    findings,
                    "action_foreach_unrolled",
                    "INFO",
                    gn_rel,
                    line,
                    f"`{label}` was GN `action_foreach` and is now a wrapper "
                    f"`{now_tmpl}` with `public_deps` on per-input `action()` "
                    "targets covering all original `sources` (`bazel2gn` has no "
                    "`action_foreach` mapping).",
                    "None needed; do not dispute or work around this INFO.",
                )
            # Accept a pre-migration `if (is_fuchsia) { fuchsia_fuzzer_package(...) } else {
            # group(...) }` target collapsed to an unconditional bazel2gn-generated
            # `fuchsia_fuzzer_package()` below the sentinel, unless GN referenced
            # `:<name>($host_toolchain)` without preserving the underlying host fuzzer deps.
            fuzzer_collapse_status, missing_host_fuzzers = (
                check_fuzzer_package_group_collapse(
                    before, after, pkg, orig_name, name, old_types, new_types, bazel_names
                )
            )
            is_fuzzer_package_group_collapse = fuzzer_collapse_status is not None
            if fuzzer_collapse_status == "host_fuzzer_lost":
                deps_hint = (
                    ", ".join(f"`{d}($host_toolchain)`" for d in missing_host_fuzzers)
                    if missing_host_fuzzers
                    else "the underlying fuzzer target(s) with `($host_toolchain)`"
                )
                _emit(
                    findings,
                    "host_fuzzer_group_lost",
                    "ERROR",
                    gn_rel,
                    line,
                    f"`{label}` previously defined a non-Fuchsia `else` `group()` that was\n"
                    "referenced with `($host_toolchain)` in base GN, whereas unconditional\n"
                    "`fuchsia_fuzzer_package()` forwards non-default toolchains to\n"
                    "`$default_toolchain` instead of building the host fuzzer target(s).",
                    f"Replace `:{orig_name}($host_toolchain)` in `{gn_rel}` with direct\n"
                    f"references to {deps_hint} so GN still builds and runs the host fuzzer\n"
                    "target(s).",
                )
            if new_types != old_types and not (
                is_cc_test_executable_conversion
                or is_test_to_cc_test_executable
                or is_consolidated_host_and_device_test_pkg
                or is_executable_to_cc_test_executable
                or is_test_suite_conversion
                or is_host_tool_conversion
                or is_bazel_input_transition
                or is_fuchsia_package_conversion
                or is_bridged_test_package
                or is_feature_set_expansion
                or is_unittest_package_unwrap
                or is_unittest_component_unwrap
                or equiv_test_comp
                or is_header_only_source_set
                or is_sourceless_umbrella_group
                or is_fuzzer_template_equivalent
                or is_prebuilt_collision_forwarding
                or is_starnix_linux_resource_conversion
                or is_unrolled_action_foreach
                or is_fuzzer_package_group_collapse
            ):
                findings.append(
                    type_change_finding(label, name, pkg, gn_rel, line, old_types, new_types)
                )
        elif name in cc_libs:
            rule, alwayslink, line = cc_libs[name]
            if not is_header_only_cc:
                f = alwayslink_finding(label, name, pkg, bazel_rel, rule, alwayslink, line, old_types)
                if f:
                    findings.append(f)
        elif (
            bazel_text
            and name not in bazel_names
            and not (
                name.replace("-", "_") in bazel_norm_names
                and (
                    after is None
                    or any(
                        k.replace("-", "_") == name.replace("-", "_") and new[k][0] == old_types
                        for k in new
                    )
                )
                and not has_external_target_refs(pkg, orig_name)
            )
            and (old_types <= GN_CONVERTIBLE_SYMMETRY_TEMPLATES)
            and not is_testonly_target(before, name)
        ):
            was = "/".join(sorted(old_types))
            dead_reason = dropped_unbuildable_dead.get(orig_name)
            if dead_reason:
                _emit(
                    findings,
                    "dropped_unbuildable_dead_target",
                    "INFO",
                    bazel_rel,
                    1,
                    f"`{label}` (GN `{was}`) existed in `{gn_rel}` in base GN but was\n"
                    f"omitted from `{bazel_rel}` and `{gn_rel}`; verified unbuildable\n"
                    f"dead code ({dead_reason}) with zero callers across the checkout.",
                    "None needed; do not dispute or work around this INFO. Mention the\n"
                    "removed dead target(s) in the commit message.",
                )
            else:
                _emit(
                    findings,
                    "missing_migrated_target",
                    "ERROR",
                    bazel_rel,
                    1,
                    f"`{label}` (GN `{was}`) existed in `{gn_rel}` in base GN but is missing from both "
                    f"`{bazel_rel}` and `{gn_rel}`. Every convertible non-test GN target must have a "
                    f"corresponding target in `{bazel_rel}` (or remain in `{gn_rel}` above the BAZEL2GN SENTINEL "
                    "if blocked by a GN-only attribute).",
                    f"Migrate `{name}` (`{was}`) to `{bazel_rel}` and run `fx bazel2gn -d {pkg}` (or restore it "
                    f"in `{gn_rel}` if it cannot be migrated). If dropping `{label}` was intentional because it "
                    "had zero reverse dependencies and is dead code, dispute this finding in the CoderReport.",
                )

    check_renamed_cc_test_executable_lto_config(
        findings, before, after, old, new, bazel_text, bazel_names, gn_rel
    )

    # Check `build/bazel/**` for `@gn_targets//.../<pkg>` references that are no longer
    # backed by an active dual-build `bazel_input_*` target in `<pkg>/BUILD.gn`.
    if bazel_text and (had_bazel_input or has_bazel_host_tool):
        gn_targets_pat = re.compile(
            r'@gn_targets//(?:[^\s"\':]+/)?'
            + re.escape(pkg)
            + r'(?::([^\s"\',)\]]+))?(?=["\'\s,)\]])'
        )
        bazel_dir = os.path.join(workdir, "build/bazel")
        if os.path.isdir(bazel_dir):
            pkg_default_name = os.path.basename(pkg)
            for root, _, files in os.walk(bazel_dir):
                for fn in sorted(files):
                    if not (fn in ("BUILD.bazel", "BUILD") or fn.endswith(".bzl")):
                        continue
                    rel_f = os.path.relpath(os.path.join(root, fn), workdir)
                    txt = new_text(rel_f)
                    if not txt:
                        continue
                    code_f = blank_comments(txt)
                    for gm in gn_targets_pat.finditer(code_f):
                        ref_target = gm.group(1) or pkg_default_name
                        if ref_target in active_gn_target_names:
                            continue
                        _emit(
                            findings,
                            "stale_gn_targets_reference",
                            "ERROR",
                            rel_f,
                            line_of(code_f, gm.start()),
                            f"`{rel_f}` still references `{gm.group(0)}`, which bridged "
                            f"`//{pkg}` from GN via `bazel_input_file`, even though `//{pkg}` "
                            f"is now migrated to `{bazel_rel}` without an active "
                            "`bazel_input_*` bridge.",
                            f"Replace `{gm.group(0)}` in `{rel_f}` with the migrated Bazel "
                            f"target label in `//{pkg}` (e.g. `//{pkg}:{ref_target}`) so Bazel "
                            f"rules use the Bazel-compiled target directly, and ensure "
                            f"`{bazel_rel}` grants visibility to `{rel_f}`'s package or "
                            'callers (such as `"//build/bazel:__subpackages__"`).',
                        )

print(json.dumps(findings, indent=2))
PYEOF
