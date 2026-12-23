#!/usr/bin/env fuchsia-vendored-python
# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import dataclasses
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import types
from collections.abc import Collection, Mapping, MutableSet, Sequence, Set

# Fuchsia Python style prefers typing.Callable over collections.abc.Callable.
from typing import Any, Callable  # noqa: UP035

# Golden file build API module.
_GOLDEN_FILES_JSON = "golden_files.json"

# Top-level directories under FUCHSIA_DIR that should not be scanned for
# Bazel golden targets (output dirs, prebuilts, external/vendor trees).
_EXCLUDED_BAZEL_ROOTS = frozenset(
    {
        "fuchsia_build_generated",
        "out",
        "prebuilt",
        "third_party",
        "vendor",
    }
)

# Rule self-tests and negative test fixtures verified by
# `//build/bazel/rules/tests:all`.
_EXCLUDED_BAZEL_PACKAGES = ("//build/bazel/...",)

# Bazel exit code when `--keep_going` succeeds on some targets and fails
# loading/analysis on others (still emitting valid targets to stdout).
_BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE = 3

# LINT.IfChange(bazel_golden_rules)
# Maps each Bazel build-action golden rule class to the attribute names holding
# checked-in golden file labels: `(single_label_attrs, list_label_attrs)`.
_BUILD_ACTION_GOLDEN_RULES = types.MappingProxyType(
    {
        "verify_golden_files": (("golden_file",), ("golden_files",)),
        "_golden_go_proto": (("descriptor_golden",), ("goldens",)),
        "_verify_rustc_bindgen_golden": (("checked_in_source",), ()),
        "devicetree": (("golden",), ()),
    }
)
_DML_PARSED_CHECK_RULE_CLASS = "_dml_parsed_check"
_HOST_COMPATIBLE_RULE_CLASSES = frozenset(
    {
        "_golden_go_proto",
        "_verify_rustc_bindgen_golden",
        "devicetree",
    }
)
# LINT.ThenChange(
#     //build/bazel/rules/devicetree/devicetree.bzl:devicetree_rule,
#     //build/bazel/rules/drivers/dml_parsed.bzl:dml_parsed_check_rule,
#     //build/bazel/rules/go/golden_go_proto.bzl:golden_go_proto_rule,
#     //build/bazel/rules/golden_files.bzl:verify_golden_files_rule,
#     //build/bazel/rules/rust/rustc_bindgen.bzl:rustc_bindgen_golden_rule,
# )

# LINT.IfChange(bazel_rbe_exec_strategy_map)
_BAZEL_RBE_EXEC_STRATEGY_MAP = types.MappingProxyType(
    {
        "remote": "--config=remote",
        "local": "--config=remote_cache_only",
        "nocache": "--config=nocache",
    }
)
# LINT.ThenChange(
#     //build/bazel/scripts/bazel_action_utils.py:bazel_rbe_exec_strategy_map,
#     //tools/devshell/build:bazel_rbe_exec_strategy_map,
# )

# LINT.IfChange(bazel_rbe_analysis_config)
_BAZEL_RBE_ANALYSIS_STRATEGIES = frozenset({"remote", "nocache"})
_BAZEL_REMOTE_ANALYSIS_CONFIG = "--config=_remote_analysis"
# LINT.ThenChange(
#     //build/bazel/scripts/bazel_action_utils.py:bazel_rbe_analysis_config,
# )

_LABEL_ATTR_TYPES = frozenset(
    {
        "LABEL",
        "LABEL_LIST",
        "LABEL_DICT_UNARY",
        "LABEL_KEYED_STRING_DICT",
        "OUTPUT",
        "OUTPUT_LIST",
    }
)

_DESCRIPTION = """
Reruns golden file checks in the current build, relying on the GN
"golden_files" build API module and Bazel golden targets. That is, unless
`--list` is passed, in which case this command only prints out the associated
goldens.

The goldens may be filtered by a substring of their source path (e.g., a
full source-relative directory) or by a regular expression; if no search
term is provided, all accessible golden files will be matched.

Bazel golden targets are discovered with `fx bazel query` across top-level
Fuchsia source directories containing Bazel packages (excluding
`//build/bazel/...` rule self-tests) plus any host test suites in
`bazel_host_test_targets.txt`:

- `golden_test()` host tests (//build/bazel/rules/testing:golden_test.bzl) are
  run with `fx bazel test --config=host`, or updated with
  `fx bazel run --config=host <label> -- --update` when `update_goldens=true`
  is set in GN args.
- Build-action golden targets (`verify_golden_files()`, `golden_go_proto()`,
  `rustc_bindgen_golden()`, `devicetree()`, and `dml_parsed()`) are built with
  `fx build --host` or `fx build --fuchsia_platform`, which automatically
  updates goldens in-place when `update_goldens=true` is set in GN args.

Like rebuilding a GN golden_files() target, updating a Bazel golden target
updates every golden it checks, not just the ones that match the search term.
Goldens already covered by GN `golden_files.json` are deduplicated so dual
GN+Bazel targets are not listed or run twice.

TODO(crbug.com/gn/301): GN golden metadata may be stale. Until this bug is
resolved, users must take care to make sure their build metadata is up to date
(e.g., via `fx gen`) before invoking this command.
"""


