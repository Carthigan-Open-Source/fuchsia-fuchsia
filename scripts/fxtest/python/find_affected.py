# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
import asyncio
import contextlib
import dataclasses
import os
import tempfile
from collections.abc import Collection, Mapping, Sequence

import args
import async_utils.command as command
import environment
import event
import execution
import fx_cmd.lib as fx_cmd_lib
import statusinfo

_INVALID_PURE_LABELS = frozenset({"", "//", "@", "@@", "@//", "@@//"})


@dataclasses.dataclass(frozen=True)
class BuildConfig:
    """Represents a product/board configuration for finding affected tests."""

    product_board: str
    with_args: Sequence[str]


_BUILD_CONFIGURATIONS = (
    BuildConfig("core.x64", ("//bundles/buildbot/core",)),
    BuildConfig("core.arm64", ("//bundles/buildbot/core",)),
    BuildConfig("minimal.x64", ("//bundles/buildbot/minimal",)),
    BuildConfig("minimal.arm64", ("//bundles/buildbot/minimal",)),
    BuildConfig("bringup_with_tests.x64", ("//bundles/buildbot/bringup",)),
    BuildConfig("bringup_with_tests.arm64", ("//bundles/buildbot/bringup",)),
)


async def get_diff_base(recorder: event.EventRecorder | None = None) -> str:
    """Determines the base commit for diffing, aligning with fx format-code."""
    upstream_res = await execution.run_command(
        "git",
        "rev-parse",
        "--abbrev-ref",
        "--symbolic-full-name",
        "@{u}",
        recorder=recorder,
    )
    upstream = ""
    if (
        upstream_res is not None
        and upstream_res.return_code == 0
        and upstream_res.stdout
    ):
        upstream = upstream_res.stdout.strip()

    if not upstream:
        ancestor_res = await execution.run_command(
            "git",
            "merge-base",
            "--is-ancestor",
            "origin/main",
            "HEAD",
            recorder=recorder,
        )
        if ancestor_res is not None and ancestor_res.return_code == 0:
            upstream = "origin/main"
        else:
            ancestor_res = await execution.run_command(
                "git",
                "merge-base",
                "--is-ancestor",
                "JIRI_HEAD",
                "HEAD",
                recorder=recorder,
            )
            if ancestor_res is not None and ancestor_res.return_code == 0:
                ancestor_res2 = await execution.run_command(
                    "git",
                    "merge-base",
                    "--is-ancestor",
                    "JIRI_HEAD",
                    "origin/main",
                    recorder=recorder,
                )
                if ancestor_res2 is not None and ancestor_res2.return_code == 0:
                    mb_res = await execution.run_command(
                        "git",
                        "merge-base",
                        "HEAD",
                        "origin/main",
                        recorder=recorder,
                    )
                    if (
                        mb_res is not None
                        and mb_res.return_code == 0
                        and mb_res.stdout
                    ):
                        upstream = mb_res.stdout.strip()
                else:
                    upstream = "JIRI_HEAD"
            else:
                upstream = "HEAD"

    if upstream == "HEAD":
        return "HEAD"

    rev_list_res = await execution.run_command(
        "git",
        "rev-list",
        "HEAD",
        f"^{upstream}",
        "--",
        recorder=recorder,
    )

    if (
        rev_list_res is not None
        and rev_list_res.return_code == 0
        and rev_list_res.stdout
    ):
        lines = rev_list_res.stdout.splitlines()
        if lines:
            local_commit = lines[-1].strip()
            parent_res = await execution.run_command(
                "git",
                "rev-parse",
                f"{local_commit}^",
                recorder=recorder,
            )
            if (
                parent_res is not None
                and parent_res.return_code == 0
                and parent_res.stdout
            ):
                return parent_res.stdout.strip()

    return "HEAD"


