#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Deterministic validator for the starnix-compat-test-parity Lantana workflow."""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path
from typing import Any

MAX_DESCRIPTION_CHARS = 2048
MAX_TITLE_CHARS = 256
MAX_PROMPT_FILE_BYTES = 128 * 1024
MAX_TOTAL_PROMPT_BYTES = 512 * 1024
MAX_COMMIT_SUBJECT_CHARS = 65
MAX_COMMIT_BODY_LINE_CHARS = 72
MAX_COMMIT_SENTENCES = 6

IDENTIFIER_RE = re.compile(r"^[a-z0-9][a-z0-9._-]*$")
ALLOWED_DELIVERABLE_KINDS = frozenset(
    {"change", "doc", "analysis", "decision", "action", "epic", "monitor"}
)
ALLOWED_STAGE_KINDS = frozenset({"agent", "external"})
ALLOWED_TOP_LEVEL_KEYS = frozenset(
    {
        "schema_version",
        "title",
        "description",
        "deliverable_kinds",
        "coordinator_prompt",
        "env_hints",
        "roles",
        "stages",
    }
)
ALLOWED_ROLE_KEYS = frozenset(
    {
        "id",
        "description",
        "prompt",
        "read_only",
        "fresh_context",
        "env_profile",
        "skill_dirs",
    }
)
ALLOWED_STAGE_KEYS = frozenset(
    {"id", "description", "kind", "roles", "remediation_stage"}
)

# Public-Fuchsia leak hygiene patterns (generic structural checks only).
SHORTLINK_URL_RE = re.compile(
    r"(?<![A-Za-z0-9_./-])https?://(?!localhost\b)[a-z]{2,8}/\S+"
)
APPROVED_INTENT_LINE_RE = re.compile(
    r"^Intent:\s+http://[a-z]{2}/lantana/[A-Za-z0-9._-]+$"
)
CORP_HOST_RE = re.compile(
    r"\b(?:[a-z0-9-]+\.)*corp\.[a-z]{2,}\b|\b[a-z0-9.-]+\.goog\b",
    re.IGNORECASE,
)
VENDOR_SUBPATH_RE = re.compile(
    r"(?<![A-Za-z0-9_./-])vendor/[a-z0-9_-]+/[A-Za-z0-9_./-]+"
)
WORKSTATION_HOME_RE = re.compile(
    r"/(?:usr/local/[^/\s]+/home|Users)/[A-Za-z0-9._-]+/"
)
INTERNAL_ISSUE_URI_RE = re.compile(r"\b[a-z][a-z0-9_-]*:b/\d+\b")

# Rust lint patterns for //src/starnix/.
BITFLAGS_RAW_CMP_RE = re.compile(
    r"&\s*[A-Z][A-Z0-9_]*(?:\s*::\s*[A-Z][A-Z0-9_]*)?\s*[!=]=\s*(?:0|[A-Z][A-Z0-9_]*)"
)
WEAK_UPGRADE_UNWRAP_RE = re.compile(r"\.upgrade\(\)\s*\.\s*(?:unwrap|expect)\(")
PANIC_MACRO_RE = re.compile(r"\bpanic!\s*\(")
ARC_ATOMIC_RE = re.compile(r"\bArc<\s*Atomic[A-Za-z0-9_]+")
BARE_WAITER_WAIT_RE = re.compile(r"\bwaiter\.wait\s*\(")
INLINE_CRATE_PATH_RE = re.compile(
    r"\bcrate::[a-z_][a-z0-9_]*::[A-Za-z_][A-Za-z0-9_]*"
)
REDUNDANT_ASCII_DIGIT_ALL_RE = re.compile(r"\.all\([^)]*is_ascii_digit")

# C++ syscall test patterns for //src/starnix/.
PROC_SELF_EXE_RE = re.compile(r'"/proc/self/exe"')
EXEC_CALL_RE = re.compile(r"\bexec(?:v|ve|vp|vpe|l|le|lp)\s*\(")
SLEEP_CALL_RE = re.compile(
    r"\b(?:sleep|usleep|nanosleep|sleep_for|sleep_until)\s*\("
)
PTHREAD_KILL_RE = re.compile(r"\bpthread_kill\s*\(")
LOOP_HEADER_RE = re.compile(r"\b(?:while|for)\s*\(")
TEST_MACRO_RE = re.compile(r"^\s*TEST(?:_[FP])?\s*\(")

# Commit message patterns.
COMMIT_SUBJECT_RE = re.compile(r"^\[starnix\]\[[a-z0-9_.-]+\]\s+\S")
FOOTER_LINE_RE = re.compile(r"^[A-Za-z][A-Za-z0-9-]*:\s*.+$")
BUG_FOOTER_RE = re.compile(r"^(?:Bug:\s*(?:\d+|None)|Fixed:\s*\d+)$")
FIXED_NONE_RE = re.compile(r"^Fixed:\s*None\b", re.IGNORECASE)
TEST_FOOTER_RE = re.compile(r"^Test:\s*\S+")

