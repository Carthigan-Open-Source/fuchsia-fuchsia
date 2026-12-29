#!/usr/bin/env fuchsia-vendored-python
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Metrics processing common code for trace models."""

import abc
import inspect as py_inspect
import logging
from collections.abc import Collection, Sequence, Set

from reporting import metrics
from trace_processing import trace_importing, trace_model

_LOGGER: logging.Logger = logging.getLogger("Performance")


class MetricsProcessor(metaclass=abc.ABCMeta):
    """MetricsProcessor converts a trace_model.Model into TestCaseResults.

    This base class is extended to implement various types of metrics.

    MetricsProcessor subclasses can be used as follows:

    ```
    model_processors = [
        CpuMetricsProcessor(aggregates_only=True),
        MemoryMetricsProcessor(),
        MyCustomProcessor(...),
        power_sampler.metrics_processor(),
    ]
    fxt_processors = [
        FpsMetricsProcessor(aggregates_only=False),
    ]

    ... gather traces, start and stop the power sampler, create the model ...

    results = [
        *(r for p in model_processors for r in p.process_metrics(model)),
        *(r for p in fxt_processors for r in p.process_metrics_with_fxt(fxt_path)),
    ]
    metrics.TestCaseResult.write_fuchsiaperf_json(
        results, test_suite_name, output_path
    )
    ```
    NB: `output_path` must end in `fuchsiaperf.json`
    """

    @property
    def name(self) -> str:
        return self.__class__.__name__

    @property
    def event_filter(self) -> trace_importing.EventFilter:
        """Filter describing the trace events needed to generate these metrics.

        Metrics may be calculated from kernel scheduler records, named trace
        events, or a combination of the two. To reduce processing time and
        memory usage, subclasses should return the narrowest `EventFilter` that
        includes all events required to generate metrics (e.g.
        `EventFilter.from_patterns(...)`, or `NO_EVENTS` for processors that
        only use kernel scheduler records or query FXT directly via Perfetto
        SQL).

        ** Please prefer name patterns (`EventFilter.from_patterns(...)`) if at
        all reasonable. ** Providing a precise set of event name patterns
        enables much more significant RAM savings. Use categories
        (`EventFilter.from_categories(...)`) only when a metric depends on
        multi-event flows that are onerous or brittle to list by name.

        Filters use OR semantics: an event is kept if its name full-matches any
        pattern OR its category is listed. Leaving a category out does not
        exclude an event that matches by name.

        Scheduler records cannot be filtered out and will always be present in
        the traces provided for metrics processing.
        """
        # TODO(b/587038888): Remove legacy `event_patterns`/`category_names`
        # fallback once all subclasses migrate to `event_filter`.
        return trace_importing.EventFilter._from_legacy_args(
            self.event_patterns, self.category_names
        )

    @property
    def event_patterns(self) -> Set[str]:
        """Deprecated (TODO(b/587038888)): Override `event_filter` instead.

        Patterns describing the trace events needed to generate these metrics.
        An empty set matches no event names, so nothing is imported unless
        `category_names` is non-empty.

        Warning: A processor must not override only `event_filter` until its
        readers have migrated to `event_filter`. A reader of `event_patterns`
        gets the default (`{r".*"}`) and imports every event, with no error.
        """
        return {r".*"}  # Default to requesting all events.

    @property
    def category_names(self) -> Set[str]:
        """Deprecated (TODO(b/587038888)): Override `event_filter` instead.

        Categories needed to generate these metrics. An empty set defers to
        `event_patterns`.
        """
        return set()

    def process_metrics_with_fxt(
        self, fxt_path: str
    ) -> Collection[metrics.TestCaseResult]:
        """Generates metrics from the file at the given fxt_path.

        Args:
            fxt_path: The path of the fxt tracing file.

        Returns:
            The generated metrics.
        """
        return []

    @abc.abstractmethod
    def process_metrics(
        self, model: trace_model.Model
    ) -> Collection[metrics.TestCaseResult]:
        """Generates metrics from the given model.

        Args:
            model: The input trace model.

        Returns:
            The generated metrics. FXT-only subclasses that implement
            `process_metrics_with_fxt()` return `[]`.
        """
        raise NotImplementedError()

    def process_freeform_metrics(
        self, model: trace_model.Model
    ) -> tuple[str, metrics.JSON]:
        """Computes freeform metrics as JSON.

        This can output structured data, as opposite to `process_metrics` which return as list.
        These metrics are in addition to those produced by process_metrics()

        This method returns a tuple of (filename, JSON) so that processors can provide an
        identifier more stable than its own classname for use when filing freeform metrics. Since
        filenames are included when freeform metrics are ingested into the metrics backend, basing
        that name on a class name would mean that a refactor could unintentionally break downstream
        consumers of metrics.

        Args:
            model: trace events to be processed.

        Returns:
            str: stable identifier to use in freeform metrics file name.
            JSON: structure holding aggregated metrics, or None if not supported.
        """
        return (self.name, None)

    @classmethod
    def describe(
        cls, data: Sequence[metrics.TestCaseResult]
    ) -> metrics.MetricsProcessorDescription:
        docstring = py_inspect.getdoc(cls)
        assert docstring
        return metrics.MetricsProcessorDescription(
            classname=cls.__name__,
            doc=docstring,
            code_path=py_inspect.getfile(cls),
            line_no=py_inspect.getsourcelines(cls)[1],
            metrics=[tcr.describe() for tcr in data],
        )
