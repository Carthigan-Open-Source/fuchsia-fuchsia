# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Subcommands for interacting with Fuchsia Infra perf builds.

See sample_builds.md in this directory for a reference on how sample
builds in Fuchsia Infra can be used as shared baseline builds.
"""

import argparse
import collections
import concurrent.futures
import json
import os
import pathlib
import re
import shlex
import statistics
import subprocess
import tempfile
import typing
import urllib.parse
from collections.abc import Callable, Collection, Sequence, Set
from typing import NotRequired, TextIO, TypedDict, TypeVar

import perfcompare

_DEFAULT_STATE_FILE = (
    "/google/data/ro/teams/tq-performance/sample_builds_state.json"
)
_SAMPLE_BUCKET = "global.sample"
_SAMPLE_BUILD_FIELDS = "id,builder,status,create_time,output.properties"

# Matches the links to each test task's CAS outputs in build step summaries,
# capturing the CAS instance and the root digest of the task's output tree.
# Step summaries also link to other CAS uploads (such as the aggregated perf
# dataset), which this deliberately does not match.
_TASK_OUTPUTS_LINK_REGEX = re.compile(
    r"\[task outputs\]\(https://cas-viewer\.(?:appspot\.com|api\.luci\.app)/"
    r"(projects/[^/]+/instances/[^/]+)/blobs/([0-9a-fA-F]+/[0-9]+)/tree\)"
)

_PERF_RESULTS_SUFFIX = ".fuchsiaperf.json"

# Test tasks write their results under this directory. The aggregated perf
# dataset stores each task's results without this prefix.
_TASK_RESULTS_PREFIX = "out/"

# Maximum number of concurrent `cas` invocations.
_MAX_CAS_JOBS = 8

T = TypeVar("T")
R = TypeVar("R")


class _SampleBuildInfo(TypedDict):
    build_id: str
    commit_id: str
    rev_num: int


_BuildOutputProperties = TypedDict(
    "_BuildOutputProperties",
    {
        "perf_dataset_digest": str,
        "perfcompare_dataset_digest": str,
        "cas_instance": str,
        "failed_test_names": Sequence[str],
        "got_revision": str,
        "integration-revision-count": int,
    },
    total=False,
)


class _BuildOutput(TypedDict):
    properties: _BuildOutputProperties


class _BuildBuilder(TypedDict):
    project: str


class _BuildStatusInfo(TypedDict):
    id: str
    builder: _BuildBuilder
    status: str
    createTime: str
    output: _BuildOutput


class _BuildStep(TypedDict, total=False):
    summaryMarkdown: str


class _BuildInfo(TypedDict):
    output: _BuildOutput
    steps: NotRequired[Sequence[_BuildStep]]


def _normalize_build_id(build_id: str) -> str:
    """Normalizes a Buildbucket build ID by stripping any leading 'b' or 'B' prefix."""
    return build_id.strip().removeprefix("b").removeprefix("B")


def download_metrics(args: argparse.Namespace, out_fh: TextIO) -> None:
    """Downloads metrics artifacts from CAS."""
    bb_tool = _find_bb_tool()
    _check_bb_auth(bb_tool)
    _download_metrics(bb_tool, args.build_id, args.out_dir, out_fh)


def download_baseline(args: argparse.Namespace, out_fh: TextIO) -> None:
    """Finds the most recent successful sample build for a given builder and downloads its metrics."""
    bb_tool = _find_bb_tool()
    _check_bb_auth(bb_tool)
    _download_baseline(
        bb_tool,
        args.builder_name,
        args.count,
        args.out_dir,
        args.state_file,
        out_fh,
        project=args.project,
    )


def compare_builds(args: argparse.Namespace, out_fh: TextIO) -> None:
    """Downloads results from a list of builds and compares them."""
    bb_tool = _find_bb_tool()
    _check_bb_auth(bb_tool)
    _compare_builds(
        bb_tool,
        args.build_ids,
        out_fh,
        dest_dir=args.dest,
    )


def perfcompare_cl(args: argparse.Namespace, out_fh: TextIO) -> None:
    """Runs a perfcompare try build on a CL and compares against a baseline sample build."""
    bb_tool = _find_bb_tool()
    _check_bb_auth(bb_tool)
    _perfcompare_cl(
        bb_tool,
        args.gerrit_url,
        args.builder,
        args.project,
        out_fh,
        bucket=args.bucket,
        runs_per_shard=args.runs_per_shard,
        count=args.count,
        state_file=args.state_file,
        dest_dir=args.dest,
        dry_run=args.dry_run,
    )


def extract_metrics(args: argparse.Namespace, out_fh: TextIO) -> None:
    """Extracts metrics from Fuchsia performance results."""
    _extract_metrics(args.suite_prefix, args.data_dir, args.out_file, out_fh)


def _positive_int(value: str) -> int:
    try:
        n = int(value)
    except ValueError:
        n = 0
    if n <= 0:
        raise argparse.ArgumentTypeError(
            f"must be a positive integer (got {value!r})"
        )
    return n


# TODO(https://github.com/python/cpython/issues/101503): Fix the visibility
# violation by changing the type specification of "subparsers" to whatever
# publicly-available type is determined for it to have.
def register_subparsers(
    subparsers: "argparse._SubParsersAction[argparse.ArgumentParser]",
    out_fh: TextIO,
) -> None:
    """Registers subparsers for workflow commands."""
    subparser = subparsers.add_parser(
        "download_metrics",
        help="Downloads metrics artifacts from CAS.",
    )
    subparser.add_argument(
        "build_id",
        help="The Buildbucket build ID for which to download metrics (with or without 'b' prefix).",
    )
    subparser.add_argument(
        "out_dir",
        help="The directory to save the downloaded CAS contents into.",
    )
    # pyrefly: ignore[implicit-any-lambda]
    subparser.set_defaults(func=lambda args: download_metrics(args, out_fh))

    subparser = subparsers.add_parser(
        "download_baseline",
        help="Finds the most recent successful sample build and downloads its metrics.",
    )
    subparser.add_argument(
        "-n",
        "--count",
        type=_positive_int,
        default=5,
        help="The number of builds to check from each source (default: 5).",
    )
    subparser.add_argument(
        "builder_name",
        help="The name of the builder by which to filter.",
    )
    subparser.add_argument(
        "out_dir",
        help="The directory to save the downloaded CAS contents into.",
    )
    subparser.add_argument(
        "--project",
        required=True,
        choices=("turquoise", "fuchsia"),
        help="The Buildbucket project name.",
    )
    subparser.add_argument(
        "--state_file",
        default=_DEFAULT_STATE_FILE,
        help="Path to the sample builds state file.",
    )
    # pyrefly: ignore[implicit-any-lambda]
    subparser.set_defaults(func=lambda args: download_baseline(args, out_fh))

    subparser = subparsers.add_parser(
        "compare_builds",
        help="Downloads results from a list of builds and compares them.",
    )
    subparser.add_argument(
        "build_ids",
        nargs="+",
        help="Buildbucket build IDs to download and compare.",
    )
    subparser.add_argument(
        "--dest",
        default=None,
        help="Optional destination directory to save downloaded datasets into (default: temporary directory).",
    )
    # pyrefly: ignore[implicit-any-lambda]
    subparser.set_defaults(func=lambda args: compare_builds(args, out_fh))

    subparser = subparsers.add_parser(
        "perfcompare_cl",
        help="Runs a perfcompare try build on a CL and compares against a baseline sample build.",
    )
    subparser.add_argument(
        "gerrit_url",
        help="Gerrit URL of the CL to test (e.g. https://fuchsia-review.googlesource.com/c/fuchsia/+/1234).",
    )
    subparser.add_argument(
        "--builder",
        required=True,
        help="Buildbucket builder name",
    )
    subparser.add_argument(
        "--project",
        default="turquoise",
        choices=("turquoise", "fuchsia"),
        help="The Buildbucket project name (default: %(default)s).",
    )
    subparser.add_argument(
        "--bucket",
        default=None,
        help="The Buildbucket bucket name (default: try for fuchsia, global.try otherwise).",
    )
    subparser.add_argument(
        "--runs_per_shard",
        type=int,
        default=5,
        help="Number of test runs per shard (default: %(default)s).",
    )
    subparser.add_argument(
        "-n",
        "--count",
        type=_positive_int,
        default=5,
        help="The number of builds to check from each source (default: %(default)s).",
    )
    subparser.add_argument(
        "--state_file",
        default=_DEFAULT_STATE_FILE,
        help="Path to the sample builds state file.",
    )
    subparser.add_argument(
        "--dest",
        default=None,
        help="Optional destination directory to save downloaded datasets into (default: temporary directory).",
    )
    subparser.add_argument(
        "--dry_run",
        action="store_true",
        help="Print the 'bb add' command but do not run it.",
    )
    # pyrefly: ignore[implicit-any-lambda]
    subparser.set_defaults(func=lambda args: perfcompare_cl(args, out_fh))

    subparser = subparsers.add_parser(
        "extract_metrics",
        help="Extracts metrics from Fuchsia performance results.",
    )
    subparser.add_argument(
        "suite_prefix",
        help="The test suite prefix by which to filter metrics.",
    )
    subparser.add_argument(
        "data_dir",
        nargs="?",
        default=".",
        help="Directory to process. Defaults to the current directory.",
    )
    subparser.add_argument(
        "--out_file",
        help="A path to save the resulting CSV.",
    )
    # pyrefly: ignore[implicit-any-lambda]
    subparser.set_defaults(func=lambda args: extract_metrics(args, out_fh))


def _download_metrics(
    bb_tool: pathlib.Path,
    build_id: str,
    out_dir: str,
    out_fh: TextIO,
) -> None:
    build_id = _normalize_build_id(build_id)
    os.makedirs(out_dir, exist_ok=True)

    cas_tool = _find_cas_tool()

    try:
        build_info = _get_build_info(bb_tool, build_id, out_fh)
        # Every build that ran tests has output properties, so a KeyError
        # here means we cannot proceed. It is reported by the handler below.
        properties = build_info["output"]["properties"]
        perf_dataset = _get_perf_dataset(properties)
        if perf_dataset is not None:
            instance, digest = perf_dataset
            _download_from_cas(cas_tool, instance, digest, out_dir, out_fh)
        else:
            # Builds do not publish the aggregated dataset if any test
            # failed, but the results from each test task are still in CAS.
            out_fh.write(
                f"Build {build_id} has no aggregated perf dataset. "
                "Collecting results from individual test tasks...\n"
            )
            failed_tests = properties.get("failed_test_names", [])
            if failed_tests:
                out_fh.write("Excluding results from failed tests:\n")
                for test in failed_tests:
                    out_fh.write(f"  {test}\n")
            _download_task_results(
                cas_tool,
                build_id,
                # Buildbucket omits "steps" when it is empty.
                build_info.get("steps", []),
                set(failed_tests),
                out_dir,
                out_fh,
            )
    except (subprocess.CalledProcessError, RuntimeError, KeyError) as e:
        raise RuntimeError(f"Download failed for build {build_id}") from e


def _get_sample_builds_from_bucket(
    bb_tool: pathlib.Path,
    builder: str,
    project: str,
    count: int,
    out_fh: TextIO,
) -> list[tuple[str, str, _BuildStatusInfo | None]]:
    """Returns [(create_time, build_id, build_info)] for builds via `bb ls`."""
    builder_path = f"{project}/{_SAMPLE_BUCKET}/{builder}"
    print(
        f"Checking {builder_path} (last {count} builds)...",
        file=out_fh,
        flush=True,
    )
    cmd = [
        bb_tool,
        "ls",
        "-n",
        str(count),
        "-fields",
        _SAMPLE_BUILD_FIELDS,
        "-json",
        builder_path,
    ]
    stdout = subprocess.check_output(cmd, text=True)
    builds = [
        typing.cast(_BuildStatusInfo, json.loads(line))
        for line in stdout.splitlines()
    ]
    return [(build["createTime"], str(build["id"]), build) for build in builds]


def _get_sample_builds_from_state_file(
    bb_tool: pathlib.Path,
    builder: str,
    count: int,
    state_file: str,
    out_fh: TextIO,
) -> list[tuple[str, str, _BuildStatusInfo | None]]:
    """Returns [(date, build_id, build_info)] for builds in state_file."""
    # Skip missing state.json so environments without access can still
    # use global.sample builds.
    if not os.path.exists(state_file):
        return []

    with open(state_file) as f:
        state = json.load(f)

    filtered_dates = [
        date
        for date, entry in state.items()
        if isinstance(entry.get("launched"), dict)
    ]

    sorted_dates = sorted(filtered_dates, reverse=True)
    last_n_dates = sorted_dates[:count]

    print(
        f"Checking state file {state_file} for {builder} "
        f"(last {count} entries)...",
        file=out_fh,
        flush=True,
    )

    date_build_ids = []
    for date in last_n_dates:
        launched = state[date].get("launched", {})
        build_id = launched.get(builder, {}).get("build_id", "")
        if build_id:
            date_build_ids.append((date, build_id))

    def fetch(
        entry: tuple[str, str],
    ) -> tuple[str, str, _BuildStatusInfo | None]:
        date, build_id = entry
        return date, build_id, _get_build_details(bb_tool, build_id)

    return _parallel_map(fetch, date_build_ids)


def _find_sample_build(
    bb_tool: pathlib.Path,
    builder: str,
    count: int,
    state_file: str,
    out_fh: TextIO,
    project: str,
) -> _SampleBuildInfo | None:
    """Finds the successful sample build for the most recent revision."""
    print(
        f"Finding most recent successful sample build for {builder}...",
        file=out_fh,
        flush=True,
    )

    entries = _get_sample_builds_from_bucket(
        bb_tool,
        builder,
        project=project,
        count=count,
        out_fh=out_fh,
    ) + _get_sample_builds_from_state_file(
        bb_tool,
        builder,
        count=count,
        state_file=state_file,
        out_fh=out_fh,
    )

    candidates: list[_SampleBuildInfo] = []
    for label, build_id, build_info in entries:
        if build_info is None:
            print(
                f"  {label}: {build_id} (ERROR) - Skipping...",
                file=out_fh,
                flush=True,
            )
            continue
        # state_file entries are keyed only by builder name and can belong to
        # another project whose integration-revision-count is not comparable.
        build_project = build_info["builder"]["project"]
        if build_project != project:
            print(
                f"  {label}: {build_id} (project {build_project}) - Skipping...",
                file=out_fh,
                flush=True,
            )
            continue
        status = build_info["status"]
        if status != "SUCCESS":
            print(
                f"  {label}: {build_id} ({status}) - Skipping...",
                file=out_fh,
                flush=True,
            )
            continue

        output_props = build_info["output"]["properties"]
        info: _SampleBuildInfo = {
            "build_id": str(build_info["id"]),
            "commit_id": output_props["got_revision"],
            "rev_num": output_props["integration-revision-count"],
        }
        print(
            f"  {label}: {build_id} (SUCCESS, rev {info['rev_num']})",
            file=out_fh,
            flush=True,
        )
        candidates.append(info)

    if not candidates:
        print(
            f"No successful sample build IDs found for {builder} in the last "
            f"{count} entries.",
            file=out_fh,
            flush=True,
        )
        return None

    best = max(candidates, key=lambda c: c["rev_num"])
    print(f"Selected sample build {best['build_id']}.", file=out_fh, flush=True)
    return best


def _download_baseline(
    bb_tool: pathlib.Path,
    builder_name: str,
    count: int,
    out_dir: str,
    state_file: str,
    out_fh: TextIO,
    project: str,
) -> None:
    sample_build = _find_sample_build(
        bb_tool,
        builder_name,
        count=count,
        state_file=state_file,
        out_fh=out_fh,
        project=project,
    )
    if sample_build is not None:
        out_fh.write(f"Triggering download to {out_dir}...\n")
        out_fh.flush()
        _download_metrics(bb_tool, sample_build["build_id"], out_dir, out_fh)


def _compare_builds(
    bb_tool: pathlib.Path,
    build_ids: Sequence[str],
    out_fh: TextIO,
    dest_dir: str | None = None,
    dir_names: Sequence[str] | None = None,
) -> None:
    if dir_names is None:
        dir_names = [f"build_{_normalize_build_id(b)}" for b in build_ids]

    if len(dir_names) != len(build_ids):
        raise ValueError("dir_names must have the same length as build_ids")

    def _do_download_and_compare(target_dir: str) -> None:
        results_dirs = []
        for build_id, dir_name in zip(build_ids, dir_names):
            build_dir = os.path.join(target_dir, dir_name)
            out_fh.write(
                f"Downloading results from build {build_id} into {build_dir}...\n"
            )
            out_fh.flush()
            _download_metrics(bb_tool, build_id, build_dir, out_fh)
            results_dirs.append(build_dir)

        out_fh.write("Comparing performance results:\n\n")
        out_fh.flush()
        perfcompare.ComparePerf(results_dirs, out_fh)

    if dest_dir:
        os.makedirs(dest_dir, exist_ok=True)
        _do_download_and_compare(dest_dir)
    else:
        with tempfile.TemporaryDirectory(
            prefix="perfcompare_builds_"
        ) as temp_dir:
            _do_download_and_compare(temp_dir)


def _perfcompare_cl(
    bb_tool: pathlib.Path,
    gerrit_url: str,
    builder: str,
    project: str,
    out_fh: TextIO,
    bucket: str | None,
    runs_per_shard: int,
    count: int,
    state_file: str,
    dest_dir: str | None,
    dry_run: bool,
) -> None:
    sample_build = _find_sample_build(
        bb_tool,
        builder,
        count=count,
        state_file=state_file,
        out_fh=out_fh,
        project=project,
    )
    if sample_build is None:
        raise RuntimeError(
            f"No successful sample build found for builder '{builder}' "
            f"in project '{project}' in the last {count} entries."
        )

    base_revision = sample_build["commit_id"]
    baseline_build_id = sample_build["build_id"]

    out_fh.write(
        f"Using sample build {baseline_build_id} with revision {base_revision} as baseline.\n"
    )
    out_fh.flush()

    if bucket is None:
        target_bucket = "try" if project == "fuchsia" else "global.try"
    else:
        target_bucket = bucket
    builder_target = f"{project}/{target_bucket}/{builder}"

    host = (
        "fuchsia.googlesource.com"
        if project == "fuchsia"
        else "turquoise-internal.googlesource.com"
    )
    commit_url = f"https://{host}/integration/+/{base_revision}"

    cmd = [
        bb_tool,
        "add",
        "-json",
        "-cl",
        gerrit_url,
        "-commit",
        commit_url,
        # Declare that the commit passed in "-commit" comes from the "main"
        # branch.  By default, "bb add" uses refs/heads/master for -ref,
        # which can trigger a bug in LUCI Analysis (see
        # https://fxbug.dev/530231392).  LUCI Analysis probably won't look
        # at these try builds, so this might not be necessary, but we pass
        # it just in case and for consistency.
        "-ref",
        "refs/heads/main",
        # Tag to help identify builds triggered using this tool.
        "-t",
        "perfcompare_with_cl:",
        "-p",
        f"runs_per_shard={runs_per_shard}",
        "-p",
        "perf_tests_only=true",
        # Using these options is necessary for applying a CL against a
        # past revision.  However, using cherry_pick_patches will only
        # apply a single CL, not a stack of CLs.  We should address
        # this in future to allow applying a stack of CLs.
        "-p",
        '$fuchsia/checkout={"cherry_pick_patches": true, "respect_gitiles_commit_with_gerrit_change": true}',
        builder_target,
    ]

    if dry_run:
        out_fh.write(f"{shlex.join(str(arg) for arg in cmd)}\n")
        out_fh.flush()
        return

    out_fh.write(f"Triggering try build on {builder_target}...\n")
    out_fh.flush()
    add_stdout = subprocess.check_output(cmd, text=True)
    new_build = json.loads(add_stdout)
    new_build_id = str(new_build["id"])

    out_fh.write(f"Triggered try build {new_build_id}\n")
    out_fh.write(f"  Build URL: https://ci.chromium.org/b/{new_build_id}\n")
    out_fh.write(
        "  To compare builds manually, run: "
        "python3 src/testing/perfcompare/perfcompare.py compare_builds "
        f"{baseline_build_id} {new_build_id}\n"
    )
    out_fh.write(
        f"Waiting for build {new_build_id} to complete (using bb collect)...\n"
    )
    out_fh.flush()

    collect_cmd = [
        bb_tool,
        "collect",
        "-interval",
        "20s",
        "-json",
        new_build_id,
    ]
    collect_stdout = subprocess.check_output(collect_cmd, text=True)
    final_build = json.loads(collect_stdout)
    status = final_build["status"]

    out_fh.write(f"Build {new_build_id} finished with status: {status}\n")
    out_fh.flush()

    _compare_builds(
        bb_tool,
        [baseline_build_id, new_build_id],
        out_fh,
        dest_dir=dest_dir,
        dir_names=["without_cl", "with_cl"],
    )


def _extract_metrics(
    suite_prefix: str, data_dir: str, out_file: str, out_fh: TextIO
) -> None:
    target_dir = pathlib.Path(data_dir)
    perfcompare_dirs = (target_dir / "with_cl", target_dir / "without_cl")
    if all(p.is_dir() for p in perfcompare_dirs):
        if not out_file:
            raise ValueError(
                "Error: --out_file is required when data_dir contains results from multiple builds."
            )
        with open(perfcompare_dirs[0] / out_file, "w") as f:
            _process_files(suite_prefix, perfcompare_dirs[0], f, out_fh)
        with open(perfcompare_dirs[1] / out_file, "w") as f:
            _process_files(suite_prefix, perfcompare_dirs[1], f, out_fh)

    elif out_file:
        with open(out_file, "w") as f:
            _process_files(suite_prefix, target_dir, f, out_fh)

    else:
        _process_files(suite_prefix, target_dir, out_fh, out_fh)


def _process_files(
    suite_prefix: str,
    search_dir: pathlib.Path,
    out_file: TextIO,
    out_fh: TextIO,
) -> None:
    """Finds and processes all *.fuchsiaperf.json files in a single pass."""
    fuchsia_perf_files = sorted(search_dir.rglob("*.fuchsiaperf.json"))

    aggregated_results = collections.defaultdict(
        lambda: collections.defaultdict(list)
    )

    for file_path in fuchsia_perf_files:
        try:
            with open(file_path) as f:
                data = json.load(f)
                for record in data:
                    suite = record.get("test_suite")
                    label = record.get("label")

                    if suite and suite.startswith(suite_prefix):
                        # We just take the mean if there are multiple values.
                        # This is lossy, but it's the most sensical thing we can
                        # do when aggregating multiple runs for output in CSV.
                        value = statistics.mean(record["values"])
                        aggregated_results[suite][label].append(value)
        except json.JSONDecodeError as e:
            raise RuntimeError(
                f"Malformed JSON in file {file_path}: {e}"
            ) from e

    for suite, metrics in sorted(aggregated_results.items()):
        for metric, values in sorted(metrics.items()):
            values_str = ",".join(map(str, values))
            out_file.write(f"{suite},{metric},{values_str}\n")


def _get_build_info(
    bb_tool: pathlib.Path, build_id: str, out_fh: TextIO
) -> _BuildInfo:
    """Uses the `bb` tool to get a build's output properties and steps."""
    cmd = [
        bb_tool,
        "get",
        "-fields",
        "output.properties,steps",
        "-json",
        build_id,
    ]
    out_fh.write(f"Fetching build info for {build_id} using bb...\n")
    result = subprocess.run(cmd, capture_output=True, text=True, check=True)

    try:
        return typing.cast(_BuildInfo, json.loads(result.stdout))
    except json.JSONDecodeError as e:
        raise RuntimeError(f"Failed to parse bb output as JSON: {e}") from e