class _BazelQueryError(Exception):
    """Raised when a `fx bazel query` or `fx bazel cquery` invocation fails."""


@dataclasses.dataclass(frozen=True)
class _BazelGoldenTarget:
    """Metadata for a single Bazel golden target discovered via `bazel query`."""

    label: str
    rule_class: str
    goldens: Sequence[str]
    target_compatible_with: Sequence[str] = ()
    is_golden_test: bool = False
    has_configurable_goldens: bool = False
    has_configurable_tcw: bool = False


def _normalize_bazel_label(label: str) -> str:
    if label.startswith("@@//"):
        return label[2:]
    if label.startswith("@//"):
        return label[1:]
    return label


def _bazel_label_to_source_path(label: str) -> str | None:
    normalized = _normalize_bazel_label(label)
    if not normalized.startswith("//"):
        return None
    package_and_target = normalized[2:]
    if ":" in package_and_target:
        pkg, name = package_and_target.split(":", 1)
    else:
        pkg = package_and_target
        name = os.path.basename(pkg)
    if not name:
        return None
    return f"{pkg}/{name}" if pkg else name


def _quote_bazel_query_label(label: str) -> str:
    escaped = label.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _update_goldens(build_dir: str) -> bool:
    with open(os.path.join(build_dir, "args.json")) as f:
        parsed_args = json.load(f)
    return (
        bool(parsed_args.get("update_goldens", False))
        if isinstance(parsed_args, dict)
        else False
    )


def _read_bazel_rbe_settings(build_dir: str) -> tuple[bool, str | None]:
    settings_path = pathlib.Path(build_dir) / "rbe_settings.json"
    if not settings_path.exists():
        return (False, None)
    with settings_path.open() as f:
        settings = json.load(f)
    final_settings = settings.get("final", {})
    if not isinstance(final_settings, dict):
        return (False, None)
    enabled = bool(final_settings.get("bazel_enable", False))
    strategy = final_settings.get("bazel_exec_strategy")
    if not enabled or not isinstance(strategy, str) or not strategy:
        return (False, None)
    return (True, strategy)


def _bazel_rbe_config_args(build_dir: str) -> Sequence[str]:
    enabled, strategy = _read_bazel_rbe_settings(build_dir)
    if not enabled or strategy is None:
        return ()
    config_flag = _BAZEL_RBE_EXEC_STRATEGY_MAP.get(strategy)
    return (config_flag,) if config_flag is not None else ()


def _bazel_rbe_analysis_config_args(build_dir: str) -> Sequence[str]:
    enabled, strategy = _read_bazel_rbe_settings(build_dir)
    if enabled and strategy in _BAZEL_RBE_ANALYSIS_STRATEGIES:
        return (_BAZEL_REMOTE_ANALYSIS_CONFIG,)
    return ()


def _read_host_test_suites(build_dir: str) -> Sequence[str]:
    suites_path = pathlib.Path(build_dir) / "bazel_host_test_targets.txt"
    if not suites_path.exists():
        return ()
    return tuple(suites_path.read_text().split())


def _read_bazelignore_paths(fuchsia_dir: str) -> Set[str]:
    ignore_path = pathlib.Path(fuchsia_dir) / ".bazelignore"
    if not ignore_path.is_file():
        return frozenset()
    ignored = set()
    for raw_line in ignore_path.read_text().splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        normalized = pathlib.PurePosixPath(line.lstrip("/")).as_posix()
        if normalized and normalized != ".":
            ignored.add(normalized)
    return frozenset(ignored)


def _build_dir_top_level_name(fuchsia_dir: str, build_dir: str) -> str | None:
    fuchsia_root = pathlib.Path(fuchsia_dir).resolve()
    build_root = pathlib.Path(build_dir).resolve()
    try:
        rel_path = build_root.relative_to(fuchsia_root)
    except ValueError:
        return None
    return rel_path.parts[0] if rel_path.parts else None


