#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Resolves a Fuchsia driver, platform component, or Starnix module target."""

import dataclasses
import pathlib
import re
import subprocess
import sys
from collections.abc import Sequence

_PUBLIC_SEARCH_ROOTS = (
    "src/devices",
    "src/power",
    "src/connectivity",
    "src/graphics/drivers",
    "src/media/audio/drivers",
    "src/starnix/modules",
)

_EXCLUDED_PATH_RE = re.compile(
    r"(^|/)(testing|tests|fake|mock|examples|testing_utils)(/|$)|^bundles/"
)
_NOISE_WORDS_RE = re.compile(
    r"\b(fuchsia|driver|drivers|component|service|module|for|the|on)\b"
)
_VENDOR_OVERLAY_REL_PATH = (
    "diagnostics/skills/fuchsia-diagnostics-auditor-vendor-overlay/SKILL.md"
)


@dataclasses.dataclass(frozen=True)
class _Candidate:
    """Classified candidate target."""

    path: str
    kind: str
    framework: str
    arch_hint: str
    shipping: str
    score: int


def _run_git(args: Sequence[str], cwd: pathlib.Path) -> Sequence[str]:
    completed = subprocess.run(
        ("git", *args),
        cwd=cwd,
        capture_output=True,
        text=True,
        check=False,
    )
    # git grep returns 1 on no matches and non-zero if optional pathspecs do not exist.
    if completed.returncode != 0:
        return ()
    return tuple(line for line in completed.stdout.splitlines() if line)


def _is_valid_target_dir(repo_root: pathlib.Path, rel_dir: str) -> bool:
    if _EXCLUDED_PATH_RE.search(rel_dir):
        return False
    target_dir = repo_root / rel_dir
    return (target_dir / "BUILD.gn").is_file() or (
        target_dir / "BUILD.bazel"
    ).is_file()


def _matches_tokens(text: str, tokens: Sequence[str]) -> bool:
    lowered = text.lower()
    return all(token in lowered for token in tokens)


def _find_matching_fidl_libs(
    repo_root: pathlib.Path, tokens: Sequence[str]
) -> Sequence[str]:
    libs = set()
    fidl_files = _run_git(
        ("ls-files", "--", "sdk/fidl/**/BUILD.gn", "sdk/fidl/**/BUILD.bazel"),
        cwd=repo_root,
    )
    for build_file in fidl_files:
        lib_name = pathlib.Path(build_file).parent.name
        if _matches_tokens(lib_name, tokens):
            libs.add(lib_name)

    vg_dir = repo_root / "vendor/google"
    if vg_dir.is_dir():
        vg_fidl = _run_git(
            ("ls-files", "--", "**/fidl/**/BUILD.gn", "**/fidl/**/BUILD.bazel"),
            cwd=vg_dir,
        )
        for build_file in vg_fidl:
            lib_name = pathlib.Path(build_file).parent.name
            if _matches_tokens(lib_name, tokens):
                libs.add(lib_name)
    return tuple(sorted(libs))


