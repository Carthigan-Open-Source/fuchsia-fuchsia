# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for trace_writing.fxt."""

import io
import os
import struct
import tempfile
import unittest

from trace_processing import trace_importing, trace_model
from trace_writing import fxt


def create_model_from_fxt_builder(builder: fxt.Builder) -> trace_model.Model:
    """Create a trace model from an fxt.Builder via a temporary file."""
    with tempfile.TemporaryDirectory() as tmp_dir:
        temp_path = os.path.join(tmp_dir, "trace.fxt")
        with open(temp_path, "wb") as f:
            f.write(builder.to_bytes())
        return trace_importing.create_model_from_trace_file_path(temp_path)


class FxtTest(unittest.TestCase):
    """Test suite validating fxt.Builder functionality."""

    def test_magic_and_initialization(self) -> None:
        builder = fxt.Builder(ticks_per_second=1000000000)
        data = builder.to_bytes()

        self.assertGreaterEqual(len(data), 24)
        magic = struct.unpack_from("<Q", data, 0)[0]
        self.assertEqual(magic, 0x0016547846040010)

        init_header = struct.unpack_from("<Q", data, 8)[0]
        self.assertEqual(init_header & 0xF, 1)  # Type 1 = Initialization
        self.assertEqual((init_header >> 4) & 0xFFF, 2)  # Size 2 words

        ticks = struct.unpack_from("<Q", data, 16)[0]
        self.assertEqual(ticks, 1000000000)

    def test_argument_types(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=100, name="test_process")
        builder.add_thread(pid=100, tid=200, name="test_thread")
        builder.add_duration_complete(
            category="test_cat",
            name="test_event",
            timestamp_ns=1000,
            duration_ns=500,
            pid=100,
            tid=200,
            args={
                "int_val": 42,
                "int64_val": 0x100000000,
                "neg_int64_val": -10000000000,
                "float_val": 3.14,
                "str_val": "hello",
                "bool_val": True,
                "process": 100,
            },
        )
        model = create_model_from_fxt_builder(builder)
        events = list(model.all_events())
        self.assertEqual(len(events), 1)
        ev = events[0]
        self.assertEqual(ev.name, "test_event")
        self.assertEqual(ev.args["int_val"], 42)
        self.assertEqual(ev.args["int64_val"], 0x100000000)
        self.assertEqual(ev.args["neg_int64_val"], -10000000000)
        self.assertAlmostEqual(ev.args["float_val"], 3.14)
        self.assertEqual(ev.args["str_val"], "hello")
        self.assertEqual(ev.args["bool_val"], True)

    def test_end_to_end_model_creation(self) -> None:
        """Verify that fxt.Builder produces a valid trace model."""
        builder = fxt.Builder()
        builder.add_process(pid=100, name="my_process")
        builder.add_thread(pid=100, tid=200, name="my_thread")
        builder.add_duration_complete(
            category="benchmark",
            name="slice_a",
            timestamp_ns=1000,
            duration_ns=5000,
            pid=100,
            tid=200,
            args={"key": "value"},
        )
        builder.add_instant(
            category="benchmark",
            name="instant_mark",
            timestamp_ns=2000,
            pid=100,
            tid=200,
            scope="t",
        )

        model: trace_model.Model = create_model_from_fxt_builder(builder)

        processes = {p.pid: p.name for p in model.processes}
        self.assertIn(100, processes)
        self.assertEqual(processes[100], "my_process")

        events = list(model.all_events())
        event_names = [e.name for e in events]
        self.assertIn("slice_a", event_names)
        self.assertIn("instant_mark", event_names)

    def test_all_event_types(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=100, name="proc")
        builder.add_thread(pid=100, tid=200, name="thread")
        builder.add_duration_begin(
            category="cat", name="dur_b", timestamp_ns=1000, pid=100, tid=200
        )
        builder.add_duration_end(
            category="cat", name="dur_b", timestamp_ns=2000, pid=100, tid=200
        )
        builder.add_instant(
            category="cat",
            name="inst_p",
            timestamp_ns=3000,
            pid=100,
            tid=200,
            scope="p",
        )
        builder.add_counter(
            category="cat",
            name="counter",
            timestamp_ns=4000,
            pid=100,
            tid=200,
            args={"metric": 10},
        )
        model = create_model_from_fxt_builder(builder)
        events = list(model.all_events())
        self.assertEqual(len(events), 3)  # duration, instant, counter
        names = [e.name for e in events]
        self.assertIn("dur_b", names)
        self.assertIn("inst_p", names)
        self.assertIn("counter", names)

    def test_flow_and_async_events(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=100, name="proc")
        builder.add_thread(pid=100, tid=200, name="thread")
        builder.add_flow_begin("cat", "flow", 1000, 100, 200, flow_id=1)
        builder.add_flow_step("cat", "flow", 2000, 100, 200, flow_id=1)
        builder.add_flow_end("cat", "flow", 3000, 100, 200, flow_id=1)
        builder.add_async_begin("cat", "async", 1000, 100, 200, async_id=1)
        builder.add_async_instant("cat", "async", 2000, 100, 200, async_id=1)
        builder.add_async_end("cat", "async", 3000, 100, 200, async_id=1)
        data = builder.to_bytes()
        self.assertGreater(len(data), 0)

    def test_scheduler_events(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=100, name="proc")
        builder.add_thread(pid=100, tid=200, name="thread")
        builder.add_thread_wakeup(timestamp_ns=1000, cpu_number=0, tid=200)
        builder.add_context_switch(
            timestamp_ns=2000,
            cpu_number=0,
            outgoing_thread_state=2,
            outgoing_tid=200,
            incoming_tid=0,
            outgoing_priority=10,
            incoming_priority=0,
        )
        model = create_model_from_fxt_builder(builder)
        self.assertIn(0, model.scheduling_records)
        records = model.scheduling_records[0]
        self.assertEqual(len(records), 2)
        self.assertIsInstance(records[0], trace_model.Waking)
        self.assertIsInstance(records[1], trace_model.ContextSwitch)

    def test_thread_wakeup_waker_argument(self) -> None:
        builder = fxt.Builder()
        start = len(builder.to_bytes())
        builder.add_thread_wakeup(
            timestamp_ns=1000, cpu_number=3, tid=200, waker_tid=201
        )
        record = builder.to_bytes()[start:]
        words = struct.unpack(f"<{len(record) // 8}Q", record)
        header = words[0]
        # Header, timestamp, tid, then a koid argument: header, "waker"
        # (padded to one word) and the koid.
        self.assertEqual(len(words), 6)
        self.assertEqual(header & 0xF, 8)
        self.assertEqual((header >> 4) & 0xFFF, 6)
        self.assertEqual((header >> 16) & 0xF, 1)
        self.assertEqual((header >> 20) & 0xFFFF, 3)
        self.assertEqual(header >> 60, 2)
        self.assertEqual(words[1:3], (1000, 200))
        self.assertEqual(words[3] & 0xF, 8)
        self.assertEqual(record[32:37], b"waker")
        self.assertEqual(words[5], 201)

    def test_string_too_long_raises(self) -> None:
        builder = fxt.Builder()
        too_long = "x" * 0x8000
        with self.assertRaises(ValueError):
            builder.add_process(pid=1, name=too_long)

    def test_thread_limit_raises(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=1, name="proc")
        # Add 255 threads (valid indices 1..255)
        for i in range(1, 256):
            builder.add_thread(pid=1, tid=i, name=f"thread_{i}")
        # The 256th thread must raise ValueError
        with self.assertRaises(ValueError):
            builder.add_thread(pid=1, tid=256, name="thread_256")

    def test_from_json_dict_and_string(self) -> None:
        json_data = {
            "traceEvents": [
                {
                    "ph": "M",
                    "name": "process_name",
                    "pid": 50,
                    "args": {"name": "p_json"},
                },
                {
                    "ph": "M",
                    "name": "thread_name",
                    "pid": 50,
                    "tid": 51,
                    "args": {"name": "t_json"},
                },
                {
                    "ph": "X",
                    "cat": "json_cat",
                    "name": "json_slice",
                    "ts": 10.0,
                    "dur": 5.0,
                    "pid": 50,
                    "tid": 51,
                    "args": {"k": "v"},
                },
                {
                    "ph": "I",
                    "cat": "json_cat",
                    "name": "json_inst",
                    "ts": 12.0,
                    "s": "p",
                    "pid": 50,
                    "tid": 51,
                    "args": {},
                },
                {
                    "ph": "C",
                    "cat": "json_cat",
                    "name": "Demand:Constant",
                    "ts": 14.0,
                    "pid": 50,
                    "tid": 51,
                    "args": {"CPU": 100.0, "Normalized": 0.5},
                },
            ]
        }
        builder_from_dict = fxt.Builder.from_json_dict(json_data)
        model_dict = create_model_from_fxt_builder(builder_from_dict)
        events_dict = list(model_dict.all_events())
        self.assertEqual(len(events_dict), 3)
        names = [e.name for e in events_dict]
        self.assertIn("json_slice", names)
        self.assertIn("json_inst", names)
        counters = [
            e for e in events_dict if isinstance(e, trace_model.CounterEvent)
        ]
        self.assertEqual(
            [(e.name, dict(e.args)) for e in counters],
            [("Demand:Constant", {"CPU": 100.0, "Normalized": 0.5})],
        )

        # Also test from_json_string
        import json

        json_str = json.dumps(json_data)
        builder_from_str = fxt.Builder.from_json_string(json_str)
        model_str = create_model_from_fxt_builder(builder_from_str)
        self.assertEqual(len(list(model_str.all_events())), 3)

    def test_from_json_dict_preserves_counter_id(self) -> None:
        # trace2json exports a counter's ID (for example, the CPU index of the
        # kernel's per-CPU counters) as the JSON "id" field, omitting it for 0.
        counter = {
            "ph": "C",
            "cat": "kernel:power",
            "name": "Rate",
            "pid": 50,
            "tid": 51,
        }
        json_data = {
            "traceEvents": [
                {
                    "ph": "M",
                    "name": "process_name",
                    "pid": 50,
                    "args": {"name": "p_json"},
                },
                {**counter, "ts": 10.0, "args": {"CPU": 1000}},
                {**counter, "ts": 20.0, "id": "0x3", "args": {"CPU": 360}},
            ]
        }
        model = create_model_from_fxt_builder(
            fxt.Builder.from_json_dict(json_data)
        )
        counters = sorted(
            (e.id, e.name, dict(e.args))
            for e in model.all_events()
            if isinstance(e, trace_model.CounterEvent)
        )
        self.assertEqual(
            counters,
            [(0, "Rate", {"CPU": 1000.0}), (3, "Rate", {"CPU": 360.0})],
        )

    def test_write_to_file(self) -> None:
        builder = fxt.Builder()
        builder.add_process(pid=1, name="p")
        # Test stream write
        stream = io.BytesIO()
        builder.write_to_stream(stream)
        self.assertEqual(stream.getvalue(), builder.to_bytes())

        # Test file path write
        with tempfile.TemporaryDirectory() as tmp_dir:
            temp_path = os.path.join(tmp_dir, "test.fxt")
            builder.write_to_file(temp_path)
            with open(temp_path, "rb") as f:
                self.assertEqual(f.read(), builder.to_bytes())

    def test_add_blob_encoding_and_validation(self) -> None:
        builder = fxt.Builder()
        prefix_len = len(builder.to_bytes())
        payload = b"\x01\x02\x03\x04\x05"
        builder.add_blob(
            name="perf", payload=payload, blob_type=fxt.BlobType.PERFETTO
        )
        data = builder.to_bytes()
        # Magic + init = 24 bytes; blob record = header (8) + name (8) + payload (8).
        self.assertEqual(len(data) - prefix_len, 24)
        header = struct.unpack_from("<Q", data, prefix_len)[0]
        self.assertEqual(header & 0xF, 5)  # BLOB_RECORD_TYPE
        self.assertEqual((header >> 4) & 0xFFF, 3)  # 3 words
        self.assertEqual((header >> 16) & 0xFFFF, 0x8000 | 4)  # inline "perf"
        self.assertEqual((header >> 32) & 0x7FFF, len(payload))
        self.assertEqual((header >> 48) & 0xFF, int(fxt.BlobType.PERFETTO))
        self.assertEqual(
            data[prefix_len + 8 : prefix_len + 16], b"perf\x00\x00\x00\x00"
        )
        self.assertEqual(
            data[prefix_len + 16 : prefix_len + 24], payload + b"\x00\x00\x00"
        )

        with self.assertRaises(ValueError):
            fxt.Builder().add_blob(name="", payload=b"x", blob_type=256)
        with self.assertRaises(ValueError):
            fxt.Builder().add_blob(name="", payload=b"x" * 32768)

    def test_add_perfetto_blob_chunks_large_payloads(self) -> None:
        builder = fxt.Builder()
        prefix_len = len(builder.to_bytes())
        payload = b"A" * 32_000 + b"B" * 10
        builder.add_perfetto_blob(payload, name="prof")
        data = builder.to_bytes()

        # Walk the two blob records after the magic+init prefix.
        offset = prefix_len
        reassembled = bytearray()
        records = 0
        while offset < len(data):
            header = struct.unpack_from("<Q", data, offset)[0]
            self.assertEqual(header & 0xF, 5)
            words = (header >> 4) & 0xFFF
            name_len = (header >> 16) & 0x7FFF
            payload_len = (header >> 32) & 0x7FFF
            self.assertEqual((header >> 48) & 0xFF, int(fxt.BlobType.PERFETTO))
            payload_start = offset + 8 + ((name_len + 7) & ~7)
            reassembled.extend(
                data[payload_start : payload_start + payload_len]
            )
            offset += words * 8
            records += 1

        self.assertEqual(records, 2)
        self.assertEqual(bytes(reassembled), payload)


if __name__ == "__main__":
    unittest.main()
