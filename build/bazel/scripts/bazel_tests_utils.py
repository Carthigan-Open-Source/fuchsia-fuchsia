# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Utility functions for working with Bazel test targets."""

import copy
import dataclasses
import enum
import json
import os
import re
import tempfile
import typing as T
from collections.abc import Collection, Mapping, Sequence, Set
from pathlib import Path

from build.bazel.scripts import (
    bazel_action_utils,
    bazel_test_packages,
    build_utils,
    workspace_utils,
)
from build.bazel.scripts.bazel_action_file_copy_utils import (
    write_file_if_changed,
)
from build.bazel.scripts.build_utils import BazelLauncher, BazelPaths
from build.python.modules.bazel_labels import (
    expand_shorthand_label,
    is_target_pattern,
    normalize_label,
)

_SCRIPT_DIR = Path(__file__).parent

# A single tests.json entry.
TestSpec = dict[str, T.Any]

# The Bazel targets that //build/bazel/host_tests and //build/bazel/target_tests
# build, relative to the Ninja build directory.
# LINT.IfChange(test_targets_files)
_HOST_TEST_TARGETS_FILE = "bazel_host_test_targets.txt"
_TARGET_TEST_TARGETS_FILE = "bazel_target_test_targets.txt"
# LINT.ThenChange(//build/bazel/host_tests/BUILD.gn:test_targets_file, //build/bazel/target_tests/BUILD.gn:test_targets_file)

# The Bazel targets that //build/bazel/assembly_host_tests builds, relative to the Ninja
# build directory.
# LINT.IfChange(assembly_host_test_targets_file)
_ASSEMBLY_HOST_TEST_TARGETS_FILE = "bazel_assembly_host_test_targets.txt"
# LINT.ThenChange(//build/bazel/assembly_host_tests/BUILD.gn:test_targets_file)

# Tag attached to Bazel host tests (e.g. by emulator_go_test()) that need
# Fuchsia assembly inputs, such as a product bundle, alongside `--config=host`.
# LINT.IfChange(needs_assembly_tag)
_NEEDS_ASSEMBLY_TAG = "fuchsia:needs_assembly"
# LINT.ThenChange(//build/bazel/rules/host_tests/test_tags.bzl:needs_assembly_tag)

# Tag attached to Bazel E2E host tests (e.g. by python_mobly_test() and
# emulator_go_test()) so `bazel_test_suite()` only selects them when
# `test_kinds` explicitly includes `"e2e"`.
# LINT.IfChange(e2e_tag)
_E2E_TAG = "fuchsia:e2e"
# LINT.ThenChange(//build/bazel/rules/host_tests/test_tags.bzl:e2e_tag)


@enum.unique
class _RuleKind(enum.StrEnum):
    """The Bazel rule kinds that test discovery looks for.

    `HOST_TEST` provides FuchsiaHostTestInfo (with build-time
    assembly-dependent host tests distinguished by `_NEEDS_ASSEMBLY_TAG`), and
    `DEVICE_TEST` and `BOOTFS_TEST` provide FuchsiaTestInfo.
    """

    # Bazel E2E tests that drive a Fuchsia device (e.g. python_mobly_test(),
    # which set `expects_ssh` rather than `_NEEDS_ASSEMBLY_TAG`) are
    # host_test()s too. They're told apart from other host tests after the
    # host cquery, by their device environments, and are routed like device
    # tests.
    # LINT.IfChange(test_rule_kinds)
    HOST_TEST = "host_test"
    DEVICE_TEST = "fx_test"
    BOOTFS_TEST = "fx_bootfs_test"
    # LINT.ThenChange(
    #     //build/bazel/rules/testing/fx_bootfs_test_impl.bzl:fx_bootfs_test_rule_kind,
    #     //build/bazel/rules/testing/fx_test.bzl:fx_test_rule_kind,
    #     //build/bazel/rules/host_tests/host_test_impl.bzl:host_test_rule_kind,
    #     //scripts/shac/bazel_lint/checks/test_rules_utils.py:leaf_test_rules,
    # )
    TEST_SUITE = "test_suite"


# The rule kinds of the tests that run on a Fuchsia device.
_DEVICE_TEST_KINDS = (_RuleKind.DEVICE_TEST, _RuleKind.BOOTFS_TEST)


# LINT.IfChange(test_kinds)
@enum.unique
class _TestKind(enum.StrEnum):
    """The `test_kinds` values accepted by GN `bazel_test_suite()`."""

    BOOTFS = "bootfs"
    DEVICE = "device"
    HOST = "host"
    E2E = "e2e"


# LINT.ThenChange(//build/bazel/bazel_test_suite.gni:test_kinds)

# LINT.IfChange(default_test_kinds)
_DEFAULT_TEST_KINDS = tuple(
    sorted((_TestKind.BOOTFS, _TestKind.DEVICE, _TestKind.HOST))
)
# LINT.ThenChange(//scripts/shac/bazel_lint/checks/no_undiscovered_test_targets.py:default_test_kinds)


# Patterns must use normalized package paths (e.g. "//foo", not "@//foo" or
# "//foo/"), because they're compared as strings with the labels that
# `bazel query` prints, after `normalize_label()`.
_PACKAGE = r"[^:/]+(?:/[^:/]+)*"
_RECURSIVE_PATTERN = re.compile(rf"//(?:{_PACKAGE}/)?\.\.\.")
_LABEL_PATTERN = re.compile(rf"//(?:{_PACKAGE})?:[^:]+")
_UNQUOTED_QUERY_WORD = re.compile(r"[A-Za-z0-9_/.:@*][A-Za-z0-9_/.:@*-]*")


@dataclasses.dataclass(frozen=True, order=True)
class _GNBazelTestSuite:
    """The `tests`, `exclude_tests`, and allowed `test_kinds` of one GN `bazel_test_suite()`."""

    gn_label: str

    # Recursive patterns (`//pkg/...`) and test labels (`//pkg:name`).
    tests: tuple[str, ...]

    # Patterns like `tests`, for tests that `tests` matches but that shouldn't
    # run.
    exclude_tests: tuple[str, ...] = ()

    # Sorted tuple of test kinds that this suite selects.
    test_kinds: tuple[_TestKind, ...] = _DEFAULT_TEST_KINDS


@dataclasses.dataclass(frozen=True)
class ProductBundleGroupBazelInputs:
    """The Bazel tests of one `product_bundle_test_group()`."""

    # JSON files of `bazel_test_suite(tests = ...)` metadata, from the group's
    # `target_tests` and its `host_tests`, respectively.
    target_tests_file: Path | None = None
    host_tests_file: Path | None = None


def product_bundle_groups_from_metadata(
    build_dir: Path, test_groups: Sequence[Mapping[str, T.Any]]
) -> Sequence[ProductBundleGroupBazelInputs]:
    """Return the Bazel tests of each `product_bundle_test_group()`.

    Args:
        build_dir: The Ninja build directory.
        test_groups: The contents of `obj/tests/product_bundle_test_groups.json`.
    """

    def group_file(test_group: Mapping[str, T.Any], key: str) -> Path | None:
        return build_dir / test_group[key] if key in test_group else None

    return tuple(
        ProductBundleGroupBazelInputs(
            target_tests_file=group_file(test_group, "bazel_target_tests"),
            host_tests_file=group_file(test_group, "bazel_host_tests"),
        )
        for test_group in test_groups
    )


@dataclasses.dataclass(frozen=True)
class _DiscoveredTests:
    # The leaf tests that each suite matched.
    tests_by_suite: Mapping[_GNBazelTestSuite, Sequence[str]]

    # Maps each discovered test's label to its rule kind, e.g. "fx_test".
    kind_by_label: dict[str, str]

    # Discovered tests tagged with _NEEDS_ASSEMBLY_TAG.
    needs_assembly_tests: Set[str]

    # The BUILD.bazel files of the packages that the suites' patterns cover,
    # relative to the Fuchsia source directory.
    build_files: Collection[Path]


class TestDiscoveryError(Exception):
    """A problem with the labels passed to `discover_tests()`.

    Callers show these to the user without a traceback, since they're caused
    by bad input (e.g. a typo in a label) rather than a bug in this script.
    """


def _bazel_error_lines(stderr: str) -> str:
    """Return only the `ERROR:` lines from Bazel's stderr, without the prefix.

    Bazel's stderr also contains progress and warning lines (e.g. "Loading: 0
    packages loaded") that just bury the actual problem. The prefix is
    dropped because callers like `fx test` add their own.
    """
    errors = [
        line.removeprefix("ERROR:").strip()
        for line in stderr.splitlines()
        if line.startswith("ERROR:")
    ]
    # Fall back to the full output so that an unexpected failure format
    # doesn't produce an empty error message.
    return "\n".join(errors) if errors else stderr.strip()


@dataclasses.dataclass(frozen=True)
class BazelTestsJson:
    """tests.json entries generated from Bazel test targets."""

    # Tests that aren't in any `product_bundle_test_group()`.
    tests: list[TestSpec]

    # The tests of each `ProductBundleGroupBazelInputs`, in the same order.
    product_bundle_tests: list[list[TestSpec]]

    # Paths whose changes require regenerating tests.json.
    inputs: set[Path]


def _parse_test_kinds(
    raw_kinds: Sequence[str] | None, gn_label: str
) -> tuple[_TestKind, ...]:
    """Validate and convert `test_kinds` strings into sorted `_TestKind`s."""
    if raw_kinds is None:
        return _DEFAULT_TEST_KINDS
    if not raw_kinds:
        raise RuntimeError(f"test_kinds in {gn_label} must not be empty.")
    valid_by_value = {kind.value: kind for kind in _TestKind}
    test_kinds = set()
    for kind in raw_kinds:
        parsed = valid_by_value.get(kind)
        if parsed is None:
            valid = ", ".join(sorted(valid_by_value))
            raise RuntimeError(
                f"Invalid test_kind {kind!r} in {gn_label}; expected one of: {valid}."
            )
        test_kinds.add(parsed)
    return tuple(sorted(test_kinds))