# Unified diff hunk header.
HUNK_HEADER_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

EXPECTATION_GLOBS = (
    "src/starnix/tests/kselftest/expectations/*.json5",
    "src/starnix/tests/ltp/expectations/*.json5",
    "src/starnix/tests/gvisor/expectations/*.json5",
    "src/starnix/tests/syscalls/cpp/expectations/*.json5",
)


@dataclasses.dataclass(frozen=True)
class Finding:
    """Single validation finding emitted by check_parity."""

    severity: str
    rule: str
    path: str
    line: int | None
    message: str

    def format_text(self) -> str:
        loc = f"{self.path}:{self.line}" if self.line is not None else self.path
        return f"[{self.severity.upper()}] {self.rule} ({loc}): {self.message}"


def _is_single_line(value: str) -> bool:
    return "\n" not in value and "\r" not in value


def _resolve_contained_path(
    base_dir: Path, rel_str: str
) -> tuple[Path | None, str | None]:
    """Resolves a relative path and ensures it stays strictly inside base_dir."""
    if not rel_str or os.path.isabs(rel_str):
        return None, f"path must be relative and non-empty: {rel_str!r}"
    norm_parts = Path(rel_str).parts
    if ".." in norm_parts:
        return None, f"path must not traverse parent directories: {rel_str!r}"
    candidate = base_dir / rel_str
    if candidate.is_symlink():
        return None, f"symlinks are forbidden in workflow bundles: {rel_str!r}"
    try:
        resolved_base = base_dir.resolve(strict=True)
        resolved_candidate = candidate.resolve(strict=True)
    except OSError:
        return None, f"referenced path does not exist: {rel_str!r}"
    if not resolved_candidate.is_relative_to(resolved_base):
        return (
            None,
            f"path escapes workflow directory boundary: {rel_str!r}",
        )
    return candidate, None


def scan_leak_hygiene(
    text: str, rel_path: str, *, allow_intent_line: bool = False
) -> list[Finding]:
    """Checks text for non-public links, hosts, or internal repository paths."""
    findings: list[Finding] = []
    for lineno, line in enumerate(text.splitlines(), start=1):
        stripped = line.strip()
        if allow_intent_line and APPROVED_INTENT_LINE_RE.match(stripped):
            continue
        if SHORTLINK_URL_RE.search(line):
            findings.append(
                Finding(
                    severity="error",
                    rule="confidentiality.shortlink",
                    path=rel_path,
                    line=lineno,
                    message="Unapproved shortlink URL in public Fuchsia content.",
                )
            )
        if CORP_HOST_RE.search(line):
            findings.append(
                Finding(
                    severity="error",
                    rule="confidentiality.internal_host",
                    path=rel_path,
                    line=lineno,
                    message="Internal corporate hostname in public Fuchsia content.",
                )
            )
        if VENDOR_SUBPATH_RE.search(line):
            findings.append(
                Finding(
                    severity="error",
                    rule="confidentiality.vendor_subpath",
                    path=rel_path,
                    line=lineno,
                    message="Internal vendor subpath in public Fuchsia content.",
                )
            )
        if WORKSTATION_HOME_RE.search(line):
            findings.append(
                Finding(
                    severity="error",
                    rule="confidentiality.workstation_path",
                    path=rel_path,
                    line=lineno,
                    message="Local workstation path in public Fuchsia content.",
                )
            )
        if INTERNAL_ISSUE_URI_RE.search(line):
            findings.append(
                Finding(
                    severity="error",
                    rule="confidentiality.issue_uri",
                    path=rel_path,
                    line=lineno,
                    message="Use public https://fxbug.dev/<id> or Bug:/Fixed: footers.",
                )
            )
    return findings


