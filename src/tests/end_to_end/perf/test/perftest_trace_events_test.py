# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os

import fuchsia_base_test
import tp_shell
from mobly import asserts, test_runner
from trace_processing import trace_importing, trace_model, trace_utils


class PerfTestTraceEventsTest(fuchsia_base_test.FuchsiaBaseTest):
    async def test_perftest_library_trace_events(self) -> None:
        async with self.dut.tracing.trace_session(
            categories=[
                "kernel",
                "perftest",
            ],
            buffer_size=36,
            download=True,
            directory=self.log_path,
            trace_file="trace.fxt",
        ):
            self.dut.ffx.run_test_component(
                "fuchsia-pkg://fuchsia.com/fuchsia_microbenchmarks#meta/fuchsia_microbenchmarks.cm",
                ffx_test_args=["--realm", "/core/testing/system-tests"],
                test_component_args=[
                    "-p",
                    "--quiet",
                    "--runs",
                    "4",
                    "--enable-tracing",
                    "--filter=^Null$",
                ],
                capture_output=False,
            )

        expected_event_names = [
            "test_group",
            "test_setup",
            "test_run",
            "test_run",
            "test_run",
            "test_run",
            "test_teardown",
        ]
        model = trace_importing.create_model_from_trace_file_path(
            os.path.join(self.log_path, "trace.fxt"),
            patterns=set(expected_event_names),
        )
        event_names = [
            event.name
            for event in trace_utils.filter_events(
                model.all_events(),
                category="perftest",
                type=trace_model.Event,
            )
        ]
        asserts.assert_equal(event_names, expected_event_names)

    async def test_process_and_thread_rename_with_nul_padded_buffer(
        self,
    ) -> None:
        """Tests that renaming a process and thread with a NUL-padded buffer via
        ZX_PROP_NAME while tracing is active records clean names in FXT that
        trace_processor_shell queries without trailing NULs (b/585382990).
        """
        trace_file = "rename_trace.fxt"
        trace_path = os.path.join(self.log_path, trace_file)
        async with self.dut.tracing.trace_session(
            categories=[
                "kernel",
            ],
            buffer_size=36,
            download=True,
            directory=self.log_path,
            trace_file=trace_file,
        ):
            self.dut.ffx.run_test_component(
                "fuchsia-pkg://fuchsia.com/set_name_helper#meta/set_name_helper.cm",
                capture_output=False,
            )

        with tp_shell.PerfettoTraceProcessor(trace_path) as tp:
            for table, id_col, expected_name in (
                ("process", "pid", "nul_padded_proc"),
                ("thread", "tid", "nul_padded_thread"),
            ):
                # Query with LIKE first so any regression with trailing NUL bytes
                # is still returned and fails the hex_name diagnostic assertion.
                rows = tp.run_query(
                    f"SELECT {id_col}, name, hex(name) AS hex_name FROM {table} "
                    f"WHERE name LIKE '{expected_name}%'"
                )
                asserts.assert_greater(
                    len(rows),
                    0,
                    f"Expected {table} matching '{expected_name}%', but found 0 rows.",
                )
                for row in rows:
                    asserts.assert_false(
                        row["hex_name"].endswith("00"),
                        f"{table} name contained trailing NUL bytes: hex={row['hex_name']}",
                    )
                    asserts.assert_equal(row["name"], expected_name)

                # Also verify SQLite exact equality directly, since Perfetto v59.1+
                # (SQLITE_UTF8_ZT) returns 0 rows for '=' when trailing NULs exist.
                exact_rows = tp.run_query(
                    f"SELECT {id_col} FROM {table} WHERE name = '{expected_name}'"
                )
                asserts.assert_greater(
                    len(exact_rows),
                    0,
                    f"Expected trace_processor_shell to match {table}.name = '{expected_name}', but found 0 rows.",
                )


if __name__ == "__main__":
    test_runner.main()