def _load_gn_bazel_test_suites(path: Path) -> Sequence[_GNBazelTestSuite]:
    """Load the `bazel_test_suite(tests = ...)` metadata that GN collected."""
    return tuple(
        _GNBazelTestSuite(
            entry["gn_label"],
            tuple(entry["tests"]),
            tuple(entry.get("exclude_tests", [])),
            _parse_test_kinds(entry.get("test_kinds"), entry["gn_label"]),
        )
        for entry in json.loads(path.read_text())
    )


def _validate_test_pattern(pattern: str, gn_label: str) -> None:
    """Raise an error if `pattern` isn't a supported `tests` entry.

    Only recursive patterns (`//pkg/...`) and labels of single targets
    (`//pkg:name`) are supported, so that `_discover_tests()` can look them
    up by label and package.
    """
    is_label = (
        _LABEL_PATTERN.fullmatch(pattern)
        and "..." not in pattern
        and pattern.split(":")[1] not in ("all", "all-targets", "*")
    )
    if not (_RECURSIVE_PATTERN.fullmatch(pattern) or is_label):
        raise RuntimeError(
            f"Unsupported Bazel test pattern '{pattern}' in {gn_label}. Use "
            "'//path/...' or '//path:name'."
        )


def _recursive_patterns_covering(package: str) -> Sequence[str]:
    """Return the recursive patterns that cover the normalized `package`.

    For example, "//foo/bar" is covered by "//...", "//foo/..." and
    "//foo/bar/...".
    """
    patterns = ["//..."]
    prefix = "/"
    for part in package.removeprefix("//").split("/"):
        if part:
            prefix += f"/{part}"
            patterns.append(f"{prefix}/...")
    return tuple(patterns)


def _quote_query_word(word: str) -> str:
    """Quote `word` if needed, so that a Bazel query parses it as one word."""
    if _UNQUOTED_QUERY_WORD.fullmatch(word):
        return word
    # Bazel's query lexer has no escape sequences, so a word can only be
    # quoted with a quote character it doesn't contain.
    if "'" not in word:
        return f"'{word}'"
    if '"' not in word:
        return f'"{word}"'
    raise RuntimeError(
        f"Cannot quote Bazel query word, it contains both ' and \": {word}"
    )


def _set_expr(words: Sequence[str]) -> str:
    return "set(" + " ".join(_quote_query_word(w) for w in words) + ")"


def _package_of(label: str) -> str:
    return label.split(":", 1)[0]


def _index_by_pattern(labels: Collection[str]) -> Mapping[str, Set[str]]:
    """Map each `tests` entry that can match one of `labels` to its matches.

    A label is matched by itself, and by the recursive patterns of its
    package and the package's ancestors.
    """
    index: dict[str, set[str]] = {}
    for label in labels:
        for pattern in (
            label,
            *_recursive_patterns_covering(_package_of(label)),
        ):
            index.setdefault(pattern, set()).add(label)
    return index


@dataclasses.dataclass(frozen=True)
class _DiscoveryQueryResult:
    """The parsed output of the test discovery `bazel query`."""

    # Maps each matched test and `test_suite()` label to its rule kind.
    kind_by_label: Mapping[str, str]

    # The labels in `kind_by_label` that are tagged "manual".
    manual_tests: Set[str]

    # The labels in `kind_by_label` tagged with _NEEDS_ASSEMBLY_TAG.
    needs_assembly_tests: Set[str]

    # The labels in `kind_by_label` tagged with _E2E_TAG.
    e2e_tests: Set[str]

    # Maps each main-repo package that `buildfiles()` returned to its
    # BUILD.bazel file, relative to the Fuchsia source directory, e.g.
    # "//src/foo" to `Path("src/foo/BUILD.bazel")`.
    build_files: Mapping[str, Path]


def _run_discovery_query(
    bazel_launcher: BazelLauncher, suites: Collection[_GNBazelTestSuite]
) -> _DiscoveryQueryResult:
    """Run the `bazel query` for the tests and BUILD files under `suites`.

    The query finds every test and `test_suite()` that a `tests` or
    `exclude_tests` entry matches. It also lists the BUILD.bazel files of the
    packages that `tests` entries cover, so that adding a test to any of them
    regenerates tests.json, even to a package with no tests yet.
    """
    patterns = sorted(
        {
            pattern
            for suite in suites
            for pattern in (*suite.tests, *suite.exclude_tests)
        }
    )
    # "//foo/..." only matches packages with rules, but "//foo/...:*" also
    # matches each package's BUILD file.
    # TODO(https://fxbug.dev/564574581): This misses edits in other packages,
    # e.g. to an `fx_package()`'s `test_components` defined in a different
    # BUILD file than its `fx_test()`.
    buildfiles_args = sorted(
        {
            f"{pattern}:*" if pattern.endswith("/...") else pattern
            for suite in suites
            for pattern in suite.tests
        }
    )
    kinds = "|".join(_RuleKind)
    with tempfile.NamedTemporaryFile(mode="w") as query_file:
        query_file.write(
            f'kind("^({kinds}) rule$", {_set_expr(patterns)}) + '
            f"buildfiles({_set_expr(buildfiles_args)})"
        )
        query_file.flush()
        # IMPORTANT: Do not use --keep_going, because a broken BUILD file or a
        # pattern that matches no package must fail `fx gen`, rather than
        # silently drop tests.
        ret = bazel_launcher.run_query(
            "query",
            [
                "--output=streamed_jsonproto",
                "--proto:output_rule_attrs=tags",
                "--proto:rule_inputs_and_outputs=false",
                f"--query_file={query_file.name}",
            ],
            False,
        )
    if ret.returncode != 0:
        raise RuntimeError(f"Failed to run bazel query: {ret.stderr}")

    kind_by_label: dict[str, str] = {}
    manual_tests: set[str] = set()
    needs_assembly_tests: set[str] = set()
    e2e_tests: set[str] = set()
    build_files: dict[str, Path] = {}
    for line in ret.stdout.splitlines():
        if not line.strip():
            continue
        target = json.loads(line)
        if (source_file := target.get("sourceFile")) is not None:
            # `buildfiles()` also returns the .bzl files that each BUILD file
            # loads, and the BUILD files of the packages (including external
            # ones) that those .bzl files live in.
            label = normalize_label(source_file["name"])
            package, _, name = label.partition(":")
            if package == "//" and name == "BUILD.bazel":
                # The workspace's top-level BUILD.bazel is a symlink.
                build_files[package] = workspace_utils.TOPLEVEL_BUILD_FILE
            elif package.startswith("//") and name in ("BUILD.bazel", "BUILD"):
                build_files[package] = Path(package.removeprefix("//")) / name
            continue
        rule = target["rule"]
        label = normalize_label(rule["name"])
        kind_by_label[label] = rule["ruleClass"]
        for attr in rule.get("attribute", []):
            if attr["name"] == "tags":
                tags = attr.get("stringListValue", [])
                if "manual" in tags:
                    manual_tests.add(label)
                if _NEEDS_ASSEMBLY_TAG in tags:
                    needs_assembly_tests.add(label)
                if _E2E_TAG in tags:
                    e2e_tests.add(label)
    return _DiscoveryQueryResult(
        kind_by_label,
        manual_tests,
        needs_assembly_tests,
        e2e_tests,
        build_files,
    )


def _build_files_covered(
    suites: Collection[_GNBazelTestSuite], build_files: Mapping[str, Path]
) -> Collection[Path]:
    """Return the BUILD files of the packages that some suite covers.

    A suite covers the packages that its `tests` entries match, except those
    under its recursive `exclude_tests` patterns.
    """
    packages_by_pattern: dict[str, set[str]] = {}
    for package in build_files:
        for pattern in _recursive_patterns_covering(package):
            packages_by_pattern.setdefault(pattern, set()).add(package)

    covered: set[str] = set()
    for suite in suites:
        suite_packages: set[str] = set()
        for pattern in suite.tests:
            if pattern.endswith("/..."):
                suite_packages |= packages_by_pattern.get(pattern, set())
            else:
                suite_packages.add(_package_of(pattern))
        for pattern in suite.exclude_tests:
            # Excluding one test doesn't stop its package from having others.
            if pattern.endswith("/..."):
                suite_packages -= packages_by_pattern.get(pattern, set())
        covered |= suite_packages
    return tuple(
        path for package, path in build_files.items() if package in covered
    )


def _check_not_test_suite(
    pattern: str, gn_label: str, kind_by_label: Mapping[str, str]
) -> None:
    if kind_by_label.get(pattern) == _RuleKind.TEST_SUITE:
        package = _package_of(pattern)
        recursive = "//..." if package == "//" else f"{package}/..."
        raise RuntimeError(
            f"{pattern} (listed by {gn_label}) is a test_suite(); list "
            f"{recursive} or the individual tests instead."
        )


def _test_kind_of(label: str, query: _DiscoveryQueryResult) -> _TestKind:
    """Return the `_TestKind` of a discovered test label."""
    rule_kind = query.kind_by_label[label]
    if rule_kind == _RuleKind.BOOTFS_TEST:
        return _TestKind.BOOTFS
    if rule_kind == _RuleKind.DEVICE_TEST:
        return _TestKind.DEVICE
    if rule_kind == _RuleKind.HOST_TEST:
        if label in query.e2e_tests:
            return _TestKind.E2E
        return _TestKind.HOST
    raise AssertionError(f"Unexpected rule kind {rule_kind!r} for {label}")