def _dir_contains_bazel_build_file(
    root_dir: str,
    root_name: str,
    ignored_rel_paths: Set[str],
) -> bool:
    for dirpath, dirnames, filenames in os.walk(root_dir):
        rel_dir = os.path.relpath(dirpath, root_dir)
        kept_dirnames = []
        for dirname in sorted(dirnames):
            if dirname.startswith("."):
                continue
            if rel_dir == ".":
                sub_rel = f"{root_name}/{dirname}"
            else:
                sub_rel = f"{root_name}/{pathlib.PurePath(rel_dir).as_posix()}/{dirname}"
            if sub_rel not in ignored_rel_paths:
                kept_dirnames.append(dirname)
        dirnames[:] = kept_dirnames
        if "BUILD.bazel" in filenames or "BUILD" in filenames:
            return True
    return False


def _discover_bazel_source_roots(
    fuchsia_dir: str,
    build_dir: str,
) -> Sequence[str]:
    ignored_rel_paths = _read_bazelignore_paths(fuchsia_dir)
    excluded_top_level = set(_EXCLUDED_BAZEL_ROOTS)
    for rel_path in ignored_rel_paths:
        if "/" not in rel_path:
            excluded_top_level.add(rel_path)
    if (
        build_dir_root := _build_dir_top_level_name(fuchsia_dir, build_dir)
    ) is not None:
        excluded_top_level.add(build_dir_root)

    entries = sorted(os.scandir(fuchsia_dir), key=lambda entry: entry.name)
    discovered = []
    for entry in entries:
        if not entry.is_dir(follow_symlinks=False):
            continue
        name = entry.name
        if (
            name.startswith(".")
            or name.startswith("bazel-")
            or name in excluded_top_level
        ):
            continue
        if _dir_contains_bazel_build_file(entry.path, name, ignored_rel_paths):
            discovered.append(name)
    return tuple(discovered)


def _build_bazel_golden_query(
    fuchsia_dir: str,
    build_dir: str,
    host_test_suites: Sequence[str],
) -> str | None:
    source_roots = tuple(
        f"//{root}/..."
        for root in _discover_bazel_source_roots(fuchsia_dir, build_dir)
    )
    query_parts = []

    if source_roots:
        clean_scope = " + ".join(source_roots)
        if "//build/..." in source_roots:
            for excluded in _EXCLUDED_BAZEL_PACKAGES:
                clean_scope += f" - {excluded}"
        rule_regex = "|".join(_BUILD_ACTION_GOLDEN_RULES)
        # LINT.IfChange(golden_test_query)
        query_parts.append(
            f"(let scope = {clean_scope} in "
            'let non_manual = $scope - attr(tags, "[\\[ ]manual[,\\]]", $scope) in '
            'attr(tags, "[\\[ ]golden_test[,\\]]", $non_manual) + '
            f'kind("^({rule_regex}) rule$", $non_manual) + '
            'kind("^verify_golden_files rule$", '
            f'deps(kind("^{_DML_PARSED_CHECK_RULE_CLASS} rule$", $non_manual), 1)))'
        )
        # LINT.ThenChange(//build/bazel/rules/testing/golden_test.bzl:golden_test_query)

    if host_test_suites:
        # Quote the labels, because a `+` in one (e.g. "//foo:c++_test") would
        # be parsed as an operator.
        quoted = " ".join(
            _quote_bazel_query_label(label) for label in host_test_suites
        )
        query_parts.append(
            f'attr(tags, "[\\[ ]golden_test[,\\]]", tests(set({quoted})))'
        )

    return " + ".join(query_parts) if query_parts else None


def _attr_string_value(
    attrs: Mapping[str, Mapping[str, Any]],
    name: str,
) -> str | None:
    attr = attrs.get(name)
    if attr is None:
        return None
    val = attr.get("stringValue")
    return val if isinstance(val, str) and val else None


def _attr_string_list(
    attrs: Mapping[str, Mapping[str, Any]],
    name: str,
) -> Sequence[str]:
    attr = attrs.get(name)
    if attr is None:
        return ()
    val = attr.get("stringListValue")
    if not isinstance(val, list):
        return ()
    return tuple(item for item in val if isinstance(item, str))


def _is_configurable_attr(
    attrs: Mapping[str, Mapping[str, Any]],
    name: str,
    *,
    is_list: bool,
) -> bool:
    attr = attrs.get(name)
    if attr is None or not attr.get("explicitlySpecified"):
        return False
    if is_list:
        return not attr.get("stringListValue")
    return not attr.get("stringValue")


def _collect_attr_labels(attr: Mapping[str, Any]) -> Sequence[str]:
    attr_type = attr.get("type")
    if attr_type is not None and attr_type not in _LABEL_ATTR_TYPES:
        return ()

    labels = []
    str_val = attr.get("stringValue")
    if isinstance(str_val, str) and (
        attr_type is not None or str_val.startswith(("//", "@"))
    ):
        labels.append(_normalize_bazel_label(str_val))

    list_val = attr.get("stringListValue")
    if isinstance(list_val, list):
        for item in list_val:
            if isinstance(item, str) and (
                attr_type is not None or item.startswith(("//", "@"))
            ):
                labels.append(_normalize_bazel_label(item))

    dict_unary = attr.get("labelDictUnaryValue")
    if isinstance(dict_unary, list):
        for entry in dict_unary:
            if isinstance(entry, dict) and isinstance(entry.get("value"), str):
                labels.append(_normalize_bazel_label(entry["value"]))

    keyed_dict = attr.get("labelKeyedStringDictValue")
    if isinstance(keyed_dict, list):
        for entry in keyed_dict:
            if isinstance(entry, dict) and isinstance(entry.get("key"), str):
                labels.append(_normalize_bazel_label(entry["key"]))

    return tuple(labels)