def _classify_candidate(
    repo_root: pathlib.Path, rel_dir: str, has_vendor_google: bool
) -> _Candidate:
    target_dir = repo_root / rel_dir
    build_text = "".join(
        build_path.read_text(errors="ignore")
        for build_file in ("BUILD.gn", "BUILD.bazel")
        if (build_path := target_dir / build_file).is_file()
    )

    if rel_dir.startswith("src/starnix/modules/"):
        kind = "starnix_module"
        framework = "N/A"
    elif re.search(
        r"fuchsia_driver_component|fuchsia_cc_driver|fuchsia_rust_driver|deprecated_do_not_use_legacy_dfv1",
        build_text,
    ):
        kind = "driver"
        if re.search(
            r"legacy\s*=\s*true|deprecated_do_not_use_legacy_dfv1", build_text
        ):
            framework = "DFv1(legacy)"
        else:
            framework = "DFv2"
    else:
        kind = "component"
        framework = "N/A"

    meta_dir = target_dir / "meta"
    if meta_dir.is_dir():
        meta_text = "".join(
            manifest.read_text(errors="ignore")
            for manifest in (
                *meta_dir.glob("*.cml"),
                *meta_dir.glob("*.dml"),
            )
        )
    else:
        meta_text = ""

    if rel_dir.startswith("src/devices/acpi/") or "acpi.hid" in meta_text:
        arch_hint = "x86/acpi"
    elif rel_dir.startswith("vendor/google/"):
        arch_hint = "vendor/google"
    else:
        arch_hint = "platform/generic"

    # Check whether this target (or its parent driver package) is referenced in
    # active boards/products/bundles.
    rel_path = pathlib.Path(rel_dir)
    leaf = rel_path.name
    parent_leaf = rel_path.parent.name
    search_term = (
        parent_leaf if leaf in ("src", "driver") and parent_leaf else leaf
    )

    if _run_git(
        (
            "grep",
            "-l",
            search_term,
            "--",
            "boards/",
            "products/",
            "bundles/assembly/",
        ),
        cwd=repo_root,
    ):
        shipping = "referenced-in-boards/products"
    elif has_vendor_google and _run_git(
        (
            "grep",
            "-l",
            search_term,
            "--",
            "boards/",
            "products/",
            "bundles/",
            "*/products/",
            "*/boards/",
        ),
        cwd=repo_root / "vendor/google",
    ):
        shipping = "referenced-in-vendor-boards/products"
    else:
        shipping = "unverified"

    # Rank higher = more relevant to active shipping drivers/modules.
    score = 0
    if shipping.startswith("referenced-in-"):
        score += 30
    if kind in ("driver", "starnix_module"):
        score += 20
    if framework == "DFv2":
        score += 10
    if rel_dir.startswith("vendor/google/"):
        score += 5
    if arch_hint == "x86/acpi":
        score -= 30
    if framework == "DFv1(legacy)":
        score -= 20

    return _Candidate(
        path=rel_dir,
        kind=kind,
        framework=framework,
        arch_hint=arch_hint,
        shipping=shipping,
        score=score,
    )