def _resolve_suite_tests(
    suite: _GNBazelTestSuite,
    tests_by_pattern: Mapping[str, Set[str]],
    query: _DiscoveryQueryResult,
) -> Sequence[str]:
    """Return the tests that `suite.tests` match, minus `suite.exclude_tests`.

    Raises:
        RuntimeError: An entry is a `test_suite()` label or matches no tests.
    """
    matches_by_pattern: dict[str, set[str]] = {}
    allowed_kinds = frozenset(suite.test_kinds)
    for pattern in suite.tests:
        _check_not_test_suite(pattern, suite.gn_label, query.kind_by_label)
        # Like `bazel test`, a recursive pattern skips "manual" tests, but
        # listing one explicitly includes it.
        skip_manual = pattern.endswith("/...")
        matches_by_pattern[pattern] = {
            label
            for label in tests_by_pattern.get(pattern, ())
            if (label not in query.manual_tests or not skip_manual)
            and _test_kind_of(label, query) in allowed_kinds
        }
    candidates = set().union(*matches_by_pattern.values())
    if suite.test_kinds != _DEFAULT_TEST_KINDS:
        names = ", ".join(suite.test_kinds)
        kinds_suffix = f" for test_kinds [{names}]"
    else:
        kinds_suffix = ""
    excluded: set[str] = set()
    for pattern in suite.exclude_tests:
        _check_not_test_suite(pattern, suite.gn_label, query.kind_by_label)
        # Only tests that `tests` matched count, so that a stale exclusion
        # fails like a stale `tests` entry.
        excluded_matches = tests_by_pattern.get(pattern, set()) & candidates
        if not excluded_matches:
            raise RuntimeError(
                f"Excluded Bazel test pattern '{pattern}' in "
                f"{suite.gn_label}{kinds_suffix} matched none of the suite's "
                "tests."
            )
        excluded |= excluded_matches
    for pattern, matches in matches_by_pattern.items():
        if not matches - excluded:
            hint = ""
            if (
                not matches
                and _TestKind.E2E not in allowed_kinds
                and any(
                    (
                        label not in query.manual_tests
                        or not pattern.endswith("/...")
                    )
                    and _test_kind_of(label, query) == _TestKind.E2E
                    for label in tests_by_pattern.get(pattern, ())
                )
            ):
                hint = ' (E2E tests require "e2e" in test_kinds)'
            raise RuntimeError(
                f"Bazel test pattern '{pattern}' in "
                f"{suite.gn_label}{kinds_suffix} matched no tests{hint}."
            )
    return tuple(sorted(candidates - excluded))


def _discover_tests(
    bazel_launcher: BazelLauncher, suites: Collection[_GNBazelTestSuite]
) -> _DiscoveredTests:
    """Find the leaf tests that each suite's patterns match.

    This runs one unconfigured `bazel query` for all suites, rather than a
    `cquery`, because configuring every target under a pattern fails on
    packages whose `@gn_targets` inputs aren't part of this build. The
    `host_test` and `fx_test` results are configured later, as leaf labels.
    """
    if not suites:
        return _DiscoveredTests(
            tests_by_suite={},
            kind_by_label={},
            needs_assembly_tests=set(),
            build_files=(),
        )

    # The same `bazel_test_suite()` can appear several times, e.g. once per
    # product bundle group that includes it. Sorting keeps errors about the
    # first bad suite deterministic.
    unique_suites = sorted(set(suites))
    for suite in unique_suites:
        for pattern in (*suite.tests, *suite.exclude_tests):
            _validate_test_pattern(pattern, suite.gn_label)
    query = _run_discovery_query(bazel_launcher, unique_suites)

    # The query also returns the `test_suite()`s under each pattern, so that
    # listing one can be rejected. Patterns don't expand them, so a pattern
    # only covers the tests under its own directory, even if a suite there
    # lists tests from elsewhere.
    kind_by_label = {
        label: kind
        for label, kind in query.kind_by_label.items()
        if kind != _RuleKind.TEST_SUITE
    }
    tests_by_pattern = _index_by_pattern(kind_by_label.keys())
    return _DiscoveredTests(
        tests_by_suite={
            suite: _resolve_suite_tests(suite, tests_by_pattern, query)
            for suite in unique_suites
        },
        kind_by_label=kind_by_label,
        needs_assembly_tests=query.needs_assembly_tests,
        build_files=_build_files_covered(unique_suites, query.build_files),
    )


def generate_tests_json(
    bazel_paths: BazelPaths,
    command_runner: build_utils.CommandRunner | None = None,
    quiet: bool = True,
    product_bundle_groups: Sequence[ProductBundleGroupBazelInputs] = (),
) -> BazelTestsJson:
    """Generate tests.json entries corresponding to all Bazel test targets.

    Args:
        bazel_paths: The BazelPaths object to use for path resolution.
        command_runner: An optional CommandRunner instance.
        quiet: Whether to print status updates.
        product_bundle_groups: The Bazel tests of each
            `product_bundle_test_group()`.

    Returns:
        The host and device tests.json entries.
    """
    if not command_runner:
        command_runner = build_utils.CommandRunner()

    # `fx build --fuchsia_platform <label>` and `fx build --host <label>` run
    # `bazel build` outside of Ninja and override @gn_targets with
    # `tests_json.gn_targets` (see tools/devshell/build), so it has to exist
    # with real directory globs even if the GN graph has no Bazel tests.
    #
    # Point the workspace's `@gn_targets` symlink at a separate
    # `tests_json_query.gn_targets` directory whose `output_directory`
    # filegroups are always empty, matching a clean build where Ninja has not
    # run yet. Leaving the symlink pointed there keeps @gn_targets consistent
    # across the discovery query, host and device cqueries, consecutive
    # regenerations, and `affected_tests.py` (which also runs before Ninja).
    (
        manifests,
        has_assembly_host_tests_action,
    ) = _read_tests_json_gn_targets_manifests(bazel_paths)
    entries = workspace_utils.merge_gn_target_manifests(manifests)
    _write_target_tests_gn_targets_dir(bazel_paths, entries=entries)
    query_gn_targets_dir = _write_target_tests_gn_targets_dir(
        bazel_paths,
        entries=entries,
        dir_name="tests_json_query.gn_targets",
        empty_output_directories=True,
    )
    bazel_action_utils.update_gn_targets_symlink(
        bazel_paths, query_gn_targets_dir
    )

    # Every suite in `ungrouped_bazel_tests.json` is also in
    # `bazel_tests_to_build.json`, which walks the same roots without stopping
    # at `tests_barrier`.
    ungrouped_suites = _load_gn_bazel_test_suites(
        bazel_paths.ninja_build_dir / "ungrouped_bazel_tests.json"
    )
    built_suites = _load_gn_bazel_test_suites(
        bazel_paths.ninja_build_dir / "bazel_tests_to_build.json"
    )
    # For each product bundle group, the suites found by walking its
    # `target_tests` and by walking its `host_tests`.
    pb_suites = tuple(
        (
            _load_gn_bazel_test_suites(pb.target_tests_file)
            if pb.target_tests_file is not None
            else (),
            _load_gn_bazel_test_suites(pb.host_tests_file)
            if pb.host_tests_file is not None
            else (),
        )
        for pb in product_bundle_groups
    )
    all_suites = [*ungrouped_suites, *built_suites]
    for target_suites, host_suites in pb_suites:
        all_suites += [*target_suites, *host_suites]
    discovered = _discover_tests(
        BazelLauncher(bazel_paths.launcher, runner=command_runner), all_suites
    )

    def tests_of_kind(
        suites: Sequence[_GNBazelTestSuite], kinds: Collection[_RuleKind]
    ) -> Sequence[str]:
        return tuple(
            sorted(
                {
                    test
                    for suite in suites
                    for test in discovered.tests_by_suite[suite]
                    if discovered.kind_by_label[test] in kinds
                }
            )
        )

    # Walking a group's `target_tests` only finds its device tests, and
    # walking its `host_tests` only finds its host tests, so that a
    # `bazel_test_suite()` with both doesn't add host tests to every product
    # bundle group that runs its device tests. E2E host tests are the
    # exception: they run against a product bundle, so a group's
    # `target_tests` claims them too (see below).
    pb_host_tests = tuple(
        tests_of_kind(host_suites, (_RuleKind.HOST_TEST,))
        for _, host_suites in pb_suites
    )
    pb_target_host_tests = tuple(
        tests_of_kind(target_suites, (_RuleKind.HOST_TEST,))
        for target_suites, _ in pb_suites
    )
    pb_device_tests = tuple(
        tests_of_kind(target_suites, _DEVICE_TEST_KINDS)
        for target_suites, _ in pb_suites
    )
    ungrouped_host_tests = set(
        tests_of_kind(ungrouped_suites, (_RuleKind.HOST_TEST,))
    )

    built_host_tests = {
        *tests_of_kind(built_suites, (_RuleKind.HOST_TEST,)),
        *(test for tests in pb_host_tests for test in tests),
    }
    # Host tests that are only found in a group's `target_tests`, which only
    # claims E2E host tests. They're queried to tell, but other ones don't
    # run.
    target_only_host_tests = {
        test for tests in pb_target_host_tests for test in tests
    } - built_host_tests
    discovered_host_tests = sorted(built_host_tests | target_only_host_tests)
    # Check this before running `cquery`: without //build/bazel/assembly_host_tests,
    # @gn_targets lacks the board and assembly inputs that these tests depend
    # on, so `cquery` would fail with an obscure "no such package" error.
    if assembly_host_tests := sorted(
        set(discovered_host_tests) & discovered.needs_assembly_tests
    ):
        if not has_assembly_host_tests_action:
            tests_list = "\n".join(f"  - {t}" for t in assembly_host_tests)
            raise RuntimeError(
                "These Bazel tests need Fuchsia assembly inputs, which are only "
                "available in builds with a board (where "
                "//build/bazel/assembly_host_tests is defined):\n"
                f"{tests_list}"
            )
    host_tests_by_label, host_inputs = _generate_host_tests_json(
        bazel_paths,
        command_runner,
        quiet,
        discovered_tests=discovered_host_tests,
        needs_assembly_tests=discovered.needs_assembly_tests,
    )
    # E2E host tests drive a Fuchsia device, which only the host cquery can
    # tell (from their device environments), not the rule kind.
    e2e_host_tests = {
        label
        for label, test in host_tests_by_label.items()
        if test["expects_ssh"]
    }

    # Other host tests don't run against a product bundle, so every one
    # that's built is ungrouped, unless a product bundle group's `host_tests`
    # claims it. Then it only runs through that group, e.g. not at all if the
    # group is `build_only`, unless it's also found outside every group.
    #
    # E2E host tests are routed like device tests instead: they're only
    # ungrouped if they're found outside every `tests_barrier`, and a group's
    # `host_tests` or `target_tests` claims them. Ones that are only behind a
    # `tests_barrier` (e.g. in
    # //bundles/buildbot/fuchsia:additional_build_targets) are only built.
    grouped_host_tests = {
        test for tests in pb_host_tests for test in tests
    } - ungrouped_host_tests
    not_ungrouped_host_tests = grouped_host_tests | target_only_host_tests
    host_tests_json = [
        test
        for label, test in host_tests_by_label.items()
        if (
            label in ungrouped_host_tests
            if label in e2e_host_tests
            else label not in not_ungrouped_host_tests
        )
    ]
    pb_group_host_tests = tuple(
        sorted(
            {
                *host_tests,
                *(test for test in target_host_tests if test in e2e_host_tests),
            }
        )
        for host_tests, target_host_tests in zip(
            pb_host_tests, pb_target_host_tests, strict=True
        )
    )
    device_tests = _generate_device_tests_json(
        bazel_paths,
        command_runner,
        quiet,
        ungrouped_tests=tests_of_kind(ungrouped_suites, _DEVICE_TEST_KINDS),
        built_tests=sorted(
            {
                *tests_of_kind(built_suites, _DEVICE_TEST_KINDS),
                *(test for tests in pb_device_tests for test in tests),
            }
        ),
        group_tests=pb_device_tests,
    )
    return BazelTestsJson(
        tests=host_tests_json + device_tests.tests,
        product_bundle_tests=[
            device_group_tests
            + [
                copy.deepcopy(host_tests_by_label[test])
                for test in host_tests
                # Incompatible host tests are skipped, like device tests.
                if test in host_tests_by_label
            ]
            for device_group_tests, host_tests in zip(
                device_tests.product_bundle_tests,
                pb_group_host_tests,
                strict=True,
            )
        ],
        inputs=host_inputs
        | device_tests.inputs
        | {bazel_paths.fuchsia_dir / f for f in discovered.build_files},
    )


