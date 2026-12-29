# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Parsers for Bazel profiles, Bazel aquery, and Ninja query/explain output."""

import gzip
import json
import pathlib
import re
from collections.abc import Collection, Mapping
from typing import Any

CIPD_MNEMONIC = "CipdPrebuiltFetch"
_CIPD_PROGRESS_PREFIX = "Fetching CIPD prebuilt "
_CRITICAL_PATH_ACTION_RE = re.compile(r"^action '(?P<name>.*)'$")
_MONOLITHIC_PIN_MARKERS = ("jiri_snapshot.xml", "update_history/latest")
_PER_PACKAGE_PIN_SUFFIXES = (".pin", ".cipd_pin")


def _is_monolithic_pin(path: str) -> bool:
    return any(marker in path for marker in _MONOLITHIC_PIN_MARKERS)


def _is_per_package_pin(path: str) -> bool:
    return path.endswith(_PER_PACKAGE_PIN_SUFFIXES)


def _reconstruct_fragment_paths(
    path_fragments: Collection[Mapping[str, Any]],
) -> Mapping[int, str]:
    by_id = {int(frag["id"]): frag for frag in path_fragments}
    resolved: dict[int, str] = {}

    def _resolve(frag_id: int) -> str:
        if frag_id in resolved:
            return resolved[frag_id]
        frag = by_id[frag_id]
        label = str(frag["label"])
        parent_id = frag.get("parentId")
        if parent_id is not None and (parent_int := int(parent_id)) in by_id:
            full_path = f"{_resolve(parent_int)}/{label}"
        else:
            full_path = label
        resolved[frag_id] = full_path
        return full_path

    return {frag_id: _resolve(frag_id) for frag_id in by_id}


def _expand_depsets(
    depsets_by_id: Mapping[int, Mapping[str, Any]],
    root_ids: Collection[int],
) -> frozenset[int]:
    visited: set[int] = set()
    artifacts: set[int] = set()
    stack = [int(ds_id) for ds_id in root_ids]
    while stack:
        ds_id = stack.pop()
        if ds_id in visited or (depset := depsets_by_id.get(ds_id)) is None:
            continue
        visited.add(ds_id)
        artifacts.update(
            int(aid) for aid in depset.get("directArtifactIds", ())
        )
        stack.extend(int(cid) for cid in depset.get("transitiveDepSetIds", ()))
    return frozenset(artifacts)


def classify_pin_strategy(monolithic_count: int, per_package_count: int) -> str:
    """Classifies targets as monolithic, per-package, mixed, or unknown."""
    match (monolithic_count > 0, per_package_count > 0):
        case (False, True):
            return "per_package_pins"
        case (True, False):
            return "monolithic_jiri_snapshot"
        case (True, True):
            return "mixed"
        case _:
            return "unknown"


def parse_bazel_profile(profile_path: pathlib.Path) -> Mapping[str, Any]:
    """Parses a plain or gzipped Bazel JSON profile for CIPD fetch metrics."""
    raw_bytes = profile_path.read_bytes()
    payload = (
        gzip.decompress(raw_bytes)
        if raw_bytes.startswith(b"\x1f\x8b")
        else raw_bytes
    )
    events = json.loads(payload).get("traceEvents", ())

    cipd_actions: list[tuple[str, float]] = []
    cipd_names: set[str] = set()
    for event in events:
        if event.get("ph") != "X" or event.get("cat") != "action processing":
            continue
        mnemonic = (event.get("args") or {}).get("mnemonic", "")
        action_name = str(event.get("name", ""))
        if mnemonic == CIPD_MNEMONIC or action_name.startswith(
            _CIPD_PROGRESS_PREFIX
        ):
            cipd_names.add(action_name)
            cipd_actions.append(
                (action_name, float(event.get("dur", 0)) / 1000.0)
            )

    total_cp_ms = 0.0
    cipd_cp_ms = 0.0
    for event in events:
        if event.get("cat") != "critical path component":
            continue
        dur_ms = float(event.get("dur", 0)) / 1000.0
        total_cp_ms += dur_ms
        raw_name = str(event.get("name", ""))
        if (match := _CRITICAL_PATH_ACTION_RE.match(raw_name)) is not None:
            inner_name = match.group("name")
        else:
            inner_name = raw_name
        if inner_name in cipd_names:
            cipd_cp_ms += dur_ms

    cipd_actions.sort(key=lambda item: item[1], reverse=True)
    return {
        "cipd_actions_executed": len(cipd_actions),
        "cipd_cumulative_wall_ms": round(
            sum(dur for _, dur in cipd_actions), 3
        ),
        "total_critical_path_ms": round(total_cp_ms, 3),
        "cipd_critical_path_ms": round(cipd_cp_ms, 3),
        "reexecuted_cipd_actions": tuple(name for name, _ in cipd_actions),
    }


