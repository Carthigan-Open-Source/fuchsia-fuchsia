#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Creates a minimal Docker archive tarball for testing starnix_docker_container()."""

import io
import json
import sys
import tarfile


def _add_bytes(tf: tarfile.TarFile, name: str, data: bytes):
    info = tarfile.TarInfo(name=name)
    info.size = len(data)
    info.mode = 0o644
    tf.addfile(info, io.BytesIO(data))


def main() -> int:
    out_path = sys.argv[1]
    layer_buf = io.BytesIO()
    with tarfile.open(fileobj=layer_buf, mode="w") as layer_tf:
        _add_bytes(layer_tf, "etc/hello", b"hello\n")

    manifest = ({"Config": "config.json", "Layers": ("layer0.tar",)},)
    config = {"architecture": "amd64", "config": {"Cmd": ["/bin/sh"]}}

    with tarfile.open(out_path, mode="w") as tf:
        _add_bytes(tf, "manifest.json", json.dumps(manifest).encode("utf-8"))
        _add_bytes(tf, "config.json", json.dumps(config).encode("utf-8"))
        _add_bytes(tf, "layer0.tar", layer_buf.getvalue())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
