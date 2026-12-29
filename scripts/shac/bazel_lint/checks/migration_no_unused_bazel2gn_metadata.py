# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Flags unused bazel2gn attributes and annotations without a managed BUILD.gn.

Overview:
    `bazel2gn` only syncs a `BUILD.bazel` file when a sibling `BUILD.gn` exists
    and contains the bazel2gn sentinel line. Once a package stops using
    `bazel2gn` (typically when `BUILD.gn` is deleted or hand-written without
    the sentinel), GN-conversion-only attributes and `# @bazel2gn:*` comment
    annotations become dead metadata that Bazel silently ignores.

    The canonical per-rule mapping of GN-conversion-only attributes lives in
    `//build/tools/gn2gone/gn_only_bazel_attrs.json` and is shared with
    `gn2gone unsync` (which embeds the same file via `//go:embed`) so linting
    and automated cleanup stay in sync. Matching per `(module_label, rule_name)`
    avoids false positives on generic attribute names like `configs`, `deps`,
    `output_name`, `category`, `depfile`, `inputs`, and `ldflags` when another
    rule actively uses them (e.g. `rustc_fuzzer(output_name)` or
    `vulkan_executable(configs)`).

    For each non-exempt `BUILD.bazel` file lacking a sibling `BUILD.gn` with
    the bazel2gn sentinel, `check_module()` runs two passes:

    1. **Rule/macro attribute pass**: Inspects `fc.calls`, resolves each callee
       through `fc.loaded_symbols` (normalizing package-relative `:foo.bzl`
       loads against `fc.workspace_path`), and flags any keyword argument listed
       for `(module_label, exported_name)` in `gn_only_bazel_attrs.json`.
    2. **Comment annotation pass**: Uses `find_bazel2gn_comment_annotations()`
       to tokenize comments (ignoring string literals and docstrings) and flags
       every `# @bazel2gn:<directive>` annotation.

    Findings are currently emitted at `level="warning"` without an allowlist
    because pre-existing violations remain in `fuchsia.git`. Once cleaned up,
    this check can be promoted to `level="error"`.