def validate_workflow_dir(workflow_dir: Path) -> list[Finding]:
    """Validates a schema_version: 1 Lantana workflow directory."""
    findings: list[Finding] = []
    dir_str = str(workflow_dir)
    if not workflow_dir.is_dir():
        return [
            Finding(
                severity="error",
                rule="workflow.missing_dir",
                path=dir_str,
                line=None,
                message="Workflow directory does not exist.",
            )
        ]

    # Reject symlinks anywhere inside the workflow bundle.
    for root, dirs, files in os.walk(workflow_dir, followlinks=False):
        root_path = Path(root)
        for entry in (*dirs, *files):
            entry_path = root_path / entry
            if entry_path.is_symlink():
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.symlink",
                        path=str(entry_path),
                        line=None,
                        message="Symlinks are forbidden inside a Lantana workflow directory.",
                    )
                )

    manifest_path = workflow_dir / "workflow.json"
    if not manifest_path.is_file() or manifest_path.is_symlink():
        findings.append(
            Finding(
                severity="error",
                rule="workflow.missing_manifest",
                path=str(manifest_path),
                line=None,
                message="Missing regular workflow.json manifest.",
            )
        )
        return findings

    try:
        raw_manifest = manifest_path.read_text(encoding="utf-8")
        manifest: Any = json.loads(raw_manifest)
    except (OSError, json.JSONDecodeError) as exc:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.invalid_json",
                path=str(manifest_path),
                line=1,
                message=f"Failed to parse workflow.json: {exc}",
            )
        )
        return findings

    if not isinstance(manifest, dict):
        findings.append(
            Finding(
                severity="error",
                rule="workflow.schema",
                path=str(manifest_path),
                line=1,
                message="workflow.json root must be a JSON object.",
            )
        )
        return findings

    unknown_keys = sorted(set(manifest.keys()) - ALLOWED_TOP_LEVEL_KEYS)
    if unknown_keys:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.unknown_field",
                path=str(manifest_path),
                line=1,
                message=f"Unknown top-level field(s): {', '.join(unknown_keys)}",
            )
        )

    schema_ver = manifest.get("schema_version")
    if isinstance(schema_ver, bool) or schema_ver != 1:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.schema_version",
                path=str(manifest_path),
                line=1,
                message="schema_version must be integer 1.",
            )
        )

    title = manifest.get("title")
    if (
        not isinstance(title, str)
        or not title.strip()
        or not _is_single_line(title)
        or len(title) > MAX_TITLE_CHARS
    ):
        findings.append(
            Finding(
                severity="error",
                rule="workflow.title",
                path=str(manifest_path),
                line=1,
                message="title must be a non-empty single-line string (<= 256 chars).",
            )
        )

    description = manifest.get("description")
    if (
        not isinstance(description, str)
        or not description.strip()
        or len(description) > MAX_DESCRIPTION_CHARS
    ):
        findings.append(
            Finding(
                severity="error",
                rule="workflow.description",
                path=str(manifest_path),
                line=1,
                message="description must be a non-empty string (<= 2048 chars).",
            )
        )

    kinds = manifest.get("deliverable_kinds")
    if (
        not isinstance(kinds, list)
        or not kinds
        or not all(
            isinstance(k, str) and k in ALLOWED_DELIVERABLE_KINDS for k in kinds
        )
    ):
        findings.append(
            Finding(
                severity="error",
                rule="workflow.deliverable_kinds",
                path=str(manifest_path),
                line=1,
                message="deliverable_kinds must be a non-empty list of valid kinds.",
            )
        )

    prompt_files: dict[Path, int] = {}

    def _check_prompt_file(rel_str: Any, field_name: str) -> None:
        if not isinstance(rel_str, str) or not rel_str.endswith(".md"):
            findings.append(
                Finding(
                    severity="error",
                    rule="workflow.prompt_path",
                    path=str(manifest_path),
                    line=1,
                    message=f"{field_name} must reference a relative .md file.",
                )
            )
            return
        resolved, err = _resolve_contained_path(workflow_dir, rel_str)
        if err is not None or resolved is None:
            findings.append(
                Finding(
                    severity="error",
                    rule="workflow.prompt_path",
                    path=str(manifest_path),
                    line=1,
                    message=f"{field_name}: {err}",
                )
            )
            return
        if not resolved.is_file():
            findings.append(
                Finding(
                    severity="error",
                    rule="workflow.prompt_path",
                    path=str(resolved),
                    line=None,
                    message=f"{field_name} must be a regular file.",
                )
            )
            return
        size = resolved.stat().st_size
        if size > MAX_PROMPT_FILE_BYTES:
            findings.append(
                Finding(
                    severity="error",
                    rule="workflow.prompt_size",
                    path=str(resolved),
                    line=None,
                    message=(
                        f"{field_name} is {size} bytes, exceeding "
                        f"{MAX_PROMPT_FILE_BYTES} bytes."
                    ),
                )
            )
        prompt_files[resolved.resolve()] = size

    coord_prompt = manifest.get("coordinator_prompt")
    if coord_prompt is not None:
        _check_prompt_file(coord_prompt, "coordinator_prompt")

    roles = manifest.get("roles")
    role_ids: set[str] = set()
    if not isinstance(roles, list) or not roles:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.roles",
                path=str(manifest_path),
                line=1,
                message="roles must be a non-empty array.",
            )
        )
    else:
        for idx, role in enumerate(roles):
            if not isinstance(role, dict):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.roles",
                        path=str(manifest_path),
                        line=1,
                        message=f"roles[{idx}] must be an object.",
                    )
                )
                continue
            extra_role_keys = sorted(set(role.keys()) - ALLOWED_ROLE_KEYS)
            if extra_role_keys:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.unknown_field",
                        path=str(manifest_path),
                        line=1,
                        message=(
                            f"Unknown field(s) in roles[{idx}]: "
                            f"{', '.join(extra_role_keys)}"
                        ),
                    )
                )
            rid = role.get("id")
            if not isinstance(rid, str) or not IDENTIFIER_RE.match(rid):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.role_id",
                        path=str(manifest_path),
                        line=1,
                        message=f"roles[{idx}].id is invalid: {rid!r}",
                    )
                )
            elif rid in role_ids:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.role_id",
                        path=str(manifest_path),
                        line=1,
                        message=f"Duplicate role id: {rid!r}",
                    )
                )
            else:
                role_ids.add(rid)

            rdesc = role.get("description")
            if (
                not isinstance(rdesc, str)
                or not rdesc.strip()
                or not _is_single_line(rdesc)
            ):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.role_description",
                        path=str(manifest_path),
                        line=1,
                        message=f"roles[{idx}].description must be a non-empty single-line string.",
                    )
                )
            _check_prompt_file(role.get("prompt"), f"roles[{idx}].prompt")
            for bool_key in ("read_only", "fresh_context"):
                if bool_key in role and not isinstance(role[bool_key], bool):
                    findings.append(
                        Finding(
                            severity="error",
                            rule="workflow.role_type",
                            path=str(manifest_path),
                            line=1,
                            message=f"roles[{idx}].{bool_key} must be a boolean.",
                        )
                    )
            if "env_profile" in role:
                ep = role["env_profile"]
                if (
                    not isinstance(ep, str)
                    or not ep.strip()
                    or not _is_single_line(ep)
                ):
                    findings.append(
                        Finding(
                            severity="error",
                            rule="workflow.env_profile",
                            path=str(manifest_path),
                            line=1,
                            message=f"roles[{idx}].env_profile must be a single-line string.",
                        )
                    )
            if "skill_dirs" in role:
                sdirs = role["skill_dirs"]
                if not isinstance(sdirs, list):
                    findings.append(
                        Finding(
                            severity="error",
                            rule="workflow.skill_dirs",
                            path=str(manifest_path),
                            line=1,
                            message=f"roles[{idx}].skill_dirs must be an array.",
                        )
                    )
                else:
                    for sdir in sdirs:
                        if not isinstance(sdir, str):
                            findings.append(
                                Finding(
                                    severity="error",
                                    rule="workflow.skill_dirs",
                                    path=str(manifest_path),
                                    line=1,
                                    message=f"roles[{idx}].skill_dirs entry must be a string.",
                                )
                            )
                            continue
                        resolved_dir, err = _resolve_contained_path(
                            workflow_dir, sdir
                        )
                        if err is not None or resolved_dir is None:
                            findings.append(
                                Finding(
                                    severity="error",
                                    rule="workflow.skill_dirs",
                                    path=str(manifest_path),
                                    line=1,
                                    message=f"roles[{idx}].skill_dirs: {err}",
                                )
                            )
                            continue
                        if not resolved_dir.is_dir():
                            findings.append(
                                Finding(
                                    severity="error",
                                    rule="workflow.skill_dirs",
                                    path=str(resolved_dir),
                                    line=None,
                                    message="skill_dirs entry must be a directory.",
                                )
                            )
                            continue
                        skill_md_rel = f"{sdir.rstrip('/')}/SKILL.md"
                        _check_prompt_file(
                            skill_md_rel, f"roles[{idx}].skill_dirs[{sdir}]"
                        )

    stages = manifest.get("stages")
    stage_ids: set[str] = set()
    remediation_refs: list[tuple[int, str]] = []
    if not isinstance(stages, list) or not stages:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.stages",
                path=str(manifest_path),
                line=1,
                message="stages must be a non-empty array.",
            )
        )
    else:
        for idx, stage in enumerate(stages):
            if not isinstance(stage, dict):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stages",
                        path=str(manifest_path),
                        line=1,
                        message=f"stages[{idx}] must be an object.",
                    )
                )
                continue
            extra_stage_keys = sorted(set(stage.keys()) - ALLOWED_STAGE_KEYS)
            if extra_stage_keys:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.unknown_field",
                        path=str(manifest_path),
                        line=1,
                        message=(
                            f"Unknown field(s) in stages[{idx}]: "
                            f"{', '.join(extra_stage_keys)}"
                        ),
                    )
                )
            sid = stage.get("id")
            if not isinstance(sid, str) or not IDENTIFIER_RE.match(sid):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stage_id",
                        path=str(manifest_path),
                        line=1,
                        message=f"stages[{idx}].id is invalid: {sid!r}",
                    )
                )
            elif sid in stage_ids:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stage_id",
                        path=str(manifest_path),
                        line=1,
                        message=f"Duplicate stage id: {sid!r}",
                    )
                )
            else:
                stage_ids.add(sid)

            sdesc = stage.get("description")
            if (
                not isinstance(sdesc, str)
                or not sdesc.strip()
                or not _is_single_line(sdesc)
            ):
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stage_description",
                        path=str(manifest_path),
                        line=1,
                        message=f"stages[{idx}].description must be a non-empty single-line string.",
                    )
                )

            kind = stage.get("kind")
            if kind not in ALLOWED_STAGE_KINDS:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stage_kind",
                        path=str(manifest_path),
                        line=1,
                        message=f"stages[{idx}].kind must be 'agent' or 'external'.",
                    )
                )
            sroles = stage.get("roles")
            if kind == "agent":
                if not isinstance(sroles, list) or not sroles:
                    findings.append(
                        Finding(
                            severity="error",
                            rule="workflow.stage_roles",
                            path=str(manifest_path),
                            line=1,
                            message=f"Agent stage stages[{idx}] must declare non-empty roles.",
                        )
                    )
                else:
                    for sr in sroles:
                        if sr not in role_ids:
                            findings.append(
                                Finding(
                                    severity="error",
                                    rule="workflow.stage_roles",
                                    path=str(manifest_path),
                                    line=1,
                                    message=f"stages[{idx}] references unknown role {sr!r}.",
                                )
                            )
            elif kind == "external" and sroles:
                findings.append(
                    Finding(
                        severity="error",
                        rule="workflow.stage_roles",
                        path=str(manifest_path),
                        line=1,
                        message=f"External stage stages[{idx}] must not declare roles.",
                    )
                )

            if "remediation_stage" in stage:
                rem = stage["remediation_stage"]
                if not isinstance(rem, str):
                    findings.append(
                        Finding(
                            severity="error",
                            rule="workflow.remediation_stage",
                            path=str(manifest_path),
                            line=1,
                            message=f"stages[{idx}].remediation_stage must be a string.",
                        )
                    )
                else:
                    remediation_refs.append((idx, rem))

    for idx, rem in remediation_refs:
        if rem not in stage_ids:
            findings.append(
                Finding(
                    severity="error",
                    rule="workflow.remediation_stage",
                    path=str(manifest_path),
                    line=1,
                    message=f"stages[{idx}].remediation_stage references unknown stage {rem!r}.",
                )
            )

    total_prompt_bytes = sum(prompt_files.values())
    if total_prompt_bytes > MAX_TOTAL_PROMPT_BYTES:
        findings.append(
            Finding(
                severity="error",
                rule="workflow.total_prompt_size",
                path=str(workflow_dir),
                line=None,
                message=(
                    f"Total prompt size is {total_prompt_bytes} bytes, exceeding "
                    f"{MAX_TOTAL_PROMPT_BYTES} bytes."
                ),
            )
        )

    # Run confidentiality leak checks across all text files in the workflow dir.
    for root, _, files in os.walk(workflow_dir, followlinks=False):
        root_path = Path(root)
        for fname in sorted(files):
            fpath = root_path / fname
            if fpath.is_symlink() or fpath.suffix not in {
                ".json",
                ".md",
                ".py",
            }:
                continue
            try:
                content = fpath.read_text(encoding="utf-8")
            except OSError:
                continue
            findings.extend(scan_leak_hygiene(content, str(fpath)))

    return findings


