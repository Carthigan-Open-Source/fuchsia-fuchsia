# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Utilities to record and report on GN and Bazel flag differences."""

import collections
import dataclasses
import difflib
import typing as T
from collections.abc import Sequence
from typing import Callable, TypeAlias

# A callable that takes a single flag as input, and returns a category name
# when creating a differences report.
FlagCategorizer: TypeAlias = Callable[[str], str]

# Lint group names that act as barriers when deduplicating individual rustc
# lint overrides (e.g. `-Dunused -Aunused_imports` vs `-Aunused_imports -Dunused`).
# `warnings` (builtin::WARNINGS) is intentionally excluded: rustc resolves all
# CLI lint flags first and then remaps final Warn-level lints globally, so
# `-Dwarnings` is not position-sensitive relative to individual lint overrides.
RUST_LINT_GROUP_BARRIERS = frozenset(
    {
        "unused",
        "deprecated_safe",
        "edition_future_compatibility",
        "future_incompatible",
        "keyword_idents",
        "nonstandard_style",
        "let_underscore",
        "refining_impl_trait",
        "unknown_or_malformed_diagnostic_attributes",
        "rust_2018_idioms",
        "rust_2018_compatibility",
        "rust_2021_compatibility",
        "rust_2024_compatibility",
        "clippy::all",
        "clippy::correctness",
        "clippy::suspicious",
        "clippy::style",
        "clippy::complexity",
        "clippy::perf",
        "clippy::pedantic",
        "clippy::restriction",
        "clippy::nursery",
        "clippy::cargo",
    }
)

# Long options that rustc rejects if given more than once (`Option '...' given
# more than once`); preserving every occurrence lets order/multiplicity checks
# catch duplicate identical flags as well as mismatched values.
NON_REPEATABLE_RUST_LONG_OPTS = frozenset(
    {
        "--edition",
        "--target",
        "--crate-name",
        "--color",
    }
)


def _rust_lint_name(flag: str) -> str | None:
    if flag.startswith("--force-warn="):
        return flag[len("--force-warn=") :]
    if flag.startswith(("-Wl,", "-Wa,", "-Wp,")):
        return None
    if flag.startswith(("-A", "-W", "-D", "-F")) and len(flag) > 2:
        return flag[2:]
    if flag.startswith(("--allow=", "--warn=", "--deny=", "--forbid=")):
        return flag.partition("=")[2]
    return None


def _canonicalize_lint_sequence(
    lint_pairs: Sequence[tuple[str, str]],
) -> Sequence[str]:
    canonical_lints: list[str] = []
    non_barrier_run: list[tuple[str, str]] = []
    for flag, canon_name in lint_pairs:
        if canon_name in RUST_LINT_GROUP_BARRIERS:
            if non_barrier_run:
                canonical_lints.extend(
                    f for f, _ in sorted(non_barrier_run, key=lambda p: p[1])
                )
                non_barrier_run.clear()
            canonical_lints.append(flag)
        else:
            non_barrier_run.append((flag, canon_name))
    if non_barrier_run:
        canonical_lints.extend(
            f for f, _ in sorted(non_barrier_run, key=lambda p: p[1])
        )
    return tuple(canonical_lints)


