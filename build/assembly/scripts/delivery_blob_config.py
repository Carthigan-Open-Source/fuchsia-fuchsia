#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Extract delivery_blob_config.json from an image assembly manifest."""

import argparse
import json
import pathlib
import sys
from collections.abc import Sequence

_DEFAULT_DELIVERY_BLOB_TYPE = 1


def _read_delivery_blob_type(path: pathlib.Path) -> int:
    data = json.loads(path.read_text())
    if not isinstance(data, dict):
        raise ValueError(f"Expected JSON object in {path}")
    val = data.get("delivery_blob_type")
    if val is None:
        return _DEFAULT_DELIVERY_BLOB_TYPE
    if isinstance(val, bool) or not isinstance(val, int) or val <= 0:
        raise ValueError(f"Invalid delivery_blob_type in {path}: {val!r}")
    return val


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--assembly-manifest", type=pathlib.Path, required=True)
    parser.add_argument("--output", type=pathlib.Path, required=True)
    args = parser.parse_args(argv)
    blob_type = _read_delivery_blob_type(args.assembly_manifest)
    args.output.write_text(json.dumps({"type": blob_type}) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
