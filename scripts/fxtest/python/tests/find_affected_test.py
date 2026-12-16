# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import os
import tempfile
import unittest
from collections.abc import Sequence
from unittest import mock

import args
import async_utils.command as command
import environment
import event
import execution
import find_affected
import fx_cmd.lib as fx_cmd_lib
from parameterized import parameterized


def _cmd_out(
    stdout: str = "", return_code: int = 0, stderr: str = ""
) -> command.CommandOutput:
    return command.CommandOutput(
        stdout=stdout,
        stderr=stderr,
        return_code=return_code,
        runtime=0.01,
        wrapper_return_code=None,
    )


class TestFindAffected(unittest.IsolatedAsyncioTestCase):
    def test_format_affected_targets_supports_tuple_and_legacy_str_keys(
        self,
    ) -> None:
        """Tests formatting both (pure_label, is_host) tuple keys and legacy string keys."""
        legacy_dict = {
            "//src/my_test:foo": find_affected.FormattedResult(
                False, ["core.x64", "core.arm64"]
            ),
            "//src/other:bar": find_affected.FormattedResult(
                False, ["core.x64"]
            ),
            "//src/host:x64": find_affected.FormattedResult(True, ["core.x64"]),
            "//src/arm:arm64": find_affected.FormattedResult(
                False, ["core.arm64"]
            ),
        }

        output = find_affected.format_affected_targets(legacy_dict)
        self.assertSequenceEqual(
            output,
            [
                find_affected.AffectedTarget(
                    "//src/arm:arm64",
                    ["core.arm64"],
                    "fx add-test //src/arm:arm64",
                    is_host=False,
                ),
                find_affected.AffectedTarget(
                    "//src/host:x64",
                    ["core.x64"],
                    "fx add-host-test //src/host:x64",
                    is_host=True,
                ),
                find_affected.AffectedTarget(
                    "//src/my_test:foo",
                    ["core.x64", "core.arm64"],
                    "fx add-test //src/my_test:foo",
                    is_host=False,
                ),
                find_affected.AffectedTarget(
                    "//src/other:bar",
                    ["core.x64"],
                    "fx add-test //src/other:bar",
                    is_host=False,
                ),
            ],
        )

    def test_format_affected_commands_deduplicates_labels(self) -> None:
        """Tests formatting grouped add-test / add-host-test command lines without duplicate labels."""
        targets = [
            find_affected.AffectedTarget(
                "//src/arm:arm64",
                ["core.arm64"],
                "fx add-test //src/arm:arm64",
                is_host=False,
            ),
            find_affected.AffectedTarget(
                "//src/arm:arm64",
                ["minimal.arm64"],
                "fx add-test //src/arm:arm64",
                is_host=False,
            ),
            find_affected.AffectedTarget(
                "//src/host:x64",
                ["core.x64"],
                "fx add-host-test //src/host:x64",
                is_host=True,
            ),
            find_affected.AffectedTarget(
                "//src/my_test:foo",
                ["core.x64"],
                "fx add-test //src/my_test:foo",
                is_host=False,
            ),
        ]
        cmds = find_affected.format_affected_commands(targets)
        self.assertSequenceEqual(
            cmds,
            [
                "fx add-test //src/arm:arm64 //src/my_test:foo",
                "fx add-host-test //src/host:x64",
            ],
        )

    def test_clean_gathered_results_merges_multi_arch_and_preserves_host_split(
        self,
    ) -> None:
        """Tests stripping GN toolchain suffixes and merging x64/arm64 while keeping host/device split."""
        results = [
            find_affected.GatheredResult(
                "core.x64",
                [
                    find_affected.AffectedResult(
                        "//src/my_test:foo(//build/toolchain/fuchsia:x64)",
                        False,
                    ),
                    find_affected.AffectedResult(
                        "//src/dual:t(//build/toolchain/fuchsia:x64)",
                        False,
                    ),
                    find_affected.AffectedResult(
                        "//src/dual:t(//build/toolchain:host_x64)",
                        True,
                    ),
                    find_affected.AffectedResult(
                        "@@//src/bazel:btest",
                        True,
                    ),
                ],
            ),
            find_affected.GatheredResult(
                "core.arm64",
                [
                    find_affected.AffectedResult(
                        "//src/my_test:foo(//build/toolchain/fuchsia:arm64)",
                        False,
                    ),
                    find_affected.AffectedResult(
                        "//src/dual:t(//build/toolchain:host_arm64)",
                        True,
                    ),
                    find_affected.AffectedResult("not_a_label", False),
                    find_affected.AffectedResult(
                        "//(//build/toolchain/fuchsia:arm64)", False
                    ),
                    find_affected.AffectedResult("//bad space:test", False),
                ],
            ),
            find_affected.GatheredResult("minimal.x64", []),
        ]

        mapped = find_affected.clean_gathered_results(results)
        self.assertEqual(len(mapped), 4)
        self.assertSequenceEqual(
            mapped[("//src/my_test:foo", False)].pb_configs,
            ["core.x64", "core.arm64"],
        )
        self.assertSequenceEqual(
            mapped[("//src/dual:t", False)].pb_configs, ["core.x64"]
        )
        self.assertSequenceEqual(
            mapped[("//src/dual:t", True)].pb_configs,
            ["core.x64", "core.arm64"],
        )
        self.assertSequenceEqual(
            mapped[("@@//src/bazel:btest", True)].pb_configs, ["core.x64"]
        )

        targets = find_affected.format_affected_targets(mapped)
        self.assertSequenceEqual(
            find_affected.format_affected_commands(targets),
            [
                "fx add-test //src/dual:t //src/my_test:foo",
                "fx add-host-test //src/dual:t @@//src/bazel:btest",
            ],
        )

    @parameterized.expand(
        [
            ("none_output", None, []),
            ("nonzero_exit", _cmd_out("//src:t,device\n", return_code=1), []),
            ("empty_stdout", _cmd_out(""), []),
            (
                "mixed_device_host_bazel_and_untagged",
                _cmd_out(
                    " //src/t1:foo(//build/toolchain/fuchsia:x64),device \n"
                    "\n"
                    "//src/t2:bar(//build/toolchain:host_x64),host\n"
                    "@@//src/b:test,host\n"
                    "//src/t3:untagged\n"
                ),
                [
                    find_affected.AffectedResult(
                        "//src/t1:foo(//build/toolchain/fuchsia:x64)", False
                    ),
                    find_affected.AffectedResult(
                        "//src/t2:bar(//build/toolchain:host_x64)", True
                    ),
                    find_affected.AffectedResult("@@//src/b:test", True),
                    find_affected.AffectedResult("//src/t3:untagged", False),
                ],
            ),
        ]
    )
    def test_parse_build_api_output(
        self,
        _name: str,
        out_client: command.CommandOutput | None,
        expected: Sequence[find_affected.AffectedResult],
    ) -> None:
        self.assertSequenceEqual(
            find_affected.parse_build_api_output(out_client), expected
        )

    @parameterized.expand(
        [
            (
                "tracking_upstream",
                [
                    _cmd_out("origin/feature\n"),
                    _cmd_out("c2\nc1\n"),
                    _cmd_out("base_sha\n"),
                ],
                "base_sha",
            ),
            (
                "origin_main_ancestor_clean_rev_list",
                [
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=0),
                    _cmd_out(""),
                ],
                "HEAD",
            ),
            (
                "jiri_head_merge_base",
                [
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=0),
                    _cmd_out("", return_code=0),
                    _cmd_out("mb_sha\n"),
                    _cmd_out("local_tip\n"),
                    _cmd_out("parent_sha\n"),
                ],
                "parent_sha",
            ),
            (
                "jiri_head_direct_fallback",
                [
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=0),
                    _cmd_out("", return_code=1),
                    _cmd_out("local_tip\n"),
                    _cmd_out("jiri_parent\n"),
                ],
                "jiri_parent",
            ),
            (
                "detached_head_fallback",
                [
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=1),
                    _cmd_out("", return_code=1),
                ],
                "HEAD",
            ),
        ]
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_get_diff_base(
        self,
        _name: str,
        responses: Sequence[command.CommandOutput],
        expected_base: str,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        mock_run_command.side_effect = responses
        self.assertEqual(await find_affected.get_diff_base(), expected_base)

    @parameterized.expand(
        [
            (
                "leading_dash_rejected",
                "/fuchsia",
                "-p",
                [],
                None,
                r"Invalid git revision",
            ),
            (
                "whitespace_leading_dash_rejected",
                "/fuchsia",
                " -p",
                [],
                None,
                r"Invalid git revision",
            ),
            (
                "not_a_git_repo",
                "/fuchsia",
                "HEAD~1",
                [_cmd_out("", return_code=128, stderr="not a git repo")],
                None,
                r"must run fx test from inside a git repository",
            ),
            (
                "git_diff_failure",
                "/fuchsia",
                "HEAD~1",
                [
                    _cmd_out("/fuchsia\n"),
                    _cmd_out("", return_code=128, stderr="bad revision"),
                ],
                None,
                r"Failed to run git diff against HEAD~1",
            ),
            (
                "clean_repo_default",
                "/fuchsia",
                None,
                [
                    _cmd_out("/fuchsia\n"),
                    _cmd_out("origin/main\n"),
                    _cmd_out(""),
                    _cmd_out(""),
                ],
                None,
                r"completely clean",
            ),
            (
                "clean_repo_with_affected_since",
                "/fuchsia",
                "HEAD~2",
                [
                    _cmd_out("/fuchsia\n"),
                    _cmd_out(""),
                ],
                None,
                r"No files changed since HEAD~2\.",
            ),
            (
                "subrepo_dirty_files_resolved_relative_to_fuchsia_dir",
                "/fuchsia",
                " HEAD~1 ",
                [
                    _cmd_out("/fuchsia/vendor/subrepo\n"),
                    _cmd_out(
                        "foo/bar.cc\0\0café_test.cc\0dir/my test.cc\0"
                        'tab\tfile.cc\0double"quote.cc\0back\\slash.cc\0'
                        "bad\nnewline.cc\0"
                    ),
                ],
                [
                    "vendor/subrepo/foo/bar.cc",
                    "vendor/subrepo/café_test.cc",
                    "vendor/subrepo/dir/my test.cc",
                    "vendor/subrepo/tab\tfile.cc",
                    'vendor/subrepo/double"quote.cc',
                    "vendor/subrepo/back\\slash.cc",
                ],
                r"Querying files changed since HEAD~1",
            ),
        ]
    )
    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_get_dirty_files(
        self,
        _name: str,
        fuchsia_dir: str,
        affected_since: str | None,
        responses: Sequence[command.CommandOutput],
        expected_files: Sequence[str] | None,
        expected_msg_regex: str,
        mock_run_command: mock.AsyncMock,
    ) -> None:
        mock_run_command.side_effect = responses
        recorder = event.EventRecorder()
        recorder.emit_init()
        dirty = await find_affected.get_dirty_files(
            fuchsia_dir, affected_since=affected_since, recorder=recorder
        )
        recorder.emit_end()
        self.assertEqual(dirty, expected_files)

        events = [ev async for ev in recorder.iter()]
        messages = "\n".join(
            ev.payload.user_message.value
            for ev in events
            if ev.payload is not None and ev.payload.user_message is not None
        )
        self.assertRegex(messages, expected_msg_regex)

        if expected_files is not None:
            diff_call = mock_run_command.call_args_list[-1][0]
            self.assertSequenceEqual(
                diff_call,
                (
                    "git",
                    "diff",
                    "--name-only",
                    "-z",
                    "HEAD~1",
                    "--",
                ),
            )

    @mock.patch.object(fx_cmd_lib, "FxCmd", autospec=True)
    @mock.patch.object(command.AsyncCommand, "create", autospec=True)
    async def test_find_affected_tests_success_failures_and_cancellation(
        self,
        mock_cmd_create: mock.AsyncMock,
        mock_fx_cmd_class: mock.MagicMock,
    ) -> None:
        """Tests normal execution, fx set failure, narrowed exceptions, and CancelledError kill."""
        mock_fx = mock_fx_cmd_class.return_value
        mock_running = mock.create_autospec(command.AsyncCommand, instance=True)
        mock_running.run_to_completion = mock.AsyncMock(
            return_value=_cmd_out(return_code=0)
        )
        mock_fx.start = mock.AsyncMock(return_value=mock_running)
        mock_client = mock.create_autospec(command.AsyncCommand, instance=True)
        mock_client.run_to_completion = mock.AsyncMock(
            return_value=_cmd_out(
                stdout="//src/test1:foo,device\n//src/test2:bar,host\n"
            )
        )
        mock_cmd_create.return_value = mock_client

        gathered = await find_affected.find_affected_tests(
            "/fuchsia", "core.x64", "/out/core_x64", ("//bundle",), "/tmp/files"
        )
        self.assertEqual(gathered.product_board, "core.x64")
        self.assertSequenceEqual(
            gathered.affected_results,
            [
                find_affected.AffectedResult("//src/test1:foo", False),
                find_affected.AffectedResult("//src/test2:bar", True),
            ],
        )
        mock_fx_cmd_class.assert_called_once_with(
            build_directory="/out/core_x64"
        )
        mock_fx.start.assert_called_once_with(
            "set",
            "core.x64",
            "--no-change-env",
            "--rbe-mode=off",
            "--with",
            "//bundle",
        )
        self.assertSequenceEqual(
            mock_cmd_create.call_args[0],
            (
                "/fuchsia/build/api/client",
                "--build-dir",
                "/out/core_x64",
                "affected_tests",
                "--files-list=/tmp/files",
            ),
        )

        # Non-zero fx set exit returns empty GatheredResult.
        mock_running.run_to_completion = mock.AsyncMock(
            return_value=_cmd_out(return_code=1)
        )
        failed_set = await find_affected.find_affected_tests(
            "/fuchsia", "core.x64", "/out/core_x64", (), "/tmp/files"
        )
        self.assertSequenceEqual(failed_set.affected_results, [])

        # Expected operational exceptions return empty GatheredResult.
        for handled_exc in (
            OSError("spawn failed"),
            RuntimeError("fx failed"),
            command.AsyncCommandError("pipe closed"),
            fx_cmd_lib.CommandFailed(return_code=2),
        ):
            mock_fx.start = mock.AsyncMock(side_effect=handled_exc)
            handled_res = await find_affected.find_affected_tests(
                "/fuchsia", "core.x64", "/out/core_x64", (), "/tmp/files"
            )
            self.assertSequenceEqual(handled_res.affected_results, [])

        # Programming bugs (e.g. TypeError) are NOT swallowed.
        mock_fx.start = mock.AsyncMock(side_effect=TypeError("bad call"))
        with self.assertRaises(TypeError):
            await find_affected.find_affected_tests(
                "/fuchsia", "core.x64", "/out/core_x64", (), "/tmp/files"
            )

        # CancelledError during fx set kills and awaits running_fx before re-raising.
        mock_fx.start = mock.AsyncMock(return_value=mock_running)
        mock_running.run_to_completion = mock.AsyncMock(
            side_effect=(asyncio.CancelledError(), _cmd_out(return_code=-9))
        )
        with self.assertRaises(asyncio.CancelledError):
            await find_affected.find_affected_tests(
                "/fuchsia", "core.x64", "/out/core_x64", (), "/tmp/files"
            )
        mock_running.kill.assert_called_once_with()
        self.assertEqual(mock_running.run_to_completion.call_count, 2)

        # CancelledError during build/api/client kills and awaits client (not exited running_fx).
        mock_running.kill.reset_mock()
        mock_running.run_to_completion = mock.AsyncMock(
            return_value=_cmd_out(return_code=0)
        )
        mock_client.run_to_completion = mock.AsyncMock(
            side_effect=(asyncio.CancelledError(), _cmd_out(return_code=-9))
        )
        with self.assertRaises(asyncio.CancelledError):
            await find_affected.find_affected_tests(
                "/fuchsia", "core.x64", "/out/core_x64", (), "/tmp/files"
            )
        mock_running.kill.assert_not_called()
        mock_client.kill.assert_called_once_with()
        self.assertEqual(mock_client.run_to_completion.call_count, 2)

    @mock.patch.object(find_affected, "find_affected_tests", autospec=True)
    @mock.patch.object(find_affected, "get_dirty_files", autospec=True)
    async def test_get_affected_targets_and_show_affected_tests(
        self,
        mock_get_dirty: mock.AsyncMock,
        mock_find_tests: mock.AsyncMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = os.path.join(tmp, "out")
            os.makedirs(out_dir)
            exec_env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=out_dir,
                test_json_file=os.path.join(out_dir, "tests.json"),
                disabled_ctf_tests_file="",
            )

            # 1. Empty results with default vs --affected-since messages.
            mock_get_dirty.return_value = ["src/foo.cc"]

            def _empty_gathered(
                _fdir: str,
                pb: str,
                _odir: str,
                _with: bool,
                _flist: list[str],
            ) -> find_affected.GatheredResult:
                return find_affected.GatheredResult(pb, [])

            mock_find_tests.side_effect = _empty_gathered

            for cli_args, expected_snippet in (
                (
                    ["--no-style"],
                    "None of your modified files affect any known tests",
                ),
                (
                    ["--no-style", "--affected-since", "HEAD~2"],
                    "No affected tests found for changes since HEAD~2",
                ),
            ):
                flags = args.parse_args(cli_args)
                flags.validate()
                rec = event.EventRecorder()
                rec.emit_init()
                await find_affected.show_affected_tests(exec_env, flags, rec)
                rec.emit_end()
                events = [ev async for ev in rec.iter()]
                info_msgs = "\n".join(
                    ev.payload.user_message.value
                    for ev in events
                    if ev.payload is not None
                    and ev.payload.user_message is not None
                )
                self.assertIn(expected_snippet, info_msgs)

                started_ids = {
                    ev.id
                    for ev in events
                    if ev.id is not None and ev.starting and not ev.ending
                }
                ended_ids = {
                    ev.id
                    for ev in events
                    if ev.id is not None and ev.ending and not ev.starting
                }
                self.assertEqual(started_ids, ended_ids)

            # 2. Non-empty multi-arch targets with default vs --affected-since headers.
            def fake_find_nonempty(
                _fdir: str,
                pb: str,
                _odir: str,
                _with: Sequence[str],
                _flist: str,
            ) -> find_affected.GatheredResult:
                if pb == "core.x64":
                    return find_affected.GatheredResult(
                        pb,
                        [
                            find_affected.AffectedResult(
                                "//src:my_test(//build/toolchain/fuchsia:x64)",
                                False,
                            )
                        ],
                    )
                if pb == "core.arm64":
                    return find_affected.GatheredResult(
                        pb,
                        [
                            find_affected.AffectedResult(
                                "//src:my_test(//build/toolchain/fuchsia:arm64)",
                                False,
                            )
                        ],
                    )
                return find_affected.GatheredResult(pb, [])

            mock_find_tests.side_effect = fake_find_nonempty
            for cli_args, expected_header in (
                (
                    ["--no-style"],
                    "Found 1 affected test(s) matching your uncommitted files:",
                ),
                (
                    ["--no-style", "--affected-since", "HEAD~3"],
                    "Found 1 affected test(s) for changes since HEAD~3:",
                ),
            ):
                flags = args.parse_args(cli_args)
                flags.validate()
                rec = event.EventRecorder()
                rec.emit_init()
                await find_affected.show_affected_tests(exec_env, flags, rec)
                rec.emit_end()
                events = [ev async for ev in rec.iter()]
                all_msgs = "\n".join(
                    ev.payload.user_message.value
                    for ev in events
                    if ev.payload is not None
                    and ev.payload.user_message is not None
                )
                self.assertIn(expected_header, all_msgs)
                self.assertIn("//src:my_test (core.x64, core.arm64)", all_msgs)
                self.assertIn("fx add-test //src:my_test", all_msgs)

            # 3. Exception in one configuration cancels and awaits all sibling tasks
            # before tearing down out_tmp_dir/dirty_files_file and balances all spans.
            cleanup_checks: list[bool] = []
            sibling_gate = asyncio.Event()

            async def boom(
                _fdir: str,
                pb: str,
                odir: str,
                _with: Sequence[str],
                flist: str,
            ) -> find_affected.GatheredResult:
                if pb == "core.arm64":
                    raise TypeError("boom")
                try:
                    await sibling_gate.wait()
                except asyncio.CancelledError:
                    cleanup_checks.append(
                        os.path.isdir(os.path.dirname(odir))
                        and os.path.isfile(flist)
                    )
                    raise
                return find_affected.GatheredResult(pb, [])

            mock_find_tests.side_effect = boom
            rec_err = event.EventRecorder()
            rec_err.emit_init()
            with self.assertRaisesRegex(TypeError, r"^boom$"):
                await find_affected.get_affected_targets(
                    exec_env, recorder=rec_err
                )
            rec_err.emit_end()

            self.assertSequenceEqual(cleanup_checks, (True,) * 5)
            err_events = [ev async for ev in rec_err.iter()]
            err_started = {
                ev.id
                for ev in err_events
                if ev.id is not None and ev.starting and not ev.ending
            }
            err_ended = {
                ev.id
                for ev in err_events
                if ev.id is not None and ev.ending and not ev.starting
            }
            self.assertEqual(len(err_started), 8)
            self.assertEqual(err_started, err_ended)