async def get_dirty_files(
    fuchsia_dir: str,
    affected_since: str | None = None,
    recorder: event.EventRecorder | None = None,
) -> list[str] | None:
    """Invokes git to identify modified files.

    Args:
        fuchsia_dir: The Fuchsia directory.
        affected_since: If set, compare against this commit/branch instead of checking uncommitted files.
        recorder: The event recorder.

    Returns:
        A list of modified files relative to fuchsia_dir, or None if clean/invalid.
    """
    normalized_since: str | None = None
    if affected_since is not None:
        stripped_since = affected_since.strip()
        if not stripped_since or stripped_since.startswith("-"):
            if recorder is not None:
                recorder.emit_warning_message(
                    f"Invalid git revision for --affected-since: {affected_since!r}"
                )
            return None
        normalized_since = stripped_since

    toplevel_res = await execution.run_command(
        "git",
        "rev-parse",
        "--show-toplevel",
        recorder=recorder,
    )
    if toplevel_res is None or toplevel_res.return_code != 0:
        if recorder is not None:
            stdout = toplevel_res.stdout if toplevel_res is not None else "None"
            stderr = toplevel_res.stderr if toplevel_res is not None else "None"
            recorder.emit_instruction_message(
                "ERROR: You must run fx test from inside a git repository to use --show-affected-tests.\n"
                f"STDOUT: {stdout}\n"
                f"STDERR: {stderr}"
            )
        return None

    repo_root = toplevel_res.stdout.strip() if toplevel_res.stdout else ""
    if recorder is not None:
        recorder.emit_instruction_message(f"Querying repository: {repo_root}")

    diff_base = (
        normalized_since
        if normalized_since is not None
        else await get_diff_base(recorder=recorder)
    )

    if recorder is not None:
        recorder.emit_instruction_message(
            f"Querying files changed since {diff_base}"
        )

    diff_res = await execution.run_command(
        "git",
        "diff",
        "--name-only",
        "-z",
        diff_base,
        "--",
        recorder=recorder,
    )

    if diff_res is None or diff_res.return_code != 0:
        if recorder is not None:
            stdout = diff_res.stdout if diff_res is not None else "None"
            stderr = diff_res.stderr if diff_res is not None else "None"
            recorder.emit_warning_message(
                f"Failed to run git diff against {diff_base}\n"
                f"STDOUT: {stdout}\n"
                f"STDERR: {stderr}"
            )
        return None

    dirty_files: list[str] = []
    for raw_file in diff_res.stdout.split("\0"):
        if raw_file and "\n" not in raw_file and "\r" not in raw_file:
            abs_path = os.path.join(repo_root, raw_file)
            dirty_files.append(os.path.relpath(abs_path, fuchsia_dir))

    if not dirty_files:
        msg = (
            f"\nNo files changed since {normalized_since}."
            if normalized_since is not None
            else "\nYour repository is completely clean. No files are modified, so no tests are affected."
        )
        if recorder is not None:
            recorder.emit_instruction_message(msg)
        return None

    return dirty_files


@dataclasses.dataclass(frozen=True)
class AffectedResult:
    """Represents a single affected test target result from the build API."""

    label: str
    is_host: bool


@dataclasses.dataclass(frozen=True)
class GatheredResult:
    """Represents the set of affected tests for a specific build configuration."""

    product_board: str
    affected_results: list[AffectedResult]


@dataclasses.dataclass(frozen=True)
class FormattedResult:
    """Represents the aggregated configuration info for a specific test label."""

    is_host: bool
    pb_configs: list[str]


@dataclasses.dataclass(frozen=True)
class AffectedTarget:
    """Represents a matched affected test target formatted for display."""

    pure_label: str
    pb_configs: list[str]
    command: str
    is_host: bool = False


def format_affected_targets(
    label_to_results: (
        Mapping[tuple[str, bool], FormattedResult]
        | Mapping[str, FormattedResult]
    ),
) -> list[AffectedTarget]:
    """Sorts and formats affected targets into their respective commands."""
    normalized: list[tuple[str, bool, FormattedResult]] = []
    for key, formatted in label_to_results.items():
        if isinstance(key, tuple):
            pure_label = key[0].partition("(")[0].strip()
            is_host = key[1]
        else:
            pure_label = key.partition("(")[0].strip()
            is_host = formatted.is_host
        normalized.append((pure_label, is_host, formatted))

    targets: list[AffectedTarget] = []
    for pure_label, is_host, formatted in sorted(
        normalized, key=lambda item: (item[0], item[1])
    ):
        cmd_prefix = "fx add-host-test" if is_host else "fx add-test"
        targets.append(
            AffectedTarget(
                pure_label,
                formatted.pb_configs,
                f"{cmd_prefix} {pure_label}",
                is_host=is_host,
            )
        )
    return targets


