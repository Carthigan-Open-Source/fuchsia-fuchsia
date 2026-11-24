#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""
Returns wakeup metrics in a JSON file.
"""
import argparse
import json
import logging
import pathlib
from collections.abc import Sequence

from reporting import metrics
from trace_processing import trace_importing
from trace_processing.metrics import wakeup

logging.basicConfig(level=logging.INFO)


def main(argv: Sequence[str] | None = None) -> None:
    """
    Takes in a trace file (.fxt or .fxt.zst) and writes metrics in
    fuchsiaperf.json format to `output_path`.
    """
    parser = argparse.ArgumentParser()
    parser.add_argument("path_to_config", type=str)
    parser.add_argument("path_to_trace", type=str)
    parser.add_argument("output_path", type=str)
    args = parser.parse_args(argv)

    with open(args.path_to_config, "r") as file:
        try:
            config = json.load(file)
            label: str = config["label"]
            event_names: list[str] = [e["name"] for e in config["events"]]
        except Exception as e:
            raise Exception(f"Problem parsing {args.path_to_config}", e)

    if not event_names:
        raise Exception("can't parse trace without a list of events")

    if not args.output_path.endswith(".fuchsiaperf.json"):
        raise Exception("output path must use .fuchsiaperf.json extension")

    if not args.path_to_trace.endswith((".fxt", ".fxt.zst")):
        raise ValueError("trace must be in .fxt or .fxt.zst format")

    model = trace_importing.create_model_from_trace_file_path(
        args.path_to_trace, without_json_conversion=True
    )
    trace_results = wakeup.WakeupMetricsProcessor(
        label, event_names
    ).process_metrics(model)
    metrics.TestCaseResult.write_fuchsiaperf_json(
        results=trace_results,
        test_suite="Manual",
        output_path=pathlib.Path(args.output_path),
    )


if __name__ == "__main__":
    main()
