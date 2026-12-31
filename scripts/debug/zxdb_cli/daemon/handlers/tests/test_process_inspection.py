# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import unittest
from typing import Any
from unittest.mock import AsyncMock, Mock, patch

from daemon.daemon import Daemon
from daemon.tests.helpers import DaemonTestCase
from pydap.client import DapError
from pydap.dap_types import StackFrame
from pydap.models import StackTraceResponse, StackTraceResponseBody
from shared.protocol.aspace import AspaceRequest, AspaceResponse
from shared.protocol.handles import HandlesRequest, HandlesResponse
from shared.protocol.libs import LibModuleEntry, LibsRequest, LibsResponse
from shared.protocol.mem_read import MemReadRequest, MemReadResponse
from shared.protocol.modules import ModulesRequest, ModulesResponse
from shared.protocol.sym_near import SymNearRequest, SymNearResponse
from shared.protocol.sym_search import (
    SymSearchModuleResult,
    SymSearchRequest,
    SymSearchResponse,
)
from shared.protocol.sym_stat import SymStatRequest, SymStatResponse
from zxdb_dap import (
    ZxdbAddressRegion,
    ZxdbAspaceArguments,
    ZxdbAspaceResponse,
    ZxdbAspaceResponseBody,
    ZxdbHandleInfo,
    ZxdbHandlesArguments,
    ZxdbHandlesResponse,
    ZxdbHandlesResponseBody,
    ZxdbHandleVmoInfo,
    ZxdbLibsArguments,
    ZxdbLibsResponse,
    ZxdbLibsResponseBody,
    ZxdbModuleInfo,
    ZxdbModuleSymbolSearchResults,
    ZxdbModuleSymbolStatus,
    ZxdbSymbolIndexStatus,
    ZxdbSymNearArguments,
    ZxdbSymNearResponse,
    ZxdbSymNearResponseBody,
    ZxdbSymSearchArguments,
    ZxdbSymSearchResponse,
    ZxdbSymSearchResponseBody,
    ZxdbSymStatArguments,
    ZxdbSymStatResponse,
    ZxdbSymStatResponseBody,
)


