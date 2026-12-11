#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for memory.py."""

import unittest

from reporting import metrics as reporting_metrics
from trace_processing import trace_model, trace_time
from trace_processing.metrics import memory


def _page_request_wait_event(
    ts_us: int, dur_us: int, pager_name: str, req_type: str
) -> trace_model.Event:
    """Returns a `page_request_wait` event of thread 1 of process 1000."""
    return trace_model.DurationEvent.consume_dict(
        {
            "cat": "kernel:oom",
            "name": "page_request_wait",
            "pid": 1000,
            "tid": 1,
            "ts": ts_us,
            "dur": dur_us,
            "args": {
                "pager_name": pager_name,
                "vmo_id": 42,
                "offset": 0,
                "length": 4096,
                "type": req_type,
            },
        }
    )


def _single_thread_model(events: list[trace_model.Event]) -> trace_model.Model:
    """Returns a model with `events` in thread 1 of process 1000."""
    return trace_model.Model(
        [
            trace_model.Process(
                1000, "app", [trace_model.Thread(1, "main", events)]
            )
        ],
        {},
    )


# The management time reported for models without memory management threads.
_NO_MANAGEMENT_TIME = reporting_metrics.TestCaseResult(
    label="Memory/System/ManagementTime",
    unit=reporting_metrics.Unit.milliseconds,
    values=(0.0,),
    direction=reporting_metrics.Direction.smallerIsBetter,
)


def _page_request_time(
    name: str, values: tuple[int, ...]
) -> reporting_metrics.TestCaseResult:
    """Returns the expected `Memory/System/PageRequestTime/<name>` metric."""
    return reporting_metrics.TestCaseResult(
        label=f"Memory/System/PageRequestTime/{name}",
        unit=reporting_metrics.Unit.nanoseconds,
        values=values,
        direction=reporting_metrics.Direction.smallerIsBetter,
    )


