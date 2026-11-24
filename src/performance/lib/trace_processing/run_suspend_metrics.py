#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""
Returns suspend metrics in a JSON file.
"""

import argparse
import pathlib
from collections.abc import Sequence

from reporting import metrics
from trace_processing import trace_importing
from trace_processing.metrics import suspend


def main(argv: Sequence[str] | None = None) -> None:
    """
    Takes in a trace file (.fxt or .fxt.zst) and writes metrics in fuchsiaperf.json format
    to `output_path`.
    """
    parser = argparse.ArgumentParser()
    parser.add_argument("path_to_trace", type=str)
    parser.add_argument("output_path", type=str)
    args = parser.parse_args(argv)

    if not args.path_to_trace.endswith((".fxt", ".fxt.zst")):
        raise ValueError("trace must be in .fxt or .fxt.zst format")

    processor = suspend.SuspendMetricsProcessor()
    model = trace_importing.create_model_from_trace_file_path(
        args.path_to_trace,
        patterns=processor.event_patterns,
        categories=processor.category_names,
        without_json_conversion=True,
    )
    trace_results = processor.process_metrics(model)

    metrics.TestCaseResult.write_fuchsiaperf_json(
        results=trace_results,
        test_suite="Manual",
        output_path=pathlib.Path(args.output_path),
    )


if __name__ == "__main__":
    main()