def _get_perf_dataset(
    properties: _BuildOutputProperties,
) -> tuple[str, str] | None:
    """Returns the (CAS instance, digest) of a build's aggregated perf dataset.

    Returns None if the build did not publish an aggregated dataset.
    """
    digest = properties.get("perf_dataset_digest") or properties.get(
        "perfcompare_dataset_digest"
    )
    if not digest:
        return None
    return properties["cas_instance"], digest


def _download_from_cas(
    cas_tool: pathlib.Path,
    instance: str,
    digest: str,
    out_dir: str,
    out_fh: TextIO,
) -> None:
    """Uses the hermetic `cas` binary to download the specified digest."""
    cmd = [
        cas_tool,
        "download",
        "-digest",
        digest,
        "-cas-instance",
        instance,
        "-dir",
        out_dir,
    ]
    out_fh.write(f"Downloading from cas to {out_dir}...\n")
    subprocess.run(cmd, check=True)


def _extract_task_outputs_from_steps(
    steps: Collection[_BuildStep],
) -> list[tuple[str, str]]:
    """Extracts CAS (instance, digest) pairs of test task outputs.

    Returns them sorted so that boot directories are numbered
    deterministically. A task linked from more than one step is returned
    once, so that its results are not counted twice.
    """
    return sorted(
        {
            (match.group(1), match.group(2))
            for step in steps
            for match in _TASK_OUTPUTS_LINK_REGEX.finditer(
                step.get("summaryMarkdown", "")
            )
        }
    )