def _execroot_path_to_ninja_path(bazel_paths: BazelPaths, path: str) -> str:
    """Convert a path relative to the Bazel execroot to one relative to the Ninja build directory."""
    return os.path.relpath(
        bazel_paths.execroot / path, bazel_paths.ninja_build_dir
    )


# LINT.IfChange(debug_symbols)
def _debug_manifest_entry(
    bazel_paths: BazelPaths,
    label: str,
    cpu: str,
    os_val: str,
    unstripped_binary_execroot_path: str,
) -> dict[str, str]:
    """Create a debug manifest entry for a Bazel test binary.

    This is a simple wrapper function to avoid nested IFTTT.
    """
    return {
        "cpu": cpu,
        "debug": _execroot_path_to_ninja_path(
            bazel_paths, unstripped_binary_execroot_path
        ),
        "label": label,
        "os": os_val.lower(),
    }


# LINT.ThenChange(//BUILD.gn:debug_symbols)


class StarlarkCqueryError(RuntimeError):
    """A `cquery --output=starlark` invocation failed."""

    def __init__(self, stderr: str) -> None:
        super().__init__(f"Failed to run bazel query: {stderr}")
        self.stderr = stderr


def _check_starlark_cquery_result(ret: build_utils.CommandResult) -> None:
    """Raise if a `cquery --output=starlark` invocation failed.

    When the Starlark output function fails for a target (e.g. because it
    reads a provider field that wasn't set), Bazel logs an error, emits no
    output line for that target, and still exits 0. Without this check, such
    targets would silently disappear from tests.json.
    """
    if ret.returncode != 0 or "ERROR: Starlark evaluation error" in ret.stderr:
        raise StarlarkCqueryError(ret.stderr)


def _run_starlark_cquery(
    bazel_launcher: BazelLauncher,
    config_flag: str,
    starlark_input: Path,
    query_expr: str,
    extra_args: T.Sequence[str] = (),
) -> build_utils.CommandResult:
    """Run a `--output=starlark` cquery from a temp file and check its result.

    Args:
        bazel_launcher: The BazelLauncher to run the cquery with.
        config_flag: The `--config` flag to configure targets with, e.g.
            `--config=host`.
        starlark_input: The .cquery file that formats each target.
        query_expr: The query expression, e.g. `set(//src/foo:bar_test)`.
        extra_args: Other arguments to pass to the cquery.

    Returns:
        The result of the cquery.

    Raises:
        StarlarkCqueryError: The cquery or its output function failed.
    """
    with tempfile.NamedTemporaryFile(mode="w") as query_file:
        # Expressions can list hundreds or thousands of labels, so pass them
        # in a file to avoid hitting the command-line length limit.
        query_file.write(query_expr)
        query_file.flush()
        ret = bazel_launcher.run_query(
            "cquery",
            [
                config_flag,
                *extra_args,
                "--output=starlark",
                f"--starlark:file={starlark_input}",
                f"--query_file={query_file.name}",
            ],
            False,
        )
    _check_starlark_cquery_result(ret)
    return ret


def _normalize_jsonproto_label(label: str) -> str:
    normalized = normalize_label(label)
    # jsonproto/Starlark may emit external labels as "@@repo//..."; match "@repo//...".
    if normalized.startswith("@@"):
        return normalized[1:]
    return normalized


def _check_incompatible_tests(
    bazel_launcher: BazelLauncher,
    config_flag: str,
    test_kind_desc: str,
    expected_rule_classes: Collection[str],
    incompatible_targets: Set[str],
    extra_args: Sequence[str],
) -> tuple[Set[str], Set[str]]:
    """Return `(own_incompatible, wrong_rule_class)` for incompatible tests.

    Starlark cquery formatters cannot read `IncompatiblePlatformProvider` reasons
    or `target_compatible_with`, so when any test is incompatible, run a small
    `jsonproto` cquery over just those targets. A test is skipped only when its
    `ruleClass` is in `expected_rule_classes` and its resolved
    `target_compatible_with` contains `@platforms//:incompatible`. Wrong-kind
    tests are returned for the caller to report as missing test info, and tests
    incompatible due to a dependency (or another unsatisfied constraint) fail
    `fx gen`.
    """
    # Most builds have no incompatible tests, so return early and avoid running
    # a second Bazel invocation during `fx gen`.
    if not incompatible_targets:
        return set(), set()

    with tempfile.NamedTemporaryFile(mode="w") as query_file:
        query_file.write(f"set({' '.join(sorted(incompatible_targets))})")
        query_file.flush()
        ret = bazel_launcher.run_query(
            "cquery",
            [
                config_flag,
                *extra_args,
                "--output=jsonproto",
                f"--query_file={query_file.name}",
            ],
            False,
        )
    if ret.returncode != 0:
        raise RuntimeError(f"Failed to run bazel cquery: {ret.stderr}")

    rules_by_label: dict[str, tuple[str, Sequence[str]]] = {}
    for result in json.loads(ret.stdout).get("results", ()):
        rule = result.get("target", {}).get("rule")
        if not rule:
            continue
        name = _normalize_jsonproto_label(rule["name"])
        attrs = {a["name"]: a for a in rule.get("attribute", ())}
        constraints = tuple(
            _normalize_jsonproto_label(v)
            for v in (
                attrs.get("target_compatible_with", {}).get("stringListValue")
                or ()
            )
        )
        rules_by_label[name] = (rule["ruleClass"], constraints)

    own_incompatible: set[str] = set()
    dep_incompatible: set[str] = set()
    wrong_rule_class: set[str] = set()
    for label in sorted(incompatible_targets):
        if (
            rule_info := rules_by_label.get(_normalize_jsonproto_label(label))
        ) is None:
            raise RuntimeError(
                f"Incompatible target '{label}' missing from cquery jsonproto results"
            )
        rule_class, target_constraints = rule_info
        if rule_class not in expected_rule_classes:
            wrong_rule_class.add(label)
        elif "@platforms//:incompatible" in target_constraints:
            own_incompatible.add(label)
        else:
            dep_incompatible.add(label)

    if dep_incompatible:
        targets_list = "\n".join(f"  - {t}" for t in sorted(dep_incompatible))
        raise RuntimeError(
            f"The following {test_kind_desc} test targets are incompatible with the target platform "
            "due to an incompatible dependency (or a constraint other than `@platforms//:incompatible`):\n"
            f"{targets_list}"
        )
    return own_incompatible, wrong_rule_class


def _write_bazel_targets_file(path: Path, labels: Sequence[str]) -> None:
    """Write the Bazel labels that a test `bazel_action()` builds, one per line.

    These files are the `extra_bazel_targets_file`s of
    //build/bazel/host_tests, //build/bazel/assembly_host_tests, and
    //build/bazel/target_tests.
    """
    # The file is an input of the action's depfile, so rewriting it with the
    # same contents would rerun the action on the `fx build` after every
    # `regenerator.py` run.
    write_file_if_changed(path, "".join(f"{label}\n" for label in labels))