class MemoryTest(unittest.TestCase):
    @staticmethod
    def construct_trace_model(
        event_count: int, include_page_request_wait: bool = True
    ) -> trace_model.Model:
        power_events: list[trace_model.Event] = [
            trace_model.CounterEvent.consume_dict(
                {
                    "cat": "memory:kernel",
                    "name": "kmem_stats_a",
                    "pid": 0x8C01_1EC7_EDDA_7A10,
                    "tid": 0x8C01_1EC7_EDDA_7A20,
                    "ts": 500000 + i,  # microseconds
                    "args": {
                        "total_memory": 1000 + i,
                        "free_bytes": 200 + i,
                        "stall_time_some_ns": 10 + i,
                        "page_refaults": 100 + i,
                        "page_faults": 300 + i,
                    },
                }
            )
            for i in range(0, event_count)
        ]

        power_process = trace_model.Process(
            0x8C01_1EC7_EDDA_7A10,
            "MemoryData",
            [
                trace_model.Thread(
                    0x8C01_1EC7_EDDA_7A20,
                    "Fake",
                    power_events,
                ),
            ],
        )

        eviction_thread_tid = 300
        eviction_thread = trace_model.Thread(
            eviction_thread_tid, "eviction-thread"
        )
        scanner_request_thread_tid = 400
        scanner_request_thread = trace_model.Thread(
            scanner_request_thread_tid, "scanner-request-thread"
        )
        scheduling_records: dict[int, list[trace_model.SchedulingRecord]] = {
            0: [
                trace_model.ContextSwitch(
                    start=trace_time.TimePoint.from_epoch_delta(
                        trace_time.TimeDelta.from_microseconds(1000)
                    ),
                    incoming_tid=eviction_thread_tid,
                    outgoing_tid=15,
                    incoming_prio=None,
                    outgoing_prio=None,
                    outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    args={},
                ),
                trace_model.ContextSwitch(
                    start=trace_time.TimePoint.from_epoch_delta(
                        trace_time.TimeDelta.from_microseconds(1400)
                    ),
                    incoming_tid=scanner_request_thread_tid,
                    outgoing_tid=eviction_thread_tid,
                    incoming_prio=None,
                    outgoing_prio=None,
                    outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    args={},
                ),
                trace_model.ContextSwitch(
                    start=trace_time.TimePoint.from_epoch_delta(
                        trace_time.TimeDelta.from_microseconds(1500)
                    ),
                    incoming_tid=19,
                    outgoing_tid=scanner_request_thread_tid,
                    incoming_prio=None,
                    outgoing_prio=None,
                    outgoing_state=trace_model.ThreadState.ZX_THREAD_STATE_BLOCKED,
                    args={},
                ),
            ]
        }

        page_request_wait_events: list[trace_model.Event] = []
        if include_page_request_wait:
            page_request_wait_events = [
                *(
                    _page_request_wait_event(
                        500000 + i * 20, i + 1, "fxfs.cm", "Read"
                    )
                    for i in range(0, event_count)
                ),
                *(
                    _page_request_wait_event(
                        500005 + i * 20, 2 * (i + 1), "fxfs.cm", "Dirty"
                    )
                    for i in range(0, event_count)
                ),
                _page_request_wait_event(600000, 999, "", "Read"),
                # Requests to a known non-storage pager: included in the
                # `Read` and `Dirty` metrics but not in the `Storage*` ones.
                _page_request_wait_event(
                    601000, 500, "starnix_runner.cm", "Read"
                ),
                _page_request_wait_event(
                    602000, 600, "starnix_runner.cm", "Dirty"
                ),
            ]

        processes = [
            power_process,
            trace_model.Process(
                1000,
                "load_generator.cm",
                [
                    trace_model.Thread(
                        1, "load-generator-thread-1", page_request_wait_events
                    )
                ],
            ),
            trace_model.Process(
                0, "kernel", [eviction_thread, scanner_request_thread]
            ),
        ]

        return trace_model.Model(processes, scheduling_records)

    def test_process_metrics(self) -> None:
        model = self.construct_trace_model(100)
        metrics = memory.MemoryMetricsProcessor().process_metrics(model)
        self.assertEqual(
            metrics,
            [
                reporting_metrics.TestCaseResult(
                    label="Memory/System/StallTimeSome",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRefaults",
                    unit=reporting_metrics.Unit.count,
                    direction=reporting_metrics.Direction.smallerIsBetter,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageFaults/Major",
                    unit=reporting_metrics.Unit.count,
                    direction=reporting_metrics.Direction.smallerIsBetter,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/ManagementTime",
                    unit=reporting_metrics.Unit.milliseconds,
                    values=(0.5,),
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRequestTime/Read",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=[1000 * (i + 1) for i in range(100)] + [500_000],
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRequestTime/Dirty",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=[2000 * (i + 1) for i in range(100)] + [600_000],
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRequestTime/StorageRead",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=[1000 * (i + 1) for i in range(100)],
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRequestTime/StorageDirty",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=[2000 * (i + 1) for i in range(100)],
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
            ],
        )

    def test_process_metrics_unknown_pager_name(self) -> None:
        events: list[trace_model.Event] = [
            _page_request_wait_event(500000 + i * 20, 10, pager_name, "Read")
            for i, pager_name in enumerate(("fxfs.cm", "fxfs_typo.cm"))
        ]
        model = _single_thread_model(events)

        with self.assertRaisesRegex(ValueError, r"\['fxfs_typo\.cm'\]"):
            memory.MemoryMetricsProcessor().process_metrics(model)

    def test_process_metrics_storage_pager_names(self) -> None:
        storage_pager_names = (
            "fxfs.cm",
            "blobfs.cm",
            "f2fs.cm",
            "pkg-cache.cm",
            "driver_host2.cm",
            "driver-host-block",
        )
        non_storage_pager_names = ("erofs.cm", "starnix_runner.cm")
        events: list[trace_model.Event] = [
            _page_request_wait_event(500000 + i * 20, i + 1, pager_name, "Read")
            for i, pager_name in enumerate(
                storage_pager_names + non_storage_pager_names
            )
        ]
        model = _single_thread_model(events)

        metrics = memory.MemoryMetricsProcessor().process_metrics(model)

        self.assertEqual(
            metrics,
            [
                _NO_MANAGEMENT_TIME,
                _page_request_time(
                    "Read",
                    (1_000, 2_000, 3_000, 4_000, 5_000, 6_000, 7_000, 8_000),
                ),
                _page_request_time(
                    "StorageRead", (1_000, 2_000, 3_000, 4_000, 5_000, 6_000)
                ),
            ],
        )

    def test_process_metrics_without_storage_page_request(self) -> None:
        # Only requests to non-storage pagers, and a request made by a storage
        # pager's thread, which are all left out of `StorageRead`.
        model = trace_model.Model(
            [
                trace_model.Process(
                    1000,
                    "app",
                    [
                        trace_model.Thread(
                            1,
                            "main",
                            [
                                _page_request_wait_event(
                                    500000, 1, "erofs.cm", "Read"
                                ),
                                _page_request_wait_event(
                                    500020, 2, "starnix_runner.cm", "Read"
                                ),
                            ],
                        )
                    ],
                ),
                trace_model.Process(
                    2000,
                    "fxfs.cm",
                    [
                        trace_model.Thread(
                            2,
                            "pager",
                            [
                                _page_request_wait_event(
                                    500040, 3, "driver_host2.cm", "Read"
                                )
                            ],
                        )
                    ],
                ),
            ],
            {},
        )

        metrics = memory.MemoryMetricsProcessor().process_metrics(model)

        self.assertEqual(
            metrics,
            [
                _NO_MANAGEMENT_TIME,
                _page_request_time("Read", (1_000, 2_000, 3_000)),
            ],
        )

    def test_process_metrics_nested_storage_page_request(self) -> None:
        # A client waits on fxfs, which waits on the block driver to page in
        # one of its layer files while serving the request.
        model = trace_model.Model(
            [
                trace_model.Process(
                    1000,
                    "app",
                    [
                        trace_model.Thread(
                            1,
                            "main",
                            [
                                _page_request_wait_event(
                                    500000, 10, "fxfs.cm", "Read"
                                )
                            ],
                        )
                    ],
                ),
                trace_model.Process(
                    2000,
                    "fxfs.cm",
                    [
                        trace_model.Thread(
                            2,
                            "pager",
                            [
                                _page_request_wait_event(
                                    500002, 4, "driver_host2.cm", "Read"
                                )
                            ],
                        )
                    ],
                ),
            ],
            {},
        )

        metrics = memory.MemoryMetricsProcessor().process_metrics(model)

        # The nested request is already counted in the request to fxfs.
        self.assertEqual(
            metrics,
            [
                _NO_MANAGEMENT_TIME,
                _page_request_time("Read", (10_000, 4_000)),
                _page_request_time("StorageRead", (10_000,)),
            ],
        )

    def test_process_metrics_driver_host_storage_page_request(self) -> None:
        # A driver host faulting on its own binary, which fxfs pages in, is a
        # client of fxfs, not a nested request.
        model = trace_model.Model(
            [
                trace_model.Process(
                    3000,
                    "driver_host2.cm",
                    [
                        trace_model.Thread(
                            3,
                            "main",
                            [
                                _page_request_wait_event(
                                    500000, 5, "fxfs.cm", "Read"
                                )
                            ],
                        )
                    ],
                ),
            ],
            {},
        )

        metrics = memory.MemoryMetricsProcessor().process_metrics(model)

        self.assertEqual(
            metrics,
            [
                _NO_MANAGEMENT_TIME,
                _page_request_time("Read", (5_000,)),
                _page_request_time("StorageRead", (5_000,)),
            ],
        )

    def test_process_metrics_without_page_request_wait(self) -> None:
        model = self.construct_trace_model(100, include_page_request_wait=False)
        metrics = memory.MemoryMetricsProcessor().process_metrics(model)
        self.assertEqual(
            metrics,
            [
                reporting_metrics.TestCaseResult(
                    label="Memory/System/StallTimeSome",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageRefaults",
                    unit=reporting_metrics.Unit.count,
                    direction=reporting_metrics.Direction.smallerIsBetter,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/PageFaults/Major",
                    unit=reporting_metrics.Unit.count,
                    direction=reporting_metrics.Direction.smallerIsBetter,
                    values=(99,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/ManagementTime",
                    unit=reporting_metrics.Unit.milliseconds,
                    values=(0.5,),
                    direction=reporting_metrics.Direction.smallerIsBetter,
                ),
            ],
        )

    def test_process_kernel_private_memory_metrics(self) -> None:
        events: list[trace_model.Event] = [
            trace_model.CounterEvent.consume_dict(
                {
                    "cat": "memory:kernel",
                    "name": "kmem_stats_a",
                    "pid": 1,
                    "tid": 2,
                    "ts": 500000 + i,
                    "args": {
                        "wired_bytes": 20 + i,
                        "total_heap_bytes": 30 + i,
                        "mmu_overhead_bytes": 40 + i,
                        "ipc_bytes": 50 + i,
                        "cache_bytes": 60 + i,
                        "slab_bytes": 70 + i,
                        "other_bytes": 80 + i,
                    },
                }
            )
            for i in range(100)
        ]
        model = trace_model.Model(
            [
                trace_model.Process(
                    1, "MemoryData", [trace_model.Thread(2, "Fake", events)]
                )
            ],
            {},
        )
        metrics = memory.MemoryMetricsProcessor().process_metrics(model)
        doc_prefix = (
            "Total bytes used by Kernel "
            "(wired_bytes, total_heap_bytes, mmu_overhead_bytes, "
            "ipc_bytes, cache_bytes, slab_bytes, other_bytes)"
        )
        self.assertEqual(
            list(metrics)[:8],
            [
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateP5",
                    unit=reporting_metrics.Unit.bytes,
                    values=(384.65,),
                    doc=f"{doc_prefix}, 5th percentile",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateP25",
                    unit=reporting_metrics.Unit.bytes,
                    values=(523.25,),
                    doc=f"{doc_prefix}, 25th percentile",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateP50",
                    unit=reporting_metrics.Unit.bytes,
                    values=(696.5,),
                    doc=f"{doc_prefix}, 50th percentile",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateP75",
                    unit=reporting_metrics.Unit.bytes,
                    values=(869.75,),
                    doc=f"{doc_prefix}, 75th percentile",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateP95",
                    unit=reporting_metrics.Unit.bytes,
                    values=(1008.3500000000001,),
                    doc=f"{doc_prefix}, 95th percentile",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateMin",
                    unit=reporting_metrics.Unit.bytes,
                    values=(350,),
                    doc=f"{doc_prefix}, minimum",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateMax",
                    unit=reporting_metrics.Unit.bytes,
                    values=(1043,),
                    doc=f"{doc_prefix}, maximum",
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/Kernel/TotalPrivateAverage",
                    unit=reporting_metrics.Unit.bytes,
                    values=(696.5,),
                    doc=f"{doc_prefix}, mean",
                ),
            ],
        )

    def test_process_freeform_metrics(self) -> None:
        processor = memory.MemoryMetricsProcessor()
        name, metrics = processor.process_freeform_metrics(
            self.construct_trace_model(100)
        )
        self.assertEqual(name, processor.FREEFORM_METRICS_FILENAME)
        self.assertEqual(
            metrics,
            {
                "kernel": {
                    "total_memory": {
                        "P5": 1004.95,
                        "P25": 1024.75,
                        "P50": 1049.5,
                        "P75": 1074.25,
                        "P95": 1094.05,
                        "Min": 1000,
                        "Max": 1099,
                        "Average": 1049.5,
                    },
                    "free_bytes": {
                        "P5": 204.95,
                        "P25": 224.75,
                        "P50": 249.5,
                        "P75": 274.25,
                        "P95": 294.05,
                        "Min": 200,
                        "Max": 299,
                        "Average": 249.5,
                    },
                    "stall_time_some_ns": {
                        "Delta": 99,
                        "Rate": 0.001,
                    },
                    "page_refaults": {
                        "Delta": 99,
                        "Rate": 0.001,
                    },
                    "page_faults": {
                        "Delta": 99,
                        "Rate": 0.001,
                    },
                }
            },
        )

    def test_process_single_sample(self) -> None:
        processor = memory.MemoryMetricsProcessor()
        name, metrics = processor.process_freeform_metrics(
            self.construct_trace_model(1)
        )
        self.assertEqual(name, processor.FREEFORM_METRICS_FILENAME)
        print(metrics)
        self.assertEqual(
            metrics,
            {
                "kernel": {
                    "total_memory": {
                        "P5": 1000.0,
                        "P25": 1000.0,
                        "P50": 1000.0,
                        "P75": 1000.0,
                        "P95": 1000.0,
                        "Min": 1000,
                        "Max": 1000,
                        "Average": 1000,
                    },
                    "free_bytes": {
                        "P5": 200.0,
                        "P25": 200.0,
                        "P50": 200.0,
                        "P75": 200.0,
                        "P95": 200.0,
                        "Min": 200,
                        "Max": 200,
                        "Average": 200,
                    },
                    "stall_time_some_ns": {"Delta": 0, "Rate": None},
                    "page_refaults": {"Delta": 0, "Rate": None},
                    "page_faults": {"Delta": 0, "Rate": None},
                }
            },
        )

    def test_process_freeform_metrics_kmem_stats_compression(self) -> None:
        # Populate every gauge and monotonic counter field emitted under
        # `kmem_stats_compression` in
        # `src/memory/attribution/monitor/src/traces/kernel.rs`.
        compression_events: list[trace_model.Event] = [
            trace_model.CounterEvent.consume_dict(
                {
                    "cat": "memory:kernel",
                    "name": "kmem_stats_compression",
                    "pid": 1,
                    "tid": 2,
                    "ts": 500000 + sample_index,  # microseconds
                    "args": {
                        # Byte gauges.
                        "uncompressed_storage_bytes": 4000 + 100 * sample_index,
                        "compressed_storage_bytes": 2000 + 50 * sample_index,
                        "compressed_fragmentation_bytes": 200
                        + 10 * sample_index,
                        # Cumulative duration counters (nanoseconds).
                        "compression_time": 1000 + 100 * sample_index,
                        "decompression_time": 2000 + 50 * sample_index,
                        # Cumulative monotonic page counts.
                        "total_page_compression_attempts": 500
                        + 20 * sample_index,
                        "failed_page_compression_attempts": 10
                        + 2 * sample_index,
                        "total_page_decompressions": 300 + 15 * sample_index,
                        "compressed_page_evictions": 40 + 4 * sample_index,
                        "eager_page_compressions": 100 + 8 * sample_index,
                        "memory_pressure_page_compressions": 200
                        + 6 * sample_index,
                        "critical_memory_page_compressions": 50 + sample_index,
                    },
                }
            )
            for sample_index in range(5)
        ]
        model = trace_model.Model(
            (
                trace_model.Process(
                    1,
                    "MemoryData",
                    [trace_model.Thread(2, "Fake", compression_events)],
                ),
            ),
            {},
        )
        processor = memory.MemoryMetricsProcessor()

        freeform_name, freeform_metrics = processor.process_freeform_metrics(
            model
        )

        self.assertEqual(freeform_name, processor.FREEFORM_METRICS_FILENAME)
        self.assertEqual(
            freeform_metrics,
            {
                "kernel": {
                    # Byte gauges keep standard percentile/min/max/average stats.
                    "uncompressed_storage_bytes": {
                        "P5": 4020.0,
                        "P25": 4100.0,
                        "P50": 4200.0,
                        "P75": 4300.0,
                        "P95": 4380.0,
                        "Min": 4000,
                        "Max": 4400,
                        "Average": 4200,
                    },
                    "compressed_storage_bytes": {
                        "P5": 2010.0,
                        "P25": 2050.0,
                        "P50": 2100.0,
                        "P75": 2150.0,
                        "P95": 2190.0,
                        "Min": 2000,
                        "Max": 2200,
                        "Average": 2100,
                    },
                    "compressed_fragmentation_bytes": {
                        "P5": 202.0,
                        "P25": 210.0,
                        "P50": 220.0,
                        "P75": 230.0,
                        "P95": 238.0,
                        "Min": 200,
                        "Max": 240,
                        "Average": 220,
                    },
                    # Cumulative compression durations and page counts report
                    # Delta and Rate (change per nanosecond over the 4000 ns span).
                    "compression_time": {"Delta": 400, "Rate": 0.1},
                    "decompression_time": {"Delta": 200, "Rate": 0.05},
                    "total_page_compression_attempts": {
                        "Delta": 80,
                        "Rate": 0.02,
                    },
                    "failed_page_compression_attempts": {
                        "Delta": 8,
                        "Rate": 0.002,
                    },
                    "total_page_decompressions": {
                        "Delta": 60,
                        "Rate": 0.015,
                    },
                    "compressed_page_evictions": {
                        "Delta": 16,
                        "Rate": 0.004,
                    },
                    "eager_page_compressions": {
                        "Delta": 32,
                        "Rate": 0.008,
                    },
                    "memory_pressure_page_compressions": {
                        "Delta": 24,
                        "Rate": 0.006,
                    },
                    "critical_memory_page_compressions": {
                        "Delta": 4,
                        "Rate": 0.001,
                    },
                }
            },
        )
        # Verify structured metrics only export the configured structured
        # compression metrics and are unaffected by freeform-only counts.
        structured_metrics = processor.process_metrics(model)
        self.assertSequenceEqual(
            tuple(structured_metrics),
            (
                reporting_metrics.TestCaseResult(
                    label="Memory/System/CompressionTime",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=(400,),
                ),
                reporting_metrics.TestCaseResult(
                    label="Memory/System/DecompressionTime",
                    unit=reporting_metrics.Unit.nanoseconds,
                    values=(200,),
                ),
                _NO_MANAGEMENT_TIME,
            ),
        )
