# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import tempfile
import unittest
from typing import Any

import snoop_fidl
from trace_processing import trace_importing
from trace_writing import fxt

_FIDL_EPITAPH_ORDINAL = 0xFFFF_FFFF_FFFF_FFFF


def _emit_channel_message(
    builder: fxt.Builder,
    *,
    timestamp_ns: int,
    pid: int,
    tid: int,
    flow_id: int,
    phase: str,
    args: dict[str, Any],
    category: str = "kernel:ipc",
) -> None:
    """Emits a zero-duration ChannelMessage + ChannelFlow sequence.

    Matches Zircon's ChannelDispatcher::trace_message_slow() format
    (duration_begin / flow_{begin,step,end} / duration_end all at the same
    timestamp).
    """
    builder.add_duration_begin(
        category=category,
        name="ChannelMessage",
        timestamp_ns=timestamp_ns,
        pid=pid,
        tid=tid,
        args=args,
    )
    if phase == "begin":
        builder.add_flow_begin(
            category=category,
            name="ChannelFlow",
            timestamp_ns=timestamp_ns,
            pid=pid,
            tid=tid,
            flow_id=flow_id,
        )
    elif phase == "step":
        builder.add_flow_step(
            category=category,
            name="ChannelFlow",
            timestamp_ns=timestamp_ns,
            pid=pid,
            tid=tid,
            flow_id=flow_id,
        )
    else:
        builder.add_flow_end(
            category=category,
            name="ChannelFlow",
            timestamp_ns=timestamp_ns,
            pid=pid,
            tid=tid,
            flow_id=flow_id,
        )
    builder.add_duration_end(
        category=category,
        name="ChannelMessage",
        timestamp_ns=timestamp_ns,
        pid=pid,
        tid=tid,
    )


def _to_json_data(calls: dict[str | int, list[snoop_fidl.FidlChannel]]) -> Any:
    """Serializes calls via JsonWriter's default=vars schema for whole-value checks."""
    return json.loads(json.dumps(calls, default=vars))


