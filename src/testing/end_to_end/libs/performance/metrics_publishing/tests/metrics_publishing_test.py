# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for metrics_publishing."""

import importlib
import json
import pathlib
import sys
import tempfile
import types
import unittest
from unittest import mock

import metrics_publishing
from perf_publish import publish
from reporting import metrics


class PublishMetricsTest(unittest.TestCase):
    """Unit tests for metrics_publishing.publish_metrics."""

    def setUp(self) -> None:
        super().setUp()
        self.output_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        self.mock_publish = self.enterContext(
            mock.patch.object(publish, "publish_fuchsiaperf", autospec=True)
        )
        self.test_data = types.ModuleType("test_data")
        self.enterContext(
            mock.patch.dict(sys.modules, {"test_data": self.test_data})
        )
        self.report = metrics.Report(
            [
                metrics.TestCaseResult(
                    "Suspend.total_latency",
                    metrics.Unit.nanoseconds,
                    [1200, 1300],
                ),
            ],
            {"cpu_breakdown": {"idle": 0.85}, "empty_breakdown": {}},
            [],
        )
        self.suite_description = metrics.SuiteDescription(
            test_suite="fuchsia.example",
            test_class="ExampleTest",
            doc="Example test.",
            code_path="example_test.py",
            line_no=1,
        )

    def _publish(self) -> None:
        metrics_publishing.publish_metrics(
            self.report,
            "fuchsia.example",
            self.suite_description,
            self.output_dir,
        )

    def test_publish_metrics(self) -> None:
        """Tests the fuchsiaperf, docs and freeform files are written and the
        metrics are published."""
        self._publish()

        fuchsiaperf_path = self.output_dir / "fuchsia.example.fuchsiaperf.json"
        self.assertEqual(
            json.loads(fuchsiaperf_path.read_text()),
            [
                {
                    "label": "Suspend.total_latency",
                    "test_suite": "fuchsia.example",
                    "unit": "nanoseconds",
                    "values": [1200, 1300],
                }
            ],
        )
        self.mock_publish.assert_called_once_with(
            fuchsia_perf_file_paths=[fuchsiaperf_path],
            expected_metric_names_filename="fuchsia.example.txt",
            test_data_module=self.test_data,
        )
        docs = json.loads(
            (self.output_dir / "fuchsia.example.docs.freeform.json").read_text()
        )
        self.assertEqual(
            docs, {**self.suite_description, "metrics_processors": []}
        )
        self.assertEqual(
            json.loads(
                (self.output_dir / "cpu_breakdown.freeform.json").read_text()
            ),
            {"idle": 0.85},
        )
        self.assertFalse(
            (self.output_dir / "empty_breakdown.freeform.json").exists()
        )

    def test_files_written_before_publishing(self) -> None:
        """Tests the docs and freeform files are kept if publishing fails."""
        self.mock_publish.side_effect = ValueError("unexpected metric names")

        with self.assertRaises(ValueError):
            self._publish()

        self.assertTrue(
            (self.output_dir / "fuchsia.example.docs.freeform.json").is_file()
        )
        self.assertTrue(
            (self.output_dir / "cpu_breakdown.freeform.json").is_file()
        )

    def test_test_data_module(self) -> None:
        """Tests publishing with a given data package."""
        other_data = types.ModuleType("other_data")

        metrics_publishing.publish_metrics(
            self.report,
            "fuchsia.example",
            self.suite_description,
            self.output_dir,
            test_data_module=other_data,
        )

        self.assertIs(
            self.mock_publish.call_args.kwargs["test_data_module"], other_data
        )

    def test_missing_test_data(self) -> None:
        """Tests a missing test_data package raises after writing the docs."""
        with mock.patch.dict(sys.modules, {"test_data": None}):
            with self.assertRaisesRegex(
                ModuleNotFoundError, "fuchsia.example.txt"
            ):
                self._publish()

        self.mock_publish.assert_not_called()
        self.assertTrue(
            (self.output_dir / "fuchsia.example.docs.freeform.json").is_file()
        )

    def test_format_values_for_log(self) -> None:
        """Tests long value series are summarized."""
        self.assertEqual(
            metrics_publishing._format_values_for_log([1.0, 2.0]), "(1.0, 2.0)"
        )
        self.assertEqual(
            metrics_publishing._format_values_for_log(
                [float(v) for v in range(11)]
            ),
            "<11 values: min=0, median=5, mean=5, max=10>",
        )


class PublishFuchsiaperfTest(unittest.TestCase):
    """Tests metrics_publishing.publish_metrics with the real publishing."""

    def test_publish_metrics(self) -> None:
        """Tests the fuchsiaperf file is converted for upload."""
        temp_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        package_dir = temp_dir / "example_test_data"
        package_dir.mkdir()
        (package_dir / "__init__.py").touch()
        (package_dir / "fuchsia.example.txt").write_text(
            "fuchsia.example: Suspend.total_latency\n"
        )
        self.enterContext(
            mock.patch.object(sys, "path", [str(temp_dir), *sys.path])
        )
        self.enterContext(mock.patch.dict(sys.modules))
        test_data = importlib.import_module("example_test_data")
        self.enterContext(
            mock.patch.object(
                publish,
                "get_associated_runtime_deps_dir",
                autospec=True,
                return_value=str(temp_dir),
            )
        )
        run = self.enterContext(
            mock.patch.object(publish.CatapultConverter, "run", autospec=True)
        )
        output_dir = temp_dir / "output"
        report = metrics.Report(
            [
                metrics.TestCaseResult(
                    "Suspend.total_latency", metrics.Unit.nanoseconds, [1200]
                ),
            ]
        )
        suite_description = metrics.SuiteDescription(
            test_suite="fuchsia.example",
            test_class="ExampleTest",
            doc="Example test.",
            code_path="example_test.py",
            line_no=1,
        )

        metrics_publishing.publish_metrics(
            report,
            "fuchsia.example",
            suite_description,
            output_dir,
            test_data_module=test_data,
        )

        run.assert_called_once()
        self.assertFalse(
            (output_dir / "fuchsia.example.fuchsiaperf.json").exists()
        )
        self.assertTrue(
            (output_dir / "fuchsia.example.fuchsiaperf_full.json").is_file()
        )
        self.assertTrue((output_dir / "results.fuchsiaperf.json").is_file())


if __name__ == "__main__":
    unittest.main()
