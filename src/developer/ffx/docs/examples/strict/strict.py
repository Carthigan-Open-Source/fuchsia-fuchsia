# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os

import ffx

# This working example uses the companion `ffx` wrapper module (`ffx.py`),
# which provides a simple `FfxRunner` interface around `ffx --strict`
# invocations with `--machine json` output.
#
# Because `ffx --strict` does not read environment variables or user, build,
# or global config files, we supply a few required settings up front:
# * The SSH private key (`ssh.priv`), since it is not read from the environment.
# * An explicit log file path (`-o`), so logging always goes to a known place.
# * A resolved target address (`-t`), or a single explicit discovery step up
#   front in `FfxRunner` when a nodename is given or omitted.
# * `ffx.subtool-search-paths` for external subtools such as `component`
#   (discovered once up front by `FfxRunner` if not passed explicitly).
#
# In return, the script stays concise while addressing the problems shown in
# `non_strict.py`:
# * Commands return parsed JSON instead of human-oriented text.
# * Behavior does not depend on ambient environment variables or hidden config.
# * Target resolution happens once, explicitly, rather than implicitly on every
#   invocation.
# * The only configuration overrides are the ones explicitly passed to `ffx`.
# * Log output goes to the exact file specified.
#
# Example usage (`FUCHSIA_NODENAME` and `FUCHSIA_SSH_KEY` are optional):
#   python3 strict.py
#   FUCHSIA_NODENAME=<ip:port> FUCHSIA_SSH_KEY=<path> python3 strict.py

ssh_key = os.environ.get(
    "FUCHSIA_SSH_KEY", os.path.expanduser("~/.ssh/fuchsia_ed25519")
)
# Create the runner. If `FUCHSIA_NODENAME` is omitted, `FfxRunner` discovers the
# single available target once up front; if it is a nodename rather than an
# address, `FfxRunner` resolves it to an address before running strict commands.
target_name = os.environ.get("FUCHSIA_NODENAME")
runner = ffx.FfxRunner("my.log", ssh_key, target_name)

# Verify target connectivity with `ffx target echo Hello` and check the parsed
# JSON message rather than scraping human-readable output.
print("Running ffx target echo Hello in strict mode:")
out = runner.target_echo("Hello")
print(out)
print()
assert out == "Hello", f"expected:\n\t'Hello'\ngot:\n\t'{out}'"

# Run `ffx target list` in strict mode. Emulators are only discovered when
# `shared_data` is configured, so this may print `[]` against an emulator.
print("Running ffx target list in strict mode:")
target_list = runner.target_list()
print(target_list)
print()

# Fetch structured target and build metadata with `ffx target show`.
print("Running ffx target show in strict mode:")
target_show = runner.target_show()
print(target_show)
print()

# Invoke an external subtool (`ffx component list`) in strict mode and report
# the number of component instances found on the target.
print("Running ffx component list in strict mode:")
component_list = runner.component_list()
print(
    f"{len(component_list['instances'])} components are found on this target device."
)
print()
