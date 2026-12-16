# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""File-handling utilities for build-time scripts.

This module only uses the standard library so that standalone build scripts
invoked directly by GN actions or host tools can import it without extra
dependencies.
"""

import os
import pathlib


def write_file_if_changed(
    path: str | os.PathLike[str],
    content: str | bytes,
) -> bool:
    """Write content to path only if its bytes differ from the existing file.

    Preserves the file's mtime when its contents are unchanged, allowing build
    systems like Ninja (`restat = 1`) to skip downstream rebuilds. Symlinks are
    always replaced with a regular file without modifying the symlink target.

    Args:
        path: Destination file path.
        content: File contents (`str` is encoded as UTF-8).

    Returns:
        True if the file was written, False if it was already up to date.
    """
    data = content.encode("utf-8") if isinstance(content, str) else content
    dest = pathlib.Path(path)
    if not dest.is_symlink():
        try:
            if dest.read_bytes() == data:
                return False
        except OSError:
            pass
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.is_symlink() or dest.exists():
        dest.unlink()
    dest.write_bytes(data)
    return True
