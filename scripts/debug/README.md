[#](#) Fuchsia Debugging Wrapper

This directory contains tools to bridge the gap between automated agents and
Fuchsia's standard debugging stack.

## Automated Debugging CLI

See the [zxdb_cli](./zxdb_cli/README.md) directory for the implementation of the
background daemon and turn-based CLI wrapper.

## Core Dump Capture

Run `fx debug dump <target> [-o <output>]` to capture a Zircon core dump or job
archive. The wrapper ensures a package server is running for `debug_agent` and
forwards arguments to `ffx debug dump`.