def _extract_configurable_golden_candidates(
    rule: Mapping[str, Any],
    attrs: Mapping[str, Mapping[str, Any]],
    golden_attr_names: Set[str],
) -> Sequence[str]:
    # Exclude every label referenced by non-golden attributes (including
    # `$config_dependencies`, implicit tool attrs like `$verify_script`,
    # `srcs`, `candidate_files`, `dts`, `deps`, and `package_metadata`) so
    # `ruleInput` retains only plausible golden file labels without
    # blanket-excluding `//build/`.
    excluded_labels = {"//:license"}
    for attr_name, attr in attrs.items():
        if attr_name in golden_attr_names:
            continue
        excluded_labels.update(_collect_attr_labels(attr))

    candidate_paths = []
    for raw_input in rule.get("ruleInput", ()):
        if not isinstance(raw_input, str):
            continue
        normalized = _normalize_bazel_label(raw_input)
        if normalized in excluded_labels or not normalized.startswith("//"):
            continue
        if (
            source_path := _bazel_label_to_source_path(normalized)
        ) is not None and source_path not in candidate_paths:
            candidate_paths.append(source_path)

    return tuple(candidate_paths)


def _parse_bazel_golden_rule(
    rule: Mapping[str, Any],
) -> _BazelGoldenTarget | None:
    raw_name = rule.get("name")
    rule_class = rule.get("ruleClass")
    if not isinstance(raw_name, str) or not isinstance(rule_class, str):
        return None
    label = _normalize_bazel_label(raw_name)
    attrs = {
        a["name"]: a
        for a in rule.get("attribute", ())
        if isinstance(a, dict) and isinstance(a.get("name"), str)
    }

    tcw = _attr_string_list(attrs, "target_compatible_with")
    has_configurable_tcw = _is_configurable_attr(
        attrs, "target_compatible_with", is_list=True
    )
    tags = frozenset(_attr_string_list(attrs, "tags"))

    if rule_class == "host_test" or (
        "golden_test" in tags and rule_class not in _BUILD_ACTION_GOLDEN_RULES
    ):
        test_goldens = []
        for arg in _attr_string_list(attrs, "test_args"):
            # LINT.IfChange(golden_test_args)
            if arg.startswith("--golden-source-path="):
                golden = arg.split("=", 1)[1]
                if golden and golden not in test_goldens:
                    test_goldens.append(golden)
            # LINT.ThenChange(//build/bazel/rules/testing/golden_test.bzl:golden_test_args)
        if not test_goldens:
            return None
        return _BazelGoldenTarget(
            label=label,
            rule_class=rule_class,
            goldens=tuple(test_goldens),
            target_compatible_with=tcw,
            is_golden_test=True,
            has_configurable_tcw=has_configurable_tcw,
        )

    attr_spec = _BUILD_ACTION_GOLDEN_RULES.get(rule_class)
    if attr_spec is None:
        return None
    single_attrs, list_attrs = attr_spec
    golden_attr_names = frozenset((*single_attrs, *list_attrs))

    build_goldens = []
    has_configurable_goldens = False
    for attr_name in single_attrs:
        if (single := _attr_string_value(attrs, attr_name)) is not None:
            if (
                path := _bazel_label_to_source_path(single)
            ) is not None and path not in build_goldens:
                build_goldens.append(path)
        elif _is_configurable_attr(attrs, attr_name, is_list=False):
            has_configurable_goldens = True

    for attr_name in list_attrs:
        for lbl in _attr_string_list(attrs, attr_name):
            if (
                path := _bazel_label_to_source_path(lbl)
            ) is not None and path not in build_goldens:
                build_goldens.append(path)
        if _is_configurable_attr(attrs, attr_name, is_list=True):
            has_configurable_goldens = True

    if has_configurable_goldens:
        for path in _extract_configurable_golden_candidates(
            rule, attrs, golden_attr_names
        ):
            if path not in build_goldens:
                build_goldens.append(path)

    if not build_goldens and not has_configurable_goldens:
        return None

    return _BazelGoldenTarget(
        label=label,
        rule_class=rule_class,
        goldens=tuple(build_goldens),
        target_compatible_with=tcw,
        is_golden_test=False,
        has_configurable_goldens=has_configurable_goldens,
        has_configurable_tcw=has_configurable_tcw,
    )


