// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};
use ffx_core::ffx_command;

#[ffx_command()]
#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "set",
    description = "Replace the registry with the targets that match the queries",
    example = "To register two devices by serial number and one by address:

    $ ffx --strict -c shared_data=/tmp/session ... target registry set \\
        id:0123456789 id:ABCDEF0123 127.0.0.1:8022",
    note = "Finds one target for each query and writes the results as the entire
registry. Targets that were in the registry before and match none of the
queries are dropped.

A query that names a target by serial number or nodename is found by discovery.
A query that is an address is connected to directly to learn the target's name
and serial number, so it also works for targets that discovery cannot see.

Nothing is written unless every query matches exactly one target.",
    error_code(
        1,
        "A query matched no target or several targets, or two queries matched the same target."
    )
)]
pub struct SetCommand {
    #[argh(switch)]
    /// register all currently reachable targets instead of explicit queries
    pub all: bool,

    #[argh(positional)]
    /// targets to register: serial numbers (`id:<serial>`), nodenames, or addresses
    pub queries: Vec<String>,
}