def parse_aquery_jsonproto(aquery_data: Mapping[str, Any]) -> Mapping[str, Any]:
    """Extracts CIPD action counts and pin inputs from Bazel aquery jsonproto."""
    fragment_paths = _reconstruct_fragment_paths(
        aquery_data.get("pathFragments", ())
    )
    artifact_paths = {
        int(art["id"]): fragment_paths[frag_id]
        for art in aquery_data.get("artifacts", ())
        if (frag_id := int(art["pathFragmentId"])) in fragment_paths
    }
    target_labels = {
        int(target["id"]): str(target["label"])
        for target in aquery_data.get("targets", ())
    }
    depsets_by_id = {
        int(ds["id"]): ds for ds in aquery_data.get("depSetOfFiles", ())
    }

    total_cipd_actions = 0
    monolithic_targets: set[str] = set()
    per_package_pins: dict[str, set[str]] = {}
    for action in aquery_data.get("actions", ()):
        if action.get("mnemonic") != CIPD_MNEMONIC:
            continue
        total_cipd_actions += 1
        target = target_labels.get(int(action.get("targetId", -1)), "unknown")
        input_ids = _expand_depsets(
            depsets_by_id, action.get("inputDepSetIds", ())
        )
        for art_id in input_ids:
            if (input_path := artifact_paths.get(art_id)) is None:
                continue
            if _is_monolithic_pin(input_path):
                monolithic_targets.add(target)
            elif _is_per_package_pin(input_path):
                per_package_pins.setdefault(target, set()).add(input_path)

    return {
        "total_cipd_actions": total_cipd_actions,
        "pin_strategy": classify_pin_strategy(
            len(monolithic_targets), len(per_package_pins)
        ),
        "targets_using_jiri_snapshot": tuple(sorted(monolithic_targets)),
        "targets_using_per_package_pins": tuple(sorted(per_package_pins)),
        "per_package_pins": {
            target: tuple(sorted(pins))
            for target, pins in sorted(per_package_pins.items())
        },
    }


def parse_ninja_query_output(output: str) -> Mapping[str, Mapping[str, Any]]:
    """Parses `ninja -t query` output to list pin inputs per GN target."""
    targets: dict[str, tuple[set[str], set[str]]] = {}
    current_target: str | None = None
    in_inputs = False

    for raw_line in output.splitlines():
        if not (stripped := raw_line.strip()):
            continue
        if not raw_line.startswith(" ") and raw_line.rstrip().endswith(":"):
            current_target = raw_line.rstrip()[:-1]
            targets[current_target] = (set(), set())
            in_inputs = False
            continue
        if current_target is None:
            continue
        if stripped.startswith("input:"):
            in_inputs = True
        elif stripped.startswith(("outputs:", "validations:")):
            in_inputs = False
        elif in_inputs:
            if stripped.startswith("||"):
                continue
            cleaned = stripped.removeprefix("|").strip()
            if cleaned.startswith("phony/"):
                continue
            monolithic, per_package = targets[current_target]
            if _is_monolithic_pin(cleaned):
                monolithic.add(cleaned)
            elif _is_per_package_pin(cleaned):
                per_package.add(cleaned)

    return {
        name: {
            "monolithic_pins": tuple(sorted(monolithic)),
            "per_package_pins": tuple(sorted(per_package)),
        }
        for name, (monolithic, per_package) in targets.items()
    }


def parse_ninja_explain_output(
    output: str, target_outputs: Collection[str]
) -> Mapping[str, Any]:
    """Parses `ninja -n -d explain` output to report dirtied targets."""
    explain_lines = tuple(
        stripped
        for line in output.splitlines()
        if (stripped := line.strip()).startswith("ninja explain:")
    )
    target_set = frozenset(target_outputs)
    dirtied: set[str] = set()
    build_ninja_dirty = False

    for line in explain_lines:
        subject = line.split(" older than ", 1)[0]
        tokens = frozenset(tok.rstrip(":,") for tok in subject.split())
        if "build.ninja" in tokens or "build.ninja.stamp" in tokens:
            build_ninja_dirty = True
        dirtied.update(target_set & tokens)

    return {
        "build_ninja_dirty": build_ninja_dirty,
        "explain_line_count": len(explain_lines),
        "dirtied_gn_targets": tuple(sorted(dirtied)),
    }