def _download_task_results(
    cas_tool: pathlib.Path,
    build_id: str,
    steps: Collection[_BuildStep],
    failed_tests: Set[str],
    out_dir: str,
    out_fh: TextIO,
) -> None:
    """Downloads perf results from a build's test tasks into out_dir/by_boot.

    This reproduces the layout of the aggregated perf dataset: each task that
    produced perf results gets its own boot directory, holding only its
    *.fuchsiaperf.json files from passing tests. Other task outputs (traces,
    logs, snapshots) can be gigabytes per task and are not downloaded.
    """
    task_outputs = _extract_task_outputs_from_steps(steps)
    if not task_outputs:
        raise RuntimeError(
            f"No task outputs found in build steps for {build_id}"
        )

    by_boot_dir = os.path.join(out_dir, "by_boot")
    # Check this before downloading anything, rather than letting the
    # os.rename() below fail after all the downloads.
    if os.path.lexists(by_boot_dir):
        raise RuntimeError(
            f"{by_boot_dir} already exists. "
            "Use an empty output directory to avoid mixing results."
        )

    out_fh.write(
        f"Listing perf results in {len(task_outputs)} task outputs...\n"
    )
    results_per_task = _parallel_map(
        lambda task: _list_perf_results(
            cas_tool, task[0], task[1], failed_tests
        ),
        task_outputs,
    )
    boots = [
        (instance, results)
        for (instance, _), results in zip(task_outputs, results_per_task)
        if results
    ]
    if not boots:
        raise RuntimeError(
            f"No {_PERF_RESULTS_SUFFIX} files found in task outputs for "
            f"build {build_id}"
        )

    # Download into a staging directory so that a failed download does not
    # leave an incomplete by_boot directory that looks like a valid dataset.
    with tempfile.TemporaryDirectory(
        prefix=".by_boot.", dir=out_dir
    ) as staging_dir:
        staged_by_boot_dir = os.path.join(staging_dir, "by_boot")
        os.mkdir(staged_by_boot_dir)
        downloads = []
        for boot_idx, (instance, results) in enumerate(boots):
            boot_dir = os.path.join(staged_by_boot_dir, f"boot{boot_idx:06d}")
            for rel_path, digest in results:
                downloads.append(
                    (instance, digest, os.path.join(boot_dir, rel_path))
                )
        out_fh.write(
            f"Downloading {len(downloads)} perf results files from "
            f"{len(boots)} tasks to {by_boot_dir}...\n"
        )
        _parallel_map(
            lambda download: _download_file_from_cas(
                cas_tool, download[0], download[1], download[2]
            ),
            downloads,
        )
        os.rename(staged_by_boot_dir, by_boot_dir)