def format_affected_commands(targets: Sequence[AffectedTarget]) -> list[str]:
    """Formats grouped command lines for all identified affected targets."""
    commands: list[str] = []
    device_targets = tuple(
        dict.fromkeys(t.pure_label for t in targets if not t.is_host)
    )
    host_targets = tuple(
        dict.fromkeys(t.pure_label for t in targets if t.is_host)
    )
    if device_targets:
        commands.append(f"fx add-test {' '.join(device_targets)}")
    if host_targets:
        commands.append(f"fx add-host-test {' '.join(host_targets)}")
    return commands


def clean_gathered_results(
    results: Collection[GatheredResult],
) -> dict[tuple[str, bool], FormattedResult]:
    """Maps affected test labels (stripped of GN toolchains) to configured board products."""
    keyed_results: dict[tuple[str, bool], FormattedResult] = {}
    for gathered in results:
        pb = gathered.product_board
        for affected in gathered.affected_results:
            pure_label = affected.label.partition("(")[0].strip()
            if (
                pure_label in _INVALID_PURE_LABELS
                or not pure_label.startswith(("//", "@"))
                or any(ch.isspace() for ch in pure_label)
            ):
                continue
            key = (pure_label, affected.is_host)
            if key not in keyed_results:
                keyed_results[key] = FormattedResult(affected.is_host, [])
            if pb not in keyed_results[key].pb_configs:
                keyed_results[key].pb_configs.append(pb)
    return keyed_results


def parse_build_api_output(
    out_client: command.CommandOutput | None,
) -> list[AffectedResult]:
    """Parses the output from build/api/client affected_tests.

    Returns:
        A list of AffectedResult objects.
    """
    if (
        out_client is None
        or out_client.return_code != 0
        or not out_client.stdout
    ):
        return []

    parsed_results: list[AffectedResult] = []
    for line in out_client.stdout.splitlines():
        if stripped := line.strip():
            label, sep, env_name = stripped.partition(",")
            parsed_results.append(
                AffectedResult(
                    label.strip(), bool(sep) and env_name.strip() == "host"
                )
            )
    return parsed_results


async def find_affected_tests(
    fuchsia_dir: str,
    product_board: str,
    out_dir: str,
    with_args: Sequence[str],
    files_list: str,
) -> GatheredResult:
    """Configures a temporary build graph and finds affected tests using build-api-client.

    Returns:
        A GatheredResult object containing board info and affected test list.
    """
    fx = fx_cmd_lib.FxCmd(build_directory=out_dir)
    set_args = [
        "set",
        product_board,
        "--no-change-env",
        "--rbe-mode=off",
    ]
    for w in with_args:
        set_args.extend(["--with", w])

    running_cmd: command.AsyncCommand | None = None
    try:
        running_cmd = await fx.start(*set_args)
        out_set = await running_cmd.run_to_completion()
        running_cmd = None
        if out_set.return_code != 0:
            return GatheredResult(product_board, [])

        running_cmd = await command.AsyncCommand.create(
            os.path.join(fuchsia_dir, "build/api/client"),
            "--build-dir",
            out_dir,
            "affected_tests",
            f"--files-list={files_list}",
        )
        out_client = await running_cmd.run_to_completion()
        running_cmd = None
        return GatheredResult(product_board, parse_build_api_output(out_client))
    except asyncio.CancelledError:
        if running_cmd is not None:
            running_cmd.kill()
            with contextlib.suppress(
                OSError,
                RuntimeError,
                TimeoutError,
                command.AsyncCommandError,
                asyncio.CancelledError,
            ):
                await asyncio.wait_for(
                    running_cmd.run_to_completion(), timeout=5.0
                )
        raise
    except (
        OSError,
        RuntimeError,
        command.AsyncCommandError,
        fx_cmd_lib.CommandFailed,
    ):
        return GatheredResult(product_board, [])


