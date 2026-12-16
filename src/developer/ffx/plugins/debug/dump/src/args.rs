// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};
use ffx_core::ffx_command;

/// Options for "ffx debug dump".
#[ffx_command()]
#[derive(ArgsInfo, FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "dump",
    description = "save a Zircon core dump of a live process or job",
    example = "To dump a process or job by koid:

    $ ffx debug dump 12345

To dump every process of a component (a job archive):

    $ ffx debug dump /core/ffx-laboratory:my_app -o my_app.a.zst",
    note = "The target keeps running. Its processes are suspended while their state is
collected. Open the result with `zxdb --core <file>`."
)]
pub struct DumpCommand {
    /// what to dump: a process or job koid (decimal or 0x-hex), a component moniker
    /// (e.g. /core/ffx-laboratory:foo) or a component URL. A component target dumps the
    /// component's job.
    #[argh(positional)]
    pub target: String,

    /// output file. Defaults to core.<koid>.zst or core.<component>.zst in the current
    /// directory.
    #[argh(option, short = 'o')]
    pub output: Option<String>,
}