def _generate_host_tests_json(
    bazel_paths: BazelPaths,
    command_runner: build_utils.CommandRunner | None = None,
    quiet: bool = True,
    *,
    discovered_tests: Sequence[str],
    needs_assembly_tests: Set[str] = frozenset(),
) -> tuple[Mapping[str, TestSpec], set[Path]]:
    """Generate tests.json entries for all Bazel host test targets.

    Args:
        bazel_paths: The BazelPaths object to use for path resolution.
        command_runner: An optional CommandRunner instance.
        quiet: Whether to print status updates.
        discovered_tests: `host_test()` labels found by `_discover_tests()`.
        needs_assembly_tests: Labels tagged `_NEEDS_ASSEMBLY_TAG`, which are
            written to `bazel_assembly_host_test_targets.txt` for
            //build/bazel/assembly_host_tests rather than to
            `bazel_host_test_targets.txt`.

    Returns:
        A pair of two values which are:

        - The tests.json entry of each Bazel host test in `discovered_tests`,
          keyed by normalized label.

        - A set of input paths, whose changes would require a regeneration of
          the tests.json file.
    """
    if not command_runner:
        command_runner = build_utils.CommandRunner()

    bazel_launcher = BazelLauncher(bazel_paths.launcher, runner=command_runner)
    starlark_input = _SCRIPT_DIR / "../starlark/FuchsiaHostTestInfo.cquery"

    # LINT.IfChange(bazel_host_tests_debug_symbols_json)
    bazel_host_tests_debug_manifest = (
        bazel_paths.ninja_build_dir / "bazel_host_tests.debug_symbols.json"
    )
    # LINT.ThenChange(//build/bazel/scripts/copy_bazel_debug_symbols.py:bazel_host_tests_debug_symbols_json)

    # Guarantee this file exists on disk even when no Bazel host tests are
    # discovered so local `copy_bazel_debug_symbols.py` invocations (e.g.
    # `fx coverage`) do not fail.
    bazel_host_tests_debug_manifest.write_text("[]\n")

    targets = list(discovered_tests)
    host_targets_file = bazel_paths.ninja_build_dir / _HOST_TEST_TARGETS_FILE
    assembly_host_targets_file = (
        bazel_paths.ninja_build_dir / _ASSEMBLY_HOST_TEST_TARGETS_FILE
    )
    if not targets:
        _write_bazel_targets_file(host_targets_file, ())
        _write_bazel_targets_file(assembly_host_targets_file, ())
        # Skip running `bazel cquery` to get the full list of tests if no Bazel
        # host tests are included in the build graph, to save time on regen.
        return {}, {starlark_input}

    if not quiet:
        print(
            f"Running Bazel cquery to populate `tests.json` because there are Bazel host tests "
            f"({len(targets)} target{'' if len(targets) == 1 else 's'}) in your GN graph."
        )
    # Match the configuration-affecting RBE `--config` flags passed by
    # `fx build` (e.g. `--define=EXECUTOR=remote` via `_remote_analysis`)
    # without activating RBE transport or auth flags, so `cquery` preserves
    # Skyframe analysis and `ST-<hash>` output paths while staying offline/ADC-free.
    rbe_config_args = (
        bazel_action_utils.BazelRbeSettings.analysis_config_args_for_build_dir(
            bazel_paths.ninja_build_dir
        )
    )
    ret = _run_starlark_cquery(
        bazel_launcher,
        "--config=host",
        starlark_input,
        _set_expr(targets),
        extra_args=rbe_config_args,
    )

    (
        tests_by_label,
        host_test_debug_manifests,
        targets_missing_test_info,
        incompatible_targets,
    ) = _parse_host_cquery_output(bazel_paths, ret.stdout)
    own_incompatible, wrong_kind_targets = _check_incompatible_tests(
        bazel_launcher,
        "--config=host",
        "host",
        (_RuleKind.HOST_TEST,),
        incompatible_targets,
        extra_args=rbe_config_args,
    )
    targets_missing_test_info |= wrong_kind_targets
    # `bazel build` fails on an incompatible test that's listed explicitly,
    # unlike one that a `test_suite()` expands to.
    compatible_targets = [
        t for t in targets if normalize_label(t) not in own_incompatible
    ]
    normalized_needs_assembly = {
        normalize_label(t) for t in needs_assembly_tests
    }
    assembly_host_targets = [
        t
        for t in compatible_targets
        if normalize_label(t) in normalized_needs_assembly
    ]
    _write_bazel_targets_file(
        host_targets_file,
        [
            t
            for t in compatible_targets
            if normalize_label(t) not in normalized_needs_assembly
        ],
    )
    _write_bazel_targets_file(assembly_host_targets_file, assembly_host_targets)

    # Write out the debug_symbols.json manifest for all Bazel host tests
    # so `copy_bazel_debug_symbols.py` can populate `$BUILD_DIR/.build-id/`
    # for local workflows (e.g. `fx coverage`).
    bazel_host_tests_debug_manifest.write_text(
        json.dumps(host_test_debug_manifests, indent=2) + "\n"
    )

    if targets_missing_test_info:
        if len(targets_missing_test_info) == 1:
            raise RuntimeError(
                f"Bazel host test target '{next(iter(targets_missing_test_info))}' "
                f"does not provide FuchsiaHostTestInfo. "
                f"Wrap it with host_cc_test(), host_go_test(), host_rustc_test(), host_py_test(), or host_test()."
            )
        else:
            targets_list = "\n".join(
                f"  - {t}" for t in sorted(targets_missing_test_info)
            )
            raise RuntimeError(
                f"The following Bazel host test targets do not provide "
                f"FuchsiaHostTestInfo:\n{targets_list}\n"
                f"Wrap them with host_cc_test(), host_go_test(), host_rustc_test(), host_py_test(), or host_test()."
            )

    return tests_by_label, {starlark_input}


def _parse_host_cquery_output(
    bazel_paths: BazelPaths, stdout: str
) -> tuple[Mapping[str, TestSpec], list[dict[str, str]], set[str], set[str]]:
    """Parse the output of a host `cquery` using FuchsiaHostTestInfo.cquery.

    Returns:
        The tests.json entries keyed by the normalized label of the target
        that the cquery ran on, the debug symbol manifest entries, the labels
        of test targets that don't provide FuchsiaHostTestInfo, and the labels
        of targets marked incompatible with the host platform.
    """
    target_cpu = "x64"
    args_json_path = bazel_paths.ninja_build_dir / "args.json"
    if args_json_path.exists():
        args_json = json.loads(args_json_path.read_text())
        if "target_cpu" in args_json:
            target_cpu = args_json["target_cpu"]

    tests_by_label: dict[str, TestSpec] = {}
    host_test_debug_manifests: list[dict[str, str]] = []
    targets_missing_test_info: set[str] = set()
    incompatible_targets: set[str] = set()

    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue

        # The line is a JSON-encoded object that follows the tests.json schema with
        # the following exceptions:
        #  - The 'bazel_execroot_path' and 'bazel_execroot_runtime_deps_path' fields
        #    are present instead of 'path' and 'runtime_deps_path', and they contain
        #    paths relative to the Bazel execroot instead of the Ninja build directory.
        cquery_test = json.loads(line)

        if cquery_test.get("incompatible"):
            incompatible_targets.add(
                normalize_label(cquery_test.get("label", "unknown"))
            )
            continue

        if "error" in cquery_test:
            if cquery_test["error"] != "missing_fuchsia_host_test_info":
                raise RuntimeError(
                    f"Unexpected error in cquery output: {cquery_test}"
                )
            targets_missing_test_info.add(
                normalize_label(cquery_test.get("label", "unknown"))
            )
            continue

        # LINT.IfChange(cquery_output_schema)
        label = cquery_test["label"]
        cpu_map = {"x86_64": "x64", "aarch64": "arm64"}
        cpu = cpu_map.get(cquery_test["cpu"], cquery_test["cpu"])
        os_val = (
            cquery_test["os"].capitalize() if cquery_test["os"] else "Linux"
        )

        test_spec: TestSpec = {
            "environments": [],
            "expects_ssh": False,
            "test": {
                "name": normalize_label(label),
                "label": label,
                # The source label indicates the location in the tree of the
                # source code. For labels in the main workspace, ensure they
                # start with "//".
                "source_label": normalize_label(label),
                "path": _execroot_path_to_ninja_path(
                    bazel_paths, cquery_test["launcher_execroot_path"]
                ),
                "runtime_deps": _execroot_path_to_ninja_path(
                    bazel_paths, cquery_test["runtime_deps_json_execroot_path"]
                ),
                "os": cquery_test["os"],
                "cpu": cquery_test["cpu"],
            },
        }

        if environments := cquery_test.get("environments"):
            # The test's own environments, like a GN host test with
            # `environments`. An end-to-end test that drives a Fuchsia device
            # lists device environments (and sets `expects_ssh`) and runs
            # against `product_bundle`, or the build's default product bundle.
            # It must not also get the default host environment, where there's
            # no device. A host-only test can list custom host environments
            # instead, e.g. with tags or a service account.
            test_spec["environments"] = list(environments)
            test_spec["expects_ssh"] = bool(cquery_test["expects_ssh"])
            if product_bundle := cquery_test.get("product_bundle"):
                test_spec["product_bundle"] = product_bundle
        elif target_cpu == "x64":
            # Only run host tests in infra on x64, because most host tests are
            # for host tools that never need to run on arm64, so it would be
            # wasteful to run them on arm64.
            # TODO(https://fxbug.dev/542710387): Make this more flexible to
            # support running host tests on arm64 on an opt-in basis.
            test_spec["environments"].append(
                {"dimensions": {"os": os_val, "cpu": cpu}}
            )

        if cquery_test["list_cases_argument"]:
            assert isinstance(test_spec["test"], dict)  # make mypy happy
            test_spec["test"]["list_cases_argument"] = cquery_test[
                "list_cases_argument"
            ]

        for field in ("timeout_secs", "skipped_test_exit_code"):
            if (value := cquery_test.get(field)) is not None and value > 0:
                assert isinstance(test_spec["test"], dict)  # make mypy happy
                test_spec["test"][field] = value

        if cquery_test.get("unstripped_binary_execroot_path"):
            host_test_debug_manifests.append(
                _debug_manifest_entry(
                    bazel_paths,
                    label,
                    cpu,
                    os_val,
                    cquery_test["unstripped_binary_execroot_path"],
                )
            )

        # Key by the target's own label, which the caller knows, rather than
        # `test_label`, which can differ (e.g. for select()ed aliases).
        tests_by_label[
            normalize_label(cquery_test.get("target_label", label))
        ] = test_spec
        # LINT.ThenChange(//build/bazel/starlark/FuchsiaHostTestInfo.cquery:cquery_output_schema)

    return (
        tests_by_label,
        host_test_debug_manifests,
        targets_missing_test_info,
        incompatible_targets,
    )