def find_order_differences(
    gn_flags: Sequence[str],
    bazel_flags: Sequence[str],
    *,
    is_rust: bool = False,
) -> Sequence[tuple[Sequence[str], Sequence[str]]]:
    """Return sequence mismatches for order- or multiplicity-sensitive flags.

    Compares relative order and multiplicity of common flags across:
    1. `--remap-path-prefix=` remapping rules.
    2. Rust lint sequences partitioned at lint group barriers (when
       `is_rust=True`).
    3. Non-repeatable rustc long options (`--edition`, `--target`, etc.) (when
       `is_rust=True`).
    """
    diffs: list[tuple[Sequence[str], Sequence[str]]] = []

    def _check_subsequence(
        gn_sub: Sequence[str], bazel_sub: Sequence[str]
    ) -> None:
        common = set(gn_sub) & set(bazel_sub)
        if not common:
            return
        gn_common = tuple(f for f in gn_sub if f in common)
        bazel_common = tuple(f for f in bazel_sub if f in common)
        if gn_common != bazel_common:
            diffs.append((gn_common, bazel_common))

    _check_subsequence(
        tuple(f for f in gn_flags if f.startswith("--remap-path-prefix=")),
        tuple(f for f in bazel_flags if f.startswith("--remap-path-prefix=")),
    )

    if is_rust:
        gn_lint_pairs = tuple(
            (f, name.replace("-", "_"))
            for f in gn_flags
            if (name := _rust_lint_name(f)) is not None
        )
        bazel_lint_pairs = tuple(
            (f, name.replace("-", "_"))
            for f in bazel_flags
            if (name := _rust_lint_name(f)) is not None
        )
        _check_subsequence(
            tuple(f for f, n in gn_lint_pairs if n == "warnings"),
            tuple(f for f, n in bazel_lint_pairs if n == "warnings"),
        )
        gn_non_warnings = tuple(p for p in gn_lint_pairs if p[1] != "warnings")
        bazel_non_warnings = tuple(
            p for p in bazel_lint_pairs if p[1] != "warnings"
        )
        common_lints = {f for f, _ in gn_non_warnings} & {
            f for f, _ in bazel_non_warnings
        }
        if common_lints:
            gn_canon = tuple(
                _canonicalize_lint_sequence(
                    tuple(p for p in gn_non_warnings if p[0] in common_lints)
                )
            )
            bazel_canon = tuple(
                _canonicalize_lint_sequence(
                    tuple(p for p in bazel_non_warnings if p[0] in common_lints)
                )
            )
            if gn_canon != bazel_canon:
                diffs.append((gn_canon, bazel_canon))

        for opt_name in sorted(NON_REPEATABLE_RUST_LONG_OPTS):
            _check_subsequence(
                tuple(f for f in gn_flags if f.partition("=")[0] == opt_name),
                tuple(
                    f for f in bazel_flags if f.partition("=")[0] == opt_name
                ),
            )

    return tuple(diffs)


