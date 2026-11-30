# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Whether a checkout runs its Python build actions on the forkserver.

Reads and writes //.fx/config/python_forkserver with the same rule as
python_forkserver.gni, which decides whether build commands go through
client.py. Ninja regenerates at the start of a build when the file changes, so
`fx build` starts a server exactly when the regenerated commands use one.
`fx build-forkserver` writes it via //tools/devshell/build_forkserver.py.
"""

import pathlib

# LINT.IfChange(rule)
_CONFIG = pathlib.Path(".fx/config/python_forkserver")
_ON = "FX_BUILD_INTERNAL_PYTHON_FORKSERVER=1"


def load(source_dir: pathlib.Path) -> bool:
    """Returns True if a line of the config file is exactly _ON.

    A missing file, or anything else, is off. This ignores whitespace around
    each line because GN's read_file(..., "list lines") trims each line too
    (`gn help io_conversion`).
    """
    try:
        text = (source_dir / _CONFIG).read_text()
    except (OSError, UnicodeDecodeError):
        return False
    return any(line.strip() == _ON for line in text.splitlines())


def save(source_dir: pathlib.Path, enabled: bool) -> None:
    """Writes the config file so that load() returns `enabled`.

    Turning it off empties the file rather than deleting it: GN regenerates
    when the file changes, but not when it appears or disappears.
    """
    config = source_dir / _CONFIG
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(f"{_ON}\n" if enabled else "")


# LINT.ThenChange(//build/scripts/python_forkserver/python_forkserver.gni:rule)
