// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::commands::types::*;
use crate::types::Error;
use argh::{ArgsInfo, FromArgs};
use safe_string::TermSafe;
use serde::Serialize;
use std::fmt;

/// Lists all available ArchiveAccessor in the system and their selector for use in "accessor"
/// arguments in other sub-commands.
#[derive(Default, ArgsInfo, FromArgs, PartialEq, Debug)]
#[argh(subcommand, name = "list-accessors")]
pub struct ListAccessorsCommand {}

impl Command for ListAccessorsCommand {
    type Result = ListAccessorsResult;

    async fn execute<P: DiagnosticsProvider>(self, provider: &P) -> Result<Self::Result, Error> {
        let paths = provider.get_accessor_paths().await?;
        Ok(ListAccessorsResult(paths))
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ListAccessorsResult(Vec<String>);

impl fmt::Display for ListAccessorsResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for item in self.0.iter() {
            writeln!(f, "{}", TermSafe::from_str_escaped(item))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn list_accessors_display_sanitizes_control_characters() {
        let result = ListAccessorsResult(vec![
            "bootstrap/archivist:fuchsia.diagnostics.ArchiveAccessor\x1b[2J\u{009d}0;x\u{009c}"
                .to_string(),
        ]);
        let rendered = result.to_string();
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\u{009d}'));
        assert!(!rendered.contains('\u{009c}'));
        assert_eq!(
            rendered,
            "bootstrap/archivist:fuchsia.diagnostics.ArchiveAccessor\\u{1b}[2J\\u{9d}0;x\\u{9c}\n"
        );
    }
}