def _list_perf_results(
    cas_tool: pathlib.Path,
    instance: str,
    digest: str,
    failed_tests: Set[str],
) -> list[tuple[str, str]]:
    """Lists the perf results files in a task's CAS output tree.

    Returns sorted (path, file digest) pairs, with paths relative to the
    task's results directory, excluding results from failed_tests.
    """
    cmd = [cas_tool, "tree", "-cas-instance", instance, "-digest", digest]
    result = subprocess.run(cmd, capture_output=True, text=True, check=True)
    tree = json.loads(result.stdout)
    # testrunner names each test's output directory after the test with
    # colons removed and then URL-escaped (see Record() in
    # //tools/testing/testrunner/outputs.go). Unescaping cannot restore the
    # colons, so remove them from the failed test names before comparing.
    failed_tests_munged = {name.replace(":", "") for name in failed_tests}
    results = []
    for path, entry in tree["files"].items():
        if not path.endswith(_PERF_RESULTS_SUFFIX):
            continue
        rel_path = path.removeprefix(_TASK_RESULTS_PREFIX)
        test_name = urllib.parse.unquote(rel_path.split("/", 1)[0])
        if test_name not in failed_tests_munged:
            results.append((rel_path, entry["digest"]))
    return sorted(results)


def _download_file_from_cas(
    cas_tool: pathlib.Path, instance: str, digest: str, dest: str
) -> None:
    """Uses the hermetic `cas` binary to download a single file."""
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    cmd = [
        cas_tool,
        "download",
        "-cas-instance",
        instance,
        "-digest",
        digest,
        "-file",
        dest,
    ]
    subprocess.run(cmd, check=True)


