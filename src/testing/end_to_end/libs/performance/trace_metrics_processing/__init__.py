# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Extracts metrics from traces captured by FuchsiaBaseTest tests."""

import logging
import os
import pathlib
import time
from collections.abc import Callable, Sequence

import memory.resource_usage as resource_usage
from reporting import metrics
from trace_processing import trace_importing, trace_metrics, trace_model

_LOGGER: logging.Logger = logging.getLogger(__name__)


def validate_metrics_processors(
    metrics_processors: Sequence[trace_metrics.MetricsProcessor],
) -> None:
    """Checks that the processors can run together.

    Call it before tracing to fail before the workload runs.

    Raises:
        ValueError: If two processors have the same name.
    """
    names = [p.name for p in metrics_processors]
    duplicates = sorted({n for n in names if names.count(n) > 1})
    if duplicates:
        raise ValueError(f"Duplicate metrics processor names: {duplicates}")


def process_trace(
    trace_path: pathlib.Path,
    metrics_processors: Sequence[trace_metrics.MetricsProcessor],
    model_transform: (
        Callable[[trace_model.Model], trace_model.Model] | None
    ) = None,
) -> metrics.Report:
    """Extracts metrics from a trace.

    Also reports how long the trace took to load and how much memory that
    used.

    Args:
        trace_path: Path of the FXT trace, which can be zstd-compressed.
        metrics_processors: Processors to run on the trace.
        model_transform: Applied to the trace model before
            `process_metrics()` and `process_freeform_metrics()`, e.g. to
            slice it to a window. `process_metrics_with_fxt()` reads the
            trace file and is not affected.

    Returns:
        The metrics report.

    Raises:
        ValueError: If the trace is empty, or two processors have the same
            name or freeform metrics file name.
    """
    validate_metrics_processors(metrics_processors)
    if os.path.getsize(trace_path) == 0:
        raise ValueError(f"Empty trace: {trace_path}")
    # Runs before `_load_model()` so that the `trace_processor_shell`
    # subprocesses don't run while the model, which grows with the trace
    # size, is in memory.
    fxt_metrics = [
        list(p.process_metrics_with_fxt(str(trace_path)))
        for p in metrics_processors
    ]
    patterns = {
        pattern for p in metrics_processors for pattern in p.event_patterns
    }
    # Filters use OR semantics, so `r".*"` already requests all events and
    # filtering by category too would be redundant.
    categories = (
        set()
        if r".*" in patterns
        else {c for p in metrics_processors for c in p.category_names}
    )
    model, perf_metrics = _load_model(trace_path, patterns, categories)
    if model_transform is not None:
        model = model_transform(model)

    docs: list[metrics.MetricsProcessorDescription] = []
    for processor, structured in zip(
        metrics_processors, fxt_metrics, strict=True
    ):
        structured.extend(processor.process_metrics(model))
        perf_metrics.extend(structured)
        docs.append(processor.describe(structured))

    freeform: dict[str, metrics.JSON] = {}
    for p in metrics_processors:
        filename, data = p.process_freeform_metrics(model)
        if filename in freeform:
            raise ValueError(
                f"Duplicate freeform metrics file name: {filename}"
            )
        freeform[filename] = data
    perf_metrics.extend(
        _max_rss_metrics("trace_processing_EntireTest", "entire test")
    )
    return metrics.Report(perf_metrics, freeform, docs)


def _load_model(
    trace_path: pathlib.Path, patterns: set[str], categories: set[str]
) -> tuple[trace_model.Model, list[metrics.TestCaseResult]]:
    _LOGGER.info("Processing trace at %s...", trace_path)
    start = time.monotonic_ns()
    model = trace_importing.create_model_from_trace_file_path(
        trace_path,
        patterns=patterns,
        categories=categories,
        without_json_conversion=True,
    )
    duration_ms = (time.monotonic_ns() - start) / 1_000_000
    return model, _import_metrics(trace_path, model, duration_ms)


def _max_rss_metrics(prefix: str, phase: str) -> list[metrics.TestCaseResult]:
    max_rss = resource_usage.get_max_rss_bytes()
    return [
        metrics.TestCaseResult(
            f"{prefix}_Self_RSS",
            metrics.Unit.bytes,
            [max_rss.self_bytes],
            f"Maximum resident set size used by Python during {phase}.",
        ),
        metrics.TestCaseResult(
            f"{prefix}_Children_RSS",
            metrics.Unit.bytes,
            [max_rss.children_bytes],
            f"Maximum resident set size used by children during {phase}.",
        ),
    ]


def _import_metrics(
    trace_path: pathlib.Path, model: trace_model.Model, duration_ms: float
) -> list[metrics.TestCaseResult]:
    prefix = "trace_processing_Import"
    fxt_size = os.path.getsize(trace_path)
    model_size = resource_usage.get_deep_size(model)
    return [
        metrics.TestCaseResult(
            f"{prefix}_PythonImportWallTime",
            metrics.Unit.milliseconds,
            [duration_ms],
            "Duration of trace import.",
        ),
        metrics.TestCaseResult(
            f"{prefix}_FXT_FileSize",
            metrics.Unit.bytes,
            [fxt_size],
            "Size in bytes of FXT-formatted trace file.",
        ),
        metrics.TestCaseResult(
            f"{prefix}_ModelSize",
            metrics.Unit.bytes,
            [model_size],
            "Deep size of in-memory trace_model.Model.",
        ),
        metrics.TestCaseResult(
            f"{prefix}_ModelSizeToFXTSizeRatio",
            metrics.Unit.count,
            [model_size / fxt_size],
            "Ratio of trace_model.Model size to FXT file size.",
            metrics.Direction.smallerIsBetter,
        ),
        *_max_rss_metrics(prefix, "trace import"),
    ]