def _find_cfg_test_line(lines: Sequence[str]) -> int | None:
    """Returns 1-based line number of the first #[cfg(test)] block, if any."""
    for idx, line in enumerate(lines, start=1):
        if re.match(r"^\s*#\[cfg\(test\)\]", line):
            return idx
    return None


def scan_rust_lines(
    lines: Sequence[str], added_lines: set[int], rel_path: str
) -> list[Finding]:
    """Scans added Rust lines under //src/starnix/ for Starnix test-parity pitfalls."""
    findings: list[Finding] = []
    is_test_file = (
        "/tests/" in f"/{rel_path}"
        or rel_path.endswith("_test.rs")
        or rel_path.endswith("_tests.rs")
    )
    cfg_test_line = _find_cfg_test_line(lines)

    for lineno in sorted(added_lines):
        if lineno < 1 or lineno > len(lines):
            continue
        raw = lines[lineno - 1]
        stripped = raw.strip()
        if not stripped or stripped.startswith("//"):
            continue
        code_part = stripped.split("//", 1)[0]

        if BITFLAGS_RAW_CMP_RE.search(code_part):
            findings.append(
                Finding(
                    severity="error",
                    rule="rust.bitflags_compare",
                    path=rel_path,
                    line=lineno,
                    message="Use bitflags .contains() or .intersects() instead of raw '& FLAG ==/!='.",
                )
            )
        if WEAK_UPGRADE_UNWRAP_RE.search(code_part):
            findings.append(
                Finding(
                    severity="error",
                    rule="rust.weak_upgrade_unwrap",
                    path=rel_path,
                    line=lineno,
                    message="Never call .unwrap() or .expect() on Weak::upgrade(); handle None.",
                )
            )
        in_test_section = is_test_file or (
            cfg_test_line is not None and lineno >= cfg_test_line
        )
        if not in_test_section and PANIC_MACRO_RE.search(code_part):
            findings.append(
                Finding(
                    severity="error",
                    rule="rust.kernel_panic",
                    path=rel_path,
                    line=lineno,
                    message="Avoid panic!() in non-test Starnix kernel code.",
                )
            )
        if ARC_ATOMIC_RE.search(code_part):
            findings.append(
                Finding(
                    severity="warning",
                    rule="rust.arc_atomic",
                    path=rel_path,
                    line=lineno,
                    message="Avoid Arc<Atomic*>; prefer state lock with bool, generation counter, or RAII guard.",
                )
            )
        if BARE_WAITER_WAIT_RE.search(code_part):
            window = "\n".join(lines[lineno - 1 : min(len(lines), lineno + 3)])
            if "map_eintr" not in window:
                findings.append(
                    Finding(
                        severity="warning",
                        rule="rust.bare_waiter_wait",
                        path=rel_path,
                        line=lineno,
                        message="Map interruptible waiter.wait(...) via .map_eintr(|| errno!(ERESTARTSYS))?.",
                    )
                )
        if not stripped.startswith(
            ("use ", "pub use ", "pub(", "#[")
        ) and INLINE_CRATE_PATH_RE.search(code_part):
            findings.append(
                Finding(
                    severity="warning",
                    rule="rust.inline_crate_path",
                    path=rel_path,
                    line=lineno,
                    message="Prefer top-level `use` imports over inline `crate::...::...` paths.",
                )
            )
        if REDUNDANT_ASCII_DIGIT_ALL_RE.search(code_part):
            findings.append(
                Finding(
                    severity="warning",
                    rule="rust.redundant_ascii_digit_all",
                    path=rel_path,
                    line=lineno,
                    message="Avoid redundant .all(...is_ascii_digit()); follow proc_dointvec_minmax parsing.",
                )
            )
    return findings


