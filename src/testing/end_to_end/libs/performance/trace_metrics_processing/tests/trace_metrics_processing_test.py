# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for trace_metrics_processing."""

import pathlib
import tempfile
import unittest
from unittest import mock

import memory.resource_usage as resource_usage
import trace_metrics_processing
from reporting import metrics
from trace_processing import trace_importing, trace_metrics, trace_model


class _FakeMetricsProcessor(trace_metrics.MetricsProcessor):
    """Reports one metric from the FXT file and one from the model."""

    def __init__(
        self,
        event_filter: trace_importing.EventFilter = trace_importing.ALL_EVENTS,
        name: str = "fake",
        freeform_filename: str | None = None,
    ) -> None:
        self._event_filter = event_filter
        self._name = name
        self._freeform_filename = freeform_filename or name
        self.models: list[trace_model.Model] = []
        self.events: list[str] = []

    @property
    def name(self) -> str:
        return self._name

    @property
    def event_filter(self) -> trace_importing.EventFilter:
        return self._event_filter

    def process_metrics_with_fxt(
        self, fxt_path: str
    ) -> list[metrics.TestCaseResult]:
        self.events.append(f"fxt:{fxt_path}")
        return [metrics.TestCaseResult("Fxt.metric", metrics.Unit.count, [1])]

    def process_metrics(
        self, model: trace_model.Model
    ) -> list[metrics.TestCaseResult]:
        self.models.append(model)
        return [metrics.TestCaseResult("Model.metric", metrics.Unit.count, [2])]

    def process_freeform_metrics(
        self, model: trace_model.Model
    ) -> tuple[str, metrics.JSON]:
        return (self._freeform_filename, {"events": 3})


class ProcessTraceTest(unittest.TestCase):
    """Unit tests for trace_metrics_processing.process_trace."""

    def setUp(self) -> None:
        super().setUp()
        output_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        self.trace_path = output_dir / "trace.fxt.zst"
        self.trace_path.write_bytes(b"x" * 1024)
        self.model = trace_model.Model([], {})
        self.mock_import = self.enterContext(
            mock.patch.object(
                trace_importing,
                "create_model_from_trace_file_path",
                autospec=True,
                return_value=self.model,
            )
        )
        self.enterContext(
            mock.patch.object(
                resource_usage,
                "get_deep_size",
                autospec=True,
                return_value=4096,
            )
        )
        self.enterContext(
            mock.patch.object(
                resource_usage,
                "get_max_rss_bytes",
                autospec=True,
                return_value=resource_usage.MaxRss(
                    self_bytes=7, children_bytes=3
                ),
            )
        )
        mock_time = self.enterContext(
            mock.patch.object(trace_metrics_processing, "time", autospec=True)
        )
        mock_time.monotonic_ns.side_effect = [0, 3_000_000]

    def test_metrics(self) -> None:
        """Tests the processors' metrics follow the import metrics."""
        report = trace_metrics_processing.process_trace(
            self.trace_path, [_FakeMetricsProcessor()]
        )

        self.assertEqual(
            [(r.label, tuple(r.values)) for r in report.structured],
            [
                ("trace_processing_Import_PythonImportWallTime", (3.0,)),
                ("trace_processing_Import_FXT_FileSize", (1024,)),
                ("trace_processing_Import_ModelSize", (4096,)),
                ("trace_processing_Import_ModelSizeToFXTSizeRatio", (4.0,)),
                ("trace_processing_Import_Self_RSS", (7,)),
                ("trace_processing_Import_Children_RSS", (3,)),
                ("Fxt.metric", (1,)),
                ("Model.metric", (2,)),
                ("trace_processing_EntireTest_Self_RSS", (7,)),
                ("trace_processing_EntireTest_Children_RSS", (3,)),
            ],
        )
        self.assertEqual(report.freeform, {"fake": {"events": 3}})
        self.assertEqual(len(report.metrics_processors), 1)
        self.assertEqual(
            [m["name"] for m in report.metrics_processors[0]["metrics"]],
            ["Fxt.metric", "Model.metric"],
        )

    def test_fxt_processing_runs_before_import(self) -> None:
        """Tests process_metrics_with_fxt() runs before the model loads."""
        processor = _FakeMetricsProcessor()

        def _import(*args: object, **kwargs: object) -> trace_model.Model:
            processor.events.append("import")
            return self.model

        self.mock_import.side_effect = _import

        trace_metrics_processing.process_trace(self.trace_path, [processor])

        self.assertEqual(processor.events, [f"fxt:{self.trace_path}", "import"])

    def test_event_filter_union(self) -> None:
        """Tests the trace is loaded with the OR-union of processor filters."""
        trace_metrics_processing.process_trace(
            self.trace_path,
            [
                _FakeMetricsProcessor(
                    trace_importing.EventFilter(
                        name_patterns=frozenset({"Suspend.*"}),
                        categories=frozenset({"kernel:sched"}),
                    ),
                    name="a",
                ),
                _FakeMetricsProcessor(
                    trace_importing.EventFilter.from_categories(
                        {"gfx", "kernel:sched"}
                    ),
                    name="b",
                ),
            ],
        )

        self.mock_import.assert_called_once_with(
            self.trace_path,
            event_filter=trace_importing.EventFilter(
                name_patterns=frozenset({"Suspend.*"}),
                categories=frozenset({"gfx", "kernel:sched"}),
            ),
        )

    def test_empty_processors_uses_no_events_filter(self) -> None:
        """Tests an empty processor list loads with NO_EVENTS."""
        trace_metrics_processing.process_trace(self.trace_path, [])

        self.mock_import.assert_called_once_with(
            self.trace_path,
            event_filter=trace_importing.NO_EVENTS,
        )

    def test_duplicate_processor_names(self) -> None:
        """Tests processors with the same name are rejected up front."""
        with self.assertRaisesRegex(ValueError, "fake"):
            trace_metrics_processing.process_trace(
                self.trace_path,
                [_FakeMetricsProcessor(), _FakeMetricsProcessor()],
            )

        self.mock_import.assert_not_called()

    def test_duplicate_freeform_filenames(self) -> None:
        """Tests processors with the same freeform file name are rejected."""
        with self.assertRaisesRegex(ValueError, "shared"):
            trace_metrics_processing.process_trace(
                self.trace_path,
                [
                    _FakeMetricsProcessor(name="a", freeform_filename="shared"),
                    _FakeMetricsProcessor(name="b", freeform_filename="shared"),
                ],
            )

    def test_empty_trace(self) -> None:
        """Tests an empty trace is rejected before it is loaded."""
        self.trace_path.write_bytes(b"")

        with self.assertRaisesRegex(ValueError, "Empty trace"):
            trace_metrics_processing.process_trace(
                self.trace_path, [_FakeMetricsProcessor()]
            )

        self.mock_import.assert_not_called()

    def test_model_transform(self) -> None:
        """Tests the processors get the transformed model."""
        transformed = trace_model.Model([], {})
        processor = _FakeMetricsProcessor()
        transform = mock.Mock(return_value=transformed)

        trace_metrics_processing.process_trace(
            self.trace_path, [processor], model_transform=transform
        )

        transform.assert_called_once_with(self.model)
        self.assertEqual(processor.models, [transformed])


if __name__ == "__main__":
    unittest.main()
