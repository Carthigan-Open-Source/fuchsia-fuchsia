# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import unittest

from pydantic import ValidationError
from shared.protocol import (
    Response,
    deserialize_response,
    make_request,
    serialize,
)
from shared.protocol.aspace import (
    AddressRegionEntry,
    AspaceRequest,
    AspaceResponse,
)
from shared.protocol.diagnose_hang import (
    DiagnoseHangRequest,
    DiagnoseHangResponse,
)
from shared.protocol.handles import (
    MAX_DAP_INTEGER,
    HandleInfo,
    HandlesRequest,
    HandlesResponse,
    HandleVmoInfo,
)
from shared.protocol.libs import LibModuleEntry, LibsRequest, LibsResponse
from shared.protocol.mem_read import MemReadRequest, MemReadResponse
from shared.protocol.modules import ModulesRequest, ModulesResponse
from shared.protocol.sym_near import SymNearRequest, SymNearResponse
from shared.protocol.sym_search import (
    SymSearchModuleResult,
    SymSearchRequest,
    SymSearchResponse,
)
from shared.protocol.sym_stat import (
    ModuleSymbolStatus,
    SymbolIndexStatus,
    SymStatRequest,
    SymStatResponse,
)
from shared.tests.helpers import ProtocolTestCase


class TestProcessInspectionSchemas(ProtocolTestCase):
    def test_process_inspection_schemas(self) -> None:
        mod_req = ModulesRequest(pid=48291, filter="xhci", force_reload=True)
        self.assertEqual(mod_req.command, "modules")
        self.assertEqual(ModulesRequest.response_type, ModulesResponse)
        self.assertIsInstance(ModulesResponse(), ModulesResponse)

        as_req = AspaceRequest(pid=48291, address="0x1000", filter="mmio")
        self.assertEqual(as_req.command, "aspace")
        self.assertEqual(AspaceRequest.response_type, AspaceResponse)
        self.assertIsInstance(AspaceResponse(process_id=48291), AspaceResponse)

        h_req = HandlesRequest(pid=48291, filter="interrupt")
        self.assertEqual(h_req.command, "handles")
        self.assertEqual(h_req.filter, "interrupt")
        self.assertEqual(HandlesRequest.response_type, HandlesResponse)
        self.assertIsInstance(
            HandlesResponse(process_id=48291), HandlesResponse
        )

        mr_req = MemReadRequest(address="0x7ffee1234000", size=32, pid=48291)
        self.assertEqual(mr_req.command, "mem-read")
        self.assertEqual(MemReadRequest.response_type, MemReadResponse)
        self.assertIsInstance(
            MemReadResponse(address="0x7ffee1234000", size=32, hex_bytes=""),
            MemReadResponse,
        )

    def test_aspace_request_schema(self) -> None:
        req = AspaceRequest(pid=1234, address="0x1000")
        self.assertEqual(req.command, "aspace")
        self.assertEqual(req.pid, 1234)
        self.assertEqual(req.address, "0x1000")

        for valid_addr in (
            "0",
            "0x0",
            "0X0",
            "4096",
            "0x1000",
            "0XABCDEF",
            "0x8000000000000000",
            "0xffffffffffffffff",
            "18446744073709551615",
        ):
            valid_req = AspaceRequest(pid=1234, address=valid_addr)
            self.assertEqual(valid_req.address, valid_addr)

        for bad_address in (
            "",
            " ",
            " 0x1000",
            "0x1000 ",
            "+1",
            "-1",
            "-0x1",
            "0x",
            "0X",
            "not_an_addr",
            "0x10000000000000000",
            "18446744073709551616",
            0,
            4096,
            True,
        ):
            with self.assertRaises(ValidationError):
                AspaceRequest.model_validate(
                    {"command": "aspace", "pid": 1234, "address": bad_address}
                )

        default_req = AspaceRequest()
        self.assertEqual(default_req.command, "aspace")
        self.assertIsNone(default_req.pid)
        self.assertIsNone(default_req.address)

        parsed = make_request(
            {"command": "aspace", "pid": 1234, "address": "0x1000"}
        )
        self.assertIsInstance(parsed, AspaceRequest)
        assert isinstance(parsed, AspaceRequest)
        self.assertEqual(parsed.pid, 1234)
        self.assertEqual(parsed.address, "0x1000")

    def test_aspace_response_schema(self) -> None:
        region = AddressRegionEntry(
            name="blob-123",
            base="0xffffffff80002000",
            size=0x4000,
            depth=2,
            mmu_flags="r-x",
            vmo_koid=5555,
            vmo_offset=0x1000,
            committed_pages=4,
            committed_bytes=16384,
        )
        resp: Response[AspaceResponse] = Response(
            success=True,
            body=AspaceResponse(
                process_id=1234,
                regions=[region],
            ),
        )
        serialized = serialize(resp)
        wire = json.loads(serialized)
        self.assertEqual(wire["body"]["process_id"], 1234)
        self.assertEqual(len(wire["body"]["regions"]), 1)
        region_wire = wire["body"]["regions"][0]
        self.assertEqual(region_wire["name"], "blob-123")
        self.assertEqual(region_wire["base"], "0xffffffff80002000")
        self.assertEqual(region_wire["size"], 0x4000)
        self.assertEqual(region_wire["depth"], 2)
        self.assertEqual(region_wire["mmu_flags"], "r-x")
        self.assertEqual(region_wire["vmo_koid"], 5555)
        self.assertEqual(region_wire["vmo_offset"], 0x1000)
        self.assertEqual(region_wire["committed_pages"], 4)
        self.assertEqual(region_wire["committed_bytes"], 16384)
        self.assertNotIn("mmuFlags", region_wire)
        self.assertNotIn("committedBytes", region_wire)
        self.assertNotIn("populated_bytes", region_wire)

        for bad_base in ("", "1000", "0x", "0x10000000000000000", 0x1000, True):
            with self.assertRaises(ValidationError):
                AddressRegionEntry.model_validate(
                    {
                        "name": "root",
                        "base": bad_base,
                        "size": 0x1000,
                        "depth": 0,
                        "mmu_flags": "---",
                    }
                )

        round_trip = deserialize_response(serialized, AspaceRequest())
        self.assertEqual(round_trip, resp)

        empty_line = (
            '{"success": true, "message": null, "events": null, "body": '
            '{"process_id": 1234, "regions": []}}'
        )
        empty_resp = deserialize_response(empty_line, AspaceRequest(pid=1234))
        self.assertTrue(empty_resp.success)
        self.assertIsInstance(empty_resp.body, AspaceResponse)
        assert empty_resp.body is not None
        self.assertEqual(empty_resp.body.process_id, 1234)
        self.assertEqual(empty_resp.body.regions, [])

    def test_sym_stat_request_schema(self) -> None:
        default_req = SymStatRequest()
        self.assertEqual(default_req.command, "sym-stat")
        self.assertIsNone(default_req.pid)
        self.assertEqual(SymStatRequest.response_type, SymStatResponse)

        pid_req = SymStatRequest(pid=1234)
        self.assertEqual(pid_req.pid, 1234)

        parsed_pid = make_request({"command": "sym-stat", "pid": 1234})
        self.assertIsInstance(parsed_pid, SymStatRequest)
        assert isinstance(parsed_pid, SymStatRequest)
        self.assertEqual(parsed_pid.pid, 1234)

    def test_sym_stat_response_schema(self) -> None:
        resp = SymStatResponse(
            process_id=1234,
            index_status=[
                SymbolIndexStatus(
                    source_path="/path/to/.build-id",
                    files_indexed=0,
                    is_folder=True,
                )
            ],
            modules=[
                ModuleSymbolStatus(
                    name="libfoo.so",
                    base="0xffffffff80002000",
                    build_id="deadbeef",
                    is_downloading=False,
                    symbols_loaded=True,
                    symbol_file="/path/to/libfoo.so.debug",
                    files_indexed=5,
                    functions_indexed=50,
                )
            ],
        )
        serialized = serialize(Response(success=True, body=resp))
        wire = json.loads(serialized)
        body = wire["body"]
        self.assertEqual(body["process_id"], 1234)
        self.assertEqual(
            body["index_status"],
            [
                {
                    "source_path": "/path/to/.build-id",
                    "files_indexed": 0,
                    "is_folder": True,
                }
            ],
        )
        self.assertEqual(
            body["modules"],
            [
                {
                    "name": "libfoo.so",
                    "base": "0xffffffff80002000",
                    "build_id": "deadbeef",
                    "is_downloading": False,
                    "symbols_loaded": True,
                    "symbol_file": "/path/to/libfoo.so.debug",
                    "files_indexed": 5,
                    "functions_indexed": 50,
                }
            ],
        )

        roundtrip = deserialize_response(serialized, SymStatRequest())
        self.assertTrue(roundtrip.success)
        self.assertEqual(roundtrip.body, resp)

        camel_json_line = (
            '{"success": true, "message": null, "events": null, "body": '
            '{"process_id": 1234, "index_status": [{"sourcePath": "/a"}]}}'
        )
        with self.assertRaises(ValidationError):
            deserialize_response(camel_json_line, SymStatRequest())

        self.assertEqual(ModuleSymbolStatus().base, "0x0")
        for bad_base in ("", "1000", "0x", "0x10000000000000000", 0x1000, True):
            with self.assertRaises(ValidationError):
                ModuleSymbolStatus.model_validate({"base": bad_base})

        with self.assertRaises(ValidationError):
            ModuleSymbolStatus.model_validate({"buildId": "deadbeef"})

    def test_handles_request_schema(self) -> None:
        default_req = HandlesRequest()
        self.assertEqual(default_req.command, "handles")
        self.assertIsNone(default_req.pid)
        self.assertIsNone(default_req.handle)
        self.assertIsNone(default_req.koid)
        self.assertIsNone(default_req.filter)

        handle_req = HandlesRequest(pid=1234, handle=42)
        self.assertEqual(handle_req.pid, 1234)
        self.assertEqual(handle_req.handle, 42)
        self.assertIsNone(handle_req.koid)

        koid_req = HandlesRequest(pid=1234, koid=9999)
        self.assertEqual(koid_req.pid, 1234)
        self.assertIsNone(koid_req.handle)
        self.assertEqual(koid_req.koid, 9999)

        max_handle_req = HandlesRequest(pid=1234, handle=MAX_DAP_INTEGER)
        self.assertEqual(max_handle_req.handle, MAX_DAP_INTEGER)

        max_koid_req = HandlesRequest(pid=1234, koid=MAX_DAP_INTEGER)
        self.assertEqual(max_koid_req.koid, MAX_DAP_INTEGER)

        with self.assertRaises(ValidationError):
            HandlesRequest(pid=1234, handle=42, koid=9999)

        for bad_val in (0, -1, MAX_DAP_INTEGER + 1):
            with self.assertRaises(ValidationError):
                HandlesRequest(pid=1234, handle=bad_val)
            with self.assertRaises(ValidationError):
                HandlesRequest(pid=1234, koid=bad_val)

        parsed = make_request({"command": "handles", "pid": 1234, "koid": 5678})
        self.assertIsInstance(parsed, HandlesRequest)
        assert isinstance(parsed, HandlesRequest)
        self.assertEqual(parsed.pid, 1234)
        self.assertEqual(parsed.koid, 5678)
        self.assertIsNone(parsed.handle)

        parsed_filter = make_request(
            {"command": "handles", "pid": 1234, "filter": "vmo"}
        )
        self.assertIsInstance(parsed_filter, HandlesRequest)
        assert isinstance(parsed_filter, HandlesRequest)
        self.assertEqual(parsed_filter.filter, "vmo")

    def test_handles_response_schema(self) -> None:
        vmo = HandleVmoInfo(
            name="test_vmo",
            size_bytes=4096,
            parent_koid=10,
            num_children=0,
            num_mappings=1,
            share_count=1,
            flags=["ZX_INFO_VMO_TYPE_PAGED"],
            committed_bytes=4096,
            cache_policy="ZX_CACHE_POLICY_CACHED",
            metadata_bytes=64,
            committed_change_events=0,
        )
        handle = HandleInfo(
            handle_value=3,
            type="ZX_OBJ_TYPE_VMO",
            koid=100,
            related_koid=0,
            peer_owner_koid=0,
            rights=["ZX_RIGHT_READ"],
            vmo=vmo,
        )
        resp: Response[HandlesResponse] = Response(
            success=True,
            body=HandlesResponse(process_id=1234, handles=[handle]),
        )
        serialized = serialize(resp)
        wire = json.loads(serialized)
        body = wire["body"]
        self.assertEqual(body["process_id"], 1234)
        self.assertEqual(len(body["handles"]), 1)
        handle_wire = body["handles"][0]
        self.assertEqual(handle_wire["handle_value"], 3)
        self.assertEqual(handle_wire["type"], "ZX_OBJ_TYPE_VMO")
        self.assertEqual(handle_wire["vmo"]["name"], "test_vmo")
        self.assertEqual(handle_wire["vmo"]["size_bytes"], 4096)
        self.assertEqual(handle_wire["vmo"]["committed_bytes"], 4096)
        self.assertNotIn("handleValue", handle_wire)
        self.assertNotIn("committedBytes", handle_wire["vmo"])

        round_trip = deserialize_response(serialized, HandlesRequest(pid=1234))
        self.assertTrue(round_trip.success)
        self.assertEqual(round_trip, resp)

        camel_json_line = (
            '{"success": true, "message": null, "events": null, "body": '
            '{"process_id": 1234, "handles": [{"handleValue": 3, '
            '"type": "ZX_OBJ_TYPE_CHANNEL", "koid": 100}]}}'
        )
        with self.assertRaises(ValidationError):
            deserialize_response(camel_json_line, HandlesRequest(pid=1234))

        with self.assertRaises(ValidationError):
            HandleVmoInfo.model_validate({"sizeBytes": 4096})
        with self.assertRaises(ValidationError):
            HandleInfo.model_validate(
                {"handleValue": 3, "type": "ZX_OBJ_TYPE_VMO", "koid": 100}
            )
        with self.assertRaises(ValidationError):
            HandlesResponse.model_validate(
                {"process_id": 1234, "extra_field": True}
            )

    def test_diagnose_hang_schema(self) -> None:
        hang_req = make_request(
            {"command": "diagnose-hang", "pid": 48291, "auto_resume": False}
        )
        self.assertIsInstance(hang_req, DiagnoseHangRequest)
        assert isinstance(hang_req, DiagnoseHangRequest)
        self.assertEqual(hang_req.pid, 48291)
        self.assertFalse(hang_req.auto_resume)
        self.assertEqual(
            DiagnoseHangRequest.response_type, DiagnoseHangResponse
        )

    def test_libs_request_schema(self) -> None:
        default_req = LibsRequest()
        self.assertEqual(default_req.command, "libs")
        self.assertIsNone(default_req.pid)
        self.assertFalse(default_req.reload)
        self.assertEqual(LibsRequest.response_type, LibsResponse)

        req = make_request({"command": "libs", "pid": 1234, "reload": True})
        self.assertIsInstance(req, LibsRequest)
        assert isinstance(req, LibsRequest)
        self.assertEqual(req.pid, 1234)
        self.assertTrue(req.reload)

    def test_libs_response_schema(self) -> None:
        resp_model = LibsResponse(
            process_id=1234,
            modules=[
                LibModuleEntry(
                    load_address="0xffffffff80002000",
                    name="main_bin",
                    build_id="abcd1234",
                )
            ],
        )
        wire = serialize(Response(success=True, body=resp_model))
        raw = json.loads(wire)["body"]
        self.assertEqual(raw["process_id"], 1234)
        self.assertEqual(len(raw["modules"]), 1)
        self.assertEqual(
            raw["modules"][0]["load_address"], "0xffffffff80002000"
        )
        self.assertEqual(raw["modules"][0]["name"], "main_bin")
        self.assertEqual(raw["modules"][0]["build_id"], "abcd1234")
        self.assertNotIn("loadAddress", raw["modules"][0])
        self.assertNotIn("buildId", raw["modules"][0])

        decoded = deserialize_response(wire, LibsRequest(pid=1234))
        self.assertTrue(decoded.success)
        self.assertEqual(decoded.body, resp_model)

        self.assertEqual(
            LibModuleEntry(
                load_address="0x0", name="zero.so", build_id=""
            ).load_address,
            "0x0",
        )
        for bad_addr in ("", "4096", "0x", "0x10000000000000000", 4096, True):
            with self.assertRaises(ValidationError):
                LibModuleEntry.model_validate(
                    {"load_address": bad_addr, "name": "a.so", "build_id": "1"}
                )

        with self.assertRaises(ValidationError):
            LibModuleEntry.model_validate(
                {"loadAddress": "0x1000", "name": "a.so", "buildId": "1"}
            )

    def test_sym_search_request_schema(self) -> None:
        default_req = SymSearchRequest()
        self.assertEqual(default_req.command, "sym-search")
        self.assertIsNone(default_req.pattern)
        self.assertIsNone(default_req.pid)
        self.assertFalse(default_req.all)
        self.assertEqual(SymSearchRequest.response_type, SymSearchResponse)

        parsed = make_request(
            {
                "command": "sym-search",
                "pattern": "my_func",
                "pid": 1234,
                "all": True,
            }
        )
        self.assertIsInstance(parsed, SymSearchRequest)
        assert isinstance(parsed, SymSearchRequest)
        self.assertEqual(parsed.pattern, "my_func")
        self.assertEqual(parsed.pid, 1234)
        self.assertTrue(parsed.all)

    def test_sym_search_response_schema(self) -> None:
        resp = SymSearchResponse(
            process_id=1234,
            modules=[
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
            truncated=True,
        )
        wire = serialize(Response(success=True, body=resp))
        raw = json.loads(wire)
        self.assertEqual(raw["body"]["process_id"], 1234)
        self.assertEqual(
            raw["body"]["modules"],
            [
                {
                    "module_name": "libfoo.so",
                    "base_address": "0x1000",
                    "matches": ["foo::my_func"],
                },
                {
                    "module_name": "zircon.elf",
                    "base_address": "0xffffffff80002000",
                    "matches": ["kernel::my_func"],
                },
            ],
        )
        self.assertTrue(raw["body"]["truncated"])

        decoded = deserialize_response(wire, SymSearchRequest(pattern="main"))
        self.assertTrue(decoded.success)
        self.assertEqual(decoded.body, resp)

        bad_camel = (
            '{"success": true, "message": null, "events": null, "body": '
            '{"process_id": 1234, "modules": [{"moduleName": "libfoo.so", '
            '"baseAddress": "0x1000"}]}}'
        )
        with self.assertRaises(ValidationError):
            deserialize_response(bad_camel, SymSearchRequest())

        with self.assertRaises(ValidationError):
            SymSearchModuleResult.model_validate(
                {"module_name": "libfoo.so", "base_address": 0x1000}
            )

    def test_sym_near_request_schema(self) -> None:
        req = make_request(
            {
                "command": "sym-near",
                "address": "$reg(rax) + 8",
                "thread_id": 5678,
                "frame_index": 1,
            }
        )
        self.assertIsInstance(req, SymNearRequest)
        assert isinstance(req, SymNearRequest)
        self.assertEqual(SymNearRequest.response_type, SymNearResponse)
        self.assertEqual(req.address, "$reg(rax) + 8")
        self.assertIsNone(req.pid)
        self.assertEqual(req.thread_id, 5678)
        self.assertEqual(req.frame_index, 1)

        minimal = make_request({"command": "sym-near", "address": "main"})
        assert isinstance(minimal, SymNearRequest)
        self.assertIsNone(minimal.pid)
        self.assertIsNone(minimal.thread_id)
        self.assertEqual(minimal.frame_index, 0)

        for bad_payload in (
            {"command": "sym-near"},
            {"command": "sym-near", "address": ""},
            {"command": "sym-near", "address": "   "},
            {"command": "sym-near", "address": " \t\n\r"},
            {"command": "sym-near", "address": "0x1000", "frame_index": 1},
            {
                "command": "sym-near",
                "address": "0x1000",
                "thread_id": 5,
                "frame_index": -1,
            },
            {"command": "sym-near", "address": "0x1000", "thread_id": 0},
            {
                "command": "sym-near",
                "address": "0x1000",
                "pid": 1234,
                "thread_id": 5,
            },
        ):
            with self.assertRaises(ValidationError, msg=str(bad_payload)):
                make_request(bad_payload)

    def test_sym_near_response_schema(self) -> None:
        resp_model = SymNearResponse(
            address="0xffff800000101024",
            symbol_name="MyNamespace::MyFunc",
            symbol_offset="0x24",
            file="src/main.cc",
            line=42,
            column=8,
        )
        wire = serialize(Response(success=True, body=resp_model))
        raw = json.loads(wire)["body"]
        self.assertEqual(raw["address"], "0xffff800000101024")
        self.assertEqual(raw["symbol_name"], "MyNamespace::MyFunc")
        self.assertEqual(raw["symbol_offset"], "0x24")
        self.assertEqual(raw["file"], "src/main.cc")
        self.assertEqual(raw["line"], 42)
        self.assertEqual(raw["column"], 8)

        req = SymNearRequest(address="0xffff800000101024", pid=1234)
        decoded = deserialize_response(wire, req)
        self.assertTrue(decoded.success)
        self.assertEqual(decoded.body, resp_model)

        minimal = SymNearResponse(address="0x0")
        decoded_min = deserialize_response(
            serialize(Response(success=True, body=minimal)), req
        )
        self.assertEqual(decoded_min.body, minimal)

        # Reject unexpected or camelCase keys.
        for bad_body in (
            {"address": "0x101024", "process_id": 1234},
            {"address": "0x101024", "symbolName": "main"},
        ):
            with self.assertRaises(ValidationError, msg=str(bad_body)):
                SymNearResponse.model_validate(bad_body)


if __name__ == "__main__":
    unittest.main()
