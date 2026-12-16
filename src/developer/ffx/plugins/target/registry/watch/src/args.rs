// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};
use ffx_core::ffx_command;

#[ffx_command()]
#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "watch",
    description = "Keep the registry current for the targets that match the queries",
    example = "To keep two devices registered while a test reboots them:

    $ ffx --strict -c shared_data=/tmp/session ... target registry watch \\
        id:0123456789 id:ABCDEF0123",
    note = "Runs until it is stopped. Each time discovery sees a target that matches
one of the queries, its entry in the registry is added or updated with the
address it was seen at. Entries are never removed, so a target that is
rebooting keeps its last address until it is seen again.

Discovery runs without a timeout, using the configured transports. A target is
recorded only while it is running Fuchsia; seeing it in the bootloader leaves
its entry unchanged.

The command prints one line when it starts watching and one line each time it
changes the registry. With `--machine json`, each line is a JSON object.

Queries are serial numbers (`id:<serial>`) or nodenames. An address can't change
while it identifies the target, so register addresses with
`ffx target registry set` instead.",
    error_code(1, "A query is an address, or discovery stopped.")
)]
pub struct WatchCommand {
    #[argh(positional)]
    /// targets to keep registered: serial numbers (`id:<serial>`) or nodenames
    pub queries: Vec<String>,
}
