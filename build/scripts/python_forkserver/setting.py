# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Whether a checkout runs its Python build actions on the forkserver.

Reads //.fx/config/python_forkserver with the same rule as
python_forkserver.gni, which decides whether build commands go through
client.py. Ninja regenerates at the start of a build when the file changes,
so `fx build` starts a server exactly when the regenerated commands use one.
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


# LINT.ThenChange(
#   //build/scripts/python_forkserver/client.py:turn_off,
#   //build/scripts/python_forkserver/python_forkserver.gni:rule,
# )