def _is_host_constrained(tcw: Collection[str]) -> bool:
    return any(
        c.endswith("//os:linux") or c.endswith("//os:macos") for c in tcw
    )


def _is_fuchsia_constrained(tcw: Collection[str]) -> bool:
    return any(c.endswith("//os:fuchsia") for c in tcw)


def _run_bazel_golden_query(query: str) -> str:
    with tempfile.NamedTemporaryFile(
        mode="w", suffix=".bazel_query", delete=False
    ) as query_file:
        query_file.write(query)
        query_file_path = query_file.name

    try:
        query_process = subprocess.run(
            (
                "fx",
                "bazel",
                "query",
                "--config=quiet",
                "--keep_going",
                "--output=streamed_jsonproto",
                f"--query_file={query_file_path}",
            ),
            capture_output=True,
            text=True,
        )
    finally:
        try:
            os.unlink(query_file_path)
        except OSError:
            pass

    if query_process.returncode not in (
        0,
        _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE,
    ):
        raise _BazelQueryError(
            f"`fx bazel query` failed:\n{query_process.stderr}"
        )
    if query_process.returncode == _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE:
        print(
            "Warning: `fx bazel query` hit partial failures; using valid "
            f"results:\n{query_process.stderr}",
            file=sys.stderr,
        )
    return query_process.stdout


def _query_bazel_golden_targets(
    build_dir: str,
    fuchsia_dir: str,
) -> Sequence[_BazelGoldenTarget]:
    initial_suites = _read_host_test_suites(build_dir)
    query = _build_bazel_golden_query(fuchsia_dir, build_dir, initial_suites)
    if query is None:
        return ()

    query_stdout = _run_bazel_golden_query(query)

    # `fx bazel` may invoke `fx-update-bazel-workspace` -> `fx gen`,
    # regenerating `bazel_host_test_targets.txt`. Re-query once if suites
    # changed.
    refreshed_suites = _read_host_test_suites(build_dir)
    if refreshed_suites != initial_suites:
        refreshed_query = _build_bazel_golden_query(
            fuchsia_dir, build_dir, refreshed_suites
        )
        if refreshed_query is None:
            return ()
        query_stdout = _run_bazel_golden_query(refreshed_query)

    targets_by_label = {}
    for line in query_stdout.splitlines():
        if not line.strip():
            continue
        # `fx bazel` may print `fx-update-bazel-workspace` / `fx gen` notices
        # to stdout before the `streamed_jsonproto` lines.
        try:
            parsed_line = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(parsed_line, dict):
            continue
        rule = parsed_line.get("rule")
        if not isinstance(rule, dict):
            continue
        if (target := _parse_bazel_golden_rule(rule)) is not None:
            targets_by_label[target.label] = target

    return tuple(sorted(targets_by_label.values(), key=lambda t: t.label))


def _resolve_configurable_goldens(
    targets: Sequence[_BazelGoldenTarget],
    config: str,
    analysis_rbe_args: Sequence[str],
) -> Mapping[str, Sequence[str]]:
    if not targets:
        return {}
    targets_by_label = {target.label: target for target in targets}
    quoted = " ".join(
        _quote_bazel_query_label(target.label) for target in targets
    )
    cquery_process = subprocess.run(
        (
            "fx",
            "bazel",
            "cquery",
            "--config=quiet",
            f"--config={config}",
            "--keep_going",
            *analysis_rbe_args,
            "--output=jsonproto",
            f"set({quoted})",
        ),
        capture_output=True,
        text=True,
    )
    if cquery_process.returncode not in (
        0,
        _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE,
    ):
        raise _BazelQueryError(
            f"`fx bazel cquery --config={config}` failed while resolving "
            f"configurable goldens:\n{cquery_process.stderr}"
        )
    if cquery_process.returncode == _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE:
        print(
            f"Warning: `fx bazel cquery --config={config}` hit partial "
            "analysis failures while resolving configurable goldens; using "
            f"valid results:\n{cquery_process.stderr}",
            file=sys.stderr,
        )

    if not cquery_process.stdout.strip():
        return {}

    payload = json.loads(cquery_process.stdout)
    resolved = {}
    for entry in payload.get("results", ()):
        rule = entry.get("target", {}).get("rule")
        if not isinstance(rule, dict):
            continue
        label = _normalize_bazel_label(str(rule.get("name", "")))
        raw_rule_class = rule.get("ruleClass")
        if isinstance(raw_rule_class, str):
            rule_class = raw_rule_class
        elif (target_info := targets_by_label.get(label)) is not None:
            rule_class = target_info.rule_class
        else:
            rule_class = ""
        attr_spec = _BUILD_ACTION_GOLDEN_RULES.get(rule_class)
        if attr_spec is None:
            continue
        single_attrs, list_attrs = attr_spec
        attrs = {
            a["name"]: a
            for a in rule.get("attribute", ())
            if isinstance(a, dict) and isinstance(a.get("name"), str)
        }
        paths = []
        for attr_name in single_attrs:
            if (single := _attr_string_value(attrs, attr_name)) is not None:
                if (
                    path := _bazel_label_to_source_path(single)
                ) is not None and path not in paths:
                    paths.append(path)
        for attr_name in list_attrs:
            for lbl in _attr_string_list(attrs, attr_name):
                if (
                    path := _bazel_label_to_source_path(lbl)
                ) is not None and path not in paths:
                    paths.append(path)
        if paths:
            resolved[label] = tuple(paths)
    return resolved