"""

import json
import re
from pathlib import Path, PurePosixPath

from framework import (
    BazelCheck,
    FileContext,
    FileKind,
    register_check,
)

from .bazel2gn_comment_utils import find_bazel2gn_comment_annotations

# Must match `SentinelComment` in //build/tools/bazel2gn/sentinel.go.
_BAZEL2GN_SENTINEL = "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##"

# Matches actual `# @bazel2gn:<directive>` comment annotations (anchored at the
# start of the comment so prose mentions like `# Removed @bazel2gn:skip` are
# not flagged).
_BAZEL2GN_ANNOTATION_REGEX = re.compile(
    r"^#\s*@bazel2gn:([a-zA-Z0-9_]+)(?:[:=\s]|$)"
)

# Shared with //build/tools/gn2gone/unsync.go (embedded via //go:embed).
_GN_ONLY_ATTRS_REL_PATH = Path("build/tools/gn2gone/gn_only_bazel_attrs.json")

_GN_ONLY_ATTRS_CACHE: dict[
    Path, tuple[tuple[int, int], dict[tuple[str, str], frozenset[str]]]
] = {}


def _load_gn_only_attrs_by_rule(
    fuchsia_dir: Path,
) -> dict[tuple[str, str], frozenset[str]]:
    """Loads `(normalized_module_label, rule_name) -> frozenset[attr]`.

    Reads `//build/tools/gn2gone/gn_only_bazel_attrs.json` under `fuchsia_dir`,
    cached by resolved path and `(st_mtime_ns, st_size)` so multi-file runs
    parse the table once while still picking up modifications in tests.
    """
    json_path = (fuchsia_dir / _GN_ONLY_ATTRS_REL_PATH).resolve()
    st = json_path.stat()
    stamp = (st.st_mtime_ns, st.st_size)
    cached = _GN_ONLY_ATTRS_CACHE.get(json_path)
    if cached is not None and cached[0] == stamp:
        return cached[1]

    raw = json.loads(json_path.read_text(encoding="utf-8"))
    mapping: dict[tuple[str, str], frozenset[str]] = {}
    for rule_name, spec in raw.items():
        attrs = frozenset(spec["attrs"])
        for module_label in spec["loads"]:
            mapping[(module_label, rule_name)] = attrs
    _GN_ONLY_ATTRS_CACHE[json_path] = (stamp, mapping)
    return mapping


def _resolve_module_label(fc: FileContext, module_label: str) -> str:
    """Resolves package-relative `load(":foo.bzl", ...)` labels to `//...`."""
    if not module_label.startswith(":"):
        return module_label
    pkg = PurePosixPath(fc.workspace_path).parent.as_posix()
    if pkg == ".":
        return f"//{module_label}"
    return f"//{pkg}{module_label}"


def _has_bazel2gn_managed_build_gn(fc: FileContext) -> bool:
    """Returns True if the sibling `BUILD.gn` exists and contains the sentinel."""
    gn_path = fc.root / PurePosixPath(fc.path).parent / "BUILD.gn"
    try:
        return _BAZEL2GN_SENTINEL in gn_path.read_text(
            encoding="utf-8", errors="replace"
        )
    except FileNotFoundError:
        return False


@register_check
class BazelMigrationNoUnusedBazel2gnMetadataCheck(BazelCheck):
    """Warns on bazel2gn-only attributes/annotations without a managed BUILD.gn."""

    name = "bazel_migration_no_unused_bazel2gn_metadata"
    file_kinds = frozenset({FileKind.BUILD})
    policy_exempt_globs = (
        # Tests of the build's own Bazel rules and toolchains intentionally
        # exercise GN-conversion attributes without a bazel2gn-managed BUILD.gn.
        "build/bazel/**/tests/**",
        # The Bazel SDK has its own workspace and is not managed by bazel2gn.
        "build/bazel_sdk/**",
    )
    supports_allowlist = True
    supports_targets_allowlist = True

    def check_module(self, fc: FileContext) -> None:
        # `bazel2gn` only syncs `BUILD.bazel` -> `BUILD.gn`, not repository
        # templates (`*.BUILD.bazel`).
        if PurePosixPath(fc.path).name != "BUILD.bazel":
            return

        # Keep bazel2gn attributes and annotations when the sibling BUILD.gn is
        # actively managed by bazel2gn.
        if _has_bazel2gn_managed_build_gn(fc):
            return

        gn_only_attrs_by_rule = _load_gn_only_attrs_by_rule(fc.fuchsia_dir)

        # Pass 1: Flag GN-conversion-only keyword arguments on known rules.
        for call in fc.calls:
            loaded = fc.loaded_symbols.get(call.func_name)
            if loaded is None:
                continue
            module_label, exported_name = loaded
            gn_only_attrs = gn_only_attrs_by_rule.get(
                (_resolve_module_label(fc, module_label), exported_name)
            )
            if not gn_only_attrs:
                continue
            for attr_name, kw in call.keywords.items():
                if attr_name not in gn_only_attrs:
                    continue
                fc.report(
                    f"`{attr_name}` on `{exported_name}()` is only used for "
                    "`bazel2gn` GN conversion and is unused in Bazel, but this "
                    "directory has no `bazel2gn`-managed `BUILD.gn`. Remove "
                    "this attribute.",
                    kw,
                    level="warning",
                    url=None,
                )

        # Pass 2: Flag `# @bazel2gn:*` comment directives.
        for ann in find_bazel2gn_comment_annotations(
            fc, _BAZEL2GN_ANNOTATION_REGEX
        ):
            fc.report(
                f"Unused `bazel2gn` annotation `{ann.comment_text}`: this "
                "directory has no `bazel2gn`-managed `BUILD.gn`. Remove this "
                "comment.",
                ann.span_node,
                level="warning",
                url=None,
                targets=ann.targets,
            )
