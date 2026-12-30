# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import gc
import itertools
import json
import math
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest
import warnings
from collections.abc import Callable, Iterator, Mapping, Sequence
from typing import Any
from unittest import mock

import agents.agents as agents_lib
import args
import async_utils.command as command
import environment
import event
import execution
import test_list_file
import tests_json_file
from parameterized import parameterized

_FOO_URL = "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm"
_FOO_PKG = "fuchsia-pkg://fuchsia.com/foo"
_BOOT_URL = "fuchsia-boot:///foo#meta/foo_test.cm"
_ELF_GTEST = b"\x7fELF\x02\x01\x01\x00--gtest_filter\x00"
_ELF_GUNIT = b"\x7fELF\x02\x01\x01\x00--gunit_filter\x00"
_RUST_SH = b'#!/bin/bash\nexec host_x64/rust_test_parser host_x64/bin "$@"\n'
_GO_SH = (
    b'#!/bin/bash\nexec host_x64/go_test_parser host_x64/bin -test.v "$@"\n'
)
_SCRUBBED_ENV_KEYS = frozenset(
    {
        "FUCHSIA_NODENAME",
        "FUCHSIA_DEVICE_ADDR",
        "FUCHSIA_SSH_KEY",
        "FUCHSIA_SSH_PORT",
        "GEMINI_API_KEY",
    }
)


@dataclasses.dataclass(frozen=True)
class _GeminiCase:
    name: str
    flag: Any = 1
    api_key: str | None = "key"
    rc: int = 1
    stdout: str = "err"
    stderr: str = ""
    abort: bool = False
    expect_call: bool = False
    verbosity: str | None = None


@dataclasses.dataclass(frozen=True)
class _SkipCase:
    name: str
    expected_msg: str = "Test reported failure"
    is_host: bool = True
    skip_code: int | None = 77
    rc: int = 77
    output_flag: bool = False
    was_timeout: bool = False
    stdout: str = ""
    stderr: str = ""
    exc: type[execution.TestExecutionError] = execution.TestSkipped


def _make_exec_env(
    fuchsia_dir: str = "/fuchsia",
    out_dir: str = "/out/fuchsia",
    gemini_api_key: str | None = None,
    *,
    usb_socket_path: str | None = None,
    package_repositories_file: str | None = None,
) -> environment.ExecutionEnvironment:
    """Create an execution environment for unit tests."""
    return environment.ExecutionEnvironment(
        fuchsia_dir=fuchsia_dir,
        out_dir=out_dir,
        test_json_file="",
        disabled_ctf_tests_file="",
        log_file=None,
        test_list_file="",
        gemini_api_key=gemini_api_key,
        usb_socket_path=usb_socket_path,
        package_repositories_file=package_repositories_file,
    )


def _make_cmd_output(
    stdout: str = "",
    stderr: str = "",
    return_code: int = 0,
    *,
    was_timeout: bool = False,
) -> command.CommandOutput:
    return command.CommandOutput(
        stdout, stderr, return_code, 0.1, None, was_timeout=was_timeout
    )


def _make_test_entry(
    name: str = "foo",
    *,
    label: str = "//foo",
    os_name: str = "linux",
    path: str | None = None,
    package_url: str | None = None,
    list_cases_argument: str | None = None,
    parallel: int | None = None,
    timeout_secs: int | None = None,
    package_resolution_timeout_secs: int | None = None,
    create_no_exception_channel: bool | None = None,
    skipped_test_exit_code: int | None = None,
    is_e2e: bool = False,
    expects_ssh: bool | None = None,
    is_boot_test: bool | None = None,
    execution_entry: test_list_file.TestListExecutionEntry | None = None,
) -> test_list_file.Test:
    environments: list[tests_json_file.EnvironmentEntry] = (
        [
            tests_json_file.EnvironmentEntry(
                dimensions=tests_json_file.DimensionsEntry(device_type="AEMU")
            )
        ]
        if is_e2e
        else []
    )
    return test_list_file.Test(
        tests_json_file.TestEntry(
            tests_json_file.TestSection(
                name,
                label,
                os_name,
                path=path,
                package_url=package_url,
                list_cases_argument=list_cases_argument,
                parallel=parallel,
                timeout_secs=timeout_secs,
                package_resolution_timeout_secs=package_resolution_timeout_secs,
                create_no_exception_channel=create_no_exception_channel,
                skipped_test_exit_code=skipped_test_exit_code,
            ),
            environments=environments,
            expects_ssh=expects_ssh,
            is_boot_test=is_boot_test,
        ),
        test_list_file.TestListEntry(name, [], execution=execution_entry),
    )


def _make_host_test(
    rel_path: str,
    *,
    list_cases_argument: str | None = None,
    execution_entry: test_list_file.TestListExecutionEntry | None = None,
    is_e2e: bool = False,
    skipped_test_exit_code: int | None = None,
) -> test_list_file.Test:
    return _make_test_entry(
        rel_path,
        label=f"//{rel_path}",
        os_name="linux",
        path=rel_path,
        list_cases_argument=list_cases_argument,
        skipped_test_exit_code=skipped_test_exit_code,
        is_e2e=is_e2e,
        execution_entry=execution_entry,
    )


def _make_component_execution_entry(
    component_url: str = "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
    *,
    realm: str | None = "foo_tests",
    max_severity_logs: str | None = "INFO",
    min_severity_logs: str | None = "TRACE",
    test_filters: list[str] | None = None,
) -> test_list_file.TestListExecutionEntry:
    return test_list_file.TestListExecutionEntry(
        component_url,
        realm=realm,
        max_severity_logs=max_severity_logs,
        min_severity_logs=min_severity_logs,
        test_filters=test_filters,
    )


def _make_test_execution(
    test: test_list_file.Test,
    cli_flags: Sequence[str] = (),
    *,
    exec_env: environment.ExecutionEnvironment | None = None,
    device_env: environment.DeviceEnvironment | None = None,
    package_resolution_cache: execution.PackageResolutionCache | None = None,
    output_index_counter: Iterator[int] | None = None,
    registered_targets_path: str | None = None,
) -> tuple[execution.TestExecution, args.Flags]:
    parsed_flags = args.parse_args(list(cli_flags))
    return (
        execution.TestExecution(
            test,
            exec_env or _make_exec_env(),
            parsed_flags,
            device_env=device_env,
            package_resolution_cache=package_resolution_cache,
            output_index_counter=output_index_counter,
            registered_targets_path=registered_targets_path,
        ),
        parsed_flags,
    )


def _write_package_repo_fixture(
    tmp_dir: str, targets: Mapping[str, Mapping[str, Any]]
) -> str:
    repos_file = os.path.join(tmp_dir, "package-repositories.json")
    with open(repos_file, "w", encoding="utf-8") as f:
        json.dump([{"targets": "targets.json"}], f)
    with open(
        os.path.join(tmp_dir, "targets.json"), "w", encoding="utf-8"
    ) as f:
        json.dump({"signed": {"targets": dict(targets)}}, f)
    return repos_file


async def _collect_messages(
    recorder: event.EventRecorder, level: event.MessageLevel
) -> Sequence[str]:
    return tuple(
        [
            e.payload.user_message.value
            async for e in recorder.iter()
            if e.payload is not None
            and e.payload.user_message is not None
            and e.payload.user_message.level == level
        ]
    )


_EXEC_FOO = test_list_file.TestListExecutionEntry(_FOO_URL)
_EXEC_BOOT = test_list_file.TestListExecutionEntry(_BOOT_URL)

_COMPONENT_FLAG_CASES = (
    ("default_severity", (), (("--max-severity-logs", "INFO"),), ()),
    ("default_syslog", (), (("--capture-syslog",),), ()),
    ("no_syslog", ("--no-capture-syslog",), (), ("--capture-syslog",)),
    (
        "min_severity",
        ("--min-severity-logs", "DEBUG"),
        (("--min-severity-logs", "DEBUG"),),
        (),
    ),
    (
        "no_restrict_logs",
        ("--no-restrict-logs",),
        (("--min-severity-logs", "TRACE"),),
        ("--max-severity-logs",),
    ),
    (
        "default_disabled",
        (),
        (("--min-severity-logs", "TRACE"),),
        ("--run-disabled",),
    ),
    (
        "run_disabled",
        ("--also-run-disabled-tests",),
        (("--run-disabled",), ("--min-severity-logs", "TRACE")),
        (),
    ),
    (
        "moniker_on",
        ("--show-full-moniker-in-logs",),
        (("--show-full-moniker-in-logs",),),
        (),
    ),
    (
        "moniker_off",
        ("--no-show-full-moniker-in-logs",),
        (),
        ("--show-full-moniker-in-logs",),
    ),
    ("no_outdir", (), (), ("--output-directory",)),
    (
        "outdir",
        ("--ffx-output-directory", "foo"),
        (("--output-directory", "foo/0"),),
        (),
    ),
    ("extra_args", ("--", "--foo"), (("--", "--foo"),), ()),
)

_GEMINI_CASES = tuple(
    (c.name, c)
    for c in (
        _GeminiCase("on_success", rc=0, stdout="ok"),
        _GeminiCase(
            "verbosity_and_env_key",
            flag=3,
            api_key="secret_123",
            stdout="some error",
            expect_call=True,
            verbosity="3",
        ),
        _GeminiCase("no_api_key", api_key=None, stdout="some error"),
        _GeminiCase(
            "surrogate_and_clamped_verbosity",
            flag=99,
            stdout="",
            stderr="bad\ud800err",
            expect_call=True,
            verbosity="3",
        ),
        _GeminiCase("aborted", flag=2, abort=True),
        _GeminiCase("bool_flag", flag=True),
        _GeminiCase("zero_flag", flag=0),
    )
)

_SKIP_CASES = tuple(
    (c.name, c)
    for c in (
        _SkipCase(
            "stdout", "SKIP: LEAN_BIN_DIR", stdout="SKIP: LEAN_BIN_DIR\n"
        ),
        _SkipCase(
            "stderr", "missing toolchains", stderr="missing toolchains\n"
        ),
        _SkipCase(
            "both_streams", "skip\nset env", stdout="skip\n", stderr="set env\n"
        ),
        _SkipCase(
            "empty_fallback",
            "Test exited with skip status (exit code 77).",
            stdout="  \n",
        ),
        _SkipCase(
            "custom_42",
            "Test exited with skip status (exit code 42).",
            skip_code=42,
            rc=42,
        ),
        _SkipCase(
            "output_flag_concise",
            "Test exited with skip status (exit code 77).",
            output_flag=True,
            stdout="SKIP: verbose\n",
            stderr="detail\n",
        ),
        _SkipCase(
            "unset_code", skip_code=None, stderr="err", exc=execution.TestFailed
        ),
        _SkipCase(
            "zero_code", skip_code=0, stderr="err", exc=execution.TestFailed
        ),
        _SkipCase(
            "mismatch_code", rc=1, stderr="err", exc=execution.TestFailed
        ),
        _SkipCase(
            "timeout_wins",
            "Test exceeded runtime",
            was_timeout=True,
            exc=execution.TestTimeout,
        ),
        _SkipCase(
            "non_host_fails",
            is_host=False,
            stdout="component error",
            exc=execution.TestFailed,
        ),
    )
)


class _ExecutionTestCase(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._unraisable_events: list[sys.UnraisableHookArgs] = []
        self._loop_exceptions: list[dict[str, Any]] = []
        self._orig_unraisablehook = sys.unraisablehook
        sys.unraisablehook = self._unraisable_events.append
        self._warnings_cm = warnings.catch_warnings(record=True)
        self._caught_warnings = self._warnings_cm.__enter__()
        warnings.simplefilter("always", ResourceWarning)
        self.addCleanup(self._verify_no_leaks)

        scrub = frozenset(agents_lib.get_agent_env_vars()) | _SCRUBBED_ENV_KEYS
        clean_env = {k: v for k, v in os.environ.items() if k not in scrub}
        env_patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)

    async def asyncSetUp(self) -> None:
        await super().asyncSetUp()
        loop = asyncio.get_running_loop()
        loop.set_exception_handler(
            lambda _loop, ctx: self._loop_exceptions.append(ctx)
        )

    def _verify_no_leaks(self) -> None:
        gc.collect()
        self._warnings_cm.__exit__(None, None, None)
        sys.unraisablehook = self._orig_unraisablehook
        self.assertSequenceEqual(
            tuple(
                w
                for w in self._caught_warnings
                if issubclass(w.category, ResourceWarning)
            ),
            (),
        )
        self.assertSequenceEqual(self._unraisable_events, ())
        self.assertSequenceEqual(self._loop_exceptions, ())

    def assertContainsSublist(
        self, target: Sequence[Any], data: Sequence[Any]
    ) -> None:
        self.assertNotEqual(len(target), 0, "Target list cannot be empty")
        target_list = list(target)
        data_list = list(data)
        for idx, val in enumerate(data_list):
            if (
                val == target_list[0]
                and data_list[idx : idx + len(target_list)] == target_list
            ):
                return
        self.fail(f"List {target_list} is not a sublist of {data_list}")


