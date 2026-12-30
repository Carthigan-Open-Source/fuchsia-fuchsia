# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import contextlib
import dataclasses
import gc
import gzip
import io
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import typing
import unittest
import unittest.mock as mock
import warnings
from collections.abc import Awaitable, Callable, Sequence
from typing import Any

import args
import async_utils.command as command
import config
import dataparse
import debugger
import environment
import event
import execution
import find_affected
import gce
import log
import main
import package_repository
import package_server
import package_server.lib as package_server_lib
import selection
import selection_types
import termout
import test_list_file
import tests_json_file
from parameterized import parameterized


class _FakeStdout(io.StringIO):
    """StringIO with fileno() returning -1 so termout.is_valid() sees a non-TTY."""

    def fileno(self) -> int:
        return -1


def _write_text(path: str, text: str) -> None:
    if parent := os.path.dirname(path):
        os.makedirs(parent, exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def _write_bytes(path: str, data: bytes) -> None:
    if parent := os.path.dirname(path):
        os.makedirs(parent, exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def _write_json(path: str, payload: Any) -> None:
    _write_text(path, json.dumps(payload))


def _read_text(path: str) -> str:
    with open(path, encoding="utf-8") as f:
        return f.read()


def _read_json(path: str) -> Any:
    return json.loads(_read_text(path))


def _extract_registered_targets_path(cmd_args: Sequence[Any]) -> str | None:
    for i in range(len(cmd_args) - 1):
        if cmd_args[i] == "-c":
            arg = str(cmd_args[i + 1])
            if arg.startswith("target.registered_targets="):
                return arg.split("=", 1)[1]
    return None


def _make_cmd_output(
    return_code: int = 0,
    stdout: str = "",
    stderr: str = "",
    runtime: float = 0.1,
    was_timeout: bool = False,
) -> command.CommandOutput:
    return command.CommandOutput(
        stdout=stdout,
        stderr=stderr,
        return_code=return_code,
        runtime=runtime,
        wrapper_return_code=None,
        was_timeout=was_timeout,
    )


def _make_test(
    name: str = "host_x64/bar_test",
    *,
    label: str = "//src/sys:bar_test(//build/toolchain/host:x64)",
    os_name: str = "linux",
    path: str | None = "host_x64/bar_test",
    package_url: str | None = None,
    package_manifests: list[str] | None = None,
    runtime_deps: str | None = None,
    list_cases_argument: str | None = None,
    is_e2e: bool = False,
    is_hermetic: bool = False,
    is_boot: bool = False,
) -> test_list_file.Test:
    envs = (
        [
            tests_json_file.EnvironmentEntry(
                dimensions=tests_json_file.DimensionsEntry(device_type="AEMU")
            )
        ]
        if is_e2e
        else []
    )
    tags = (
        [test_list_file.TestListTagKV("hermetic", "true")]
        if is_hermetic
        else []
    )
    test_path = None if package_url and os_name == "fuchsia" else path
    return test_list_file.Test(
        build=tests_json_file.TestEntry(
            test=tests_json_file.TestSection(
                name=name,
                label=label,
                os=os_name,
                path=test_path,
                package_url=package_url,
                package_manifests=package_manifests,
                runtime_deps=runtime_deps,
                list_cases_argument=list_cases_argument,
            ),
            environments=envs,
            is_boot_test=is_boot,
        ),
        _maybe_info=test_list_file.TestListEntry(name=name, tags=tags),
    )


def _make_device_test(
    url: str = "fuchsia-pkg://fuchsia.com/foo-test#meta/foo_test.cm",
    label: str = "//src/sys:foo_test(//build/toolchain/fuchsia:x64)",
) -> test_list_file.Test:
    return _make_test(name=url, label=label, os_name="fuchsia", package_url=url)


def _make_selections(
    selected: Sequence[test_list_file.Test] = (),
    *,
    group_matches: Sequence[
        tuple[selection_types.MatchGroup, Sequence[str]]
    ] = (),
    fuzzy_distance_threshold: int = 0,
) -> selection_types.TestSelections:
    selected_list = list(selected)
    return selection_types.TestSelections(
        selected=selected_list,
        selected_but_not_run=[],
        best_score={t.name(): 0 for t in selected_list},
        group_matches=[(group, list(names)) for group, names in group_matches],
        fuzzy_distance_threshold=fuzzy_distance_threshold,
    )


def _make_bazel_test_json(
    name: str,
    label: str,
    *,
    os_name: str = "linux",
    path: str | None = None,
    package_url: str | None = None,
    package_manifests: list[str] | None = None,
    expects_ssh: bool = False,
    device_type: str | None = None,
) -> dict[str, Any]:
    test_dict: dict[str, Any] = {
        "name": name,
        "label": label,
        "os": os_name,
    }
    if path is not None:
        test_dict["path"] = path
    if package_url is not None:
        test_dict["package_url"] = package_url
    if package_manifests is not None:
        test_dict["package_manifests"] = package_manifests
    envs: list[dict[str, Any]] = (
        [{"dimensions": {"device_type": device_type}}] if device_type else []
    )
    return {"environments": envs, "expects_ssh": expects_ssh, "test": test_dict}


async def _collect_events(
    recorder: event.EventRecorder,
) -> Sequence[event.Event]:
    return tuple([e async for e in recorder.iter()])


async def _collect_messages(
    recorder: event.EventRecorder, level: event.MessageLevel | None = None
) -> Sequence[str]:
    return tuple(
        e.payload.user_message.value
        for e in await _collect_events(recorder)
        if e.payload is not None
        and e.payload.user_message is not None
        and (level is None or e.payload.user_message.level == level)
    )


async def _collect_errors(recorder: event.EventRecorder) -> Sequence[str]:
    return tuple(
        e.error for e in await _collect_events(recorder) if e.error is not None
    )


async def _collect_selections(
    recorder: event.EventRecorder,
) -> Sequence[event.TestSelectionPayload]:
    return tuple(
        e.payload.test_selections
        for e in await _collect_events(recorder)
        if e.payload is not None and e.payload.test_selections is not None
    )


async def _collect_suite_ended(
    recorder: event.EventRecorder,
) -> Sequence[event.TestSuiteEndedPayload]:
    return tuple(
        e.payload.test_suite_ended
        for e in await _collect_events(recorder)
        if e.payload is not None and e.payload.test_suite_ended is not None
    )


async def _collect_enumerations(
    recorder: event.EventRecorder,
) -> Sequence[event.EnumerateTestCasesPayload]:
    return tuple(
        e.payload.enumerate_test_cases
        for e in await _collect_events(recorder)
        if e.payload is not None and e.payload.enumerate_test_cases is not None
    )


async def _write_gz_events(
    log_path: str,
    recorder: event.EventRecorder,
    prefix_events: Sequence[event.Event] = (),
) -> None:
    with gzip.open(log_path, "wt", encoding="utf-8") as out_file:
        for e in (*prefix_events, *(await _collect_events(recorder))):
            out_file.write(json.dumps(event.serialize_event(e)) + "\n")


async def _write_suite_log(
    log_path: str,
    suites: Sequence[tuple[str, event.TestSuiteStatus, str]],
    *,
    print_verbatim: bool = True,
) -> None:
    rec = event.EventRecorder()
    rec.emit_init()
    for name, status, stdout_text in suites:
        sid = rec.emit_test_suite_started(name, hermetic=True)
        pid = rec.emit_program_start("test", [], parent=sid)
        rec.emit_program_output(
            pid,
            stdout_text,
            event.ProgramOutputStream.STDOUT,
            print_verbatim=print_verbatim,
        )
        rec.emit_program_termination(pid, 0)
        rec.emit_test_suite_ended(sid, status, None)
    rec.emit_end()
    await _write_gz_events(log_path, rec)


def _suite_event(
    eid: int,
    start: str | None = None,
    end: event.TestSuiteStatus | None = None,
) -> event.Event:
    u = event.EventPayloadUnion
    payload = (
        u(
            test_suite_started=event.TestSuiteStartedPayload(
                name=start, hermetic=True
            )
        )
        if start is not None
        else u(
            test_suite_ended=event.TestSuiteEndedPayload(
                status=end or event.TestSuiteStatus.FAILED
            )
        )
    )
    return event.Event(
        id=event.Id(eid), timestamp=0.1, ending=end is not None, payload=payload
    )


_UPDATES_ALL = "//build/images/updates"
_UPDATES_LISTS = "//build/images/updates:package_lists"
_UPDATES_META = (
    "//build/images/updates:discoverable_manifests_from_metadata.list"
)
_UPDATES_PREP = "//build/images/updates:prepare_publish"
_UPDATES_BLOB = "//build/images/updates:delivery_blob_config"
_FOO_PKG_URL = "fuchsia-pkg://fuchsia.com/foo-test#meta/foo_test.cm"
_FOO_PKG_TGT = "//src/sys:foo_test_package"
_HOST_TC = "--toolchain=//build/toolchain/host:x64"
_E2E_TGT = "//src/tests/end_to_end:example_e2e_test"
_NO_E2E_DEV = ("--no-e2e", "--device")
_DEF_FOO = ("--default", _FOO_PKG_TGT)
_UPDATES_NO = (_UPDATES_ALL, _UPDATES_PREP, _UPDATES_BLOB)


@dataclasses.dataclass(frozen=True)
class _BuildCase:
    flags: Sequence[str]
    expected: Sequence[str]
    forbidden: Sequence[str] = ()
    clear_merkle: bool = False
    blob_config: bool = False
    expected_bin: str | None = None


_BUILD_TARGET_MATRIX_CASES = (
    (
        "e2e_builds_updates",
        _BuildCase(
            ("--only-e2e",),
            (_HOST_TC, _E2E_TGT, "--default", _UPDATES_ALL),
            expected_bin="example_e2e_test",
        ),
    ),
    (
        "missing_merkle_builds_package_lists",
        _BuildCase(
            _NO_E2E_DEV,
            (
                *_DEF_FOO,
                "--default",
                _UPDATES_LISTS,
                _UPDATES_META,
                _UPDATES_PREP,
            ),
            clear_merkle=True,
        ),
    ),
    (
        "present_merkle_and_blob_config_skips_updates",
        _BuildCase(
            _NO_E2E_DEV,
            _DEF_FOO,
            (_UPDATES_LISTS, _UPDATES_BLOB),
            blob_config=True,
        ),
    ),
    (
        "missing_blob_config_builds_delivery_blob_config",
        _BuildCase(
            _NO_E2E_DEV,
            (*_DEF_FOO, "--default", _UPDATES_BLOB),
            (_UPDATES_LISTS, _UPDATES_PREP),
        ),
    ),
    (
        "device_no_build_updates",
        _BuildCase((*_NO_E2E_DEV, "--no-build-updates"), _DEF_FOO, _UPDATES_NO),
    ),
    (
        "e2e_no_build_updates",
        _BuildCase(
            ("--only-e2e", "--no-build-updates"),
            (_HOST_TC, _E2E_TGT),
            _UPDATES_NO,
        ),
    ),
)


@dataclasses.dataclass(frozen=True)
class _PkgServerCase:
    flags: Sequence[str] = ()
    expected_rc: int = 0
    expect_serve: bool = True
    fail_gen: bool = False
    dereg_mode: str | None = None
    warning: str | None = None


@dataclasses.dataclass(frozen=True)
class _EmuStopCase:
    fallback: bool
    run_behavior: command.CommandOutput | Exception | None = None
    cleanup_err: Exception | None = None
    raises: bool = False
    warning: bool = False


_EMPTY_TESTS: Sequence[test_list_file.Test] = ()
_EMPTY_NAMES: Sequence[str] = ()
_EMPTY_GROUPS: Sequence[tuple[selection_types.MatchGroup, Sequence[str]]] = ()
_PARTIAL_GROUPS: Sequence[tuple[selection_types.MatchGroup, Sequence[str]]] = (
    (selection_types.MatchGroup(names={"my_test"}), ("my_test",)),
    (selection_types.MatchGroup(names={"missing_test"}), _EMPTY_NAMES),
)
_NO_SUGG = ("--simple", "--no-show-suggestions")
_MY_TEST = (_make_test(name="my_test"),)
_VALIDATE_SELECTIONS_CASES = (
    (
        "boot_test_rejected",
        ("--simple",),
        (_make_test(name="my_boot_test", is_boot=True),),
        _EMPTY_GROUPS,
        "Boot tests are not supported by `fx test`.",
    ),
    (
        "missing_group_raises_even_if_suggestions_none",
        ("--simple", "--suggestion-count=5", "non_existent_test"),
        _EMPTY_TESTS,
        (
            (
                selection_types.MatchGroup(names={"non_existent_test"}),
                _EMPTY_NAMES,
            ),
        ),
        "No tests found for the following selections",
    ),
    (
        "partial_match_allowed",
        (*_NO_SUGG, "my_test", "missing_test"),
        _MY_TEST,
        _PARTIAL_GROUPS,
        None,
    ),
    (
        "partial_match_disallowed",
        (*_NO_SUGG, "--no-allow-empty-selection", "my_test", "missing_test"),
        _MY_TEST,
        _PARTIAL_GROUPS,
        "missing_test",
    ),
    (
        "no_matches",
        (*_NO_SUGG, "some_test"),
        _EMPTY_TESTS,
        _EMPTY_GROUPS,
        "No tests found matching criteria.",
    ),
)


@dataclasses.dataclass(frozen=True)
class _HintCase:
    flags: Sequence[str]
    gemini: bool = False
    test: str = _FOO_PKG_URL
    prefix: str | None = None
    md: bool = False


_ZXDB_HINT = "To debug with zxdb: fx test --break-on-failure"
_AGENT_HINT = "To debug with fx debug cli: fx test --agent-debugging-mode"
_DEV_FILTER = ("--device", "--test-filter", "arg with spaces")
_DEBUGGING_HINT_CASES = (
    ("human_device", _HintCase(_DEV_FILTER, prefix=_ZXDB_HINT)),
    ("gemini_agent", _HintCase(_DEV_FILTER, True, prefix=_AGENT_HINT, md=True)),
    (
        "gemini_no_agent_out",
        _HintCase(
            ("--no-agent-output", *_DEV_FILTER), True, prefix=_AGENT_HINT
        ),
    ),
    (
        "explicit_agent_out",
        _HintCase(
            ("--agent-output", *_DEV_FILTER), prefix=_AGENT_HINT, md=True
        ),
    ),
    (
        "host_no_flag",
        _HintCase(("--exact", "host_x64/bar_test"), True, "host_x64/bar_test"),
    ),
    (
        "profiler_no_hint",
        _HintCase(("--profiler", "--offset", "0", "--limit", "1")),
    ),
    ("break_already_set", _HintCase(("--device", "--break-on-failure"))),
)


class TestMainIntegration(unittest.IsolatedAsyncioTestCase):
    """Integration tests for the main entrypoint with mocked dependencies."""

    DEVICE_TESTS_IN_INPUT = 1
    HOST_TESTS_IN_INPUT = 4
    E2E_TESTS_IN_INPUT = 1
    TOTAL_TESTS_IN_INPUT = DEVICE_TESTS_IN_INPUT + HOST_TESTS_IN_INPUT
    TOTAL_NON_E2E_TESTS_IN_INPUT = TOTAL_TESTS_IN_INPUT - E2E_TESTS_IN_INPUT

    def setUp(self) -> None:
        self._warnings_cm = warnings.catch_warnings(record=True)
        self._caught_warnings = self._warnings_cm.__enter__()
        warnings.simplefilter("always", ResourceWarning)
        self._unraisable_events: list[sys.UnraisableHookArgs] = []
        self._orig_unraisablehook = sys.unraisablehook
        sys.unraisablehook = self._unraisable_events.append
        self._loop_exceptions: list[dict[str, Any]] = []
        self.addCleanup(self._verify_no_leaks)

        real_fuchsia_dir = os.getenv("FUCHSIA_DIR") or os.path.abspath(
            os.path.join(os.path.dirname(__file__), "../../../..")
        )
        self.tmp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp_dir.cleanup)
        self.fuchsia_dir = tempfile.TemporaryDirectory(dir=self.tmp_dir.name)
        self.addCleanup(self.fuchsia_dir.cleanup)

        for patcher in (
            mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_DIR": self.fuchsia_dir.name,
                    "TMPDIR": self.tmp_dir.name,
                },
                clear=True,
            ),
            mock.patch.object(tempfile, "tempdir", self.tmp_dir.name),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

        cur_path = os.path.dirname(__file__)
        while not os.path.isdir(cur_path):
            cur_path = os.path.split(cur_path)[0]

        os.makedirs(os.path.join(self.fuchsia_dir.name, "bin"))
        dldist_path = os.path.join(self.fuchsia_dir.name, "bin", "dldist")
        local_dldist = os.path.join(cur_path, "bin", "dldist")
        if os.path.exists(local_dldist):
            shutil.copy(local_dldist, dldist_path)
        else:
            assert real_fuchsia_dir is not None
            build_dir = os.path.join(
                real_fuchsia_dir,
                _read_text(
                    os.path.join(real_fuchsia_dir, ".fx-build-dir")
                ).strip(),
            )
            assert os.path.isdir(build_dir)
            shutil.copy(
                os.path.join(build_dir, "host-tools", "dldist"), dldist_path
            )

        self.test_data_path = os.path.join(cur_path, "test_data/build_output")
        self.test_list_input = os.path.join(
            self.test_data_path, "test-list.json"
        )
        _write_text(
            os.path.join(self.fuchsia_dir.name, ".fx-build-dir"), "out/default"
        )

        self.out_dir = os.path.join(self.fuchsia_dir.name, "out/default")
        os.makedirs(os.path.join(self.out_dir, "host-tools"))
        os.symlink(
            dldist_path, os.path.join(self.out_dir, "host-tools", "dldist")
        )
        for name in (
            "tests.json",
            "test-list.json",
            "package-repositories.json",
            "package-targets.json",
            "all_package_manifests.list",
            "bazel_test_packages.list",
        ):
            shutil.copy(
                os.path.join(self.test_data_path, name),
                os.path.join(self.out_dir, name),
            )
        self.package_target_file_path = os.path.join(
            self.out_dir, "package-targets.json"
        )

        ctf_dir = os.path.join(self.fuchsia_dir.name, "sdk", "ctf")
        os.makedirs(ctf_dir)
        shutil.copy(
            os.path.join(self.test_data_path, "disabled_tests.json"),
            os.path.join(ctf_dir, "disabled_tests.json"),
        )
        _write_json(
            os.path.join(self.out_dir, "package_manifests_from_metadata.list"),
            {
                "content": {
                    "manifests": [
                        f"obj/{n}/package_manifest.json"
                        for n in ("foo", "bar", "baz")
                    ]
                }
            },
        )

        self._get_device_env_patch: mock._patch[Any] | None = None
        self._get_device_env_mock = self._mock_get_device_environment(
            environment.DeviceEnvironment(
                environment.NetworkAddress("localhost", 8080), "foo", "/foo.key"
            )
        )
        self._has_active_device_patch = self._mock_has_active_device(True)
        self._wait_for_repo_reg_patch = self._start_patch(
            main.AsyncMain,
            "_wait_for_repository_registration",
            mock.AsyncMock(return_value=True),
        )
        self._generate_test_list_patch = self._mock_generate_test_list()
        super().setUp()

    async def asyncSetUp(self) -> None:
        asyncio.get_running_loop().set_exception_handler(
            lambda _loop, ctx: self._loop_exceptions.append(ctx)
        )

    def _verify_no_leaks(self) -> None:
        gc.collect()
        self._warnings_cm.__exit__(None, None, None)
        sys.unraisablehook = self._orig_unraisablehook
        res_warnings = tuple(
            w
            for w in self._caught_warnings
            if issubclass(w.category, ResourceWarning)
        )
        self.assertSequenceEqual(res_warnings, ())
        self.assertSequenceEqual(self._unraisable_events, ())
        self.assertSequenceEqual(self._loop_exceptions, ())

    def _start_patch(
        self, target: Any, attr: str, new: Any
    ) -> mock._patch[Any]:
        p = mock.patch.object(target, attr, new)
        p.start()
        self.addCleanup(p.stop)
        return p

    async def _run_main(
        self,
        *cli_args: str,
        recorder: event.EventRecorder | None = None,
        config_file: config.ConfigFile | None = None,
        replay_mode: bool = False,
        explicit_cli_args: Sequence[str] | None = None,
    ) -> int:
        return await main.async_main_wrapper(
            args.parse_args(list(cli_args)),
            recorder=recorder,
            config_file=config_file,
            replay_mode=replay_mode,
            cli_args=explicit_cli_args,
        )

    async def _run_simple(
        self,
        *extra_args: str,
        no_build: bool = False,
        recorder: event.EventRecorder | None = None,
        config_file: config.ConfigFile | None = None,
        replay_mode: bool = False,
        explicit_cli_args: Sequence[str] | None = None,
    ) -> int:
        prefix = ("--simple", "--no-build") if no_build else ("--simple",)
        return await self._run_main(
            *prefix,
            *extra_args,
            recorder=recorder,
            config_file=config_file,
            replay_mode=replay_mode,
            explicit_cli_args=explicit_cli_args,
        )

    def _make_app(
        self,
        cli_args: Sequence[str] = ("--simple",),
        *,
        recorder: event.EventRecorder | None = None,
        exec_env: environment.ExecutionEnvironment | None = None,
        init_exec_env: bool = True,
        validate_flags: bool = True,
        end_event: asyncio.Event | None = None,
        term_event: asyncio.Event | None = None,
    ) -> main.AsyncMain:
        parsed_flags = args.parse_args(list(cli_args))
        if validate_flags:
            parsed_flags.validate()
        app = main.AsyncMain(
            parsed_flags,
            [],
            recorder or event.EventRecorder(),
            end_event or asyncio.Event(),
            term_event or asyncio.Event(),
            cli_args=cli_args,
        )
        if exec_env is not None:
            app._exec_env = exec_env
        elif init_exec_env:
            app._exec_env = (
                environment.ExecutionEnvironment.initialize_from_args(
                    parsed_flags, create_log_file=False
                )
            )
        return app

    def _make_mock_exec_env(
        self, *, fx_prefix: Sequence[str] = (), out_dir: str | None = None
    ) -> mock.MagicMock:
        exec_env: mock.MagicMock = mock.create_autospec(
            environment.ExecutionEnvironment, instance=True
        )
        exec_env.out_dir = out_dir or self.out_dir

        def _fx_cmd_line(*a: str) -> list[str]:
            return [*fx_prefix, *a]

        exec_env.fx_cmd_line.side_effect = _fx_cmd_line
        return exec_env

    def _fx(self, *rest: str) -> tuple[str, ...]:
        return ("fx", "--dir", self.out_dir, *rest)

    def _serve_cmd(self) -> tuple[str, ...]:
        return self._fx(
            "serve",
            "-l",
            "0",
            "--name",
            package_server.ephemeral_repository_name("fxtest", self.out_dir),
        )

    def _mock_emu_tempdir(
        self, path: str, cleanup_err: Exception | None = None
    ) -> mock.MagicMock:
        td = mock.MagicMock()
        td.name = path
        if cleanup_err is not None:
            td.cleanup.side_effect = cleanup_err
        return td

    async def _assert_global_end_emitted(
        self, recorder: event.EventRecorder
    ) -> None:
        self.assertTrue(
            any(
                e.id == event.GLOBAL_RUN_ID and e.ending
                for e in await _collect_events(recorder)
            )
        )

    async def _assert_single_span_ended(
        self,
        recorder: event.EventRecorder,
        payload_attr: str,
        *,
        expect_error: bool = False,
        error_substring: str | None = None,
    ) -> None:
        events = await _collect_events(recorder)
        ids = [
            e.id
            for e in events
            if e.payload is not None
            and getattr(e.payload, payload_attr) is not None
            and e.id is not None
        ]
        self.assertEqual(len(ids), 1)
        ends = [e for e in events if e.id == ids[0] and e.ending]
        self.assertEqual(len(ends), 1)
        if expect_error or error_substring is not None:
            self.assertIsNotNone(ends[0].error)
        if error_substring is not None:
            self.assertIn(error_substring, ends[0].error or "")

    async def _assert_message(
        self,
        recorder: event.EventRecorder,
        needle: str,
        *,
        level: event.MessageLevel | None = None,
        present: bool = True,
    ) -> None:
        msgs = await _collect_messages(recorder, level)
        found = any(needle in m for m in msgs)
        self.assertEqual(
            found, present, f"{needle!r} expected={present} in {msgs!r}"
        )

    async def _assert_error(
        self, recorder: event.EventRecorder, needle: str
    ) -> None:
        errs = await _collect_errors(recorder)
        self.assertTrue(
            any(needle in e for e in errs), f"{needle!r} not in {errs!r}"
        )

    def _edit_out_json(
        self, rel_path: str, mutator: Callable[[Any], Any]
    ) -> None:
        full_path = os.path.join(self.out_dir, rel_path)
        data = _read_json(full_path)
        mutator(data)
        _write_json(full_path, data)

    def _patch_test_exec(
        self,
        run_mock: Any = None,
        cmd_line: Sequence[str] = ("cmd",),
    ) -> contextlib.ExitStack:
        stack = contextlib.ExitStack()
        stack.enter_context(
            mock.patch.object(
                execution.TestExecution,
                "run",
                run_mock
                if run_mock is not None
                else mock.AsyncMock(return_value=_make_cmd_output(0)),
            )
        )
        stack.enter_context(
            mock.patch.object(
                execution.TestExecution,
                "command_line",
                autospec=True,
                return_value=list(cmd_line),
            )
        )
        return stack

    def _setup_device_defaults(
        self,
        *,
        package_server_connected: bool = True,
        base_packages: Sequence[str] = (),
    ) -> None:
        self._start_patch(
            main,
            "has_package_server_connected_to_device",
            mock.AsyncMock(return_value=package_server_connected),
        )
        self._mock_has_tests_in_base(list(base_packages))

    def _create_bazel_package(self, rel_dir: str) -> None:
        _write_text(
            os.path.join(self.fuchsia_dir.name, rel_dir, "BUILD.bazel"), ""
        )

    def _append_test_list_entry(self, url: str, label: str) -> None:
        test_list = _read_json(self.test_list_input)
        test_list["data"].append(
            {
                "name": url,
                "labels": [label],
                "tags": [],
                "execution": {
                    "type": "fuchsia_component",
                    "component_url": url,
                    "max_severity_logs": "WARN",
                },
            }
        )
        self.test_list_input = os.path.join(self.out_dir, "test-list.json")
        _write_json(self.test_list_input, test_list)

    def _mock_run_commands_in_parallel(
        self, stdout: str, return_code: int = 0
    ) -> mock.MagicMock:
        m = mock.AsyncMock(
            return_value=[_make_cmd_output(return_code, stdout=stdout)]
        )
        self._start_patch(main, "run_commands_in_parallel", m)
        return m

    def _mock_run_command(
        self,
        return_code: int,
        async_handler: Callable[..., Awaitable[Any]] | None = None,
        stdout: str = "",
        was_timeout: bool = False,
    ) -> mock.MagicMock:
        async def handler(*cmd_args: Any, **kwargs: Any) -> Any:
            if async_handler is not None:
                res = await async_handler(*cmd_args, **kwargs)
                if res is not None:
                    return res
            if return_code == 0 and "registry" in cmd_args:
                reg_path = (
                    _extract_registered_targets_path(cmd_args)
                    or "/tmp/mock-targets.json"
                )
                if "set" in cmd_args:
                    return _make_cmd_output(
                        0,
                        stdout=json.dumps(
                            {
                                "path": reg_path,
                                "targets": [
                                    {
                                        "nodename": "foo",
                                        "id": None,
                                        "address": "127.0.0.1:8080",
                                    }
                                ],
                            }
                        )
                        + "\n",
                    )
                if "watch" in cmd_args:
                    watching = (
                        json.dumps(
                            {"watching": {"path": reg_path, "queries": ["foo"]}}
                        )
                        + "\n"
                    )
                    if (on_event := kwargs.get("on_event")) is not None:
                        on_event(command.StdoutEvent(watching.encode()))
                    if (abort_sig := kwargs.get("abort_signal")) is not None:
                        await abort_sig.wait()
                    return _make_cmd_output(0, stdout=watching)
            return _make_cmd_output(
                return_code, stdout=stdout, was_timeout=was_timeout
            )

        m = mock.AsyncMock(side_effect=handler)
        self._start_patch(execution, "run_command", m)
        return m

    def _mock_generate_test_list(self) -> mock._patch[Any]:
        async def generate(
            *_a: Any, **_kw: Any
        ) -> dict[str, test_list_file.TestListEntry]:
            return test_list_file.TestListFile.entries_from_file(
                self.test_list_input
            )

        p = mock.patch.object(
            main.AsyncMain,
            "_generate_test_list",
            autospec=True,
            side_effect=generate,
        )
        self._generate_test_list_mock: mock.MagicMock = p.start()
        self.addCleanup(p.stop)
        return p

    def _mock_has_active_device(self, value: bool) -> mock._patch[Any]:
        return self._start_patch(
            main.AsyncMain,
            "_has_active_device",
            mock.AsyncMock(return_value=value),
        )

    def _mock_has_package_server_connected_to_device(
        self, value: bool
    ) -> mock._patch[Any]:
        return self._start_patch(
            main,
            "has_package_server_connected_to_device",
            mock.AsyncMock(return_value=value),
        )

    def _mock_wait_for_repository_registration(
        self, value: bool
    ) -> mock._patch[Any]:
        return self._start_patch(
            main.AsyncMain,
            "_wait_for_repository_registration",
            mock.AsyncMock(return_value=value),
        )

    def _mock_has_tests_in_base(self, test_packages: list[str]) -> None:
        _write_json(
            os.path.join(self.out_dir, "base_packages.list"),
            {"content": {"names": test_packages}},
        )

    def _mock_get_device_environment(
        self, env: environment.DeviceEnvironment
    ) -> mock.MagicMock:
        if self._get_device_env_patch is not None:
            self._get_device_env_patch.stop()
        p = mock.patch.object(
            execution,
            "get_device_environment_from_exec_env",
            autospec=True,
            return_value=env,
        )
        m: mock.MagicMock = p.start()
        self._get_device_env_patch = p
        self.addCleanup(p.stop)
        return m

    def _mock_select_tests(
        self,
        tests: Sequence[test_list_file.Test],
        *,
        mock_test_list: bool = False,
        skip_validation: bool = False,
    ) -> None:
        self._start_patch(
            selection,
            "select_tests",
            mock.AsyncMock(
                return_value=_make_selections(tests, fuzzy_distance_threshold=3)
            ),
        )
        if mock_test_list:
            self._start_patch(
                main.AsyncMain,
                "_generate_test_list",
                mock.AsyncMock(
                    return_value={
                        t.name(): test_list_file.TestListEntry(
                            name=t.name(), tags=[]
                        )
                        for t in tests
                    }
                ),
            )
        if skip_validation:
            self._start_patch(
                main.AsyncMain,
                "_validate_test_selections",
                mock.AsyncMock(return_value=None),
            )

    def _install_bazel_dispatcher(
        self,
        client_output: command.CommandOutput,
        *,
        on_publish: Callable[[list[str]], None] | None = None,
        mock_non_dldist: bool = False,
    ) -> tuple[
        list[tuple[Any, ...]],
        list[tuple[str, ...]],
        list[tuple[str, ...]],
        list[str],
    ]:
        orig_run = execution.run_command
        client_calls: list[tuple[Any, ...]] = []
        bazel_builds: list[tuple[str, ...]] = []
        gn_builds: list[tuple[str, ...]] = []
        published_manifests: list[str] = []

        async def run_command(*cmd_args: Any, **kwargs: Any) -> Any:
            argv = [str(a) for a in cmd_args]
            if argv[0].endswith("build/api/client"):
                client_calls.append(cmd_args)
                return client_output
            if not mock_non_dldist or any(
                a == "dldist" or a.endswith("/dldist") for a in argv
            ):
                return await orig_run(*cmd_args, **kwargs)
            if "build" in argv and "--fuchsia_platform" in argv:
                bazel_builds.append(tuple(argv))
                for a in argv:
                    if a.startswith("--export-test-package="):
                        _write_json(
                            os.path.join(
                                self.out_dir,
                                a.removeprefix("--export-test-package="),
                            ),
                            {},
                        )
            elif "build" in argv:
                gn_builds.append(tuple(argv))
            elif "publish" in argv and "--package-list" in argv:
                published_manifests.extend(
                    _read_json(argv[argv.index("--package-list") + 1])[
                        "content"
                    ]["manifests"]
                )
                if on_publish is not None:
                    on_publish(published_manifests)
            return _make_cmd_output()

        self._start_patch(execution, "run_command", run_command)
        return client_calls, bazel_builds, gn_builds, published_manifests

    def _make_call_args_prefix_set(
        self, call_list: mock._CallList
    ) -> set[tuple[str, ...]]:
        ret: set[tuple[str, ...]] = set()
        for call_args, _ in call_list:
            cur: list[str] = []
            for a in call_args:
                cur.append(a)
                ret.add(tuple(cur))
        return ret

    def _assert_ffx_test_has_args(
        self, call_list: mock._CallList, desired_args: list[str]
    ) -> None:
        for call in call_list:
            call_args = list(call.args)
            try:
                ffx_pos = call_args.index("ffx")
            except ValueError:
                continue
            if call_args[ffx_pos : ffx_pos + 3] != ["ffx", "test", "run"]:
                continue
            tail = call_args[ffx_pos + 3 :]
            if any(
                desired_args == tail[i : i + len(desired_args)]
                for i in range(len(tail))
            ):
                return
            self.fail(f"{desired_args} not found in {call_list}")
        self.fail(f"No 'ffx test run' call found in {call_list}")

    def assertIsSubset(self, subset: set[Any], full: set[Any]) -> None:
        self.assertEqual(
            full.intersection(subset),
            subset,
            f"Full set was\n {self.prettyFormatPrefixes(full)}",
        )

    def prettyFormatPrefixes(self, vals: set[tuple[str, ...]]) -> str:
        return "\n ".join(" ".join(x) for x in sorted(vals))

    def _read_artifact_path_from_log(self, flags: args.Flags) -> str | None:
        env = environment.ExecutionEnvironment.initialize_from_args(
            flags, create_log_file=False
        )
        artifact_path: str | None = None
        for entry in log.LogSource.from_env(env).read_log():
            if (
                entry.log_event is not None
                and entry.log_event.payload is not None
                and (path := entry.log_event.payload.artifact_directory_path)
                is not None
            ):
                artifact_path = path
            self.assertIsNone(entry.error)
            self.assertIsNone(entry.warning)
        return artifact_path

    # --- Family 2: _add_affected_tests ---

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_add_affected_tests(
        self, mock_run_command: mock.AsyncMock
    ) -> None:
        """Tests _add_affected_tests runs add-test / add-host-test and returns labels."""
        mock_run_command.return_value = _make_cmd_output(0)
        app = self._make_app(init_exec_env=False)
        targets = [
            find_affected.AffectedTarget(
                "//src/sys:foo_test", ["core.x64"], "fx add-test", is_host=False
            ),
            find_affected.AffectedTarget(
                "//src/sys:baz_test", ["core.x64"], "fx add-test", is_host=False
            ),
            find_affected.AffectedTarget(
                "//src/sys:bar_test",
                ["core.x64"],
                "fx add-host-test",
                is_host=True,
            ),
        ]
        exec_env = self._make_mock_exec_env(fx_prefix=("/path/to/fx",))
        labels = await app._add_affected_tests(
            targets, exec_env, event.EventRecorder()
        )
        assert labels is not None
        self.assertSequenceEqual(
            labels,
            ("//src/sys:foo_test", "//src/sys:baz_test", "//src/sys:bar_test"),
        )
        self.assertEqual(mock_run_command.call_count, 2)
        c0, c1 = (
            mock_run_command.call_args_list[0][0],
            mock_run_command.call_args_list[1][0],
        )
        self.assertIn("add-test", c0)
        self.assertIn("//src/sys:foo_test", c0)
        self.assertIn("//src/sys:baz_test", c0)
        self.assertIn("add-host-test", c1)
        self.assertIn("//src/sys:bar_test", c1)

    @parameterized.expand(
        [("returns_none", None), ("nonzero_exit", _make_cmd_output(1))]
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_add_affected_tests_failure(
        self,
        _name: str,
        cmd_result: command.CommandOutput | None,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        """Tests _add_affected_tests returns None and warns on command failure."""
        mock_run_command.return_value = cmd_result
        app = self._make_app(init_exec_env=False)
        targets = [
            find_affected.AffectedTarget(
                "//src/sys:foo_test", ["core.x64"], "fx add-test"
            )
        ]
        recorder = event.EventRecorder()
        self.assertIsNone(
            await app._add_affected_tests(
                targets,
                self._make_mock_exec_env(fx_prefix=("/path/to/fx",)),
                recorder,
            )
        )
        recorder.emit_end()
        self.assertEqual(
            len(await _collect_messages(recorder, event.MessageLevel.WARNING)),
            1,
        )

    # --- Family 3: On-Demand Bazel Tests ---

    async def test_on_demand_bazel_test(self) -> None:
        """Tests discovering, filtering, and exact-matching an on-demand Bazel test."""
        self._create_bazel_package("src/new")
        lbl = "//src/new:new_test"
        new_t = _make_bazel_test_json(lbl, f"@@{lbl}", path="gen/new_test")
        calls, _, _, _ = self._install_bazel_dispatcher(
            _make_cmd_output(stdout=json.dumps([new_t]))
        )
        rec = event.EventRecorder()
        rc = await self._run_simple("--dry", lbl, "foo_test", recorder=rec)
        self.assertEqual((rc, len(calls), calls[0][-1]), (0, 1, lbl))
        self.assertIn(lbl, (await _collect_selections(rec))[0].selected)
        loaded = [
            e.payload.test_file_loaded.file_path
            for e in await _collect_events(rec)
            if e.payload and e.payload.test_file_loaded
        ]
        self.assertEqual(len(loaded), 1)
        self.assertIn(
            "Found 1 test in Bazel",
            await _collect_messages(rec, event.MessageLevel.INFO),
        )
        self.assertEqual(await self._run_simple("--dry", "--host", lbl), 0)
        self.assertIn("--test-os=host", calls[-1])

        extra = _make_bazel_test_json(
            f"{lbl}_extra", f"@@{lbl}_extra", path="gen/new_test_extra"
        )
        self._edit_out_json("tests.json", lambda d: d.append(extra))
        rec2 = event.EventRecorder()
        self.assertEqual(await self._run_simple("--dry", lbl, recorder=rec2), 0)
        self.assertSequenceEqual(
            tuple((await _collect_selections(rec2))[0].selected), (lbl,)
        )

    async def test_on_demand_bazel_test_replaces_gn_twin(self) -> None:
        """Tests `@//` replaces a GN twin in tests.json and publishing."""
        self._create_bazel_package("src/sys")
        gn_manifest = "obj/src/sys/foo_test/package_manifest.json"
        bazel_manifest = "bazel_test_packages/manifests/bazel-out/cfg/bin/src/sys/package_manifest.json"

        def add_gn_manifest(entries: list[dict[str, Any]]) -> None:
            for entry in entries:
                if entry["test"]["name"] == _FOO_PKG_URL:
                    entry["test"]["package_manifests"] = [gn_manifest]

        self._edit_out_json("tests.json", add_gn_manifest)
        self._edit_out_json(
            "all_package_manifests.list",
            lambda d: d["content"]["manifests"].append(f"./{gn_manifest}"),
        )
        _write_json(os.path.join(self.out_dir, gn_manifest), {})

        bazel_twin = _make_bazel_test_json(
            _FOO_PKG_URL,
            "@@//src/sys:foo_test",
            os_name="fuchsia",
            package_url=_FOO_PKG_URL,
            package_manifests=[bazel_manifest],
            expects_ssh=True,
        )
        _, _, _, published = self._install_bazel_dispatcher(
            _make_cmd_output(stdout=json.dumps([bazel_twin])),
            mock_non_dldist=True,
        )
        self._setup_device_defaults()
        self.assertEqual(await self._run_simple("@//src/sys:foo_test"), 0)
        self.assertIn(bazel_manifest, published)
        self.assertNotIn(f"./{gn_manifest}", published)
        self.assertNotIn(gn_manifest, published)

    async def test_on_demand_bazel_test_exact_and_component_filter(
        self,
    ) -> None:
        """Tests `--exact` and `--and --component` on on-demand device tests."""
        self._create_bazel_package("src/new")
        base, lbl = (
            "fuchsia-pkg://fuchsia.com/new-pkg#meta",
            "//src/new:new_test",
        )
        entries = [
            _make_bazel_test_json(
                f"{base}/{c}.cm",
                f"@@{lbl}",
                os_name="fuchsia",
                package_url=f"{base}/{c}.cm",
                expects_ssh=True,
            )
            for c in ("comp_a", "comp_b")
        ]
        self._install_bazel_dispatcher(
            _make_cmd_output(stdout=json.dumps(entries))
        )
        for cli, expected in (
            (
                ("--dry", "--exact", lbl),
                (f"{base}/comp_a.cm", f"{base}/comp_b.cm"),
            ),
            (
                ("--dry", lbl, "--and", "--component", "comp_b"),
                (f"{base}/comp_b.cm",),
            ),
        ):
            rec = event.EventRecorder()
            self.assertEqual(await self._run_simple(*cli, recorder=rec), 0)
            self.assertSequenceEqual(
                sorted((await _collect_selections(rec))[0].selected), expected
            )

    async def test_builds_and_exports_on_demand_bazel_device_test(self) -> None:
        """Tests building, exporting, and publishing an unexported fx_test()."""
        _write_json(
            os.path.join(self.out_dir, "delivery_blob_config.json"), {"type": 1}
        )
        self._create_bazel_package("src/new")
        url = "fuchsia-pkg://fuchsia.com/new-device-pkg#meta/new_device_test.cm"
        manifest = "bazel_test_packages/manifests/bazel-out/cfg/bin/src/new/package_manifest.json"
        lbl = "//src/new:new_device_test"
        new_dev = _make_bazel_test_json(
            url,
            f"@@{lbl}",
            os_name="fuchsia",
            package_url=url,
            package_manifests=[manifest],
            expects_ssh=True,
        )
        self._append_test_list_entry(url, f"@@{lbl}")

        def update_targets(published: list[str]) -> None:
            if manifest in published:
                targets = _read_json(self.package_target_file_path)
                targets["signed"]["targets"]["new-device-pkg/0"] = {
                    "custom": {"merkle": "aa" * 32}
                }
                _write_json(self.package_target_file_path, targets)

        _, build_calls, gn_builds, published = self._install_bazel_dispatcher(
            _make_cmd_output(stdout=json.dumps([new_dev])),
            on_publish=update_targets,
            mock_non_dldist=True,
        )
        self._setup_device_defaults()
        self.assertEqual(await self._run_simple(lbl), 0)
        self.assertEqual((gn_builds, len(build_calls)), ([], 1))
        self.assertIn(f"@@{lbl}", build_calls[0])
        self.assertIn(f"--export-test-package={manifest}", build_calls[0])
        self.assertIn(manifest, published)

        os.remove(os.path.join(self.out_dir, manifest))
        rec = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(lbl, no_build=True, recorder=rec), 1
        )
        await self._assert_error(rec, "--no-build")
        rc = await self._run_simple(
            "--limit", "1", "foo_test", lbl, no_build=True
        )
        self.assertEqual(rc, 0)

    async def test_on_demand_bazel_test_lookup_failure(self) -> None:
        """Tests a failed Bazel lookup reports the error once (not also as warning)."""
        self._create_bazel_package("src/new")
        self._install_bazel_dispatcher(
            _make_cmd_output(return_code=1, stderr="Bazel error")
        )
        rec = event.EventRecorder()
        rc = await self._run_simple(
            "--dry", "--no-show-suggestions", "//src/new:new_test", recorder=rec
        )
        self.assertEqual(rc, 1)
        self.assertSequenceEqual(
            await _collect_errors(rec), ("Failed to load tests: Bazel error",)
        )
        await self._assert_message(
            rec, "Bazel error", level=event.MessageLevel.WARNING, present=False
        )

    @staticmethod
    def _bazel_device_test(label: str, url: str) -> dict[str, Any]:
        """Return the tests.json entry that Bazel prints for a device test."""
        return {
            "environments": [],
            "expects_ssh": True,
            "test": {
                "name": url,
                "label": label,
                "os": "fuchsia",
                "package_url": url,
            },
        }

    def _exported_bazel_host_test(self) -> dict[str, Any]:
        """Return the entry of a Bazel host test that's in tests.json."""
        with open(os.path.join(self.test_data_path, "tests.json")) as f:
            entries: list[dict[str, Any]] = json.load(f)
            return next(
                e
                for e in entries
                if e["test"]["name"] == "host_cc_tests.static_test"
            )

    def _mock_bazel_tests_json(
        self,
        find_tests: Callable[[str], list[dict[str, Any]]],
    ) -> list[tuple[str, ...]]:
        """Fake the `build/api/client bazel_tests_json` lookups."""
        original_run_command = execution.run_command
        lookups: list[tuple[str, ...]] = []

        async def run_command(*cmd_args: Any, **kwargs: Any) -> Any:
            if not cmd_args[0].endswith("build/api/client"):
                return await original_run_command(*cmd_args, **kwargs)
            lookups.append(cmd_args)
            return mock.MagicMock(
                return_code=0,
                stdout=json.dumps(find_tests(cmd_args[-1])),
                stderr="",
            )

        patch = mock.patch.object(execution, "run_command", run_command)
        patch.start()
        self.addCleanup(patch.stop)
        return lookups

    @staticmethod
    async def _dry_run(cli_args: list[str]) -> tuple[int, event.EventRecorder]:
        """Run `fx test --dry` and return its exit code and events."""
        recorder = event.EventRecorder()
        ret = await main.async_main_wrapper(
            args.parse_args(["--simple", "--dry", *cli_args]),
            recorder=recorder,
        )
        return ret, recorder

    @staticmethod
    async def _selected_tests(recorder: event.EventRecorder) -> list[str]:
        """Return the names of the tests that a run selected."""
        [selections] = [
            e.payload.test_selections
            async for e in recorder.iter()
            if e.payload is not None and e.payload.test_selections is not None
        ]
        return sorted(selections.selected)

    @staticmethod
    async def _messages(
        recorder: event.EventRecorder, level: event.MessageLevel
    ) -> list[str]:
        """Return the messages that a run printed at the given level."""
        return [
            e.payload.user_message.value
            async for e in recorder.iter()
            if e.payload is not None
            and e.payload.user_message is not None
            and e.payload.user_message.level == level
        ]

    @staticmethod
    async def _errors(recorder: event.EventRecorder) -> list[str]:
        """Return the errors that a run ended with."""
        return [e.error async for e in recorder.iter() if e.error is not None]

    async def test_on_demand_bazel_test_pattern(self) -> None:
        """Tests that a pattern selects every test Bazel matches."""
        new_test = self._bazel_device_test(
            "@@//src/new:new_device_test",
            "fuchsia-pkg://fuchsia.com/new-test#meta/new_test.cm",
        )
        exported_test = self._exported_bazel_host_test()
        self._mock_bazel_tests_json(lambda _: [new_test, exported_test])

        ret, recorder = await self._dry_run(["//...", "foo_test"])

        self.assertEqual(ret, 0)
        self.assertEqual(
            await self._selected_tests(recorder),
            [
                "fuchsia-pkg://fuchsia.com/foo-test#meta/foo_test.cm",
                "fuchsia-pkg://fuchsia.com/new-test#meta/new_test.cm",
                "host_cc_tests.static_test",
            ],
        )
        self.assertIn(
            "Found 1 test in Bazel",
            await self._messages(recorder, event.MessageLevel.INFO),
        )
        self.assertIn(
            "Bazel target patterns only select Bazel tests, not GN tests in the same directories: //...",
            await self._messages(recorder, event.MessageLevel.WARNING),
        )

    async def test_on_demand_bazel_test_pattern_host(self) -> None:
        """Tests that --host passes --test-os=host to bazel_tests_json."""
        exported_test = self._exported_bazel_host_test()
        lookups = self._mock_bazel_tests_json(lambda _: [exported_test])

        ret, recorder = await self._dry_run(
            ["--host", "--no-allow-empty-selection", "//build/..."]
        )

        self.assertEqual(ret, 0)
        self.assertEqual(
            await self._selected_tests(recorder), ["host_cc_tests.static_test"]
        )
        [lookup] = lookups
        self.assertIn("--test-os=host", lookup)
        self.assertEqual(lookup[-1], "//build/...")

    async def test_on_demand_bazel_test_pattern_keeps_dangling_flags(
        self,
    ) -> None:
        """Tests that pattern tests don't get spliced into a dangling flag."""
        new_test = self._bazel_device_test(
            "@@//src/new:new_device_test",
            "fuchsia-pkg://fuchsia.com/new-test#meta/new_test.cm",
        )
        self._mock_bazel_tests_json(lambda _: [new_test])

        ret, recorder = await self._dry_run(["//src/new/...", "-p"])

        self.assertEqual(ret, 1)
        errors = await self._errors(recorder)
        self.assertTrue(
            any("Missing value for flag --package" in e for e in errors), errors
        )

    async def test_on_demand_bazel_test_pattern_with_and_and_empty(
        self,
    ) -> None:
        """Tests `--and` and `--[no-]allow-empty-selection` with patterns."""
        new_tests = [
            self._bazel_device_test(
                "@@//src/new:new_test",
                f"fuchsia-pkg://fuchsia.com/new-pkg#meta/{component}.cm",
            )
            for component in ("comp_a", "comp_b")
        ]
        self._mock_bazel_tests_json(
            lambda pattern: [] if pattern == "//src/empty/..." else new_tests
        )

        ret, recorder = await self._dry_run(
            ["//src/new/...", "--and", "-c", "comp_b"]
        )
        self.assertEqual(ret, 0)
        self.assertEqual(
            await self._selected_tests(recorder),
            ["fuchsia-pkg://fuchsia.com/new-pkg#meta/comp_b.cm"],
        )

        patterns = ["//src/empty/...", "//src/new/..."]
        ret, _ = await self._dry_run(patterns)
        self.assertEqual(ret, 0)

        ret, recorder = await self._dry_run(
            ["--no-allow-empty-selection", *patterns]
        )
        self.assertEqual(ret, 1)
        errors = await self._errors(recorder)
        self.assertTrue(any("//src/empty/..." in e for e in errors), errors)

    async def test_on_demand_bazel_test_label_and_overlapping_pattern(
        self,
    ) -> None:
        """Tests a label and a pattern that both find the same new test."""
        os.makedirs(os.path.join(self.fuchsia_dir.name, "src/new"))
        with open(
            os.path.join(self.fuchsia_dir.name, "src/new/BUILD.bazel"), "w"
        ) as f:
            f.write("")
        url = "fuchsia-pkg://fuchsia.com/new-pkg#meta/new_test.cm"
        new_test = self._bazel_device_test("@@//src/new:new_test", url)
        self._mock_bazel_tests_json(lambda _: [new_test])

        ret, recorder = await self._dry_run(
            [
                "--no-allow-empty-selection",
                "//src/new:new_test",
                "@//src/new/...",
            ]
        )

        self.assertEqual(ret, 0)
        self.assertEqual(await self._selected_tests(recorder), [url])
        self.assertIn(
            "Found 1 test in Bazel",
            await self._messages(recorder, event.MessageLevel.INFO),
        )

    async def test_on_demand_bazel_test_patterns_with_same_test_name(
        self,
    ) -> None:
        """Tests that two lookups can't find different tests with one name."""
        url = "fuchsia-pkg://fuchsia.com/dup-pkg#meta/dup_test.cm"
        self._mock_bazel_tests_json(
            lambda pattern: [
                self._bazel_device_test(
                    f"@@{pattern.removesuffix('/...')}:dup_test", url
                )
            ]
        )

        ret, recorder = await self._dry_run(["//src/a/...", "//src/b/..."])

        self.assertEqual(ret, 1)
        errors = await self._errors(recorder)
        self.assertTrue(
            any(
                "'//src/a:dup_test' and '//src/b:dup_test' both produce a test "
                f"named '{url}'" in e
                for e in errors
            ),
            errors,
        )

    async def test_on_demand_bazel_test_pattern_same_name_as_exported_test(
        self,
    ) -> None:
        """Tests that a new test can't replace a Bazel test in tests.json."""
        exported_test = self._exported_bazel_host_test()
        other_test = {
            **exported_test,
            "test": {
                **exported_test["test"],
                "label": "@@//src/other:static_test",
            },
        }
        self._mock_bazel_tests_json(lambda _: [other_test])

        ret, recorder = await self._dry_run(["//src/other/..."])

        self.assertEqual(ret, 1)
        errors = await self._errors(recorder)
        self.assertTrue(
            any("both produce a test named" in e for e in errors), errors
        )

    async def test_on_demand_bazel_test_pattern_normalizes_labels(
        self,
    ) -> None:
        """Tests that `@//` and `@@//` labels of the same test match."""
        exported_test = self._exported_bazel_host_test()
        label = exported_test["test"]["label"]
        self._mock_bazel_tests_json(
            lambda _: [
                {
                    **exported_test,
                    "test": {
                        **exported_test["test"],
                        "label": label.removeprefix("@"),
                    },
                }
            ]
        )

        ret, recorder = await self._dry_run(["//build/bazel/rules/..."])

        self.assertEqual(ret, 0)
        self.assertEqual(
            await self._selected_tests(recorder), ["host_cc_tests.static_test"]
        )
        self.assertFalse(
            any(
                m.startswith("Found ")
                for m in await self._messages(recorder, event.MessageLevel.INFO)
            )
        )

    async def test_on_demand_bazel_test_pattern_skips_gn_twin(self) -> None:
        """Tests that a pattern doesn't select the GN twin of a Bazel test."""
        bazel_twin: dict[str, Any] = {
            "environments": [],
            "test": {
                "name": "host_sys_tests.bar_test",
                "label": "@@//src/sys:bar_test",
                "path": "bazel_execroot/_main/bazel-out/k8-opt/bin/src/sys/bar_test",
                "os": "linux",
            },
        }
        self._mock_bazel_tests_json(lambda _: [bazel_twin])

        ret, recorder = await self._dry_run(["//src/sys/..."])

        self.assertEqual(ret, 0)
        self.assertEqual(
            await self._selected_tests(recorder), ["host_sys_tests.bar_test"]
        )

    async def test_on_demand_bazel_test_pattern_rejects_only_e2e(self) -> None:
        """Tests that patterns, which never match e2e tests, fail clearly."""
        ret, recorder = await self._dry_run(["--only-e2e", "//src/..."])

        self.assertEqual(ret, 1)
        errors = await self._errors(recorder)
        self.assertTrue(
            any("can't be combined with --only-e2e" in e for e in errors),
            errors,
        )

    # --- Family 4: Dry Run, Selection Flags & Signal Cancellation ---

    @parameterized.expand(
        [
            ("default_dry", (), TOTAL_TESTS_IN_INPUT),
            ("fuzzy_dry", ("--fuzzy=1", "foo_test"), 1),
            ("host", ("--host",), HOST_TESTS_IN_INPUT - E2E_TESTS_IN_INPUT),
            ("device", ("--device",), DEVICE_TESTS_IN_INPUT),
            ("only_e2e", ("--only-e2e",), E2E_TESTS_IN_INPUT),
            # TODO(https://fxbug.dev/338667899): Enable when we determine how to handle opt-in e2e.
            # ("non_e2e", (), TOTAL_NON_E2E_TESTS_IN_INPUT),
            ("e2e", ("--e2e",), TOTAL_TESTS_IN_INPUT),
        ]
    )
    async def test_selection_flags(
        self, _name: str, extra_flags: Sequence[str], expected_count: int
    ) -> None:
        """Test dry-run, fuzzy, --device, --host, and --e2e select expected counts."""
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple("--dry", *extra_flags, recorder=recorder), 0
        )
        selections = await _collect_selections(recorder)
        self.assertEqual(len(selections), 1)
        self.assertEqual(len(selections[0].selected), expected_count)

    async def test_cancel_before_tests_run(self) -> None:
        """Test SIGINT before tests start running immediately stops execution."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        ready = asyncio.Event()

        async def build_handler(_: Any) -> bool:
            ready.set()
            await asyncio.Event().wait()
            return False

        with mock.patch.object(
            main.AsyncMain,
            "_do_build",
            mock.AsyncMock(side_effect=build_handler),
        ):
            recorder = event.EventRecorder()
            task = asyncio.create_task(self._run_simple(recorder=recorder))
            await ready.wait()
            os.kill(os.getpid(), signal.SIGINT)
            self.assertEqual(await task, 1)
        self.assertIsSubset(
            {"Terminated due to interrupt"},
            set(await _collect_errors(recorder)),
        )

    @parameterized.expand(
        (("single_sigint_wraps_up", False), ("double_sigint_cancels", True))
    )
    async def test_sigint_while_tests_running(
        self, _name: str, send_second_sigint: bool
    ) -> None:
        """Test single SIGINT lets tests wrap up and double SIGINT cancels hung tasks."""
        ready = asyncio.Event()
        abort_sig: asyncio.Event | None = None

        async def command_handler(*cmd_args: Any, **kwargs: Any) -> None:
            nonlocal abort_sig
            if "ffx" in cmd_args:
                return
            evt = kwargs.get("abort_signal")
            assert isinstance(evt, asyncio.Event)
            abort_sig = evt
            ready.set()
            await (asyncio.Event().wait() if send_second_sigint else evt.wait())

        self._mock_run_command(15, async_handler=command_handler)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        task = asyncio.create_task(
            self._run_simple(no_build=True, recorder=recorder)
        )
        await ready.wait()
        assert abort_sig is not None
        os.kill(os.getpid(), signal.SIGINT)
        if send_second_sigint:
            await asyncio.wait_for(abort_sig.wait(), timeout=2.0)
            os.kill(os.getpid(), signal.SIGINT)
        self.assertEqual(await asyncio.wait_for(task, timeout=2.0), 1)
        if not send_second_sigint:
            self.assertIsSubset(
                {"Failed to run all tests"},
                set(await _collect_errors(recorder)),
            )
            self.assertSetEqual(
                {
                    (e.status, e.message)
                    for e in await _collect_suite_ended(recorder)
                },
                {
                    (
                        event.TestSuiteStatus.ABORTED,
                        "Test suite aborted due to user interrupt.",
                    ),
                    (
                        event.TestSuiteStatus.SKIPPED,
                        "Skipping optional end to end test. Pass --e2e to execute this test.",
                    ),
                },
            )

    @mock.patch.object(termout, "is_valid", autospec=True, return_value=False)
    async def test_termination_signal_does_not_block_on_arbitrary_sleep(
        self, _mock_termout: mock.Mock
    ) -> None:
        """Test an exit request racing right before test execution terminates promptly."""
        end_event, term_event = asyncio.Event(), asyncio.Event()
        recorder = event.EventRecorder()
        app = self._make_app(
            ("--no-build", "--simple", "--host"),
            recorder=recorder,
            init_exec_env=False,
            validate_flags=False,
            end_event=end_event,
            term_event=term_event,
        )

        async def set_interrupt_before_run() -> dict[
            str, test_list_file.TestListEntry
        ]:
            entries = test_list_file.TestListFile.entries_from_file(
                self.test_list_input
            )
            end_event.set()
            return entries

        with (
            mock.patch.object(
                app,
                "_generate_test_list",
                mock.AsyncMock(side_effect=set_interrupt_before_run),
            ),
            mock.patch.object(app, "_teardown_resources", autospec=True),
        ):
            self.assertEqual(
                await asyncio.wait_for(app._main_impl(), timeout=2.0), 1
            )
        self.assertFalse(term_event.is_set())
        self.assertIn(
            "Execution terminated by user", await _collect_errors(recorder)
        )

    # --- Family 5: Package Server Lifecycle ---

    _ALLOW_TMP_SRV = "--allow-temporary-package-server"
    _NO_ALLOW_TMP_SRV = "--no-allow-temporary-package-server"

    @parameterized.expand(
        [
            ("default_temp_server", _PkgServerCase()),
            (
                "no_temp_server_fails",
                _PkgServerCase((_NO_ALLOW_TMP_SRV,), 1, False),
            ),
            ("allow_temp_server", _PkgServerCase((_ALLOW_TMP_SRV,))),
            ("list_command", _PkgServerCase(("--list", "--no-build"))),
            (
                "generation_error",
                _PkgServerCase(("--no-build",), 1, fail_gen=True),
            ),
            (
                "deregister_raises",
                _PkgServerCase(
                    (_ALLOW_TMP_SRV, "--no-build"), dereg_mode="raise"
                ),
            ),
            (
                "deregister_rc1",
                _PkgServerCase(
                    (_ALLOW_TMP_SRV, "--no-build"),
                    dereg_mode="rc1",
                    warning="Failed to deregister temporary package repository",
                ),
            ),
        ]
    )
    async def test_temporary_package_server_lifecycle(
        self, _name: str, case: _PkgServerCase
    ) -> None:
        """Test temp package server start/stop, FAIL error summary, and deregister/generation errors."""
        serve_abort: asyncio.Event | None = None

        async def command_handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput | None:
            nonlocal serve_abort
            if "serve" in cmd_args:
                sig = kwargs.get("abort_signal")
                assert isinstance(sig, asyncio.Event)
                serve_abort = sig
                return _make_cmd_output(0)
            if "deregister" in cmd_args:
                if case.dereg_mode == "raise" and serve_abort is not None:
                    raise RuntimeError("Deregistration failed")
                if case.dereg_mode == "rc1":
                    return _make_cmd_output(1)
            return None

        command_mock = self._mock_run_command(0, async_handler=command_handler)
        if "--list" in case.flags:
            self._mock_run_commands_in_parallel("foo::test")
        self._setup_device_defaults(package_server_connected=False)

        summary_path = os.path.join(self.tmp_dir.name, f"{_name}_summary.json")
        recorder = event.EventRecorder()
        ctx: contextlib.AbstractContextManager[Any] = (
            mock.patch.object(
                main.AsyncMain,
                "_generate_test_list",
                mock.AsyncMock(side_effect=ValueError("Generation failed")),
            )
            if case.fail_gen
            else contextlib.nullcontext()
        )
        with ctx:
            ret = await self._run_simple(
                "--summary-json", summary_path, *case.flags, recorder=recorder
            )

        self.assertEqual(ret, case.expected_rc)
        call_prefixes = self._make_call_args_prefix_set(
            command_mock.call_args_list
        )
        if case.expect_serve:
            expected_cmds = {self._serve_cmd()}
            if (
                not case.fail_gen
                and case.dereg_mode is None
                and "--list" not in case.flags
            ):
                repo = package_server.ephemeral_repository_name(
                    "fxtest", self.out_dir
                )
                expected_cmds.add(
                    self._fx(
                        "ffx", "target", "repository", "deregister", "-r", repo
                    )
                )
            self.assertIsSubset(expected_cmds, call_prefixes)
            assert serve_abort is not None
            self.assertTrue(serve_abort.is_set())
            if case.warning is not None:
                await self._assert_message(recorder, case.warning)
        else:
            self.assertNotIn(self._fx("serve"), call_prefixes)
            doc = _read_json(summary_path)
            self.assertEqual(doc["outcome"], "ERROR")
            self.assertIn("package server", doc["error"])
            await self._assert_global_end_emitted(recorder)

    async def test_needs_package_server_false_skips_package_server(
        self,
    ) -> None:
        """E2E test with needs_package_server=False skips temporary package server."""
        self._edit_out_json(
            "tests.json",
            lambda rows: [
                r.__setitem__("needs_package_server", False)
                for r in rows
                if "example_e2e_test" in r["test"]["name"]
            ],
        )
        command_mock = self._mock_run_command(0)
        self._setup_device_defaults(package_server_connected=False)
        self.assertEqual(
            await self._run_simple(
                "--no-allow-temporary-package-server", "--only-e2e"
            ),
            0,
        )
        self.assertNotIn(
            self._fx("serve"),
            self._make_call_args_prefix_set(command_mock.call_args_list),
        )

    # --- Family 6: Device Discovery, Merkle Validation & Emulator Auto-Start ---

    async def test_missing_device_spawns_emulator_and_sets_nodename(
        self,
    ) -> None:
        """Test missing device starts/stops a headless emulator and sets FUCHSIA_NODENAME."""
        emu_started, emu_stopped = False, False
        nodename_during_stop: str | None = None

        async def handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            nonlocal emu_started, emu_stopped, nodename_during_stop
            if {"target", "default", "get"}.issubset(cmd_args):
                return _make_cmd_output(1)
            if "target" in cmd_args and "list" in cmd_args:
                return _make_cmd_output(
                    stdout=(
                        '[{"nodename":"fuchsia-temp-emulator","rcs_state":"Y",'
                        '"addresses":[{"ip":"127.0.0.1","ssh_port":12345}]}]'
                        if emu_started
                        else "[]"
                    )
                )
            if "emu" in cmd_args and "start" in cmd_args:
                self.assertTrue(
                    any("emu.instance_dir=" in str(a) for a in cmd_args)
                )
                emu_started = True
            elif "emu" in cmd_args and "stop" in cmd_args:
                nodename_during_stop = os.environ.get("FUCHSIA_NODENAME")
                self.assertTrue(
                    any("emu.instance_dir=" in str(a) for a in cmd_args)
                )
                emu_stopped = True
            elif "target" in cmd_args and "wait" in cmd_args:
                self.assertIn("--target", cmd_args)
                self.assertIn("fuchsia-temp-emulator", cmd_args)
            return _make_cmd_output()

        self._mock_has_active_device(False)
        self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults()
        mock_tempdir = self._mock_emu_tempdir(
            os.path.join(self.tmp_dir.name, "fuchsia-temp-emulator")
        )
        with mock.patch.object(
            main, "tempfile", wraps=tempfile
        ) as mock_tempfile:
            mock_tempfile.TemporaryDirectory.return_value = mock_tempdir
            self.assertEqual(await self._run_simple(no_build=True), 0)
        self.assertTrue(emu_started)
        self.assertTrue(emu_stopped)
        self.assertEqual(nodename_during_stop, "127.0.0.1:12345")

    @parameterized.expand(
        [
            ("missing_merkle_fails_fast", (), 1, False, True),
            (
                "no_use_package_hash_skips",
                ("--no-use-package-hash",),
                0,
                True,
                False,
            ),
            ("host_only_bypasses", ("--host",), 0, False, False),
        ]
    )
    async def test_merkle_hash_validation(
        self,
        _name: str,
        extra_flags: Sequence[str],
        expected_rc: int,
        expect_emu: bool,
        expect_warning: bool,
    ) -> None:
        """Test package Merkle hash validation gating before emulator startup."""
        _write_json(self.package_target_file_path, {"signed": {"targets": {}}})
        emu_started, emu_stopped = False, False

        async def handler(*cmd_args: Any, **_kwargs: Any) -> None:
            nonlocal emu_started, emu_stopped
            if "emu" in cmd_args and "start" in cmd_args:
                emu_started = True
            if "emu" in cmd_args and "stop" in cmd_args:
                emu_stopped = True

        self._mock_has_active_device(False)
        mock_json = (
            '[{"nodename":"fuchsia-emulator",'
            '"addresses":[{"ip":"127.0.0.1","ssh_port":12345}]}]'
        )
        self._mock_run_command(0, async_handler=handler, stdout=mock_json)
        self._setup_device_defaults()

        mock_tempdir = self._mock_emu_tempdir(
            os.path.join(self.tmp_dir.name, "fuchsia-emulator")
        )
        recorder = event.EventRecorder()
        with mock.patch.object(
            main, "tempfile", wraps=tempfile
        ) as mock_tempfile:
            mock_tempfile.TemporaryDirectory.return_value = mock_tempdir
            ret = await self._run_simple(
                *extra_flags, no_build=True, recorder=recorder
            )
        self.assertEqual(ret, expected_rc)
        self.assertEqual(emu_started, expect_emu)
        self.assertEqual(emu_stopped, expect_emu)
        if expect_warning:
            await self._assert_message(recorder, "Could not find a Merkle hash")

    async def test_no_emulator_started_when_device_or_flag_present(
        self,
    ) -> None:
        """Test scenarios where no emulator starts and single active device binding."""
        no_emu = ("--no-allow-temporary-emulator",)
        active_dev = "fuchsia-active-device"
        cases: Sequence[
            tuple[str, Sequence[str], bool, str | None, str | None, str | None]
        ] = (
            ("no_allow_temp_emu", no_emu, False, None, None, None),
            ("env_nodename", (), True, "test-device", None, "test-device"),
            ("default_device", (), True, None, "test-device", None),
            ("single_active_binds", (), True, None, None, active_dev),
        )
        for name, extra_flags, active, env_node, default_tgt, exp_node in cases:
            with self.subTest(case=name):
                emu_started = False

                async def handler(
                    *cmd_args: Any,
                    _default: str | None = default_tgt,
                    _exp: str | None = exp_node,
                    **_kwargs: Any,
                ) -> command.CommandOutput:
                    nonlocal emu_started
                    if "emu" in cmd_args and "start" in cmd_args:
                        emu_started = True
                    if {"target", "default", "get"}.issubset(cmd_args):
                        return _make_cmd_output(stdout=_default or "")
                    if "target" in cmd_args and "list" in cmd_args:
                        devs: list[dict[str, str]] = (
                            [{"nodename": active_dev, "rcs_state": "Y"}]
                            if _exp == active_dev
                            else []
                        )
                        return _make_cmd_output(stdout=json.dumps(devs))
                    return _make_cmd_output()

                self._mock_has_active_device(active)
                self._mock_run_command(0, async_handler=handler)
                self._setup_device_defaults()
                extra_env: dict[str, str] = (
                    {"FUCHSIA_NODENAME": env_node} if env_node else {}
                )
                with mock.patch.dict(os.environ, extra_env):
                    self.assertEqual(
                        await self._run_simple(*extra_flags, no_build=True), 0
                    )
                    self.assertFalse(emu_started)
                    if exp_node is not None:
                        self.assertEqual(
                            os.environ.get("FUCHSIA_NODENAME"), exp_node
                        )

    async def test_resolve_target_ip_and_emu_start_timeout(self) -> None:
        """Test _resolve_target_ip (IPv4/IPv6/malformed) and _get_emu_start_timeout."""
        app = self._make_app(exec_env=self._make_mock_exec_env())
        self._mock_run_command(
            0,
            stdout=(
                '["not-a-dict",'
                '{"nodename":"my-emu","addresses":[{"ip":"127.0.0.1","ssh_port":8022}]},'
                '{"nodename":"v6-emu","addresses":[{"ip":"fe80::1","ssh_port":22}]}]'
            ),
        )
        self.assertEqual(
            await app._resolve_target_ip("my-emu"), "127.0.0.1:8022"
        )
        self.assertEqual(await app._resolve_target_ip("v6-emu"), "[fe80::1]:22")
        self.assertIsNone(await app._resolve_target_ip("other-emu"))
        self._mock_run_command(0, stdout='{"unexpected": true}')
        self.assertIsNone(await app._resolve_target_ip("my-emu"))

        config_args = ("--config", "emu.instance_dir=/tmp/fxtest-emu")
        mock_run = mock.AsyncMock()
        with mock.patch.object(execution, "run_command", mock_run):
            for cmd_out, expected in (
                (_make_cmd_output(0, stdout='  "120.0" \n'), 120.0),
                (
                    _make_cmd_output(1, stdout="120.0"),
                    main._DEFAULT_EMU_START_TIMEOUT_SECONDS,
                ),
                (
                    _make_cmd_output(0, stdout="invalid"),
                    main._DEFAULT_EMU_START_TIMEOUT_SECONDS,
                ),
                (None, main._DEFAULT_EMU_START_TIMEOUT_SECONDS),
            ):
                mock_run.reset_mock()
                mock_run.return_value = cmd_out
                self.assertEqual(
                    await app._get_emu_start_timeout(config_args), expected
                )
                mock_run.assert_awaited_once_with(
                    "ffx",
                    *config_args,
                    "config",
                    "get",
                    "emu.start.timeout",
                    recorder=app._recorder,
                    timeout=main._DEFAULT_PROBE_TIMEOUT_SECONDS,
                )

    # --- Family 7: Emulator & Resource Teardown ---

    async def test_teardown_resources_and_main_exception_guarantee(
        self,
    ) -> None:
        """Test _teardown_resources (normal, timeout) and AsyncMain.main exception cleanup."""
        app = self._make_app()
        pkg_event = asyncio.Event()
        pkg_task = asyncio.create_task(pkg_event.wait())
        app._package_server_event = pkg_event
        app._package_server_task = pkg_task
        app._emu_instance_dir = mock.MagicMock()

        with mock.patch.object(
            app, "_teardown_emulator", mock.AsyncMock(return_value=True)
        ) as mock_teardown_emu:
            await app._teardown_resources()
            mock_teardown_emu.assert_awaited_once()
        self.assertTrue(pkg_event.is_set() and pkg_task.done())
        self.assertIsNone(app._package_server_event)
        self.assertIsNone(app._package_server_task)

        recorder = event.EventRecorder()
        app2 = self._make_app(recorder=recorder)
        hung_event = asyncio.Event()
        hung_task = asyncio.create_task(asyncio.Event().wait())
        app2._package_server_event, app2._package_server_task = (
            hung_event,
            hung_task,
        )
        with mock.patch.object(main, "asyncio", wraps=asyncio) as mock_asyncio:
            mock_asyncio.CancelledError = asyncio.CancelledError
            mock_asyncio.TimeoutError = asyncio.TimeoutError
            mock_asyncio.wait_for.side_effect = TimeoutError
            await app2._teardown_resources()
        recorder.emit_end()
        self.assertTrue(hung_event.is_set() and hung_task.cancelled())
        await self._assert_message(
            recorder,
            "Timed out waiting for package server",
            level=event.MessageLevel.WARNING,
        )

        app3 = self._make_app()
        with (
            mock.patch.object(
                app3, "_teardown_resources", mock.AsyncMock()
            ) as mock_td,
            mock.patch.object(
                app3,
                "_main_impl",
                mock.AsyncMock(side_effect=RuntimeError("Boom")),
            ),
            self.assertRaises(RuntimeError),
        ):
            await app3.main()
        mock_td.assert_awaited_once()

    @parameterized.expand(
        [
            (
                "failed",
                RuntimeError,
                ("Failed to stop package server cleanly: serve boom",),
            ),
            ("cancelled", asyncio.CancelledError, ()),
        ]
    )
    async def test_teardown_resources_handles_finished_package_server_task(
        self,
        _name: str,
        server_error: type[BaseException],
        expected_warnings: Sequence[str],
    ) -> None:
        """Test _teardown_resources tears down the emulator when the package server task raised or was cancelled."""

        async def server() -> None:
            raise server_error("serve boom")

        recorder = mock.create_autospec(event.EventRecorder, instance=True)
        app = self._make_app(recorder=recorder)
        app._emu_instance_dir = self._make_tempdir_mock("/tmp/test-emu")
        package_server_event = asyncio.Event()
        package_server_task = asyncio.create_task(server())
        await asyncio.wait((package_server_task,))
        app._package_server_event = package_server_event
        app._package_server_task = package_server_task

        with mock.patch.object(
            main.AsyncMain, "_teardown_emulator", autospec=True
        ) as mock_teardown_emulator:
            await app._teardown_resources()

        self.assertTrue(package_server_event.is_set())
        self.assertIsNone(app._package_server_event)
        self.assertIsNone(app._package_server_task)
        self.assertSequenceEqual(
            tuple(
                call.args[0]
                for call in recorder.emit_warning_message.call_args_list
            ),
            expected_warnings,
        )
        mock_teardown_emulator.assert_awaited_once_with(app)

    async def test_teardown_resources_propagates_its_own_cancellation(
        self,
    ) -> None:
        """Test _teardown_resources re-raises CancelledError when it is the task being cancelled."""
        app = self._make_app()
        package_server_event = asyncio.Event()
        app._package_server_event = package_server_event
        # A server that does not stop when asked to.
        app._package_server_task = asyncio.create_task(asyncio.Event().wait())
        teardown_task = asyncio.create_task(app._teardown_resources())
        # The teardown sets the event right before it waits for the server.
        await package_server_event.wait()

        teardown_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await teardown_task

        self.assertIsNone(app._package_server_event)
        self.assertIsNone(app._package_server_task)

    _EMU_TIMEOUT = subprocess.TimeoutExpired(
        cmd=["ffx", "emu", "stop"], timeout=15
    )

    @parameterized.expand(
        [
            ("fallback_success", _EmuStopCase(True)),
            (
                "fallback_err",
                _EmuStopCase(True, _EMU_TIMEOUT, OSError("Denied")),
            ),
            ("teardown_success", _EmuStopCase(False, _make_cmd_output(0))),
            (
                "teardown_raises",
                _EmuStopCase(False, RuntimeError("Fail"), raises=True),
            ),
            (
                "teardown_cleanup_err",
                _EmuStopCase(
                    False, _make_cmd_output(0), OSError("Denied"), warning=True
                ),
            ),
        ]
    )
    async def test_emulator_teardown_and_fallback_stop(
        self, _name: str, case: _EmuStopCase
    ) -> None:
        """Test _fallback_stop_emulator and _teardown_emulator stop emulator and clean up state."""
        stop_cmd = (
            "ffx",
            "--config",
            "emu.instance_dir=/tmp/test-emu",
            "emu",
            "stop",
            "test-emu",
        )
        recorder = event.EventRecorder()
        app = self._make_app(
            recorder=recorder, exec_env=self._make_mock_exec_env()
        )
        mock_tempdir = self._mock_emu_tempdir("/tmp/test-emu", case.cleanup_err)
        app._emu_instance_dir = mock_tempdir

        with mock.patch.dict(os.environ, {"FUCHSIA_NODENAME": "test-node"}):
            if case.fallback:
                with mock.patch.object(
                    main, "subprocess", wraps=subprocess
                ) as mock_subprocess:
                    mock_subprocess.DEVNULL = subprocess.DEVNULL
                    mock_subprocess.SubprocessError = subprocess.SubprocessError
                    mock_subprocess.run.side_effect = case.run_behavior
                    app._fallback_stop_emulator()
                mock_subprocess.run.assert_called_once_with(
                    list(stop_cmd),
                    check=False,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=15,
                )
            else:
                run_mock = (
                    mock.AsyncMock(side_effect=case.run_behavior)
                    if isinstance(case.run_behavior, Exception)
                    else mock.AsyncMock(return_value=case.run_behavior)
                )
                with (
                    mock.patch.object(execution, "run_command", run_mock),
                    mock.patch.object(
                        main, "atexit", autospec=True
                    ) as mock_atexit,
                ):
                    if case.raises:
                        with self.assertRaises(RuntimeError):
                            await app._teardown_emulator()
                    else:
                        self.assertTrue(await app._teardown_emulator())
                        run_mock.assert_awaited_once_with(
                            *stop_cmd, recorder=recorder, timeout=30.0
                        )
                    mock_atexit.unregister.assert_called_once_with(
                        app._fallback_stop_emulator
                    )
            mock_tempdir.cleanup.assert_called_once()
            self.assertIsNone(app._emu_instance_dir)
            self.assertNotIn("FUCHSIA_NODENAME", os.environ)
        recorder.emit_end()
        self.assertEqual(
            bool(await _collect_messages(recorder, event.MessageLevel.WARNING)),
            case.warning,
        )

    # --- Family 8: Build Target Matrix & Publishing ---

    async def test_full_success(self) -> None:
        """Test full build/publish/run workflow and log replay round-trip."""
        command_mock = self._mock_run_command(0)
        self._setup_device_defaults()
        self.assertEqual(
            await self._run_simple("--allow-temporary-package-server"), 0
        )
        call_prefixes = self._make_call_args_prefix_set(
            command_mock.call_args_list
        )
        self.assertIsSubset(
            {
                self._fx(
                    "build",
                    "--default",
                    _FOO_PKG_TGT,
                    _HOST_TC,
                    "//src/sys:bar_test",
                    "//src/sys:baz_test",
                    _E2E_TGT,
                    "--default",
                    _UPDATES_ALL,
                ),
                self._fx(
                    "build",
                    "--host",
                    "--quiet",
                    "@@//build/bazel/rules/host_tests/tests/cc:static_test",
                ),
                self._fx("ffx", "repository", "publish"),
                self._fx("ffx", "test", "run"),
            },
            call_prefixes,
        )
        self.assertNotIn(self._fx("serve"), call_prefixes)
        for desired in (
            ["--test-filter", "-broken_case"],
            ["--test-filter", "-bad_case"],
            ["--no-cases-equals-success"],
        ):
            self._assert_ffx_test_has_args(command_mock.call_args_list, desired)
        self.assertTrue(any("bar_test" in v[0] for v in call_prefixes))
        self.assertTrue(any("baz_test" in v[0] for v in call_prefixes))

        output = _FakeStdout()
        with contextlib.redirect_stdout(output):
            self.assertEqual(
                await self._run_simple(
                    "-q",
                    "--previous",
                    "replay",
                    "--replay-speed",
                    "5",
                    replay_mode=True,
                ),
                0,
            )
        self.assertIsSubset(
            {
                "PASSED: host_x64/bar_test",
                f"PASSED: {_FOO_PKG_URL}",
                "PASSED: host_x64/baz_test",
                "SKIPPED: host_x64/example_e2e_test",
            },
            {line.strip() for line in output.getvalue().splitlines()},
        )

    def _make_publish_capturer(
        self,
    ) -> tuple[list[str], Callable[..., Awaitable[None]]]:
        published: list[str] = []

        async def capture(*cmd_args: Any, **_kwargs: Any) -> None:
            argv = [str(arg) for arg in cmd_args]
            if "publish" in argv and "--package-list" in argv:
                published.extend(
                    _read_json(argv[argv.index("--package-list") + 1])[
                        "content"
                    ]["manifests"]
                )

        return published, capture

    async def test_publishes_bazel_and_on_demand_test_packages(self) -> None:
        """Test built Bazel & on-demand manifests are published while unbuilt ones are skipped."""
        bazel_list_path = os.path.join(self.out_dir, "bazel_test_packages.list")
        bazel_data = _read_json(bazel_list_path)
        built = bazel_data["content"]["manifests"][0]
        _write_json(os.path.join(self.out_dir, built), {})
        unbuilt = "bazel-out/fuchsia/bin/unbuilt.package_manifest.json"
        bazel_data["content"]["manifests"].append(unbuilt)
        _write_json(bazel_list_path, bazel_data)

        published, capture = self._make_publish_capturer()
        self._mock_run_command(0, async_handler=capture)
        self._setup_device_defaults()
        self.assertEqual(
            await self._run_simple("--allow-temporary-package-server"), 0
        )
        self.assertIn(built, published)
        self.assertNotIn(unbuilt, published)
        self.assertIn("obj/foo/package_manifest.json", published)

        od_built = "bazel-out/fuchsia/bin/od_built.package_manifest.json"
        _write_json(os.path.join(self.out_dir, od_built), {})
        published2, capture2 = self._make_publish_capturer()
        self._mock_run_command(0, async_handler=capture2)
        app = self._make_app()
        app._on_demand_package_manifests = [od_built, unbuilt]
        await app._publish_packages(app._recorder.emit_build_start(targets=[]))
        self.assertIn(od_built, published2)
        self.assertNotIn(unbuilt, published2)
        self.assertIn("obj/foo/package_manifest.json", published2)

    async def test_builds_bazel_host_and_device_tests(self) -> None:
        """Test Bazel tests are built once per Bazel configuration."""
        dev_label = "@@//build/bazel/rules/packages/tests:example_test"
        host_label = "@@//build/bazel/rules/host_tests/tests/cc:static_test"
        pkg = "bazel-test-package-example"
        url = f"fuchsia-pkg://fuchsia.com/{pkg}#meta/example_test.cm"

        self._edit_out_json(
            "tests.json",
            lambda rows: rows.append(
                _make_bazel_test_json(
                    url,
                    dev_label,
                    os_name="fuchsia",
                    package_url=url,
                    expects_ssh=True,
                    device_type="AEMU",
                )
            ),
        )
        self._append_test_list_entry(url, dev_label)
        self._edit_out_json(
            "package-targets.json",
            lambda t: t["signed"]["targets"].__setitem__(
                f"{pkg}/0", {"custom": {"merkle": "ba2e10" + "0" * 58}}
            ),
        )

        command_mock = self._mock_run_command(0)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple("--no-e2e", recorder=recorder), 0
        )

        build_targets = [
            e.payload.build_targets
            for e in await _collect_events(recorder)
            if e.payload is not None and e.payload.build_targets is not None
        ]
        self.assertIn(host_label, build_targets[0])
        self.assertIn(dev_label, build_targets[0])
        self.assertNotIn("--default", build_targets[0])
        self.assertIsSubset(
            {
                self._fx("build", "--host", "--quiet", host_label),
                self._fx("build", "--fuchsia_platform", "--quiet", dev_label),
            },
            self._make_call_args_prefix_set(command_mock.call_args_list),
        )

    @parameterized.expand(_BUILD_TARGET_MATRIX_CASES)
    async def test_build_target_matrix(
        self, _name: str, case: _BuildCase
    ) -> None:
        """Test GN build target selection across e2e, merkle, delivery_blob_config, and --no-build-updates."""
        if case.clear_merkle:
            _write_json(
                self.package_target_file_path, {"signed": {"targets": {}}}
            )
        if case.blob_config:
            _write_json(
                os.path.join(self.out_dir, "delivery_blob_config.json"),
                {"type": 1},
            )

        async def build_handler(*cmd_args: Any, **_kwargs: Any) -> None:
            if case.clear_merkle and "build" in cmd_args:
                shutil.copy(
                    os.path.join(self.test_data_path, "package-targets.json"),
                    self.package_target_file_path,
                )

        command_mock = self._mock_run_command(0, async_handler=build_handler)
        self._setup_device_defaults()
        self.assertEqual(await self._run_simple(*case.flags), 0)

        call_prefixes = self._make_call_args_prefix_set(
            command_mock.call_args_list
        )
        self.assertIsSubset(
            {
                self._fx("build", *case.expected),
                self._fx("ffx", "repository", "publish"),
            },
            call_prefixes,
        )
        for forbidden in case.forbidden:
            for prefix_list in call_prefixes:
                self.assertNotIn(forbidden, prefix_list)
        if case.expected_bin is not None:
            self.assertTrue(
                any(case.expected_bin in v[0] for v in call_prefixes)
            )

    @mock.patch.object(main, "run_build", autospec=True)
    async def test_do_build_empty_and_missing_packages(
        self, mock_build: mock.AsyncMock
    ) -> None:
        """Test _do_build with empty selections and missing device packages."""
        mock_build.return_value = _make_cmd_output(0)
        self._setup_device_defaults()
        app = self._make_app()
        self.assertTrue(await app._do_build(_make_selections()))

        device_test = _make_test(
            name="fuchsia-pkg://fuchsia.com/my-missing-pkg#meta/my-test.cm",
            label="//src/sys:my_test(//build/toolchain/fuchsia:x64)",
            os_name="fuchsia",
            package_url="fuchsia-pkg://fuchsia.com/my-missing-pkg#meta/my-test.cm",
        )
        with (
            mock.patch.object(app, "_publish_packages", mock.AsyncMock()),
            mock.patch.object(
                package_repository.PackageRepository,
                "from_env",
                return_value=mock.MagicMock(name_to_merkle={}),
            ),
        ):
            self.assertTrue(
                await app._do_build(_make_selections([device_test]))
            )
        build_targets = mock_build.call_args[0][1]
        for target in (_UPDATES_LISTS, _UPDATES_META, _UPDATES_PREP):
            self.assertIn(target, build_targets)
        self.assertNotIn(_UPDATES_ALL, build_targets)

    async def test_no_build(self) -> None:
        """Test --no-build skips building/publishing and runs tests."""
        command_mock = self._mock_run_command(0)
        self._setup_device_defaults()
        self.assertEqual(await self._run_simple(no_build=True), 0)
        call_prefixes = self._make_call_args_prefix_set(
            command_mock.call_args_list
        )
        self.assertNotIn(self._fx("build"), call_prefixes)
        self.assertNotIn(
            self._fx("ffx", "repository", "publish"), call_prefixes
        )
        self.assertIsSubset({self._fx("ffx", "test", "run")}, call_prefixes)
        self.assertTrue(any("bar_test" in v[0] for v in call_prefixes))
        self.assertTrue(any("baz_test" in v[0] for v in call_prefixes))

    # --- Family 9 & Core Tests: Hash, Suggestions, Fail, Profiler, Build Diagnostics ---

    @parameterized.expand(
        [
            ("--use-package-hash", DEVICE_TESTS_IN_INPUT),
            ("--no-use-package-hash", 0),
        ]
    )
    async def test_use_package_hash(
        self, flag_name: str, expected_hashes: int
    ) -> None:
        """Test ?hash= is used only when --use-package-hash is set."""
        command_mock = self._mock_run_command(0)
        self._setup_device_defaults()
        self.assertEqual(await self._run_simple(flag_name, no_build=True), 0)
        self.assertIsSubset(
            {self._fx("ffx", "test", "run")},
            self._make_call_args_prefix_set(command_mock.call_args_list),
        )
        test_run_hashes = sum(
            "?hash=" in entry
            for c in command_mock.call_args_list
            if "test" in c.args and "run" in c.args
            for entry in c.args
        )
        resolve_hashes = sum(
            "?hash=" in entry
            for c in command_mock.call_args_list
            if "resolve" in c.args
            for entry in c.args
        )
        self.assertEqual(test_run_hashes, expected_hashes)
        self.assertEqual(resolve_hashes, expected_hashes)

    @parameterized.expand(
        [
            ("default", (), 6),
            ("custom_count", ("--suggestion-count=10",), 10),
            ("suppressed", ("--no-show-suggestions",), 0),
        ]
    )
    async def test_suggestions(
        self, _name: str, extra_flags: Sequence[str], expected_count: int
    ) -> None:
        """Test targets are suggested when there are no test matches."""
        mocked = self._mock_run_commands_in_parallel("No matches")
        self.assertEqual(
            await self._run_simple(
                "non_existent_test_does_not_match", *extra_flags
            ),
            1,
        )
        if expected_count > 0:
            self.assertSequenceEqual(
                mocked.call_args[0][0],
                (
                    list(
                        self._fx(
                            "search-tests",
                            f"--max-results={expected_count}",
                            "--no-color",
                            "non_existent_test_does_not_match",
                        )
                    ),
                ),
            )
        else:
            self.assertSequenceEqual(mocked.call_args_list, ())

    async def test_abort_all_tests_event_triggered_with_fail(self) -> None:
        """Test abort_all_tests_event propagates on failure with --fail."""
        foo_started = asyncio.Event()
        foo_abort: asyncio.Event | None = None

        async def command_handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            nonlocal foo_abort
            cmd = " ".join(str(a) for a in cmd_args)
            if "foo-test" in cmd:
                sig = kwargs.get("abort_signal")
                assert isinstance(sig, asyncio.Event)
                foo_abort = sig
                foo_started.set()
                await foo_abort.wait()
            elif "bar_test" in cmd:
                await foo_started.wait()
                return _make_cmd_output(1, stdout="bar_test failed")
            return _make_cmd_output(0)

        command_mock = self._mock_run_command(0, async_handler=command_handler)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(
                "--fail", "--parallel", "2", no_build=True, recorder=recorder
            ),
            1,
        )
        assert foo_abort is not None
        self.assertTrue(foo_abort.is_set())
        prefixes = self._make_call_args_prefix_set(command_mock.call_args_list)
        self.assertTrue(any("bar_test" in v[0] for v in prefixes))
        self.assertTrue(any("foo-test" in " ".join(v) for v in prefixes))
        self.assertFalse(any("baz_test" in v[0] for v in prefixes))
        statuses = [
            (e.status, e.message) for e in await _collect_suite_ended(recorder)
        ]
        self.assertIn((event.TestSuiteStatus.FAILED, None), statuses)
        self.assertIn(
            (
                event.TestSuiteStatus.ABORTED,
                "Test suite aborted due to another failure",
            ),
            statuses,
        )

    @mock.patch.object(execution.TestExecution, "run", autospec=True)
    async def test_test_could_not_run_returns_failure(
        self, mock_test_run: mock.AsyncMock
    ) -> None:
        """Test TestCouldNotRun causes fx test to exit with code 1 and FAILED_TO_START."""
        mock_test_run.side_effect = execution.TestCouldNotRun("Missing hash")
        self._mock_run_command(0)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(
                "--exact", "host_x64/bar_test", no_build=True, recorder=recorder
            ),
            1,
        )
        mock_test_run.assert_awaited_once()
        ended = await _collect_suite_ended(recorder)
        self.assertSequenceEqual(
            [(e.status, e.message) for e in ended],
            ((event.TestSuiteStatus.FAILED_TO_START, "Missing hash"),),
        )

    @parameterized.expand(
        [
            ("multiple", None, (), "requires selecting exactly one test"),
            (
                "multiple_dry",
                None,
                ("--dry",),
                "requires selecting exactly one test",
            ),
            ("host", 1, (), "cannot profile the host test host_x64/bar_test"),
            (
                "envless_host",
                4,
                (),
                "cannot profile the host test host_cc_tests.static_test",
            ),
            ("e2e_no_flag", 3, (), "is an e2e test, but the --e2e flag"),
            ("valid_device", 0, (), None),
            ("valid_device_dry", 0, ("--dry",), None),
            ("valid_e2e", 3, ("--e2e",), None),
        ]
    )
    async def test_profiler_selection_validation(
        self,
        _name: str,
        offset: int | None,
        extra: Sequence[str],
        expected_error: str | None,
    ) -> None:
        """--profiler requires exactly one device test (or e2e test with --e2e)."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        slice_args = (
            ("--offset", str(offset), "--limit", "1")
            if offset is not None
            else ()
        )
        ret = await self._run_simple(
            "--profiler", *extra, *slice_args, no_build=True, recorder=recorder
        )
        if expected_error is None:
            self.assertEqual(ret, 0)
        else:
            self.assertEqual(ret, 1)
            await self._assert_error(recorder, expected_error)

    async def test_profiler_stop_failure_records_message(self) -> None:
        """A passing test whose `ffx profiler stop` fails reports the reason."""

        async def handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            if (
                "profiler" in cmd_args
                and "stop" in cmd_args
                and "--abort" not in cmd_args
            ):
                return command.CommandOutput("", "stop failed", 1, 0.1, None)
            return command.CommandOutput("", "", 0, 0.1, None)

        self._mock_run_command(0).side_effect = handler
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        ret = await main.async_main_wrapper(
            args.parse_args(
                ["--simple", "--no-build"]
                + ["--profiler", "--offset", "0", "--limit", "1"]
            ),
            recorder=recorder,
        )
        self.assertEqual(ret, 1)
        ended_events = [
            e.payload.test_suite_ended
            async for e in recorder.iter()
            if e.payload is not None and e.payload.test_suite_ended is not None
        ]
        self.assertEqual(len(ended_events), 1)
        self.assertEqual(ended_events[0].status, event.TestSuiteStatus.FAILED)
        self.assertEqual(
            ended_events[0].message,
            "Failed to stop profiler session and write profile: stop failed",
        )

    def test_main_previous_rejects_profiler(self) -> None:
        """main() rejects --profiler with --previous before processing the previous run."""
        stdout = _FakeStdout()
        with (
            mock.patch.object(
                sys, "argv", ["fxtest", "-pr", "log", "--profiler"]
            ),
            mock.patch.object(
                config,
                "load_config",
                autospec=True,
                return_value=config.ConfigFile(path=None),
            ),
            contextlib.redirect_stdout(stdout),
            self.assertRaises(SystemExit) as ctx,
        ):
            main.main()
        self.assertEqual(ctx.exception.code, 1)
        self.assertIn(
            "--profiler is incompatible with --previous", stdout.getvalue()
        )

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_run_build(self, mock_run_command: mock.AsyncMock) -> None:
        """Test run_build executes asynchronously with expected args."""
        mock_run_command.return_value = _make_cmd_output(0)
        exec_env = environment.ExecutionEnvironment.initialize_from_args(
            args.parse_args(["--simple"])
        )
        recorder = event.EventRecorder()
        parent_id, abort_signal = event.Id(1), asyncio.Event()
        res = await main.run_build(
            exec_env,
            ["//src:foo"],
            recorder=recorder,
            parent=parent_id,
            abort_signal=abort_signal,
        )
        assert res is not None
        self.assertEqual(res.return_code, 0)
        mock_run_command.assert_awaited_once_with(
            *exec_env.fx_cmd_line("build", "//src:foo"),
            recorder=recorder,
            parent=parent_id,
            abort_signal=abort_signal,
            print_verbatim=False,
            quiet_mode=True,
        )

    @mock.patch.object(main, "run_build", autospec=True)
    async def test_do_build_diagnostics_and_status(
        self, mock_build: mock.AsyncMock
    ) -> None:
        """Test _do_build passes parent build_id, emits diagnostics, and handles aborts."""
        sel = _make_selections(
            [
                _make_test(
                    "my_host_test",
                    label="//src:my_host_test(//build/toolchain:host_x64)",
                )
            ]
        )
        rc1_err = "Build returned non-zero exit code 1"
        cases = (
            ("success", _make_cmd_output(0), True, None, None),
            (
                "stderr",
                _make_cmd_output(1, stderr="ninja: syntax error"),
                False,
                "ninja: syntax error",
                rc1_err,
            ),
            (
                "stdout_stderr",
                _make_cmd_output(1, stdout="err1", stderr="err2"),
                False,
                "err1\nerr2",
                rc1_err,
            ),
            (
                "aborted_none",
                None,
                False,
                None,
                "Build returned non-zero exit code -1",
            ),
        )
        for case_name, build_output, ok, expected_verb, expected_err in cases:
            with self.subTest(case=case_name):
                mock_build.reset_mock()
                mock_build.return_value = build_output
                recorder = event.EventRecorder()
                app = self._make_app(recorder=recorder)
                self.assertEqual(await app._do_build(sel), ok)
                recorder.emit_end()
                mock_build.assert_awaited_once()
                self.assertIsNotNone(mock_build.call_args.kwargs.get("parent"))
                if expected_verb is not None:
                    self.assertIn(
                        expected_verb,
                        await _collect_messages(
                            recorder, event.MessageLevel.VERBATIM
                        ),
                    )
                if expected_err is not None:
                    self.assertIn(expected_err, await _collect_errors(recorder))

    # --- Family 10: --count & --fail-by-group ---

    @parameterized.expand(
        [
            ("pass_3x_single_resolve", 0, False, (), 0, 3, 1),
            ("timeout_aborts_group", 1, True, (), 1, 1, None),
            (
                "no_fail_by_group_runs_all",
                1,
                True,
                ("--no-fail-by-group",),
                1,
                3,
                None,
            ),
        ]
    )
    async def test_count_and_fail_by_group(
        self,
        _name: str,
        cmd_rc: int,
        was_timeout: bool,
        extra_flags: Sequence[str],
        expected_rc: int,
        expected_runs: int,
        expected_resolves: int | None,
    ) -> None:
        """Test --count repetition, timeout group abort, and --no-fail-by-group."""
        command_mock = self._mock_run_command(cmd_rc, was_timeout=was_timeout)
        self._setup_device_defaults()
        self.assertEqual(
            await self._run_simple(
                "--count=3", "--parallel=1", *extra_flags, no_build=True
            ),
            expected_rc,
        )
        calls = command_mock.call_args_list
        self.assertEqual(
            expected_runs, sum("bar_test" in v[0][0] for v in calls)
        )
        self.assertEqual(
            expected_runs, sum("baz_test" in v[0][0] for v in calls)
        )
        self.assertEqual(
            expected_runs,
            sum(
                "test" in v[0]
                and "run" in v[0]
                and "foo-test?hash=" in " ".join(v[0])
                for v in calls
            ),
        )
        if expected_resolves is not None:
            self.assertEqual(
                expected_resolves,
                sum(
                    "resolve" in v[0] and "foo-test?hash=" in " ".join(v[0])
                    for v in calls
                ),
            )

    # --- Family 11: --list Enumeration & Mobly/Host Filter ---

    @parameterized.expand(
        [
            ("existing_server_pass", True, 0, "foo::test\nbar::test", 0, 2),
            ("temp_server_pass", False, 0, "foo::test\nbar::test", 0, 5),
            ("existing_server_fail", True, 100, "Timeout", 1, 2),
        ]
    )
    async def test_list_command(
        self,
        _name: str,
        existing_server: bool,
        cmd_rc: int,
        stdout: str,
        expected_rc: int,
        expected_calls: int,
    ) -> None:
        """Test --list with existing/temporary package servers and enumeration failures."""
        command_mock = self._mock_run_command(cmd_rc, stdout=stdout)
        self._setup_device_defaults(package_server_connected=existing_server)
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(
                "--list", "--limit=1", no_build=True, recorder=recorder
            ),
            expected_rc,
        )
        self.assertEqual(command_mock.call_count, expected_calls)
        events = await _collect_enumerations(recorder)
        if expected_rc == 0:
            self.assertEqual(len(events), 1)
            self.assertSequenceEqual(
                events[0].test_case_names, ("foo::test", "bar::test")
            )
            self.assertEqual(
                events[0].command_template,
                'fx test {test_name} --test-filter "{test_case}"',
            )
            prefixes = self._make_call_args_prefix_set(
                command_mock.call_args_list
            )
            if existing_server:
                self.assertNotIn(self._fx("serve"), prefixes)
            else:
                self.assertIsSubset({self._serve_cmd()}, prefixes)
        else:
            self.assertSequenceEqual(events, ())

    @parameterized.expand(
        [
            (
                "mobly",
                "host_x64/bar_test",
                True,
                'fx test --e2e {test_name} --test-filter "{test_case}"',
            ),
            (
                "python_host",
                "host_x64/baz_test",
                False,
                'fx test {test_name} --test-filter "{test_case}"',
            ),
        ]
    )
    async def test_list_host_test_cases(
        self, _name: str, target: str, is_mobly: bool, expected_template: str
    ) -> None:
        """Test Mobly and Python host test case enumeration templates."""
        output = _make_cmd_output(0, stdout="tc_1\ntc_2\ntc_3", runtime=10)
        method = "enumerate_mobly_test" if is_mobly else "enumerate_test_cases"
        mock_enum = mock.AsyncMock(return_value=output)
        self._start_patch(execution.TestExecution, method, mock_enum)
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(
                "--list", target, no_build=True, recorder=recorder
            ),
            0,
        )
        self.assertEqual(mock_enum.call_count, 1)
        events = await _collect_enumerations(recorder)
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0].command_template, expected_template)
        self.assertSequenceEqual(
            events[0].test_case_names, ("tc_1", "tc_2", "tc_3")
        )

    async def test_run_mobly_test_with_filter(self) -> None:
        """Test filtering Mobly test cases via --test-filter."""
        mock_enum = mock.AsyncMock(
            return_value=_make_cmd_output(
                0, stdout="test_case_1\ntest_case_2\ntest_case_3", runtime=10
            )
        )
        self._start_patch(
            execution.TestExecution, "enumerate_test_cases", mock_enum
        )
        command_mock = self._mock_run_command(0)
        self._mock_select_tests(
            [_make_test(list_cases_argument="list_mobly_tests")]
        )
        self.assertEqual(
            await self._run_simple(
                "--test-filter", "case_2", "host_x64/bar_test", no_build=True
            ),
            0,
        )
        self.assertEqual(mock_enum.call_count, 1)
        self.assertTrue(
            any(
                "--test_cases" in c[0] and "test_case_2" in c[0]
                for c in command_mock.call_args_list
            )
        )

    @parameterized.expand(
        (("single_execution", ()), ("repeated_with_count", ("--count", "2")))
    )
    async def test_run_unsupported_host_test_with_filter_fails(
        self, _name: str, extra_flags: Sequence[str]
    ) -> None:
        """Selecting only opaque host tests with --test-filter exits 1."""
        self._mock_run_command(0)
        rel = (
            "bazel_execroot/_main/bazel-out/k8-opt/bin/"
            "build/bazel/rules/host_tests/tests/cc/static_test"
        )
        _write_text(os.path.join(self.out_dir, rel), "#!/bin/sh\nexit 0\n")
        rec = event.EventRecorder()
        cli = (
            "--offset",
            "4",
            "--limit",
            "1",
            "--test-filter",
            "foo",
            *extra_flags,
        )
        self.assertEqual(
            await self._run_simple(*cli, no_build=True, recorder=rec), 1
        )
        await self._assert_message(
            rec,
            "None of the selected tests support --test-filter",
            level=event.MessageLevel.WARNING,
        )

    async def test_run_mixed_host_tests_with_filter(self) -> None:
        """Test filterable host test alongside opaque host_test for zero-match, skipped-e2e, and match."""
        enum_out = _make_cmd_output(
            0, stdout="Suite.test_case_1\nSuite.test_case_2"
        )
        self._start_patch(
            execution.TestExecution,
            "enumerate_test_cases",
            mock.AsyncMock(return_value=enum_out),
        )
        opaque = _make_test(
            "host_cc_tests.static_test",
            label="@@//build/bazel/rules/host_tests/tests/cc:static_test",
            path="host_x64/static_test",
        )
        _write_text(
            os.path.join(self.out_dir, "host_x64/static_test"),
            "#!/bin/sh\nexit 0\n",
        )
        no_match = (
            "--no-preflight",
            "--no-e2e",
            "--test-filter",
            "NonExistent*",
        )
        cases: Sequence[tuple[str, bool, Sequence[str], int]] = (
            ("zero_match_fails", False, no_match, 1),
            ("skipped_e2e_fails", True, no_match, 1),
            (
                "match_skips_opaque",
                False,
                ("--test-filter", "*case_2", "baz_test"),
                0,
            ),
        )
        for case_name, is_e2e, extra_flags, expected_rc in cases:
            with self.subTest(case=case_name):
                arg = (
                    "list_mobly_tests"
                    if is_e2e
                    else "list_host_python_unittests"
                )
                first = _make_test(
                    "host_x64/baz_test",
                    label="//src/sys:baz_test(//build/toolchain/host:x64)",
                    path="host_x64/baz_test",
                    list_cases_argument=arg,
                    is_e2e=is_e2e,
                )
                self._mock_select_tests([first, opaque])
                cmd_mock = self._mock_run_command(0)
                if is_e2e:
                    self._setup_device_defaults()
                rec = event.EventRecorder()
                rc = await self._run_simple(
                    *extra_flags, no_build=True, recorder=rec
                )
                self.assertEqual(rc, expected_rc)
                if expected_rc == 1:
                    cmd_mock.assert_not_called()
                    st = event.TestSuiteStatus.SKIPPED
                    got = tuple(
                        e.status for e in await _collect_suite_ended(rec)
                    )
                    self.assertSequenceEqual(got, (st, st))
                    for needle in (
                        "host_cc_tests.static_test:",
                        "No matching test cases ran, and one or more selected tests do not support --test-filter",
                    ):
                        await self._assert_message(
                            rec, needle, level=event.MessageLevel.WARNING
                        )
                else:
                    executed = [tuple(c[0]) for c in cmd_mock.call_args_list]
                    self.assertIn(
                        ("host_x64/baz_test", "Suite.test_case_2"), executed
                    )
                    self.assertFalse(
                        any("static_test" in c[0] for c in executed)
                    )

    @mock.patch.object(
        main,
        "run_build",
        autospec=True,
        return_value=_make_cmd_output(0),
    )
    async def test_updateifinbase(self, _build_mock: mock.AsyncMock) -> None:
        """Test --updateifinbase builds updates and runs OTA for tests in base."""
        command_mock = self._mock_run_command(0)
        self._setup_device_defaults(base_packages=["foo-test"])
        self.assertEqual(
            await self._run_simple(
                "--updateifinbase", "--parallel", "1", no_build=True
            ),
            0,
        )
        self.assertIsSubset(
            {self._fx("ota", "--no-build")},
            self._make_call_args_prefix_set(command_mock.call_args_list),
        )

    # --- Family 12: Previous Logs, Failed Tests, Artifacts, Analytics & Save-Log-Path ---

    async def test_print_logs_success_and_failure(self) -> None:
        """Test do_print_logs on missing/non-gzip logs and default/explicit valid logs."""
        not_gz = os.path.join(self.tmp_dir.name, "not-gzip.txt")
        _write_text(not_gz, "hello world")
        fail_cases: Sequence[tuple[Sequence[str], str]] = (
            ((), r"No log files found"),
            (
                ("--logpath", os.path.join(self.tmp_dir.name, "missing")),
                r"No log files found",
            ),
            (("--logpath", not_gz), r"File does not appear to be a gzip file"),
        )
        for cli, pattern in fail_cases:
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                self.assertEqual(
                    main.do_print_logs(args.parse_args(list(cli))), 1
                )
            self.assertRegex(stderr.getvalue(), pattern)

        env = environment.ExecutionEnvironment.initialize_from_args(
            args.parse_args([])
        )
        assert env.log_file
        await _write_suite_log(
            env.log_file,
            (
                ("foo", event.TestSuiteStatus.PASSED, "out foo"),
                ("//other:test2", event.TestSuiteStatus.FAILED, "out test2"),
                ("//other:test3", event.TestSuiteStatus.PASSED, "out test3"),
            ),
        )

        other_path = os.path.join(env.out_dir, "other-file.json.gz")
        cli_cases: list[list[str]] = [[], ["--logpath", other_path]]
        for cli_args in cli_cases:
            if cli_args:
                shutil.move(env.log_file, other_path)
            output = _FakeStdout()
            with contextlib.redirect_stdout(output):
                self.assertEqual(
                    main.do_print_logs(args.parse_args(cli_args)), 0
                )
            self.assertRegex(output.getvalue(), r"3 tests were run")

    async def test_print_failed_tests(self) -> None:
        """Verify do_print_failed filters statuses, handles Id(0)/orphans, and deduplicates."""
        st = event.TestSuiteStatus
        env = environment.ExecutionEnvironment.initialize_from_args(
            args.parse_args([])
        )
        assert env.log_file
        log_file = env.log_file

        async def _run_print(evts: Sequence[event.Event]) -> str:
            rec = event.EventRecorder()
            rec.emit_init()
            rec.emit_end()
            await _write_gz_events(log_file, rec, prefix_events=evts)
            out = _FakeStdout()
            with contextlib.redirect_stdout(out):
                self.assertEqual(
                    main.do_print_failed(args.parse_args(["--no-style"])), 0
                )
            return out.getvalue()

        def _pairs(
            rows: Sequence[tuple[str, event.TestSuiteStatus]], start_id: int = 0
        ) -> list[event.Event]:
            return [
                ev
                for i, (n, s) in enumerate(rows, start=start_id)
                for ev in (_suite_event(i, start=n), _suite_event(i, end=s))
            ]

        mixed = _pairs(
            (
                ("suite_zero", st.FAILED),
                ("foo", st.FAILED),
                ("//other:passed", st.PASSED),
                ("//other:skipped", st.SKIPPED),
                ("//other:aborted", st.ABORTED),
                ("//other:timeout", st.TIMEOUT),
                ("//other:failed_start", st.FAILED_TO_START),
            )
        )
        no_fail = _pairs(
            (
                ("pass_suite", st.PASSED),
                ("skip_suite", st.SKIPPED),
                ("abort_suite", st.ABORTED),
            ),
            start_id=1,
        )
        no_msg = "The previous run had no failed tests"
        for evts, present, absent in (
            (
                mixed,
                (
                    "The following tests failed in the previous run:",
                    "* fx test suite_zero",
                    "* fx test foo",
                    "* fx test //other:timeout",
                    "* fx test //other:failed_start",
                ),
                ("//other:passed", "//other:skipped", "//other:aborted"),
            ),
            (no_fail, (no_msg,), ("pass_suite", "skip_suite", "abort_suite")),
            (
                [_suite_event(99, end=st.FAILED)],
                (no_msg,),
                ("The following tests failed",),
            ),
        ):
            text = await _run_print(evts)
            for item in present:
                self.assertIn(item, text)
            for item in absent:
                self.assertNotIn(item, text)

        dup = [
            _suite_event(7, start="dup_suite"),
            _suite_event(7, end=st.FAILED),
            _suite_event(7, end=st.FAILED),
        ]
        self.assertEqual(
            (await _run_print(dup)).count("* fx test dup_suite"), 1
        )

        elems = [
            log.LogIterElement(warning="truncated trailing line"),
            log.LogIterElement(error="corrupt gzip stream"),
        ]
        stderr = io.StringIO()
        with (
            mock.patch.object(
                log.LogSource,
                "read_log",
                autospec=True,
                return_value=iter(elems),
            ),
            contextlib.redirect_stderr(stderr),
        ):
            self.assertEqual(
                main.do_print_failed(args.parse_args(["--no-style"])), 1
            )
        self.assertIn("WARNING: truncated trailing line", stderr.getvalue())
        self.assertIn("ERROR: corrupt gzip stream", stderr.getvalue())

    async def test_artifact_options(self) -> None:
        """Test artifact output directories, timestamping, non-empty rejection, and -pr artifact-path."""
        self._mock_run_command(0)
        self._setup_device_defaults()

        def prev_artifact(logpath: str) -> tuple[int, str, str]:
            out, err = _FakeStdout(), io.StringIO()
            with (
                contextlib.redirect_stdout(out),
                contextlib.redirect_stderr(err),
            ):
                rc = main.do_process_previous(
                    args.parse_args(
                        ["-pr", "artifact-path", "--logpath", logpath]
                    )
                )
            return rc, out.getvalue(), err.getvalue()

        td = self.tmp_dir.name

        async def run_logged(
            name: str, *extra: str, expected_rc: int = 0
        ) -> tuple[str, args.Flags]:
            lp = os.path.join(td, f"{name}.json.gz")
            fl = args.parse_args(["--simple", "--logpath", lp, *extra])
            self.assertEqual(await main.async_main_wrapper(fl), expected_rc)
            return lp, fl

        log1, f1 = await run_logged("log1")
        self.assertEqual(self._read_artifact_path_from_log(f1), "")
        rc, _, err = prev_artifact(log1)
        self.assertNotEqual(rc, 0)
        self.assertIn("did not specify --artifact-output-directory", err)

        art2 = os.path.join(td, "artifacts")
        log2, f2 = await run_logged(
            "log2", "--outdir", art2, "--no-timestamp-artifacts"
        )
        self.assertEqual(self._read_artifact_path_from_log(f2), art2)
        self.assertTrue(os.path.isdir(art2))
        shutil.rmtree(art2)
        rc, _, err = prev_artifact(log2)
        self.assertNotEqual(rc, 0)
        self.assertIn("artifact directory is missing", err)
        os.makedirs(art2)
        rc, out, _ = prev_artifact(log2)
        self.assertEqual((rc, out.splitlines()), (0, [art2]))

        art3 = os.path.join(td, "ts_artifacts")
        _write_text(os.path.join(art3, "some_file"), "Demo data")
        log3, f3 = await run_logged("log3", "--outdir", art3)
        ts_path = self._read_artifact_path_from_log(f3)
        assert ts_path is not None
        self.assertEqual(os.path.dirname(ts_path), art3)
        self.assertTrue(os.path.isdir(ts_path))
        rc, out, _ = prev_artifact(log3)
        self.assertEqual((rc, out), (0, ts_path + "\n"))

        art4 = os.path.join(td, "non_empty")
        _write_text(os.path.join(art4, "some_file"), "Demo data")
        _, f4 = await run_logged(
            "log4",
            "--outdir",
            art4,
            "--no-timestamp-artifacts",
            expected_rc=1,
        )
        env4 = environment.ExecutionEnvironment.initialize_from_args(
            f4, create_log_file=False
        )
        self.assertTrue(
            any(
                e.log_event
                and e.log_event.error
                and "Your output directory already exists" in e.log_event.error
                and art4 in e.log_event.error
                and "--no-timestamp-artifacts" in e.log_event.error
                for e in log.LogSource.from_env(env4).read_log()
            )
        )

        with self.subTest(
            "the error has no opt-out hint when timestamps are on"
        ):
            # A timestamped --outdir is used as it is.
            art5 = os.path.join(td, "2026-01-02-03:04:05.678901")
            _write_text(os.path.join(art5, "some_file"), "Demo data")
            _, f5 = await run_logged("log5", "--outdir", art5, expected_rc=1)
            env5 = environment.ExecutionEnvironment.initialize_from_args(
                f5, create_log_file=False
            )
            error_messages = tuple(
                e.log_event.error
                for e in log.LogSource.from_env(env5).read_log()
                if e.log_event is not None and e.log_event.error is not None
            )
            self.assertEqual(len(error_messages), 1)
            self.assertIn(art5, error_messages[0])
            self.assertNotIn("--no-timestamp-artifacts", error_messages[0])

        with self.subTest(
            "placing --logpath inside an empty or new --outdir succeeds"
        ):
            for create_dir in (False, True):
                with tempfile.TemporaryDirectory() as sub_td:
                    artifact_root = os.path.join(sub_td, "artifacts")
                    if create_dir:
                        os.mkdir(artifact_root)
                    logpath = os.path.join(artifact_root, "log.json.gz")
                    flags = args.parse_args(
                        [
                            "--simple",
                            "--logpath",
                            logpath,
                            "--outdir",
                            artifact_root,
                            "--no-timestamp-artifacts",
                        ]
                    )
                    ret = await main.async_main_wrapper(flags)
                    self.assertEqual(ret, 0)
                    self.assertTrue(os.path.isfile(logpath))

    @parameterized.expand(
        [
            ("no_selection", (), ""),
            ("with_selection", ("bar_test",), "bar_test"),
        ]
    )
    async def test_previous_stats_analytics(
        self, _name: str, selection_args: Sequence[str], expected_sel: str
    ) -> None:
        """Test --previous stats-analytics outputs compact JSON with canonical selection."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        if selection_args:
            self._mock_select_tests([_make_test()])
        logpath = os.path.join(self.tmp_dir.name, "log.json.gz")
        self.assertEqual(
            await self._run_simple(*selection_args, "--logpath", logpath), 0
        )
        stdout = _FakeStdout()
        with contextlib.redirect_stdout(stdout):
            self.assertEqual(
                main.do_process_previous(
                    args.parse_args(
                        ["-pr", "stats-analytics", "--logpath", logpath]
                    )
                ),
                0,
            )
        output_str = stdout.getvalue().strip()
        payload = json.loads(output_str)
        for key in ("t", "a", "ab", "top", "sum", "sel"):
            self.assertIn(key, payload)
        self.assertEqual(payload["sel"], expected_sel)
        if not selection_args:
            self.assertEqual(payload["a"], 0)
            self.assertIsNone(payload["ab"])
            self.assertNotIn(": ", output_str)
            self.assertNotIn(", ", output_str)

    @parameterized.expand(
        [("records_log_path", True), ("no_log_omits_file", False)]
    )
    async def test_save_log_path_to_file(
        self, _name: str, enable_log: bool
    ) -> None:
        """Tests --save-log-path-to-file records log path iff logging is enabled."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        self._mock_select_tests([_make_test()])
        logpath = os.path.join(self.tmp_dir.name, "custom.log.json.gz")
        ptr = os.path.join(self.tmp_dir.name, "logpath.ptr")
        log_flags = ("--logpath", logpath) if enable_log else ("--no-log",)
        self.assertEqual(
            await self._run_simple(
                "bar_test", *log_flags, "--save-log-path-to-file", ptr
            ),
            0,
        )
        self.assertEqual(os.path.exists(ptr), enable_log)
        if enable_log:
            with open(ptr) as f:
                self.assertEqual(f.read().strip(), os.path.abspath(logpath))

    # --- Family 13: _list_runtime_deps & _validate_test_selections ---

    async def test_list_runtime_deps_success_and_missing_file(self) -> None:
        """Tests --list-runtime-deps output, fixed instruction message, and FileNotFoundError."""
        deps_path, empty_path = (
            "path/to/my_deps.json",
            "path/to/empty_deps.json",
        )
        full_deps = os.path.join(self.out_dir, deps_path)
        full_empty = os.path.join(self.out_dir, empty_path)
        _write_json(full_deps, ["dep1", "dep2"])
        _write_json(full_empty, [])

        self._mock_select_tests(
            [
                _make_test(name="test_with_deps", runtime_deps=deps_path),
                _make_test(
                    name="test_with_empty_deps", runtime_deps=empty_path
                ),
                _make_test(name="test_without_deps", runtime_deps=None),
            ],
            mock_test_list=True,
            skip_validation=True,
        )
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple(
                "--list-runtime-deps", no_build=True, recorder=recorder
            ),
            0,
        )
        payloads = await _collect_messages(recorder)
        self.assertIn(
            "Will not run any tests, --list-runtime-deps specified", payloads
        )
        self.assertFalse(any("--list-host-test-data" in p for p in payloads))
        self.assertSequenceEqual(
            payloads[payloads.index("test_with_deps:") :],
            (
                "test_with_deps:",
                f"  Runtime deps file at: {full_deps}",
                "  dep1",
                "  dep2",
                "test_with_empty_deps:",
                f"  Runtime deps file at: {full_empty}",
                "  File is empty",
                "test_without_deps:",
                "  No runtime deps found for this test",
            ),
        )

        for tag, rel_path, raw_content, expected_err in (
            (
                "missing",
                "path/to/missing.json",
                None,
                "Failed to read runtime_deps file",
            ),
            (
                "corrupt_json",
                "path/to/corrupt.json",
                "{bad",
                "Failed to read runtime_deps file",
            ),
            (
                "null_json",
                "path/to/null.json",
                "null",
                "expected a JSON list of strings",
            ),
            (
                "non_str_elem",
                "path/to/bad_elem.json",
                "[123]",
                "expected a JSON list of strings",
            ),
        ):
            if raw_content is not None:
                _write_text(os.path.join(self.out_dir, rel_path), raw_content)
            self._mock_select_tests(
                [_make_test(name=tag, runtime_deps=rel_path)],
                mock_test_list=True,
                skip_validation=True,
            )
            err_recorder = event.EventRecorder()
            summary_path = os.path.join(
                self.tmp_dir.name, f"runtime_deps_{tag}.json"
            )
            self.assertEqual(
                await self._run_simple(
                    "--list-runtime-deps",
                    "--summary-json",
                    summary_path,
                    no_build=True,
                    recorder=err_recorder,
                ),
                1,
            )
            doc = _read_json(summary_path)
            self.assertEqual(doc["outcome"], "ERROR")
            self.assertIn(expected_err, doc["error"])
            await self._assert_error(err_recorder, expected_err)

    @parameterized.expand(_VALIDATE_SELECTIONS_CASES)
    async def test_validate_test_selections(
        self,
        _name: str,
        cli_args: Sequence[str],
        selected: Sequence[test_list_file.Test],
        group_matches: Sequence[
            tuple[selection_types.MatchGroup, Sequence[str]]
        ],
        expected_error: str | None,
    ) -> None:
        """Test _validate_test_selections across boot, missing-group, partial-match, and empty cases."""
        app = self._make_app(cli_args, exec_env=self._make_mock_exec_env())
        selections = _make_selections(selected, group_matches=group_matches)
        with mock.patch.object(
            main,
            "run_commands_in_parallel",
            mock.AsyncMock(return_value=[None]),
        ):
            if expected_error is None:
                await app._validate_test_selections(selections)
            else:
                with self.assertRaises(
                    main.AsyncMain._SelectionValidationError
                ) as ctx:
                    await app._validate_test_selections(selections)
                self.assertIn(expected_error, str(ctx.exception))

    # --- Family 14: _has_active_device, Package Server, Repo Registration & Preflight ---

    async def test_has_active_device(self) -> None:
        """Tests _has_active_device detects default, env, and fallback active devices."""
        self._has_active_device_patch.stop()
        app = self._make_app(exec_env=self._make_mock_exec_env())
        fb_active = '[{"nodename":"d1","rcs_state":"N"},{"nodename":"d2","rcs_state":"Y"}]'
        fb_inactive = '[{"nodename":"d1","rcs_state":"N"}]'
        cases: Sequence[tuple[str, str | None, str | None, bool, int]] = (
            ("default_reachable", None, None, True, 2),
            ("fallback_active", None, fb_active, True, 3),
            ("fallback_inactive", None, fb_inactive, False, 3),
            ("fallback_empty", None, "[]", False, 3),
            ("env_nodename_reachable", "env-target", None, True, 1),
        )
        for case_name, env_nodename, fallback_json, expected, calls in cases:
            with self.subTest(case=case_name):
                env_map: dict[str, str] = (
                    {"FUCHSIA_NODENAME": env_nodename} if env_nodename else {}
                )
                if env_nodename is not None:
                    outputs = [_make_cmd_output(0)]
                elif fallback_json is None:
                    outputs = [
                        _make_cmd_output(0, stdout="default-target\n"),
                        _make_cmd_output(0),
                    ]
                else:
                    outputs = [
                        _make_cmd_output(0, stdout="default-target\n"),
                        _make_cmd_output(1),
                        _make_cmd_output(0, stdout=fallback_json),
                    ]
                mock_run = mock.AsyncMock(side_effect=outputs)
                with (
                    mock.patch.object(execution, "run_command", mock_run),
                    mock.patch.dict(os.environ, env_map, clear=True),
                ):
                    self.assertEqual(await app._has_active_device(), expected)
                self.assertEqual(mock_run.call_count, calls)

    _DEVHOST_JSON = (
        '{"ok":{"data":[{"name":"devhost","aliases":["fuchsia.com"]}]}}'
    )

    @parameterized.expand(
        [
            ("connected_twice", ((0, _DEVHOST_JSON),) * 4, 2, True, 4),
            ("host_stopped", ((1, ""),), 1, False, 1),
            ("unregistered", ((0, ""), (0, '{"ok":{"data":[]}}')), 1, False, 2),
        ]
    )
    async def test_has_package_server_connected_to_device(
        self,
        _name: str,
        raw_outputs: Sequence[tuple[int, str]],
        invocations: int,
        expected: bool,
        expected_calls: int,
    ) -> None:
        """Test has_package_server_connected_to_device across connected, stopped, and unregistered states."""
        exec_env = self._make_mock_exec_env(fx_prefix=("fx",))
        recorder = event.EventRecorder()
        mock_run = mock.AsyncMock(
            side_effect=[
                _make_cmd_output(rc, stdout=out) for rc, out in raw_outputs
            ]
        )
        with mock.patch.object(execution, "run_command", mock_run):
            for _ in range(invocations):
                self.assertEqual(
                    await main.has_package_server_connected_to_device(
                        exec_env, recorder
                    ),
                    expected,
                )
        self.assertEqual(mock_run.call_count, expected_calls)

    async def test_wait_and_deregister_repository_registration(self) -> None:
        """Tests stale repo filtering during wait and pre-wait deregistration on server start."""
        self._wait_for_repo_reg_patch.stop()
        app = self._make_app(
            exec_env=self._make_mock_exec_env(fx_prefix=("fx",))
        )
        repo = package_server.ephemeral_repository_name("fxtest", self.out_dir)

        def _repo_json(*names: str) -> str:
            return json.dumps(
                {
                    "ok": {
                        "data": [
                            {"name": n, "aliases": ["fuchsia.com"]}
                            for n in names
                        ]
                    }
                }
            )

        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=(
                    _make_cmd_output(0, stdout=_repo_json("stale-repo")),
                    _make_cmd_output(0, stdout=_repo_json("stale-repo", repo)),
                ),
            ) as mock_run,
            mock.patch.object(
                package_server_lib, "asyncio", wraps=asyncio
            ) as mock_asyncio,
        ):
            mock_asyncio.sleep = mock.AsyncMock(spec=asyncio.sleep)
            self.assertTrue(await app._wait_for_repository_registration())
        self.assertEqual(mock_run.call_count, 2)

        repo_registered = True
        order: list[str] = []

        async def fake_run(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            nonlocal repo_registered
            if "deregister" in cmd_args:
                order.append("deregister")
                repo_registered = False
            elif "serve" in cmd_args:
                order.append("serve_start")
                repo_registered = True
                if isinstance(sig := kwargs.get("abort_signal"), asyncio.Event):
                    await sig.wait()
            elif "repository" in cmd_args and "list" in cmd_args:
                order.append("list")
                out = _repo_json(repo) if repo_registered else _repo_json()
                return _make_cmd_output(0, stdout=out)
            return _make_cmd_output(0)

        with mock.patch.object(
            execution, "run_command", autospec=True, side_effect=fake_run
        ):
            task, cancel_event = await app._start_package_server()
            self.assertTrue(await app._wait_for_repository_registration())
            cancel_event.set()
            await task
        self.assertSequenceEqual(
            order, ("deregister", "serve_start", "list", "deregister")
        )

    async def test_temporary_package_server_early_exit_fails_fast_with_stderr(
        self,
    ) -> None:
        """Test early temporary package server exit fails fast, surfaces stderr, and tears down emulator."""
        self._wait_for_repo_reg_patch.stop()
        emu_started, emu_stopped = False, False
        repo_list_calls = 0
        serve_stderr = (
            "Failed to run foreground repository server: "
            'package manifest "/out/all_package_manifests.list" does not exist\n'
        )

        async def handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            nonlocal emu_started, emu_stopped, repo_list_calls
            if {"target", "default", "get"}.issubset(cmd_args):
                return _make_cmd_output(1)
            if "target" in cmd_args and "list" in cmd_args:
                return _make_cmd_output(
                    stdout=(
                        '[{"nodename":"fuchsia-temp-emulator","rcs_state":"Y",'
                        '"addresses":[{"ip":"127.0.0.1","ssh_port":12345}]}]'
                        if emu_started
                        else "[]"
                    )
                )
            if "emu" in cmd_args and "start" in cmd_args:
                emu_started = True
            elif "emu" in cmd_args and "stop" in cmd_args:
                emu_stopped = True
            elif "serve" in cmd_args:
                return _make_cmd_output(1, stderr=serve_stderr)
            elif "repository" in cmd_args and "list" in cmd_args:
                repo_list_calls += 1
                return _make_cmd_output(stdout='{"ok": {"data": []}}')
            return _make_cmd_output()

        self._mock_has_active_device(False)
        self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults(package_server_connected=False)
        real_tempdir = tempfile.TemporaryDirectory
        mock_tempdir = self._make_tempdir_mock(
            os.path.join(self.tmp_dir.name, "fuchsia-temp-emulator")
        )

        def tempdir_factory(*td_args: Any, **td_kwargs: Any) -> Any:
            if td_kwargs.get("prefix") == "fxtest-emu-":
                return mock_tempdir
            return real_tempdir(*td_args, **td_kwargs)

        recorder = event.EventRecorder()
        with (
            mock.patch.object(
                main, "tempfile", autospec=True, spec_set=True
            ) as mock_tempfile,
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_tempfile.TemporaryDirectory.side_effect = tempdir_factory
            # The timeout only bounds the test if the exit is not noticed.
            exit_code = await asyncio.wait_for(
                self._run_simple(
                    "--allow-temporary-package-server",
                    no_build=True,
                    recorder=recorder,
                ),
                timeout=5.0,
            )

        self.assertEqual(exit_code, 1)
        self.assertTrue(emu_started)
        self.assertTrue(emu_stopped)
        self.assertLessEqual(repo_list_calls, 1)
        errors = await self._errors(recorder)
        self.assertTrue(
            any(
                "code 1" in err and "all_package_manifests.list" in err
                for err in errors
            ),
            f"Expected package server stderr in errors, got: {errors}",
        )

    async def test_preflight_and_device_environment_gating(self) -> None:
        """Test --no-preflight, present package server wait skipping, and DeviceEnvironment gating."""
        cmd_mock = self._mock_run_command(0)
        self._mock_has_tests_in_base([])
        m_active = mock.AsyncMock(return_value=True)
        m_bind = mock.AsyncMock()
        m_pkg = mock.AsyncMock(return_value=True)
        m_wait = mock.AsyncMock(return_value=True)
        for obj, attr, val in (
            (main.AsyncMain, "_has_active_device", m_active),
            (main.AsyncMain, "_bind_to_active_device", m_bind),
            (main, "has_package_server_connected_to_device", m_pkg),
            (main.AsyncMain, "_wait_for_repository_registration", m_wait),
        ):
            self._start_patch(obj, attr, val)
        rc = await self._run_simple("--device", "--no-preflight", no_build=True)
        self.assertEqual(rc, 0)
        m_active.assert_not_awaited()
        m_bind.assert_not_awaited()
        m_pkg.assert_awaited_once()
        m_wait.assert_not_awaited()
        self.assertIsSubset(
            {self._fx("ffx", "test", "run")},
            self._make_call_args_prefix_set(cmd_mock.call_args_list),
        )
        self.assertEqual(await self._run_simple("--device", no_build=True), 0)
        m_wait.assert_not_awaited()

        self._setup_device_defaults()
        m_dev = self._mock_get_device_environment(
            environment.DeviceEnvironment(
                environment.NetworkAddress("localhost", 8080), "foo", "/foo.key"
            )
        )
        for flag, calls in (("--host", 0), ("--device", 1), ("--only-e2e", 1)):
            m_dev.reset_mock()
            self.assertEqual(await self._run_simple(flag, no_build=True), 0)
            self.assertEqual(m_dev.await_count, calls)

    # --- Family 15: Pre-Resolution, Worker Starvation, Plain-Text Manifest, Duration & is_host ---

    async def test_package_resolution_timeout_secs_used_for_pre_resolution(
        self,
    ) -> None:
        """Test package_resolution_timeout_secs drives pre-resolution outside test timeout."""
        patch = {
            "os": "linux",
            "path": "foo_test_wrapper.sh",
            "timeout_secs": 30,
            "package_resolution_timeout_secs": 660,
        }
        self._edit_out_json(
            "tests.json",
            lambda rows: [
                r["test"].update(patch)
                for r in rows
                if r["test"].get("package_url")
            ],
        )
        cmd_mock = self._mock_run_command(0)
        self._setup_device_defaults()
        self._mock_get_device_environment(
            environment.DeviceEnvironment(
                environment.NetworkAddress("127.0.0.1", 8022),
                "fuchsia-target",
                "/foo.key",
            )
        )
        self.assertEqual(await self._run_simple("--device", no_build=True), 0)
        calls = cmd_mock.call_args_list
        resolves = [(i, c) for i, c in enumerate(calls) if "resolve" in c.args]
        wrappers = [
            (i, c)
            for i, c in enumerate(calls)
            if c.args and c.args[0].endswith("foo_test_wrapper.sh")
        ]
        self.assertEqual((len(resolves), len(wrappers)), (1, 1))
        self.assertLess(resolves[0][0], wrappers[0][0])
        res_call, wrap_call = resolves[0][1], wrappers[0][1]
        exp_resolve = self._fx(
            "ffx",
            "target",
            "package",
            "resolve",
            "fuchsia-pkg://fuchsia.com/foo-test",
        )
        self.assertSequenceEqual(res_call.args, exp_resolve)
        self.assertEqual(res_call.kwargs["timeout"], 660)
        self.assertEqual(
            res_call.kwargs["env"], {"FUCHSIA_DEVICE_ADDR": "127.0.0.1:8022"}
        )
        self.assertIn("--timeout=30", wrap_call.args)
        self.assertEqual(wrap_call.kwargs["timeout"], 45.0)

    @parameterized.expand(
        (
            ("launch_error_none", None, None, "failed to run command"),
            (
                "nonzero_exit",
                _make_cmd_output(1, stderr="NotFound\n"),
                1,
                "exit code 1",
            ),
        )
    )
    async def test_package_resolution_failure_records_message_in_events_and_summary(
        self,
        _name: str,
        resolve_output: command.CommandOutput | None,
        expected_exit_code: int | None,
        expected_substring: str,
    ) -> None:
        """Test package resolution failures propagate into events and summary.json."""

        async def handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput | None:
            return (
                resolve_output if "resolve" in cmd_args else _make_cmd_output(0)
            )

        self._mock_run_command(0).side_effect = handler
        self._setup_device_defaults()
        sp = os.path.join(self.out_dir, "summary.json")
        rec = event.EventRecorder()
        rc = await self._run_simple(
            "--device", "--summary-json", sp, no_build=True, recorder=rec
        )
        self.assertEqual(rc, 1)
        ended = await _collect_suite_ended(rec)
        self.assertEqual(len(ended), 1)
        self.assertEqual(ended[0].status, event.TestSuiteStatus.FAILED)
        assert ended[0].message is not None
        self.assertIn(expected_substring, ended[0].message)
        ts = _read_json(sp)["tests"][0]
        self.assertEqual(ts["outcome"], "FAILED")
        self.assertEqual(ts.get("exit_code"), expected_exit_code)
        self.assertIn(expected_substring, ts["message"])

    @parameterized.expand((("sigterm_minus_15", -15), ("zero_on_abort", 0)))
    async def test_package_resolution_abort_under_fail_records_aborted_without_output(
        self, _name: str, resolve_rc: int
    ) -> None:
        """Test aborting package resolution under --fail records ABORTED with exit_code=None."""
        foo_started = asyncio.Event()

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            cmd = " ".join(str(a) for a in cmd_args)
            if "resolve" in cmd_args and "foo-test" in cmd:
                sig = kwargs.get("abort_signal")
                assert isinstance(sig, asyncio.Event)
                foo_started.set()
                await sig.wait()
                return _make_cmd_output(resolve_rc, stdout="must not leak")
            if "bar_test" in cmd:
                await foo_started.wait()
                return _make_cmd_output(1, stdout="bar_test failed")
            return _make_cmd_output(0)

        cmd_mock = self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults()
        sp = os.path.join(self.out_dir, "summary.json")
        rc = await self._run_simple(
            "--fail", "--parallel", "2", "--summary-json", sp, no_build=True
        )
        self.assertEqual(rc, 1)
        foo = {t["name"]: t for t in _read_json(sp)["tests"]}[_FOO_PKG_URL]
        self.assertEqual(foo["outcome"], "ABORTED")
        self.assertEqual(
            foo["message"], "Test suite aborted due to another failure"
        )
        self.assertNotIn("exit_code", foo)
        self.assertNotIn("stdout_log_path", foo)
        ran_test = [
            c
            for c in cmd_mock.call_args_list
            if "test" in c.args and "run" in c.args
        ]
        self.assertSequenceEqual(ran_test, ())

    async def test_multi_component_package_coalesces_pre_resolution_in_parallel(
        self,
    ) -> None:
        """Test concurrent hermetic components in the same package share one resolve call (0 sleep)."""
        comps = (
            ("fuchsia-pkg://fuchsia.com/foo-test#meta/comp_a.cm", "comp_a"),
            ("fuchsia-pkg://fuchsia.com/foo-test#meta/comp_b.cm", "comp_b"),
        )
        rows = [
            _make_bazel_test_json(
                u,
                f"//src/sys:{s}",
                path=f"{s}.sh",
                package_url=u,
                device_type="AEMU",
            )
            for u, s in comps
        ]
        _write_json(os.path.join(self.out_dir, "tests.json"), rows)
        tl = _read_json(self.test_list_input)
        tl["data"] = [
            {
                "name": u,
                "labels": [f"//src/sys:{s}"],
                "tags": [{"key": "hermetic", "value": "true"}],
                "execution": {"component_url": u},
            }
            for u, s in comps
        ]
        self.test_list_input = os.path.join(
            self.out_dir, "custom-test-list.json"
        )
        _write_json(self.test_list_input, tl)

        join_count, both_joined = 0, asyncio.Event()
        orig_resolve = execution.PackageResolutionCache.resolve

        async def spy_resolve(
            cache: execution.PackageResolutionCache,
            *a: Any,
            **kw: Any,
        ) -> Any:
            nonlocal join_count
            join_count += 1
            if join_count == 2:
                both_joined.set()
            return await orig_resolve(cache, *a, **kw)

        async def handler(*a: Any, **_kw: Any) -> command.CommandOutput:
            if "resolve" in a:
                await asyncio.wait_for(both_joined.wait(), timeout=2.0)
            return _make_cmd_output(0)

        cmd_mock = self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults()
        with mock.patch.object(
            execution.PackageResolutionCache, "resolve", spy_resolve
        ):
            rc = await self._run_simple(
                "--device", "--parallel", "2", no_build=True
            )
        self.assertEqual(rc, 0)
        calls = cmd_mock.call_args_list
        self.assertEqual(sum("resolve" in c.args for c in calls), 1)
        ran_comps = sum(
            bool(c.args) and c.args[0].endswith(("comp_a.sh", "comp_b.sh"))
            for c in calls
        )
        self.assertEqual(ran_comps, 2)

    async def test_non_hermetic_test_worker_not_starved_when_hermetic_queue_empty(
        self,
    ) -> None:
        """Test worker tasks stay alive while non-hermetic tests are executing/queued."""
        app = self._make_app(
            ("--parallel", "4"), exec_env=self._make_mock_exec_env()
        )
        selections = _make_selections(
            [
                _make_test(name="non_hermetic_1", os_name="fuchsia", path=None),
                _make_test(name="non_hermetic_2", os_name="fuchsia", path=None),
            ]
        )
        workers_alive: list[int] = []

        async def dispatch_run(
            *_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            if not workers_alive:
                for _ in range(5):
                    await asyncio.sleep(0)
                workers_alive.append(
                    sum(
                        "test_executor" in getattr(t.get_coro(), "__name__", "")
                        and not t.done()
                        for t in asyncio.all_tasks()
                    )
                )
            return _make_cmd_output(0)

        with self._patch_test_exec(
            run_mock=mock.AsyncMock(side_effect=dispatch_run)
        ):
            self.assertTrue(await app._run_all_tests(selections))
        self.assertSequenceEqual(workers_alive, (4,))

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_publish_packages_reads_plain_text_manifest_after_json_decode_error(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test plain-text package_manifests_from_metadata.list fallback after JSONDecodeError."""
        out_dir = os.path.join(self.tmp_dir.name, "plain_out")
        _write_text(
            os.path.join(out_dir, "package_manifests_from_metadata.list"),
            "pkg1/package_manifest.json\npkg2/package_manifest.json\n",
        )
        app = self._make_app(
            (), exec_env=self._make_mock_exec_env(out_dir=out_dir)
        )
        mock_run_cmd.return_value = _make_cmd_output(0)
        written: list[str] = []
        orig_dump = json.dump

        def spy_dump(obj: Any, fp: Any, *a: Any, **kw: Any) -> None:
            if isinstance(obj, dict) and "content" in obj:
                written.extend(obj["content"].get("manifests", []))
            orig_dump(obj, fp, *a, **kw)

        with mock.patch.object(main, "json", wraps=json) as mock_json:
            mock_json.JSONDecodeError = json.JSONDecodeError
            mock_json.dump.side_effect = spy_dump
            await app._publish_packages(event.Id(1))
        self.assertIn("pkg1/package_manifest.json", written)
        self.assertIn("pkg2/package_manifest.json", written)

    async def test_summary_records_actual_test_duration(self) -> None:
        """Test test_worker records execution duration via deterministic monotonic clock."""
        app = self._make_app(
            ("--parallel", "1"), exec_env=self._make_mock_exec_env()
        )
        clock = [time.monotonic()]

        async def fake_run(
            *_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            clock[0] += 0.05
            return _make_cmd_output(0)

        with (
            mock.patch.object(main, "time", wraps=time) as mock_time,
            self._patch_test_exec(
                run_mock=mock.AsyncMock(side_effect=fake_run)
            ),
        ):
            mock_time.monotonic.side_effect = lambda: clock[0]
            await app._run_all_tests(
                _make_selections(
                    [_make_test(name="dur_test", is_hermetic=True)]
                )
            )
        duration = app._summary.tests[0].duration_seconds
        assert duration is not None
        self.assertAlmostEqual(duration, 0.05)

    async def test_is_host_flag_and_parallel_host_execution(self) -> None:
        """Test host tests run in parallel with is_host=True while device tests emit is_host=False."""
        bar_started, baz_started = asyncio.Event(), asyncio.Event()

        async def command_handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            cmd = " ".join(str(a) for a in cmd_args)
            if "bar_test" in cmd:
                bar_started.set()
                await asyncio.wait_for(baz_started.wait(), timeout=2.0)
            elif "baz_test" in cmd:
                baz_started.set()
                await asyncio.wait_for(bar_started.wait(), timeout=2.0)
            return _make_cmd_output(0)

        self._mock_run_command(0, async_handler=command_handler)
        self._setup_device_defaults()
        recorder = event.EventRecorder()
        self.assertEqual(
            await self._run_simple("--host", no_build=True, recorder=recorder),
            0,
        )
        started = {
            e.payload.test_suite_started.name: (
                e.payload.test_suite_started.hermetic,
                e.payload.test_suite_started.is_host,
            )
            for e in await _collect_events(recorder)
            if e.payload is not None
            and e.payload.test_suite_started is not None
        }
        self.assertEqual(started.get("host_x64/bar_test"), (False, True))
        self.assertEqual(started.get("host_x64/baz_test"), (False, True))

        rec2 = event.EventRecorder()
        rec2.emit_init()
        app = self._make_app(
            ("--parallel", "1"),
            recorder=rec2,
            exec_env=self._make_mock_exec_env(),
        )
        nh_url = "fuchsia-pkg://fuchsia.com/pkg#meta/non_hermetic.cm"
        sel = _make_selections(
            [_make_test("host_x64/my_host_test"), _make_device_test(nh_url)]
        )
        with self._patch_test_exec():
            self.assertTrue(await app._run_all_tests(sel))
            rec2.emit_end()
        got = [
            e.payload.test_suite_started
            for e in await _collect_events(rec2)
            if e.payload and e.payload.test_suite_started
        ]
        self.assertSequenceEqual(
            got,
            (
                event.TestSuiteStartedPayload(
                    nh_url, hermetic=False, is_host=False
                ),
                event.TestSuiteStartedPayload(
                    "host_x64/my_host_test", hermetic=False, is_host=True
                ),
            ),
        )

    # --- Main Lifecycle and Stream Purity Regression Suites ---

    @parameterized.expand(
        [
            ("show_affected_tests", "--show-affected-tests"),
            ("empty_run_affected_tests", "--run-affected-tests"),
        ]
    )
    async def test_affected_tests_emits_end_and_drains_promptly(
        self, _name: str, flag: str
    ) -> None:
        """Verify affected-tests exits emit_end and drain promptly without 5s hang."""
        recorder = event.EventRecorder()
        stderr = io.StringIO()
        with (
            mock.patch.object(
                find_affected, "show_affected_tests", autospec=True
            ),
            mock.patch.object(
                find_affected,
                "get_affected_targets",
                autospec=True,
                return_value=[],
            ),
            contextlib.redirect_stderr(stderr),
        ):
            ret = await asyncio.wait_for(
                self._run_simple(flag, recorder=recorder), timeout=2.0
            )
        self.assertEqual(ret, 0)
        self.assertNotIn("Waiting for tasks to complete", stderr.getvalue())
        await self._assert_global_end_emitted(recorder)

    @parameterized.expand(
        [
            ("invalid_flags", ("--parallel", "0"), False, False, 1),
            ("dry_run", ("--dry",), False, False, 0),
            ("show_affected", ("--show-affected-tests",), False, False, 0),
            ("empty_affected", ("--run-affected-tests",), False, False, 0),
            ("non_empty_outdir", ("--no-timestamp-artifacts",), True, False, 1),
            ("missing_fuchsia_dir", (), False, True, 1),
        ]
    )
    async def test_immediate_exit_task_cancelled_on_early_returns(
        self,
        _name: str,
        extra_flags: Sequence[str],
        use_non_empty_outdir: bool,
        unset_fuchsia_dir: bool,
        expected_rc: int,
    ) -> None:
        """Verify _immediate_exit_task is always cancelled and awaited on early returns."""
        extra = list(extra_flags)
        if use_non_empty_outdir:
            non_empty = os.path.join(self.tmp_dir.name, "non_empty_out")
            _write_text(os.path.join(non_empty, "existing.txt"), "data")
            extra.extend(["--outdir", non_empty])
        env_ctx: contextlib.AbstractContextManager[Any] = (
            mock.patch.dict(os.environ, {}, clear=True)
            if unset_fuchsia_dir
            else contextlib.nullcontext()
        )
        with (
            env_ctx,
            mock.patch.object(
                find_affected, "show_affected_tests", autospec=True
            ),
            mock.patch.object(
                find_affected,
                "get_affected_targets",
                autospec=True,
                return_value=[],
            ),
        ):
            self.assertEqual(await self._run_simple(*extra), expected_rc)
        self.assertSequenceEqual(
            tuple(
                t
                for t in asyncio.all_tasks()
                if "immediate_exit_handler"
                in getattr(t.get_coro(), "__name__", "")
                and not t.done()
            ),
            (),
        )

    @mock.patch.object(termout, "is_valid", autospec=True, return_value=False)
    async def test_json_and_log_to_stdout_stream_purity(
        self, _termout_mock: mock.Mock
    ) -> None:
        """Verify --json, --logpath -, and --summary-to-stdout emit pure JSON streams."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        nbh = ("--no-build", "--host")
        cases: Sequence[tuple[str, Sequence[str], bool]] = (
            ("log_to_stdout", ("--logpath", "-"), False),
            ("json_host_run", ("--json", *nbh), False),
            ("json_dry_run", ("--json", "--dry"), False),
            ("summary_to_stdout", ("--summary-to-stdout", *nbh), False),
            ("json_agent", ("--json", "--agent-output", *nbh), True),
            ("log_agent", ("--logpath", "-", "--agent-output", *nbh), True),
            ("json_sum", ("--json", "--summary-to-stdout", *nbh), False),
            ("log_sum", ("--logpath", "-", "--summary-to-stdout", *nbh), False),
        )
        for case_name, cli_args, expect_agent_summary in cases:
            with self.subTest(case=case_name):
                before = set(os.listdir(self.tmp_dir.name))
                output = _FakeStdout()
                with contextlib.redirect_stdout(output):
                    self.assertEqual(await self._run_main(*cli_args), 0)
                raw = output.getvalue()
                self.assertNotIn("Welcome to fx test", raw)
                self.assertNotIn("# Test Run:", raw)
                lines = [line for line in raw.splitlines() if line.strip()]
                self.assertGreater(len(lines), 0)
                if "--json" in cli_args or "--logpath" in cli_args:
                    parsed = [json.loads(line) for line in lines]
                    self.assertTrue(parsed[-1].get("ending"))
                else:
                    self.assertEqual(json.loads(raw)["outcome"], "PASSED")
                if expect_agent_summary:
                    new_dirs = [
                        d
                        for d in set(os.listdir(self.tmp_dir.name)) - before
                        if d.startswith("fx_agent_test_")
                    ]
                    self.assertEqual(len(new_dirs), 1)
                    self.assertTrue(
                        os.path.isfile(
                            os.path.join(
                                self.tmp_dir.name, new_dirs[0], "summary.json"
                            )
                        )
                    )

        unval_summary = os.path.join(self.tmp_dir.name, "unval.json")
        for unval_args in (
            ("--json", "--agent-output", "--summary-json", unval_summary),
            ("--json", "--summary-to-stdout"),
        ):
            unval_out = _FakeStdout()
            with contextlib.redirect_stdout(unval_out):
                self._make_app(unval_args, validate_flags=False)._emit_summary()
            self.assertEqual(unval_out.getvalue(), "")
        self.assertTrue(os.path.isfile(unval_summary))

    async def test_agent_output_lazy_dir_preserves_summary_json_and_unique_logs(
        self,
    ) -> None:
        """Verify lazy TMPDIR agent dir, explicit --summary-json preserved, and truncated collision-free logs."""
        for cli in (
            ("--agent-output", "--dry"),
            ("--agent-output", "--parallel", "0"),
        ):
            await self._run_simple(*cli)
            self.assertSequenceEqual(
                tuple(
                    d
                    for d in os.listdir(self.tmp_dir.name)
                    if d.startswith("fx_agent_test_")
                ),
                (),
            )

        long_prefix = "host_x64/" + "a" * 240
        specs = (
            ("host_x64/foo-bar", "host_x64/foo-bar", "DASH_OUT", "DASH_ERR"),
            ("host_x64/foo_bar", "host_x64/foo_bar", "UNDER_OUT", "UNDER_ERR"),
            (f"{long_prefix}_one", "host_x64/long_one", "LONG_A", "LONG_EA"),
            (f"{long_prefix}_two", "host_x64/long_two", "LONG_B", "LONG_EB"),
        )
        explicit_summary = os.path.join(
            self.tmp_dir.name, "custom_dir", "explicit_summary.json"
        )

        async def cmd_handler(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            cmd = " ".join(str(a) for a in cmd_args)
            for _name, path, out, err in specs:
                if os.path.basename(path) in cmd:
                    return _make_cmd_output(0, stdout=out, stderr=err)
            return _make_cmd_output(0)

        self._mock_run_command(0, async_handler=cmd_handler)
        self._mock_select_tests(
            [_make_test(name=n, path=p) for n, p, _, _ in specs],
            mock_test_list=True,
        )
        with contextlib.redirect_stdout(_FakeStdout()):
            ret = await self._run_simple(
                "--host",
                "--agent-output",
                "--summary-json",
                explicit_summary,
                no_build=True,
            )
        self.assertEqual(ret, 0)
        doc = _read_json(explicit_summary)
        self.assertEqual(doc["outcome"], "PASSED")
        self.assertEqual(doc["summary_path"], os.path.abspath(explicit_summary))
        by_name = {t["name"]: t for t in doc["tests"]}
        seen_paths: set[str] = set()
        for name, _path, expected_out, expected_err in specs:
            stdout_log = by_name[name]["stdout_log_path"]
            stderr_log = by_name[name]["stderr_log_path"]
            for log_path, expected in (
                (stdout_log, expected_out),
                (stderr_log, expected_err),
            ):
                self.assertTrue(os.path.isfile(log_path))
                self.assertTrue(log_path.startswith(self.tmp_dir.name))
                self.assertLessEqual(
                    len(os.path.basename(log_path).encode("utf-8")), 255
                )
                self.assertEqual(_read_text(log_path), expected)
                seen_paths.add(log_path)
        self.assertEqual(len(seen_paths), len(specs) * 2)

        # EnvironmentError with --agent-output alone must still emit an ERROR summary.
        before_agent_dirs = {
            d
            for d in os.listdir(self.tmp_dir.name)
            if d.startswith("fx_agent_test_")
        }
        env_err_stdout = _FakeStdout()
        with (
            mock.patch.object(
                environment.ExecutionEnvironment,
                "initialize_from_args",
                autospec=True,
                side_effect=environment.EnvironmentError("missing build dir"),
            ),
            contextlib.redirect_stdout(env_err_stdout),
        ):
            err_ret = await self._run_simple("--agent-output")
        self.assertEqual(err_ret, 1)
        self.assertIn("missing build dir", env_err_stdout.getvalue())
        new_agent_dirs = sorted(
            {
                d
                for d in os.listdir(self.tmp_dir.name)
                if d.startswith("fx_agent_test_")
            }
            - before_agent_dirs
        )
        self.assertEqual(len(new_agent_dirs), 1)
        err_doc = _read_json(
            os.path.join(self.tmp_dir.name, new_agent_dirs[0], "summary.json")
        )
        self.assertEqual(err_doc["outcome"], "ERROR")
        self.assertIn("missing build dir", err_doc["error"])

    @mock.patch.object(main, "do_replay_log", autospec=True, return_value=0)
    async def test_replay_mode_with_config_file_does_not_emit_parse_flags(
        self, _mock_replay: mock.AsyncMock
    ) -> None:
        """Verify replay_mode with loaded config emits zero load_config / parse_flags events."""
        recorder = event.EventRecorder()
        loaded_cfg = config.ConfigFile(
            path="/fake/.fxtestrc",
            default_flags=args.parse_args(["--simple"]),
            command_line=["--simple"],
        )
        self.assertEqual(
            await self._run_simple(
                "-pr",
                "replay",
                recorder=recorder,
                config_file=loaded_cfg,
                replay_mode=True,
            ),
            0,
        )
        recorder.end()
        self.assertFalse(
            any(
                e.payload is not None
                and (
                    e.payload.load_config is not None
                    or e.payload.parse_flags is not None
                )
                for e in await _collect_events(recorder)
            )
        )

    @parameterized.expand(
        [
            ("tests_json", "tests_json"),
            ("test_list", "test_list"),
            ("delivery_blob", "delivery_blob"),
            ("base_packages", "base_packages"),
        ]
    )
    async def test_file_parsing_spans_closed_on_exception(
        self, _name: str, target_kind: str
    ) -> None:
        """Verify every started file-parsing span is closed with error on bad schema/JSON/UTF-8."""
        payloads: Sequence[tuple[str, bytes | None, type[Exception]]] = (
            (
                ("data_parse_error", None, dataparse.DataParseError),
                ("invalid_utf8", b"\xff\xfe", UnicodeDecodeError),
            )
            if target_kind == "tests_json"
            else (
                ("corrupt_json", b"{corrupt", json.JSONDecodeError),
                ("invalid_utf8", b"\xff\xfe", UnicodeDecodeError),
            )
        )
        file_map = {
            "tests_json": "tests.json",
            "delivery_blob": "delivery_blob_config.json",
            "base_packages": "base_packages.list",
        }
        if target_kind == "test_list":
            self._generate_test_list_patch.stop()
        for label, raw_bytes, expected_exc in payloads:
            with self.subTest(mode=label):
                recorder = event.EventRecorder()
                app = self._make_app(recorder=recorder)
                if target_kind == "tests_json" and raw_bytes is None:
                    with (
                        mock.patch.object(
                            tests_json_file.TestEntry,
                            "from_file",
                            autospec=True,
                            side_effect=dataparse.DataParseError("bad schema"),
                        ),
                        self.assertRaises(expected_exc),
                    ):
                        await app._load_test_list()
                elif target_kind == "test_list":
                    assert raw_bytes is not None

                    async def write_corrupt(
                        *cmd_args: Any,
                        _raw: bytes = raw_bytes,
                        **_kwargs: Any,
                    ) -> command.CommandOutput:
                        _write_bytes(
                            cmd_args[list(cmd_args).index("--output") + 1], _raw
                        )
                        return _make_cmd_output(0)

                    with (
                        mock.patch.object(
                            execution,
                            "run_command",
                            autospec=True,
                            side_effect=write_corrupt,
                        ),
                        self.assertRaises(expected_exc),
                    ):
                        await app._generate_test_list()
                else:
                    assert raw_bytes is not None
                    _write_bytes(
                        os.path.join(self.out_dir, file_map[target_kind]),
                        raw_bytes,
                    )
                    with self.assertRaises(expected_exc):
                        if target_kind == "tests_json":
                            await app._load_test_list()
                        elif target_kind == "delivery_blob":
                            app._read_delivery_blob_type()
                        else:
                            app._has_tests_in_base(_make_selections())
                recorder.emit_end()
                await self._assert_single_span_ended(
                    recorder, "parsing_file", expect_error=True
                )

    async def test_run_commands_in_parallel_concurrency_ordering_and_exception(
        self,
    ) -> None:
        """Verify run_commands_in_parallel validates bounds, caps concurrency, preserves order, cancels siblings, and ends parent."""
        recorder = event.EventRecorder()
        for bad_max in (0, -2):
            with self.assertRaises(ValueError):
                await main.run_commands_in_parallel(
                    [["cmd"]],
                    "invalid",
                    recorder=recorder,
                    maximum_parallel=bad_max,
                )

        active, peak = 0, 0
        yields = {"c0": 5, "c1": 2, "c2": 4, "c3": 1}
        completion_order: list[str] = []

        async def capped_cmd(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            nonlocal active, peak
            name = str(cmd_args[0])
            active += 1
            peak = max(peak, active)
            for _ in range(yields[name]):
                await asyncio.sleep(0)
            completion_order.append(name)
            active -= 1
            return _make_cmd_output(0, stdout=name)

        rec_ok = event.EventRecorder()
        with mock.patch.object(
            execution, "run_command", autospec=True, side_effect=capped_cmd
        ):
            results = await main.run_commands_in_parallel(
                [["c0"], ["c1"], ["c2"], ["c3"]],
                "cap_group",
                recorder=rec_ok,
                maximum_parallel=2,
            )
        rec_ok.emit_end()
        self.assertEqual(peak, 2)
        self.assertSequenceEqual(completion_order, ("c1", "c0", "c3", "c2"))
        self.assertSequenceEqual(
            [r.stdout if r is not None else None for r in results],
            ("c0", "c1", "c2", "c3"),
        )

        sibling_started = asyncio.Event()
        sibling_cancelled = False

        async def failing_cmd(
            *cmd_args: Any, **_kwargs: Any
        ) -> command.CommandOutput:
            nonlocal sibling_cancelled
            if cmd_args[0] == "slow":
                sibling_started.set()
                try:
                    await asyncio.Event().wait()
                except asyncio.CancelledError:
                    sibling_cancelled = True
                    raise
            await asyncio.wait_for(sibling_started.wait(), timeout=2.0)
            raise RuntimeError("boom")

        rec_err = event.EventRecorder()
        with (
            mock.patch.object(
                execution, "run_command", autospec=True, side_effect=failing_cmd
            ),
            self.assertRaisesRegex(RuntimeError, "boom"),
        ):
            await main.run_commands_in_parallel(
                [["slow"], ["boom"]], "err_group", recorder=rec_err
            )
        rec_err.emit_end()
        self.assertTrue(sibling_cancelled)

        for rec in (rec_ok, rec_err):
            await self._assert_single_span_ended(rec, "event_group")

    @parameterized.expand(_DEBUGGING_HINT_CASES)
    async def test_debugging_hint_on_failure(
        self, _name: str, case: _HintCase
    ) -> None:
        """Verify real async_main_wrapper emits device-only shell-quoted hints."""
        self._mock_run_command(1)
        self._setup_device_defaults()
        cli_args = ("--simple", "--no-build", *case.flags)
        summary_path = os.path.join(self.tmp_dir.name, f"{_name}_summary.json")
        recorder = event.EventRecorder()
        stdout_buf = _FakeStdout()

        def fake_spawn(*s_args: Any, **_s_kwargs: Any) -> mock.MagicMock:
            asyncio.create_task(s_args[1]())
            proc = mock.MagicMock()
            proc.wait.return_value = 0
            return proc

        env_ctx: contextlib.AbstractContextManager[Any] = (
            mock.patch.dict(os.environ, {"GEMINI_CLI": "1"})
            if case.gemini
            else contextlib.nullcontext()
        )
        with (
            env_ctx,
            mock.patch.object(
                debugger, "spawn", autospec=True, side_effect=fake_spawn
            ),
            contextlib.redirect_stdout(stdout_buf),
        ):
            ret = await self._run_main(
                *cli_args,
                "--summary-json",
                summary_path,
                recorder=recorder,
                explicit_cli_args=cli_args,
            )

        self.assertEqual(ret, 1)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "FAILED")
        self.assertSequenceEqual(
            [(t["name"], t["outcome"]) for t in doc["tests"]],
            ((case.test, "FAILED"),),
        )
        instructions = await _collect_messages(
            recorder, event.MessageLevel.INSTRUCTION
        )
        if case.prefix is None:
            self.assertSequenceEqual(doc.get("hints", ()), ())
            self.assertFalse(any("To debug with" in m for m in instructions))
        else:
            expected_hint = f"{case.prefix} {shlex.join(cli_args)}"
            self.assertIn(expected_hint, doc.get("hints", []))
            self.assertIn(expected_hint, instructions)
            if case.md:
                self.assertIn("## Hints", stdout_buf.getvalue())
                self.assertIn(f"- {expected_hint}", stdout_buf.getvalue())
            else:
                self.assertNotIn("## Hints", stdout_buf.getvalue())

    @mock.patch.object(main, "run_build", autospec=True)
    async def test_do_build_logs_and_summary_on_gn_bazel_and_publish_failures(
        self, mock_build: mock.AsyncMock
    ) -> None:
        """Verify _do_build writes build.log, closes build_id, and handles corrupt publish metadata."""
        bazel_url = "fuchsia-pkg://fuchsia.com/bazel-dev#meta/t.cm"
        dev_test = _make_device_test()

        async def _assert_failed_build(
            app: main.AsyncMain,
            rec: event.EventRecorder,
            entry: test_list_file.Test,
            *,
            check_outcome: bool = False,
        ) -> None:
            self.assertFalse(await app._do_build(_make_selections([entry])))
            rec.emit_end()
            await self._assert_single_span_ended(
                rec, "build_targets", expect_error=True
            )
            assert app._summary.build is not None
            self.assertEqual(app._summary.build.status, "FAILED")
            if check_outcome:
                app._summary.finalize(error="Failed to build.")
                self.assertEqual(app._summary.outcome, "BUILD_FAILED")

        gn_t = _make_test(
            "gn_test", label="//src:gn_test(//build/toolchain/host:x64)"
        )
        bh_t = _make_test("bazel_host", label="@@//src:bazel_host")
        bd_t = _make_device_test(bazel_url, "@@//src:bazel_dev")
        for case_name, test_entry, fail_publish in (
            ("gn_failure", gn_t, False),
            ("bazel_host_failure", bh_t, False),
            ("bazel_device_failure", bd_t, False),
            ("publish_failure", dev_test, True),
        ):
            with self.subTest(case=case_name):
                mock_build.return_value = _make_cmd_output(
                    0 if fail_publish else 1,
                    stdout="BUILD_STDOUT",
                    stderr="BUILD_STDERR",
                )
                nested = os.path.join(
                    self.tmp_dir.name,
                    "not_yet_created",
                    case_name,
                    "summary.json",
                )
                rec = event.EventRecorder()
                app = self._make_app(
                    ("--simple", "--summary-json", nested), recorder=rec
                )
                pub_err = main.AsyncMain._PublishException("publish boom")
                ctx: contextlib.AbstractContextManager[Any] = (
                    mock.patch.object(
                        app,
                        "_publish_packages",
                        autospec=True,
                        side_effect=pub_err,
                    )
                    if fail_publish
                    else contextlib.nullcontext()
                )
                with ctx:
                    await _assert_failed_build(
                        app, rec, test_entry, check_outcome=fail_publish
                    )
                assert app._summary.build is not None
                expected_log = os.path.join(
                    os.path.dirname(nested), "logs", "build.log"
                )
                self.assertEqual(app._summary.build.log_path, expected_log)
                content = _read_text(expected_log)
                self.assertIn("BUILD_STDOUT", content)
                self.assertIn("BUILD_STDERR", content)
                if fail_publish:
                    self.assertEqual(app._summary.build.error, "publish boom")

        mock_build.return_value = _make_cmd_output(0)
        for rel_path, raw_content in (
            ("delivery_blob_config.json", "{corrupt"),
            ("bazel_test_packages.list", "[]"),
            ("package_manifests_from_metadata.list", "[]"),
        ):
            with self.subTest(corrupt_publish_file=rel_path):
                full = os.path.join(self.out_dir, rel_path)
                orig = _read_text(full) if os.path.isfile(full) else None
                _write_text(full, raw_content)
                rec = event.EventRecorder()
                app = self._make_app(recorder=rec)
                try:
                    await _assert_failed_build(
                        app, rec, dev_test, check_outcome=True
                    )
                finally:
                    os.remove(full) if orig is None else _write_text(full, orig)

        rec_exc = event.EventRecorder()
        app_exc = self._make_app(recorder=rec_exc)
        mock_build.side_effect = RuntimeError("build boom")
        with self.assertRaisesRegex(RuntimeError, "build boom"):
            await app_exc._do_build(_make_selections([dev_test]))
        rec_exc.emit_end()
        await self._assert_single_span_ended(
            rec_exc, "build_targets", error_substring="build boom"
        )

    @parameterized.expand(
        [
            ("unredirected_stdout_stays_open", False),
            ("redirected_fifo_closed_and_stdout_restored", True),
        ]
    )
    async def test_run_all_tests_spawns_debugger_with_exec_env_and_preserves_stdout(
        self, _name: str, redirect_fifo: bool
    ) -> None:
        """Verify debugger.spawn receives exec_env, closes redirected FIFO, restores sys.stdout, and avoids FD leaks."""
        app = self._make_app(("--simple", "--break-on-failure"))
        saved_stdout = sys.stdout
        fake_fifo = io.StringIO()
        fifo_closed_before_wait = False
        spawn_kwargs: dict[str, Any] = {}

        def fake_wait() -> int:
            nonlocal fifo_closed_before_wait
            if redirect_fifo:
                fifo_closed_before_wait = fake_fifo.closed
            return 0

        def fake_spawn(*s_args: Any, **s_kwargs: Any) -> mock.MagicMock:
            spawn_kwargs.update(s_kwargs)
            if redirect_fifo:
                sys.stdout = fake_fifo
            asyncio.create_task(s_args[1]())
            proc = mock.MagicMock()
            proc.wait.side_effect = fake_wait
            return proc

        sel = _make_selections([_make_device_test()])
        with (
            mock.patch.object(
                debugger, "spawn", autospec=True, side_effect=fake_spawn
            ),
            self._patch_test_exec(cmd_line=("ffx", "test", "run")),
        ):
            self.assertTrue(await app._run_all_tests(sel))
        self.assertIs(spawn_kwargs.get("exec_env"), app._exec_env)
        self.assertIs(sys.stdout, saved_stdout)
        self.assertFalse(saved_stdout.closed)
        if redirect_fifo:
            self.assertTrue(fifo_closed_before_wait)

    async def test_has_tests_in_base_and_post_build_checklist(self) -> None:
        """Test _has_tests_in_base lookup (0/1/2+/missing) and corrupt base_packages.list in checklist."""
        sel = _make_selections(
            [
                _make_device_test(
                    f"fuchsia-pkg://fuchsia.com/pkg-{k}#meta/{k}.cm"
                )
                for k in ("a", "b")
            ]
        )
        base_file = os.path.join(self.out_dir, "base_packages.list")
        if os.path.exists(base_file):
            os.remove(base_file)
        self.assertFalse(self._make_app()._has_tests_in_base(sel))

        for base_names, expected, substring in (
            (["other"], False, None),
            (["pkg-a"], True, "1 test is in base: pkg-a"),
            (["pkg-a", "pkg-b"], True, "2 tests are in base, including"),
        ):
            self._mock_has_tests_in_base(base_names)
            rec = event.EventRecorder()
            self.assertEqual(
                self._make_app(recorder=rec)._has_tests_in_base(sel), expected
            )
            rec.emit_end()
            if substring is not None:
                await self._assert_message(
                    rec, substring, level=event.MessageLevel.INFO
                )

        for raw in (b"NOT VALID JSON", b"\xff\xfe"):
            _write_bytes(base_file, raw)
            rec = event.EventRecorder()
            ok = await self._make_app(recorder=rec)._post_build_checklist(
                sel, event.Id(1)
            )
            self.assertFalse(ok)
            rec.emit_end()
            await self._assert_single_span_ended(
                rec, "parsing_file", expect_error=True
            )

    async def test_enumerate_test_cases_calls_command_line_once_per_test(
        self,
    ) -> None:
        """Test _enumerate_test_cases calls enumerate_cases_command_line once per test."""
        recorder = event.EventRecorder()
        app = self._make_app(recorder=recorder)
        enumerable = _make_test(
            name="host_x64/enum_test",
            list_cases_argument="list_host_python_unittests",
        )
        non_enumerable = _make_test(name="host_x64/plain_test")
        orig_method = execution.TestExecution.enumerate_cases_command_line
        counts: dict[str, int] = {}

        def spy_cmd_line(inst: execution.TestExecution) -> list[str] | None:
            counts[inst.name()] = counts.get(inst.name(), 0) + 1
            return orig_method(inst)

        with (
            mock.patch.object(
                execution.TestExecution,
                "enumerate_cases_command_line",
                autospec=True,
                side_effect=spy_cmd_line,
            ),
            mock.patch.object(
                execution.TestExecution,
                "enumerate_test_cases",
                autospec=True,
                return_value=_make_cmd_output(0, stdout="c1\n"),
            ),
        ):
            self.assertEqual(
                await app._enumerate_test_cases(
                    _make_selections([enumerable, non_enumerable])
                ),
                0,
            )
        recorder.emit_end()
        self.assertEqual(
            counts, {"host_x64/enum_test": 1, "host_x64/plain_test": 1}
        )
        await self._assert_message(
            recorder,
            "1 tests do not support enumeration",
            level=event.MessageLevel.INFO,
        )

    async def test_do_replay_log_empty_invalid_header_and_output_override(
        self,
    ) -> None:
        """Test do_replay_log empty log, invalid header ID, and --output override."""
        td = self.tmp_dir.name
        bad_evt = json.dumps(
            event.serialize_event(event.Event(id=event.Id(99), timestamp=0.1))
        )
        for fname, content, expected_err in (
            ("empty.json.gz", "", "Log file was empty"),
            ("bad.json.gz", bad_evt + "\n", "Invalid log file"),
        ):
            p = os.path.join(td, fname)
            with gzip.open(p, "wt", encoding="utf-8") as f:
                f.write(content)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                rc = await main.do_replay_log(
                    args.parse_args(["--simple", "--logpath", p]),
                    asyncio.Event(),
                )
            self.assertEqual(rc, 1)
            self.assertIn(expected_err, stderr.getvalue())

        valid_log = os.path.join(td, "valid.json.gz")
        await _write_suite_log(
            valid_log,
            (
                (
                    "suite_out",
                    event.TestSuiteStatus.PASSED,
                    "REPLAY_OUTPUT_LINE\n",
                ),
            ),
            print_verbatim=False,
        )
        stdout = _FakeStdout()
        replay_flags = args.parse_args(
            [
                "--simple",
                "--output",
                "--replay-speed",
                "100",
                "--logpath",
                valid_log,
            ]
        )
        with contextlib.redirect_stdout(stdout):
            self.assertEqual(
                await main.do_replay_log(replay_flags, asyncio.Event()), 0
            )
        self.assertIn("REPLAY_OUTPUT_LINE", stdout.getvalue())

    async def test_main_impl_emits_summary_on_device_config_and_data_parse_errors(
        self,
    ) -> None:
        """Verify _main_impl emits ERROR summaries for DataParseError, DeviceConfigError, and --updateifinbase errors."""
        self._mock_run_command(0)
        self._setup_device_defaults()

        async def _assert_err(
            tag: str,
            cli: Sequence[str],
            needle: str,
            rec: event.EventRecorder | None = None,
        ) -> None:
            sp = os.path.join(self.tmp_dir.name, f"{tag}_summary.json")
            self.assertEqual(
                await self._run_simple(
                    *cli, "--summary-json", sp, no_build=True, recorder=rec
                ),
                1,
            )
            doc = _read_json(sp)
            self.assertEqual(doc["outcome"], "ERROR")
            self.assertIn(needle, doc["error"])

        orig_gen_side_effect = self._generate_test_list_mock.side_effect
        self._generate_test_list_mock.side_effect = dataparse.DataParseError(
            "corrupt"
        )
        try:
            await _assert_err("dp", ("--host",), "corrupt")
        finally:
            self._generate_test_list_mock.side_effect = orig_gen_side_effect

        self._get_device_env_mock.side_effect = execution.DeviceConfigError(
            "no ssh addr"
        )
        try:
            await _assert_err("devcfg", ("--only-e2e",), "no ssh addr")
        finally:
            self._get_device_env_mock.side_effect = None

        rec3 = event.EventRecorder()
        _write_text(
            os.path.join(self.out_dir, "base_packages.list"), "{corrupt"
        )
        await _assert_err(
            "base",
            ("--device", "--updateifinbase"),
            "Failed to check base packages",
            rec3,
        )
        await self._assert_error(rec3, "Failed to check base packages")

        rec4 = event.EventRecorder()
        self._mock_has_tests_in_base(["foo-test"])
        with (
            mock.patch.object(
                main,
                "run_build",
                autospec=True,
                side_effect=RuntimeError("update boom"),
            ),
            self.assertRaisesRegex(RuntimeError, "update boom"),
        ):
            await self._run_simple(
                "--device", "--updateifinbase", no_build=True, recorder=rec4
            )
        rec4.emit_end()
        await self._assert_single_span_ended(
            rec4, "build_targets", error_substring="update boom"
        )

    async def test_async_main_wrapper_drain_cancel_and_signal_cleanup(
        self,
    ) -> None:
        """Verify async_main_wrapper cancels/awaits tasks on drain CancelledError and unregisters signals."""
        loop = asyncio.get_running_loop()
        self.assertEqual(await self._run_simple("--dry"), 0)
        self.assertFalse(loop.remove_signal_handler(signal.SIGINT))
        self.assertFalse(loop.remove_signal_handler(signal.SIGTERM))

        bg_started = asyncio.Event()
        bg_cancelled = False
        bg_task_ref: list[asyncio.Task[None]] = []

        async def hang() -> None:
            nonlocal bg_cancelled
            bg_started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                bg_cancelled = True
                raise

        async def fake_main(app_self: main.AsyncMain) -> int:
            bg = asyncio.create_task(hang(), name="drain_cancel_bg")
            bg_task_ref.append(bg)
            app_self._tasks.append(bg)
            return 0

        with mock.patch.object(
            main.AsyncMain, "main", autospec=True, side_effect=fake_main
        ):
            outer = asyncio.create_task(
                main.async_main_wrapper(args.parse_args(["--simple"]))
            )
            await asyncio.wait_for(bg_started.wait(), timeout=2.0)
            drain_started = False
            for _ in range(20):
                if any(
                    t.get_name() == "Drain tasks" for t in asyncio.all_tasks()
                ):
                    drain_started = True
                    break
                await asyncio.sleep(0)
            self.assertTrue(drain_started)
            outer.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(outer, timeout=2.0)

        self.assertTrue(bg_cancelled)
        self.assertTrue(bg_task_ref[0].done())
        self.assertFalse(loop.remove_signal_handler(signal.SIGINT))
        self.assertFalse(loop.remove_signal_handler(signal.SIGTERM))

    async def test_previous_environment_errors_and_style_resolution(
        self,
    ) -> None:
        """Verify all 7 --previous modes handle EnvironmentError cleanly and resolve style/--simple safely."""
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(
                main.do_process_previous(args.parse_args(["-pr", "path"])), 1
            )
        self.assertIn("No log files found", stderr.getvalue())

        bad_env = {"FUCHSIA_DIR": os.path.join(self.tmp_dir.name, "no_fuchsia")}
        with mock.patch.dict(os.environ, bad_env):
            for mode in (
                "path",
                "log",
                "failed-tests",
                "artifact-path",
                "stats",
                "stats-analytics",
            ):
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    self.assertEqual(
                        main.do_process_previous(
                            args.parse_args(["-pr", mode])
                        ),
                        1,
                        f"Expected rc=1 for -pr {mode}",
                    )
                self.assertIn("ERROR:", err.getvalue())
                self.assertIn("FUCHSIA_DIR", err.getvalue())

            for direct_fn in (main.do_print_logs, main.do_print_failed):
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    self.assertEqual(direct_fn(args.parse_args([])), 1)
                self.assertIn("ERROR:", err.getvalue())

            replay_err = io.StringIO()
            with contextlib.redirect_stderr(replay_err):
                replay_rc = await asyncio.wait_for(
                    self._run_main(
                        "-pr", "replay", "--simple", replay_mode=True
                    ),
                    timeout=2.0,
                )
            self.assertEqual(replay_rc, 1)
            self.assertIn("ERROR:", replay_err.getvalue())
            self.assertIn("FUCHSIA_DIR", replay_err.getvalue())

        logpath = os.path.join(self.tmp_dir.name, "failed_style.json.gz")
        await _write_suite_log(
            logpath, (("fail_one", event.TestSuiteStatus.FAILED, "boom"),)
        )
        for bad_cli, expected_flag in (
            (("--simple", "--style"), "--simple"),
            (("--agent-output", "--style"), "--agent-output"),
        ):
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(
                    main.do_print_failed(
                        args.parse_args([*bad_cli, "--logpath", logpath])
                    ),
                    1,
                )
            self.assertIn(
                f"{expected_flag} is incompatible with --style",
                err.getvalue(),
            )

        for cli, tty_valid, expect_ansi in (
            (("--simple",), True, False),
            (("--agent-output",), True, False),
            ((), True, True),
            ((), False, False),
        ):
            out = _FakeStdout()
            with (
                mock.patch.object(
                    termout, "is_valid", autospec=True, return_value=tty_valid
                ),
                contextlib.redirect_stdout(out),
            ):
                self.assertEqual(
                    main.do_print_failed(
                        args.parse_args([*cli, "--logpath", logpath])
                    ),
                    0,
                )
            self.assertEqual("\x1b[" in out.getvalue(), expect_ansi)

        # Preserve tools/devshell/test compatibility: --prev stats-analytics
        # must succeed in a non-TTY even when ~/.fxtestrc sets --status.
        status_defaults = args.parse_args(["--status"])
        analytics_flags = args.parse_args(
            ["-pr", "stats-analytics", "--logpath", logpath],
            defaults=status_defaults,
        )
        analytics_out = _FakeStdout()
        with (
            mock.patch.object(
                termout, "is_valid", autospec=True, return_value=False
            ),
            contextlib.redirect_stdout(analytics_out),
        ):
            self.assertEqual(main.do_process_previous(analytics_flags), 0)
        self.assertIn("sel", json.loads(analytics_out.getvalue()))

    @parameterized.expand(
        [
            ("env_file", "$FUCHSIA_OUT/blocker_file", (), "is not a directory"),
            (
                "env_brace_file_timestamp",
                "${FUCHSIA_OUT}/blocker_file",
                ("--timestamp-artifacts",),
                "is not a directory",
            ),
            (
                "unreadable_dir",
                "$FUCHSIA_OUT/unreadable_dir",
                ("--no-timestamp-artifacts",),
                "Failed to inspect artifact output directory",
            ),
        ]
    )
    async def test_outdir_expanded_file_and_unreadable_dir(
        self,
        name: str,
        outdir_arg: str,
        extra_flags: Sequence[str],
        expected_err: str,
    ) -> None:
        """Verify expanded --outdir pointing to a file or unreadable dir fails cleanly and writes ERROR summary."""
        _write_text(os.path.join(self.out_dir, "blocker_file"), "not a dir")
        unreadable = os.path.join(self.out_dir, "unreadable_dir")
        os.makedirs(unreadable, exist_ok=True)
        real_listdir = os.listdir

        def _guarded_listdir(path: str) -> list[str]:
            if os.path.abspath(path) == os.path.abspath(unreadable):
                raise PermissionError("permission denied")
            return real_listdir(path)

        summary_path = os.path.join(self.tmp_dir.name, f"outdir_{name}.json")
        recorder = event.EventRecorder()
        with mock.patch.object(main, "os", wraps=os) as mock_os:
            mock_os.listdir.side_effect = _guarded_listdir
            rc = await self._run_simple(
                "--host",
                "--outdir",
                outdir_arg,
                *extra_flags,
                "--summary-json",
                summary_path,
                no_build=True,
                recorder=recorder,
            )
        self.assertEqual(rc, 1)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "ERROR")
        self.assertIn(expected_err, doc["error"])
        await self._assert_error(recorder, expected_err)

    async def test_logpath_directory_returns_error_and_emits_summary(
        self,
    ) -> None:
        """Verify --logpath pointing to an existing directory returns 1 cleanly and writes ERROR summary."""
        summary_path = os.path.join(self.tmp_dir.name, "logpath_dir.json")
        recorder = event.EventRecorder()
        rc = await self._run_simple(
            "--host",
            "--logpath",
            self.out_dir,
            "--summary-json",
            summary_path,
            no_build=True,
            recorder=recorder,
        )
        self.assertEqual(rc, 1)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "ERROR")
        self.assertIn("Failed to open log file", doc["error"])
        await self._assert_error(recorder, "Failed to open log file")

    @parameterized.expand(
        (
            ("host_plus_optional_e2e", False, 0),
            ("device_plus_optional_e2e_usb", True, 1),
        )
    )
    async def test_optional_e2e_without_e2e_flag_does_not_abort_on_device_config_error(
        self,
        _name: str,
        include_pure_device: bool,
        expected_probe_calls: int,
    ) -> None:
        """Verify without --e2e, optional E2E tests do not trigger or re-raise DeviceConfigError."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        primary = (
            _make_device_test()
            if include_pure_device
            else _make_test(name="host_x64/bar_test")
        )
        opt_e2e = _make_test(name="host_x64/example_e2e_test", is_e2e=True)
        opt_e2e.build.needs_package_server = False
        self._mock_select_tests([primary, opt_e2e])
        self._get_device_env_mock.reset_mock()
        self._get_device_env_mock.side_effect = execution.DeviceConfigError(
            "no device attached"
        )
        recorder = event.EventRecorder()
        rc = await self._run_simple(
            "--no-preflight", no_build=True, recorder=recorder
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self._get_device_env_mock.await_count, expected_probe_calls
        )
        suite_statuses: dict[str, event.TestSuiteStatus] = {}
        suite_names: dict[event.Id, str] = {}
        async for ev in recorder.iter():
            if ev.payload is None or ev.id is None:
                continue
            if ev.payload.test_suite_started is not None:
                suite_names[ev.id] = ev.payload.test_suite_started.name
            if ev.payload.test_suite_ended is not None and ev.id in suite_names:
                suite_statuses[
                    suite_names[ev.id]
                ] = ev.payload.test_suite_ended.status
        self.assertEqual(
            suite_statuses[primary.name()], event.TestSuiteStatus.PASSED
        )
        self.assertEqual(
            suite_statuses[opt_e2e.name()], event.TestSuiteStatus.SKIPPED
        )

    @parameterized.expand(
        (
            (
                "injects_deduplicated_labels",
                [
                    "//src/sys:bar_test",
                    "//src/sys:baz_test",
                    "//src/sys:bar_test",
                ],
                0,
            ),
            ("add_affected_tests_failure", None, 1),
        )
    )
    async def test_run_affected_tests_non_empty_targets_and_add_failure(
        self,
        _name: str,
        added_labels: list[str] | None,
        expected_rc: int,
    ) -> None:
        """Verify _main_impl injects non-empty affected labels and handles _add_affected_tests None."""
        self._setup_device_defaults()
        target = find_affected.AffectedTarget(
            pure_label="//src/sys:bar_test",
            pb_configs=["core.x64"],
            command="fx test //src/sys:bar_test",
            is_host=True,
        )
        summary_path = os.path.join(self.tmp_dir.name, f"{_name}_summary.json")
        recorder = event.EventRecorder()
        app = self._make_app(
            (
                "--simple",
                "--no-build",
                "--dry",
                "--run-affected-tests",
                "--summary-json",
                summary_path,
                "//src/sys:bar_test",
            ),
            recorder=recorder,
            init_exec_env=False,
            validate_flags=False,
        )
        with (
            mock.patch.object(
                find_affected,
                "get_affected_targets",
                autospec=True,
                return_value=[target],
            ),
            mock.patch.object(
                main.AsyncMain,
                "_add_affected_tests",
                autospec=True,
                return_value=added_labels,
            ),
        ):
            rc = await app._main_impl()
        errors = await _collect_errors(recorder)
        self.assertEqual(rc, expected_rc, f"unexpected errors: {errors}")
        if added_labels is None:
            doc = _read_json(summary_path)
            self.assertEqual(doc["outcome"], "ERROR")
            self.assertIn("Failed to add affected tests", doc["error"])
        else:
            self.assertSequenceEqual(
                app._flags.selection,
                ("//src/sys:bar_test", "//src/sys:baz_test"),
            )

    async def test_async_main_wrapper_external_cancel_propagates_promptly(
        self,
    ) -> None:
        """Verify external cancellation of async_main_wrapper propagates and cancels tasks."""
        entered = asyncio.Event()
        bg_cancelled = asyncio.Event()

        async def bg_worker() -> None:
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                bg_cancelled.set()
                raise

        async def fake_main(self_app: main.AsyncMain) -> int:
            self_app._tasks.append(asyncio.create_task(bg_worker()))
            entered.set()
            await asyncio.Event().wait()
            return 0

        flags = args.parse_args(["--simple", "--no-build"])
        with mock.patch.object(
            main.AsyncMain, "main", autospec=True, side_effect=fake_main
        ):
            outer = asyncio.create_task(
                main.async_main_wrapper(
                    flags,
                    recorder=event.EventRecorder(),
                )
            )
            await asyncio.wait_for(entered.wait(), timeout=1.0)
            outer.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(outer, timeout=1.0)
        await asyncio.wait_for(bg_cancelled.wait(), timeout=1.0)

    async def test_end_execution_race_completes_teardown_and_summary(
        self,
    ) -> None:
        """Verify an exit race before _run_all_tests completes teardown without self-cancelling."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        summary_path = os.path.join(self.tmp_dir.name, "race_summary.json")
        recorder = event.EventRecorder()
        teardown_done = asyncio.Event()

        async def fake_pkg_server(stop_ev: asyncio.Event) -> None:
            await stop_ev.wait()
            await asyncio.sleep(0)
            teardown_done.set()

        orig_generate = self._generate_test_list_mock.side_effect

        async def race_during_generate(
            self_app: main.AsyncMain,
        ) -> dict[str, test_list_file.TestListEntry]:
            stop_ev = asyncio.Event()
            self_app._package_server_event = stop_ev
            self_app._package_server_task = asyncio.create_task(
                fake_pkg_server(stop_ev)
            )
            self_app._end_execution_request_event.set()
            assert orig_generate is not None
            return typing.cast(
                dict[str, test_list_file.TestListEntry],
                await orig_generate(self_app),
            )

        flags = args.parse_args(
            [
                "--simple",
                "--no-build",
                "--no-preflight",
                "--host",
                "--summary-json",
                summary_path,
            ]
        )
        self._generate_test_list_mock.side_effect = race_during_generate
        try:
            rc = await asyncio.wait_for(
                main.async_main_wrapper(flags, recorder=recorder),
                timeout=2.0,
            )
        finally:
            self._generate_test_list_mock.side_effect = orig_generate
        self.assertEqual(rc, 1)
        self.assertTrue(teardown_done.is_set())
        await self._assert_global_end_emitted(recorder)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "ERROR")
        self.assertIn("Execution terminated by user", doc["error"])

    async def test_teardown_resources_errors_do_not_skip_end_execution_summary(
        self,
    ) -> None:
        """Verify teardown errors are guarded and end_execution still emits end and summary."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        summary_path = os.path.join(self.tmp_dir.name, "td_summary.json")
        recorder = event.EventRecorder()
        app = self._make_app(
            (
                "--simple",
                "--no-build",
                "--no-preflight",
                "--host",
                "--summary-json",
                summary_path,
            ),
            recorder=recorder,
            init_exec_env=False,
            validate_flags=False,
        )

        async def failing_pkg_task() -> None:
            raise RuntimeError("pkg stop boom")

        bad_tmp = mock.create_autospec(
            tempfile.TemporaryDirectory, instance=True
        )
        bad_tmp.name = "/tmp/fake_on_demand"
        bad_tmp.cleanup.side_effect = OSError("cleanup boom")

        async def seed_bad_resources(
            self_app: main.AsyncMain,
        ) -> dict[str, test_list_file.TestListEntry]:
            self_app._package_server_event = asyncio.Event()
            self_app._package_server_task = asyncio.create_task(
                failing_pkg_task()
            )
            self_app._on_demand_tests_dir = bad_tmp
            raise ValueError("test list boom")

        orig_generate = self._generate_test_list_mock.side_effect
        self._generate_test_list_mock.side_effect = seed_bad_resources
        try:
            rc = await app._main_impl()
        finally:
            self._generate_test_list_mock.side_effect = orig_generate
        self.assertEqual(rc, 1)
        self.assertIsNone(app._on_demand_tests_dir)
        self.assertIsNone(app._package_server_task)
        await self._assert_global_end_emitted(recorder)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "ERROR")
        self.assertIn("test list boom", doc["error"])

    async def test_agent_log_write_oserror_records_summary_and_keeps_siblings(
        self,
    ) -> None:
        """Verify OSError writing per-test agent logs does not drop results or abort siblings."""
        self._mock_run_command(0)
        self._setup_device_defaults()
        summary_path = os.path.join(self.tmp_dir.name, "agent_err_summary.json")
        recorder = event.EventRecorder()
        app = self._make_app(
            (
                "--simple",
                "--no-build",
                "--host",
                "--agent-output",
                "--summary-json",
                summary_path,
                "--parallel",
                "2",
            ),
            recorder=recorder,
            init_exec_env=False,
            validate_flags=False,
        )
        real_open = open

        def fail_agent_stdout_log(file: Any, *a: Any, **kw: Any) -> Any:
            if isinstance(file, str) and file.endswith(".stdout.log"):
                raise OSError("disk full")
            return real_open(file, *a, **kw)

        with mock.patch.object(
            main, "open", side_effect=fail_agent_stdout_log, create=True
        ):
            rc = await app._main_impl()
        self.assertEqual(rc, 0)
        doc = _read_json(summary_path)
        self.assertEqual(doc["outcome"], "PASSED")
        self.assertGreaterEqual(len(doc["tests"]), 2)
        for entry in doc["tests"]:
            self.assertIsNone(entry.get("stdout_log_path"))
            self.assertIsNone(entry.get("stderr_log_path"))

    async def test_get_target_address_ignores_non_list_addresses(self) -> None:
        """Verify _get_target_address ignores null or non-list addresses without TypeError."""
        app = self._make_app(("--simple",))
        for bad_addresses in (None, "127.0.0.1", 12345):
            payload = json.dumps(
                [{"nodename": "emu-node", "addresses": bad_addresses}]
            )
            with mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                return_value=_make_cmd_output(0, stdout=payload),
            ):
                self.assertIsNone(await app._resolve_target_ip("emu-node"))

    def _create_built_product_bundle(
        self,
        rel_path: str = "obj/products/minimal/product_bundle.x64/product_bundle",
    ) -> str:
        pb_dir = os.path.join(self.out_dir, rel_path)
        os.makedirs(pb_dir, exist_ok=True)
        with open(
            os.path.join(pb_dir, "product_bundle.json"), "w", encoding="utf-8"
        ) as f:
            json.dump({"version": "2"}, f)
        return rel_path

    @staticmethod
    def _make_cmd_out(
        stdout: str = "",
        stderr: str = "",
        return_code: int = 0,
        was_timeout: bool = False,
    ) -> command.CommandOutput:
        return command.CommandOutput(
            stdout=stdout,
            stderr=stderr,
            return_code=return_code,
            runtime=0.01,
            wrapper_return_code=None,
            was_timeout=was_timeout,
        )

    @staticmethod
    def _make_tempdir_mock(name: str) -> mock.MagicMock:
        mock_tempdir = mock.create_autospec(
            tempfile.TemporaryDirectory, instance=True
        )
        mock_tempdir.name = name
        return typing.cast(mock.MagicMock, mock_tempdir)

    async def test_gce_backend_reuses_active_device_and_binds_loopback_serve(
        self,
    ) -> None:
        """Active GCE device skips product-bundle precheck and gce start, while fx serve binds 127.0.0.1."""
        seen_commands: list[tuple[str, ...]] = []

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            str_args = tuple(str(a) for a in cmd_args)
            seen_commands.append(str_args)
            if "serve" in str_args:
                abort_signal = kwargs.get("abort_signal")
                if abort_signal is not None:
                    await abort_signal.wait()
            if "target" in str_args and "list" in str_args:
                return self._make_cmd_out(
                    stdout=json.dumps(
                        [
                            {
                                "nodename": "workspace-gce-1",
                                "rcs_state": "Y",
                                "addresses": [
                                    {"ip": "127.0.0.1", "ssh_port": 41234}
                                ],
                            }
                        ]
                    )
                )
            return self._make_cmd_out()

        self._mock_has_active_device(True)
        self._mock_wait_for_repository_registration(True)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(False)
        self._mock_has_tests_in_base([])

        with mock.patch.dict(os.environ, {}, clear=False):
            ret = await main.async_main_wrapper(
                args.parse_args(
                    [
                        "--simple",
                        "--no-build",
                        "--temporary-target-backend",
                        "gce",
                        "--temporary-target-lifetime",
                        "session",
                    ]
                )
            )
        self.assertEqual(ret, 0)
        self.assertFalse(
            any("gce" in cmd and "start" in cmd for cmd in seen_commands)
        )
        self.assertFalse(any("product.path" in cmd for cmd in seen_commands))
        serve_cmds = [cmd for cmd in seen_commands if "serve" in cmd]
        self.assertEqual(len(serve_cmds), 1)
        self.assertIn("--address", serve_cmds[0])
        self.assertEqual(
            serve_cmds[0][serve_cmds[0].index("--address") + 1], "127.0.0.1"
        )

    @parameterized.expand(
        [
            (
                "active_gce_instance_name_binds_loopback_and_addr",
                "session-gce-vm",
                "GC-SESSION123",
                True,
                "127.0.0.1:41234",
            ),
            (
                "active_gce_guest_nodename_with_serial_binds_loopback_and_addr",
                "fuchsia-4201-0a80-0002",
                "GC-SESSION123",
                True,
                "127.0.0.1:41234",
            ),
            (
                "non_gce_emulator_uses_default_bind",
                "fuchsia-emulator",
                None,
                False,
                "fuchsia-emulator",
            ),
        ]
    )
    async def test_plain_followup_run_detects_active_gce_target_for_loopback_serve(
        self,
        _name: str,
        active_nodename: str,
        active_serial: str | None,
        expect_loopback: bool,
        expected_bound_target: str,
    ) -> None:
        """Plain follow-up `fx test` binds loopback serve and tunnel address only for GCE targets."""
        seen_commands: list[tuple[str, ...]] = []
        with tempfile.TemporaryDirectory(prefix="gce-shared-") as state_home:
            gce_dir = os.path.join(
                state_home, "Fuchsia", "ffx", "shared", "gce_instances"
            )
            os.makedirs(gce_dir)
            with open(
                os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": "session-gce-vm",
                        "pid": os.getpid(),
                        "ssh_port": 41234,
                        "serial_number": "GC-SESSION123",
                    },
                    f,
                )

            async def handler(
                *cmd_args: Any, **kwargs: Any
            ) -> command.CommandOutput:
                str_args = tuple(str(a) for a in cmd_args)
                seen_commands.append(str_args)
                if "serve" in str_args:
                    abort_signal = kwargs.get("abort_signal")
                    if abort_signal is not None:
                        await abort_signal.wait()
                if "target" in str_args and "list" in str_args:
                    entry: dict[str, Any] = {
                        "nodename": active_nodename,
                        "rcs_state": "Y",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                    if active_serial is not None:
                        entry["serial"] = active_serial
                    return self._make_cmd_out(stdout=json.dumps([entry]))
                return self._make_cmd_out()

            self._mock_has_active_device(True)
            self._mock_wait_for_repository_registration(True)
            self._mock_run_command(0).side_effect = handler
            self._mock_has_package_server_connected_to_device(False)
            self._mock_has_tests_in_base([])

            with mock.patch.dict(
                os.environ,
                {
                    "XDG_STATE_HOME": state_home,
                    "XDG_CONFIG_HOME": os.path.join(state_home, "empty-cfg"),
                },
                clear=False,
            ):
                os.environ.pop("FUCHSIA_NODENAME", None)
                os.environ.pop("FFX_ISOLATE_DIR", None)
                ret = await main.async_main_wrapper(
                    args.parse_args(["--simple", "--no-build"])
                )

        self.assertEqual(ret, 0)
        serve_cmds = [cmd for cmd in seen_commands if "serve" in cmd]
        self.assertEqual(len(serve_cmds), 1)
        self.assertIn("-t", serve_cmds[0])
        self.assertEqual(
            serve_cmds[0][serve_cmds[0].index("-t") + 1], expected_bound_target
        )
        if expect_loopback:
            self.assertIn("--address", serve_cmds[0])
            self.assertEqual(
                serve_cmds[0][serve_cmds[0].index("--address") + 1], "127.0.0.1"
            )
        else:
            self.assertNotIn("--address", serve_cmds[0])

    async def test_gce_backend_host_only_skips_gce_and_product_bundle_check(
        self,
    ) -> None:
        seen_commands: list[tuple[str, ...]] = []

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            del kwargs
            seen_commands.append(tuple(str(a) for a in cmd_args))
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(True)
        self._mock_has_tests_in_base([])

        ret = await main.async_main_wrapper(
            args.parse_args(
                [
                    "--simple",
                    "--no-build",
                    "--host",
                    "--temporary-target-backend",
                    "gce",
                ]
            )
        )
        self.assertEqual(ret, 0)
        self.assertFalse(any("gce" in cmd for cmd in seen_commands))
        self.assertFalse(any("product.path" in cmd for cmd in seen_commands))

    @parameterized.expand(
        [
            (
                "invalid_env_name",
                {"FX_TEMPORARY_GCE_NAME": "BAD_NAME"},
                "",
                0,
                "FX_TEMPORARY_GCE_NAME",
            ),
            (
                "unset_product_path",
                {},
                '""\n',
                0,
                "fx set-main-pb minimal.x64 && "
                "fx build //products/minimal:product_bundle.x64 "
                "//src/developer/ffx:ffx_build_dir_config_file",
            ),
            (
                "unbuilt_configured_product_bundle",
                {},
                json.dumps(
                    "obj/products/core/product_bundle.x64/product_bundle"
                )
                + "\n",
                0,
                "fx build //products/core:product_bundle.x64",
            ),
        ]
    )
    async def test_gce_backend_pre_build_fail_fast(
        self,
        _name: str,
        env_overrides: dict[str, str],
        product_path_stdout: str,
        product_path_rc: int,
        expected_error: str,
    ) -> None:
        with open(
            os.path.join(self.out_dir, "product_bundles.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                [
                    {
                        "name": "minimal.x64",
                        "label": "//products/minimal:product_bundle.x64(//build/toolchain/fuchsia:x64)",
                        "path": "obj/products/minimal/product_bundle.x64/product_bundle",
                        "json": "obj/products/minimal/product_bundle.x64/product_bundle/product_bundle.json",
                    },
                    {
                        "name": "core.x64",
                        "label": "//products/core:product_bundle.x64(//build/toolchain/fuchsia:x64)",
                        "path": "obj/products/core/product_bundle.x64/product_bundle",
                        "json": "obj/products/core/product_bundle.x64/product_bundle/product_bundle.json",
                    },
                ],
                f,
            )

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            del kwargs
            if "product.path" in cmd_args:
                return self._make_cmd_out(
                    stdout=product_path_stdout, return_code=product_path_rc
                )
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(True)
        self._mock_has_tests_in_base([])

        recorder = event.EventRecorder()
        with (
            mock.patch.dict(os.environ, env_overrides, clear=False),
            mock.patch.object(
                main.AsyncMain,
                "_do_build",
                autospec=True,
                return_value=True,
            ) as mock_build,
        ):
            ret = await main.async_main_wrapper(
                args.parse_args(
                    ["--simple", "--temporary-target-backend", "gce"]
                ),
                recorder=recorder,
            )

        self.assertEqual(ret, 1)
        mock_build.assert_not_awaited()
        end_errors = [e.error for e in recorder._events if e.error is not None]
        self.assertTrue(
            any(expected_error in err for err in end_errors),
            end_errors,
        )

    async def test_temporary_target_skips_both_pre_start_ota_paths(
        self,
    ) -> None:
        """Both updateifinbase (`fx ota --no-build`) and `_post_build_checklist` (`fx ota`) are skipped."""
        pb_rel = self._create_built_product_bundle()
        seen_commands: list[tuple[str, ...]] = []

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            del kwargs
            str_args = tuple(str(a) for a in cmd_args)
            seen_commands.append(str_args)
            if "product.path" in str_args:
                return self._make_cmd_out(stdout=json.dumps(pb_rel))
            if "gce" in str_args and "start" in str_args:
                return self._make_cmd_out(
                    stdout=json.dumps({"name": "ota-skip-vm", "sshPort": 41234})
                )
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_wait_for_repository_registration(True)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(True)
        self._mock_has_tests_in_base(["foo-test"])
        self._mock_run_commands_in_parallel("")

        mock_tempdir = self._make_tempdir_mock("/tmp/fxtest-gce-ota")
        with (
            mock.patch.object(
                gce, "tempfile", autospec=True, spec_set=True
            ) as mock_gce_tempfile,
            mock.patch.object(
                main,
                "run_build",
                autospec=True,
                return_value=self._make_cmd_out(),
            ),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_gce_tempfile.TemporaryDirectory.return_value = mock_tempdir
            ret = await main.async_main_wrapper(
                args.parse_args(
                    [
                        "--simple",
                        "--updateifinbase",
                        "--temporary-target-backend",
                        "gce",
                        "--temporary-gce-name",
                        "ota-skip-vm",
                    ]
                )
            )

        self.assertEqual(ret, 0)
        self.assertFalse(
            any("ota" in cmd for cmd in seen_commands),
            f"Unexpected OTA invocation: {seen_commands}",
        )

    @parameterized.expand(
        [
            ("invocation", True),
            ("session", False),
        ]
    )
    async def test_gce_end_to_end_wiring_resolves_name_once_and_respects_lifetime(
        self, lifetime: str, expect_stop: bool
    ) -> None:
        """End-to-end wiring resolves GCE name once, starts, binds 127.0.0.1 serve, and tears down per lifetime."""
        pb_rel = self._create_built_product_bundle()
        seen_commands: list[tuple[str, ...]] = []
        nodename_during_test: str | None = None

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            nonlocal nodename_during_test
            str_args = tuple(str(a) for a in cmd_args)
            seen_commands.append(str_args)
            if "product.path" in str_args:
                return self._make_cmd_out(stdout=json.dumps(pb_rel))
            if "gce" in str_args and "start" in str_args:
                name_val = str_args[str_args.index("--name") + 1]
                return self._make_cmd_out(
                    stdout=json.dumps({"name": name_val, "sshPort": 45678})
                )
            if "serve" in str_args:
                abort_signal = kwargs.get("abort_signal")
                if abort_signal is not None:
                    await abort_signal.wait()
            if "test" in str_args and "run" in str_args:
                nodename_during_test = os.environ.get("FUCHSIA_NODENAME")
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_wait_for_repository_registration(True)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(False)
        self._mock_has_tests_in_base([])

        mock_tempdir = self._make_tempdir_mock("/tmp/fxtest-gce-e2e")
        with (
            mock.patch.object(
                gce,
                "resolve_temporary_gce_name",
                autospec=True,
                wraps=gce.resolve_temporary_gce_name,
            ) as mock_resolve_name,
            mock.patch.object(
                gce, "tempfile", autospec=True, spec_set=True
            ) as mock_gce_tempfile,
            mock.patch.object(gce, "atexit", autospec=True, spec_set=True),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_gce_tempfile.TemporaryDirectory.return_value = mock_tempdir
            ret = await main.async_main_wrapper(
                args.parse_args(
                    [
                        "--simple",
                        "--no-build",
                        "--temporary-target-backend",
                        "gce",
                        "--temporary-target-lifetime",
                        lifetime,
                    ]
                )
            )

        self.assertEqual(ret, 0)
        # Verify GCE name was resolved exactly once (no throwaway UUID generated).
        mock_resolve_name.assert_called_once()
        self.assertEqual(nodename_during_test, "127.0.0.1:45678")
        serve_cmds = [cmd for cmd in seen_commands if "serve" in cmd]
        self.assertEqual(len(serve_cmds), 1)
        self.assertEqual(
            serve_cmds[0][serve_cmds[0].index("--address") + 1], "127.0.0.1"
        )
        stop_cmds = [
            cmd for cmd in seen_commands if "gce" in cmd and "stop" in cmd
        ]
        self.assertEqual(len(stop_cmds), 1 if expect_stop else 0)

    async def test_gce_teardown_cancelled_mid_stop_retries_in_shielded_teardown_resources(
        self,
    ) -> None:
        """Cancellation during unshielded GCE teardown retries cleanly in AsyncMain.main() shielded teardown."""
        pb_rel = self._create_built_product_bundle()
        events_order: list[str] = []
        stop_cmds: list[tuple[str, ...]] = []
        first_stop_started = asyncio.Event()
        stop_attempts = 0

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            nonlocal stop_attempts
            del kwargs
            str_args = tuple(str(a) for a in cmd_args)
            if "product.path" in str_args:
                return self._make_cmd_out(stdout=json.dumps(pb_rel))
            if "gce" in str_args and "start" in str_args:
                return self._make_cmd_out(
                    stderr="Creating GCE instance...\nSSH tunnel failed",
                    return_code=1,
                )
            if "gce" in str_args and "stop" in str_args:
                stop_attempts += 1
                stop_cmds.append(str_args)
                if stop_attempts == 1:
                    first_stop_started.set()
                    try:
                        await asyncio.Future()
                    except asyncio.CancelledError:
                        events_order.append("stop_cancelled")
                        raise
                events_order.append("stop_shielded")
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(True)
        self._mock_has_tests_in_base([])

        mock_tempdir = self._make_tempdir_mock("/tmp/fxtest-gce-shielded-stop")
        mock_tempdir.cleanup.side_effect = lambda: events_order.append(
            "cleanup"
        )

        with (
            mock.patch.object(
                gce, "tempfile", autospec=True, spec_set=True
            ) as mock_gce_tempfile,
            mock.patch.object(
                gce, "atexit", autospec=True, spec_set=True
            ) as mock_atexit,
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_gce_tempfile.TemporaryDirectory.return_value = mock_tempdir
            app = main.AsyncMain(
                args.parse_args(
                    [
                        "--simple",
                        "--no-build",
                        "--temporary-target-backend",
                        "gce",
                        "--temporary-target-lifetime",
                        "invocation",
                    ]
                ),
                [],
                event.EventRecorder(),
                asyncio.Event(),
                asyncio.Event(),
            )
            task = asyncio.create_task(app.main())
            await asyncio.wait_for(first_stop_started.wait(), timeout=2.0)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task

        self.assertEqual(len(stop_cmds), 2)
        for stop_cmd in stop_cmds:
            self.assertIn(
                "gce.instance_dir=/tmp/fxtest-gce-shielded-stop", stop_cmd
            )
        self.assertSequenceEqual(
            events_order, ["stop_cancelled", "stop_shielded", "cleanup"]
        )
        mock_atexit.register.assert_called_once()
        mock_atexit.unregister.assert_called_once()

    async def test_emu_backend_with_session_lifetime_warns_and_still_stops(
        self,
    ) -> None:
        """Starting an emulator with --temporary-target-lifetime=session warns and still stops it."""
        emu_stopped = False

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            nonlocal emu_stopped
            del kwargs
            str_args = tuple(str(a) for a in cmd_args)
            if "target" in str_args and "list" in str_args:
                return self._make_cmd_out(
                    stdout=json.dumps(
                        [
                            {
                                "nodename": "fxtest-emu-session",
                                "rcs_state": "Y",
                                "addresses": [
                                    {"ip": "127.0.0.1", "ssh_port": 12345}
                                ],
                            }
                        ]
                    )
                )
            if "emu" in str_args and "stop" in str_args:
                emu_stopped = True
            return self._make_cmd_out()

        self._mock_has_active_device(False)
        self._mock_wait_for_repository_registration(True)
        self._mock_run_command(0).side_effect = handler
        self._mock_has_package_server_connected_to_device(True)
        self._mock_has_tests_in_base([])

        real_tempdir = tempfile.TemporaryDirectory
        mock_tempdir = self._make_tempdir_mock("/tmp/fxtest-emu-session")

        def tempdir_factory(*td_args: Any, **td_kwargs: Any) -> Any:
            if td_kwargs.get("prefix") == "fxtest-emu-":
                return mock_tempdir
            return real_tempdir(*td_args, **td_kwargs)

        recorder = event.EventRecorder()
        with (
            mock.patch.object(
                main, "tempfile", autospec=True, spec_set=True
            ) as mock_tempfile,
            mock.patch.object(main, "atexit", autospec=True, spec_set=True),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_tempfile.TemporaryDirectory.side_effect = tempdir_factory
            ret = await main.async_main_wrapper(
                args.parse_args(
                    [
                        "--simple",
                        "--no-build",
                        "--temporary-target-backend",
                        "emu",
                        "--temporary-target-lifetime",
                        "session",
                        "--temporary-gce-nested-virtualization",
                    ]
                ),
                recorder=recorder,
            )

        self.assertEqual(ret, 0)
        self.assertTrue(emu_stopped)
        warnings = [
            e.payload.user_message.value
            for e in recorder._events
            if e.payload
            and e.payload.user_message
            and e.payload.user_message.level == event.MessageLevel.WARNING
        ]
        self.assertTrue(
            any(
                "--temporary-target-lifetime=session" in w
                and "--temporary-target-backend=gce" in w
                for w in warnings
            ),
            warnings,
        )
        self.assertTrue(
            any(
                "--temporary-gce-nested-virtualization" in w
                and "--temporary-target-backend=gce" in w
                for w in warnings
            ),
            warnings,
        )

    @parameterized.expand(
        [
            ("nested_enabled_reuses_vm", True, True, "false\n", 0, None),
            (
                "nested_disabled_fails_fast",
                True,
                False,
                "false\n",
                1,
                "disabled",
            ),
            ("nested_unknown_fails_fast", True, None, "false\n", 1, "unknown"),
            (
                "flag_off_allows_non_nested_vm_even_with_ffx_config_true",
                False,
                False,
                "true\n",
                0,
                None,
            ),
            (
                "flag_unset_with_ffx_config_true_fails_fast",
                None,
                False,
                "true\n",
                1,
                "disabled",
            ),
            (
                "flag_unset_with_ffx_config_false_allows_non_nested_vm",
                None,
                False,
                "false\n",
                0,
                None,
            ),
        ]
    )
    async def test_active_gce_nested_virtualization_mismatch_guard(
        self,
        _name: str,
        request_nested: bool | None,
        vm_nested: bool | None,
        ffx_config_nested_stdout: str,
        expected_ret: int,
        expected_error_state: str | None,
    ) -> None:
        """Guard fails fast when --temporary-gce-nested-virtualization targets a non-nested VM."""
        seen_commands: list[tuple[str, ...]] = []
        with tempfile.TemporaryDirectory() as state_home:
            gce_dir = os.path.join(
                state_home, "Fuchsia", "ffx", "shared", "gce_instances"
            )
            os.makedirs(gce_dir)
            payload: dict[str, Any] = {
                "instance_name": "session-gce-vm",
                "pid": os.getpid(),
                "ssh_port": 41234,
                "serial_number": "GC-SESSION123",
            }
            if vm_nested is not None:
                payload["enable_nested_virtualization"] = vm_nested
            with open(
                os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(payload, f)

            async def handler(
                *cmd_args: Any, **kwargs: Any
            ) -> command.CommandOutput:
                str_args = tuple(str(a) for a in cmd_args)
                seen_commands.append(str_args)
                if "serve" in str_args:
                    abort_signal = kwargs.get("abort_signal")
                    if abort_signal is not None:
                        await abort_signal.wait()
                if (
                    "config" in str_args
                    and "get" in str_args
                    and "gce.enable_nested_virtualization" in str_args
                ):
                    return self._make_cmd_out(stdout=ffx_config_nested_stdout)
                if "target" in str_args and "list" in str_args:
                    return self._make_cmd_out(
                        stdout=json.dumps(
                            [
                                {
                                    "nodename": "session-gce-vm",
                                    "serial": "GC-SESSION123",
                                    "rcs_state": "Y",
                                    "addresses": [
                                        {"ip": "127.0.0.1", "ssh_port": 41234}
                                    ],
                                }
                            ]
                        )
                    )
                return self._make_cmd_out()

            self._mock_has_active_device(True)
            self._mock_wait_for_repository_registration(True)
            self._mock_run_command(0).side_effect = handler
            self._mock_has_package_server_connected_to_device(False)
            self._mock_has_tests_in_base([])

            cli = [
                "--simple",
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "session",
            ]
            if request_nested is True:
                cli.append("--temporary-gce-nested-virtualization")
            elif request_nested is False:
                cli.append("--no-temporary-gce-nested-virtualization")

            recorder = event.EventRecorder()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "XDG_STATE_HOME": state_home,
                        "XDG_CONFIG_HOME": os.path.join(
                            state_home, "empty-cfg"
                        ),
                    },
                    clear=False,
                ),
                mock.patch.object(
                    main.AsyncMain,
                    "_do_build",
                    autospec=True,
                    return_value=True,
                ) as mock_build,
            ):
                os.environ.pop("FUCHSIA_NODENAME", None)
                os.environ.pop("FFX_ISOLATE_DIR", None)
                ret = await main.async_main_wrapper(
                    args.parse_args(cli), recorder=recorder
                )

        self.assertEqual(ret, expected_ret)
        self.assertFalse(
            any("gce" in cmd and "start" in cmd for cmd in seen_commands)
        )
        if expected_error_state is not None:
            mock_build.assert_not_awaited()
            end_errors = [
                e.error for e in recorder._events if e.error is not None
            ]
            self.assertTrue(end_errors, "expected failure error event")
            err = end_errors[-1]
            self.assertIn(expected_error_state, err)
            self.assertIn("fx ffx gce stop session-gce-vm", err)
            self.assertIn("fx -t <target>", err)
            self.assertFalse(
                any("serve" in cmd for cmd in seen_commands),
                "mismatch guard must fail before starting package server",
            )
        else:
            mock_build.assert_awaited_once()

    @parameterized.expand(
        [
            ("reachable_default_target", "192.0.2.1:22", ""),
            ("fuchsia_device_addr_env", "", "192.0.2.1:22"),
        ]
    )
    async def test_active_gce_nested_virtualization_overrides_default_and_device_addr(
        self,
        _name: str,
        default_target_stdout: str,
        device_addr_env: str,
    ) -> None:
        """Guard matches `_bind_to_active_device()` when `FUCHSIA_NODENAME` is unset."""
        seen_commands: list[tuple[str, ...]] = []
        with tempfile.TemporaryDirectory() as state_home:
            gce_dir = os.path.join(
                state_home, "Fuchsia", "ffx", "shared", "gce_instances"
            )
            os.makedirs(gce_dir)
            with open(
                os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": "session-gce-vm",
                        "pid": os.getpid(),
                        "ssh_port": 41234,
                        "serial_number": "GC-SESSION123",
                        "enable_nested_virtualization": False,
                    },
                    f,
                )

            async def handler(
                *cmd_args: Any, **kwargs: Any
            ) -> command.CommandOutput:
                del kwargs
                str_args = tuple(str(a) for a in cmd_args)
                seen_commands.append(str_args)
                if "default" in str_args and "get" in str_args:
                    return self._make_cmd_out(stdout=default_target_stdout)
                if "target" in str_args and "echo" in str_args:
                    return self._make_cmd_out(return_code=0)
                if "target" in str_args and "list" in str_args:
                    return self._make_cmd_out(
                        stdout=json.dumps(
                            [
                                {
                                    "nodename": "fuchsia-4201-0a80-0002",
                                    "serial": "GC-SESSION123",
                                    "rcs_state": "Y",
                                    "addresses": [
                                        {"ip": "127.0.0.1", "ssh_port": 41234}
                                    ],
                                }
                            ]
                        )
                    )
                return self._make_cmd_out()

            self._has_active_device_patch.stop()
            self._mock_run_command(0).side_effect = handler
            self._mock_has_tests_in_base([])

            recorder = event.EventRecorder()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "XDG_STATE_HOME": state_home,
                        "XDG_CONFIG_HOME": os.path.join(
                            state_home, "empty-cfg"
                        ),
                    },
                    clear=False,
                ),
                mock.patch.object(
                    main.AsyncMain,
                    "_do_build",
                    autospec=True,
                    return_value=True,
                ) as mock_build,
            ):
                os.environ.pop("FUCHSIA_NODENAME", None)
                os.environ.pop("FFX_ISOLATE_DIR", None)
                if device_addr_env:
                    os.environ["FUCHSIA_DEVICE_ADDR"] = device_addr_env
                else:
                    os.environ.pop("FUCHSIA_DEVICE_ADDR", None)
                ret = await main.async_main_wrapper(
                    args.parse_args(
                        [
                            "--simple",
                            "--temporary-target-backend",
                            "gce",
                            "--temporary-target-lifetime",
                            "session",
                            "--temporary-gce-nested-virtualization",
                        ]
                    ),
                    recorder=recorder,
                )

        self.assertEqual(ret, 1)
        mock_build.assert_not_awaited()
        self.assertFalse(any("serve" in cmd for cmd in seen_commands))
        end_errors = [e.error for e in recorder._events if e.error is not None]
        self.assertTrue(end_errors, "expected failure error event")
        err = end_errors[-1]
        self.assertIn("disabled", err)
        self.assertIn("fx ffx gce stop session-gce-vm", err)
        self.assertIn("fx -t <target>", err)

    # --- Family 17: E2E Per-Run Target Registry ---

    @parameterized.expand(
        (
            ("host_only", ("--host",)),
            ("device_only", ("--device",)),
            ("default_skips_e2e", ()),
        )
    )
    @mock.patch.object(
        main.target_registry.TargetRegistry, "start", autospec=True
    )
    async def test_target_registry_not_started_for_non_e2e_runs(
        self,
        _name: str,
        extra_flags: Sequence[str],
        mock_start: mock.AsyncMock,
    ) -> None:
        """Non-E2E runs do not start TargetRegistry or export FUCHSIA_TEST_FFX_REGISTERED_TARGETS."""
        seen_envs: list[dict[str, Any]] = []

        async def handler(
            *_cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            if kwargs.get("env"):
                seen_envs.append(dict(kwargs["env"]))
            return _make_cmd_output(0)

        self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults()
        ret = await self._run_simple(*extra_flags, no_build=True)
        self.assertEqual(ret, 0)
        mock_start.assert_not_awaited()
        for env in seen_envs:
            self.assertNotIn(
                environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS, env
            )

    async def test_target_registry_e2e_mixed_run_end_to_end_lifecycle(
        self,
    ) -> None:
        """E2E run starts registry before tests, scopes env var to E2E tests, and cleans up after."""
        registry_path_seen: str | None = None
        watch_abort_signal: asyncio.Event | None = None
        e2e_saw_active_watch = False
        envs_by_cmd: list[tuple[tuple[str, ...], dict[str, Any]]] = []

        async def handler(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput | None:
            nonlocal registry_path_seen, watch_abort_signal, e2e_saw_active_watch
            argv = tuple(str(a) for a in cmd_args)
            if "registry" in argv:
                if "set" in argv:
                    registry_path_seen = _extract_registered_targets_path(argv)
                elif "watch" in argv:
                    watch_abort_signal = kwargs["abort_signal"]
                return None
            if any("example_e2e_test" in a for a in argv):
                e2e_saw_active_watch = (
                    watch_abort_signal is not None
                    and not watch_abort_signal.is_set()
                )
            if kwargs.get("env") is not None:
                envs_by_cmd.append((argv, dict(kwargs["env"])))
            return _make_cmd_output(0)

        self._mock_run_command(0, async_handler=handler)
        self._setup_device_defaults()
        ret = await self._run_simple("--e2e", no_build=True)

        self.assertEqual(ret, 0)
        self.assertTrue(e2e_saw_active_watch)
        assert watch_abort_signal is not None
        self.assertTrue(watch_abort_signal.is_set())
        assert registry_path_seen is not None
        self.assertFalse(os.path.exists(os.path.dirname(registry_path_seen)))
        e2e_envs = [
            env
            for argv, env in envs_by_cmd
            if any("example_e2e_test" in a for a in argv)
        ]
        self.assertEqual(len(e2e_envs), 1)
        self.assertEqual(
            e2e_envs[0].get(environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS),
            registry_path_seen,
        )
        non_e2e_envs = [
            env
            for argv, env in envs_by_cmd
            if any(
                m in a
                for a in argv
                for m in ("bar_test", "baz_test", "foo-test")
            )
        ]
        self.assertTrue(non_e2e_envs)
        for env in non_e2e_envs:
            self.assertNotIn(
                environment.FUCHSIA_TEST_FFX_REGISTERED_TARGETS, env
            )

    def _mock_target_registry_start(
        self, path: str
    ) -> tuple[mock.MagicMock, mock.AsyncMock]:
        fake_reg = mock.create_autospec(
            main.target_registry.TargetRegistry, instance=True, spec_set=True
        )
        fake_reg.path = path
        mock_start = mock.create_autospec(
            main.target_registry.TargetRegistry.start, return_value=fake_reg
        )
        self._start_patch(
            main.target_registry.TargetRegistry, "start", mock_start
        )
        return fake_reg, mock_start

    @parameterized.expand(
        (
            ("wrapper_flag", True, ()),
            ("cli_extra_args", False, ("--", "--multi-device")),
        )
    )
    async def test_target_registry_multi_device_e2e_allows_missing_default(
        self, _name: str, write_wrapper: bool, cli_suffix: Sequence[str]
    ) -> None:
        """Multi-device E2E passes multi_device=True and succeeds without a default target."""
        if write_wrapper:
            _write_text(
                os.path.join(self.out_dir, "host_x64/example_e2e_test"),
                "#!/bin/bash\nset -e\n"
                "  exec env PYTHONUNBUFFERED=1 host_x64/mobly_test_parser "
                "'host_x64/mobly_driver' '--multi-device' \"$@\"\n",
            )
        self._setup_device_defaults()
        self._get_device_env_mock.side_effect = execution.DeviceConfigError(
            "no default device"
        )
        self._mock_run_command(0)
        fake_reg, mock_start = self._mock_target_registry_start(
            "/tmp/fake-multi/targets.json"
        )
        ret = await self._run_simple("--only-e2e", *cli_suffix, no_build=True)
        self.assertEqual(ret, 0)
        mock_start.assert_awaited_once()
        self.assertTrue(mock_start.call_args.kwargs["multi_device"])
        self.assertIsNone(mock_start.call_args.kwargs["single_target_query"])
        fake_reg.stop.assert_awaited_once()

    async def test_target_registry_forwards_single_device_target(
        self,
    ) -> None:
        """Single-device E2E forwards formatted target_address to TargetRegistry.start."""
        self._setup_device_defaults()
        self._get_device_env_mock.return_value = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("fe80::1%eth0", 22),
            name="my-target",
            private_key_path="/keys/fuchsia_ed25519",
        )
        self._mock_run_command(0)
        fake_reg, mock_start = self._mock_target_registry_start(
            "/tmp/fake-single/targets.json"
        )
        ret = await self._run_simple("--only-e2e", no_build=True)
        self.assertEqual(ret, 0)
        kwargs = mock_start.call_args.kwargs
        self.assertFalse(kwargs["multi_device"])
        self.assertEqual(kwargs["single_target_query"], "[fe80::1%eth0]:22")
        fake_reg.stop.assert_awaited_once()

    async def test_target_registry_setup_failure_and_sigint_teardown(
        self,
    ) -> None:
        """TargetRegistryError fails run with exit code 1; SIGINT stops active registry."""
        self._setup_device_defaults()
        test_started = asyncio.Event()

        # 1. Setup error fails fast without running tests.
        self._mock_run_command(0)
        with mock.patch.object(
            main.target_registry.TargetRegistry,
            "start",
            autospec=True,
            side_effect=main.target_registry.TargetRegistryError(
                "registry boom"
            ),
        ):
            ret_err = await self._run_simple("--only-e2e", no_build=True)
        self.assertEqual(ret_err, 1)

        # 2. SIGINT during E2E test triggers TargetRegistry.stop().
        async def blocking_e2e(
            *cmd_args: Any, **kwargs: Any
        ) -> command.CommandOutput:
            if any("example_e2e_test" in str(a) for a in cmd_args):
                test_started.set()
                await kwargs["abort_signal"].wait()
                return _make_cmd_output(-15)
            return _make_cmd_output(0)

        self._mock_run_command(0, async_handler=blocking_e2e)
        fake_reg, _ = self._mock_target_registry_start(
            "/tmp/fake-sigint/targets.json"
        )
        end_event = asyncio.Event()
        async_main = main.AsyncMain(
            args.parse_args(["--simple", "--no-build", "--only-e2e"]),
            [],
            event.EventRecorder(),
            end_event,
            asyncio.Event(),
        )
        run_task = asyncio.create_task(async_main.main())
        await asyncio.wait_for(test_started.wait(), timeout=5.0)
        end_event.set()
        ret_sigint = await asyncio.wait_for(run_task, timeout=10.0)
        self.assertEqual(ret_sigint, 1)
        fake_reg.stop.assert_awaited_once()