def _generate_device_tests_json(
    bazel_paths: BazelPaths,
    command_runner: build_utils.CommandRunner,
    quiet: bool = True,
    *,
    ungrouped_tests: Sequence[str],
    built_tests: Sequence[str],
    group_tests: Sequence[Sequence[str]],
) -> BazelTestsJson:
    """Generate tests.json entries for all Bazel fx_test() and fx_bootfs_test() targets.

    Also writes `bazel_test_packages.list`, which enumerates the package
    manifests that must be published before the tests can run.

    Args:
        bazel_paths: The BazelPaths object to use for path resolution.
        command_runner: The CommandRunner instance to run `bazel` with.
        quiet: Whether to print status updates.
        ungrouped_tests: `fx_test()` labels found by `_discover_tests()` that
            aren't behind a `tests_barrier`.
        built_tests: All `fx_test()` labels found by `_discover_tests()`,
            including those behind a `tests_barrier`.
        group_tests: For each `product_bundle_test_group()`, the `fx_test()`
            labels that `_discover_tests()` found for it.

    Returns:
        The device tests.json entries (one per test component for `fx_test()`,
        or one per target for `fx_bootfs_test()`).
    """
    bazel_launcher = BazelLauncher(bazel_paths.launcher, runner=command_runner)
    starlark_input = _SCRIPT_DIR / "../starlark/FuchsiaTestInfo.cquery"

    targets = list(built_tests)
    target_targets_file = (
        bazel_paths.ninja_build_dir / _TARGET_TEST_TARGETS_FILE
    )

    # LINT.IfChange(bazel_device_tests_debug_symbols_json)
    bazel_device_tests_debug_manifest = (
        bazel_paths.ninja_build_dir / "bazel_device_tests.debug_symbols.json"
    )
    # LINT.ThenChange(//build/bazel/scripts/copy_bazel_debug_symbols.py:bazel_device_tests_debug_symbols_json)

    if not targets:
        _write_bazel_targets_file(target_targets_file, ())
        # Skip running `bazel cquery` to get the full list of tests if no Bazel
        # device tests are included in the build graph, to save time on regen.
        bazel_device_tests_debug_manifest.write_text("[]\n")
        write_bazel_test_packages_list(bazel_paths.ninja_build_dir, [])
        return BazelTestsJson(
            tests=[],
            product_bundle_tests=[[] for _ in group_tests],
            inputs={starlark_input},
        )

    if not quiet:
        print(
            f"Running Bazel cquery to populate `tests.json` because there are Bazel device "
            f"tests ({len(targets)} target{'' if len(targets) == 1 else 's'}) "
            f"in your GN graph."
        )

    rbe_config_args = (
        bazel_action_utils.BazelRbeSettings.analysis_config_args_for_build_dir(
            bazel_paths.ninja_build_dir
        )
    )
    ret = _run_starlark_cquery(
        bazel_launcher,
        "--config=fuchsia_platform",
        starlark_input,
        _set_expr(targets),
        extra_args=rbe_config_args,
    )

    (
        tests_by_label,
        package_manifests,
        targets_missing_test_info,
        incompatible_targets,
        device_test_debug_manifests,
    ) = _parse_device_cquery_output(bazel_paths, ret.stdout)
    skipped_incompatible_labels, wrong_kind_targets = _check_incompatible_tests(
        bazel_launcher,
        "--config=fuchsia_platform",
        "device",
        _DEVICE_TEST_KINDS,
        incompatible_targets,
        extra_args=rbe_config_args,
    )
    targets_missing_test_info |= wrong_kind_targets
    # `bazel build` fails on an incompatible test that's listed explicitly,
    # unlike one that a `test_suite()` expands to.
    _write_bazel_targets_file(
        target_targets_file,
        [
            t
            for t in targets
            if normalize_label(t) not in skipped_incompatible_labels
        ],
    )
    if targets_missing_test_info:
        targets_list = "\n".join(
            f"  - {t}" for t in sorted(targets_missing_test_info)
        )
        raise RuntimeError(
            f"The following Bazel device test targets do not provide FuchsiaTestInfo:\n"
            f"{targets_list}\n"
            f"Wrap them with fx_test() or fx_bootfs_test()."
        )

    bazel_device_tests_debug_manifest.write_text(
        json.dumps(device_test_debug_manifests, indent=2) + "\n"
    )

    write_bazel_test_packages_list(
        bazel_paths.ninja_build_dir, sorted(set(package_manifests))
    )

    def select_tests(labels: set[str]) -> list[TestSpec]:
        # Keep the cquery's order. Return independent copies per group so
        # in-place mutation of test entries by `build_tests_json.py` (for
        # environment resolution and product_bundle_name suffixing) does not
        # bleed across groups.
        return [
            copy.deepcopy(test)
            for label, tests in tests_by_label.items()
            if label in labels
            for test in tests
        ]

    return BazelTestsJson(
        tests=select_tests(set(ungrouped_tests)),
        product_bundle_tests=[
            select_tests(set(tests)) for tests in group_tests
        ],
        inputs={starlark_input},
    )


# LINT.IfChange(device_cquery_output_schema)
def _make_device_test_spec(
    cquery_test: Mapping[str, T.Any],
    test_entry: Mapping[str, T.Any],
    *,
    expects_ssh: bool,
) -> TestSpec:
    """Build a top-level tests.json entry wrapping a device `test` object."""
    test_dict: TestSpec = {
        "expects_ssh": expects_ssh,
        "test": dict(test_entry),
    }
    if cquery_test.get("build_only"):
        test_dict["build_only"] = True
    else:
        # Unlike the host path above, no CPU remapping is needed here:
        # `CurrentPlatformInfo` already reports Fuchsia's names (x64, arm64,
        # riscv64) rather than Bazel's (k8, aarch64).
        #
        # An empty `environments` list means build_tests_json.py fills in
        # this build's default environments.
        test_dict["environments"] = list(cquery_test.get("environments", []))
    return test_dict


def _bootfs_test_specs(
    cquery_test: Mapping[str, T.Any],
    label: str,
    normalized_label: str,
) -> Sequence[TestSpec]:
    """Build tests.json entries for an `fx_bootfs_test()` target."""
    test_path = cquery_test["test_path"]
    test_entry: dict[str, T.Any] = {
        "build_rule": "bootfs_test",
        "cpu": cquery_test["cpu"],
        "label": label,
        "source_label": normalized_label,
        "name": test_path,
        "os": cquery_test["os"],
        "path": test_path,
        "log_settings": {"max_severity": "WARN"},
    }
    return (_make_device_test_spec(cquery_test, test_entry, expects_ssh=False),)


def _fx_test_specs(
    cquery_test: Mapping[str, T.Any],
    label: str,
    normalized_label: str,
) -> tuple[Sequence[TestSpec], tuple[str, ...]]:
    """Build tests.json entries and exported manifest paths for an `fx_test()` target."""
    # Point consumers at the copy of the package that //build/bazel/target_tests
    # exports to the Ninja build directory, rather than at the Bazel output
    # base, where a later Bazel invocation may delete its files.
    package_manifest = bazel_test_packages.export_path_for_manifest(
        cquery_test["package_manifest_execroot_path"]
    )
    dep_package_manifests = (
        bazel_test_packages.export_path_for_manifest(path)
        for path in cquery_test.get("package_dep_manifest_execroot_paths", ())
    )
    # `package_manifest` must stay first because `test_list_tool` reads
    # `package_manifests[0]` to inspect the test's own `meta.far`.
    exported_manifests = tuple(
        dict.fromkeys((package_manifest, *dep_package_manifests))
    )
    specs: list[TestSpec] = []
    for test_component in cquery_test["test_components"]:
        package_url = test_component["package_url"]
        test_entry: dict[str, T.Any] = {
            "build_rule": "fx_test",
            "cpu": cquery_test["cpu"],
            "label": label,
            # The source label indicates the location in the tree of the source
            # code. For labels in the main workspace, ensure they start with
            # "//".
            "source_label": normalized_label,
            "name": package_url,
            "os": cquery_test["os"],
            "package_url": package_url,
            "package_manifests": list(exported_manifests),
            # TODO(https://fxbug.dev/564574581): Support overriding other test
            # spec fields.
            "log_settings": {
                "max_severity": cquery_test.get("max_log_severity", "WARN")
            },
        }
        if cquery_test.get("min_log_severity"):
            test_entry["log_settings"]["min_severity"] = cquery_test[
                "min_log_severity"
            ]
        if test_component.get("realm"):
            test_entry["realm"] = test_component["realm"]
        if cquery_test.get("create_no_exception_channel"):
            test_entry["create_no_exception_channel"] = True
        if cquery_test.get("parallel"):
            test_entry["parallel"] = cquery_test["parallel"]
        if (
            timeout_secs := cquery_test.get("package_resolution_timeout_secs")
        ) is not None and timeout_secs > 0:
            test_entry["package_resolution_timeout_secs"] = timeout_secs
        specs.append(
            _make_device_test_spec(cquery_test, test_entry, expects_ssh=True)
        )
    return tuple(specs), exported_manifests


