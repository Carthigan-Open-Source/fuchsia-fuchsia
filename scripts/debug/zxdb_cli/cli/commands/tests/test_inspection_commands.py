# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import contextlib
import unittest
from io import StringIO
from unittest.mock import Mock, patch

from cli.cli import main
from cli.tests.helpers import CLITestCase
from shared.protocol.aspace import AspaceRequest
from shared.protocol.async_backtrace import AsyncBacktraceRequest
from shared.protocol.console import ConsoleRequest
from shared.protocol.diagnose_hang import DiagnoseHangRequest
from shared.protocol.driver_list import DriverListRequest
from shared.protocol.evaluate import EvaluateRequest
from shared.protocol.get_state import GetStateRequest
from shared.protocol.handles import HandlesRequest
from shared.protocol.libs import LibsRequest
from shared.protocol.mem_read import MemReadRequest
from shared.protocol.modules import ModulesRequest
from shared.protocol.stack_trace import StackTraceRequest
from shared.protocol.sym_near import SymNearRequest
from shared.protocol.sym_search import SymSearchRequest
from shared.protocol.sym_stat import SymStatRequest
from shared.protocol.threads import ThreadsRequest
from shared.protocol.variables import VariablesRequest
from shared.protocol.wait_for_event import WaitForEventRequest