class SnoopFidlTest(unittest.TestCase):
    """Tests EventScanner on synthetic FXT traces imported via Perfetto."""

    def test_event_scanner_from_fxt(self) -> None:
        builder = fxt.Builder()
        builder.add_process(100, "test_client.cm")
        builder.add_thread(100, 101, "initial-thread")
        builder.add_process(200, "test_server.cm")
        builder.add_thread(200, 201, "initial-thread")
        builder.add_process(300, "extern_svc.cm")
        builder.add_thread(300, 301, "initial-thread")
        builder.add_process(400, "extern_other.cm")
        builder.add_thread(400, 401, "initial-thread")

        # component:start events establishing test realm prefix and endpoints.
        builder.add_instant(
            category="component:start",
            name="my-test-client",
            timestamp_ns=100,
            pid=100,
            tid=101,
            args={
                "moniker": "core/testing/ctf-tests/test_wrapper/test/client",
                "url": "fuchsia-pkg://fuchsia.com/test#meta/client.cm",
                "pid": 100,
            },
        )
        builder.add_instant(
            category="component:start",
            name="server",
            timestamp_ns=200,
            pid=200,
            tid=201,
            args={
                "moniker": "core/testing/ctf-tests/test_wrapper/test/server",
                "url": "fuchsia-pkg://fuchsia.com/test#meta/server.cm",
                "pid": 200,
            },
        )
        builder.add_instant(
            category="component:start",
            name="extern",
            timestamp_ns=300,
            pid=300,
            tid=301,
            args={
                "moniker": "core/extern",
                "url": "fuchsia-pkg://fuchsia.com/extern#meta/extern.cm",
                "pid": 300,
            },
        )
        builder.add_instant(
            category="component:start",
            name="extern-other",
            timestamp_ns=350,
            pid=400,
            tid=401,
            args={
                "moniker": "core/extern_other",
                "url": "fuchsia-pkg://fuchsia.com/extern#meta/other.cm",
                "pid": 400,
            },
        )

        # 1. Intra-test FIDL call: 100 -> 200 (symbolized method name).
        _emit_channel_message(
            builder,
            timestamp_ns=1000,
            pid=100,
            tid=101,
            flow_id=1001,
            phase="begin",
            args={"ordinal": 1, "method": "fuchsia.example/Intra.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=1200,
            pid=200,
            tid=201,
            flow_id=1001,
            phase="end",
            args={"ordinal": 1, "method": "fuchsia.example/Intra.Call"},
        )

        # 2. Outgoing FIDL call: 100 -> 300 (symbolized method name).
        _emit_channel_message(
            builder,
            timestamp_ns=2000,
            pid=100,
            tid=101,
            flow_id=1002,
            phase="begin",
            args={"ordinal": 2, "method": "fuchsia.example/Out.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=2200,
            pid=300,
            tid=301,
            flow_id=1002,
            phase="end",
            args={"ordinal": 2, "method": "fuchsia.example/Out.Call"},
        )

        # 3. Incoming FIDL call: 300 -> 200 (high-bit u64 epitaph ordinal).
        _emit_channel_message(
            builder,
            timestamp_ns=3000,
            pid=300,
            tid=301,
            flow_id=1003,
            phase="begin",
            args={"ordinal": _FIDL_EPITAPH_ORDINAL},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=3200,
            pid=200,
            tid=201,
            flow_id=1003,
            phase="end",
            args={"ordinal": _FIDL_EPITAPH_ORDINAL},
        )

        # Negative cases that must all be ignored:
        # 4. >2-hop flow (rejected by extract_flows).
        _emit_channel_message(
            builder,
            timestamp_ns=4000,
            pid=100,
            tid=101,
            flow_id=1004,
            phase="begin",
            args={"ordinal": 4, "method": "fuchsia.example/ThreeHop.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=4100,
            pid=200,
            tid=201,
            flow_id=1004,
            phase="step",
            args={"ordinal": 4, "method": "fuchsia.example/ThreeHop.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=4200,
            pid=300,
            tid=301,
            flow_id=1004,
            phase="end",
            args={"ordinal": 4, "method": "fuchsia.example/ThreeHop.Call"},
        )

        # 5. Symbolized kernel:ipc flow with "method" and no "ordinal"
        # (default output of `ffx trace symbolize` without --retain-raw-fidl).
        _emit_channel_message(
            builder,
            timestamp_ns=5000,
            pid=100,
            tid=101,
            flow_id=1005,
            phase="begin",
            args={"method": "fuchsia.example/SymbolizedNoOrdinal.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=5200,
            pid=200,
            tid=201,
            flow_id=1005,
            phase="end",
            args={"method": "fuchsia.example/SymbolizedNoOrdinal.Call"},
        )

        # 5b. kernel:ipc flow missing both "method" and "ordinal" (ignored by process_flow).
        _emit_channel_message(
            builder,
            timestamp_ns=5500,
            pid=100,
            tid=101,
            flow_id=1008,
            phase="begin",
            args={"other": 1},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=5700,
            pid=200,
            tid=201,
            flow_id=1008,
            phase="end",
            args={"other": 1},
        )

        # 6. Non-kernel:ipc FlowEvent on test processes (ignored by scan_for_fidl).
        _emit_channel_message(
            builder,
            timestamp_ns=6000,
            pid=100,
            tid=101,
            flow_id=1006,
            phase="begin",
            args={"ordinal": 6, "method": "fuchsia.example/WrongCategory.Call"},
            category="other:ipc",
        )
        _emit_channel_message(
            builder,
            timestamp_ns=6200,
            pid=200,
            tid=201,
            flow_id=1006,
            phase="end",
            args={"ordinal": 6, "method": "fuchsia.example/WrongCategory.Call"},
            category="other:ipc",
        )

        # 7. Extern-to-extern kernel:ipc flow (ignored because both is_test=False).
        _emit_channel_message(
            builder,
            timestamp_ns=7000,
            pid=300,
            tid=301,
            flow_id=1007,
            phase="begin",
            args={"ordinal": 7, "method": "fuchsia.example/ExternOnly.Call"},
        )
        _emit_channel_message(
            builder,
            timestamp_ns=7200,
            pid=400,
            tid=401,
            flow_id=1007,
            phase="end",
            args={"ordinal": 7, "method": "fuchsia.example/ExternOnly.Call"},
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            fxt_path = os.path.join(tmpdir, "trace.fxt")
            builder.write_to_file(fxt_path)
            model = trace_importing.create_model_from_trace_file_path(fxt_path)

        scanner = snoop_fidl.EventScanner(
            model, "fuchsia-pkg://fuchsia.com/test#meta/client.cm"
        )

        test_client = {
            "name": "test_client.cm",
            "is_test": True,
            "pid": 100,
            "url": "fuchsia-pkg://fuchsia.com/test#meta/client.cm",
            "moniker": "test_wrapper/test/client",
        }
        test_server = {
            "name": "test_server.cm",
            "is_test": True,
            "pid": 200,
            "url": "fuchsia-pkg://fuchsia.com/test#meta/server.cm",
            "moniker": "test_wrapper/test/server",
        }
        extern_svc = {
            "name": "extern_svc.cm",
            "is_test": False,
            "pid": 300,
            "url": "fuchsia-pkg://fuchsia.com/extern#meta/extern.cm",
            "moniker": "core/extern",
        }

        self.assertEqual(
            _to_json_data(scanner.intra_calls()),
            {
                "fuchsia.example/Intra.Call": [
                    {"sender": test_client, "receiver": test_server}
                ],
                "fuchsia.example/SymbolizedNoOrdinal.Call": [
                    {"sender": test_client, "receiver": test_server}
                ],
            },
        )
        self.assertEqual(
            _to_json_data(scanner.outgoing_calls()),
            {
                "fuchsia.example/Out.Call": [
                    {"sender": test_client, "receiver": extern_svc}
                ]
            },
        )
        self.assertEqual(
            _to_json_data(scanner.incoming_calls()),
            {
                str(_FIDL_EPITAPH_ORDINAL): [
                    {"sender": extern_svc, "receiver": test_server}
                ]
            },
        )


if __name__ == "__main__":
    unittest.main()
