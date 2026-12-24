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
from shared.protocol.handles import HandlesRequest, HandlesResponse
from shared.protocol.mem_read import MemReadRequest, MemReadResponse
from shared.protocol.modules import ModulesRequest, ModulesResponse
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

        h_req = HandlesRequest(pid=48291, type="interrupt", detail=True)
        self.assertEqual(h_req.command, "handles")
        self.assertEqual(HandlesRequest.response_type, HandlesResponse)
        self.assertIsInstance(HandlesResponse(), HandlesResponse)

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


if __name__ == "__main__":
    unittest.main()