def scan_cpp_lines(
    lines: Sequence[str], added_lines: set[int], rel_path: str
) -> list[Finding]:
    """Scans added C++ lines under //src/starnix/ for syscall test pitfalls."""
    findings: list[Finding] = []
    total = len(lines)

    for lineno in sorted(added_lines):
        if lineno < 1 or lineno > total:
            continue
        raw = lines[lineno - 1]
        stripped = raw.strip()
        if not stripped or stripped.startswith("//"):
            continue
        code_part = stripped.split("//", 1)[0]

        if PROC_SELF_EXE_RE.search(code_part):
            lo = max(0, lineno - 15)
            hi = min(total, lineno + 20)
            window = "\n".join(lines[lo:hi])
            if EXEC_CALL_RE.search(window) and "gtest_filter" not in window:
                findings.append(
                    Finding(
                        severity="error",
                        rule="cpp.proc_self_exe_no_filter",
                        path=rel_path,
                        line=lineno,
                        message='exec("/proc/self/exe") must pass --gtest_filter and an _exit fallback.',
                    )
                )

        if PTHREAD_KILL_RE.search(code_part):
            pre_sleep = "\n".join(lines[max(0, lineno - 9) : lineno - 1])
            pre_loop = "\n".join(lines[max(0, lineno - 13) : lineno])
            if SLEEP_CALL_RE.search(pre_sleep) and not LOOP_HEADER_RE.search(
                pre_loop
            ):
                findings.append(
                    Finding(
                        severity="error",
                        rule="cpp.single_shot_pthread_kill",
                        path=rel_path,
                        line=lineno,
                        message="Avoid single-shot sleep + pthread_kill; use a synchronized retry loop.",
                    )
                )

        if TEST_MACRO_RE.match(raw):
            # Estimate test body length by matching braces from this line.
            brace_depth = 0
            started = False
            end_idx = lineno - 1
            for idx in range(lineno - 1, min(total, lineno + 250)):
                text = lines[idx]
                if "{" in text:
                    brace_depth += text.count("{")
                    started = True
                if "}" in text:
                    brace_depth -= text.count("}")
                end_idx = idx
                if started and brace_depth <= 0:
                    break
            body_len = end_idx - (lineno - 1) + 1
            body_text = "\n".join(lines[lineno - 1 : end_idx + 1])
            is_multi_part = (
                body_len > 25
                or body_text.count("SCOPED_TRACE") >= 2
                or body_text.count("ForkHelper") >= 2
            )
            if is_multi_part:
                prev_non_empty = ""
                for idx in range(lineno - 2, max(-1, lineno - 6), -1):
                    candidate = lines[idx].strip()
                    if candidate:
                        prev_non_empty = candidate
                        break
                if not prev_non_empty.startswith(("//", "/*", "*", "*/")):
                    findings.append(
                        Finding(
                            severity="warning",
                            rule="cpp.test_missing_header_comment",
                            path=rel_path,
                            line=lineno,
                            message="Multi-part TEST* block should have a concise header comment stating its invariant.",
                        )
                    )
    return findings