class TestProcessInspectionHandlers(DaemonTestCase):
    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_m2_process_inspection_commands(
        self, mock_dap_client_class: Mock
    ) -> None:
        """Verifies zero-pause process inspection handlers (`modules`, `aspace`, `handles`, `mem-read`)."""
        mock_dap_client = mock_dap_client_class.return_value
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()
        daemon.get_or_create_process(48291, name="driver_host:pdev")

        executed_commands: list[str] = []

        async def console_side_effect(args: Any) -> Mock:
            cmd = args.command
            executed_commands.append(cmd)
            resp = Mock(success=True)
            if cmd.startswith("process 1 mem-read --size=16 -- "):
                resp.body = Mock(
                    output=(
                        "0x7ffee1234000:  01 02 03 04 05 06 07 08-09 0a 0b 0c"
                        " 0d 0e 0f 10  |................\n"
                    )
                )
            elif cmd == "process 2 mem-read --size=8 -- $rsp - 8":
                resp.body = Mock(
                    output="0x7ffee9990000:  aa bb cc dd ee ff 00 11  |........\n"
                )
            else:
                resp.body = Mock(output="ok")
            return resp

        mock_dap_client.zxdb_console_command = AsyncMock(
            side_effect=console_side_effect
        )

        async def aspace_side_effect(
            args: ZxdbAspaceArguments,
        ) -> ZxdbAspaceResponse:
            regions: list[ZxdbAddressRegion]
            if args.process_id == 48291:
                regions = [
                    ZxdbAddressRegion(
                        name="proc-vmar",
                        base=0x200000,
                        size=0x7FFFFFFFFFE00000,
                        depth=0,
                        mmu_flags="---",
                    ),
                    ZxdbAddressRegion(
                        name="mmio-xhci",
                        base=0x954E4000,
                        size=16384,
                        depth=1,
                        mmu_flags="rw-",
                        vmo_koid=4242,
                        vmo_offset=0,
                        committed_pages=4,
                        committed_bytes=16384,
                    ),
                ]
            elif args.process_id == 99999:
                regions = [
                    ZxdbAddressRegion(
                        name="other-vmo",
                        base=0x5000FFFF000,
                        size=4096,
                        depth=1,
                        mmu_flags="r--",
                        vmo_koid=7777,
                        vmo_offset=0,
                        committed_pages=1,
                        committed_bytes=4096,
                    ),
                ]
            else:
                regions = []
            return ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Aspace",
                body=ZxdbAspaceResponseBody(regions=regions),
            )

        mock_dap_client.zxdb_aspace = AsyncMock(side_effect=aspace_side_effect)

        async def sym_stat_side_effect(
            args: ZxdbSymStatArguments,
        ) -> ZxdbSymStatResponse:
            modules: list[ZxdbModuleSymbolStatus]
            if args.process_id == 48291:
                modules = [
                    ZxdbModuleSymbolStatus(
                        name="libxhci.so",
                        base=0x40050123000,
                        build_id="4a8f19c2",
                        symbols_loaded=True,
                        symbol_file="/build-id/4a/8f19c2.debug",
                        files_indexed=42,
                        functions_indexed=318,
                    ),
                    ZxdbModuleSymbolStatus(
                        name="libdriver_runtime.so",
                        base=0x40080200000,
                        build_id="99aabbcc",
                        symbols_loaded=False,
                    ),
                ]
            elif args.process_id == 99999:
                modules = [
                    ZxdbModuleSymbolStatus(
                        name="libother.so",
                        base=0x50010000000,
                        build_id="deadbeef",
                        symbols_loaded=True,
                    ),
                ]
            else:
                modules = []
            return ZxdbSymStatResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.SymStat",
                body=ZxdbSymStatResponseBody(modules=modules),
            )

        mock_dap_client.zxdb_sym_stat = AsyncMock(
            side_effect=sym_stat_side_effect
        )

        async def libs_side_effect(
            args: ZxdbLibsArguments,
        ) -> ZxdbLibsResponse:
            modules: list[ZxdbModuleInfo]
            if args.process_id == 48291:
                modules = [
                    ZxdbModuleInfo(
                        load_address=0x40050123000,
                        name="libxhci.so",
                        build_id="4a8f19c2",
                    ),
                    ZxdbModuleInfo(
                        load_address=0x40080200000,
                        name="libdriver_runtime.so",
                        build_id="99aabbcc",
                    ),
                ]
            elif args.process_id == 99999:
                modules = [
                    ZxdbModuleInfo(
                        load_address=0x50010000000,
                        name="libother.so",
                        build_id="deadbeef",
                    ),
                ]
            else:
                modules = []
            return ZxdbLibsResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Libs",
                body=ZxdbLibsResponseBody(modules=modules),
            )

        mock_dap_client.zxdb_libs = AsyncMock(side_effect=libs_side_effect)

        # 1. modules (filtered and unfiltered, verifying loaded and unloaded fields)
        mod_all_resp = await daemon.registry.handle("modules", ModulesRequest())
        self.assertTrue(mod_all_resp.success)
        assert isinstance(mod_all_resp.body, ModulesResponse)
        self.assertEqual(mod_all_resp.body.pid, 48291)
        self.assertEqual(len(mod_all_resp.body.modules), 2)
        unloaded = mod_all_resp.body.modules[1]
        self.assertEqual(unloaded.name, "libdriver_runtime.so")
        self.assertEqual(unloaded.build_id, "99aabbcc")
        self.assertFalse(unloaded.symbols_loaded)
        self.assertIsNone(unloaded.symbol_file)
        self.assertIsNone(unloaded.files_indexed)
        self.assertIsNone(unloaded.functions_indexed)

        async def handles_side_effect(
            args: ZxdbHandlesArguments,
        ) -> ZxdbHandlesResponse:
            handles: list[ZxdbHandleInfo]
            if args.process_id == 48291:
                handles = [
                    ZxdbHandleInfo(
                        handle_value=0x1003,
                        type="ZX_OBJ_TYPE_INTERRUPT",
                        koid=0x292E,
                        related_koid=0,
                        rights=["ZX_RIGHT_DUPLICATE", "ZX_RIGHT_WAIT"],
                    ),
                    ZxdbHandleInfo(
                        handle_value=0,
                        type="ZX_OBJ_TYPE_VMO",
                        koid=0x1092,
                        vmo=ZxdbHandleVmoInfo(
                            name="mmio-xhci",
                            size_bytes=0x4000,
                            cache_policy="ZX_CACHE_POLICY_UNCACHED_DEVICE",
                        ),
                    ),
                    ZxdbHandleInfo(
                        handle_value=0x1007,
                        type="<unknown (33)>",
                        koid=0x3000,
                    ),
                ]
            elif args.process_id == 99999:
                handles = [
                    ZxdbHandleInfo(
                        handle_value=0x2001,
                        type="ZX_OBJ_TYPE_CHANNEL",
                        koid=0x8888,
                    )
                ]
            else:
                handles = []
            return ZxdbHandlesResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Handles",
                body=ZxdbHandlesResponseBody(handles=handles),
            )

        mock_dap_client.zxdb_handles = AsyncMock(
            side_effect=handles_side_effect
        )

        # 1. modules
        mod_resp = await daemon.registry.handle(
            "modules", ModulesRequest(filter="xhci")
        )
        self.assertTrue(mod_resp.success)
        assert isinstance(mod_resp.body, ModulesResponse)
        self.assertEqual(mod_resp.body.pid, 48291)
        self.assertEqual(len(mod_resp.body.modules), 1)
        m0 = mod_resp.body.modules[0]
        self.assertEqual(m0.name, "libxhci.so")
        self.assertEqual(m0.base, "0x40050123000")
        self.assertEqual(m0.build_id, "4a8f19c2")
        self.assertTrue(m0.symbols_loaded)
        self.assertEqual(m0.files_indexed, 42)
        self.assertEqual(m0.functions_indexed, 318)

        # 2. aspace
        as_resp = await daemon.registry.handle(
            "aspace", AspaceRequest(filter="mmio")
        )
        self.assertTrue(as_resp.success)
        assert isinstance(as_resp.body, AspaceResponse)
        self.assertEqual(as_resp.body.process_id, 48291)
        self.assertEqual(len(as_resp.body.regions), 1)
        r0 = as_resp.body.regions[0]
        self.assertEqual(r0.name, "mmio-xhci")
        self.assertEqual(r0.vmo_koid, 4242)
        self.assertEqual(r0.committed_pages, 4)
        self.assertEqual(r0.committed_bytes, 16384)

        # 3. handles with type filter
        h_resp = await daemon.registry.handle(
            "handles", HandlesRequest(filter="interrupt")
        )
        self.assertTrue(h_resp.success)
        assert isinstance(h_resp.body, HandlesResponse)
        self.assertEqual(h_resp.body.process_id, 48291)
        self.assertEqual(len(h_resp.body.handles), 1)
        h0 = h_resp.body.handles[0]
        self.assertEqual(h0.handle_value, 0x1003)
        self.assertEqual(h0.type, "ZX_OBJ_TYPE_INTERRUPT")
        self.assertEqual(h0.koid, 0x292E)
        self.assertEqual(h0.rights, ["ZX_RIGHT_DUPLICATE", "ZX_RIGHT_WAIT"])

        # 3b. handles with unknown type and mapped VMO metadata
        h_all_resp = await daemon.registry.handle("handles", HandlesRequest())
        self.assertTrue(h_all_resp.success)
        assert isinstance(h_all_resp.body, HandlesResponse)
        self.assertEqual(len(h_all_resp.body.handles), 3)
        self.assertIsNotNone(h_all_resp.body.handles[1].vmo)
        assert h_all_resp.body.handles[1].vmo is not None
        self.assertEqual(h_all_resp.body.handles[1].vmo.name, "mmio-xhci")
        self.assertEqual(
            h_all_resp.body.handles[1].vmo.cache_policy,
            "ZX_CACHE_POLICY_UNCACHED_DEVICE",
        )
        self.assertEqual(h_all_resp.body.handles[2].type, "<unknown (33)>")

        # 4. mem-read without pausing any thread
        mr_resp = await daemon.registry.handle(
            "mem-read", MemReadRequest(address="0x7ffee1234000", size=16)
        )
        self.assertTrue(mr_resp.success)
        assert isinstance(mr_resp.body, MemReadResponse)
        self.assertEqual(mr_resp.body.address, "0x7ffee1234000")
        self.assertEqual(mr_resp.body.size, 16)
        self.assertEqual(
            mr_resp.body.u32_le,
            ["0x04030201", "0x08070605", "0x0c0b0a09", "0x100f0e0d"],
        )
        self.assertEqual(
            mr_resp.body.u64_le,
            ["0x0807060504030201", "0x100f0e0d0c0b0a09"],
        )

        # 5. Multiple processes without --pid returns error
        daemon.get_or_create_process(99999, name="driver_host:other")
        for cmd_name, req_obj in (
            ("modules", ModulesRequest()),
            ("aspace", AspaceRequest()),
            ("handles", HandlesRequest()),
            ("mem-read", MemReadRequest(address="0x1000", size=16)),
        ):
            multi_resp = await daemon.registry.handle(cmd_name, req_obj)
            self.assertFalse(multi_resp.success)
            self.assertIn("Multiple processes active", multi_resp.message or "")

        # 6. Multi-process --pid selection scopes commands to `process 2`
        executed_commands.clear()
        mod2_resp = await daemon.registry.handle(
            "modules", ModulesRequest(pid=99999)
        )
        self.assertTrue(mod2_resp.success)
        assert isinstance(mod2_resp.body, ModulesResponse)
        self.assertEqual(mod2_resp.body.pid, 99999)
        self.assertEqual(len(mod2_resp.body.modules), 1)
        self.assertEqual(mod2_resp.body.modules[0].name, "libother.so")
        self.assertEqual(mod2_resp.body.modules[0].build_id, "deadbeef")

        as2_resp = await daemon.registry.handle(
            "aspace",
            AspaceRequest(pid=99999, address="0x5000ffff000"),
        )
        self.assertTrue(as2_resp.success)
        assert isinstance(as2_resp.body, AspaceResponse)
        self.assertEqual(as2_resp.body.process_id, 99999)
        self.assertEqual(len(as2_resp.body.regions), 1)
        self.assertEqual(as2_resp.body.regions[0].name, "other-vmo")

        h2_resp = await daemon.registry.handle(
            "handles", HandlesRequest(pid=99999)
        )
        self.assertTrue(h2_resp.success)
        assert isinstance(h2_resp.body, HandlesResponse)
        self.assertEqual(h2_resp.body.process_id, 99999)
        self.assertEqual(len(h2_resp.body.handles), 1)
        self.assertEqual(h2_resp.body.handles[0].koid, 0x8888)

        mr2_resp = await daemon.registry.handle(
            "mem-read",
            MemReadRequest(pid=99999, address="$rsp - 8", size=8),
        )
        self.assertTrue(mr2_resp.success)
        assert isinstance(mr2_resp.body, MemReadResponse)
        self.assertEqual(mr2_resp.body.address, "0x7ffee9990000")
        self.assertEqual(
            executed_commands,
            [
                "process 2 mem-read --size=8 -- $rsp - 8",
            ],
        )

        # 7. Unknown --pid is rejected across all four commands
        for cmd_name, req_obj in (
            ("modules", ModulesRequest(pid=11111)),
            ("aspace", AspaceRequest(pid=11111)),
            ("handles", HandlesRequest(pid=11111)),
            ("mem-read", MemReadRequest(pid=11111, address="0x1000", size=16)),
        ):
            unknown_resp = await daemon.registry.handle(cmd_name, req_obj)
            self.assertFalse(unknown_resp.success)
            self.assertEqual(unknown_resp.message, "Process 11111 not found")

        # 8. Non-zero frame_index without thread_id in mem-read is rejected
        bad_frame_resp = await daemon.registry.handle(
            "mem-read",
            MemReadRequest(pid=48291, address="0x1000", size=16, frame_index=1),
        )
        self.assertFalse(bad_frame_resp.success)
        self.assertEqual(
            bad_frame_resp.message,
            "thread_id is required when specifying a non-zero frame_index",
        )