@dataclasses.dataclass
class FlagsDifferences:
    """Lists of flags that differ between GN and Bazel commands.

    Usage is:
       1) Use new_from_lists() to create new instance from given sequences
          of GN and Bazel flags corresponding to the same targets.

       2) Call generate_sunnary() or generate_markdown_report() to generate
          a textual representation of the flag differences.

    """

    gn_flags: list[str] = dataclasses.field(default_factory=list)
    bazel_flags: list[str] = dataclasses.field(default_factory=list)

    # These subsets correspond to different flags from the lists above.
    gn_only: set[str] = dataclasses.field(default_factory=set)
    bazel_only: set[str] = dataclasses.field(default_factory=set)
    common: set[str] = dataclasses.field(default_factory=set)
    order_differences: Sequence[tuple[Sequence[str], Sequence[str]]] = ()

    @staticmethod
    def new_from_lists(
        gn_flags: T.Iterable[str],
        bazel_flags: T.Iterable[str],
        *,
        is_rust: bool = False,
    ) -> FlagsDifferences:
        """Create new instance from two sequences of GN and Bazel flags."""
        gn_flags_list = list(gn_flags)
        bazel_flags_list = list(bazel_flags)
        gn_flags_set = set(gn_flags_list)
        bazel_flags_set = set(bazel_flags_list)

        return FlagsDifferences(
            gn_flags=gn_flags_list,
            bazel_flags=bazel_flags_list,
            gn_only=gn_flags_set - bazel_flags_set,
            bazel_only=bazel_flags_set - gn_flags_set,
            common=gn_flags_set & bazel_flags_set,
            order_differences=find_order_differences(
                gn_flags_list, bazel_flags_list, is_rust=is_rust
            ),
        )

    @property
    def has_differences(self) -> bool:
        """Return True if this instance has differences."""
        return (
            bool(self.gn_only)
            or bool(self.bazel_only)
            or bool(self.order_differences)
        )

    def get_categories_map(
        self, flag_categorizer: FlagCategorizer
    ) -> dict[str, FlagsDifferences]:
        """Map an input FlagsDifferences value to categories.

        Args:
          flag_categorizer: A FlagCategorizer instance, which
              will be used on each flag in |differences|.
        Returns:
          A { category -> FlagsDifferences } map, whose values only contain
          'gn_only' and 'bazel_only' entries.
        """
        result: dict[str, FlagsDifferences] = collections.defaultdict(
            FlagsDifferences
        )
        for flag in self.gn_only:
            category = flag_categorizer(flag)
            result[category].gn_only.add(flag)
        for flag in self.bazel_only:
            category = flag_categorizer(flag)
            result[category].bazel_only.add(flag)

        return result

    def _get_unified_diff(self) -> list[str]:
        return list(
            difflib.unified_diff(
                self.gn_flags,
                self.bazel_flags,
                fromfile="gn_flags",
                tofile="bazel_flags",
                lineterm="",
            )
        )

    def generate_summary(
        self,
        title: str = "",
        flag_categorizer: FlagCategorizer | None = None,
    ) -> str:
        """Generate a human-readable summary of differences.

        Args:
          flag_categorizer: An optional FlagCategorizer applied to all flags in
            this instance. If not provided, default_categorizer will be used.
        Returns:
          A summary as a string.
        """
        lines = [
            "=" * 60,
            title or "FLAG COMPARISON SUMMARY",
            "=" * 60,
            f"Matching flags:   {len(self.common)}",
            f"GN-only flags:    {len(self.gn_only)}",
            f"Bazel-only flags: {len(self.bazel_only)}",
        ]
        if self.order_differences:
            lines.append(f"Order mismatches: {len(self.order_differences)}")
        lines.append("-" * 60)

        # Map each flag to a category, then create a { category -> FlagsDifferences } map
        # from the result for the final report.

        categories_map = self.get_categories_map(
            flag_categorizer or default_categorizer
        )
        for category, flags in sorted(categories_map.items()):
            lines.append(f"\n[{category}]")
            if flags.gn_only:
                lines.append("  In GN only (missing in Bazel):")
                lines.extend(f"    {f}" for f in flags.gn_only)
            if flags.bazel_only:
                lines.append("  In Bazel only (extra in Bazel):")
                lines.extend(f"    {f}" for f in flags.bazel_only)

        if self.order_differences:
            lines.append("\n[Order / Multiplicity Differences]")
            for gn_seq, bazel_seq in self.order_differences:
                lines.append(f"  GN:    {' '.join(gn_seq)}")
                lines.append(f"  Bazel: {' '.join(bazel_seq)}")

        lines += [
            "",
            "=" * 60,
            "Unified diff",
            "=" * 60,
        ] + self._get_unified_diff()

        return "\n".join(lines)

    def generate_markdown_report(
        self,
        title: str = "",
        flag_categorizer: FlagCategorizer | None = None,
    ) -> str:
        """Generate a Markdown report of differences.

        Args:
          title: Optional title.
          flag_categorizer: An optional FlagCategorizer applied to all flags in
            this instance.
        Returns:
          A Markdown report as a string.
        """
        title = title or "Flag Comparison Report"
        lines = [
            f"### {title}",
            "",
            f"| Metric | Count |",
            "| :--- | :--- |",
            f"| Matching Flags | {len(self.common)} |",
            f"| GN Only (Missing in Bazel) | {len(self.gn_only)} |",
            f"| Bazel Only (Extra in Bazel) | {len(self.bazel_only)} |",
        ]
        if self.order_differences:
            lines.append(
                f"| Order / Multiplicity Differences | {len(self.order_differences)} |"
            )
        lines.append("")

        categories_map = self.get_categories_map(
            flag_categorizer or default_categorizer
        )
        for category, flags in sorted(categories_map.items()):
            lines += [
                f"#### {category}",
                "| Status | Flag |",
                "| :--- | :--- |",
            ]
            for f in flags.gn_only:
                lines.append(f"| GN only | `{f}` |")
            for f in flags.bazel_only:
                lines.append(f"| Bazel only | `{f}` |")
            lines.append("")

        if self.order_differences:
            lines += [
                "#### Order / Multiplicity Differences",
                "| GN | Bazel |",
                "| :--- | :--- |",
            ]
            for gn_seq, bazel_seq in self.order_differences:
                lines.append(
                    f"| `{' '.join(gn_seq)}` | `{' '.join(bazel_seq)}` |"
                )
            lines.append("")

        lines += [
            f"### Unified Diff",
        ] + self._get_unified_diff()

        return "\n".join(lines)


def default_categorizer(flag: str) -> str:
    """The default FlagCategorizer, always returns 'Other'"""
    return "Other"