def check_expectations(repo_root: Path, test_name: str) -> list[Finding]:
    """Ensures test_name is not still listed under expect_failure or skip."""
    findings: list[Finding] = []
    escaped = re.escape(test_name)
    quoted_re = re.compile(rf'["\'][^"\']*{escaped}[^"\']*["\']')
    expect_type_re = re.compile(r'\btype\s*:\s*["\'](\w+)["\']')

    for pattern in EXPECTATION_GLOBS:
        for exp_path in sorted(repo_root.glob(pattern)):
            try:
                content = exp_path.read_text(encoding="utf-8")
            except OSError:
                continue
            current_type = ""
            rel = str(exp_path.relative_to(repo_root))
            for lineno, line in enumerate(content.splitlines(), start=1):
                m_type = expect_type_re.search(line)
                if m_type:
                    current_type = m_type.group(1)
                stripped = line.split("//", 1)[0]
                if current_type in {
                    "expect_failure",
                    "skip",
                } and quoted_re.search(stripped):
                    findings.append(
                        Finding(
                            severity="error",
                            rule="expectations.target_still_present",
                            path=rel,
                            line=lineno,
                            message=(
                                f"Target test {test_name!r} is still present under "
                                f"{current_type!r}; remove it before running fx test."
                            ),
                        )
                    )
    return findings


