# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Implementation of test selection logic for `fx test`.

`fx test` supports fuzzy matching of tests across a number of
dimensions. This module implements selection and provides data
wrappers for the outcomes of the selection process.
"""

import asyncio
import collections
import contextlib
import dataclasses
import enum
import itertools
import os
import re
import shutil
import tempfile
import types
from collections.abc import Collection, Coroutine, Mapping, Sequence
from typing import Any, Callable, Self, TypeVar

import bazel_labels
import environment
import event
import execution
import selection_types
from test_list_file import Test


class SelectionError(Exception):
    """There was an error preventing test selection from continuing."""


@enum.unique
class SelectionMode(enum.Enum):
    ANY = 0
    HOST = 1
    DEVICE = 2
    E2E = 3


# Default threshold for matching.
DEFAULT_FUZZY_DISTANCE_THRESHOLD = 3

# Large number to avoid matching a string.
NO_MATCH_DISTANCE = 1000000

# Perfect matches are distance 0.
PERFECT_MATCH_DISTANCE = 0

_TRAILING_PATH = re.compile(r"/([\w\-_.]+)\Z")
_COMPONENT_REGEX = re.compile(
    r"^(?:fuchsia-pkg://[^/?#\s]+/"
    r"(?!(?:\.|\.\.)(?:[/?#]|\Z))[A-Za-z0-9._-]+"
    r"(?:/(?!(?:\.|\.\.)(?:[/?#]|\Z))[A-Za-z0-9._-]+)?"
    r"|fuchsia-boot:///(?:(?!(?:\.|\.\.)(?:[/?#]|\Z))[A-Za-z0-9._-]+)?)"
    r"(?:\?[^#?\s]*)?"
    r"#meta/(?:[^/#?\s]+/)*(?!(?:\.|\.\.)\.cm\Z)([^/#?\s]+)\.cm\Z"
)
_TRAILING_LABEL_TOOLCHAIN = re.compile(r"\([^)]+\)\Z")

_SPECIAL_TOKENS = frozenset({"--package", "--component"})
_OPERATOR_TOKENS = _SPECIAL_TOKENS | {"--and"}


def _normalize_test_label(label: str) -> str:
    return bazel_labels.normalize_label(
        _TRAILING_LABEL_TOOLCHAIN.sub("", label)
    )


def _extract_label(entry: Test) -> str:
    return _normalize_test_label(entry.build.test.label)


def _extract_name(entry: Test) -> str:
    return entry.name()


def _extract_component(entry: Test) -> str | None:
    if entry.build.test.package_url is None:
        return None
    if (
        match := _COMPONENT_REGEX.match(entry.build.test.package_url)
    ) is not None:
        return match.group(1)
    return None


def _extract_trailing_path(entry: Test) -> str | None:
    if entry.is_pure_device_test() or entry.build.test.path is None:
        return None
    if (match := _TRAILING_PATH.search(entry.build.test.path)) is not None:
        return match.group(1)
    return None


def _extract_package(entry: Test) -> str | None:
    return entry.package_name()


_T = TypeVar("_T")


async def _gather_fail_fast(
    coros: Sequence[Coroutine[Any, Any, _T]],
) -> Sequence[_T]:
    """Run coroutines concurrently, cancelling and awaiting siblings on error."""
    if not coros:
        return ()
    tasks = tuple(asyncio.create_task(coro) for coro in coros)
    try:
        done, pending = await asyncio.wait(
            tasks, return_when=asyncio.FIRST_EXCEPTION
        )
    except BaseException:
        for task in tasks:
            if not task.done():
                task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        raise

    if pending:
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)

    first_exc: BaseException | None = None
    for task in tasks:
        if task in done and not task.cancelled():
            exc = task.exception()
            if exc is not None and first_exc is None:
                first_exc = exc
    if first_exc is not None:
        raise first_exc

    return tuple(task.result() for task in tasks)


@dataclasses.dataclass(frozen=True)
class _TestDistance:
    test: Test
    distance: int


class _TestDistanceMeasurer:
    def __init__(
        self,
        tests: Sequence[Test],
        extractor: Callable[[Test], str | None],
        matcher_script_prefix: Sequence[str],
    ) -> None:
        self._test_and_key = tuple(
            (test, key)
            for test in tests
            if (key := extractor(test)) and "\n" not in key and "\r" not in key
        )
        self._matcher_script_prefix = tuple(matcher_script_prefix)
        self._temp_dir: tempfile.TemporaryDirectory[str] | None = None
        self._input_file_path: str | None = None

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: types.TracebackType | None,
    ) -> None:
        self.cleanup()

    def _get_input_file(self) -> str:
        if self._input_file_path is None:
            if self._temp_dir is None:
                self._temp_dir = tempfile.TemporaryDirectory()
            input_file_path = os.path.join(
                self._temp_dir.name, "temp-input.txt"
            )
            with open(input_file_path, "w") as f:
                f.write("\n".join(v[1] for v in self._test_and_key))
                f.flush()
            self._input_file_path = input_file_path
        return self._input_file_path

    def cleanup(self) -> None:
        if self._temp_dir is not None:
            self._temp_dir.cleanup()
            self._temp_dir = None
            self._input_file_path = None

    async def distances(
        self,
        value: str,
        recorder: event.EventRecorder | None,
        parent_id: event.Id | None,
        exact: bool = False,
    ) -> Sequence[_TestDistance]:
        """Process and return the match distances for the list.

        Args:
            value: Value to compare against.
            recorder: Recorder for events.
            parent_id: ID of the event to nest under.
            exact: If true, force exact matches only. Defaults to False.

        Raises:
            RuntimeError: The required matching script is missing or failed.

        Returns:
            Sequence[_TestDistance]: Description of distances from contained set
            of tests to the input value.
        """
        if not self._test_and_key:
            return ()
        if not value or "\n" in value or "\r" in value:
            return tuple(
                _TestDistance(test, NO_MATCH_DISTANCE)
                for test, _ in self._test_and_key
            )
        if exact:
            return tuple(
                _TestDistance(
                    test,
                    PERFECT_MATCH_DISTANCE
                    if key == value
                    else NO_MATCH_DISTANCE,
                )
                for test, key in self._test_and_key
            )

        file_name = self._get_input_file()
        program_prefix = self._matcher_script_prefix

        if program_prefix and program_prefix[0] == "fx":
            if not shutil.which("fx"):
                # There is no fx available, which means we may be in a test scenario.
                # Try to construct a path to the dldist data dependency.
                cur_dir = os.path.dirname(os.path.dirname(__file__))
                dldist_path = os.path.join(cur_dir, "bin", "dldist")
                if os.path.exists(dldist_path):
                    # Only override if we are actually in a test scenario.
                    program_prefix = (dldist_path,)

        arg_suffix = (
            "--needle",
            value,
            "--input",
            file_name,
            "--match-contains",
        )
        output = await execution.run_command(
            *program_prefix,
            *arg_suffix,
            recorder=recorder,
            parent=parent_id,
            do_not_log_output=True,
        )

        if output is None:
            raise RuntimeError(
                f"Failed to execute matcher script at {program_prefix}."
            )
        if output.return_code != 0:
            raise RuntimeError(f"Matching program failed:\n{output.stderr}")

        vals = tuple(int(line) for line in output.stdout.strip().splitlines())
        if not vals:
            return ()
        return tuple(
            _TestDistance(t[0], v)
            for t, v in zip(self._test_and_key, vals, strict=True)
        )


def _parse_selection_command_line(
    selection: Sequence[str],
) -> list[selection_types.MatchGroup]:
    tokens = collections.deque(selection)
    output_groups: list[selection_types.MatchGroup] = []
    cur_group: selection_types.MatchGroup | None = None

    def pop_for_arg(arg: str) -> None:
        nonlocal cur_group
        assert cur_group is not None
        assert arg in _SPECIAL_TOKENS
        try:
            token = tokens.popleft()
        except IndexError as e:
            raise SelectionError(f"Missing value for flag {arg}") from e
        if token in _OPERATOR_TOKENS:
            raise SelectionError(f"Missing value for flag {arg}, got {token}")
        if arg == "--package":
            cur_group.packages.add(token)
        elif arg == "--component":
            cur_group.components.add(token)

    def rotate_group() -> None:
        """Start populating a new MatchGroup. If the current group
        is not empty, keep track of it first.
        """
        nonlocal cur_group
        if cur_group is not None:
            output_groups.append(cur_group)
        cur_group = selection_types.MatchGroup()

    while tokens:
        # Keep popping tokens, accounting for those that require another argument.
        token = tokens.popleft()
        if token == "--and":
            if cur_group is None:
                raise SelectionError(
                    "Cannot use --and at the beginning of a selection"
                )
            try:
                next_token = tokens.popleft()
            except IndexError as e:
                raise SelectionError(
                    "--and must be followed by another selection"
                ) from e
            if next_token == "--and":
                raise SelectionError("Cannot use --and immediately after --and")
            if next_token in _SPECIAL_TOKENS:
                pop_for_arg(next_token)
            else:
                cur_group.names.add(next_token)
        elif token in _SPECIAL_TOKENS:
            rotate_group()
            pop_for_arg(token)
        else:
            rotate_group()
            assert cur_group is not None
            cur_group.names.add(token)

    if cur_group is not None:
        output_groups.append(cur_group)

    return output_groups


async def select_tests(
    entries: Sequence[Test],
    selection: Sequence[str],
    exec_env: environment.ExecutionEnvironment,
    mode: SelectionMode = SelectionMode.ANY,
    fuzzy_distance_threshold: int = DEFAULT_FUZZY_DISTANCE_THRESHOLD,
    recorder: event.EventRecorder | None = None,
    exact_match: bool = False,
    override_matcher_path: Sequence[str] | None = None,
    exact_label_matches: Mapping[str, Collection[str]] | None = None,
) -> selection_types.TestSelections:
    """Perform selection on the incoming list of tests.

    Selection may be passed directly from the command line. Each selection entry
    is implicitly ORed with adjacent entries unless a `--and` argument separates them.

    The --package and --component arguments each take a single argument.

    Args:
        entries: Tests to select from.
        selection: Selection command line.
        exec_env: The environment used to construct paths to tools.
        mode: Selection mode. Defaults to ANY.
        fuzzy_distance_threshold: Distance threshold for including tests in selection.
        recorder: If set, record match duration events.
        exact_match: If set, force exact matches only. Otherwise do fuzzy matching.
        override_matcher_path: Optional override command prefix for the matcher tool.
        exact_label_matches: Map from selection argument to the normalized
            labels (like `//foo:bar`) of the tests it resolved to (e.g.
            on-demand Bazel labels or target patterns). Matched directly
            without spawning dldist or substring-matching other targets.

    Raises:
        RuntimeError: If the required dldist script is not found or fails.
        SelectionError: If the selections were invalid.

    Returns:
        TestSelections: Description of the selection process outcome.
    """
    filtered_entry_scores: dict[str, int]
    candidate_entries: list[Test]
    if mode == SelectionMode.HOST:
        filtered_entry_scores = {
            test.name(): NO_MATCH_DISTANCE
            for test in entries
            if not test.is_host_test()
        }
        candidate_entries = [test for test in entries if test.is_host_test()]
    elif mode == SelectionMode.DEVICE:
        filtered_entry_scores = {
            test.name(): NO_MATCH_DISTANCE
            for test in entries
            if not test.is_pure_device_test()
        }
        candidate_entries = [
            test for test in entries if test.is_pure_device_test()
        ]
    elif mode == SelectionMode.E2E:
        filtered_entry_scores = {
            test.name(): NO_MATCH_DISTANCE
            for test in entries
            if not test.is_e2e_test()
        }
        candidate_entries = [test for test in entries if test.is_e2e_test()]
    else:
        filtered_entry_scores = {}
        candidate_entries = list(entries)

    def make_final_scores(partial: Mapping[str, int]) -> dict[str, int]:
        return filtered_entry_scores | dict(partial)

    if not selection:
        if exact_match:
            raise SelectionError(
                "A selection is required when --exact is specified"
            )
        # If no selection text is specified, select all tests and
        # report them all as perfect matches.
        return selection_types.TestSelections(
            candidate_entries,
            [],
            make_final_scores(
                {
                    test.name(): PERFECT_MATCH_DISTANCE
                    for test in candidate_entries
                }
            ),
            [],
            fuzzy_distance_threshold,
        )

    match_groups = _parse_selection_command_line(selection)

    tests_to_run: set[Test] = set()
    best_matches: dict[str, int] = collections.defaultdict(
        lambda: NO_MATCH_DISTANCE
    )
    best_entry_matches: dict[Test, int] = collections.defaultdict(
        lambda: NO_MATCH_DISTANCE
    )
    if override_matcher_path is not None:
        matcher_prefix = override_matcher_path
    else:
        matcher_prefix = exec_env.fx_cmd_line("dldist")

    with contextlib.ExitStack() as stack:
        label = stack.enter_context(
            _TestDistanceMeasurer(
                candidate_entries,
                _extract_label,
                matcher_script_prefix=matcher_prefix,
            )
        )
        name = stack.enter_context(
            _TestDistanceMeasurer(
                candidate_entries,
                _extract_name,
                matcher_script_prefix=matcher_prefix,
            )
        )
        component = stack.enter_context(
            _TestDistanceMeasurer(
                candidate_entries,
                _extract_component,
                matcher_script_prefix=matcher_prefix,
            )
        )
        package = stack.enter_context(
            _TestDistanceMeasurer(
                candidate_entries,
                _extract_package,
                matcher_script_prefix=matcher_prefix,
            )
        )
        trailing_path = stack.enter_context(
            _TestDistanceMeasurer(
                candidate_entries,
                _extract_trailing_path,
                matcher_script_prefix=matcher_prefix,
            )
        )

        async def task_handler(
            group: selection_types.MatchGroup,
        ) -> tuple[selection_types.MatchGroup, list[str]]:
            matched: list[str] = []
            group_id: event.Id | None = None
            if recorder is not None:
                # Hide the children of this event group. The runtime
                # and output of the programs run under the group are
                # useful in the log output, but too verbose to include
                # in the status output.
                group_id = recorder.emit_event_group(
                    f"Matching {group}", hide_children=True
                )
            try:
                sorted_names = sorted(group.names)
                exact_names = tuple(
                    n
                    for n in sorted_names
                    if exact_label_matches is not None
                    and n in exact_label_matches
                )
                dldist_names = tuple(
                    n
                    for n in sorted_names
                    if exact_label_matches is None
                    or n not in exact_label_matches
                )

                async def exact_label_match(
                    arg_name: str,
                ) -> Sequence[_TestDistance]:
                    assert exact_label_matches is not None
                    normalize = bazel_labels.normalize_label
                    wanted = {
                        normalize(w) for w in exact_label_matches[arg_name]
                    }
                    return tuple(
                        _TestDistance(
                            entry,
                            PERFECT_MATCH_DISTANCE
                            if normalize(entry.build.test.label) in wanted
                            else NO_MATCH_DISTANCE,
                        )
                        for entry in candidate_entries
                    )

                async def closest_name_match(
                    query_name: str,
                ) -> Sequence[_TestDistance]:
                    lowest_score_dict: collections.defaultdict[
                        Test, int
                    ] = collections.defaultdict(lambda: NO_MATCH_DISTANCE)
                    seen_tests: list[Test] = []
                    normalized_label_query = _normalize_test_label(query_name)
                    tasks: Sequence[
                        Coroutine[Any, Any, Sequence[_TestDistance]]
                    ]
                    if not exact_match:
                        tasks = (
                            label.distances(
                                normalized_label_query, recorder, group_id
                            ),
                            name.distances(query_name, recorder, group_id),
                            component.distances(query_name, recorder, group_id),
                            package.distances(query_name, recorder, group_id),
                            trailing_path.distances(
                                query_name, recorder, group_id
                            ),
                        )
                    else:
                        # In exact mode, don't match names against
                        # anything but the name and label fields.
                        #
                        # For host tests, still allow exact matches against last
                        # segment of the name for more succinct selections.
                        tasks = (
                            label.distances(
                                normalized_label_query,
                                recorder,
                                group_id,
                                exact=True,
                            ),
                            name.distances(
                                query_name, recorder, group_id, exact=True
                            ),
                            trailing_path.distances(
                                query_name, recorder, group_id, exact=True
                            ),
                        )
                    results = await _gather_fail_fast(tasks)
                    for td in itertools.chain.from_iterable(results):
                        if td.test not in lowest_score_dict:
                            seen_tests.append(td.test)
                        lowest_score_dict[td.test] = min(
                            lowest_score_dict[td.test], td.distance
                        )

                    return tuple(
                        _TestDistance(test, lowest_score_dict[test])
                        for test in seen_tests
                    )

                match_tries = (
                    *(closest_name_match(n) for n in dldist_names),
                    *(exact_label_match(n) for n in exact_names),
                    *(
                        component.distances(
                            c, recorder, group_id, exact=exact_match
                        )
                        for c in sorted(group.components)
                    ),
                    *(
                        package.distances(
                            p, recorder, group_id, exact=exact_match
                        )
                        for p in sorted(group.packages)
                    ),
                )

                distances = await _gather_fail_fast(match_tries)
                match_distances = {
                    entry: PERFECT_MATCH_DISTANCE for entry in candidate_entries
                }
                for distance_list in distances:
                    clause_scores = {
                        td.test: td.distance for td in distance_list
                    }
                    for entry in candidate_entries:
                        match_distances[entry] = max(
                            match_distances[entry],
                            clause_scores.get(entry, NO_MATCH_DISTANCE),
                        )

                for entry in candidate_entries:
                    final_score = match_distances.get(entry, NO_MATCH_DISTANCE)
                    if exact_match and final_score != PERFECT_MATCH_DISTANCE:
                        # Allow only exact matches in exact match mode.
                        final_score = NO_MATCH_DISTANCE

                    # Perform bookkeeping for debug output and per-entry fuzzy omission.
                    best_matches[entry.name()] = min(
                        best_matches[entry.name()], final_score
                    )
                    best_entry_matches[entry] = min(
                        best_entry_matches[entry], final_score
                    )

                    # Record this test if it is now selected.
                    if final_score <= fuzzy_distance_threshold:
                        matched.append(entry.name())
                        tests_to_run.add(entry)
                return (group, matched)
            finally:
                if recorder is not None and group_id is not None:
                    recorder.emit_end(id=group_id)

        group_matches = list(
            await _gather_fail_fast(
                tuple(task_handler(group) for group in match_groups)
            )
        )

    omitted_fuzzy_matches: list[Test] = []
    if PERFECT_MATCH_DISTANCE in best_entry_matches.values():
        # There was a perfect match. Omit any test that is not a perfect match.
        omitted_fuzzy_matches = [
            entry
            for entry in candidate_entries
            if entry in tests_to_run
            and best_entry_matches[entry] != PERFECT_MATCH_DISTANCE
        ]
        tests_to_run = {
            t
            for t in tests_to_run
            if best_entry_matches[t] == PERFECT_MATCH_DISTANCE
        }

    # Ensure tests match the input ordering for consistency.
    selected_tests = [
        entry for entry in candidate_entries if entry in tests_to_run
    ]

    return selection_types.TestSelections(
        selected_tests,
        omitted_fuzzy_matches,
        make_final_scores(best_matches),
        group_matches,
        fuzzy_distance_threshold,
    )
