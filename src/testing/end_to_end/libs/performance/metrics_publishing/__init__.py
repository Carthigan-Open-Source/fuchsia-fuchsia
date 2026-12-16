# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Publishes performance metrics from FuchsiaBaseTest tests."""

import json
import logging
import pathlib
import statistics
import types
from collections.abc import Sequence

from perf_publish import publish
from reporting import metrics

_LOGGER: logging.Logger = logging.getLogger(__name__)

# Metric value series longer than this are summarized in logs.
_MAX_LOGGED_VALUES = 10


def publish_metrics(
    report: metrics.Report,
    metric_name: str,
    suite_description: metrics.SuiteDescription,
    output_dir: pathlib.Path,
    test_data_module: types.ModuleType | None = None,
) -> None:
    """Writes the metrics and their docs to `output_dir` and publishes them.

    Args:
        report: The metrics report.
        metric_name: Name of the metrics suite.
        suite_description: Description of the test, for the docs.
        output_dir: Directory to write the files to.
        test_data_module: Data package with `<metric_name>.txt`, the expected
            metric names. Defaults to the test's `test_data` package.
    """
    _LOGGER.info("perf results:")
    for tcr in report.structured:
        _LOGGER.info(
            "%s=%s (%s)",
            tcr.label,
            _format_values_for_log(tcr.values),
            tcr.unit,
        )

    output_dir.mkdir(parents=True, exist_ok=True)
    # Written first, so that they are kept if publishing fails.
    docs_path = output_dir / f"{metric_name}.docs.freeform.json"
    with docs_path.open("w") as f:
        json.dump(report.generate_docs(suite_description), f, indent=4)
    # One file per processor, so that each can have its own retention policy.
    for filename, breakdown in report.freeform.items():
        if breakdown:
            freeform_path = output_dir / f"{filename}.freeform.json"
            with freeform_path.open("w") as f:
                json.dump(breakdown, f, indent=4)

    fuchsiaperf_path = output_dir / f"{metric_name}.fuchsiaperf.json"
    metrics.TestCaseResult.write_fuchsiaperf_json(
        results=report.structured,
        test_suite=metric_name,
        output_path=fuchsiaperf_path,
    )
    if test_data_module is None:
        test_data_module = _import_test_data(metric_name)
    publish.publish_fuchsiaperf(
        fuchsia_perf_file_paths=[fuchsiaperf_path],
        expected_metric_names_filename=f"{metric_name}.txt",
        test_data_module=test_data_module,
    )


def _format_values_for_log(values: Sequence[float]) -> str:
    if len(values) <= _MAX_LOGGED_VALUES:
        return f"{tuple(values)}"
    return (
        f"<{len(values)} values: "
        f"min={min(values):.6g}, "
        f"median={statistics.median(values):.6g}, "
        f"mean={statistics.mean(values):.6g}, "
        f"max={max(values):.6g}>"
    )


def _import_test_data(metric_name: str) -> types.ModuleType:
    try:
        # `test_data` is the data package that the test provides. It holds the
        # expected metric names files, so it's imported only when publishing.
        import test_data  # pylint: disable=import-outside-toplevel  # pyrefly: ignore[missing-import]
    except ModuleNotFoundError as e:
        raise ModuleNotFoundError(
            f"{metric_name}.txt must be in the test's test_data package "
            '(data_package_name = "test_data").',
            name="test_data",
        ) from e
    return test_data