class TestInspectionCommands(CLITestCase):
    @patch("cli.cli.send_command")
    async def test_threads_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["threads"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(ThreadsRequest())

    @patch("cli.cli.send_command")
    async def test_json_option_stack_trace(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["--json", '{"command": "stack-trace", "thread_id": 1}']
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(thread_id=1, raw=False)
        )

    @patch("cli.cli.send_command")
    async def test_stack_trace_command_thread_id(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for cmd in ["stack-trace", "stack_trace", "stackTrace"]:
            mock_send.reset_mock()
            exit_code = await main([cmd, "-t", "1"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                StackTraceRequest(thread_id=1, raw=False)
            )

        mock_send.reset_mock()
        exit_code = await main(["stack-trace", "--thread-id", "1", "-r"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(thread_id=1, raw=True)
        )

        mock_send.reset_mock()
        exit_code = await main(
            [
                "stack-trace",
                "-t",
                "1",
                "--force-remote-unwind",
                "--unwinder",
                "fp",
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(
                thread_id=1,
                raw=False,
                force_remote_unwind=True,
                unwinder="fp",
            )
        )

    @patch("cli.cli.send_command")
    async def test_stack_trace_invalid_unwinder(self, mock_send: Mock) -> None:
        with contextlib.redirect_stderr(StringIO()):
            with self.assertRaises(SystemExit):
                await main(["stack-trace", "-t", "1", "--unwinder", "invalid"])
        mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_stack_trace_command_pid_flag(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["stack-trace", "-p", "12345"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(pid=12345, raw=False)
        )

    @patch("cli.cli.send_command")
    async def test_stack_trace_command_pid_and_raw_flag(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["stack-trace", "--pid", "12345", "-r"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(pid=12345, raw=True)
        )

    @patch("cli.cli.send_command")
    async def test_json_option_stack_trace_pid(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["--json", '{"command": "stack-trace", "pid": 12345}']
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            StackTraceRequest(pid=12345, raw=False)
        )

    @patch("cli.cli.send_command")
    async def test_stack_trace_missing_args(self, mock_send: Mock) -> None:
        with contextlib.redirect_stderr(StringIO()):
            with self.assertRaises(SystemExit):
                await main(["stack-trace"])
        mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_variables_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["variables", "--thread-id", "1", "--frame-index", "2"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            VariablesRequest(thread_id=1, frame_index=2)
        )

    @patch("cli.cli.send_command")
    async def test_variables_command_short_flag(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["variables", "-t", "1", "--frame-index", "2"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            VariablesRequest(thread_id=1, frame_index=2)
        )

    @patch("cli.cli.send_command")
    async def test_variables_command_default_frame_index(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["variables", "-t", "1"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            VariablesRequest(thread_id=1, frame_index=0)
        )

    @patch("cli.cli.send_command")
    async def test_locals_alias_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["locals", "-t", "1", "--frame-index", "2"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            VariablesRequest(thread_id=1, frame_index=2)
        )

    @patch("cli.cli.send_command")
    async def test_json_option_variables(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "variables", "thread_id": 1, "frame_index": 2}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            VariablesRequest(thread_id=1, frame_index=2)
        )

    @patch("cli.cli.send_command")
    async def test_evaluate_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["evaluate", "--thread-id", "1", "x", "+", "y"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            EvaluateRequest(
                thread_id=1,
                frame_index=0,
                expression="x + y",
                start=0,
                count=50,
            )
        )

    @patch("cli.cli.send_command")
    async def test_evaluate_command_short_flag(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["evaluate", "-t", "1", "x", "+", "y"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            EvaluateRequest(
                thread_id=1,
                frame_index=0,
                expression="x + y",
                start=0,
                count=50,
            )
        )

    @patch("cli.cli.send_command")
    async def test_print_alias_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["print", "--thread-id", "1", "x", "+", "y"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            EvaluateRequest(
                thread_id=1,
                frame_index=0,
                expression="x + y",
                start=0,
                count=50,
            )
        )

    @patch("cli.cli.send_command")
    async def test_evaluate_command_options(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "evaluate",
                "--thread-id",
                "1",
                "x",
                "--frame-index",
                "2",
                "--start",
                "5",
                "--count",
                "10",
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            EvaluateRequest(
                thread_id=1, frame_index=2, expression="x", start=5, count=10
            )
        )

    @patch("cli.cli.send_command")
    async def test_json_option_evaluate(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "evaluate", "thread_id": 1, "frame_index": 2, "expression": "x", "start": 5, "count": 10}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            EvaluateRequest(
                thread_id=1, frame_index=2, expression="x", start=5, count=10
            )
        )

    @patch("cli.cli.send_command")
    async def test_console_command_without_thread_id(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["console", "sym-stat"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            ConsoleRequest(
                input="sym-stat",
                thread_id=None,
                frame_index=0,
            )
        )

    @patch("cli.cli.send_command")
    async def test_console_command_with_thread_and_frame(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "console",
                "-t",
                "1",
                "--frame-index",
                "2",
                "disassemble",
                "--num=5",
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            ConsoleRequest(
                input="disassemble --num=5",
                thread_id=1,
                frame_index=2,
            )
        )

    @patch("cli.cli.send_command")
    async def test_console_command_aliases(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for alias in ["cmd", "console-command", "console_command"]:
            mock_send.reset_mock()
            exit_code = await main([alias, "ps"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                ConsoleRequest(input="ps", thread_id=None, frame_index=0)
            )

    @patch("cli.cli.send_command")
    async def test_json_option_console(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "console", "input": "regs", "thread_id": 1, "frame_index": 2}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            ConsoleRequest(input="regs", thread_id=1, frame_index=2)
        )

    @patch("cli.cli.send_command")
    async def test_console_command_missing_input(self, mock_send: Mock) -> None:
        with contextlib.redirect_stderr(StringIO()):
            exit_code = await main(["console"])
        self.assertEqual(exit_code, 1)
        mock_send.assert_not_called()

        with contextlib.redirect_stderr(StringIO()):
            exit_code = await main(
                ["--json", '{"command": "console", "input": "   "}']
            )
        self.assertEqual(exit_code, 1)
        mock_send.assert_not_called()

        with contextlib.redirect_stderr(StringIO()):
            exit_code = await main(["console", "--frame-index", "2", "regs"])
        self.assertEqual(exit_code, 1)
        mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_get_state_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for cmd in ["get-state", "get_state", "getState"]:
            mock_send.reset_mock()
            exit_code = await main([cmd])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(GetStateRequest())

    @patch("cli.cli.send_command")
    async def test_json_option_get_state(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["--json", '{"command": "get-state"}'])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(GetStateRequest())

    @patch("cli.cli.send_command")
    async def test_wait_for_event_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for cmd in ["wait-for-event", "wait_for_event", "waitForEvent"]:
            mock_send.reset_mock()
            exit_code = await main([cmd, "--last-seen-seq", "10"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                WaitForEventRequest(last_seen_seq=10, timeout=10)
            )

    @patch("cli.cli.send_command")
    async def test_json_option_wait_for_event(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["--json", '{"command": "wait-for-event", "last_seen_seq": 10}']
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(WaitForEventRequest(last_seen_seq=10))

    @patch("cli.cli.send_command")
    async def test_async_backtrace_command_default(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["async-backtrace"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AsyncBacktraceRequest(pid=None))

    @patch("cli.cli.send_command")
    async def test_async_backtrace_command_with_pid(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["async-backtrace", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AsyncBacktraceRequest(pid=1234))

        mock_send.reset_mock()
        exit_code = await main(["async-backtrace", "--pid", "5678"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AsyncBacktraceRequest(pid=5678))

    @patch("cli.cli.send_command")
    async def test_async_backtrace_command_aliases(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        for alias in [
            "abt",
            "async_backtrace",
            "asyncBacktrace",
            "async-tasks",
            "async_tasks",
            "asyncTasks",
            "tasks",
        ]:
            mock_send.reset_mock()
            exit_code = await main([alias, "-p", "1234"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(AsyncBacktraceRequest(pid=1234))

    @patch("cli.cli.send_command")
    async def test_json_option_async_backtrace(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["--json", '{"command": "async-backtrace", "pid": 1234}']
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AsyncBacktraceRequest(pid=1234))

    @patch("cli.cli.send_command")
    async def test_aspace_command_default(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["aspace"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AspaceRequest(pid=None, address=None))

    @patch("cli.cli.send_command")
    async def test_aspace_command_with_pid_and_address(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(["aspace", "0x1000", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=1234, address="0x1000")
        )

        mock_send.reset_mock()
        exit_code = await main(["aspace", "4096", "--pid", "5678"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=5678, address="4096")
        )

        mock_send.reset_mock()
        exit_code = await main(["aspace", "0", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AspaceRequest(pid=1234, address="0"))

        mock_send.reset_mock()
        exit_code = await main(["aspace", "0xffffffff80000000", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=1234, address="0xffffffff80000000")
        )

        # -a / --address is not accepted; only positional address is supported.
        mock_send.reset_mock()
        with contextlib.redirect_stderr(StringIO()):
            with self.assertRaises(SystemExit):
                await main(["aspace", "--address", "0x1000"])
        mock_send.assert_not_called()

        for bad_args in (
            ["aspace", "0x10000000000000000"],
            ["aspace", "not_an_addr"],
        ):
            mock_send.reset_mock()
            stderr = StringIO()
            with contextlib.redirect_stderr(stderr):
                exit_code = await main(bad_args)
            self.assertEqual(exit_code, 1)
            mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_aspace_command_alias(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["as", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AspaceRequest(pid=1234, address=None))

    @patch("cli.cli.send_command")
    async def test_json_option_aspace(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "aspace", "pid": 1234, "address": "0x1000"}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=1234, address="0x1000")
        )

        mock_send.reset_mock()
        exit_code = await main(
            [
                "--json",
                '{"command": "aspace", "pid": 1234, "address": "0x0"}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=1234, address="0x0")
        )

        mock_send.reset_mock()
        exit_code = await main(
            [
                "--json",
                '{"command": "as", "pid": 1234}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(AspaceRequest(pid=1234))

        # Integer address in JSON is rejected.
        mock_send.reset_mock()
        with contextlib.redirect_stderr(StringIO()):
            exit_code = await main(
                [
                    "--json",
                    '{"command": "aspace", "pid": 1234, "address": 4096}',
                ]
            )
        self.assertEqual(exit_code, 1)
        mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_handles_command_default(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["handles"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest())

    @patch("cli.cli.send_command")
    async def test_handles_command_with_flags(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["handles", "-p", "1234", "--handle", "42"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest(pid=1234, handle=42))

        mock_send.reset_mock()
        exit_code = await main(["handles", "-p", "1234", "--handle", "0x1003"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            HandlesRequest(pid=1234, handle=0x1003)
        )

        mock_send.reset_mock()
        exit_code = await main(["handles", "--pid", "1234", "-k", "9999"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest(pid=1234, koid=9999))

        mock_send.reset_mock()
        exit_code = await main(["handle", "-p", "1234", "--koid", "0x292e"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest(pid=1234, koid=0x292E))

        mock_send.reset_mock()
        exit_code = await main(["handles", "-p", "1234", "-f", "vmo"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            HandlesRequest(pid=1234, filter="vmo")
        )

        mock_send.reset_mock()
        exit_code = await main(["handles", "-p", "1234", "--filter", "channel"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            HandlesRequest(pid=1234, filter="channel")
        )

    @patch("cli.cli.send_command")
    async def test_handles_command_invalid_args(self, mock_send: Mock) -> None:
        for bad_args in (
            ["handles", "--handle", "42", "-k", "9999"],
            ["handles", "--handle", "0"],
            ["handles", "--handle", "-1"],
            ["handles", "--handle", "not_a_number"],
            ["handles", "--handle", "0x8000000000000000"],
            ["handles", "-k", "0"],
            ["handles", "-k", "-5"],
            ["handles", "-k", "bad_koid"],
            ["handles", "-k", "0x8000000000000000"],
        ):
            mock_send.reset_mock()
            stderr = StringIO()
            with contextlib.redirect_stderr(stderr):
                with self.assertRaises(SystemExit):
                    await main(bad_args)
            self.assertNotIn("_parse_positive_int", stderr.getvalue())
            mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_json_option_handles(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "handles", "pid": 1234, "koid": 9999}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest(pid=1234, koid=9999))

        mock_send.reset_mock()
        exit_code = await main(
            [
                "--json",
                '{"command": "handle", "pid": 1234, "handle": 42}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(HandlesRequest(pid=1234, handle=42))

        mock_send.reset_mock()
        exit_code = await main(
            [
                "--json",
                '{"command": "handles", "pid": 1234, "filter": "vmo"}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            HandlesRequest(pid=1234, filter="vmo")
        )

    @patch("cli.cli.send_command")
    async def test_sym_stat_command_default(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["sym-stat"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(SymStatRequest(pid=None))

    @patch("cli.cli.send_command")
    async def test_sym_stat_command_with_flags(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["sym-stat", "-p", "1234"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(SymStatRequest(pid=1234))

    @patch("cli.cli.send_command")
    async def test_sym_stat_command_aliases(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for alias in ["sym_stat", "symStat"]:
            mock_send.reset_mock()
            exit_code = await main([alias, "--pid", "1234"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(SymStatRequest(pid=1234))

    @patch("cli.cli.send_command")
    async def test_json_option_sym_stat(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "sym-stat", "pid": 1234}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(SymStatRequest(pid=1234))

    @patch("cli.cli.send_command")
    async def test_process_inspection_commands(self, mock_send: Mock) -> None:
        mock_send.return_value = 0

        exit_code = await main(
            ["modules", "-p", "48291", "-f", "xhci", "--reload"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            ModulesRequest(pid=48291, filter="xhci", force_reload=True)
        )

        mock_send.reset_mock()
        exit_code = await main(
            ["aspace", "0x530b010dc000", "-p", "48291", "-f", "mmio"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            AspaceRequest(pid=48291, address="0x530b010dc000", filter="mmio")
        )

        mock_send.reset_mock()
        exit_code = await main(
            ["handles", "-p", "48291", "--filter", "interrupt"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            HandlesRequest(pid=48291, filter="interrupt")
        )

        mock_send.reset_mock()
        exit_code = await main(
            ["mem-read", "0x7ffee1234000", "-s", "32", "-p", "48291"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            MemReadRequest(address="0x7ffee1234000", size=32, pid=48291)
        )

        # Non-zero --frame-index without --thread-id is rejected.
        mock_send.reset_mock()
        stderr = StringIO()
        with patch("sys.stderr", stderr):
            exit_code = await main(
                ["mem-read", "0x7ffee1234000", "--frame-index", "2"]
            )
        self.assertEqual(exit_code, 1)
        self.assertIn(
            "--thread-id is required when specifying a non-zero --frame-index",
            stderr.getvalue(),
        )
        mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_driver_list_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0

        exit_code = await main(["driver-list"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(DriverListRequest(filter=None))

        mock_send.reset_mock()
        exit_code = await main(["driver-list", "usb"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(DriverListRequest(filter="usb"))

        mock_send.reset_mock()
        exit_code = await main(["driver-hosts", "--filter", "xhci"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(DriverListRequest(filter="xhci"))

        mock_send.reset_mock()
        with patch("sys.stderr", StringIO()):
            exit_code = await main(["driver-list", "usb", "--filter", "xhci"])
            self.assertEqual(exit_code, 1)
            mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_diagnose_hang_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            ["diagnose-hang", "-p", "48291", "--no-auto-resume"]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            DiagnoseHangRequest(pid=48291, auto_resume=False)
        )

    @patch("cli.cli.send_command")
    async def test_libs_command(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["libs"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(LibsRequest(pid=None, reload=False))

        mock_send.reset_mock()
        exit_code = await main(["libs", "-p", "1234", "-r"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(LibsRequest(pid=1234, reload=True))

        mock_send.reset_mock()
        exit_code = await main(["libs", "--pid", "1234", "--reload"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(LibsRequest(pid=1234, reload=True))

        mock_send.reset_mock()
        exit_code = await main(
            ["--json", '{"command": "libs", "pid": 1234, "reload": true}']
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(LibsRequest(pid=1234, reload=True))

    @patch("cli.cli.send_command")
    async def test_sym_search_command_defaults(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["sym-search"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(SymSearchRequest())

    @patch("cli.cli.send_command")
    async def test_sym_search_command_with_args(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(["sym-search", "my_func", "-p", "1234", "--all"])
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            SymSearchRequest(
                pattern="my_func",
                pid=1234,
                all=True,
            )
        )

    @patch("cli.cli.send_command")
    async def test_sym_search_command_aliases(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for alias in ["sym_search", "symSearch"]:
            mock_send.reset_mock()
            exit_code = await main([alias, "foo", "-a"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                SymSearchRequest(pattern="foo", all=True)
            )

    @patch("cli.cli.send_command")
    async def test_json_option_sym_search(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for cmd in ["sym-search", "sym_search", "symSearch"]:
            mock_send.reset_mock()
            exit_code = await main(
                [
                    "--json",
                    (
                        f'{{"command": "{cmd}", "pattern": "bar", "pid": 1234,'
                        ' "all": true}'
                    ),
                ]
            )
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                SymSearchRequest(
                    pattern="bar",
                    pid=1234,
                    all=True,
                )
            )

    @patch("cli.cli.send_command")
    async def test_sym_near_command_and_aliases(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        for cmd in ["sym-near", "sn", "sym_near", "symNear"]:
            mock_send.reset_mock()
            exit_code = await main([cmd, "0x101024"])
            self.assertEqual(exit_code, 0)
            mock_send.assert_called_once_with(
                SymNearRequest(
                    command="sym-near",
                    address="0x101024",
                    pid=None,
                    thread_id=None,
                    frame_index=0,
                )
            )

    @patch("cli.cli.send_command")
    async def test_sym_near_command_options_and_expression(
        self, mock_send: Mock
    ) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "sym-near",
                "-t",
                "5678",
                "-f",
                "2",
                "$reg(rax)",
                "+",
                "8",
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            SymNearRequest(
                address="$reg(rax) + 8",
                thread_id=5678,
                frame_index=2,
            )
        )

    @patch("cli.cli.send_command")
    async def test_sym_near_command_invalid_args(self, mock_send: Mock) -> None:
        for bad_args in (
            ["sym-near", "   "],
            ["sym-near", "-p", "1234", "-f", "1", "0x1000"],
            ["sym-near", "-t", "5", "-f", "-1", "0x1000"],
            ["sym-near", "-t", "0", "0x1000"],
            ["sym-near", "-p", "1234", "-t", "5", "0x1000"],
        ):
            mock_send.reset_mock()
            with contextlib.redirect_stderr(StringIO()):
                exit_code = await main(bad_args)
            self.assertEqual(exit_code, 1, bad_args)
            mock_send.assert_not_called()

    @patch("cli.cli.send_command")
    async def test_json_option_sym_near(self, mock_send: Mock) -> None:
        mock_send.return_value = 0
        exit_code = await main(
            [
                "--json",
                '{"command": "sym-near", "pid": 1234, "address": "0x101024"}',
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            SymNearRequest(pid=1234, address="0x101024")
        )

        mock_send.reset_mock()
        exit_code = await main(
            [
                "--json",
                (
                    '{"command": "sn", "address": "$rip", "threadId": 5,'
                    ' "frame_index": 1}'
                ),
            ]
        )
        self.assertEqual(exit_code, 0)
        mock_send.assert_called_once_with(
            SymNearRequest(address="$rip", thread_id=5, frame_index=1)
        )

        for bad_json in (
            '{"command": "sym-near", "address": "   "}',
            '{"command": "sym-near", "address": "0x1000", "frame_index": 1}',
        ):
            mock_send.reset_mock()
            with contextlib.redirect_stderr(StringIO()):
                exit_code = await main(["--json", bad_json])
            self.assertEqual(exit_code, 1, bad_json)
            mock_send.assert_not_called()


if __name__ == "__main__":
    unittest.main()