def _parse_device_cquery_output(
    bazel_paths: BazelPaths, stdout: str
) -> tuple[
    dict[str, Sequence[TestSpec]],
    list[str],
    set[str],
    set[str],
    list[dict[str, str]],
]:
    """Parse the output of a device `cquery` using FuchsiaTestInfo.cquery.

    Returns:
        The tests.json entries keyed by normalized test label (one entry per
        test component for `fx_test()`, or one entry for `fx_bootfs_test()`),
        the package manifests that must be published to run them, the labels of
        test targets that don't provide FuchsiaTestInfo, the labels of targets
        marked incompatible with the Fuchsia platform, and the debug manifest
        entries.
    """
    tests_by_label: dict[str, Sequence[TestSpec]] = {}
    package_manifests: list[str] = []
    targets_missing_test_info: set[str] = set()
    incompatible_targets: set[str] = set()
    device_test_debug_manifests: list[dict[str, str]] = []
    seen_unstripped_paths: set[str] = set()

    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue

        cquery_test = json.loads(line)

        if cquery_test.get("incompatible"):
            incompatible_targets.add(
                normalize_label(cquery_test.get("label", "unknown"))
            )
            continue

        if "error" in cquery_test:
            if cquery_test["error"] != "missing_fuchsia_test_info":
                raise RuntimeError(
                    f"Unexpected error in cquery output: {cquery_test}"
                )
            targets_missing_test_info.add(
                normalize_label(cquery_test.get("label", "unknown"))
            )
            continue

        label = cquery_test["label"]
        normalized_label = normalize_label(label)
        build_rule = cquery_test.get("build_rule", "fx_test")

        target_tests_json: Sequence[TestSpec]
        if build_rule == "bootfs_test":
            target_tests_json = _bootfs_test_specs(
                cquery_test, label, normalized_label
            )
        elif build_rule == "fx_test":
            target_tests_json, target_package_manifests = _fx_test_specs(
                cquery_test, label, normalized_label
            )
            package_manifests.extend(target_package_manifests)
        else:
            raise RuntimeError(
                f"Unexpected build_rule {build_rule!r} for {label}"
            )

        for unstripped_path in cquery_test.get(
            "unstripped_binary_execroot_paths", []
        ):
            if unstripped_path not in seen_unstripped_paths:
                seen_unstripped_paths.add(unstripped_path)
                device_test_debug_manifests.append(
                    _debug_manifest_entry(
                        bazel_paths,
                        label,
                        cquery_test["cpu"],
                        cquery_test["os"],
                        unstripped_path,
                    )
                )
        tests_by_label[normalized_label] = target_tests_json

    # LINT.ThenChange(//build/bazel/starlark/FuchsiaTestInfo.cquery:cquery_output_schema)
    return (
        tests_by_label,
        package_manifests,
        targets_missing_test_info,
        incompatible_targets,
        device_test_debug_manifests,
    )


def _run_test_info_cquery(
    bazel_launcher: BazelLauncher,
    config_flag: str,
    starlark_input: Path,
    query_expr: str,
    extra_args: T.Sequence[str],
) -> build_utils.CommandResult:
    """Like `_run_starlark_cquery()`, but for `discover_tests()`.

    Analysis errors in a test (e.g. a `fail()` in its BUILD file) are the
    user's to fix, so they're reported without a traceback.
    """
    try:
        return _run_starlark_cquery(
            bazel_launcher,
            config_flag,
            starlark_input,
            query_expr,
            extra_args=extra_args,
        )
    except StarlarkCqueryError as e:
        raise TestDiscoveryError(_bazel_error_lines(e.stderr)) from e


def discover_tests(
    bazel_paths: BazelPaths,
    labels: T.Sequence[str],
    test_os: T.Literal["host", "fuchsia"] | None = None,
    command_runner: build_utils.CommandRunner | None = None,
) -> list[TestSpec]:
    """Query Bazel for tests by label or pattern, formatted like tests.json.

    Unlike `generate_tests_json()`, this doesn't require the tests to be
    reachable from any `bazel_test_suite()`, so `fx test` can run a Bazel
    test that isn't in tests.json. It doesn't write tests.json or
    `bazel_test_packages.list`, so it doesn't change what `fx build` does.

    Args:
        bazel_paths: The BazelPaths object to use for path resolution.
        labels: Bazel labels of the tests, e.g. `//src/foo:bar_test`, or
            `//src/foo` for `//src/foo:foo`, or target patterns like
            `//src/foo/...` or `//src/foo:all`. Explicit labels must be tests,
            while patterns match the tests they cover, skipping tests tagged
            "manual" or incompatible with the build configuration, as Bazel
            does.
        test_os: Optional filter ("host" or "fuchsia") so `fx test --host`
            or `--device` only queries and configures matching tests.
        command_runner: An optional CommandRunner instance.

    Returns:
        An entry for each discovered test, in the same format as tests.json
        but without the `environments` that build_tests_json.py would
        normally add or filter. E2E host tests keep their own device
        `environments`, unfiltered.
    """
    if not labels:
        return []
    if not command_runner:
        command_runner = build_utils.CommandRunner()
    bazel_launcher = BazelLauncher(bazel_paths.launcher, runner=command_runner)

    for label in labels:
        # The results of `bazel query` are matched by label, which only works
        # for labels in the main repository written the way it prints them.
        normalized = normalize_label(label)
        if (
            not normalized.startswith("//")
            or normalized == "//"
            or normalized.endswith(":")
        ):
            raise TestDiscoveryError(
                f"'{label}' must be an absolute label in the main repository, "
                "like //src/foo:bar_test."
            )
    patterns = [normalize_label(p) for p in labels if is_target_pattern(p)]
    explicit_labels = [
        label for label in labels if not is_target_pattern(label)
    ]
    expanded_labels = [
        expand_shorthand_label(label) for label in explicit_labels
    ]

    # Every Bazel command here, and the `fx build --host` or
    # `fx build --fuchsia_platform` that `fx test` runs afterwards, must
    # override @gn_targets the same way. Otherwise each command that changes
    # the override makes Bazel reload every package that depends on
    # @gn_targets, which made the device cquery about 1.6s slower. Targets in
    # the fuchsia_platform graph can also depend on @gn_targets inputs.
    # Overriding the repository, rather than repointing the workspace symlink,
    # avoids breaking a concurrent `fx build`.
    gn_targets_override = (
        "--override_repository=gn_targets+="
        f"{_write_target_tests_gn_targets_dir(bazel_paths)}"
    )

    # Find the tests that the patterns match, and what kind of rule each
    # target is, which decides the configuration to get its details in.
    kinds = _query_rule_kinds(
        bazel_launcher, expanded_labels, patterns, [gn_targets_override]
    )

    host_labels: list[str] = []
    device_labels: list[str] = []
    for label, expanded in zip(explicit_labels, expanded_labels):
        kind = kinds[expanded]
        # `fx test` can't run BootFS tests: they have no package URL, and
        # building the test target doesn't rebuild the ZBI that contains it.
        if kind == _RuleKind.BOOTFS_TEST:
            raise TestDiscoveryError(
                f"'{label}' is a bootfs test and cannot be run with fx test."
            )
        if kind == _RuleKind.DEVICE_TEST and test_os != "host":
            device_labels.append(expanded)
        elif kind == _RuleKind.HOST_TEST and test_os != "fuchsia":
            host_labels.append(expanded)
        elif kind == _RuleKind.DEVICE_TEST:
            raise TestDiscoveryError(f"'{label}' is a device test.")
        elif kind == _RuleKind.HOST_TEST:
            raise TestDiscoveryError(f"'{label}' is a host test.")
        else:
            raise TestDiscoveryError(
                f"'{label}' is a {kind} target, not an fx_test() or host_test()."
            )

    # Besides the explicit labels, the query only returns tests matched by
    # patterns. A pattern that matches no tests returns an empty list so
    # callers like `fx test` can apply their own empty-selection handling.
    explicit_set = set(expanded_labels)
    for target, kind in kinds.items():
        if target in explicit_set:
            continue
        if kind == _RuleKind.DEVICE_TEST and test_os != "host":
            device_labels.append(target)
        elif kind == _RuleKind.HOST_TEST and test_os != "fuchsia":
            host_labels.append(target)

    tests: list[TestSpec] = []
    targets_missing_test_info: set[str] = set()
    incompatible_targets: set[str] = set()

    rbe_config_args = (
        bazel_action_utils.BazelRbeSettings.analysis_config_args_for_build_dir(
            bazel_paths.ninja_build_dir
        )
    )
    cquery_extra_args = (*rbe_config_args, gn_targets_override)

    if host_labels:
        ret = _run_test_info_cquery(
            bazel_launcher,
            "--config=host",
            _SCRIPT_DIR / "../starlark/FuchsiaHostTestInfo.cquery",
            _set_expr(host_labels),
            extra_args=cquery_extra_args,
        )
        host_tests, _, missing, incompatible = _parse_host_cquery_output(
            bazel_paths, ret.stdout
        )
        tests.extend(host_tests.values())
        targets_missing_test_info |= missing
        incompatible_targets |= incompatible

    if device_labels:
        ret = _run_test_info_cquery(
            bazel_launcher,
            "--config=fuchsia_platform",
            _SCRIPT_DIR / "../starlark/FuchsiaTestInfo.cquery",
            _set_expr(device_labels),
            extra_args=cquery_extra_args,
        )
        (
            tests_by_label,
            _,
            missing,
            incompatible,
            _,
        ) = _parse_device_cquery_output(bazel_paths, ret.stdout)
        tests.extend(t for ts in tests_by_label.values() for t in ts)
        targets_missing_test_info |= missing
        incompatible_targets |= incompatible

    if targets_missing_test_info:
        targets_list = "\n".join(
            f"  - {t}" for t in sorted(targets_missing_test_info)
        )
        raise RuntimeError(
            f"The following targets are test targets but do not provide "
            f"FuchsiaTestInfo or FuchsiaHostTestInfo:\n{targets_list}"
        )

    for label, expanded in zip(explicit_labels, expanded_labels):
        if expanded in incompatible_targets:
            raise TestDiscoveryError(
                f"Target '{label}' is incompatible with the current build "
                "configuration."
            )

    # Patterns skip build-only tests, which aren't meant to run, just as they
    # skip incompatible tests.
    tests = [
        test
        for test in tests
        if not test.get("build_only")
        or normalize_label(test["test"]["label"]) in explicit_set
    ]
    _check_unique_test_names(tests)
    return tests