def check_commit_message(msg_path: Path) -> list[Finding]:
    """Validates commit message subject, body conciseness, footers, and leak hygiene."""
    findings: list[Finding] = []
    path_str = str(msg_path)
    try:
        raw = msg_path.read_text(encoding="utf-8")
    except OSError as exc:
        return [
            Finding(
                severity="error",
                rule="commit_msg.read",
                path=path_str,
                line=None,
                message=f"Could not read commit message file: {exc}",
            )
        ]

    active_lines = [
        line for line in raw.splitlines() if not line.startswith("#")
    ]
    while active_lines and not active_lines[-1].strip():
        active_lines.pop()

    if not active_lines:
        return [
            Finding(
                severity="error",
                rule="commit_msg.empty",
                path=path_str,
                line=1,
                message="Commit message is empty.",
            )
        ]

    subject = active_lines[0]
    if len(subject) > MAX_COMMIT_SUBJECT_CHARS:
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.subject_length",
                path=path_str,
                line=1,
                message=(
                    f"Subject is {len(subject)} chars, exceeding "
                    f"{MAX_COMMIT_SUBJECT_CHARS} chars."
                ),
            )
        )
    if subject.endswith("."):
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.subject_period",
                path=path_str,
                line=1,
                message="Subject line must not end with a period.",
            )
        )
    if not COMMIT_SUBJECT_RE.match(subject):
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.subject_prefix",
                path=path_str,
                line=1,
                message="Subject must begin with `[starnix][<area>] <imperative summary>`.",
            )
        )

    if len(active_lines) > 1 and active_lines[1].strip():
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.blank_line",
                path=path_str,
                line=2,
                message="Second line of commit message must be blank.",
            )
        )

    body_lines = active_lines[2:] if len(active_lines) > 2 else []
    prose_lines: list[str] = []
    has_bug = False
    has_test = False

    for offset, line in enumerate(body_lines, start=3):
        stripped = line.strip()
        if FIXED_NONE_RE.match(stripped):
            findings.append(
                Finding(
                    severity="error",
                    rule="commit_msg.fixed_none",
                    path=path_str,
                    line=offset,
                    message="Never use `Fixed: None`; use `Bug: None` or a numeric bug ID.",
                )
            )
        if BUG_FOOTER_RE.match(stripped):
            has_bug = True
            continue
        if TEST_FOOTER_RE.match(stripped):
            has_test = True
            continue
        if FOOTER_LINE_RE.match(stripped) or APPROVED_INTENT_LINE_RE.match(
            stripped
        ):
            continue
        if (
            len(line) > MAX_COMMIT_BODY_LINE_CHARS
            and "http://" not in line
            and "https://" not in line
        ):
            findings.append(
                Finding(
                    severity="warning",
                    rule="commit_msg.line_wrap",
                    path=path_str,
                    line=offset,
                    message=(
                        f"Body line is {len(line)} chars, exceeding "
                        f"{MAX_COMMIT_BODY_LINE_CHARS} chars."
                    ),
                )
            )
        prose_lines.append(stripped)

    prose_text = " ".join(part for part in prose_lines if part)
    if prose_text:
        sentences = [
            s.strip()
            for s in re.split(r"(?<=[.!?])\s+", prose_text)
            if s.strip()
        ]
        if len(sentences) > MAX_COMMIT_SENTENCES:
            findings.append(
                Finding(
                    severity="warning",
                    rule="commit_msg.summary_length",
                    path=path_str,
                    line=3,
                    message=(
                        f"Summary body has {len(sentences)} sentences; keep it "
                        f"concise (<= {MAX_COMMIT_SENTENCES} sentences)."
                    ),
                )
            )

    if not has_bug:
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.missing_bug",
                path=path_str,
                line=len(active_lines),
                message="Commit message must include a `Bug: <digits|None>` or `Fixed: <digits>` footer.",
            )
        )
    if not has_test:
        findings.append(
            Finding(
                severity="error",
                rule="commit_msg.missing_test",
                path=path_str,
                line=len(active_lines),
                message="Commit message must include a `Test:` footer.",
            )
        )

    findings.extend(scan_leak_hygiene(raw, path_str, allow_intent_line=True))
    return findings


def _run_git(repo_root: Path, args: Sequence[str]) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return ""
    return proc.stdout


