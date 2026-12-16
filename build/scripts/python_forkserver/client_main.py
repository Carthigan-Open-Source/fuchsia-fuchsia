# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Runs client.py's main() from its cached bytecode.

Build actions run `python3 -S client_main.py SCRIPT [ARGS...]`. The
interpreter compiles the file it's given from source every time, but loads
imported modules from their bytecode cache, so this file stays tiny and
imports client.py.
"""

import client

if __name__ == "__main__":
    client.main()