def _query_rule_kinds(
    bazel_launcher: BazelLauncher,
    labels: T.Sequence[str],
    patterns: T.Sequence[str],
    extra_args: T.Sequence[str],
) -> dict[str, str]:
    """Find the targets that `discover_tests()` is asked for, and their kinds.

    The details of a test come from a cquery, which has to run in the
    test's own configuration (host or Fuchsia), and which analyzes every
    target that it's given. Passing the patterns straight to the cqueries
    would analyze everything they cover, in both configurations, including
    targets that can't be built in one of them. This plain query only loads
    BUILD files, so it's a cheap way to narrow the patterns down to tests
    first, and to learn which cquery each target belongs in.

    Args:
        bazel_launcher: Runs the query.
        labels: Normalized labels of targets of any kind.
        patterns: Normalized target patterns. Only the tests they match that
            aren't tagged "manual" are returned.
        extra_args: Extra arguments for `bazel query`.

    Returns:
        A dict from normalized label to rule kind, like "fx_test".
    """
    # Explicit labels are queried as-is so that non-test targets can be
    # rejected with a clear error. attr() matches list attributes against
    # their "[a, b]" string form.
    query_exprs = []
    if labels:
        query_exprs.append(_set_expr(labels))
    if patterns:
        test_kinds = f"{_RuleKind.DEVICE_TEST}|{_RuleKind.HOST_TEST}"
        query_exprs.append(
            f'(let t = kind("^({test_kinds}) rule$", {_set_expr(patterns)}) '
            'in $t except attr(tags, "[\\[ ]manual[,\\]]", $t))'
        )

    # The query runs in strict mode (no --keep_going), so that typos and
    # broken BUILD.bazel files fail loudly.
    with tempfile.NamedTemporaryFile(mode="w") as query_file:
        query_file.write(" + ".join(query_exprs))
        query_file.flush()
        ret = bazel_launcher.run_query(
            "query",
            [
                *extra_args,
                "--output=label_kind",
                f"--query_file={query_file.name}",
            ],
            False,
        )
    if ret.returncode != 0:
        raise TestDiscoveryError(_bazel_error_lines(ret.stderr))

    kinds: dict[str, str] = {}
    for line in ret.stdout.splitlines():
        # Each line looks like "fx_test rule //src/foo:bar_test" or
        # "source file //src/foo:bar.cc".
        parts = line.split(None, 2)
        if len(parts) != 3:
            raise RuntimeError(
                f"Unexpected line in `bazel query --output=label_kind` "
                f"output: {line!r}"
            )
        kinds[normalize_label(parts[2])] = parts[0]
    return kinds


def _check_unique_test_names(tests: T.Sequence[TestSpec]) -> None:
    """Fails if two of the tests that `discover_tests()` found have the same name.

    A device test is named after its component's URL, so two fx_test() targets
    produce tests with the same name if they wrap the same package (which the
    bazel_fx_test_unique_package shac check disallows) or packages with the
    same `package_name`. `fx test` can't load a tests.json with both.
    """
    label_by_name: dict[tuple[str, str | None], str] = {}
    for test in tests:
        key = (test["test"]["name"], test["test"].get("path"))
        label = normalize_label(test["test"]["label"])
        other_label = label_by_name.setdefault(key, label)
        if other_label != label:
            raise TestDiscoveryError(
                f"'{other_label}' and '{label}' both produce a test named "
                f"'{key[0]}', but test names must be unique. Give each "
                "fx_test() its own fx_package(), with its own package_name."
            )


# TODO(https://fxbug.dev/519243783, https://fxbug.dev/519244675): Remove
# `_write_target_tests_gn_targets_dir` once `cmc` and `package-tool` are
# migrated to Bazel and `fx_package()` no longer depends on `@gn_targets`.
def _read_tests_json_gn_targets_manifests(
    bazel_paths: BazelPaths,
) -> tuple[list[Path], bool]:
    """Return `(manifests, has_assembly_host_tests_action)` for `tests_json.gn_targets`."""
    target_infos_file = bazel_paths.ninja_build_dir / "bazel_target_infos.json"
    bazel_target_infos = json.loads(target_infos_file.read_text())
    # LINT.IfChange(target_tests_bazel_target)
    target_tests_label = "//build/bazel/target_tests:target_tests_stamp"
    # LINT.ThenChange(//build/bazel/target_tests/BUILD.gn:target_tests_bazel_target)
    # LINT.IfChange(host_tests_bazel_target)
    host_tests_label = "//build/bazel/host_tests:host_tests_stamp"
    # LINT.ThenChange(//build/bazel/host_tests/BUILD.gn:host_tests_bazel_target)
    # LINT.IfChange(assembly_host_tests_bazel_target)
    assembly_host_tests_label = (
        "//build/bazel/assembly_host_tests:assembly_host_tests_stamp"
    )
    # LINT.ThenChange(//build/bazel/assembly_host_tests/BUILD.gn:assembly_host_tests_bazel_target)
    target_tests_manifests = {
        bazel_paths.ninja_build_dir / info["gn_targets_manifest"]
        for info in bazel_target_infos
        if info["bazel_target"] == target_tests_label
    }
    if not target_tests_manifests:
        raise RuntimeError(
            f"No entry for {target_tests_label} found in {target_infos_file}"
        )
    host_tests_manifests = {
        bazel_paths.ninja_build_dir / info["gn_targets_manifest"]
        for info in bazel_target_infos
        if info["bazel_target"] == host_tests_label
    }
    assembly_host_tests_manifests = {
        bazel_paths.ninja_build_dir / info["gn_targets_manifest"]
        for info in bazel_target_infos
        if info["bazel_target"] == assembly_host_tests_label
    }
    return (
        sorted(
            target_tests_manifests
            | host_tests_manifests
            | assembly_host_tests_manifests
        ),
        bool(assembly_host_tests_manifests),
    )


# LINT.IfChange(tests_json_gn_targets_dir)
_TESTS_JSON_GN_TARGETS_DIR = "tests_json.gn_targets"
# LINT.ThenChange(//tools/devshell/build:tests_json_gn_targets_dir)


def _write_target_tests_gn_targets_dir(
    bazel_paths: BazelPaths,
    entries: workspace_utils.BazelPackageAndTargetToGnInputsEntriesMap
    | None = None,
    *,
    dir_name: str = _TESTS_JSON_GN_TARGETS_DIR,
    empty_output_directories: bool = False,
) -> Path:
    """Populate `build/bazel/<dir_name>` from `//build/bazel/{target,host,assembly_host}_tests`."""
    if entries is None:
        manifests, _ = _read_tests_json_gn_targets_manifests(bazel_paths)
        entries = workspace_utils.merge_gn_target_manifests(manifests)

    gn_targets_dir = bazel_paths.ninja_build_dir / "build/bazel" / dir_name
    # `record_gn_targets_dir_from_entries()` requires this file to exist and
    # symlinks `all_licenses.spdx.json` to it. Place it outside `gn_targets_dir`
    # so creating it does not make `gn_targets_dir.is_dir()` true before
    # `update_if_needed()` runs.
    licenses_file = Path(f"{gn_targets_dir}.placeholder_licenses.spdx.json")
    licenses_content = (
        "This is a placeholder file, only used to satisfy Bazel analysis of "
        "test packages during `tests.json` generation."
    )
    if not licenses_file.exists():
        licenses_file.parent.mkdir(parents=True, exist_ok=True)
        licenses_file.write_text(licenses_content)

    generated = workspace_utils.GeneratedWorkspaceFiles()
    workspace_utils.record_gn_targets_dir_from_entries(
        generated,
        bazel_paths.ninja_build_dir,
        entries,
        licenses_file,
        empty_output_directories=empty_output_directories,
    )
    # Only rewrite the directory when its contents change, so consecutive
    # regenerations do not bump `MODULE.bazel`'s mtime and force Bazel to
    # re-run Bzlmod module resolution during `cquery`.
    generated.update_if_needed(
        gn_targets_dir, Path(f"{gn_targets_dir}.generated-info.json")
    )
    return gn_targets_dir


def write_bazel_test_packages_list(
    ninja_build_dir: Path, package_manifests: list[str]
) -> None:
    """Write the list of package manifests for all Bazel test packages.

    The file uses the same schema as `all_package_manifests.list`, and is read
    by `fx build` (via `all_package_manifests.list`) and `fx test` to publish
    Bazel test packages before running them.

    It is written even when there are no Bazel test packages, so that
    downstream consumers can always load it as valid JSON.
    """
    output = ninja_build_dir / bazel_test_packages.PACKAGES_LIST
    content = (
        json.dumps(
            {"content": {"manifests": package_manifests}, "version": "1"},
            indent=2,
        )
        + "\n"
    )
    # Only overwrite when the contents changed so that `fx gen` does not bump
    # the file's mtime and force `all_package_manifests.list` and `amber-files`
    # to rebuild on the next `fx build`.
    write_file_if_changed(output, content)