def categorize_clang_flag(flag: str) -> str:
    """A FlagCategorizer function for clang flags."""
    if (
        flag.startswith("-L")
        or flag.startswith("-l")
        or flag.startswith("-Wl,")
    ):
        return "Linker Options"
    if flag.startswith("-W"):
        return "Warnings (-W)"
    if flag.startswith("-D"):
        return "Defines (-D)"
    if (
        flag.startswith("-I")
        or flag.startswith("-isystem")
        or flag.startswith("-iquote")
    ):
        return "Includes (-I)"
    if flag.startswith("-O"):
        return "Optimization (-O)"
    if (
        flag.startswith("-ffile-prefix-map=")
        or flag.startswith("-fdebug-prefix-map=")
        or flag.startswith("-fmacro-prefix-map=")
        or flag.startswith("-fcoverage-prefix-map=")
        or flag.startswith("-fprofile-prefix-map=")
        or flag.startswith("-ffile-compilation-dir=")
        or flag.startswith("--remap-path-prefix=")
    ):
        return "Prefix Mappings / Determinism"
    if flag.startswith("-f"):
        return "Compiler Features (-f)"
    if flag.startswith("-m"):
        return "Machine Options (-m)"
    if flag.startswith("-g"):
        return "Debug Info (-g)"
    if flag.startswith("-std="):
        return "Language Standard (-std)"
    if flag.startswith("--target=") or flag.startswith("--sysroot="):
        return "Target / Sysroot"
    return "Other"


def categorize_rust_flag(flag: str) -> str:
    """A FlagCategorizer function for rustc flags."""
    # Linker and library search options (checked before general -C and -L/-l)
    if (
        flag.startswith("-Clinker=")
        or flag.startswith("--codegen=linker=")
        or flag.startswith("-Clink-arg=")
        or flag.startswith("--codegen=link-arg=")
        or flag.startswith("-Clink-args=")
        or flag.startswith("--codegen=link-args=")
        or flag.startswith("-L")
        or flag.startswith("-l")
    ):
        return "Linker Options"

    # Optimization options
    if (
        flag.startswith("-Copt-level=")
        or flag.startswith("--codegen=opt-level=")
        or flag == "-O"
        or flag.startswith("-O")
    ):
        return "Optimization (-O)"

    # Debug info and debug assertions
    if (
        flag.startswith("-Cdebuginfo=")
        or flag.startswith("--codegen=debuginfo=")
        or flag in ("-Cdebug-assertions", "--codegen=debug-assertions")
        or flag.startswith("-Cdebug-assertions=")
        or flag.startswith("--codegen=debug-assertions=")
        or flag == "-g"
        or flag.startswith("-g")
    ):
        return "Debug Info (-g)"

    # Path remapping and determinism / metadata flags
    if (
        flag.startswith("--remap-path-prefix=")
        or flag.startswith("--remap-path-scope=")
        or flag.startswith("-Cmetadata=")
        or flag.startswith("--codegen=metadata=")
        or flag.startswith("-Cextra-filename=")
        or flag.startswith("--codegen=extra-filename=")
    ):
        return "Prefix Mappings / Determinism"

    # Lints / Warnings: -A (--allow), -W (--warn), -D (--deny), -F (--forbid),
    # --force-warn, --cap-lints
    if (
        flag.startswith("-A")
        or flag.startswith("--allow")
        or flag.startswith("-W")
        or flag.startswith("--warn")
        or flag.startswith("-D")
        or flag.startswith("--deny")
        or flag.startswith("-F")
        or flag.startswith("--forbid")
        or flag.startswith("--force-warn")
        or flag.startswith("--cap-lints")
    ):
        return "Lints / Warnings"

    # Conditional compilation (--cfg, --check-cfg)
    if flag.startswith("--cfg") or flag.startswith("--check-cfg"):
        return "Conditional Compilation (--cfg)"

    # External crate dependencies
    if flag.startswith("--extern"):
        return "Dependencies (--extern)"

    # Remaining Codegen options (-C / --codegen)
    if flag.startswith("-C") or flag.startswith("--codegen"):
        return "Codegen Options (-C)"

    # Rust edition / language version
    if flag.startswith("--edition"):
        return "Language Edition (--edition)"

    # Target architecture and sysroot
    if flag.startswith("--target=") or flag.startswith("--sysroot="):
        return "Target / Sysroot"

    # Crate outputs, artifact emission, and formatting
    if (
        flag.startswith("--crate-name=")
        or flag.startswith("--crate-type=")
        or flag.startswith("--emit=")
        or flag.startswith("--out-dir=")
        or flag.startswith("-o=")
        or flag.startswith("-o")
        or flag.startswith("--error-format=")
    ):
        return "Crate Outputs & Formats"

    # Unstable rustc flags (-Z)
    if flag.startswith("-Z"):
        return "Unstable Options (-Z)"

    return "Other"
