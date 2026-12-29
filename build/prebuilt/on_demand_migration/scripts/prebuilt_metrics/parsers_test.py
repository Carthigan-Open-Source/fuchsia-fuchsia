#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for parsers.py."""

import gzip
import json
import pathlib
import tempfile
import unittest

import parsers


class ParsersTest(unittest.TestCase):
    def test_parse_bazel_profile_gzipped_and_plain(self) -> None:
        sample_profile = {
            "traceEvents": [
                {
                    "cat": "action processing",
                    "name": "Fetching CIPD prebuilt //prebuilt/tzres/metaZones.res",
                    "ph": "X",
                    "dur": 200000,
                    "args": {"mnemonic": "CipdPrebuiltFetch"},
                },
                {
                    "cat": "action processing",
                    "name": "Fetching CIPD prebuilt //prebuilt/ffmpeg/LICENSE",
                    "ph": "X",
                    "dur": 400000,
                    "args": {"mnemonic": "CipdPrebuiltFetch"},
                },
                {
                    "cat": "action processing",
                    "name": "BazelWorkspaceStatusAction",
                    "ph": "X",
                    "dur": 5000,
                    "args": {"mnemonic": "BazelWorkspaceStatusAction"},
                },
                {
                    "cat": "critical path component",
                    "name": "action 'Fetching CIPD prebuilt //prebuilt/ffmpeg/LICENSE'",
                    "ph": "X",
                    "dur": 400000,
                },
                {
                    "cat": "critical path component",
                    "name": "action 'BazelWorkspaceStatusAction'",
                    "ph": "X",
                    "dur": 100000,
                },
            ]
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            gz_path = root / "command.profile.gz"
            gz_path.write_bytes(
                gzip.compress(json.dumps(sample_profile).encode("utf-8"))
            )
            plain_path = root / "command.profile.json"
            plain_path.write_text(json.dumps(sample_profile), encoding="utf-8")

            for profile_path in (gz_path, plain_path):
                parsed = parsers.parse_bazel_profile(profile_path)
                self.assertEqual(parsed["cipd_actions_executed"], 2)
                self.assertAlmostEqual(parsed["cipd_cumulative_wall_ms"], 600.0)
                self.assertAlmostEqual(parsed["total_critical_path_ms"], 500.0)
                self.assertAlmostEqual(parsed["cipd_critical_path_ms"], 400.0)
                self.assertSequenceEqual(
                    parsed["reexecuted_cipd_actions"],
                    (
                        "Fetching CIPD prebuilt //prebuilt/ffmpeg/LICENSE",
                        "Fetching CIPD prebuilt //prebuilt/tzres/metaZones.res",
                    ),
                )

            cached_path = root / "cached.profile.json"
            cached_path.write_text(
                json.dumps(
                    {
                        "traceEvents": [
                            {
                                "cat": "critical path component",
                                "name": "action 'Fetching CIPD prebuilt //prebuilt/jq/bin/jq'",
                                "ph": "X",
                                "dur": 50000,
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            cached = parsers.parse_bazel_profile(cached_path)
            self.assertEqual(cached["cipd_actions_executed"], 0)
            self.assertAlmostEqual(cached["total_critical_path_ms"], 50.0)
            self.assertAlmostEqual(cached["cipd_critical_path_ms"], 0.0)

    def test_parse_aquery_jsonproto_expands_transitive_depsets(self) -> None:
        aquery_payload = {
            "pathFragments": [
                {"id": 1, "label": "fuchsia_build_generated"},
                {"id": 2, "label": "jiri_snapshot.xml", "parentId": 1},
                {"id": 3, "label": "pins"},
                {"id": 4, "label": "tzres.pin", "parentId": 3},
            ],
            "artifacts": [
                {"id": 10, "pathFragmentId": 2},
                {"id": 11, "pathFragmentId": 4},
            ],
            "depSetOfFiles": [
                {"id": 100, "directArtifactIds": [10]},
                {"id": 101, "directArtifactIds": [11]},
                {"id": 102, "transitiveDepSetIds": [101]},
            ],
            "targets": [
                {"id": 1, "label": "//build/prebuilt/ffmpeg:license"},
                {"id": 2, "label": "//build/prebuilt/tzres:meta_zones"},
            ],
            "actions": [
                {
                    "mnemonic": "CipdPrebuiltFetch",
                    "targetId": 1,
                    "inputDepSetIds": [100],
                },
                {
                    "mnemonic": "CipdPrebuiltFetch",
                    "targetId": 2,
                    "inputDepSetIds": [102],
                },
                {
                    "mnemonic": "OtherAction",
                    "targetId": 1,
                    "inputDepSetIds": [],
                },
            ],
        }
        parsed = parsers.parse_aquery_jsonproto(aquery_payload)
        self.assertEqual(parsed["total_cipd_actions"], 2)
        self.assertEqual(parsed["pin_strategy"], "mixed")
        self.assertSequenceEqual(
            parsed["targets_using_jiri_snapshot"],
            ("//build/prebuilt/ffmpeg:license",),
        )
        self.assertSequenceEqual(
            parsed["targets_using_per_package_pins"],
            ("//build/prebuilt/tzres:meta_zones",),
        )
        self.assertEqual(
            parsed["per_package_pins"],
            {"//build/prebuilt/tzres:meta_zones": ("pins/tzres.pin",)},
        )

    def test_parse_ninja_query_and_explain(self) -> None:
        query_out = (
            "gen/prebuilt/gn/gn:\n"
            "  input: __rule\n"
            "    | ../../.jiri_root/update_history/latest\n"
            "  outputs:\n"
            "    phony/gn\n"
            "gen/prebuilt/tzres/LICENSE:\n"
            "  input: __rule2\n"
            "    | gen/build/prebuilt/tzres/license.cipd_pin\n"
            "    | phony/build/prebuilt/tzres/license.cipd_pin\n"
            "    || gen/build/prebuilt/tzres/order_only.cipd_pin\n"
            "    || ../../.jiri_root/update_history/latest\n"
            "  validations:\n"
            "    gen/build/prebuilt/tzres/validation.cipd_pin\n"
            "    ../../.jiri_root/update_history/latest\n"
            "  outputs:\n"
            "    phony/tzres\n"
        )
        parsed_query = parsers.parse_ninja_query_output(query_out)
        self.assertSequenceEqual(
            parsed_query["gen/prebuilt/gn/gn"]["monolithic_pins"],
            ("../../.jiri_root/update_history/latest",),
        )
        self.assertSequenceEqual(
            parsed_query["gen/prebuilt/tzres/LICENSE"]["monolithic_pins"],
            (),
        )
        self.assertSequenceEqual(
            parsed_query["gen/prebuilt/tzres/LICENSE"]["per_package_pins"],
            ("gen/build/prebuilt/tzres/license.cipd_pin",),
        )

        explain_out = (
            "ninja explain: gen/prebuilt/gn/gn is dirty\n"
            "ninja explain: gen/prebuilt/tzres/LICENSE.cipd_pin is dirty\n"
            "ninja explain: output obj/consumer.stamp older than most recent "
            "input gen/prebuilt/tzres/LICENSE (100 vs 200)\n"
            "ninja explain: build.ninja.d is dirty\n"
        )
        parsed_explain = parsers.parse_ninja_explain_output(
            explain_out,
            ("gen/prebuilt/gn/gn", "gen/prebuilt/tzres/LICENSE"),
        )
        self.assertFalse(parsed_explain["build_ninja_dirty"])
        self.assertEqual(parsed_explain["explain_line_count"], 4)
        self.assertSequenceEqual(
            parsed_explain["dirtied_gn_targets"], ("gen/prebuilt/gn/gn",)
        )
        self.assertTrue(
            parsers.parse_ninja_explain_output(
                "ninja explain: output build.ninja older than input\n", ()
            )["build_ninja_dirty"]
        )
        self.assertTrue(
            parsers.parse_ninja_explain_output(
                "ninja explain: output build.ninja.stamp older than most "
                "recent input ../../.jiri_root/update_history/latest "
                "(1 vs 2)\n",
                (),
            )["build_ninja_dirty"]
        )


if __name__ == "__main__":
    unittest.main()
