#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for delivery_blob_config.py."""

import json
import pathlib
import tempfile
import unittest

import delivery_blob_config


class DeliveryBlobConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self.tmp = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )

    def test_valid_manifests(self) -> None:
        manifest_path = self.tmp / "image_assembly.json"
        output_path = self.tmp / "delivery_blob_config.json"
        for manifest, expected in (
            ({"delivery_blob_type": 2}, 2),
            ({"delivery_blob_type": 3}, 3),
            ({"delivery_blob_type": None}, 1),
            ({}, 1),
        ):
            with self.subTest(manifest=manifest):
                manifest_path.write_text(json.dumps(manifest))
                rc = delivery_blob_config.main(
                    (
                        "--assembly-manifest",
                        str(manifest_path),
                        "--output",
                        str(output_path),
                    )
                )
                self.assertEqual(rc, 0)
                self.assertEqual(
                    json.loads(output_path.read_text()), {"type": expected}
                )

    def test_rejects_invalid_values(self) -> None:
        manifest_path = self.tmp / "image_assembly.json"
        output_path = self.tmp / "delivery_blob_config.json"
        raw_payloads = (
            *(
                json.dumps({"delivery_blob_type": val})
                for val in (False, True, 0, -1, "2")
            ),
            "[1]",
        )
        for payload in raw_payloads:
            with self.subTest(payload=payload):
                manifest_path.write_text(payload)
                with self.assertRaises(ValueError):
                    delivery_blob_config.main(
                        (
                            "--assembly-manifest",
                            str(manifest_path),
                            "--output",
                            str(output_path),
                        )
                    )


if __name__ == "__main__":
    unittest.main()