def _parallel_map(fn: Callable[[T], R], items: Collection[T]) -> list[R]:
    """Returns [fn(item) for item in items], running calls concurrently.

    If any call raises, calls that have not started are cancelled, and the
    exception is re-raised once the running calls finish.
    """
    with concurrent.futures.ThreadPoolExecutor(_MAX_CAS_JOBS) as executor:
        futures = [executor.submit(fn, item) for item in items]
        try:
            for future in concurrent.futures.as_completed(futures):
                future.result()
            return [future.result() for future in futures]
        finally:
            for future in futures:
                future.cancel()


def _get_build_details(
    bb_tool: pathlib.Path, build_id: str
) -> _BuildStatusInfo | None:
    """Uses the `bb` tool to get status and metadata for a build."""
    build_id = _normalize_build_id(build_id)
    cmd = [
        bb_tool,
        "get",
        "-fields",
        _SAMPLE_BUILD_FIELDS,
        "-json",
        build_id,
    ]
    try:
        result = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return typing.cast(_BuildStatusInfo, json.loads(result.stdout))
    except (subprocess.CalledProcessError, json.JSONDecodeError):
        return None


def _check_bb_auth(bb_tool: pathlib.Path) -> None:
    """Checks if the user is authenticated with buildbucket."""
    result = subprocess.run(
        [bb_tool, "auth-info"], capture_output=True, text=True
    )
    if result.returncode != 0:
        raise RuntimeError(
            'Error: "bb auth-info" returned an error, indicating that you are '
            "not authenticated with Buildbucket.\n"
            f"Please run: {bb_tool} auth-login"
        )


def _find_bb_tool() -> pathlib.Path:
    """Finds the path to the hermetic `bb` binary in the Fuchsia checkout."""
    fuchsia_dir = _ensure_fuchsia_dir()
    bb_path = fuchsia_dir / "prebuilt" / "tools" / "buildbucket" / "bb"

    if not bb_path.exists():
        raise RuntimeError(
            f"Could not find `bb` tool at expected location: {bb_path}"
        )

    return bb_path


def _find_cas_tool() -> pathlib.Path:
    """Finds the path to the hermetic `cas` binary in the Fuchsia checkout."""
    fuchsia_dir = _ensure_fuchsia_dir()
    cas_path = fuchsia_dir / "prebuilt" / "tools" / "cas" / "cas"

    if not cas_path.exists():
        raise RuntimeError(
            f"Could not find `cas` tool at expected location: {cas_path}"
        )

    return cas_path


def _ensure_fuchsia_dir() -> pathlib.Path:
    fuchsia_dir = os.environ.get("FUCHSIA_DIR")
    if not fuchsia_dir:
        raise RuntimeError(
            "FUCHSIA_DIR environment variable is not set. Are you running via `fx`?"
        )
    return pathlib.Path(fuchsia_dir)