class TestExecution(_ExecutionTestCase):
    async def test_run_command(self) -> None:
        """Test that run_command works with and without events and redacts API keys."""
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "temp-file.txt").write_text("", encoding="utf-8")

            output = await execution.run_command(
                "ls", "temp-file.txt", env={"CWD": tmp}
            )
            assert output is not None
            self.assertEqual(output.return_code, 0)

            recorder = event.EventRecorder()
            recorder.emit_init()
            caller_env = {
                "CWD": tmp,
                "MY_API_KEY": "secret-val",
                "gemini_api_key": "lower-secret",
            }
            output = await execution.run_command(
                "ls", "temp-file.txt", env=caller_env, recorder=recorder
            )
            assert output is not None
            self.assertEqual(output.return_code, 0)
            caller_env["MUTATED_AFTER"] = "1"
            recorder.emit_end()

            events = [e async for e in recorder.iter()]
            self.assertGreater(len(events), 4)
            prog_starts = [
                e.payload.program_execution
                for e in events
                if e.payload is not None
                and e.payload.program_execution is not None
            ]
            self.assertEqual(len(prog_starts), 1)
            assert prog_starts[0].environment is not None
            self.assertEqual(
                prog_starts[0].environment["MY_API_KEY"], "<REDACTED>"
            )
            self.assertEqual(
                prog_starts[0].environment["gemini_api_key"], "<REDACTED>"
            )
            self.assertNotIn("MUTATED_AFTER", prog_starts[0].environment)

            # Empty env dict is preserved (not coerced to None) and copied defensively.
            empty_recorder = event.EventRecorder()
            empty_recorder.emit_init()
            empty_env: dict[str, str] = {}
            empty_out = await execution.run_command(
                "ls", tmp, env=empty_env, recorder=empty_recorder
            )
            assert empty_out is not None
            self.assertEqual(empty_out.return_code, 0)
            empty_env["MUTATED_EMPTY"] = "1"
            empty_recorder.emit_end()
            empty_starts = [
                e.payload.program_execution
                async for e in empty_recorder.iter()
                if e.payload is not None
                and e.payload.program_execution is not None
            ]
            self.assertEqual(len(empty_starts), 1)
            self.assertEqual(empty_starts[0].environment, {})
            self.assertIsNot(empty_starts[0].environment, empty_env)

    async def test_run_command_failure(self) -> None:
        """Test that running an invalid command emits an error event."""
        recorder = event.EventRecorder()
        recorder.emit_init()
        output = await execution.run_command(
            "___invalid_command_name___", recorder=recorder
        )
        recorder.emit_end()
        events = [e async for e in recorder.iter()]
        self.assertIsNone(output)
        self.assertTrue(any(e.error is not None for e in events))

    @parameterized.expand(_COMPONENT_FLAG_CASES)
    async def test_test_execution_component(
        self,
        _name: str,
        flag_list: Sequence[str],
        present: Sequence[Sequence[str]],
        absent: Sequence[str],
    ) -> None:
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="fuchsia",
                execution_entry=_make_component_execution_entry(
                    test_filters=["-foo", "-bar"]
                ),
            ),
            ("--no-use-package-hash", *flag_list),
        )
        cmd = test.command_line()
        self.assertContainsSublist(
            (
                "fx",
                "--dir",
                "/out/fuchsia",
                "ffx",
                "test",
                "run",
                "--realm",
                "foo_tests",
            ),
            cmd,
        )
        self.assertContainsSublist(
            (
                "--no-cases-equals-success",
                "--test-filter",
                "-foo",
                "--test-filter",
                "-bar",
            ),
            cmd,
        )
        self.assertContainsSublist((_FOO_URL,), cmd)
        for seq in present:
            self.assertContainsSublist(seq, cmd)
        for flag in absent:
            self.assertNotIn(flag, cmd)
        self.assertFalse(test.is_hermetic())
        self.assertFalse(test.is_host_test())
        self.assertIsNone(test.environment())
        self.assertTrue(test.should_symbolize())

    @parameterized.expand(
        (
            ("default_parallel", None, None, None, ()),
            ("spec_parallel", 1, None, None, ("--parallel", "1")),
            ("cli_overrides_spec", 4, 2, None, ("--parallel", "2")),
            ("default_exc_channel", None, None, None, ()),
            ("no_exc_channel", None, None, True, ("--no-exception-channel",)),
        )
    )
    async def test_test_execution_component_spec_options(
        self,
        _name: str,
        spec_parallel: int | None,
        flag_parallel: int | None,
        no_exc_channel: bool | None,
        expected_args: Sequence[str],
    ) -> None:
        cli = ["--no-use-package-hash"]
        if flag_parallel is not None:
            cli.extend(["--parallel-cases", str(flag_parallel)])
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="fuchsia",
                parallel=spec_parallel,
                create_no_exception_channel=no_exc_channel,
                execution_entry=_make_component_execution_entry(),
            ),
            cli,
        )
        self.assertSequenceEqual(
            test.command_line(),
            (
                "fx",
                "--dir",
                "/out/fuchsia",
                "ffx",
                "test",
                "run",
                "--realm",
                "foo_tests",
                "--max-severity-logs",
                "INFO",
                "--min-severity-logs",
                "TRACE",
                *expected_args,
                "--capture-syslog",
                "--timeout",
                "300",
                _FOO_URL,
            ),
        )

    async def test_test_execution_pure_device_test_with_path(self) -> None:
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="linux",
                package_url=_FOO_URL,
                path="bin/test_component_wrapper.sh",
                parallel=3,
                execution_entry=_make_component_execution_entry(),
            ),
            (
                "--test-filter",
                "Case*",
                "--also-run-disabled-tests",
                "--show-full-moniker-in-logs",
                "--break-on-failure",
                "--",
                "--some_extra_arg",
            ),
        )
        self.assertTrue(test._is_pure_device_test())
        self.assertFalse(test.is_host_test())
        self.assertTrue(test._test.is_pure_device_test())
        self.assertFalse(test._test.is_e2e_test())
        self.assertSequenceEqual(
            test.command_line(),
            (
                "/out/fuchsia/bin/test_component_wrapper.sh",
                "--realm=foo_tests",
                "--max-severity-logs=INFO",
                "--min-severity-logs=TRACE",
                "--max-concurrent-test-case-runs=3",
                "--test-case-filters=Case*",
                "--run-disabled-cases",
                "--show-full-moniker-in-logs",
                "--break-on-failure",
                "--target-test-args=--some_extra_arg",
                "--timeout=300",
                "--strict",
            ),
        )
        env = test.environment()
        assert env is not None
        self.assertEqual(env["CWD"], "/out/fuchsia")
        self.assertEqual(env["FUCHSIA_CUSTOM_TEST_ARGS"], "--some_extra_arg")

    async def test_test_execution_pure_device_test_with_usb_socket_path(
        self,
    ) -> None:
        """Test that pure device tests forward usb_socket_path via --ffx-config."""

        exec_env = environment.ExecutionEnvironment(
            fuchsia_dir="/fuchsia",
            out_dir="/out/fuchsia",
            test_json_file="",
            disabled_ctf_tests_file="",
            log_file=None,
            test_list_file="",
            usb_socket_path="/run/user/1234/ffx,usb.sock",
        )
        device_env = environment.DeviceEnvironment(
            target_address=environment.CidAddress(transport="usb", cid=4),
            name="fuchsia-iris",
            private_key_path="/path/to/fuchsia_ed25519",
        )
        test = execution.TestExecution(
            test_list_file.Test(
                tests_json_file.TestEntry(
                    tests_json_file.TestSection(
                        "foo",
                        "//foo",
                        "linux",
                        package_url="fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                        path="bin/test_component_wrapper.sh",
                    )
                ),
                test_list_file.TestListEntry(
                    "foo",
                    [],
                    test_list_file.TestListExecutionEntry(
                        "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                        max_severity_logs="WARN",
                    ),
                ),
            ),
            exec_env,
            args.parse_args([]),
            device_env=device_env,
        )

        self.assertSequenceEqual(
            test.command_line(),
            (
                "/out/fuchsia/bin/test_component_wrapper.sh",
                "--max-severity-logs=WARN",
                "--timeout=300",
                '--ffx-config={"connectivity":{"usb_socket_path":"/run/user/1234/ffx,usb.sock"}}',
                "--strict",
            ),
        )

    async def test_test_pilot_accepts_pure_device_args(self) -> None:
        """The real test-pilot accepts all flags for a pure device test."""
        test_data = pathlib.Path(__file__).absolute().parent / "test_data"
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="linux",
                package_url=_FOO_URL,
                path="bin/test_component_wrapper.sh",
                parallel=3,
                execution_entry=_make_component_execution_entry(),
            ),
            (
                "--test-filter",
                "CaseA*",
                "--test-filter=-CaseA.Skip",
                "--also-run-disabled-tests",
                "--show-full-moniker-in-logs",
                "--break-on-failure",
                "--",
                "--some_extra_arg",
            ),
            exec_env=_make_exec_env(usb_socket_path="/tmp/ffx_usb.sock"),
        )

        with tempfile.TemporaryDirectory() as tmp:
            out_dir = pathlib.Path(tmp) / "out"
            # Stands in for the config that the test's package provides.
            package_config = pathlib.Path(tmp) / "package_config.json"
            package_config.write_text(
                json.dumps(
                    {
                        "output_directory": str(out_dir),
                        "host_test_binary": shutil.which("true"),
                    }
                )
            )
            command = [
                str(test_data / "test-pilot"),
                f"--schema={test_data / 'test_config_schema.json5'}",
                f"--include={package_config}",
                *test.command_line()[1:],
            ]
            for debug in (False, True):
                result = subprocess.run(
                    command + ["--debug"] * debug,
                    capture_output=True,
                    text=True,
                    # Without this test's own TEST_OUTPUT_SUMMARY_PATH.
                    env={"PATH": os.environ["PATH"]},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                # Only the output of the test itself, which prints nothing.
                self.assertEqual(result.stdout, "")
                self.assertEqual("Valid args received" in result.stderr, debug)
            config = json.loads((out_dir / "test_config.json").read_text())

        self.assertEqual(config["test_case_filters"], ["CaseA*", "-CaseA.Skip"])

    def test_test_execution_pure_device_test_min_severity_override(
        self,
    ) -> None:
        """Verify that --min-severity-logs overrides the package config."""
        entry = _make_test_entry(
            os_name="linux",
            package_url=_FOO_URL,
            path="bin/test_component_wrapper.sh",
            execution_entry=_make_component_execution_entry(
                min_severity_logs="DEBUG"
            ),
        )
        for cli_args, expected_flag in (
            (("--min-severity-logs", "WARN"), "--min-severity-logs=WARN"),
            (
                ("--min-severity-logs", "core/foo#ERROR"),
                "--min-severity-logs=core/foo#ERROR",
            ),
            (
                ("--min-severity-logs", "core/foo#ERROR", "core/bar#WARN"),
                "--min-severity-logs=core/foo#ERROR,core/bar#WARN",
            ),
        ):
            with self.subTest(cli_args=cli_args):
                test, _flags = _make_test_execution(entry, cli_args)
                cmd = test.command_line()
                self.assertIn(expected_flag, cmd)
                self.assertEqual(cmd[-1], "--strict")
                self.assertEqual(cmd.count("--strict"), 1)

    @parameterized.expand(
        (
            (
                "pure_device_with_path",
                _make_test_entry(
                    package_url=_FOO_URL,
                    path="foo_foo_test_test.sh",
                    is_e2e=True,
                    expects_ssh=True,
                    execution_entry=_EXEC_FOO,
                ),
                True,
                True,
            ),
            (
                "pure_device_without_path",
                _make_test_entry(
                    os_name="fuchsia",
                    package_url=_FOO_URL,
                    is_e2e=True,
                    execution_entry=_EXEC_FOO,
                ),
                True,
                False,
            ),
            (
                "pure_device_empty_path",
                _make_test_entry(
                    package_url=_FOO_URL, path="", execution_entry=_EXEC_FOO
                ),
                True,
                False,
            ),
            (
                "bootfs_component",
                _make_test_entry(
                    os_name="fuchsia",
                    package_url=_BOOT_URL,
                    expects_ssh=False,
                    execution_entry=_EXEC_BOOT,
                ),
                True,
                False,
            ),
            ("pure_host", _make_test_entry(path="host_x64/foo"), False, False),
            (
                "e2e",
                _make_test_entry(path="host_x64/foo_e2e", is_e2e=True),
                False,
                False,
            ),
            (
                "boot",
                _make_test_entry(
                    path="boot.sh", is_e2e=True, is_boot_test=True
                ),
                False,
                False,
            ),
            (
                "bootfs",
                _make_test_entry(
                    os_name="fuchsia", path="/boot/t", expects_ssh=False
                ),
                False,
                False,
            ),
        )
    )
    def test_pure_device_test_execution_classification(
        self,
        _name: str,
        test_entry: test_list_file.Test,
        expected_pure_device: bool,
        expected_uses_path: bool,
    ) -> None:
        device_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("127.0.0.1", 39259),
            name="fuchsia-target",
            private_key_path="/path/to/fuchsia_ed25519",
        )
        test, _flags = _make_test_execution(
            test_entry, ("--no-use-package-hash",), device_env=device_env
        )
        self.assertEqual(test._is_pure_device_test(), expected_pure_device)
        env = test.environment()
        cmd = test.command_line()
        if expected_uses_path:
            assert test_entry.build.test.path is not None
            self.assertEqual(
                cmd[0], f"/out/fuchsia/{test_entry.build.test.path}"
            )
            assert env is not None
            self.assertEqual(env["FUCHSIA_HOST_TOOLS"], "./host_x64")
            self.assertEqual(env["FUCHSIA_DEVICE_ADDR"], "127.0.0.1:39259")
        elif expected_pure_device:
            self.assertEqual(
                cmd[:5], ["fx", "--dir", "/out/fuchsia", "ffx", "test"]
            )
            self.assertIsNone(env)
        else:
            self.assertEqual(cmd, [test_entry.build.test.path])
            assert env is not None
            self.assertNotIn("FUCHSIA_HOST_TOOLS", env)

    @parameterized.expand(
        (
            (
                "ipv4_with_port",
                environment.NetworkAddress("127.0.0.1", 39259),
                "127.0.0.1:39259",
            ),
            (
                "v6_br_scope_port",
                environment.NetworkAddress("[fe80::1%eth0]", 8022),
                "[fe80::1%eth0]:8022",
            ),
            (
                "v6_raw_port",
                environment.NetworkAddress("fe80::1", 8022),
                "[fe80::1]:8022",
            ),
            (
                "v6_raw_scope_port",
                environment.NetworkAddress("fe80::1%eth0", 8022),
                "[fe80::1%eth0]:8022",
            ),
            (
                "host_port",
                environment.NetworkAddress("localhost", 8022),
                "localhost:8022",
            ),
            ("usb_cid", environment.CidAddress("usb", 3), "usb:cid:3"),
            ("usb_cid_22", environment.CidAddress("usb", 22), "usb:cid:22"),
            ("vsock_cid", environment.CidAddress("vsock", 4), "vsock:cid:4"),
        )
    )
    def test_pure_device_test_environment_device_addr(
        self,
        _name: str,
        target_address: environment.TargetAddress,
        expected_target_addr: str,
    ) -> None:
        device_env = environment.DeviceEnvironment(
            target_address=target_address,
            name="fuchsia-target",
            private_key_path="/path/to/fuchsia_ed25519",
        )
        test, _flags = _make_test_execution(
            _make_test_entry(
                package_url=_FOO_URL,
                path="bin/test_component_wrapper.sh",
                execution_entry=test_list_file.TestListExecutionEntry(_FOO_URL),
            ),
            device_env=device_env,
        )
        self.assertTrue(test._is_pure_device_test())
        self.assertFalse(test.is_host_test())
        self.assertEqual(
            test.environment(),
            {
                "CWD": "/out/fuchsia",
                "FUCHSIA_DEVICE_ADDR": expected_target_addr,
                "FUCHSIA_SSH_KEY": "/path/to/fuchsia_ed25519",
                "FUCHSIA_HOST_TOOLS": "./host_x64",
            },
        )

    def test_e2e_environment_preserves_split_addr_and_port(self) -> None:
        device_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("127.0.0.1", 39259),
            name="fuchsia-emulator",
            private_key_path="/path/to/fuchsia_ed25519",
        )
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="linux", path="host_x64/foo_e2e", is_e2e=True
            ),
            exec_env=_make_exec_env(usb_socket_path="/tmp/usb.sock"),
            device_env=device_env,
        )
        self.assertFalse(test._is_pure_device_test())
        self.assertTrue(test._test.is_e2e_test())
        self.assertFalse(test.is_host_test())
        self.assertEqual(
            test.environment(),
            {
                "CWD": "/out/fuchsia",
                "FUCHSIA_DEVICE_ADDR": "127.0.0.1",
                "FUCHSIA_SSH_PORT": "39259",
                "FUCHSIA_SSH_KEY": "/path/to/fuchsia_ed25519",
                "FUCHSIA_NODENAME": "fuchsia-emulator",
                "FUCHSIA_TEST_FFX_USB_SOCKET_PATH": "/tmp/usb.sock",
            },
        )

    def test_registered_targets_env_exported_only_for_e2e_tests(self) -> None:
        reg_path = "/tmp/fxtest-reg/targets.json"
        device_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("127.0.0.1", 8022),
            name="fuchsia-emulator",
            private_key_path="/path/to/key",
        )
        e2e_test, _ = _make_test_execution(
            _make_test_entry(
                os_name="linux", path="host_x64/foo_e2e", is_e2e=True
            ),
            device_env=device_env,
            registered_targets_path=reg_path,
        )
        self.assertEqual(
            (e2e_test.environment() or {}).get(
                environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS
            ),
            reg_path,
        )

        host_test, _ = _make_test_execution(
            _make_test_entry(
                os_name="linux", path="host_x64/foo_host", is_e2e=False
            ),
            registered_targets_path=reg_path,
        )
        self.assertNotIn(
            environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS,
            host_test.environment() or {},
        )

        device_test, _ = _make_test_execution(
            _make_test_entry(
                os_name="fuchsia",
                package_url="fuchsia-pkg://fuchsia.com/foo#meta/foo.cm",
                execution_entry=_make_component_execution_entry(),
            ),
            device_env=device_env,
            registered_targets_path=reg_path,
        )
        self.assertNotIn(
            environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS,
            device_test.environment() or {},
        )

    @parameterized.expand(
        (
            ("usb_cid", "usb:cid:3", "fuchsia-be3e-9e8a-7f7a"),
            ("vsock_cid", "vsock:cid:5", "fuchsia-vsock-target"),
        )
    )
    def test_e2e_environment_preserves_cid_addr_without_ssh_port(
        self,
        _name: str,
        target_addr: str,
        nodename: str,
    ) -> None:
        """Test that E2E tests preserve full usb:cid/vsock:cid addresses and clear FUCHSIA_SSH_PORT."""
        target_address = execution._parse_device_address(target_addr)
        device_env = environment.DeviceEnvironment(
            target_address=target_address,
            name=nodename,
            private_key_path="/path/to/fuchsia_ed25519",
        )
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="linux", path="host_x64/foo_e2e", is_e2e=True
            ),
            device_env=device_env,
        )

        self.assertTrue(test._test.is_e2e_test())
        env = test.environment()
        assert env is not None
        self.assertDictEqual(
            env,
            {
                "CWD": "/out/fuchsia",
                "FUCHSIA_DEVICE_ADDR": target_addr,
                "FUCHSIA_SSH_PORT": None,
                "FUCHSIA_SSH_KEY": "/path/to/fuchsia_ed25519",
                "FUCHSIA_NODENAME": nodename,
            },
        )

    async def test_host_execution_temp_outdir_and_cleanup_on_errors(
        self,
    ) -> None:
        """Verify temp outdir lifecycle, instruction emission, and cleanup on setup/emit errors."""
        with tempfile.TemporaryDirectory() as tmp:
            script = pathlib.Path(tmp, "write_art.sh")
            script.write_text(
                '#!/bin/sh\necho "hi" > "$FUCHSIA_TEST_OUTDIR/art.txt"\nprintf "%s\\n" "$FUCHSIA_TEST_OUTDIR"\n',
                encoding="utf-8",
            )
            script.chmod(0o755)

            test, flags = _make_test_execution(
                _make_host_test("./write_art.sh"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            recorder = event.EventRecorder()
            recorder.emit_init()
            output = await test.run(recorder, flags, event.GLOBAL_RUN_ID)
            recorder.emit_end()

            created_temp = output.stdout.strip()
            self.assertTrue(os.path.isabs(created_temp))
            self.assertFalse(os.path.exists(created_temp))
            instructions = await _collect_messages(
                recorder, event.MessageLevel.INSTRUCTION
            )
            self.assertTrue(
                any(
                    "Deleting 1 files" in m and "art.txt" in m
                    for m in instructions
                )
            )

            # 1. os.makedirs raising OSError still cleans up maybe_temp_dir.
            captured_temps: list[str] = []
            real_temp_dir = tempfile.TemporaryDirectory

            def tracking_temp_dir() -> tempfile.TemporaryDirectory[str]:
                td = real_temp_dir()
                captured_temps.append(td.name)
                return td

            with (
                mock.patch.object(
                    execution, "tempfile", wraps=tempfile
                ) as m_tf,
                mock.patch.object(execution, "os", wraps=os) as m_os,
                self.assertRaises(OSError),
            ):
                m_tf.TemporaryDirectory.side_effect = tracking_temp_dir
                m_os.makedirs.side_effect = OSError("disk full")
                await test.run(recorder, flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(captured_temps), 1)
            self.assertFalse(os.path.exists(captured_temps[0]))

            # 2. emit_instruction_message raising RuntimeError still cleans up maybe_temp_dir.
            captured_temps.clear()
            bad_recorder = mock.create_autospec(
                event.EventRecorder, instance=True
            )
            bad_recorder.emit_instruction_message.side_effect = RuntimeError(
                "emit boom"
            )

            async def write_into_temp(
                *_a: str, **kw: Any
            ) -> command.CommandOutput:
                out_dir = kw["env"]["FUCHSIA_TEST_OUTDIR"]
                pathlib.Path(out_dir, "leaked.txt").write_text(
                    "x", encoding="utf-8"
                )
                return _make_cmd_output("ok")

            with (
                mock.patch.object(
                    execution, "tempfile", wraps=tempfile
                ) as m_tf,
                mock.patch.object(
                    execution,
                    "run_command",
                    autospec=True,
                    side_effect=write_into_temp,
                ),
                self.assertRaisesRegex(RuntimeError, "emit boom"),
            ):
                m_tf.TemporaryDirectory.side_effect = tracking_temp_dir
                await test.run(bad_recorder, flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(captured_temps), 1)
            self.assertFalse(os.path.exists(captured_temps[0]))

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_run_relative_outdir_with_empty_cwd_or_relpath_value_error(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Verify empty CWD and cross-root relpath ValueError do not crash."""
        with tempfile.TemporaryDirectory() as tmp:
            mock_run_command.return_value = _make_cmd_output("ok")
            recorder = event.EventRecorder()
            recorder.emit_init()

            # Empty CWD via -e CWD= with relative outdir path.
            test_empty_cwd, flags_empty = _make_test_execution(
                _make_host_test("host_x64/foo"),
                ("-e", "CWD=", "--ffx-output-directory", "./rel_sub"),
                exec_env=_make_exec_env("/fuchsia", ""),
            )
            with (
                mock.patch.object(execution, "os", wraps=os) as m_os,
                mock.patch.object(
                    os.path, "relpath", wraps=os.path.relpath
                ) as m_relpath,
            ):
                m_os.makedirs.return_value = None
                await test_empty_cwd.run(
                    recorder, flags_empty, event.GLOBAL_RUN_ID
                )
            m_relpath.assert_not_called()
            self.assertEqual(
                mock_run_command.call_args.kwargs["env"]["FUCHSIA_TEST_OUTDIR"],
                "./rel_sub/0",
            )
            self.assertEqual(
                execution._resolve_outdir_for_cwd("./rel_sub/0", ""),
                "./rel_sub/0",
            )
            self.assertEqual(
                execution._resolve_outdir_for_cwd("", "/some/cwd"),
                "",
            )

            # Cross-root ValueError in os.path.relpath falls back to abspath in run() and enumerate_mobly_test().
            test_rel, flags_rel = _make_test_execution(
                _make_host_test(
                    "host_x64/mobly", list_cases_argument="list_mobly_tests"
                ),
                ("--ffx-output-directory", "rel_sub"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            test_rel._outdir = "rel_sub/0"
            with (
                mock.patch.object(execution, "os", wraps=os) as m_os,
                mock.patch.object(m_os, "path", wraps=os.path) as m_os_path,
            ):
                m_os.makedirs.return_value = None
                m_os_path.relpath.side_effect = ValueError("cross-root")
                await test_rel.run(recorder, flags_rel, event.GLOBAL_RUN_ID)
                self.assertEqual(
                    mock_run_command.call_args.kwargs["env"][
                        "FUCHSIA_TEST_OUTDIR"
                    ],
                    os.path.abspath("rel_sub/0"),
                )
                self.assertEqual(
                    execution._resolve_outdir_for_cwd("rel_mobly", "/cwd"),
                    os.path.abspath("rel_mobly"),
                )

    @parameterized.expand(
        (
            ("without_e2e_enabled", ("--no-e2e",), execution.TestSkipped),
            ("with_e2e_enabled", ("--e2e",), execution.TestFailed),
        )
    )
    @mock.patch.object(
        execution, "run_command", autospec=True, return_value=None
    )
    async def test_test_execution_e2e(
        self,
        _name: str,
        extra_flags: Sequence[str],
        expected_exc: type[execution.TestExecutionError],
        _mock_run: mock.AsyncMock,
    ) -> None:
        test, flags = _make_test_execution(
            _make_test_entry(os_name="linux", path="ls", is_e2e=True),
            extra_flags,
        )
        self.assertTrue(test._test.is_e2e_test())
        self.assertFalse(test.is_hermetic())
        self.assertFalse(test.is_host_test())
        self.assertEqual(test.environment(), {"CWD": "/out/fuchsia"})
        self.assertFalse(test.should_symbolize())

        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaises(expected_exc):
            await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

    @mock.patch.object(
        execution, "run_command", autospec=True, return_value=None
    )
    async def test_test_execution_skip_boot_tests(
        self, _mock_run: mock.AsyncMock
    ) -> None:
        test, flags = _make_test_execution(
            _make_test_entry(
                os_name="linux", path="ls", is_e2e=True, is_boot_test=True
            )
        )
        self.assertFalse(test._test.is_e2e_test())
        self.assertFalse(test.is_hermetic())
        self.assertEqual(test.environment(), {"CWD": "/out/fuchsia"})
        self.assertFalse(test.should_symbolize())

        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaisesRegex(
            execution.TestSkipped,
            r"^Boot tests are not supported by `fx test`\. Use `fx run-boot-test` or `fx core-tests`\.$",
        ):
            await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

    async def test_test_execution_with_package_hash(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repos_file = _write_package_repo_fixture(
                tmp,
                {
                    "foo_test/0": {"custom": {"merkle": "f00"}},
                    "bar_test/0": {},
                },
            )

            def make_pkg_test(pkg: str) -> test_list_file.Test:
                url = f"fuchsia-pkg://fuchsia.com/{pkg}#meta/test.cm"
                return _make_test_entry(
                    url,
                    os_name="linux",
                    execution_entry=test_list_file.TestListExecutionEntry(url),
                )

            def assert_merkle_fails(
                regex: str,
                t: test_list_file.Test,
                env: environment.ExecutionEnvironment,
            ) -> None:
                with self.assertRaisesRegex(execution.TestCouldNotRun, regex):
                    _make_test_execution(t, exec_env=env)[0].command_line()
                self.assertIsNotNone(
                    _make_test_execution(
                        t, ("--no-use-package-hash",), exec_env=env
                    )[0].command_line()
                )

            missing_env = _make_exec_env("/fuchsia", "")
            assert_merkle_fails(
                r"(?s)Could not load a Merkle hash.*Try running fx build\.",
                make_pkg_test("foo_test"),
                missing_env,
            )

            repo_env = _make_exec_env(
                "/fuchsia", "", package_repositories_file=repos_file
            )
            self.assertIn(
                "fuchsia-pkg://fuchsia.com/foo_test?hash=f00#meta/test.cm",
                _make_test_execution(
                    make_pkg_test("foo_test"), exec_env=repo_env
                )[0].command_line(),
            )
            self.assertIn(
                "fuchsia-pkg://fuchsia.com/foo_test#meta/test.cm",
                _make_test_execution(
                    make_pkg_test("foo_test"),
                    ("--no-use-package-hash",),
                    exec_env=repo_env,
                )[0].command_line(),
            )

            broken = make_pkg_test("foo_test")
            assert broken.info.execution is not None
            broken.info.execution.component_url = "foo_test"
            assert_merkle_fails(
                r"(?s)Failed to parse package name for Merkle root matching.*foo_test.*",
                broken,
                repo_env,
            )
            assert_merkle_fails(
                r"(?s)Could not find a Merkle hash for this test.*Try running fx build\.",
                make_pkg_test("bar_test"),
                repo_env,
            )
            assert_merkle_fails(
                r"(?s)Could not find a Merkle hash for this test.*Try running fx build\.",
                make_pkg_test("baz_test"),
                repo_env,
            )

    @parameterized.expand(_GEMINI_CASES)
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_gemini_analysis_behavior(
        self,
        _name: str,
        case: _GeminiCase,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        """Verify Gemini invocation, API key isolation, surrogate encoding, clamping, and abort guard."""
        exec_env = _make_exec_env(
            "/fuchsia", "/out_dir", gemini_api_key=case.api_key
        )
        flags = args.parse_args([])
        flags.gemini_analysis = case.flag
        test = execution.TestExecution(_make_host_test("ls"), exec_env, flags)
        abort_ev = asyncio.Event()

        async def fake_run(*cmd_args: str, **_kw: Any) -> command.CommandOutput:
            if "gemini_analysis.py" in cmd_args[0]:
                return _make_cmd_output("", "gemini stderr detail", 1)
            if case.abort:
                abort_ev.set()
            return _make_cmd_output(case.stdout, case.stderr, case.rc)

        mock_run_command.side_effect = fake_run
        recorder = event.EventRecorder()
        recorder.emit_init()
        if case.rc == 0:
            await test.run(
                recorder, flags, event.GLOBAL_RUN_ID, abort_signal=abort_ev
            )
        else:
            with self.assertRaises(execution.TestFailed):
                await test.run(
                    recorder, flags, event.GLOBAL_RUN_ID, abort_signal=abort_ev
                )
        recorder.emit_end()

        if case.expect_call:
            self.assertEqual(mock_run_command.call_count, 2)
            gemini_call = mock_run_command.call_args_list[1]
            self.assertIn("gemini_analysis.py", gemini_call.args[0])
            self.assertContainsSublist(
                ("--verbosity", case.verbosity), gemini_call.args
            )
            assert case.api_key is not None
            self.assertNotIn(case.api_key, gemini_call.args)
            self.assertNotIn("--api-key", gemini_call.args)
            self.assertEqual(
                gemini_call.kwargs["env"], {"GEMINI_API_KEY": case.api_key}
            )
            self.assertEqual(
                gemini_call.kwargs["timeout"],
                execution._GEMINI_ANALYSIS_TIMEOUT_SECONDS,
            )
            self.assertIs(gemini_call.kwargs["abort_signal"], abort_ev)
            expected_bytes = (
                b"bad?err\n" if "\ud800" in case.stderr else b"some error\n"
            )
            self.assertEqual(gemini_call.kwargs["input_bytes"], expected_bytes)
        else:
            self.assertEqual(mock_run_command.call_count, 1)

    @parameterized.expand(_SKIP_CASES)
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_skipped_exit_code_handling(
        self,
        _name: str,
        case: _SkipCase,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        cli = ["--no-use-package-hash"]
        if case.output_flag:
            cli.append("--output")
        elif case.exc is execution.TestSkipped:
            cli.append("--gemini-analysis=2")
        entry = (
            _make_host_test(
                "host_x64/foo", skipped_test_exit_code=case.skip_code
            )
            if case.is_host
            else _make_test_entry(
                os_name="fuchsia",
                skipped_test_exit_code=case.skip_code,
                execution_entry=test_list_file.TestListExecutionEntry(_FOO_URL),
            )
        )
        test, flags = _make_test_execution(
            entry, cli, exec_env=_make_exec_env(gemini_api_key="fake_key")
        )
        cmd_out = _make_cmd_output(
            case.stdout, case.stderr, case.rc, was_timeout=case.was_timeout
        )
        mock_run_command.return_value = cmd_out

        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaises(case.exc) as cm:
            await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

        self.assertIn(case.expected_msg, str(cm.exception))
        self.assertIs(cm.exception.command_output, cmd_out)
        if case.exc is execution.TestSkipped:
            mock_run_command.assert_called_once()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_run_explicit_timeout_override_and_zero_disable(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Verify run(timeout=...) overrides command_line, run_command, and package resolve."""
        comp_entry = _make_test_entry(
            os_name="fuchsia",
            package_url="fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
            package_resolution_timeout_secs=660,
            execution_entry=_make_component_execution_entry(),
        )
        # Explicit timeout=12.5 when flags.timeout is None.
        test_pos, flags_pos = _make_test_execution(
            comp_entry, ("--no-use-package-hash",)
        )
        mock_run_command.side_effect = (
            _make_cmd_output("resolved"),
            _make_cmd_output(return_code=-15, was_timeout=True),
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaisesRegex(
            execution.TestTimeout,
            f"Test exceeded runtime of {12.5 + flags_pos.timeout_grace_period} seconds",
        ):
            await test_pos.run(
                recorder, flags_pos, event.GLOBAL_RUN_ID, timeout=12.5
            )
        self.assertContainsSublist(
            ("--timeout", "13"), mock_run_command.call_args_list[1].args
        )
        self.assertEqual(
            mock_run_command.call_args_list[1].kwargs["timeout"],
            12.5 + flags_pos.timeout_grace_period,
        )

        # Explicit timeout=0 disables all timeouts even when flags.timeout == 60.
        mock_run_command.reset_mock()
        mock_run_command.side_effect = (
            _make_cmd_output("resolved"),
            _make_cmd_output("ok"),
        )
        test_zero, flags_sixty = _make_test_execution(
            comp_entry, ("--no-use-package-hash", "--timeout", "60")
        )
        await test_zero.run(
            recorder, flags_sixty, event.GLOBAL_RUN_ID, timeout=0
        )
        self.assertIsNone(mock_run_command.call_args_list[0].kwargs["timeout"])
        self.assertIsNone(mock_run_command.call_args_list[1].kwargs["timeout"])
        self.assertNotIn("--timeout", mock_run_command.call_args_list[1].args)
        tp_exec, _ = _make_test_execution(
            _make_test_entry(
                os_name="fuchsia",
                path="bin/foo_tp.sh",
                package_url="fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                execution_entry=_make_component_execution_entry(),
            ),
            ("--no-use-package-hash", "--timeout", "60"),
        )
        self.assertIn("--timeout=13", tp_exec.command_line(timeout=12.5))
        self.assertFalse(
            any(
                a.startswith("--timeout")
                for a in tp_exec.command_line(timeout=0)
            )
        )
        recorder.emit_end()

    @parameterized.expand(
        (
            ("neg_timeout", -1.0, 30.0),
            ("nan_timeout", math.nan, 30.0),
            ("inf_timeout", math.inf, 30.0),
            ("neg_inf_timeout", -math.inf, 30.0),
            ("bool_true_timeout", True, 30.0),
            ("bool_false_timeout", False, 30.0),
            ("neg_grace", 10.0, -1.0),
            ("nan_grace", 10.0, math.nan),
            ("bool_grace", 10.0, True),
        )
    )
    async def test_timeout_invalid_values_rejected(
        self, _name: str, bad_timeout: Any, bad_grace: Any
    ) -> None:
        """Verify bool, NaN, Inf, and negative timeout/grace values raise ValueError."""
        test, flags = _make_test_execution(_make_host_test("host_x64/foo"))
        flags.timeout_grace_period = bad_grace
        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaises(ValueError):
            await test.run(
                recorder, flags, event.GLOBAL_RUN_ID, timeout=bad_timeout
            )
        recorder.emit_end()

    def test_artifact_output_directory_scoping(self) -> None:
        """Verify scoped output directory counters without mutating Flags."""
        entry = _make_test_entry(
            os_name="fuchsia",
            execution_entry=_make_component_execution_entry(),
        )
        flags_a = args.parse_args(
            ["--no-use-package-hash", "--ffx-output-directory", "art"]
        )
        orig_keys = set(flags_a.__dict__.keys())
        exec_a0 = execution.TestExecution(entry, _make_exec_env(), flags_a)
        exec_a1 = execution.TestExecution(entry, _make_exec_env(), flags_a)
        self.assertContainsSublist(
            ("--output-directory", "art/0"), exec_a0.command_line()
        )
        self.assertContainsSublist(
            ("--output-directory", "art/1"), exec_a1.command_line()
        )
        self.assertEqual(set(flags_a.__dict__.keys()), orig_keys)

        # Fresh Flags starts deterministically back at 0.
        flags_b = args.parse_args(
            ["--no-use-package-hash", "--ffx-output-directory", "art"]
        )
        exec_b0 = execution.TestExecution(entry, _make_exec_env(), flags_b)
        self.assertContainsSublist(
            ("--output-directory", "art/0"), exec_b0.command_line()
        )

        # Shared PackageResolutionCache increments across executions.
        cache = execution.PackageResolutionCache()
        flags_c1 = args.parse_args(
            ["--no-use-package-hash", "--ffx-output-directory", "art"]
        )
        flags_c2 = args.parse_args(
            ["--no-use-package-hash", "--ffx-output-directory", "art"]
        )
        self.assertContainsSublist(
            ("--output-directory", "art/0"),
            execution.TestExecution(
                entry,
                _make_exec_env(),
                flags_c1,
                package_resolution_cache=cache,
            ).command_line(),
        )
        self.assertContainsSublist(
            ("--output-directory", "art/1"),
            execution.TestExecution(
                entry,
                _make_exec_env(),
                flags_c2,
                package_resolution_cache=cache,
            ).command_line(),
        )

        # Explicit output_index_counter overrides numbering.
        custom = itertools.count(5)
        self.assertContainsSublist(
            ("--output-directory", "art/5"),
            execution.TestExecution(
                entry,
                _make_exec_env(),
                flags_b,
                output_index_counter=custom,
            ).command_line(),
        )

        # GC of Flags cleans up _flags_output_counters via weakref.finalize.
        key_a = (id(flags_a), "art")
        self.assertIn(key_a, execution._flags_output_counters)
        del exec_a0, exec_a1, flags_a
        gc.collect()
        self.assertNotIn(key_a, execution._flags_output_counters)


_DEV_ENV_ERROR_CASES = (
    (
        "wait_error",
        (_make_cmd_output("", return_code=1),),
        "Failed to wait for target to become reachable",
    ),
    (
        "default_get_nonzero",
        (_make_cmd_output(""), _make_cmd_output("", return_code=1)),
        "Failed to get the target name",
    ),
    (
        "default_get_empty_stdout",
        (_make_cmd_output(""), _make_cmd_output("   \n", return_code=0)),
        "Failed to get the target name",
    ),
    (
        "ssh_list_error",
        (
            _make_cmd_output(""),
            _make_cmd_output("foo-bar"),
            _make_cmd_output("", return_code=1),
        ),
        "Failed to get the ssh address",
    ),
    (
        "bad_ip_format",
        (
            _make_cmd_output(""),
            _make_cmd_output("foo-bar"),
            _make_cmd_output("foo"),
        ),
        r"Could not parse target address: 'foo'\.\nExpected 'ip:port' format\.\nReturn code: 0,\nStderr: ''",
    ),
    (
        "ssh_key_command_failed",
        (
            _make_cmd_output(""),
            _make_cmd_output("foo-bar"),
            _make_cmd_output("127.0.0.1:6000"),
            _make_cmd_output("", "cfg err", return_code=1),
        ),
        "Failed to get private ssh key: cfg err",
    ),
    (
        "ssh_key_not_found",
        (
            _make_cmd_output(""),
            _make_cmd_output("foo-bar"),
            _make_cmd_output("127.0.0.1:6000"),
            _make_cmd_output("/nonexistent/path"),
        ),
        "Path returned by 'ssh.priv' does not exist",
    ),
    (
        "ssh_key_is_directory",
        None,
        "Path returned by 'ssh.priv' does not exist",
    ),
)


class TestExecutionUtils(_ExecutionTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._temp_dir.cleanup)
        self._env = _make_exec_env(self._temp_dir.name, "")
        self._ssh_key_file = os.path.join(
            self._temp_dir.name, "fuchsia_ed25519"
        )
        pathlib.Path(self._ssh_key_file).write_text(
            "placeholder key", encoding="utf-8"
        )

    @parameterized.expand(
        (
            (
                "ipv4",
                "foo-bar",
                "127.0.0.1:6000",
                environment.NetworkAddress("127.0.0.1", 6000),
                False,
            ),
            (
                "ipv6_loopback",
                "foo-bar",
                "[::1]:6000",
                environment.NetworkAddress("[::1]", 6000),
                True,
            ),
            (
                "ipv6_scoped_multiline",
                "my-target\n",
                "Warning notice\n[fe80::1%eth0]:8022\n",
                environment.NetworkAddress("[fe80::1%eth0]", 8022),
                False,
            ),
            (
                "unbracketed_ipv6_default_port",
                "my-target\n",
                "fe80::1\n",
                environment.NetworkAddress("fe80::1", 22),
                False,
            ),
            (
                "usb_cid",
                "my-target\n",
                "usb:cid:3\n",
                environment.CidAddress("usb", 3),
                False,
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_get_device_environment_success_formats(
        self,
        _name: str,
        target_stdout: str,
        list_stdout: str,
        expected_target_address: environment.TargetAddress,
        quoted_key: bool,
        mock_run: mock.AsyncMock,
    ) -> None:
        key_out = (
            f'"{self._ssh_key_file}"\n' if quoted_key else self._ssh_key_file
        )
        mock_run.side_effect = (
            _make_cmd_output(""),
            _make_cmd_output(target_stdout),
            _make_cmd_output(list_stdout),
            _make_cmd_output(key_out),
        )
        dev_env = await execution.get_device_environment_from_exec_env(
            self._env
        )
        self.assertEqual(dev_env.target_address, expected_target_address)
        self.assertEqual(dev_env.name, target_stdout.strip())
        self.assertEqual(dev_env.private_key_path, self._ssh_key_file)

    @parameterized.expand(_DEV_ENV_ERROR_CASES)
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_get_device_environment_errors(
        self,
        name: str,
        outputs: Sequence[command.CommandOutput] | None,
        expected_regex: str,
        mock_run: mock.AsyncMock,
    ) -> None:
        """Verify device discovery error handling including empty target and directory ssh.priv."""
        if name == "ssh_key_is_directory":
            mock_run.side_effect = (
                _make_cmd_output(""),
                _make_cmd_output("foo-bar"),
                _make_cmd_output("127.0.0.1:6000"),
                _make_cmd_output(self._temp_dir.name),
            )
        else:
            assert outputs is not None
            mock_run.side_effect = outputs
        with self.assertRaisesRegex(
            execution.DeviceConfigError, expected_regex
        ):
            await execution.get_device_environment_from_exec_env(self._env)

    async def test_test_execution_gets_env_from_flags_and_is_host_test(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            test, _flags = _make_test_execution(
                _make_host_test("wont_exist"),
                ("-e", "foo=bar", "--env", "my_setting=baz"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            self.assertTrue(test.is_host_test())
            self.assertFalse(test.is_hermetic())
            self.assertEqual(
                test.environment(),
                {"CWD": tmp, "foo": "bar", "my_setting": "baz"},
            )

    @parameterized.expand(
        (
            ("default", None, None, None, 300),
            ("configured", None, 1234, None, 1234),
            ("cli_overrides", 1234, None, None, 1234),
            ("zero_cli_disables", 0, None, None, None),
            ("zero_cli_overrides_configured", 0, 1234, None, None),
            ("zero_configured_uses_default", None, 0, None, 300),
            ("negative_configured_uses_default", None, -5, None, 300),
            ("bool_configured_uses_default", None, True, None, 300),
            ("inf_configured_uses_default", None, math.inf, None, 300),
            ("nan_configured_uses_default", None, math.nan, None, 300),
            ("explicit_override_wins", 60, 120, 15.5, 15.5),
            ("explicit_zero_override_disables", 60, 120, 0, None),
        )
    )
    def test_calculate_timeout(
        self,
        _name: str,
        cli_arg: float | None,
        config: Any,
        override: float | None,
        expected: float | None,
    ) -> None:
        """Verify _calculate_timeout precedence and non-positive/bool/non-finite fallback."""
        cli = ["--no-use-package-hash"]
        if cli_arg is not None:
            cli.extend(("--timeout", str(cli_arg)))
        test, _flags = _make_test_execution(
            _make_test_entry(
                os_name="fuchsia",
                timeout_secs=config,
                execution_entry=_make_component_execution_entry(),
            ),
            cli,
        )
        self.assertEqual(test._calculate_timeout(override), expected)
        if isinstance(config, float) and math.isinf(config):
            self.assertContainsSublist(
                ("--timeout", "300"), test.command_line()
            )

    @parameterized.expand(
        (
            (
                "bracketed_ipv6_with_port",
                "[fe80::1%eth0]:8022",
                environment.NetworkAddress("[fe80::1%eth0]", 8022),
            ),
            (
                "bracketed_ipv6_default_port",
                "[fe80::1]",
                environment.NetworkAddress("[fe80::1]", 22),
            ),
            (
                "bracketed_ipv6_explicit_standard_port",
                "[fe80::1]:22",
                environment.NetworkAddress("[fe80::1]", 22),
            ),
            (
                "bracketed_loopback_with_port",
                "[::1]:8022",
                environment.NetworkAddress("[::1]", 8022),
            ),
            (
                "bracketed_loopback_default_port",
                "[::1]",
                environment.NetworkAddress("[::1]", 22),
            ),
            (
                "bracketed_global_unicast_with_port",
                "[2001:db8::1]:53",
                environment.NetworkAddress("[2001:db8::1]", 53),
            ),
            (
                "bracketed_full_ipv6_with_port",
                "[2001:0db8:85a3:0000:0000:8a2e:0370:7334]:8022",
                environment.NetworkAddress(
                    "[2001:0db8:85a3:0000:0000:8a2e:0370:7334]", 8022
                ),
            ),
            (
                "bracketed_ipv4_mapped_ipv6",
                "[::ffff:192.0.2.1]:8022",
                environment.NetworkAddress("[::ffff:192.0.2.1]", 8022),
            ),
            (
                "bracketed_unspecified_ipv6",
                "[::]:22",
                environment.NetworkAddress("[::]", 22),
            ),
            (
                "unbracketed_link_local",
                "fe80::1",
                environment.NetworkAddress("fe80::1", 22),
            ),
            (
                "unbracketed_link_local_with_scope",
                "fe80::1%eth0",
                environment.NetworkAddress("fe80::1%eth0", 22),
            ),
            (
                "unbracketed_loopback",
                "::1",
                environment.NetworkAddress("::1", 22),
            ),
            (
                "unbracketed_global_unicast",
                "2001:db8::1",
                environment.NetworkAddress("2001:db8::1", 22),
            ),
            (
                "unbracketed_full_ipv6",
                "2001:db8:85a3:8d3:1319:8a2e:370:7348",
                environment.NetworkAddress(
                    "2001:db8:85a3:8d3:1319:8a2e:370:7348", 22
                ),
            ),
            (
                "ipv4_with_port",
                "192.168.1.1:8022",
                environment.NetworkAddress("192.168.1.1", 8022),
            ),
            (
                "ipv4_loopback_with_port",
                "127.0.0.1:22",
                environment.NetworkAddress("127.0.0.1", 22),
            ),
            (
                "hostname_with_port",
                "localhost:8022",
                environment.NetworkAddress("localhost", 8022),
            ),
            (
                "fuchsia_nodename_with_port",
                "fuchsia-1234-5678-9abc:22",
                environment.NetworkAddress("fuchsia-1234-5678-9abc", 22),
            ),
            (
                "mdns_hostname_with_port",
                "foo.local:22",
                environment.NetworkAddress("foo.local", 22),
            ),
            (
                "single_char_hostname",
                "a:22",
                environment.NetworkAddress("a", 22),
            ),
            (
                "unbracketed_ipv6_hyphen_scope",
                "fe80::1%zx-eno1",
                environment.NetworkAddress("fe80::1%zx-eno1", 22),
            ),
            ("usb_cid", "usb:cid:3", environment.CidAddress("usb", 3)),
            ("usb_cid_zero", "usb:cid:0", environment.CidAddress("usb", 0)),
            ("vsock_cid", "vsock:cid:4", environment.CidAddress("vsock", 4)),
        )
    )
    def test_parse_device_address_valid(
        self,
        _name: str,
        target_line: str,
        expected_address: environment.TargetAddress,
    ) -> None:
        """Test _parse_device_address parses various valid address formats correctly."""
        self.assertEqual(
            execution._parse_device_address(target_line), expected_address
        )

    @parameterized.expand(
        (
            ("slirp_ipv4", "127.0.0.1:39259", "127.0.0.1:39259"),
            (
                "bracketed_ipv6_with_scope_and_port",
                "[fe80::1%eth0]:8022",
                "[fe80::1%eth0]:8022",
            ),
            (
                "unbracketed_ipv6_with_scope",
                "fe80::1%eth0",
                "[fe80::1%eth0]:22",
            ),
            ("unbracketed_ipv6", "fe80::1", "[fe80::1]:22"),
            ("hostname_with_port", "localhost:8022", "localhost:8022"),
            ("usb_cid", "usb:cid:3", "usb:cid:3"),
            ("vsock_cid", "vsock:cid:4", "vsock:cid:4"),
        )
    )
    def test_parse_and_format_target_address_roundtrip(
        self,
        _name: str,
        target_line: str,
        expected_formatted: str,
    ) -> None:
        """Test parsed device addresses format back into valid ffx target addresses."""
        target_addr = execution._parse_device_address(target_line)
        self.assertEqual(target_addr.ffx_target(), expected_formatted)

    @parameterized.expand(
        (
            ("missing_closing_bracket", "[fe80::1"),
            ("empty_bracket", "[]:22"),
            ("whitespace_in_bracket", "[ ::1 ]:22"),
            ("empty_port_after_colon", "[fe80::1]:"),
            ("whitespace_in_bracket_port", "[fe80::1]: 22"),
            ("non_numeric_port", "[fe80::1]:abc"),
            ("port_non_ascii_digit", "127.0.0.1:\u00b2"),
            ("port_zero", "[fe80::1]:0"),
            ("port_too_large", "[fe80::1]:65536"),
            ("negative_port", "[fe80::1]:-1"),
            ("junk_after_bracket", "[fe80::1]extra:22"),
            ("invalid_ipv6_triple_colon", "[fe80:::1]:22"),
            ("invalid_ipv6_hex_chars", "[fe80::xyz]:22"),
            ("empty_scope_id_in_bracket", "[fe80::1%]:22"),
            ("whitespace_in_scope_id", "[fe80::1%eth0 x]:22"),
            ("double_percent_in_bracket_scope", "[fe80::1%a%b]:22"),
            ("double_percent_unbracketed", "fe80::1%a%b"),
            ("unbracketed_triple_colon", "fe80:::1"),
            ("unbracketed_invalid_hex", "fe80::xyz"),
            ("unbracketed_empty_scope_id", "fe80::1%"),
            ("missing_host_before_colon", ":8022"),
            ("error_sentence_with_colon", "Target error: 1"),
            ("whitespace_before_port", "127.0.0.1: 22"),
            ("invalid_ipv4_octets", "999.999.999.999:22"),
            ("no_colon_no_ipv6", "nohost"),
            ("usb_cid_non_numeric", "usb:cid:abc"),
            ("usb_cid_non_ascii_digit", "usb:cid:\u00b2"),
            ("usb_cid_empty", "usb:cid:"),
            ("usb_cid_extra_colon", "usb:cid:3:4"),
            ("usb_cid_extra_colon_text", "usb:cid:extra:3"),
            ("vsock_cid_non_ascii_digit", "vsock:cid:\u00b2"),
            ("whitespace_in_host", "bad host:22"),
            ("error_no_space_after_colon", "Target error:1"),
            ("slash_in_host", "host/path:22"),
            ("percent_in_host", "host%eth0:22"),
            ("bracket_in_host", "host]bad:22"),
            ("nul_in_host", "127.0.0.1\x00:22"),
            ("ansi_escape_in_host", "\x1b[32mhost\x1b[0m:22"),
            ("nul_in_ipv6_scope", "fe80::1%eth0\x00"),
            ("del_in_ipv6_scope", "fe80::1%eth0\x7f"),
            ("esc_in_bracket_ipv6_scope", "[fe80::1%eth\x1b0]:22"),
            ("colon_in_unbracketed_ipv6_scope", "fe80::1%eth0:8022"),
            ("slash_in_ipv6_scope", "fe80::1%eth0/0"),
            ("bracket_in_ipv6_scope", "[fe80::1%eth[0]:22"),
            ("rbracket_in_ipv6_scope", "fe80::1%eth]0"),
            ("fullwidth_digit_in_host", "\uff10.0.0.1:22"),
            ("leading_dot_in_host", ".1.2.3.4:22"),
            ("consecutive_dots_in_host", "1..2.3.4:22"),
            ("trailing_dot_in_host", "127.0.0.1.:22"),
            ("leading_hyphen_label", "-badhost:22"),
            ("trailing_hyphen_label", "badhost-:22"),
            ("at_sign_in_host", "user@127.0.0.1:22"),
        )
    )
    def test_parse_device_address_invalid(
        self, _name: str, target_line: str
    ) -> None:
        """Verify _parse_device_address rejects Unicode digits, error text, and invalid IPv4/scopes."""
        with self.assertRaises(execution.DeviceConfigError):
            execution._parse_device_address(target_line)

    @mock.patch.object(command.AsyncCommand, "create", autospec=True)
    async def test_run_command_logs_none_env_as_unset(
        self, mock_create: mock.AsyncMock
    ) -> None:
        """Test run_command logs None env entries as <UNSET> while forwarding them."""
        mock_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
        mock_cmd.run_to_completion = mock.AsyncMock(
            return_value=_make_cmd_output()
        )
        mock_create.return_value = mock_cmd
        recorder = mock.create_autospec(event.EventRecorder, instance=True)
        env_overlay: dict[str, str | None] = {
            "FUCHSIA_DEVICE_ADDR": "usb:cid:3",
            "FUCHSIA_SSH_PORT": None,
            "SECRET_API_KEY": "secret",
        }

        await execution.run_command(
            "my_cmd",
            recorder=recorder,
            env=env_overlay,
        )

        mock_create.assert_awaited_once_with(
            "my_cmd",
            symbolizer_args=None,
            env={
                "FUCHSIA_DEVICE_ADDR": "usb:cid:3",
                "FUCHSIA_SSH_PORT": None,
                "SECRET_API_KEY": "secret",
            },
            timeout=None,
            input_bytes=None,
        )
        recorder.emit_program_start.assert_called_once_with(
            "my_cmd",
            [],
            {
                "FUCHSIA_DEVICE_ADDR": "usb:cid:3",
                "FUCHSIA_SSH_PORT": "<UNSET>",
                "SECRET_API_KEY": "<REDACTED>",
            },
            parent=None,
            quiet_mode=False,
        )

    def _make_controllable_cmd(
        self, *, kill_only: bool = False, hang_run: bool = False, rc: int = -15
    ) -> tuple[mock.MagicMock, asyncio.Event]:
        started_ev = asyncio.Event()
        fut: asyncio.Future[None] = asyncio.get_running_loop().create_future()
        cmd_mock = mock.create_autospec(command.AsyncCommand, instance=True)
        cmd_mock._runner_task = fut
        cmd_mock._done_iterating = False

        def unblock() -> None:
            if not fut.done():
                fut.set_result(None)

        if kill_only:
            cmd_mock.kill.side_effect = unblock
        else:
            cmd_mock.terminate.side_effect = unblock

        async def wait_fn(**_kw: Any) -> command.CommandOutput:
            if not started_ev.is_set():
                started_ev.set()
                await (asyncio.Event().wait() if hang_run else fut)
                return _make_cmd_output(return_code=rc)
            await fut
            return _make_cmd_output(return_code=rc)

        cmd_mock.run_to_completion.side_effect = wait_fn
        return cmd_mock, started_ev

    @mock.patch.object(command.AsyncCommand, "create", autospec=True)
    async def test_command_abort_waits_for_process_exit_without_sleeping_full_timeout(
        self, mock_create: mock.AsyncMock
    ) -> None:
        """Verify abort_signal terminates and awaits _runner_task, escalating to kill on timeout."""
        mock_cmd, started_ev = self._make_controllable_cmd()
        mock_create.return_value = mock_cmd
        recorder, abort_signal = event.EventRecorder(), asyncio.Event()
        recorder.emit_init()
        task = asyncio.create_task(
            execution.run_command(
                "my_cmd", recorder=recorder, abort_signal=abort_signal
            )
        )
        await started_ev.wait()
        abort_signal.set()
        await asyncio.wait_for(task, timeout=1.0)
        mock_cmd.terminate.assert_called_once()
        mock_cmd.kill.assert_not_called()

        hung_cmd, hung_started = self._make_controllable_cmd(
            kill_only=True, rc=-9
        )
        mock_create.return_value = hung_cmd
        hung_abort = asyncio.Event()
        with mock.patch.object(execution, "_ABORT_GRACE_PERIOD_SECONDS", 0.01):
            hung_task = asyncio.create_task(
                execution.run_command(
                    "hung_cmd", recorder=recorder, abort_signal=hung_abort
                )
            )
            await hung_started.wait()
            hung_abort.set()
            await asyncio.wait_for(hung_task, timeout=1.0)
        hung_cmd.terminate.assert_called_once()
        hung_cmd.kill.assert_called_once()

        # Verify finally cancels and awaits abort_task before run_command returns.
        done_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
        done_cmd.run_to_completion = mock.AsyncMock(
            return_value=_make_cmd_output("ok")
        )
        mock_create.return_value = done_cmd
        created_tasks: list[asyncio.Task[Any]] = []
        real_create_task = asyncio.create_task

        def capture_abort_task(coro: Any, *a: Any, **kw: Any) -> Any:
            t = real_create_task(coro, *a, **kw)
            created_tasks.append(t)
            return t

        with mock.patch.object(execution, "asyncio", wraps=asyncio) as m_aio:
            m_aio.CancelledError = asyncio.CancelledError
            m_aio.Future = asyncio.Future
            m_aio.TimeoutError = asyncio.TimeoutError
            m_aio.create_task.side_effect = capture_abort_task
            await execution.run_command(
                "quick_cmd", abort_signal=asyncio.Event()
            )
        self.assertEqual(len(created_tasks), 1)
        self.assertTrue(created_tasks[0].done())
        self.assertTrue(created_tasks[0].cancelled())

        non_fut_cmd, nf_started = self._make_controllable_cmd()
        non_fut_cmd._runner_task = None
        mock_create.return_value = non_fut_cmd
        nf_abort = asyncio.Event()
        nf_task = asyncio.create_task(
            execution.run_command(
                "nf_cmd", recorder=recorder, abort_signal=nf_abort
            )
        )
        await nf_started.wait()
        nf_abort.set()
        await asyncio.wait_for(nf_task, timeout=1.0)
        non_fut_cmd.terminate.assert_called_once()
        non_fut_cmd.kill.assert_not_called()
        recorder.emit_end()

    async def test_run_command_cancel_terminates_and_awaits_real_subprocess(
        self,
    ) -> None:
        """Cancelling run_command terminates and reaps the subprocess before propagating CancelledError."""
        created_cmds: list[command.AsyncCommand] = []
        started_event = asyncio.Event()
        real_create = command.AsyncCommand.create

        async def wrapped_create(
            *cmd_args: Any, **cmd_kwargs: Any
        ) -> command.AsyncCommand:
            cmd = await real_create(*cmd_args, **cmd_kwargs)
            created_cmds.append(cmd)
            started_event.set()
            return cmd

        recorder = event.EventRecorder()
        recorder.emit_init()
        with mock.patch.object(
            command.AsyncCommand,
            "create",
            autospec=True,
            side_effect=wrapped_create,
        ):
            streamed_stderr: list[bytes] = []
            stderr_seen = asyncio.Event()

            def on_event(current_event: command.CommandEvent) -> None:
                if isinstance(current_event, command.StderrEvent):
                    streamed_stderr.append(current_event.text)
                    stderr_seen.set()

            task = asyncio.create_task(
                execution.run_command(
                    sys.executable,
                    "-c",
                    "import sys, time; sys.stderr.write('ready\\n'); sys.stderr.flush(); time.sleep(60)",
                    recorder=recorder,
                    on_event=on_event,
                )
            )
            await asyncio.wait_for(started_event.wait(), timeout=5.0)
            await asyncio.wait_for(stderr_seen.wait(), timeout=5.0)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task

        self.assertSequenceEqual(streamed_stderr, (b"ready\n",))
        self.assertEqual(len(created_cmds), 1)
        proc = created_cmds[0]._process
        self.assertIsNotNone(proc.returncode)
        with self.assertRaises(ProcessLookupError):
            os.kill(proc.pid, 0)

        recorder.emit_end()
        events = [e async for e in recorder.iter()]
        self.assertTrue(
            any(
                e.ending and e.payload and e.payload.program_termination
                for e in events
            ),
            events,
        )

    @parameterized.expand(
        (
            ("terminate_times_out", 0.05, False),
            ("second_cancellation", 30.0, True),
        )
    )
    async def test_run_command_cancel_escalates_to_kill(
        self,
        _name: str,
        terminate_timeout: float,
        cancel_twice: bool,
    ) -> None:
        """Cancelling run_command escalates from terminate() to kill() on timeout or second cancel."""
        events_order: list[str] = []
        streamed_events: list[command.CommandEvent] = []
        started_event = asyncio.Event()
        terminated_event = asyncio.Event()
        killed_event = asyncio.Event()

        mock_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
        mock_cmd._done_iterating = False
        mock_cmd._runner_task = None

        def on_terminate() -> None:
            events_order.append("terminate")
            terminated_event.set()

        def on_kill() -> None:
            events_order.append("kill")
            killed_event.set()

        mock_cmd.terminate.side_effect = on_terminate
        mock_cmd.kill.side_effect = on_kill

        async def fake_run_to_completion(
            callback: Callable[[command.CommandEvent], None] | None = None,
        ) -> command.CommandOutput:
            if not started_event.is_set():
                started_event.set()
                await asyncio.Future()
            await killed_event.wait()
            if callback is not None:
                callback(command.StderrEvent(text=b"drained stderr\n"))
            events_order.append("reaped")
            mock_cmd._done_iterating = True
            return command.CommandOutput("", "drained stderr\n", -9, 0.01, None)

        mock_cmd.run_to_completion.side_effect = fake_run_to_completion

        with (
            mock.patch.object(
                command.AsyncCommand,
                "create",
                autospec=True,
                return_value=mock_cmd,
            ),
            mock.patch.object(
                execution,
                "_CANCEL_TERMINATE_TIMEOUT_SECONDS",
                terminate_timeout,
            ),
            mock.patch.object(execution, "_CANCEL_KILL_TIMEOUT_SECONDS", 1.0),
        ):
            task = asyncio.create_task(
                execution.run_command("my_cmd", on_event=streamed_events.append)
            )
            await asyncio.wait_for(started_event.wait(), timeout=2.0)
            task.cancel()
            if cancel_twice:
                await asyncio.wait_for(terminated_event.wait(), timeout=2.0)
                task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(task, timeout=2.0)

        self.assertSequenceEqual(events_order, ("terminate", "kill", "reaped"))
        self.assertTrue(
            any(
                isinstance(e, command.StderrEvent)
                and e.text == b"drained stderr\n"
                for e in streamed_events
            ),
            streamed_events,
        )

    async def test_run_command_cancellation_terminates_process_and_emits_termination(
        self,
    ) -> None:
        """Verify cancelling run_command reaps real child process, closes pipes, and closes event span."""
        with tempfile.TemporaryDirectory() as tmp:
            pid_file = pathlib.Path(tmp, "child.pid")
            recorder, ready_line = event.EventRecorder(), asyncio.Event()
            recorder.emit_init()

            async def watch_events() -> list[event.Event]:
                collected: list[event.Event] = []
                async for ev in recorder.iter():
                    collected.append(ev)
                    if (
                        ev.payload is not None
                        and ev.payload.program_output is not None
                        and "READY" in ev.payload.program_output.data
                    ):
                        ready_line.set()
                return collected

            watcher = asyncio.create_task(watch_events())
            cmd_task = asyncio.create_task(
                execution.run_command(
                    "/bin/sh",
                    "-c",
                    f'echo $$ > "{pid_file}"; echo READY; exec sleep 30',
                    recorder=recorder,
                    abort_signal=asyncio.Event(),
                )
            )
            await asyncio.wait_for(ready_line.wait(), timeout=2.0)
            child_pid = int(pid_file.read_text(encoding="utf-8").strip())
            cmd_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await cmd_task
            recorder.emit_end()
            events = await watcher
            with self.assertRaises(ProcessLookupError):
                os.kill(child_pid, 0)
            term_events = [
                e
                for e in events
                if e.payload is not None
                and e.payload.program_termination is not None
            ]
            self.assertEqual(len(term_events), 1)
            self.assertEqual(term_events[0].error, "Command cancelled")

        stuck_cmd, stuck_started = self._make_controllable_cmd(
            kill_only=True, hang_run=True, rc=-9
        )
        p_create = mock.patch.object(
            command.AsyncCommand,
            "create",
            autospec=True,
            return_value=stuck_cmd,
        )
        p_grace = mock.patch.object(
            execution, "_CANCEL_TERMINATE_TIMEOUT_SECONDS", 0.01
        )
        with p_create, p_grace:
            t = asyncio.create_task(execution.run_command("stuck_bin"))
            await stuck_started.wait()
            t.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await t
        stuck_cmd.terminate.assert_called_once()
        stuck_cmd.kill.assert_called_once()

        for post_err in (
            asyncio.CancelledError(),
            command.AsyncCommandError("post-term"),
        ):
            dup_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
            dup_cmd._runner_task = "not_a_future"

            async def emit_then_raise(
                callback: Any = None, *, err: BaseException = post_err
            ) -> command.CommandOutput:
                assert callback is not None
                callback(command.TerminationEvent(return_code=1, runtime=0.1))
                raise err

            dup_cmd.run_to_completion.side_effect = emit_then_raise
            dup_rec = event.EventRecorder()
            dup_rec.emit_init()
            with mock.patch.object(
                command.AsyncCommand,
                "create",
                autospec=True,
                return_value=dup_cmd,
            ):
                if isinstance(post_err, asyncio.CancelledError):
                    with self.assertRaises(asyncio.CancelledError):
                        await execution.run_command("dup_bin", recorder=dup_rec)
                else:
                    cmd_output = await execution.run_command(
                        "dup_bin", recorder=dup_rec
                    )
                    self.assertIsNone(cmd_output)
            dup_rec.emit_end()
            dup_terms = [
                e
                async for e in dup_rec.iter()
                if e.payload is not None
                and e.payload.program_termination is not None
            ]
            self.assertEqual(len(dup_terms), 1)

    async def test_run_command_cancel_nested_cancel_and_runner_error(
        self,
    ) -> None:
        """Verify nested cancel or runner failure during grace wait still kills and closes span."""
        # Case 1: nested CancelledError while waiting in the cancel grace window.
        nested_started = asyncio.Event()
        nested_terminated = asyncio.Event()
        nested_killed = asyncio.Event()
        nested_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
        nested_cmd._done_iterating = False

        def _nested_terminate() -> None:
            nested_terminated.set()

        def _nested_kill() -> None:
            nested_killed.set()

        nested_cmd.terminate.side_effect = _nested_terminate
        nested_cmd.kill.side_effect = _nested_kill

        async def _nested_run(callback: Any = None) -> command.CommandOutput:
            if not nested_started.is_set():
                nested_started.set()
                await asyncio.Future()
            await nested_killed.wait()
            return _make_cmd_output("")

        nested_cmd.run_to_completion.side_effect = _nested_run

        nested_rec = event.EventRecorder()
        nested_rec.emit_init()
        with (
            mock.patch.object(
                command.AsyncCommand,
                "create",
                autospec=True,
                return_value=nested_cmd,
            ),
            mock.patch.object(
                execution, "_CANCEL_TERMINATE_TIMEOUT_SECONDS", 5.0
            ),
            mock.patch.object(execution, "_CANCEL_KILL_TIMEOUT_SECONDS", 1.0),
        ):
            t = asyncio.create_task(
                execution.run_command("nested_bin", recorder=nested_rec)
            )
            await nested_started.wait()
            t.cancel()
            await nested_terminated.wait()
            # Yield once so run_command enters the grace-period wait_for, then cancel again.
            await asyncio.sleep(0)
            t.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await t

        nested_cmd.terminate.assert_called_once()
        nested_cmd.kill.assert_called_once()
        nested_rec.emit_end()
        nested_terms = [
            e
            async for e in nested_rec.iter()
            if e.payload is not None
            and e.payload.program_termination is not None
        ]
        self.assertEqual(len(nested_terms), 1)
        self.assertEqual(nested_terms[0].error, "Command cancelled")

        # Case 2: run_to_completion fails with RuntimeError during the cancel grace window.
        err_started = asyncio.Event()
        err_cmd = mock.create_autospec(command.AsyncCommand, instance=True)
        err_cmd._done_iterating = False

        async def _err_run(callback: Any = None) -> command.CommandOutput:
            if not err_started.is_set():
                err_started.set()
                await asyncio.Future()
            raise RuntimeError("runner failed")

        err_cmd.run_to_completion.side_effect = _err_run

        err_rec = event.EventRecorder()
        err_rec.emit_init()
        with (
            mock.patch.object(
                command.AsyncCommand,
                "create",
                autospec=True,
                return_value=err_cmd,
            ),
            mock.patch.object(
                execution, "_CANCEL_TERMINATE_TIMEOUT_SECONDS", 5.0
            ),
        ):
            t2 = asyncio.create_task(
                execution.run_command("err_bin", recorder=err_rec)
            )
            await err_started.wait()
            t2.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await t2

        err_cmd.terminate.assert_called_once()
        err_cmd.kill.assert_called_once()
        err_rec.emit_end()
        err_terms = [
            e
            async for e in err_rec.iter()
            if e.payload is not None
            and e.payload.program_termination is not None
        ]
        self.assertEqual(len(err_terms), 1)
        self.assertEqual(err_terms[0].error, "Command cancelled")


_HOST_FILTER_CASES = (
    (
        "rust",
        "rust.sh",
        _RUST_SH,
        ("--test-filter", "tests::*match*", "--also-run-disabled-tests"),
        "tests::test_matching: test\ntests::test_other: test\n",
        ("rust.sh", "--include-ignored", "--exact", "tests::test_matching"),
    ),
    (
        "go",
        "go.sh",
        _GO_SH,
        ("--test-filter", "TestQEMU*/sub_1"),
        "TestAEMU\nTestQEMUBuilder\n",
        ("go.sh", "-test.run", "^TestQEMU.*$/sub_1"),
    ),
    (
        "gtest",
        "gtest_bin",
        _ELF_GTEST,
        ("--test-filter", "Opt*"),
        "ArgsParser\n  .General\n  .OptStruct\n",
        ("gtest_bin", "--gtest_filter=ArgsParser.OptStruct"),
    ),
    (
        "gunit_disabled",
        "gunit_bin",
        _ELF_GUNIT,
        ("--test-filter", "*Opt*", "--also-run-disabled-tests"),
        "ArgsParser.\n  General\n  DISABLED_OptStruct\n",
        (
            "gunit_bin",
            "--gunit_also_run_disabled_tests",
            "--gunit_filter=ArgsParser.DISABLED_OptStruct",
        ),
    ),
)

_ENUMERATE_HOST_CASES = (
    (
        "rust_strips_benchmarks_and_headers",
        "rust.sh",
        _RUST_SH,
        None,
        (),
        "starting tool rust_test_parser\nmod::case_a: test\nmod::bench_b: benchmark\ntop_case: test\n\n2 tests, 1 benchmark\n",
        ("--list", "--format=terse"),
        "mod::case_a\ntop_case",
    ),
    (
        "go_strips_wrapper_and_pass_lines",
        "go.sh",
        _GO_SH,
        None,
        (),
        "starting tool go_test_parser\nRunning host_x64/bin\nTestAlpha\nBenchmarkBeta\nExampleGamma\nFuzzDelta\nPASS\nok  pkg 0.001s\n",
        ("-test.list", "."),
        "TestAlpha\nBenchmarkBeta\nExampleGamma\nFuzzDelta",
    ),
    (
        "gtest_excludes_disabled_by_default",
        "gtest_bin",
        _ELF_GTEST,
        None,
        (),
        "Suite.\n  ActiveCase\n  DISABLED_SlowCase\n",
        ("--gtest_list_tests",),
        "Suite.ActiveCase",
    ),
    (
        "gtest_includes_disabled_when_requested",
        "gtest_bin",
        _ELF_GTEST,
        None,
        ("--also-run-disabled-tests",),
        "Suite.\n  ActiveCase\n  DISABLED_SlowCase\n",
        ("--gtest_list_tests", "--gtest_also_run_disabled_tests"),
        "Suite.ActiveCase\nSuite.DISABLED_SlowCase",
    ),
    (
        "gunit_includes_disabled_when_requested",
        "gunit_bin",
        _ELF_GUNIT,
        None,
        ("--also-run-disabled-tests",),
        "Suite.\n  ActiveCase\n  DISABLED_SlowCase\n",
        ("--gunit_list_tests", "--gunit_also_run_disabled_tests"),
        "Suite.ActiveCase\nSuite.DISABLED_SlowCase",
    ),
    (
        "mobly_zero_cases_banner_only",
        "mobly.sh",
        b'#!/bin/bash\nexec ./mobly_driver "$@"\n',
        "list_mobly_tests",
        (),
        "Starting Mobly driver...\n==========> EmptyMoblySuite <==========\n",
        ("--list_mobly_tests",),
        "",
    ),
)


class TestHostTestFiltering(_ExecutionTestCase):
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_python_unittest_host_filter_and_custom_callable(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        py_test = _make_host_test(
            "host_x64/py_test.sh",
            list_cases_argument="list_host_python_unittests",
        )
        test_exec, flags = _make_test_execution(
            py_test, ("--test-filter", "*alpha*", "--", "--extra-flag")
        )
        mock_run_command.side_effect = (
            _make_cmd_output("MySuite.test_alpha\nMySuite.test_beta\n"),
            _make_cmd_output("OK"),
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        await test_exec.run(recorder, flags, event.GLOBAL_RUN_ID)
        self.assertEqual(mock_run_command.call_count, 2)
        self.assertSequenceEqual(
            mock_run_command.call_args_list[0].args,
            (
                "/out/fuchsia/host_x64/py_test.sh",
                "--list_host_python_unittests",
            ),
        )
        self.assertSequenceEqual(
            mock_run_command.call_args_list[1].args,
            ("host_x64/py_test.sh", "MySuite.test_alpha", "--extra-flag"),
        )

        # Empty unittest case list raises TestFilterUnsupported.
        mock_run_command.reset_mock()
        mock_run_command.side_effect = (_make_cmd_output(""),)
        empty_exec, _ = _make_test_execution(
            py_test, ("--test-filter", "*alpha*")
        )
        with self.assertRaises(execution.TestFilterUnsupported):
            await empty_exec.run(recorder, flags, event.GLOBAL_RUN_ID)

        # On-disk custom main_callable wrapper omits enumerate cmd and raises TestFilterUnsupported.
        mock_run_command.reset_mock()
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = pathlib.Path(tmp)
            (out_dir / "custom_main.py").write_text(
                "def custom_main(): pass\n", encoding="utf-8"
            )
            (out_dir / "custom_py.sh").write_text(
                "#!/bin/bash\n"
                'if [[ "$1" == "--list_host_python_unittests" ]]; then\n'
                "  exec python3 lister.pyz --list_tests 'custom_main.py'\n"
                "fi\n"
                "exec python3 'custom_main.py' \"$@\"\n",
                encoding="utf-8",
            )
            custom_exec, custom_flags = _make_test_execution(
                _make_host_test(
                    "custom_py.sh",
                    list_cases_argument="list_host_python_unittests",
                ),
                ("--test-filter", "*alpha*"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            self.assertIsNone(custom_exec.enumerate_cases_command_line())
            with self.assertRaises(execution.TestFilterUnsupported):
                await custom_exec.run(
                    recorder, custom_flags, event.GLOBAL_RUN_ID
                )
            mock_run_command.assert_not_called()
        recorder.emit_end()

    @parameterized.expand(_HOST_FILTER_CASES)
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_rust_go_and_gtest_host_filtering(
        self,
        _name: str,
        rel_path: str,
        file_bytes: bytes,
        cli_flags: Sequence[str],
        enum_stdout: str,
        expected_run_args: Sequence[str],
        mock_run_command: mock.AsyncMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, rel_path).write_bytes(file_bytes)
            test_exec, flags = _make_test_execution(
                _make_host_test(rel_path),
                cli_flags,
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            mock_run_command.side_effect = (
                _make_cmd_output(enum_stdout),
                _make_cmd_output("PASS"),
            )
            recorder = event.EventRecorder()
            recorder.emit_init()
            await test_exec.run(recorder, flags, event.GLOBAL_RUN_ID)
            recorder.emit_end()
            self.assertEqual(
                mock_run_command.call_args_list[0].kwargs["timeout"],
                execution.DEFAULT_TIMEOUT + flags.timeout_grace_period,
            )
            self.assertSequenceEqual(
                mock_run_command.call_args_list[1].args, expected_run_args
            )

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_opaque_and_missing_host_filter_errors(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "opaque.sh").write_text(
                '#!/bin/bash\nexec ./custom_tool "$@"\n', encoding="utf-8"
            )
            recorder = event.EventRecorder()
            recorder.emit_init()
            opaque_exec, opaque_flags = _make_test_execution(
                _make_host_test("opaque.sh"),
                ("--test-filter", "anything"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            with self.assertRaises(execution.TestFilterUnsupported):
                await opaque_exec.run(
                    recorder, opaque_flags, event.GLOBAL_RUN_ID
                )
            missing_exec, missing_flags = _make_test_execution(
                _make_host_test("unbuilt_bin"),
                ("--test-filter", "anything"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            with self.assertRaises(execution.TestCouldNotRun):
                await missing_exec.run(
                    recorder, missing_flags, event.GLOBAL_RUN_ID
                )
            mock_run_command.assert_not_called()
            recorder.emit_end()

    @parameterized.expand(_ENUMERATE_HOST_CASES)
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_enumerate_test_cases_host_runners(
        self,
        _name: str,
        rel_path: str,
        file_bytes: bytes,
        list_arg: str | None,
        cli_flags: Sequence[str],
        raw_stdout: str,
        expected_enum_flags: Sequence[str],
        expected_stdout: str,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, rel_path).write_bytes(file_bytes)
            test_exec, _flags = _make_test_execution(
                _make_host_test(rel_path, list_cases_argument=list_arg),
                cli_flags,
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            mock_run_command.return_value = _make_cmd_output(raw_stdout)
            recorder = event.EventRecorder()
            recorder.emit_init()
            enumeration_output = await test_exec.enumerate_test_cases(recorder)
            recorder.emit_end()

            assert enumeration_output is not None
            mock_run_command.assert_called_once()
            self.assertSequenceEqual(
                mock_run_command.call_args.args,
                (f"{tmp}/{rel_path}", *expected_enum_flags),
            )
            self.assertEqual(enumeration_output.stdout, expected_stdout)

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_enumerate_mobly_nonzero_preserves_stdout(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Verify failed Mobly enumeration preserves raw diagnostic stdout."""
        test_exec, _flags = _make_test_execution(
            _make_host_test(
                "host_x64/mobly", list_cases_argument="list_mobly_tests"
            )
        )
        mock_run_command.return_value = _make_cmd_output(
            "FATAL: missing config yaml", "err", return_code=1
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        out = await test_exec.enumerate_test_cases(recorder)
        recorder.emit_end()
        assert out is not None
        self.assertEqual(out.stdout, "FATAL: missing config yaml")
        self.assertEqual(
            test_exec.enumerate_cases_output_template(),
            'fx test --e2e {test_name} --test-filter "{test_case}"',
        )

    @parameterized.expand(
        (
            (
                "rust_include_ignored",
                "rust.sh",
                _RUST_SH,
                ("rust.sh", "--include-ignored"),
            ),
            (
                "gtest_also_run_disabled",
                "gtest_bin",
                _ELF_GTEST,
                ("gtest_bin", "--gtest_also_run_disabled_tests"),
            ),
            (
                "gunit_also_run_disabled",
                "gunit_bin",
                _ELF_GUNIT,
                ("gunit_bin", "--gunit_also_run_disabled_tests"),
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_also_run_disabled_tests_without_filter(
        self,
        _name: str,
        rel_path: str,
        file_bytes: bytes,
        expected_args: Sequence[str],
        mock_run_command: mock.AsyncMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, rel_path).write_bytes(file_bytes)
            test_exec, flags = _make_test_execution(
                _make_host_test(rel_path),
                ("--also-run-disabled-tests",),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            mock_run_command.return_value = _make_cmd_output("ok")
            recorder = event.EventRecorder()
            recorder.emit_init()
            await test_exec.run(recorder, flags, event.GLOBAL_RUN_ID)
            recorder.emit_end()
            mock_run_command.assert_called_once()
            self.assertSequenceEqual(
                mock_run_command.call_args.args, expected_args
            )

    @parameterized.expand(
        (
            (
                "enum_nonzero_exit",
                _make_cmd_output("", "enumeration error", 2),
                "Suite.*",
                execution.TestCouldNotRun,
            ),
            ("enum_none_output", None, "Suite.*", execution.TestCouldNotRun),
            (
                "enum_timeout",
                _make_cmd_output("", "", -15, was_timeout=True),
                "Suite.*",
                execution.TestTimeout,
            ),
            (
                "zero_matching_cases",
                _make_cmd_output("Suite.\n  CaseA\n"),
                "NoMatch*",
                execution.TestSkipped,
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_run_host_filter_aborts_before_binary_on_enum_error_or_zero_match(
        self,
        _name: str,
        enum_output: command.CommandOutput | None,
        filter_pattern: str,
        expected_exc: type[execution.TestExecutionError],
        mock_run_command: mock.AsyncMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "gtest_bin").write_bytes(
                b"\x7fELF\x02\x01\x01\x00--gtest_filter\x00"
            )
            test_exec, flags = _make_test_execution(
                _make_host_test("gtest_bin"),
                ("--test-filter", filter_pattern),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            mock_run_command.return_value = enum_output
            recorder = event.EventRecorder()
            recorder.emit_init()
            with self.assertRaises(expected_exc):
                await test_exec.run(recorder, flags, event.GLOBAL_RUN_ID)
            recorder.emit_end()
            mock_run_command.assert_called_once()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_host_filter_and_run_respect_abort_signal(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Verify pre-set and mid-enumeration abort_signal raise TestAborted on host tests."""
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "gtest_bin").write_bytes(
                b"\x7fELF\x02\x01\x01\x00--gtest_filter\x00"
            )
            recorder = event.EventRecorder()
            recorder.emit_init()

            # 1. Pre-set abort_signal with --test-filter raises TestAborted without enumerating.
            pre_abort = asyncio.Event()
            pre_abort.set()
            filt_exec, filt_flags = _make_test_execution(
                _make_host_test("gtest_bin"),
                ("--test-filter", "Suite.*"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            with self.assertRaises(execution.TestAborted):
                await filt_exec.run(
                    recorder,
                    filt_flags,
                    event.GLOBAL_RUN_ID,
                    abort_signal=pre_abort,
                )
            mock_run_command.assert_not_called()

            # 2. abort_signal firing during enumeration (-15) raises TestAborted, not TestCouldNotRun.
            mid_abort = asyncio.Event()

            async def abort_during_enum(
                *_a: str, **_kw: Any
            ) -> command.CommandOutput:
                mid_abort.set()
                return _make_cmd_output("", "", return_code=-15)

            mock_run_command.side_effect = abort_during_enum
            with self.assertRaises(execution.TestAborted):
                await filt_exec.run(
                    recorder,
                    filt_flags,
                    event.GLOBAL_RUN_ID,
                    abort_signal=mid_abort,
                )
            mock_run_command.assert_called_once()

            # 3. Pre-set abort_signal without --test-filter raises TestAborted before running binary.
            mock_run_command.reset_mock()
            plain_exec, plain_flags = _make_test_execution(
                _make_host_test("gtest_bin"),
                exec_env=_make_exec_env("/fuchsia", tmp),
            )
            with self.assertRaises(execution.TestAborted):
                await plain_exec.run(
                    recorder,
                    plain_flags,
                    event.GLOBAL_RUN_ID,
                    abort_signal=pre_abort,
                )
            mock_run_command.assert_not_called()
            recorder.emit_end()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_mobly_e2e_glob_and_exclusion_filter_and_zero_match_skip(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        device_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("127.0.0.1", 22),
            name="fuchsia-dut",
            private_key_path="/path/to/key",
        )
        mobly_test = _make_host_test(
            "host_x64/mobly_e2e",
            list_cases_argument="list_mobly_tests",
            is_e2e=True,
        )
        raw_mobly_list = (
            "==========> MyMoblySuite <==========\n"
            "test_fast\n"
            "test_slow\n"
            "helper_case\n"
        )
        recorder = event.EventRecorder()
        recorder.emit_init()

        match_exec, match_flags = _make_test_execution(
            mobly_test,
            ("--e2e", "--test-filter=test_*", "--test-filter=-*_slow"),
            device_env=device_env,
        )
        mock_run_command.side_effect = (
            _make_cmd_output(raw_mobly_list),
            _make_cmd_output("PASS"),
        )
        await match_exec.run(recorder, match_flags, event.GLOBAL_RUN_ID)
        self.assertSequenceEqual(
            mock_run_command.call_args_list[1].args,
            (
                "host_x64/mobly_e2e",
                "--ssh-key",
                "/path/to/key",
                "--test_cases",
                "test_fast",
            ),
        )

        mock_run_command.reset_mock()
        skip_exec, skip_flags = _make_test_execution(
            mobly_test,
            ("--e2e", "--test-filter", "unmatched_*"),
            device_env=device_env,
        )
        mock_run_command.side_effect = (_make_cmd_output(raw_mobly_list),)
        with self.assertRaises(execution.TestSkipped):
            await skip_exec.run(recorder, skip_flags, event.GLOBAL_RUN_ID)
        mock_run_command.assert_called_once()
        recorder.emit_end()

        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, "hermetic_mobly.sh").write_text(
                '#!/bin/bash\nexec host_x64/mobly_test_parser ./driver ./test "$@"\n',
                encoding="utf-8",
            )
            hermetic_exec, _ = _make_test_execution(
                _make_host_test("hermetic_mobly.sh", is_e2e=True),
                ("--e2e",),
                exec_env=_make_exec_env("/fuchsia", tmp),
                device_env=device_env,
            )
            self.assertSequenceEqual(
                hermetic_exec.enumerate_cases_command_line() or (),
                (f"{tmp}/hermetic_mobly.sh", "--list_mobly_tests"),
            )
            self.assertSequenceEqual(
                hermetic_exec.command_line(
                    extra_runner_args=("--test_cases", "test_fast")
                ),
                (
                    "hermetic_mobly.sh",
                    "--ssh-key",
                    "/path/to/key",
                    "--test_cases",
                    "test_fast",
                ),
            )


class TestPackagePreResolution(_ExecutionTestCase):
    def _make_device_test(
        self,
        *,
        package_url: str
        | None = "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
        path: str | None = "bin/foo_test_wrapper.sh",
        os_name: str = "linux",
        timeout_secs: int | None = None,
        package_resolution_timeout_secs: Any = None,
        component_url: str
        | None = "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
    ) -> test_list_file.Test:
        return _make_test_entry(
            os_name=os_name,
            package_url=package_url,
            path=path,
            timeout_secs=timeout_secs,
            package_resolution_timeout_secs=package_resolution_timeout_secs,
            execution_entry=(
                test_list_file.TestListExecutionEntry(component_url)
                if component_url is not None
                else None
            ),
        )

    @parameterized.expand(
        (
            ("none", None, None),
            ("empty", "", None),
            ("bootfs_url", "fuchsia-boot:///foo#meta/foo_test.cm", None),
            (
                "component_url",
                "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                "fuchsia-pkg://fuchsia.com/foo",
            ),
            (
                "bare_package_url",
                "fuchsia-pkg://fuchsia.com/foo",
                "fuchsia-pkg://fuchsia.com/foo",
            ),
            (
                "hashed_component_url",
                "fuchsia-pkg://fuchsia.com/foo?hash=abc123#meta/foo_test.cm",
                "fuchsia-pkg://fuchsia.com/foo?hash=abc123",
            ),
        )
    )
    def test_extract_package_resolve_url(
        self, _name: str, package_url: str | None, expected: str | None
    ) -> None:
        self.assertEqual(
            execution._extract_package_resolve_url(package_url), expected
        )

    @parameterized.expand(
        (
            (
                "default",
                None,
                None,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            (
                "zero_configured_uses_default",
                None,
                0,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            (
                "bool_configured_uses_default",
                None,
                True,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            (
                "inf_configured_uses_default",
                None,
                math.inf,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            (
                "nan_configured_uses_default",
                None,
                math.nan,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            ("explicit_configured", None, 660, None, 660),
            (
                "cli_timeout_does_not_override_default",
                30,
                None,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
            ),
            ("cli_timeout_does_not_override_configured", 30, 660, None, 660),
            ("zero_cli_timeout_disables_default", 0, None, None, None),
            ("zero_cli_timeout_disables_configured", 0, 660, None, None),
            ("zero_override_disables_configured", 30, 660, 0, None),
        )
    )
    def test_calculate_package_resolution_timeout(
        self,
        _name: str,
        cli_timeout: float | None,
        configured_timeout: Any,
        override: float | None,
        expected: float | None,
    ) -> None:
        cli = ["--timeout", str(cli_timeout)] if cli_timeout is not None else []
        test, _flags = _make_test_execution(
            self._make_device_test(
                package_resolution_timeout_secs=configured_timeout
            ),
            cli,
        )
        self.assertEqual(
            test._calculate_package_resolution_timeout(override), expected
        )

    @parameterized.expand(
        (
            (
                "test_pilot_wrapper_with_configured_timeout",
                "bin/foo_test_wrapper.sh",
                "linux",
                30,
                660,
                660,
                ("/out/fuchsia/bin/foo_test_wrapper.sh", "--timeout=30"),
                30,
            ),
            (
                "legacy_ffx_test_with_default_timeout",
                None,
                "fuchsia",
                None,
                None,
                execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT,
                ("fx", "--dir", "/out/fuchsia", "ffx", "test", "run"),
                execution.DEFAULT_TIMEOUT,
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_pre_resolves_package_before_running_test(
        self,
        _name: str,
        path: str | None,
        os_name: str,
        timeout_secs: int | None,
        pkg_timeout_secs: int | None,
        expected_resolve_timeout: float,
        expected_test_prefix: Sequence[str],
        expected_base_timeout: float,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        test, flags = _make_test_execution(
            self._make_device_test(
                path=path,
                os_name=os_name,
                timeout_secs=timeout_secs,
                package_resolution_timeout_secs=pkg_timeout_secs,
            ),
            ("--no-use-package-hash",),
        )
        mock_run_command.side_effect = (
            _make_cmd_output("Successfully resolved"),
            _make_cmd_output("PASSED"),
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        output = await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

        self.assertEqual(output.stdout, "PASSED")
        self.assertEqual(mock_run_command.call_count, 2)
        resolve_call, test_call = mock_run_command.call_args_list
        self.assertSequenceEqual(
            resolve_call.args,
            (
                "fx",
                "--dir",
                "/out/fuchsia",
                "ffx",
                "target",
                "package",
                "resolve",
                "fuchsia-pkg://fuchsia.com/foo",
            ),
        )
        self.assertEqual(
            resolve_call.kwargs["timeout"], expected_resolve_timeout
        )
        self.assertFalse(resolve_call.kwargs["print_verbatim"])
        self.assertSequenceEqual(
            test_call.args[: len(expected_test_prefix)], expected_test_prefix
        )
        self.assertEqual(
            test_call.kwargs["timeout"],
            expected_base_timeout + flags.timeout_grace_period,
        )

    @parameterized.expand(
        (
            ("host_test", _make_host_test("host_x64/foo"), ()),
            (
                "e2e_test",
                _make_host_test("host_x64/foo_e2e", is_e2e=True),
                ("--e2e",),
            ),
            (
                "bootfs_component_test",
                _make_test_entry(
                    os_name="fuchsia",
                    package_url="fuchsia-boot:///foo#meta/foo_test.cm",
                    execution_entry=test_list_file.TestListExecutionEntry(
                        "fuchsia-boot:///foo#meta/foo_test.cm"
                    ),
                ),
                ("--no-use-package-hash",),
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_skips_pre_resolution_for_non_fuchsia_pkg_tests(
        self,
        _name: str,
        entry: test_list_file.Test,
        cli_flags: Sequence[str],
        mock_run_command: mock.AsyncMock,
    ) -> None:
        test, flags = _make_test_execution(entry, cli_flags)
        mock_run_command.return_value = _make_cmd_output("PASSED")
        recorder = event.EventRecorder()
        recorder.emit_init()
        await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()
        mock_run_command.assert_called_once()
        self.assertNotIn("resolve", mock_run_command.call_args.args)

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_resolution_timeout_warns_and_continues_to_run_test(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        test, flags = _make_test_execution(
            self._make_device_test(timeout_secs=45), ("--no-use-package-hash",)
        )
        mock_run_command.side_effect = (
            _make_cmd_output(return_code=-15, was_timeout=True),
            _make_cmd_output("PASSED"),
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        output = await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

        self.assertEqual(output.stdout, "PASSED")
        self.assertEqual(mock_run_command.call_count, 2)
        warnings_logged = await _collect_messages(
            recorder, event.MessageLevel.WARNING
        )
        self.assertTrue(
            any(
                f"Timed out resolving package {_FOO_PKG} after {execution.DEFAULT_PACKAGE_RESOLUTION_TIMEOUT} seconds"
                in m
                for m in warnings_logged
            )
        )

    @parameterized.expand(
        (
            (
                "nonzero_with_stderr",
                _make_cmd_output("", "PackageNotFound\n", 1),
                "PackageNotFound",
                "exit code 1",
            ),
            (
                "nonzero_empty_output",
                _make_cmd_output("", "", 1),
                "exit code 1",
                "exit code 1",
            ),
            (
                "launch_error_none",
                None,
                "failed to run command",
                "failed to run command",
            ),
        )
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_resolution_failure_raises_test_failed_without_running_test(
        self,
        _name: str,
        resolve_output: command.CommandOutput | None,
        expected_verbatim_substring: str,
        expected_error_substring: str,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        test, flags = _make_test_execution(
            self._make_device_test(), ("--no-use-package-hash",)
        )
        mock_run_command.return_value = resolve_output
        recorder = event.EventRecorder()
        recorder.emit_init()
        with self.assertRaises(execution.TestPackageResolutionFailed) as cm:
            await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        recorder.emit_end()

        mock_run_command.assert_called_once()
        self.assertIsInstance(cm.exception, execution.TestFailed)
        self.assertIs(cm.exception.command_output, resolve_output)
        self.assertIn(expected_error_substring, str(cm.exception))
        verbatim_messages = await _collect_messages(
            recorder, event.MessageLevel.VERBATIM
        )
        self.assertTrue(
            any(expected_verbatim_substring in m for m in verbatim_messages)
        )

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_resolution_respects_abort_signal_and_cancellation(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        test, flags = _make_test_execution(
            self._make_device_test(), ("--no-use-package-hash",)
        )
        recorder = event.EventRecorder()
        recorder.emit_init()

        pre_aborted = asyncio.Event()
        pre_aborted.set()
        with self.assertRaises(execution.TestAborted) as cm:
            await test.run(
                recorder, flags, event.GLOBAL_RUN_ID, abort_signal=pre_aborted
            )
        self.assertIsNone(cm.exception.command_output)
        mock_run_command.assert_not_called()

        for was_timeout, rc in ((True, -15), (False, 0)):
            mock_run_command.reset_mock()
            mid_abort = asyncio.Event()

            async def set_abort_and_return(
                *_a: str,
                _wt: bool = was_timeout,
                _rc: int = rc,
                **_kw: Any,
            ) -> command.CommandOutput:
                mid_abort.set()
                return _make_cmd_output(return_code=_rc, was_timeout=_wt)

            mock_run_command.side_effect = set_abort_and_return
            with self.assertRaises(execution.TestAborted) as cm:
                await test.run(
                    recorder, flags, event.GLOBAL_RUN_ID, abort_signal=mid_abort
                )
            self.assertIsNone(cm.exception.command_output)
            mock_run_command.assert_called_once()

        mock_run_command.reset_mock()
        mock_run_command.side_effect = asyncio.CancelledError()
        with self.assertRaises(asyncio.CancelledError):
            await test.run(recorder, flags, event.GLOBAL_RUN_ID)
        mock_run_command.assert_called_once()
        recorder.emit_end()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_pre_resolves_pinned_package_hash_for_legacy_ffx_test(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repos_file = _write_package_repo_fixture(
                tmp, {"foo/0": {"custom": {"merkle": "deadbeef"}}}
            )
            exec_env = _make_exec_env(
                "/fuchsia", "/out/fuchsia", package_repositories_file=repos_file
            )
            recorder = event.EventRecorder()
            recorder.emit_init()

            legacy_test, pinned_flags = _make_test_execution(
                self._make_device_test(path=None, os_name="fuchsia"),
                exec_env=exec_env,
            )
            mock_run_command.side_effect = (
                _make_cmd_output("Successfully resolved"),
                _make_cmd_output("PASSED"),
            )
            await legacy_test.run(recorder, pinned_flags, event.GLOBAL_RUN_ID)
            self.assertEqual(
                mock_run_command.call_args_list[0].args[-1],
                "fuchsia-pkg://fuchsia.com/foo?hash=deadbeef",
            )
            self.assertIn(
                "fuchsia-pkg://fuchsia.com/foo?hash=deadbeef#meta/foo_test.cm",
                mock_run_command.call_args_list[1].args,
            )

            mock_run_command.reset_mock()
            mock_run_command.side_effect = (
                _make_cmd_output("Successfully resolved"),
                _make_cmd_output("PASSED"),
            )
            pilot_test, _ = _make_test_execution(
                self._make_device_test(
                    path="bin/foo_test_wrapper.sh", os_name="linux"
                ),
                exec_env=exec_env,
            )
            await pilot_test.run(recorder, pinned_flags, event.GLOBAL_RUN_ID)
            self.assertEqual(
                mock_run_command.call_args_list[0].args[-1],
                "fuchsia-pkg://fuchsia.com/foo",
            )
            recorder.emit_end()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_resolution_environment_and_nodename_handling(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        device_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("127.0.0.1", 39259),
            name="my-target",
            private_key_path="/path/to/fuchsia_ed25519",
        )
        recorder = event.EventRecorder()
        recorder.emit_init()

        test_minimal, flags_minimal = _make_test_execution(
            self._make_device_test(),
            (
                "--no-use-package-hash",
                "-e",
                "PATH=/custom/path",
                "-e",
                "FUCHSIA_NODENAME=ignored-override",
                "--",
                "--test-arg",
            ),
            exec_env=_make_exec_env(
                "/fuchsia", "/outside/checkout/out", usb_socket_path="/tmp/u.s"
            ),
            device_env=device_env,
        )
        mock_run_command.side_effect = (
            _make_cmd_output("Successfully resolved"),
            _make_cmd_output("PASSED"),
        )
        await test_minimal.run(recorder, flags_minimal, event.GLOBAL_RUN_ID)
        self.assertEqual(
            mock_run_command.call_args_list[0].kwargs["env"],
            {"FUCHSIA_DEVICE_ADDR": "127.0.0.1:39259"},
        )

        mock_run_command.reset_mock()
        mock_run_command.side_effect = (
            _make_cmd_output("Successfully resolved"),
            _make_cmd_output("PASSED"),
        )
        test_nodename, flags_nn = _make_test_execution(
            self._make_device_test(),
            ("--no-use-package-hash",),
            device_env=device_env,
        )
        with mock.patch.dict(os.environ, {"FUCHSIA_NODENAME": "my-target"}):
            await test_nodename.run(recorder, flags_nn, event.GLOBAL_RUN_ID)
        resolve_call = mock_run_command.call_args_list[0]
        self.assertContainsSublist(("-t", "my-target"), resolve_call.args)
        self.assertIsNone(resolve_call.kwargs["env"])
        recorder.emit_end()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_package_resolution_cache_reuse_coalescing_abort_and_targets(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        recorder = event.EventRecorder()
        recorder.emit_init()

        def make_cached(
            cache_obj: execution.PackageResolutionCache,
            path: str = "bin/foo_test_wrapper.sh",
            url: str = _FOO_URL,
            dev: environment.DeviceEnvironment | None = None,
        ) -> tuple[execution.TestExecution, args.Flags]:
            return _make_test_execution(
                self._make_device_test(
                    package_url=url, path=path, component_url=url
                ),
                ("--no-use-package-hash",),
                device_env=dev,
                package_resolution_cache=cache_obj,
            )

        # 1. Reuses resolved package across components and separates distinct targets.
        cache = execution.PackageResolutionCache()
        shared_a = "fuchsia-pkg://fuchsia.com/shared-pkg#meta/a.cm"
        shared_b = "fuchsia-pkg://fuchsia.com/shared-pkg#meta/b.cm"
        comp_a, flags = make_cached(cache, "bin/comp_a.sh", shared_a)
        comp_b, _ = make_cached(cache, "bin/comp_b.sh", shared_b)
        comp_other_target, _ = make_cached(
            cache,
            "bin/comp_a.sh",
            shared_a,
            environment.DeviceEnvironment(
                environment.NetworkAddress("127.0.0.1", 8023), "dev2", "/key"
            ),
        )
        mock_run_command.return_value = _make_cmd_output("OK")
        await comp_a.run(recorder, flags, event.GLOBAL_RUN_ID)
        await comp_b.run(recorder, flags, event.GLOBAL_RUN_ID)
        await comp_other_target.run(recorder, flags, event.GLOBAL_RUN_ID)
        resolve_calls = [
            c for c in mock_run_command.call_args_list if "resolve" in c.args
        ]
        self.assertEqual(len(resolve_calls), 2)

        # 2. Coalesces concurrent waiters; aborting or canceling one keeps siblings alive.
        mock_run_command.reset_mock()
        coal_cache = execution.PackageResolutionCache()
        resolve_started, release_resolve = asyncio.Event(), asyncio.Event()
        flight_abort_ref: asyncio.Event | None = None
        resolve_count = 0

        async def coalesced_run(
            *cmd_args: str, **kw: Any
        ) -> command.CommandOutput:
            nonlocal resolve_count, flight_abort_ref
            if "resolve" in cmd_args:
                resolve_count += 1
                flight_abort: asyncio.Event = kw["abort_signal"]
                flight_abort_ref = flight_abort
                resolve_started.set()
                release_task = asyncio.create_task(release_resolve.wait())
                abort_task = asyncio.create_task(flight_abort.wait())
                _done, pending = await asyncio.wait(
                    (release_task, abort_task),
                    return_when=asyncio.FIRST_COMPLETED,
                )
                for p in pending:
                    p.cancel()
                if pending:
                    await asyncio.wait(pending)
                if flight_abort.is_set():
                    return _make_cmd_output(return_code=-15)
                return _make_cmd_output("Successfully resolved")
            return _make_cmd_output(f"PASSED:{cmd_args[0]}")

        mock_run_command.side_effect = coalesced_run
        w1, _ = make_cached(coal_cache, "bin/w1.sh")
        w2, _ = make_cached(coal_cache, "bin/w2.sh")
        w3, _ = make_cached(coal_cache, "bin/w3.sh")
        w_abort, _ = make_cached(coal_cache, "bin/w_abort.sh")
        w_abort_ev = asyncio.Event()
        all_waiting = asyncio.Event()
        orig_resolve = coal_cache.resolve
        entered = 0

        async def tracked_resolve(*a: Any, **kw: Any) -> Any:
            nonlocal entered
            entered += 1
            if entered == 4:
                all_waiting.set()
            return await orig_resolve(*a, **kw)

        with mock.patch.object(
            coal_cache, "resolve", autospec=True, side_effect=tracked_resolve
        ):
            t1 = asyncio.create_task(
                w1.run(recorder, flags, event.GLOBAL_RUN_ID)
            )
            t2 = asyncio.create_task(
                w2.run(recorder, flags, event.GLOBAL_RUN_ID)
            )
            t3 = asyncio.create_task(
                w3.run(recorder, flags, event.GLOBAL_RUN_ID)
            )
            t_abort = asyncio.create_task(
                w_abort.run(
                    recorder,
                    flags,
                    event.GLOBAL_RUN_ID,
                    abort_signal=w_abort_ev,
                )
            )
            await resolve_started.wait()
            await all_waiting.wait()

            w_abort_ev.set()
            with self.assertRaises(execution.TestAborted):
                await t_abort
            assert flight_abort_ref is not None
            self.assertFalse(flight_abort_ref.is_set())

            t1.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await t1
            self.assertFalse(flight_abort_ref.is_set())
            release_resolve.set()
            out2, out3 = await asyncio.gather(t2, t3)
        self.assertEqual(resolve_count, 1)
        self.assertIn("w2.sh", out2.stdout)
        self.assertIn("w3.sh", out3.stdout)

        # 3. Does not cache aborted resolution.
        mock_run_command.reset_mock()
        abort_cache = execution.PackageResolutionCache()
        abort_ev = asyncio.Event()
        attempts = 0

        async def abort_first(
            *cmd_args: str, **kw: Any
        ) -> command.CommandOutput:
            nonlocal attempts
            if "resolve" in cmd_args:
                attempts += 1
                if attempts == 1:
                    abort_ev.set()
                    await kw["abort_signal"].wait()
                    return _make_cmd_output(return_code=-15)
                return _make_cmd_output("Successfully resolved")
            return _make_cmd_output("PASSED")

        mock_run_command.side_effect = abort_first
        retry_exec, _ = _make_test_execution(
            self._make_device_test(),
            ("--no-use-package-hash",),
            package_resolution_cache=abort_cache,
        )
        with self.assertRaises(execution.TestAborted):
            await retry_exec.run(
                recorder, flags, event.GLOBAL_RUN_ID, abort_signal=abort_ev
            )
        out_retry = await retry_exec.run(recorder, flags, event.GLOBAL_RUN_ID)
        self.assertEqual(attempts, 2)
        self.assertEqual(out_retry.stdout, "PASSED")
        recorder.emit_end()

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_package_resolution_cache_retrieves_exception_on_cancel_or_abort(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Verify single-waiter abort/cancel retrieves flight.task exception without loop warnings."""
        recorder = event.EventRecorder()
        recorder.emit_init()
        cache = execution.PackageResolutionCache()
        test, flags = _make_test_execution(
            self._make_device_test(),
            ("--no-use-package-hash",),
            package_resolution_cache=cache,
        )

        # Case A: abort_signal completes first, then flight.task fails with RuntimeError during cleanup.
        abort_ev = asyncio.Event()
        in_resolve = asyncio.Event()

        async def fail_after_abort(
            *_a: str, **kw: Any
        ) -> command.CommandOutput:
            in_resolve.set()
            await kw["abort_signal"].wait()
            raise RuntimeError("resolve boom on abort")

        mock_run_command.side_effect = fail_after_abort
        run_task = asyncio.create_task(
            test.run(
                recorder, flags, event.GLOBAL_RUN_ID, abort_signal=abort_ev
            )
        )
        await in_resolve.wait()
        abort_ev.set()
        with self.assertRaises(execution.TestAborted):
            await run_task

        # Case B: caller task cancelled (with and without abort_signal) while flight.task fails with RuntimeError.
        for with_abort in (False, True):
            in_cancel_resolve = asyncio.Event()
            cancel_flight_abort: asyncio.Event | None = None

            async def fail_on_cancel(
                *_a: str, **kw: Any
            ) -> command.CommandOutput:
                nonlocal cancel_flight_abort
                cancel_flight_abort = kw["abort_signal"]
                in_cancel_resolve.set()
                await kw["abort_signal"].wait()
                raise RuntimeError("resolve boom on cancel")

            mock_run_command.side_effect = fail_on_cancel
            cancel_task = asyncio.create_task(
                test.run(
                    recorder,
                    flags,
                    event.GLOBAL_RUN_ID,
                    abort_signal=asyncio.Event() if with_abort else None,
                )
            )
            await in_cancel_resolve.wait()
            cancel_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await cancel_task
            assert cancel_flight_abort is not None
            self.assertTrue(cancel_flight_abort.is_set())

        # Case B2: sole waiter cancellation cancels flight.task even if it ignores abort_signal.
        ign_started = asyncio.Event()
        ign_flight_task: asyncio.Task[Any] | None = None

        async def ignore_abort(*_a: str, **_kw: Any) -> command.CommandOutput:
            nonlocal ign_flight_task
            ign_flight_task = asyncio.current_task()
            ign_started.set()
            await asyncio.Event().wait()
            raise AssertionError("unreachable")

        mock_run_command.side_effect = ignore_abort
        ign_task = asyncio.create_task(
            test.run(recorder, flags, event.GLOBAL_RUN_ID)
        )
        await ign_started.wait()
        ign_task.cancel()
        try:
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(ign_task, timeout=1.0)
            assert ign_flight_task is not None
            self.assertTrue(ign_flight_task.cancelled())
        finally:
            if ign_flight_task is not None and not ign_flight_task.done():
                ign_flight_task.cancel()
                try:
                    await ign_flight_task
                except asyncio.CancelledError:
                    pass

        # Case C: flight.task fails in the exact same loop tick that sole waiter is cancelled.
        same_tick_started = asyncio.Event()
        same_tick_fail = asyncio.Event()

        async def fail_same_tick(*_a: str, **_kw: Any) -> command.CommandOutput:
            same_tick_started.set()
            await same_tick_fail.wait()
            raise RuntimeError("resolve boom same tick")

        mock_run_command.side_effect = fail_same_tick
        same_tick_task = asyncio.create_task(
            test.run(recorder, flags, event.GLOBAL_RUN_ID)
        )
        await same_tick_started.wait()
        same_tick_fail.set()
        asyncio.get_running_loop().call_soon(same_tick_task.cancel)
        with self.assertRaises(asyncio.CancelledError):
            await same_tick_task

        # Case D: flight.task fails in the exact same loop tick that abort_signal is set.
        st_abort_started = asyncio.Event()
        st_abort_fail = asyncio.Event()
        st_abort_ev = asyncio.Event()

        async def fail_same_tick_abort(
            *_a: str, **_kw: Any
        ) -> command.CommandOutput:
            st_abort_started.set()
            await st_abort_fail.wait()
            raise RuntimeError("resolve boom same tick abort")

        mock_run_command.side_effect = fail_same_tick_abort
        st_abort_task = asyncio.create_task(
            test.run(
                recorder,
                flags,
                event.GLOBAL_RUN_ID,
                abort_signal=st_abort_ev,
            )
        )
        await st_abort_started.wait()
        st_abort_fail.set()
        st_abort_ev.set()
        with self.assertRaises(execution.TestAborted):
            await st_abort_task

        recorder.emit_end()
        gc.collect()
        self.assertSequenceEqual(self._loop_exceptions, ())


def _make_device_test(path: str | None = None) -> test_list_file.Test:
    """Create a component (device) test for profiler tests."""
    return test_list_file.Test(
        tests_json_file.TestEntry(
            tests_json_file.TestSection(
                "foo",
                "//foo",
                "fuchsia",
                package_url="fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                path=path,
            )
        ),
        test_list_file.TestListEntry(
            "foo",
            [],
            test_list_file.TestListExecutionEntry(
                "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                realm="foo_tests",
            ),
        ),
    )


class TestProfiler(unittest.IsolatedAsyncioTestCase):
    """Tests for `fx test --profiler` in TestExecution.run."""

    def setUp(self) -> None:
        super().setUp()
        patch = mock.patch.dict(os.environ, {}, clear=False)
        patch.start()
        os.environ.pop("FUCHSIA_NODENAME", None)
        self.addCleanup(patch.stop)
        self.exec_env = _make_exec_env("/fuchsia", "/out/fuchsia")
        self.recorder = event.EventRecorder()
        self.recorder.emit_init()

    def tearDown(self) -> None:
        self.recorder.emit_end()
        super().tearDown()

    def _mock_run_command(
        self,
        custom: Callable[[list[str]], command.CommandOutput] | None = None,
    ) -> list[list[str]]:
        """Mock run_command and record its calls, except package pre-resolution."""
        calls: list[list[str]] = []

        async def handler(
            *cmd_args: str, **_kwargs: Any
        ) -> command.CommandOutput:
            argv = list(cmd_args)
            if "resolve" in argv:
                return command.CommandOutput("", "", 0, 0.0, None)
            calls.append(argv)
            if custom is not None:
                return custom(argv)
            return command.CommandOutput("", "", 0, 0.0, None)

        patch = mock.patch("execution.run_command", side_effect=handler)
        patch.start()
        self.addCleanup(patch.stop)
        return calls

    @staticmethod
    def _ffx_args(call_args: list[str]) -> list[str]:
        return (
            call_args[call_args.index("ffx") + 1 :]
            if "ffx" in call_args
            else call_args
        )

    async def test_profiler_wraps_device_and_e2e_tests(self) -> None:
        """--profiler wraps device tests by URL and e2e tests with --system-wide."""
        with tempfile.TemporaryDirectory() as tmp:
            output_path = os.path.join(tmp, "my_profile.pftrace")
            config_path = os.path.join(tmp, "profiler.json")
            with open(config_path, "w") as f:
                json.dump(
                    {
                        "attach": ["--sample-period-us", "1000"],
                        "stop": [
                            "--output-format",
                            "perfetto",
                            "--output",
                            output_path,
                        ],
                    },
                    f,
                )
            calls = self._mock_run_command()
            flags = args.parse_args(
                [
                    "--profiler",
                    "--no-use-package-hash",
                    "--profiler-config",
                    config_path,
                ]
            )
            flags.validate()
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(self.recorder, flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(calls), 3)
            self.assertIn("test", self._ffx_args(calls[1]))
            self.assertEqual(
                [self._ffx_args(c) for c in (calls[0], calls[2])],
                [
                    [
                        "profiler",
                        "attach",
                        "--url",
                        "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                        "--background",
                        "--sample-period-us",
                        "1000",
                    ],
                    [
                        "profiler",
                        "stop",
                        "--output-format",
                        "perfetto",
                        "--output",
                        output_path,
                        "--print-stats",
                    ],
                ],
            )

            # test_pilot launches components without a merkle hash, so attach uses unhashed URL.
            calls.clear()
            pilot_flags = args.parse_args(["--profiler"])
            await execution.TestExecution(
                _make_device_test(path="host_x64/test_pilot"),
                self.exec_env,
                pilot_flags,
            ).run(self.recorder, pilot_flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(calls), 3)
            self.assertTrue(calls[1][0].endswith("test_pilot"))
            self.assertEqual(
                [self._ffx_args(c) for c in (calls[0], calls[2])],
                [
                    [
                        "profiler",
                        "attach",
                        "--url",
                        "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                        "--background",
                    ],
                    ["profiler", "stop", "--print-stats"],
                ],
            )

            calls.clear()
            e2e_flags = args.parse_args(["--profiler", "--e2e"])
            await execution.TestExecution(
                _make_host_test("ls", is_e2e=True), self.exec_env, e2e_flags
            ).run(self.recorder, e2e_flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(calls), 3)
            self.assertTrue(calls[1][0].endswith("ls"))
            self.assertEqual(
                [self._ffx_args(c) for c in (calls[0], calls[2])],
                [
                    ["profiler", "attach", "--system-wide", "--background"],
                    ["profiler", "stop", "--print-stats"],
                ],
            )

            # Explicit target flag in attach args suppresses default --url / --system-wide.
            calls.clear()
            target_flags = args.parse_args(
                ["--profiler", "--no-use-package-hash"]
            )
            target_flags.profiler_attach_args = ["--moniker=/core/foo"]
            await execution.TestExecution(
                _make_device_test(), self.exec_env, target_flags
            ).run(self.recorder, target_flags, event.GLOBAL_RUN_ID)
            self.assertEqual(len(calls), 3)
            self.assertIn("test", self._ffx_args(calls[1]))
            self.assertEqual(
                [self._ffx_args(c) for c in (calls[0], calls[2])],
                [
                    [
                        "profiler",
                        "attach",
                        "--background",
                        "--moniker=/core/foo",
                    ],
                    ["profiler", "stop", "--print-stats"],
                ],
            )

    async def test_profiler_aborts_on_abort_signal(self) -> None:
        """An aborted test run skips attach if pre-aborted or aborts the session mid-run."""
        # An e2e test has no package to pre-resolve, so the profiler session is
        # the first step to see the abort.
        e2e_flags = args.parse_args(["--profiler", "--e2e"])
        pre_aborted = asyncio.Event()
        pre_aborted.set()
        calls = self._mock_run_command()
        with self.assertRaisesRegex(
            execution.TestAborted, r"Aborted before starting profiler session"
        ):
            await execution.TestExecution(
                _make_host_test("ls", is_e2e=True), self.exec_env, e2e_flags
            ).run(
                self.recorder,
                e2e_flags,
                event.GLOBAL_RUN_ID,
                abort_signal=pre_aborted,
            )
        self.assertEqual(calls, [])

        flags = args.parse_args(["--profiler", "--no-use-package-hash"])
        attach_aborted = asyncio.Event()

        def abort_on_attach(argv: list[str]) -> command.CommandOutput:
            if "profiler" in argv and "attach" in argv:
                attach_aborted.set()
                return command.CommandOutput("", "", -15, 0.0, None)
            return command.CommandOutput("", "", 0, 0.0, None)

        calls = self._mock_run_command(abort_on_attach)
        with self.assertRaisesRegex(
            execution.TestAborted, r"Aborted while starting profiler session"
        ):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(
                self.recorder,
                flags,
                event.GLOBAL_RUN_ID,
                abort_signal=attach_aborted,
            )
        self.assertEqual(
            [self._ffx_args(c) for c in calls],
            [
                [
                    "profiler",
                    "attach",
                    "--url",
                    "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                    "--background",
                ],
                ["profiler", "stop", "--abort"],
            ],
        )

        mid_aborted = asyncio.Event()

        def abort_on_test(argv: list[str]) -> command.CommandOutput:
            if "test" in argv and "run" in argv:
                mid_aborted.set()
                return command.CommandOutput("", "", -15, 0.0, None)
            return command.CommandOutput("", "", 0, 0.0, None)

        calls = self._mock_run_command(abort_on_test)
        with self.assertRaises(execution.TestFailed):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(
                self.recorder,
                flags,
                event.GLOBAL_RUN_ID,
                abort_signal=mid_aborted,
            )
        self.assertEqual(
            [self._ffx_args(c) for c in calls if "profiler" in c],
            [
                [
                    "profiler",
                    "attach",
                    "--url",
                    "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                    "--background",
                ],
                ["profiler", "stop", "--abort"],
            ],
        )

    async def test_profiler_session_recovery_and_error_precedence(self) -> None:
        """TooManySessions aborts + retries once; test failure precedes stop failure."""
        attach_attempts = 0

        def handler(argv: list[str]) -> command.CommandOutput:
            nonlocal attach_attempts
            if "profiler" in argv and "attach" in argv:
                attach_attempts += 1
                if attach_attempts == 1:
                    return command.CommandOutput(
                        "", "TooManySessions", 1, 0.0, None
                    )
                return command.CommandOutput("", "", 0, 0.0, None)
            if "test" in argv and "run" in argv:
                return command.CommandOutput(
                    "", "assertion failed\n", 1, 0.0, None
                )
            if "profiler" in argv and "stop" in argv and "--abort" not in argv:
                return command.CommandOutput("", "stop failed", 1, 0.0, None)
            return command.CommandOutput("", "", 0, 0.0, None)

        calls = self._mock_run_command(handler)
        flags = args.parse_args(["--profiler", "--no-use-package-hash"])
        with (
            mock.patch.object(
                self.recorder, "emit_warning_message", autospec=True
            ) as emit_warning,
            self.assertRaises(execution.TestFailed) as ctx,
        ):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(self.recorder, flags, event.GLOBAL_RUN_ID)
        self.assertEqual(str(ctx.exception), "Test reported failure")
        self.assertIsNotNone(ctx.exception.command_output)
        assert ctx.exception.command_output is not None
        self.assertEqual(
            ctx.exception.command_output.stderr, "assertion failed\n"
        )
        # The stop failure is still reported when the test failure takes precedence.
        emit_warning.assert_any_call(
            "Failed to stop profiler session and write profile: stop failed"
        )
        self.assertEqual(
            [self._ffx_args(c) for c in calls if "profiler" in c],
            [
                [
                    "profiler",
                    "attach",
                    "--url",
                    "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                    "--background",
                ],
                ["profiler", "stop", "--abort"],
                [
                    "profiler",
                    "attach",
                    "--url",
                    "fuchsia-pkg://fuchsia.com/foo#meta/foo_test.cm",
                    "--background",
                ],
                ["profiler", "stop", "--print-stats"],
                ["profiler", "stop", "--abort"],
            ],
        )

        # Passing test + failing `ffx profiler stop` raises TestProfilerStopFailed with stop_error.
        self._mock_run_command(
            lambda argv: (
                command.CommandOutput("stop failed", "  \n", 1, 0.0, None)
                if "profiler" in argv
                and "stop" in argv
                and "--abort" not in argv
                else command.CommandOutput("", "", 0, 0.0, None)
            )
        )
        with self.assertRaisesRegex(
            execution.TestProfilerStopFailed, r"stop failed"
        ):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(self.recorder, flags, event.GLOBAL_RUN_ID)

        # Test timeout takes precedence over a subsequent `ffx profiler stop` failure.
        self._mock_run_command(
            lambda argv: (
                command.CommandOutput("", "stop failed", 1, 0.0, None)
                if "profiler" in argv
                and "stop" in argv
                and "--abort" not in argv
                else command.CommandOutput(
                    "", "timed out", 1, 305.0, None, was_timeout=True
                )
                if "test" in argv and "run" in argv
                else command.CommandOutput("", "", 0, 0.0, None)
            )
        )
        with self.assertRaises(execution.TestTimeout):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(self.recorder, flags, event.GLOBAL_RUN_ID)

        # Unrecoverable `ffx profiler attach` failure raises TestCouldNotRun without running test.
        calls = self._mock_run_command(
            lambda argv: (
                command.CommandOutput("attach failed", " \n", 1, 0.0, None)
                if "profiler" in argv and "attach" in argv
                else command.CommandOutput("", "", 0, 0.0, None)
            )
        )
        with self.assertRaisesRegex(
            execution.TestCouldNotRun, r"attach failed"
        ):
            await execution.TestExecution(
                _make_device_test(), self.exec_env, flags
            ).run(self.recorder, flags, event.GLOBAL_RUN_ID)
        self.assertFalse(any("test" in c and "run" in c for c in calls))


if __name__ == "__main__":
    unittest.main()
