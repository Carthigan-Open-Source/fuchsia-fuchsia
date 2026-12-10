# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Structured summary reporting for `fx test`.

Provides models and utilities for generating a unified machine-readable
summary JSON of test execution (including both host and device tests),
as well as tracking per-test and build log artifact paths.
"""

import dataclasses
import json
import math
import os
import re
from typing import Any

_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
_SUGGESTION_SUFFIX_RE = re.compile(r"\A(\d+(?:\.\d+)?)%\s*similar\)\Z")


def _is_finite_float(value: float) -> bool:
    if isinstance(value, bool):
        return False
    try:
        return math.isfinite(value)
    except (OverflowError, TypeError):
        return False


@dataclasses.dataclass
class Suggestion:
    """Represents a structured suggestion when a test target was not found."""

    name: str
    similarity: float | None = None
    build_includes: str | None = None
    add_test_command: str | None = None

    def to_dict(self) -> dict[str, Any]:
        serialized: dict[str, Any] = {
            "name": self.name,
        }
        if self.similarity is not None and _is_finite_float(self.similarity):
            serialized["similarity"] = float(self.similarity)
        if self.build_includes is not None:
            serialized["build_includes"] = self.build_includes
        if self.add_test_command is not None:
            serialized["add_test_command"] = self.add_test_command
        return serialized


def parse_suggestions_from_output(raw_output: str) -> list[Suggestion]:
    """Parse raw output lines from search-tests into structured Suggestion objects."""
    suggestions: list[Suggestion] = []
    current_suggestion: Suggestion | None = None

    for line in raw_output.splitlines():
        line_str = _ANSI_ESCAPE_RE.sub("", line).strip()
        if not line_str or (
            line_str.startswith("(") and line_str.endswith("matches not shown)")
        ):
            continue

        raw_name, sep, suffix = line_str.rpartition("(")
        if (
            sep
            and (name := raw_name.strip())
            and (similarity_match := _SUGGESTION_SUFFIX_RE.match(suffix))
            is not None
        ):
            if current_suggestion is not None:
                suggestions.append(current_suggestion)
            raw_similarity = float(similarity_match.group(1)) / 100.0
            similarity = (
                raw_similarity if math.isfinite(raw_similarity) else None
            )
            current_suggestion = Suggestion(name=name, similarity=similarity)
        elif current_suggestion is not None:
            if line_str.startswith("Build includes:"):
                current_suggestion.build_includes = line_str.removeprefix(
                    "Build includes:"
                ).strip()
            elif line_str.startswith(("fx add-test", "fx add-host-test")):
                current_suggestion.add_test_command = line_str
            else:
                suggestions.append(current_suggestion)
                current_suggestion = Suggestion(name=line_str)
        else:
            if line_str.startswith(
                ("Build includes:", "fx add-test", "fx add-host-test")
            ):
                continue
            current_suggestion = Suggestion(name=line_str)

    if current_suggestion is not None:
        suggestions.append(current_suggestion)

    return suggestions


@dataclasses.dataclass
class BuildResult:
    """Represents the outcome of the build phase before test execution."""

    status: str
    exit_code: int | None = None
    log_path: str | None = None
    error: str | None = None

    def to_dict(self) -> dict[str, Any]:
        serialized: dict[str, Any] = {
            "status": self.status,
        }
        if self.exit_code is not None:
            serialized["exit_code"] = self.exit_code
        if self.log_path is not None:
            serialized["log_path"] = self.log_path
        if self.error is not None:
            serialized["error"] = self.error
        return serialized


@dataclasses.dataclass
class TestResult:
    """Represents the execution outcome of an individual test suite."""

    name: str
    type: str  # "host" or "device"
    outcome: str  # "PASSED", "FAILED", "SKIPPED", "TIMEOUT", "ABORTED", "FAILED_TO_START"
    exit_code: int | None = None
    log_path: str | None = None
    stdout_log_path: str | None = None
    stderr_log_path: str | None = None
    duration_seconds: float | None = None
    message: str | None = None

    def to_dict(self) -> dict[str, Any]:
        serialized: dict[str, Any] = {
            "name": self.name,
            "type": self.type,
            "outcome": self.outcome,
        }
        if self.exit_code is not None:
            serialized["exit_code"] = self.exit_code
        if self.log_path is not None:
            serialized["log_path"] = self.log_path
        if self.stdout_log_path is not None:
            serialized["stdout_log_path"] = self.stdout_log_path
        if self.stderr_log_path is not None:
            serialized["stderr_log_path"] = self.stderr_log_path
        if self.duration_seconds is not None and _is_finite_float(
            self.duration_seconds
        ):
            serialized["duration_seconds"] = float(self.duration_seconds)
        if self.message is not None:
            serialized["message"] = self.message
        return serialized


@dataclasses.dataclass
class RunSummary:
    """Unified summary of an fx test run."""

    outcome: str = "PASSED"  # "PASSED", "FAILED", "BUILD_FAILED", "ERROR"
    summary_path: str | None = None
    error: str | None = None
    total_passed: int = 0
    total_failed: int = 0
    total_skipped: int = 0
    build: BuildResult | None = None
    tests: list[TestResult] = dataclasses.field(default_factory=list)
    suggestions: list[Suggestion] = dataclasses.field(default_factory=list)
    hints: list[str] = dataclasses.field(default_factory=list)

    def add_test(self, test: TestResult) -> None:
        """Add a test result and update counters."""
        self.tests.append(test)
        if test.outcome == "PASSED":
            self.total_passed += 1
        elif test.outcome == "SKIPPED":
            self.total_skipped += 1
        else:
            self.total_failed += 1

    def _compute_outcome(self) -> str:
        """Compute the run outcome without mutating summary fields."""
        if self.build is not None and self.build.status == "FAILED":
            return "BUILD_FAILED"
        if self.total_failed > 0:
            return "FAILED"
        if self.error is not None:
            return "ERROR"
        return "PASSED"

    def to_markdown(self) -> str:
        """Returns a pure Markdown string representation of the test run."""
        if self.build is not None and self.build.status == "FAILED":
            display_outcome = "BUILD_FAILED"
        elif self.outcome != "PASSED":
            display_outcome = self.outcome
        else:
            display_outcome = self._compute_outcome()

        lines = [f"# Test Run: {display_outcome}"]

        if self.error is not None:
            lines.append(f"- **Error**: {self.error}")

        # Build Status
        if self.build is not None:
            lines.append(f"- **Build**: {self.build.status}")
            if self.build.exit_code is not None:
                lines.append(f"  - exit code: {self.build.exit_code}")
            if self.build.log_path is not None:
                lines.append(f"  - logs: `{self.build.log_path}`")
            if self.build.error is not None:
                lines.append(f"  - error: {self.build.error}")

        # Add basic stats
        lines.append(
            f"- **Results**: {self.total_passed} Passed | {self.total_failed} Failed | {self.total_skipped} Skipped"
        )

        if self.summary_path:
            lines.append(f"- **Summary JSON**: `{self.summary_path}`")

        lines.append("")

        # Test case details
        if self.tests:
            lines.append("## Tests")
            for t in self.tests:
                duration_str = (
                    f"{t.duration_seconds:.2f}s"
                    if t.duration_seconds is not None
                    and _is_finite_float(t.duration_seconds)
                    else "0.00s"
                )
                lines.append(f"- [{t.outcome}] `{t.name}` ({duration_str})")

                if t.stdout_log_path:
                    lines.append(f"  - stdout: `{t.stdout_log_path}`")
                elif t.log_path:
                    # Fallback to general log_path if stdout is not set
                    lines.append(f"  - stdout: `{t.log_path}`")

                if t.stderr_log_path:
                    lines.append(f"  - stderr: `{t.stderr_log_path}`")
                if t.message:
                    lines.append(f"  - Message: {t.message}")

        if self.suggestions:
            lines.append("")
            lines.append("## Suggestions")
            for s in self.suggestions:
                if (
                    s.similarity is not None
                    and _is_finite_float(s.similarity)
                    and math.isfinite(scaled_pct := float(s.similarity) * 100.0)
                ):
                    sim_pct = int(scaled_pct)
                    lines.append(f"- **{s.name}** ({sim_pct}% match)")
                else:
                    lines.append(f"- **{s.name}**")
                if s.add_test_command:
                    lines.append(f"  - Run: `{s.add_test_command}`")

        if self.hints:
            lines.append("")
            lines.append("## Hints")
            for h in self.hints:
                lines.append(f"- {h}")

        return "\n".join(lines)

    def finalize(self, error: str | None = None) -> None:
        """Compute the final overall outcome."""
        if error is not None:
            self.error = error
        self.outcome = self._compute_outcome()

    def to_dict(self) -> dict[str, Any]:
        """Convert the summary to a JSON-serializable dictionary."""
        data: dict[str, Any] = {
            "outcome": self.outcome,
            "total_passed": self.total_passed,
            "total_failed": self.total_failed,
            "total_skipped": self.total_skipped,
        }
        if self.summary_path is not None:
            data["summary_path"] = self.summary_path
        if self.error is not None:
            data["error"] = self.error
        if self.build is not None:
            data["build"] = self.build.to_dict()
        if self.suggestions:
            data["suggestions"] = [s.to_dict() for s in self.suggestions]
        if self.hints:
            data["hints"] = list(self.hints)
        data["tests"] = [t.to_dict() for t in self.tests]
        return data

    def to_json(self, indent: int = 2) -> str:
        """Serialize the summary to a formatted JSON string."""
        return json.dumps(self.to_dict(), indent=indent)

    def write_to_file(self, target_path: str) -> None:
        """Write the summary JSON to disk, ensuring directory existence."""
        abs_path = os.path.abspath(target_path)
        self.summary_path = abs_path
        os.makedirs(os.path.dirname(abs_path), exist_ok=True)
        with open(abs_path, "w", encoding="utf-8") as f:
            json.dump(self.to_dict(), f, indent=2)
            f.write("\n")


def get_logs_dir(
    summary_json: str | None = None,
    artifact_output_directory: str | None = None,
) -> str | None:
    """Determine the base directory for isolated log files."""
    if summary_json:
        return os.path.join(
            os.path.dirname(os.path.abspath(summary_json)),
            "logs",
        )
    if artifact_output_directory:
        return os.path.join(
            os.path.abspath(artifact_output_directory),
            "logs",
        )
    return None