def _parse_diff_added_lines(diff_text: str) -> dict[str, set[int]]:
    """Extracts added line numbers per file from a unified=0 git diff."""
    added_by_file: dict[str, set[int]] = {}
    current_file: str | None = None
    current_line = 0

    for line in diff_text.splitlines():
        if line.startswith("+++ b/"):
            current_file = line[6:]
            added_by_file.setdefault(current_file, set())
            continue
        if line.startswith("+++ "):
            current_file = None
            continue
        m_hunk = HUNK_HEADER_RE.match(line)
        if m_hunk and current_file is not None:
            current_line = int(m_hunk.group(1))
            continue
        if current_file is None:
            continue
        if line.startswith("+") and not line.startswith("+++"):
            added_by_file[current_file].add(current_line)
            current_line += 1
    return added_by_file


def scan_starnix_changes(
    repo_root: Path, base_ref: str | None
) -> list[Finding]:
    """Scans modified and untracked files under //src/starnix/."""
    findings: list[Finding] = []
    diff_args = ["diff", "--unified=0"]
    if base_ref:
        diff_args.append(base_ref)
    else:
        diff_args.append("HEAD")
    diff_args.extend(["--", "src/starnix/"])

    added_by_file = _parse_diff_added_lines(_run_git(repo_root, diff_args))

    untracked_out = _run_git(
        repo_root,
        ["ls-files", "--others", "--exclude-standard", "--", "src/starnix/"],
    )
    for rel_path in untracked_out.splitlines():
        rel_path = rel_path.strip()
        if not rel_path:
            continue
        full_path = repo_root / rel_path
        if not full_path.is_file():
            continue
        line_count = len(
            full_path.read_text(encoding="utf-8", errors="replace").splitlines()
        )
        added_by_file.setdefault(rel_path, set()).update(
            range(1, line_count + 1)
        )

    for rel_path, added_lines in sorted(added_by_file.items()):
        if not added_lines:
            continue
        full_path = repo_root / rel_path
        if not full_path.is_file():
            continue
        content = full_path.read_text(encoding="utf-8", errors="replace")
        lines = content.splitlines()
        suffix = full_path.suffix

        if suffix == ".rs":
            findings.extend(scan_rust_lines(lines, added_lines, rel_path))
        elif suffix in {".cc", ".h", ".cpp", ".hh"}:
            findings.extend(scan_cpp_lines(lines, added_lines, rel_path))

        # Check added lines for confidentiality leaks.
        for lineno in sorted(added_lines):
            if 1 <= lineno <= len(lines):
                line_findings = scan_leak_hygiene(lines[lineno - 1], rel_path)
                for item in line_findings:
                    findings.append(
                        Finding(
                            severity=item.severity,
                            rule=item.rule,
                            path=item.path,
                            line=lineno,
                            message=item.message,
                        )
                    )
    return findings


def _detect_repo_root(explicit_root: str | None) -> Path:
    if explicit_root:
        return Path(explicit_root).resolve()
    proc = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        return Path(proc.stdout.strip()).resolve()
    return Path.cwd().resolve()


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate starnix-compat-test-parity workflow, diff, expectations, and commit message."
    )
    parser.add_argument(
        "--validate-workflow",
        type=Path,
        help="Validate a schema_version: 1 Lantana workflow directory.",
    )
    parser.add_argument(
        "--repo-root",
        type=str,
        default=None,
        help="Fuchsia repository root (defaults to git toplevel).",
    )
    parser.add_argument(
        "--base-ref",
        type=str,
        default=None,
        help="Optional git diff base ref (defaults to HEAD vs working tree).",
    )
    parser.add_argument(
        "--test-name",
        type=str,
        default=None,
        help="Verify target test name was removed from expect_failure/skip.",
    )
    parser.add_argument(
        "--commit-msg-file",
        type=Path,
        default=None,
        help="Validate commit message file format and confidentiality.",
    )
    parser.add_argument(
        "--skip-diff",
        action="store_true",
        help="Skip scanning git diff / untracked files under src/starnix/.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit findings as JSON.",
    )
    args = parser.parse_args(argv)

    repo_root = _detect_repo_root(args.repo_root)
    findings: list[Finding] = []

    if args.validate_workflow is not None:
        wf_path = args.validate_workflow
        if not wf_path.is_absolute():
            wf_path = (Path.cwd() / wf_path).resolve()
        findings.extend(validate_workflow_dir(wf_path))

    if not args.skip_diff:
        findings.extend(scan_starnix_changes(repo_root, args.base_ref))

    if args.test_name:
        findings.extend(check_expectations(repo_root, args.test_name))

    if args.commit_msg_file is not None:
        findings.extend(check_commit_message(args.commit_msg_file))

    errors = [f for f in findings if f.severity == "error"]
    warnings = [f for f in findings if f.severity != "error"]

    if args.json:
        payload = {
            "ok": not errors,
            "error_count": len(errors),
            "warning_count": len(warnings),
            "findings": [dataclasses.asdict(f) for f in findings],
        }
        print(json.dumps(payload, indent=2))
    else:
        for f in findings:
            print(f.format_text())
        if not findings:
            print("check_parity: PASS (0 errors, 0 warnings)")
        else:
            print(
                f"check_parity: {len(errors)} error(s), {len(warnings)} warning(s)"
            )

    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