class TestAspaceHandler(DaemonTestCase):
    def _create_daemon(
        self, connected: bool = True, with_process: bool = True
    ) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock() if connected else None
        if with_process:
            daemon.get_or_create_process(1001, name="proc1")
        return daemon

    def test_aspace_registration(self) -> None:
        daemon = Daemon(port=15678)
        self.assertIn("aspace", daemon.registry.handlers)

    async def test_handle_aspace_not_connected(self) -> None:
        daemon = self._create_daemon(connected=False, with_process=False)
        resp = await daemon.registry.handle("aspace", AspaceRequest())
        self.assertFalse(resp.success)
        self.assertIn("Not connected to zxdb DAP server", resp.message or "")

    async def test_handle_aspace_no_processes(self) -> None:
        daemon = self._create_daemon(with_process=False)
        resp = await daemon.registry.handle("aspace", AspaceRequest())
        self.assertFalse(resp.success)
        self.assertIn("No active processes found", resp.message or "")

    async def test_handle_aspace_ambiguous_processes(self) -> None:
        daemon = self._create_daemon()
        daemon.get_or_create_process(1002, name="proc2")
        resp = await daemon.registry.handle("aspace", AspaceRequest())
        self.assertFalse(resp.success)
        self.assertIn(
            "Multiple processes active; please specify a PID with --pid / -p",
            resp.message or "",
        )

    async def test_handle_aspace_pid_not_found(self) -> None:
        daemon = self._create_daemon()
        resp = await daemon.registry.handle("aspace", AspaceRequest(pid=9999))
        self.assertFalse(resp.success)
        self.assertIn("Process 9999 not found", resp.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_success_explicit_pid_and_address(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()

        mock_dap_client.zxdb_aspace = AsyncMock(
            return_value=ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Aspace",
                body=ZxdbAspaceResponseBody(
                    regions=[
                        ZxdbAddressRegion(
                            name="zero-region",
                            base=0,
                            size=0x1000,
                            depth=1,
                            mmu_flags="r--",
                        ),
                        ZxdbAddressRegion(
                            name="blob-123",
                            base=0x10002000,
                            size=0x4000,
                            depth=2,
                            mmu_flags="r-x",
                            vmo_koid=5555,
                            vmo_offset=0x1000,
                            committed_pages=4,
                            committed_bytes=16384,
                        ),
                        ZxdbAddressRegion(
                            name="high-kernel",
                            base=-(1 << 63) + 0x2000,
                            size=0x1000,
                            depth=2,
                            mmu_flags="r--",
                        ),
                    ]
                ),
            )
        )

        resp = await daemon.registry.handle(
            "aspace", AspaceRequest(pid=1001, address="0x10003000")
        )
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_aspace.assert_called_once_with(
            ZxdbAspaceArguments(process_id=1001, address=0x10003000)
        )
        self.assertIsNotNone(resp.body)
        assert isinstance(resp.body, AspaceResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(len(resp.body.regions), 3)
        self.assertEqual(resp.body.regions[0].base, "0x0")
        self.assertEqual(resp.body.regions[1].name, "blob-123")
        self.assertEqual(resp.body.regions[1].base, "0x10002000")
        self.assertEqual(resp.body.regions[1].committed_bytes, 16384)
        self.assertEqual(resp.body.regions[2].base, "0x8000000000002000")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_address_parsing_and_bounds(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()

        mock_dap_client.zxdb_aspace = AsyncMock(
            return_value=ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Aspace",
                body=ZxdbAspaceResponseBody(regions=[]),
            )
        )

        max_int64 = (1 << 63) - 1
        for raw_addr, expected_int in (
            ("0", 0),
            ("0x0", 0),
            ("0X0", 0),
            ("4096", 4096),
            ("0x1000", 0x1000),
            ("0X1000", 0x1000),
            (str(max_int64), max_int64),
            ("0x7fffffffffffffff", max_int64),
        ):
            mock_dap_client.zxdb_aspace.reset_mock()
            resp = await daemon.registry.handle(
                "aspace", AspaceRequest(pid=1001, address=raw_addr)
            )
            self.assertTrue(resp.success, raw_addr)
            mock_dap_client.zxdb_aspace.assert_called_once_with(
                ZxdbAspaceArguments(process_id=1001, address=expected_int)
            )

        # Unsigned 64-bit values >= 2^63 exceed signed 64-bit DAP bounds.
        for oob_addr in ("0x8000000000000000", str(1 << 63)):
            mock_dap_client.zxdb_aspace.reset_mock()
            resp = await daemon.registry.handle(
                "aspace", AspaceRequest(pid=1001, address=oob_addr)
            )
            self.assertFalse(resp.success, oob_addr)
            self.assertIn("signed 64-bit", resp.message or "", oob_addr)
            mock_dap_client.zxdb_aspace.assert_not_called()

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_success_default_single_process(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()

        mock_dap_client.zxdb_aspace = AsyncMock(
            return_value=ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Aspace",
                body=ZxdbAspaceResponseBody(regions=[]),
            )
        )

        resp = await daemon.registry.handle("aspace", AspaceRequest())
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_aspace.assert_called_once_with(
            ZxdbAspaceArguments(process_id=1001, address=None)
        )
        assert isinstance(resp.body, AspaceResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(resp.body.regions, [])

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_filter_excludes_zero_vmo_koid(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()

        mock_dap_client.zxdb_aspace = AsyncMock(
            return_value=ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Aspace",
                body=ZxdbAspaceResponseBody(
                    regions=[
                        ZxdbAddressRegion(
                            name="root-vmar",
                            base=0x1000,
                            size=0x10000,
                            depth=0,
                            mmu_flags="---",
                            vmo_koid=0,
                        ),
                        ZxdbAddressRegion(
                            name="mapped-vmo",
                            base=0x2000,
                            size=0x1000,
                            depth=1,
                            mmu_flags="r--",
                            vmo_koid=1050,
                        ),
                    ]
                ),
            )
        )

        resp = await daemon.registry.handle(
            "aspace", AspaceRequest(pid=1001, filter="0")
        )
        self.assertTrue(resp.success)
        assert isinstance(resp.body, AspaceResponse)
        self.assertEqual(len(resp.body.regions), 1)
        self.assertEqual(resp.body.regions[0].name, "mapped-vmo")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_unsuccessful_response(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()
        mock_dap_client.zxdb_aspace = AsyncMock(
            return_value=ZxdbAspaceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=False,
                command="zxdb.Aspace",
                message="Process not found",
            )
        )

        resp = await daemon.registry.handle("aspace", AspaceRequest(pid=1001))
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Process not found")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_aspace_dap_error(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon()
        mock_dap_client.zxdb_aspace = AsyncMock(
            side_effect=DapError("DAP request zxdb.Aspace failed")
        )

        resp = await daemon.registry.handle("aspace", AspaceRequest(pid=1001))
        self.assertFalse(resp.success)
        self.assertIn("Failed to get address space", resp.message or "")


class TestLibsHandler(DaemonTestCase):
    def _make_daemon(self, pids: list[int] | None = None) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()
        for pid in pids or []:
            daemon.get_or_create_process(pid, name=f"proc_{pid}")
        return daemon

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_libs_connection_and_process_errors(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        mock_dap_client.zxdb_libs = AsyncMock()

        # Disconnected daemon.
        disconnected = Daemon(port=15678)
        resp_disc = await disconnected.registry.handle("libs", LibsRequest())
        self.assertFalse(resp_disc.success)
        self.assertIn("Not connected", resp_disc.message or "")

        # No active processes.
        empty = self._make_daemon()
        resp_empty = await empty.registry.handle("libs", LibsRequest())
        self.assertFalse(resp_empty.success)
        self.assertEqual(resp_empty.message, "No active processes found")

        # Unknown explicit PID.
        single = self._make_daemon(pids=[1001])
        resp_unknown = await single.registry.handle(
            "libs", LibsRequest(pid=9999)
        )
        self.assertFalse(resp_unknown.success)
        self.assertEqual(resp_unknown.message, "Process 9999 not found")

        # Multiple active processes without explicit PID.
        multi = self._make_daemon(pids=[1001, 1002])
        resp_multi = await multi.registry.handle("libs", LibsRequest())
        self.assertFalse(resp_multi.success)
        self.assertIn("Multiple processes active", resp_multi.message or "")
        mock_dap_client.zxdb_libs.assert_not_called()

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_libs_success_and_reload(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001])

        # Signed int64 representation of high-bit uint64 0xffffffff80002000.
        high_bit_int64 = -2147475456
        mock_dap_client.zxdb_libs = AsyncMock(
            return_value=ZxdbLibsResponse(
                seq=1,
                type="response",
                request_seq=1,
                command="zxdb.Libs",
                success=True,
                body=ZxdbLibsResponseBody(
                    modules=[
                        ZxdbModuleInfo(
                            load_address=0,
                            name="zero.so",
                            build_id="",
                        ),
                        ZxdbModuleInfo(
                            load_address=0x1000,
                            name="main_bin",
                            build_id="abcd1234",
                        ),
                        ZxdbModuleInfo(
                            load_address=high_bit_int64,
                            name="libc.so",
                            build_id="ef567890",
                        ),
                    ]
                ),
            )
        )

        # Single-process default omits reload (None on DAP wire).
        resp = await daemon.registry.handle("libs", LibsRequest())
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_libs.assert_awaited_once_with(
            ZxdbLibsArguments(process_id=1001, reload=None)
        )
        assert isinstance(resp.body, LibsResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(
            resp.body.modules,
            [
                LibModuleEntry(load_address="0x0", name="zero.so", build_id=""),
                LibModuleEntry(
                    load_address="0x1000", name="main_bin", build_id="abcd1234"
                ),
                LibModuleEntry(
                    load_address="0xffffffff80002000",
                    name="libc.so",
                    build_id="ef567890",
                ),
            ],
        )

        # Explicit PID with reload=True forwards reload=True and handles empty list.
        mock_dap_client.zxdb_libs = AsyncMock(
            return_value=ZxdbLibsResponse(
                seq=2,
                type="response",
                request_seq=2,
                command="zxdb.Libs",
                success=True,
                body=ZxdbLibsResponseBody(modules=[]),
            )
        )
        resp_reload = await daemon.registry.handle(
            "libs", LibsRequest(pid=1001, reload=True)
        )
        self.assertTrue(resp_reload.success)
        mock_dap_client.zxdb_libs.assert_awaited_once_with(
            ZxdbLibsArguments(process_id=1001, reload=True)
        )
        assert isinstance(resp_reload.body, LibsResponse)
        self.assertEqual(resp_reload.body.modules, [])

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_libs_dap_errors(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001])

        mock_dap_client.zxdb_libs = AsyncMock(
            return_value=ZxdbLibsResponse(
                seq=1,
                type="response",
                request_seq=1,
                command="zxdb.Libs",
                success=False,
                message="Process not found",
                body=ZxdbLibsResponseBody(modules=[]),
            )
        )
        resp_fail = await daemon.registry.handle("libs", LibsRequest(pid=1001))
        self.assertFalse(resp_fail.success)
        self.assertEqual(resp_fail.message, "Process not found")

        mock_dap_client.zxdb_libs = AsyncMock(
            side_effect=DapError("DAP request zxdb.Libs failed")
        )
        resp_err = await daemon.registry.handle("libs", LibsRequest(pid=1001))
        self.assertFalse(resp_err.success)
        self.assertIn("Failed to get libraries", resp_err.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_modules_preserves_libs_build_id_and_formats_high_bit_addr(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001])

        # Signed int64 representation of 0xffffffff80002000.
        high_bit_int64 = -2147475456
        mock_dap_client.zxdb_libs = AsyncMock(
            return_value=ZxdbLibsResponse(
                seq=1,
                type="response",
                request_seq=1,
                command="zxdb.Libs",
                success=True,
                body=ZxdbLibsResponseBody(
                    modules=[
                        ZxdbModuleInfo(
                            load_address=0x40050123000,
                            name="libxhci.so",
                            build_id="4a8f19c2",
                        ),
                        ZxdbModuleInfo(
                            load_address=high_bit_int64,
                            name="vdso.so",
                            build_id="feedface",
                        ),
                    ]
                ),
            )
        )
        # zxdb.SymStat omits Build ID for libxhci.so and does not list vdso.so.
        mock_dap_client.zxdb_sym_stat = AsyncMock(
            return_value=ZxdbSymStatResponse(
                seq=2,
                type="response",
                request_seq=2,
                success=True,
                command="zxdb.SymStat",
                body=ZxdbSymStatResponseBody(
                    modules=[
                        ZxdbModuleSymbolStatus(
                            name="libxhci.so",
                            base=0x40050123000,
                            build_id="",
                            symbols_loaded=False,
                        )
                    ]
                ),
            )
        )

        resp = await daemon.registry.handle(
            "modules", ModulesRequest(pid=1001, force_reload=True)
        )
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_libs.assert_awaited_once_with(
            ZxdbLibsArguments(process_id=1001, reload=True)
        )
        assert isinstance(resp.body, ModulesResponse)
        self.assertEqual(len(resp.body.modules), 2)
        self.assertEqual(resp.body.modules[0].name, "libxhci.so")
        self.assertEqual(resp.body.modules[0].base, "0x40050123000")
        self.assertEqual(resp.body.modules[0].build_id, "4a8f19c2")
        self.assertFalse(resp.body.modules[0].symbols_loaded)
        self.assertEqual(resp.body.modules[1].name, "vdso.so")
        self.assertEqual(resp.body.modules[1].base, "0xffffffff80002000")
        self.assertEqual(resp.body.modules[1].build_id, "feedface")


class TestSymStatHandler(DaemonTestCase):
    @staticmethod
    def _make_daemon(*, connected: bool = True) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock() if connected else None
        return daemon

    async def test_handle_sym_stat_not_connected(self) -> None:
        daemon = self._make_daemon(connected=False)
        resp = await daemon.registry.handle("sym-stat", SymStatRequest())
        self.assertFalse(resp.success)
        self.assertIn("Not connected to zxdb DAP server", resp.message or "")

    async def test_handle_sym_stat_ambiguous_processes(self) -> None:
        daemon = self._make_daemon()
        daemon.get_or_create_process(1001, name="proc1")
        daemon.get_or_create_process(1002, name="proc2")
        resp = await daemon.registry.handle("sym-stat", SymStatRequest())
        self.assertFalse(resp.success)
        self.assertIn(
            "Multiple processes active; please specify a PID with --pid / -p",
            resp.message or "",
        )

    async def test_handle_sym_stat_pid_not_found(self) -> None:
        daemon = self._make_daemon()
        daemon.get_or_create_process(1001, name="proc1")
        resp = await daemon.registry.handle(
            "sym-stat", SymStatRequest(pid=9999)
        )
        self.assertFalse(resp.success)
        self.assertIn("Process 9999 not found", resp.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_stat_zero_processes_returns_index_status(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon()

        mock_dap_client.zxdb_sym_stat = AsyncMock(
            return_value=ZxdbSymStatResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.SymStat",
                body=ZxdbSymStatResponseBody(
                    index_status=[
                        ZxdbSymbolIndexStatus(
                            source_path="/fake/.build-id",
                            files_indexed=0,
                            is_folder=True,
                        )
                    ],
                ),
            )
        )

        resp = await daemon.registry.handle("sym-stat", SymStatRequest())
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_sym_stat.assert_called_once_with(
            ZxdbSymStatArguments(process_id=None)
        )
        assert isinstance(resp.body, SymStatResponse)
        self.assertIsNone(resp.body.process_id)
        self.assertEqual(len(resp.body.index_status), 1)
        self.assertEqual(resp.body.modules, [])

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_stat_success_single_process(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon()
        daemon.get_or_create_process(1001, name="proc1")

        # Signed 64-bit two's-complement of 0xffffffff80002000 from C++ int64_t.
        signed_high_addr = 0xFFFFFFFF80002000 - (1 << 64)
        mock_dap_resp = ZxdbSymStatResponse(
            seq=1,
            type="response",
            request_seq=1,
            success=True,
            command="zxdb.SymStat",
            body=ZxdbSymStatResponseBody(
                index_status=[
                    ZxdbSymbolIndexStatus(
                        source_path="/fake/.build-id",
                        files_indexed=0,
                        is_folder=True,
                    )
                ],
                modules=[
                    ZxdbModuleSymbolStatus(
                        name="zero.so",
                        base=0,
                        build_id="0000",
                        is_downloading=False,
                        symbols_loaded=False,
                    ),
                    ZxdbModuleSymbolStatus(
                        name="proc1.cm",
                        base=signed_high_addr,
                        build_id="abcd",
                        is_downloading=False,
                        symbols_loaded=True,
                        symbol_file="/fake/proc1.debug",
                        files_indexed=3,
                        functions_indexed=40,
                    ),
                ],
            ),
        )
        mock_dap_client.zxdb_sym_stat = AsyncMock(return_value=mock_dap_resp)

        resp = await daemon.registry.handle("sym-stat", SymStatRequest())
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_sym_stat.assert_called_once_with(
            ZxdbSymStatArguments(process_id=1001)
        )
        assert isinstance(resp.body, SymStatResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(len(resp.body.index_status), 1)
        self.assertEqual(len(resp.body.modules), 2)
        self.assertEqual(resp.body.modules[0].name, "zero.so")
        self.assertEqual(resp.body.modules[0].base, "0x0")
        self.assertEqual(resp.body.modules[1].name, "proc1.cm")
        self.assertEqual(resp.body.modules[1].base, "0xffffffff80002000")
        self.assertEqual(resp.body.modules[1].functions_indexed, 40)

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_stat_unsuccessful_and_error(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon()
        daemon.get_or_create_process(1001, name="proc1")

        mock_dap_client.zxdb_sym_stat = AsyncMock(
            return_value=ZxdbSymStatResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=False,
                command="zxdb.SymStat",
                message="Process not found",
                body=ZxdbSymStatResponseBody(),
            )
        )
        resp = await daemon.registry.handle(
            "sym-stat", SymStatRequest(pid=1001)
        )
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Process not found")

        mock_dap_client.zxdb_sym_stat = AsyncMock(
            side_effect=DapError("DAP request zxdb.SymStat failed")
        )
        err_resp = await daemon.registry.handle(
            "sym-stat", SymStatRequest(pid=1001)
        )
        self.assertFalse(err_resp.success)
        self.assertIn("Failed to get symbol status", err_resp.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_modules_falls_back_to_libs_on_sym_stat_dap_error(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon()
        daemon.get_or_create_process(1001, name="proc1")

        mock_dap_client.zxdb_libs = AsyncMock(
            return_value=ZxdbLibsResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Libs",
                body=ZxdbLibsResponseBody(
                    modules=[
                        ZxdbModuleInfo(
                            load_address=0x40050123000,
                            name="libxhci.so",
                            build_id="",
                        )
                    ]
                ),
            )
        )
        mock_dap_client.zxdb_sym_stat = AsyncMock(
            side_effect=DapError("Process not found")
        )

        resp = await daemon.registry.handle("modules", ModulesRequest(pid=1001))
        self.assertTrue(resp.success)
        assert isinstance(resp.body, ModulesResponse)
        self.assertEqual(len(resp.body.modules), 1)
        self.assertEqual(resp.body.modules[0].name, "libxhci.so")
        self.assertEqual(resp.body.modules[0].base, "0x40050123000")
        self.assertIsNone(resp.body.modules[0].build_id)

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_modules_skips_sym_stat_when_pid_is_none(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon()

        mock_dap_client.zxdb_libs = AsyncMock()
        mock_dap_client.zxdb_sym_stat = AsyncMock()

        resp = await daemon.registry.handle("modules", ModulesRequest())
        self.assertFalse(resp.success)
        self.assertIn("No active processes found", resp.message or "")
        mock_dap_client.zxdb_libs.assert_not_called()
        mock_dap_client.zxdb_sym_stat.assert_not_called()


class TestHandlesHandler(DaemonTestCase):
    def _create_daemon(
        self, connected: bool = True, pids: list[int] | None = None
    ) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock() if connected else None
        for idx, pid in enumerate(pids or [], 1):
            daemon.get_or_create_process(pid, name=f"proc{idx}")
        return daemon

    def test_handles_registration(self) -> None:
        daemon = self._create_daemon()
        self.assertIn("handles", daemon.registry.handlers)

    async def test_handle_handles_not_connected(self) -> None:
        daemon = self._create_daemon(connected=False)
        resp = await daemon.registry.handle("handles", HandlesRequest(pid=1001))
        self.assertFalse(resp.success)
        self.assertIn("Not connected", resp.message or "")

    async def test_handle_handles_no_processes(self) -> None:
        daemon = self._create_daemon()
        resp = await daemon.registry.handle("handles", HandlesRequest())
        self.assertFalse(resp.success)
        self.assertIn("No active processes found", resp.message or "")

    async def test_handle_handles_multiple_processes_no_pid(self) -> None:
        daemon = self._create_daemon(pids=[1001, 1002])
        resp = await daemon.registry.handle("handles", HandlesRequest())
        self.assertFalse(resp.success)
        self.assertIn("Multiple processes active", resp.message or "")

    async def test_handle_handles_pid_not_found(self) -> None:
        daemon = self._create_daemon(pids=[1001])
        resp = await daemon.registry.handle("handles", HandlesRequest(pid=9999))
        self.assertFalse(resp.success)
        self.assertIn("Process 9999 not found", resp.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_handles_success_default_single_process(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon(pids=[1001])

        mock_dap_client.zxdb_handles = AsyncMock(
            return_value=ZxdbHandlesResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Handles",
                body=ZxdbHandlesResponseBody(
                    handles=[
                        ZxdbHandleInfo(
                            handle_value=3,
                            type="ZX_OBJ_TYPE_CHANNEL",
                            koid=100,
                            related_koid=101,
                            peer_owner_koid=200,
                            rights=["ZX_RIGHT_READ", "ZX_RIGHT_WRITE"],
                        ),
                        ZxdbHandleInfo(
                            handle_value=0,
                            type="ZX_OBJ_TYPE_VMO",
                            koid=300,
                            vmo=ZxdbHandleVmoInfo(
                                name="heap",
                                size_bytes=8192,
                                parent_koid=250,
                                num_children=1,
                                num_mappings=2,
                                share_count=3,
                                flags=["ZX_INFO_VMO_TYPE_PAGED"],
                                committed_bytes=4096,
                                cache_policy="ZX_CACHE_POLICY_CACHED",
                                metadata_bytes=128,
                                committed_change_events=5,
                            ),
                        ),
                    ]
                ),
            )
        )

        resp = await daemon.registry.handle("handles", HandlesRequest())
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_handles.assert_called_once_with(
            ZxdbHandlesArguments(process_id=1001, handle_value=None, koid=None)
        )
        assert isinstance(resp.body, HandlesResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(len(resp.body.handles), 2)
        self.assertEqual(resp.body.handles[0].handle_value, 3)
        self.assertEqual(resp.body.handles[0].related_koid, 101)
        self.assertEqual(resp.body.handles[0].peer_owner_koid, 200)
        self.assertIsNone(resp.body.handles[0].vmo)
        self.assertIsNotNone(resp.body.handles[1].vmo)
        assert resp.body.handles[1].vmo is not None
        self.assertEqual(resp.body.handles[1].vmo.name, "heap")
        self.assertEqual(resp.body.handles[1].vmo.committed_bytes, 4096)
        self.assertEqual(resp.body.handles[1].vmo.committed_change_events, 5)

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_handles_success_explicit_pid_and_filters(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon(pids=[1001, 1002])

        mock_dap_client.zxdb_handles = AsyncMock(
            return_value=ZxdbHandlesResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.Handles",
                body=ZxdbHandlesResponseBody(handles=[]),
            )
        )

        resp = await daemon.registry.handle(
            "handles", HandlesRequest(pid=1002, koid=5555)
        )
        self.assertTrue(resp.success)
        mock_dap_client.zxdb_handles.assert_called_once_with(
            ZxdbHandlesArguments(process_id=1002, handle_value=None, koid=5555)
        )
        assert isinstance(resp.body, HandlesResponse)
        self.assertEqual(resp.body.process_id, 1002)
        self.assertEqual(resp.body.handles, [])

        mock_dap_client.zxdb_handles.reset_mock()
        handle_resp = await daemon.registry.handle(
            "handles", HandlesRequest(pid=1001, handle=42)
        )
        self.assertTrue(handle_resp.success)
        mock_dap_client.zxdb_handles.assert_called_once_with(
            ZxdbHandlesArguments(process_id=1001, handle_value=42, koid=None)
        )

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_handles_unsuccessful_response(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon(pids=[1001])

        mock_dap_client.zxdb_handles = AsyncMock(
            return_value=ZxdbHandlesResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=False,
                command="zxdb.Handles",
                message="Process not found",
            )
        )

        resp = await daemon.registry.handle("handles", HandlesRequest(pid=1001))
        self.assertFalse(resp.success)
        self.assertEqual(resp.message, "Process not found")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_handles_dap_failure(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._create_daemon(pids=[1001])

        mock_dap_client.zxdb_handles = AsyncMock(
            side_effect=DapError("DAP request zxdb.Handles failed")
        )

        resp = await daemon.registry.handle("handles", HandlesRequest(pid=1001))
        self.assertFalse(resp.success)
        self.assertIn("Failed to get handles", resp.message or "")


class TestSymSearchHandler(DaemonTestCase):
    @staticmethod
    def _make_daemon(*pids: int, connected: bool = True) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock() if connected else None
        for pid in pids:
            daemon.get_or_create_process(pid, name=f"proc_{pid}")
        return daemon

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_search_success_single_process(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(1001)

        mock_dap_client.zxdb_sym_search = AsyncMock(
            return_value=ZxdbSymSearchResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.SymSearch",
                body=ZxdbSymSearchResponseBody(
                    modules=[
                        ZxdbModuleSymbolSearchResults(
                            module_name="libzero.so",
                            base_address=0,
                            matches=["zero::my_func"],
                        ),
                        ZxdbModuleSymbolSearchResults(
                            module_name="libfoo.so",
                            base_address=0x1000,
                            matches=["foo::my_func"],
                        ),
                        ZxdbModuleSymbolSearchResults(
                            module_name="zircon.elf",
                            base_address=-0x7FFFE000,
                            matches=["kernel::my_func"],
                        ),
                    ],
                    truncated=False,
                ),
            )
        )

        resp = await daemon.registry.handle(
            "sym-search", SymSearchRequest(pattern="my_func")
        )
        self.assertTrue(resp.success)
        assert isinstance(resp.body, SymSearchResponse)
        self.assertEqual(resp.body.process_id, 1001)
        self.assertEqual(
            resp.body.modules,
            [
                SymSearchModuleResult(
                    module_name="libzero.so",
                    base_address="0x0",
                    matches=["zero::my_func"],
                ),
                SymSearchModuleResult(
                    module_name="libfoo.so",
                    base_address="0x1000",
                    matches=["foo::my_func"],
                ),
                SymSearchModuleResult(
                    module_name="zircon.elf",
                    base_address="0xffffffff80002000",
                    matches=["kernel::my_func"],
                ),
            ],
        )
        self.assertFalse(resp.body.truncated)
        mock_dap_client.zxdb_sym_search.assert_called_once_with(
            ZxdbSymSearchArguments(
                process_id=1001,
                pattern="my_func",
                all=None,
            )
        )

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_search_explicit_pid_and_flags(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(1001, 1002)

        mock_dap_client.zxdb_sym_search = AsyncMock(
            return_value=ZxdbSymSearchResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="zxdb.SymSearch",
                body=ZxdbSymSearchResponseBody(
                    modules=[],
                    truncated=True,
                ),
            )
        )

        resp = await daemon.registry.handle(
            "sym-search",
            SymSearchRequest(pid=1002, pattern="vec", all=True),
        )
        self.assertTrue(resp.success)
        assert isinstance(resp.body, SymSearchResponse)
        self.assertEqual(resp.body.process_id, 1002)
        self.assertEqual(resp.body.modules, [])
        self.assertTrue(resp.body.truncated)
        mock_dap_client.zxdb_sym_search.assert_called_once_with(
            ZxdbSymSearchArguments(
                process_id=1002,
                pattern="vec",
                all=True,
            )
        )

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_search_errors(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(connected=False)

        resp_disc = await daemon.registry.handle(
            "sym-search", SymSearchRequest()
        )
        self.assertFalse(resp_disc.success)
        self.assertIn("Not connected", resp_disc.message or "")

        daemon.zxdb_writer = Mock()
        resp_no_proc = await daemon.registry.handle(
            "sym-search", SymSearchRequest()
        )
        self.assertFalse(resp_no_proc.success)
        self.assertIn("No active processes found", resp_no_proc.message or "")

        daemon.get_or_create_process(1001, name="proc_1001")
        resp_unknown_pid = await daemon.registry.handle(
            "sym-search", SymSearchRequest(pid=9999)
        )
        self.assertFalse(resp_unknown_pid.success)
        self.assertIn("Process 9999 not found", resp_unknown_pid.message or "")

        daemon.get_or_create_process(1002, name="proc_1002")
        resp_multi = await daemon.registry.handle(
            "sym-search", SymSearchRequest()
        )
        self.assertFalse(resp_multi.success)
        self.assertIn("Multiple processes active", resp_multi.message or "")

        mock_dap_client.zxdb_sym_search = AsyncMock(
            return_value=ZxdbSymSearchResponse(
                seq=2,
                type="response",
                request_seq=2,
                success=False,
                command="zxdb.SymSearch",
                message="Could not initialize regex [.",
                body=ZxdbSymSearchResponseBody(),
            )
        )
        resp_unsuccessful = await daemon.registry.handle(
            "sym-search", SymSearchRequest(pid=1001, pattern="[")
        )
        self.assertFalse(resp_unsuccessful.success)
        self.assertEqual(
            resp_unsuccessful.message, "Could not initialize regex [."
        )

        mock_dap_client.zxdb_sym_search = AsyncMock(
            side_effect=DapError("DAP request zxdb.SymSearch failed")
        )
        resp_dap_err = await daemon.registry.handle(
            "sym-search", SymSearchRequest(pid=1001, pattern="[")
        )
        self.assertFalse(resp_dap_err.success)
        self.assertIn("Failed to search symbols", resp_dap_err.message or "")


class TestSymNearHandler(DaemonTestCase):
    def _make_daemon(self, pids: list[int] | None = None) -> Daemon:
        daemon = Daemon(port=15678)
        daemon.zxdb_writer = Mock()
        for pid in pids or []:
            daemon.get_or_create_process(pid, name=f"proc_{pid}")
        return daemon

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_near_process_scope_errors(
        self, mock_dap_client_class: Mock
    ) -> None:
        # Disconnected daemon.
        disconnected = Daemon(port=15678)
        resp_disc = await disconnected.registry.handle(
            "sym-near", SymNearRequest(address="0x1000")
        )
        self.assertFalse(resp_disc.success)
        self.assertIn("Not connected", resp_disc.message or "")

        # No active processes.
        empty = self._make_daemon()
        resp_no_proc = await empty.registry.handle(
            "sym-near", SymNearRequest(address="0x1000")
        )
        self.assertFalse(resp_no_proc.success)
        self.assertEqual(resp_no_proc.message, "No active processes found")

        # Unknown explicit PID.
        single = self._make_daemon(pids=[1001])
        resp_unknown_pid = await single.registry.handle(
            "sym-near", SymNearRequest(address="0x1000", pid=9999)
        )
        self.assertFalse(resp_unknown_pid.success)
        self.assertEqual(resp_unknown_pid.message, "Process 9999 not found")

        # Multiple active processes without explicit PID or thread_id.
        multi = self._make_daemon(pids=[1001, 1002])
        resp_multi = await multi.registry.handle(
            "sym-near", SymNearRequest(address="0x1000")
        )
        self.assertFalse(resp_multi.success)
        self.assertIn("Multiple processes active", resp_multi.message or "")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_near_zero_pause_expression_lookup(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001])

        # A numeric literal passes through unchanged as the DAP expression.
        mock_dap_client.zxdb_sym_near = AsyncMock(
            return_value=ZxdbSymNearResponse(
                seq=1,
                type="response",
                request_seq=1,
                command="zxdb.SymNear",
                success=True,
                body=ZxdbSymNearResponseBody(
                    address=0x101024,
                    symbol_name="MyNamespace::MyFunc",
                    symbol_offset="0x24",
                    file="src/main.cc",
                    line=42,
                    column=8,
                ),
            )
        )

        with patch.object(
            daemon, "ensure_stopped", new_callable=AsyncMock
        ) as mock_stop:
            resp = await daemon.registry.handle(
                "sym-near", SymNearRequest(address="0x101024")
            )
            self.assertTrue(resp.success)
            mock_stop.assert_not_awaited()
            mock_dap_client.stack_trace.assert_not_called()
            mock_dap_client.zxdb_sym_near.assert_awaited_once_with(
                ZxdbSymNearArguments(
                    process_id=1001,
                    expression="0x101024",
                    frame_id=None,
                )
            )
            assert isinstance(resp.body, SymNearResponse)
            self.assertEqual(resp.body.address, "0x101024")
            self.assertEqual(resp.body.symbol_name, "MyNamespace::MyFunc")
            self.assertEqual(resp.body.symbol_offset, "0x24")
            self.assertEqual(resp.body.file, "src/main.cc")
            self.assertEqual(resp.body.line, 42)
            self.assertEqual(resp.body.column, 8)

        # The signed 64-bit DAP address of a high address is formatted back to
        # an unsigned 0x hex string.
        high_addr_signed = 0xFFFF800000101024 - (1 << 64)
        mock_dap_client.zxdb_sym_near = AsyncMock(
            return_value=ZxdbSymNearResponse(
                seq=6,
                type="response",
                request_seq=6,
                command="zxdb.SymNear",
                success=True,
                body=ZxdbSymNearResponseBody(
                    address=high_addr_signed,
                    symbol_name="KernelFunc",
                    symbol_offset="0x24",
                ),
            )
        )
        resp_expr = await daemon.registry.handle(
            "sym-near", SymNearRequest(pid=1001, address="0x1000 + 4")
        )
        self.assertTrue(resp_expr.success)
        mock_dap_client.zxdb_sym_near.assert_awaited_once_with(
            ZxdbSymNearArguments(
                process_id=1001,
                expression="0x1000 + 4",
                frame_id=None,
            )
        )
        assert isinstance(resp_expr.body, SymNearResponse)
        self.assertEqual(resp_expr.body.address, "0xffff800000101024")
        self.assertEqual(resp_expr.body.symbol_name, "KernelFunc")

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_near_with_thread_frame(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001, 1002])

        mock_dap_client.stack_trace = AsyncMock(
            return_value=StackTraceResponse(
                seq=1,
                type="response",
                request_seq=1,
                success=True,
                command="stackTrace",
                body=StackTraceResponseBody(
                    stack_frames=[
                        StackFrame(id=10, name="frame0", line=1, column=1),
                        StackFrame(id=20, name="frame1", line=2, column=1),
                    ],
                    total_frames=2,
                ),
            )
        )
        mock_dap_client.zxdb_sym_near = AsyncMock(
            return_value=ZxdbSymNearResponse(
                seq=2,
                type="response",
                request_seq=2,
                command="zxdb.SymNear",
                success=True,
                body=ZxdbSymNearResponseBody(
                    address=0x401234,
                    symbol_name="foo",
                    symbol_offset="0x0",
                ),
            )
        )
        # Thread scope resolves the frame and sends only the frame ID.
        with patch.object(
            daemon, "ensure_stopped", new_callable=AsyncMock
        ) as mock_stop:
            resp = await daemon.registry.handle(
                "sym-near",
                SymNearRequest(
                    address="$reg(rax)", thread_id=2001, frame_index=1
                ),
            )
            self.assertTrue(resp.success)
            mock_stop.assert_awaited_once_with(2001)
            mock_dap_client.zxdb_sym_near.assert_awaited_once_with(
                ZxdbSymNearArguments(expression="$reg(rax)", frame_id=20)
            )
            assert isinstance(resp.body, SymNearResponse)
            self.assertEqual(resp.body.address, "0x401234")
            self.assertEqual(resp.body.symbol_offset, "0x0")

        # Out-of-range frame index fails cleanly without invoking zxdb_sym_near.
        mock_dap_client.zxdb_sym_near.reset_mock()
        with patch.object(daemon, "ensure_stopped", new_callable=AsyncMock):
            resp_bad_frame = await daemon.registry.handle(
                "sym-near",
                SymNearRequest(address="$rip", thread_id=2001, frame_index=5),
            )
            self.assertFalse(resp_bad_frame.success)
            self.assertIn("out of range", resp_bad_frame.message or "")
            mock_dap_client.zxdb_sym_near.assert_not_called()

    @patch("daemon.daemon.ZxdbDapClient")
    async def test_handle_sym_near_dap_errors(
        self, mock_dap_client_class: Mock
    ) -> None:
        mock_dap_client = mock_dap_client_class.return_value
        daemon = self._make_daemon(pids=[1001])

        mock_dap_client.zxdb_sym_near = AsyncMock(
            return_value=ZxdbSymNearResponse(
                seq=1,
                type="response",
                request_seq=1,
                command="zxdb.SymNear",
                success=False,
                message="Expression did not produce a value.",
                body=ZxdbSymNearResponseBody(address=0),
            )
        )
        resp_fail = await daemon.registry.handle(
            "sym-near", SymNearRequest(pid=1001, address="bad_expr")
        )
        self.assertFalse(resp_fail.success)
        self.assertEqual(
            resp_fail.message, "Expression did not produce a value."
        )

        mock_dap_client.zxdb_sym_near = AsyncMock(
            side_effect=DapError("Invalid expression")
        )
        resp_err = await daemon.registry.handle(
            "sym-near", SymNearRequest(pid=1001, address="bad+")
        )
        self.assertFalse(resp_err.success)
        self.assertIn("Invalid expression", resp_err.message or "")


if __name__ == "__main__":
    unittest.main()