def _check_host_compatibility(
    labels: Sequence[str],
    analysis_rbe_args: Sequence[str],
) -> Mapping[str, bool]:
    if not labels:
        return {}
    quoted = " ".join(_quote_bazel_query_label(lbl) for lbl in labels)
    starlark_expr = (
        'json.encode({"label": str(target.label), '
        '"compatible": bool(providers(target)) and '
        '"IncompatiblePlatformProvider" not in providers(target)})'
    )
    cquery_process = subprocess.run(
        (
            "fx",
            "bazel",
            "cquery",
            "--config=quiet",
            "--config=host",
            "--keep_going",
            *analysis_rbe_args,
            "--output=starlark",
            f"--starlark:expr={starlark_expr}",
            f"set({quoted})",
        ),
        capture_output=True,
        text=True,
    )
    if cquery_process.returncode not in (
        0,
        _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE,
    ):
        raise _BazelQueryError(
            "`fx bazel cquery --config=host` failed while checking platform "
            f"compatibility:\n{cquery_process.stderr}"
        )
    if cquery_process.returncode == _BAZEL_EXITCODE_PARTIAL_ANALYSIS_FAILURE:
        print(
            "Warning: `fx bazel cquery --config=host` hit partial analysis "
            "failures while checking platform compatibility; defaulting "
            f"unresolved targets to `--fuchsia_platform`:\n"
            f"{cquery_process.stderr}",
            file=sys.stderr,
        )

    compatibility = {}
    for line in cquery_process.stdout.splitlines():
        if not line.strip():
            continue
        try:
            item = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(item, dict) and isinstance(item.get("label"), str):
            compatibility[_normalize_bazel_label(item["label"])] = bool(
                item.get("compatible", False)
            )
    return compatibility


def _classify_build_action_targets(
    targets: Sequence[_BazelGoldenTarget],
    analysis_rbe_args: Sequence[str],
) -> tuple[Sequence[_BazelGoldenTarget], Sequence[_BazelGoldenTarget]]:
    host_targets = []
    fuchsia_targets = []
    ambiguous_targets = []

    for target in targets:
        # Check explicit `target_compatible_with` / `select()` constraints
        # before falling back to `_HOST_COMPATIBLE_RULE_CLASSES`.
        if target.has_configurable_tcw:
            ambiguous_targets.append(target)
        elif _is_host_constrained(target.target_compatible_with):
            host_targets.append(target)
        elif _is_fuchsia_constrained(target.target_compatible_with):
            fuchsia_targets.append(target)
        elif target.rule_class in _HOST_COMPATIBLE_RULE_CLASSES:
            host_targets.append(target)
        else:
            ambiguous_targets.append(target)

    if ambiguous_targets:
        compatibility = _check_host_compatibility(
            tuple(target.label for target in ambiguous_targets),
            analysis_rbe_args,
        )
        for target in ambiguous_targets:
            if compatibility.get(target.label, False):
                host_targets.append(target)
            else:
                fuchsia_targets.append(target)

    return (tuple(host_targets), tuple(fuchsia_targets))


def _is_candidate_configurable_target(
    target: _BazelGoldenTarget,
    is_match: Callable[[str], bool],
    gn_covered_goldens: Set[str],
) -> bool:
    if not target.has_configurable_goldens:
        return False
    if not target.goldens:
        return True
    matching_candidates = tuple(g for g in target.goldens if is_match(g))
    return bool(matching_candidates) and not all(
        g in gn_covered_goldens for g in matching_candidates
    )