async def get_affected_targets(
    exec_env: environment.ExecutionEnvironment,
    affected_since: str | None = None,
    recorder: event.EventRecorder | None = None,
) -> list[AffectedTarget]:
    """Orchestrates discovering which tests are affected by dirty files across several different configurations."""
    dirty_files = await get_dirty_files(
        exec_env.fuchsia_dir, affected_since, recorder
    )
    if dirty_files is None:
        return []

    if recorder is not None:
        recorder.emit_instruction_message(
            f"Found {len(dirty_files)} modified file(s)."
        )

    with tempfile.NamedTemporaryFile(
        mode="w", suffix=".txt", delete=True, encoding="utf-8"
    ) as dirty_files_file:
        dirty_files_file.write("\n".join(dirty_files) + "\n")
        # Ensure it's fully flushed to disk!
        dirty_files_file.flush()
        dirty_files_path = dirty_files_file.name

        with tempfile.TemporaryDirectory(dir=exec_env.out_dir) as out_tmp_dir:
            group_id = (
                recorder.emit_event_group(
                    "Finding affected tests",
                    queued_events=len(_BUILD_CONFIGURATIONS),
                )
                if recorder is not None
                else None
            )

            async def run_find_affected(
                config: BuildConfig,
            ) -> GatheredResult:
                child_id = (
                    recorder.emit_event_group(
                        f"Checking {config.product_board}", parent=group_id
                    )
                    if recorder is not None
                    else None
                )
                child_error: str | None = None
                try:
                    pb_slug = config.product_board.replace(".", "_")
                    out_dir = os.path.join(out_tmp_dir, pb_slug)

                    return await find_affected_tests(
                        exec_env.fuchsia_dir,
                        config.product_board,
                        out_dir,
                        config.with_args,
                        dirty_files_path,
                    )
                except BaseException as e:
                    child_error = str(e) or type(e).__name__
                    raise
                finally:
                    if recorder is not None and child_id is not None:
                        recorder.emit_end(error=child_error, id=child_id)

            group_error: str | None = None
            try:
                if recorder is not None:
                    recorder.emit_instruction_message(
                        f"Spawning parallel evaluations for {len(_BUILD_CONFIGURATIONS)} product/board configurations (this might take a minute)..."
                    )

                tasks = tuple(
                    asyncio.create_task(run_find_affected(config))
                    for config in _BUILD_CONFIGURATIONS
                )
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

                gathered_results = tuple(task.result() for task in tasks)
            except BaseException as e:
                group_error = str(e) or type(e).__name__
                raise
            finally:
                if recorder is not None and group_id is not None:
                    recorder.emit_end(error=group_error, id=group_id)

            label_to_results = clean_gathered_results(gathered_results)
            if not label_to_results:
                return []

            return format_affected_targets(label_to_results)


async def show_affected_tests(
    exec_env: environment.ExecutionEnvironment,
    flags: args.Flags,
    recorder: event.EventRecorder,
) -> None:
    """Orchestrates discovering which tests are affected by dirty files across several different configurations."""
    targets = await get_affected_targets(
        exec_env, flags.affected_since, recorder
    )

    if not targets:
        if flags.affected_since:
            empty_msg = (
                f"\nNo affected tests found for changes since {flags.affected_since} "
                "across the 6 major configurations."
            )
        else:
            empty_msg = (
                "\nNone of your modified files affect any known tests "
                "across the 6 major configurations."
            )
        recorder.emit_info_message(empty_msg)
        return

    if flags.affected_since:
        header_msg = (
            f"\nFound {len(targets)} affected test(s) for changes since "
            f"{flags.affected_since}:\n"
        )
    else:
        header_msg = (
            f"\nFound {len(targets)} affected test(s) matching your "
            "uncommitted files:\n"
        )
    recorder.emit_info_message(header_msg)

    for target in targets:
        recorder.emit_verbatim_message(
            f"{statusinfo.highlight(target.pure_label, style=flags.style)} ({', '.join(target.pb_configs)})"
        )

    for cmd in format_affected_commands(targets):
        dim_cmd = statusinfo.dim(f"\n  > {cmd}", style=flags.style)
        recorder.emit_verbatim_message(dim_cmd)