def main() -> int:
    if len(sys.argv) < 2 or not sys.argv[1].strip():
        print(
            "Error: Provide a component name or path to resolve",
            file=sys.stderr,
        )
        return 1

    repo_root = pathlib.Path.cwd()
    query = sys.argv[1].strip()
    clean_path = query.removeprefix("//")

    # 1. Explicit path handling
    if clean_path.startswith(
        ("src/", "vendor/google/")
    ) and _is_valid_target_dir(repo_root, clean_path):
        print(f"RESOLVED_PATH:{clean_path}")
        return 0

    # 2. Vendor overlay check
    vg_dir = repo_root / "vendor/google"
    has_vendor_google = vg_dir.is_dir()
    if has_vendor_google:
        overlay = vg_dir / _VENDOR_OVERLAY_REL_PATH
        if overlay.is_file():
            print(f"VENDOR_OVERLAY:{overlay.relative_to(repo_root)}")
    else:
        print(
            "NOTE: vendor/google is not checked out in this workspace; "
            "product-specific hardware drivers may live under vendor/google/."
        )

    # 3. Normalize keywords
    keywords = " ".join(_NOISE_WORDS_RE.sub("", query.lower()).split())
    tokens = tuple(keywords.split())
    if not tokens:
        print(
            f"ERROR: Query '{query}' produced empty search keywords.",
            file=sys.stderr,
        )
        return 1

    print(
        f"==> Searching Fuchsia codebase for keywords: {' '.join(tokens)!r}..."
    )

    candidates = set()

    # Pass 1: Directory names and BUILD targets in public roots
    globs = tuple(f"{r}/**/BUILD.gn" for r in _PUBLIC_SEARCH_ROOTS) + tuple(
        f"{r}/**/BUILD.bazel" for r in _PUBLIC_SEARCH_ROOTS
    )
    for build_file in _run_git(("ls-files", "--", *globs), cwd=repo_root):
        rel_dir = str(pathlib.Path(build_file).parent)
        if _matches_tokens(rel_dir, tokens) and _is_valid_target_dir(
            repo_root, rel_dir
        ):
            candidates.add(rel_dir)

    target_pattern = '[^"]*'.join(re.escape(token) for token in tokens)
    target_re = (
        rf"(fuchsia_cc_driver|fuchsia_rust_driver|fuchsia_driver_component|"
        rf"fuchsia_component)\(\"[^\"]*{target_pattern}"
    )
    for build_file in _run_git(
        ("grep", "-l", "-i", "-E", target_re, "--", *globs),
        cwd=repo_root,
    ):
        rel_dir = str(pathlib.Path(build_file).parent)
        if _is_valid_target_dir(repo_root, rel_dir):
            candidates.add(rel_dir)

    # Pass 2: Dynamic FIDL capability lookup across public + vendor/google
    fidl_libs = _find_matching_fidl_libs(repo_root, tokens)
    if fidl_libs:
        fidl_re = "|".join(re.escape(lib) for lib in fidl_libs)
        for build_file in _run_git(
            ("grep", "-l", "-E", fidl_re, "--", *globs),
            cwd=repo_root,
        ):
            rel_dir = str(pathlib.Path(build_file).parent)
            if _is_valid_target_dir(repo_root, rel_dir):
                candidates.add(rel_dir)

    if has_vendor_google:
        for build_file in _run_git(
            ("ls-files", "--", "**/BUILD.gn", "**/BUILD.bazel"), cwd=vg_dir
        ):
            rel_dir = f"vendor/google/{pathlib.Path(build_file).parent}"
            if _matches_tokens(rel_dir, tokens) and _is_valid_target_dir(
                repo_root, rel_dir
            ):
                candidates.add(rel_dir)
        if fidl_libs:
            fidl_re = "|".join(re.escape(lib) for lib in fidl_libs)
            for build_file in _run_git(
                (
                    "grep",
                    "-l",
                    "-E",
                    fidl_re,
                    "--",
                    "**/BUILD.gn",
                    "**/BUILD.bazel",
                ),
                cwd=vg_dir,
            ):
                rel_dir = f"vendor/google/{pathlib.Path(build_file).parent}"
                if _is_valid_target_dir(repo_root, rel_dir):
                    candidates.add(rel_dir)

    if not candidates:
        print(
            f"ERROR: No matching Fuchsia driver or component found for query: '{query}'",
            file=sys.stderr,
        )
        return 1

    classified = tuple(
        sorted(
            (
                _classify_candidate(repo_root, candidate, has_vendor_google)
                for candidate in candidates
            ),
            key=lambda item: (-item.score, item.path),
        )
    )

    if len(classified) == 1:
        candidate = classified[0]
        meta = (
            f"{candidate.kind} | {candidate.framework} | "
            f"{candidate.arch_hint} | {candidate.shipping}"
        )
        if (
            candidate.arch_hint == "x86/acpi"
            or candidate.framework == "DFv1(legacy)"
        ):
            print("DISAMBIGUATION_REQUIRED (only match is legacy/x86-acpi):")
            print(f"  - {candidate.path} [{meta}]")
            return 0
        print(f"RESOLVED_PATH:{candidate.path} [{meta}]")
        return 0

    print("MULTIPLE_CANDIDATES_FOUND (ranked by product/platform relevance):")
    for candidate in classified:
        meta = (
            f"{candidate.kind} | {candidate.framework} | "
            f"{candidate.arch_hint} | {candidate.shipping}"
        )
        print(f"  - {candidate.path} [{meta}]")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