def _collect_uncovered_matches(
    targets: Sequence[_BazelGoldenTarget],
    is_match: Callable[[str], bool],
    gn_covered_goldens: Set[str],
    seen_goldens: MutableSet[str],
    resolved_goldens: Mapping[str, Sequence[str]] | None = None,
) -> tuple[Sequence[str], Sequence[_BazelGoldenTarget]]:
    new_matches = []
    matched_targets = []
    for target in targets:
        if resolved_goldens is None:
            goldens = target.goldens
        else:
            goldens = resolved_goldens.get(target.label, ())
        uncovered = tuple(
            g for g in goldens if is_match(g) and g not in gn_covered_goldens
        )
        if not uncovered:
            continue
        for golden in uncovered:
            if golden not in seen_goldens:
                seen_goldens.add(golden)
                new_matches.append(golden)
        matched_targets.append(target)
    return (tuple(new_matches), tuple(matched_targets))


def _unique_labels(targets: Collection[_BazelGoldenTarget]) -> Sequence[str]:
    return tuple(dict.fromkeys(target.label for target in targets))


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="fx check-goldens",
        formatter_class=argparse.RawTextHelpFormatter,
        description=_DESCRIPTION,
    )
    parser.add_argument(
        "--list",
        help="if set, only lists the matched golden files",
        action="store_true",
    )
    parser.add_argument(
        "--regex",
        help="if set, the search term will be matched as a regular expression",
        action="store_true",
    )
    parser.add_argument(
        "--all",
        help="if set, includes otherwise ignored, dynamically-specified goldens (i.e., those specified via a build-time manifest)",
        action="store_true",
    )
    parser.add_argument(
        "search_term",
        help="search term to match golden files against",
        nargs="?",
    )
    args = parser.parse_args(argv)

    env_build_dir = os.getenv("FUCHSIA_BUILD_DIR")
    if env_build_dir is None:
        print("FUCHSIA_BUILD_DIR not set")
        return 1
    build_dir = os.path.relpath(env_build_dir)
    env_fuchsia_dir = os.getenv("FUCHSIA_DIR")
    fuchsia_dir = (
        env_fuchsia_dir
        if env_fuchsia_dir is not None
        else str(pathlib.Path(__file__).resolve().parents[3])
    )

    golden_files_json = os.path.join(build_dir, _GOLDEN_FILES_JSON)
    if not os.path.exists(golden_files_json):
        subprocess.check_call(("fx", "gen"))

    with open(golden_files_json) as f:
        entries = json.load(f)

    # Account for comparisons given indirectly via build-time manifests,
    # ensuring that they are built before proceeding.
    if args.all:
        manifests = tuple(
            entry["comparison_manifest"]
            for entry in entries
            if "comparison_manifest" in entry
        )
        if manifests:
            subprocess.check_call(("fx", "build", "--", *manifests))

    # Reload `entries`, as the JSON file may have been regenerated.
    with open(golden_files_json) as f:
        entries = json.load(f)

    def is_match(filename: str) -> bool:
        if not args.search_term:
            return True
        if args.regex:
            return re.search(args.search_term, filename) is not None
        return args.search_term in filename

    stamps = []
    matches = []
    gn_covered_goldens = set()
    for entry in entries:
        if "comparisons" in entry:
            comparisons = entry["comparisons"]
        elif args.all:
            manifest = os.path.join(build_dir, entry["comparison_manifest"])
            with open(manifest) as f:
                comparisons = json.load(f)
        else:
            comparisons = ()

        matched = False
        for comparison in comparisons:
            golden = comparison["golden"]
            gn_covered_goldens.add(golden)
            if is_match(golden):
                matched = True
                matches.append(golden)
        if matched:
            stamps.append(entry["stamp"])

    try:
        bazel_targets = _query_bazel_golden_targets(build_dir, fuchsia_dir)
    except _BazelQueryError as err:
        if not matches:
            print(f"Error: {err}", file=sys.stderr)
            return 1
        print(
            f"Warning: skipping Bazel golden targets, {err}",
            file=sys.stderr,
        )
        bazel_targets = ()

    # Read RBE settings after `fx bazel query` so any `fx gen` triggered by
    # `fx-update-bazel-workspace` is reflected.
    if bazel_targets:
        rbe_args = _bazel_rbe_config_args(build_dir)
        analysis_rbe_args = _bazel_rbe_analysis_config_args(build_dir)
    else:
        rbe_args = ()
        analysis_rbe_args = ()

    seen_goldens = set(gn_covered_goldens)
    static_golden_tests = tuple(
        target for target in bazel_targets if target.is_golden_test
    )
    static_build_targets = tuple(
        target
        for target in bazel_targets
        if not target.is_golden_test and not target.has_configurable_goldens
    )
    candidate_configurable_targets = tuple(
        target
        for target in bazel_targets
        if not target.is_golden_test
        and _is_candidate_configurable_target(
            target, is_match, gn_covered_goldens
        )
    )

    test_matches, matched_golden_tests = _collect_uncovered_matches(
        static_golden_tests, is_match, gn_covered_goldens, seen_goldens
    )
    matches.extend(test_matches)

    (
        static_build_matches,
        matched_static_build_targets,
    ) = _collect_uncovered_matches(
        static_build_targets,
        is_match,
        gn_covered_goldens,
        seen_goldens,
    )
    matches.extend(static_build_matches)

    try:
        # Classify platform compatibility first (only ever invoking
        # `--config=host` `cquery`), batching configurable candidates and
        # matched static targets together in run mode.
        if args.list:
            (
                configurable_host_targets,
                configurable_fuchsia_targets,
            ) = _classify_build_action_targets(
                candidate_configurable_targets, analysis_rbe_args
            )
            static_host_targets = ()
            static_fuchsia_targets = ()
        else:
            configurable_labels = frozenset(
                target.label for target in candidate_configurable_targets
            )
            (
                all_host_targets,
                all_fuchsia_targets,
            ) = _classify_build_action_targets(
                (
                    *matched_static_build_targets,
                    *candidate_configurable_targets,
                ),
                analysis_rbe_args,
            )
            static_host_targets = tuple(
                target
                for target in all_host_targets
                if target.label not in configurable_labels
            )
            configurable_host_targets = tuple(
                target
                for target in all_host_targets
                if target.label in configurable_labels
            )
            static_fuchsia_targets = tuple(
                target
                for target in all_fuchsia_targets
                if target.label not in configurable_labels
            )
            configurable_fuchsia_targets = tuple(
                target
                for target in all_fuchsia_targets
                if target.label in configurable_labels
            )

        # Resolve host configurable targets immediately under `--config=host`.
        resolved_host_goldens = _resolve_configurable_goldens(
            configurable_host_targets, "host", analysis_rbe_args
        )
        (
            host_config_matches,
            matched_configurable_host_targets,
        ) = _collect_uncovered_matches(
            configurable_host_targets,
            is_match,
            gn_covered_goldens,
            seen_goldens,
            resolved_goldens=resolved_host_goldens,
        )
        matches.extend(host_config_matches)

        if args.list:
            resolved_fuchsia_goldens = _resolve_configurable_goldens(
                configurable_fuchsia_targets,
                "fuchsia_platform",
                analysis_rbe_args,
            )
            fuchsia_config_matches, _ = _collect_uncovered_matches(
                configurable_fuchsia_targets,
                is_match,
                gn_covered_goldens,
                seen_goldens,
                resolved_goldens=resolved_fuchsia_goldens,
            )
            matches.extend(fuchsia_config_matches)
            if matches:
                print("\n".join(matches))
            return 0

        # A failing build or test has already printed why, so pass on its exit
        # code rather than adding a traceback.
        host_commands = []
        if stamps:
            host_commands.append(("fx", "build", "--", *stamps))

        # Run `--host` build actions and `golden_test()`s before any
        # `--fuchsia_platform` `cquery` or build so the `--config=host`
        # Skyframe analysis cache stays warm.
        host_build_labels = _unique_labels(
            (*static_host_targets, *matched_configurable_host_targets)
        )
        if host_build_labels:
            host_commands.append(
                (
                    "fx",
                    "build",
                    "--host",
                    *(f"@{lbl}" for lbl in host_build_labels),
                )
            )
        if matched_golden_tests:
            test_labels = _unique_labels(matched_golden_tests)
            if _update_goldens(build_dir):
                host_commands.extend(
                    (
                        "fx",
                        "bazel",
                        "run",
                        "--config=host",
                        *rbe_args,
                        label,
                        "--",
                        "--update",
                    )
                    for label in test_labels
                )
            else:
                host_commands.append(
                    (
                        "fx",
                        "bazel",
                        "test",
                        "--config=host",
                        *rbe_args,
                        "--test_output=errors",
                        *test_labels,
                    )
                )

        for command in host_commands:
            returncode = subprocess.run(command).returncode
            if returncode != 0:
                return returncode

        # Defer `--config=fuchsia_platform` `cquery` until after all host
        # builds and tests finish.
        resolved_fuchsia_goldens = _resolve_configurable_goldens(
            configurable_fuchsia_targets,
            "fuchsia_platform",
            analysis_rbe_args,
        )
        _, matched_configurable_fuchsia_targets = _collect_uncovered_matches(
            configurable_fuchsia_targets,
            is_match,
            gn_covered_goldens,
            seen_goldens,
            resolved_goldens=resolved_fuchsia_goldens,
        )

        fuchsia_build_labels = _unique_labels(
            (*static_fuchsia_targets, *matched_configurable_fuchsia_targets)
        )
        if fuchsia_build_labels:
            returncode = subprocess.run(
                (
                    "fx",
                    "build",
                    "--fuchsia_platform",
                    *(f"@{lbl}" for lbl in fuchsia_build_labels),
                )
            ).returncode
            if returncode != 0:
                return returncode
    except _BazelQueryError as err:
        print(f"Error: {err}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
