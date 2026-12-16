// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};
use fdomain_fuchsia_developer_remotecontrol as rc;
use fdomain_fuchsia_starnix_container as fstarcontainer;
use fho::{FfxContext, Result};
use safe_string::TermSafe;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::*;

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "vmo",
    example = "ffx starnix vmo -k 123456",
    description = "Return all processes that have references to a file backed by a vmo with koid"
)]
pub struct StarnixVmoCommand {
    #[argh(option, short = 'k')]
    /// koid of the vmo to search for references to.
    pub koid: u64,
}

pub async fn starnix_vmo(
    StarnixVmoCommand { koid }: StarnixVmoCommand,
    rcs_proxy: &rc::RemoteControlProxy,
) -> Result<VmoCommandOutput> {
    let controller_proxy = connect_to_controller(&rcs_proxy, None).await?;
    let mut references = controller_proxy
        .get_vmo_references(&fstarcontainer::ControllerGetVmoReferencesRequest {
            koid: Some(koid),
            ..Default::default()
        })
        .await
        .bug_context("fetching vmo references")?
        .references
        .bug_context("reading references field")?
        .into_iter()
        .map(VmoReference::try_from)
        .collect::<Result<Vec<_>, _>>()
        .bug_context("converting fidl type to json type")?;
    references.sort();
    Ok(VmoCommandOutput { koid, references })
}

#[derive(Debug, JsonSchema, Deserialize, Serialize)]
pub struct VmoCommandOutput {
    pub koid: u64,
    pub references: Vec<VmoReference>,
}

impl std::fmt::Display for VmoCommandOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.references.is_empty() {
            writeln!(f, "Didn't find any references to vmo with koid {:?}", self.koid)?;
        } else {
            for reference in &self.references {
                writeln!(f, "{reference}")?;
            }
        }
        Ok(())
    }
}

// Redefinition of fidl_fuchsia_starnix_container_common::VmoReference for JSON.
#[derive(Debug, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct VmoReference {
    /// The Starnix pid of the process containing a file backed by the vmo.
    pub pid: u64,
    /// The name of the process containing a file backed by the vmo (raw, unescaped for machine
    /// JSON output; [`std::fmt::Display`] escapes terminal control characters).
    pub process_name: String,
    /// The file descriptor number in the process that refers to the vmo.
    pub fd: i32,
    /// The koid of the vmo.
    pub koid: u64,
}

/// Formats a [`VmoReference`] for human-readable terminal display, escaping terminal control
/// characters in `process_name` via [`TermSafe::from_str_escaped`].
impl std::fmt::Display for VmoReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = TermSafe::from_str_escaped(&self.process_name);
        writeln!(f, "pid: {}, name: {name}, fd: {}", self.pid, self.fd)
    }
}

impl TryFrom<fstarcontainer::VmoReference> for VmoReference {
    type Error = anyhow::Error;

    fn try_from(value: fstarcontainer::VmoReference) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            pid: value.pid.bug_context("reading pid field")?,
            process_name: value.process_name.bug_context("reading process_name field")?,
            fd: value.fd.bug_context("reading fd field")?,
            koid: value.koid.bug_context("reading koid field")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::{Format, TestBuffers, ToolIO as _, VerifiedMachineWriter};

    #[fuchsia::test]
    fn test_vmo_reference_display_escapes_control_characters() {
        let raw_name = "evil\x1b[31m\nfake\r\u{009b}2J\x7f";
        let reference = VmoReference::try_from(fstarcontainer::VmoReference {
            pid: Some(42),
            process_name: Some(raw_name.to_string()),
            fd: Some(3),
            koid: Some(100),
            ..Default::default()
        })
        .expect("TryFrom should succeed");

        let output = VmoCommandOutput { koid: 100, references: vec![reference] };

        let human_buf = TestBuffers::default();
        let mut human_writer = VerifiedMachineWriter::new_test(None, &human_buf);
        human_writer.item(&output).expect("human output should succeed");
        assert_eq!(
            human_buf.into_stdout_str(),
            "pid: 42, name: evil\\u{1b}[31m\\nfake\\r\\u{9b}2J\\u{7f}, fd: 3\n\n\n"
        );

        let json_buf = TestBuffers::default();
        let mut json_writer = VerifiedMachineWriter::new_test(Some(Format::Json), &json_buf);
        json_writer.item(&output).expect("json output should succeed");
        let json_out = json_buf.into_stdout_str();
        assert!(
            json_out.contains("\"process_name\":\"evil\\u001b[31m\\nfake\\r\u{009b}2J\x7f\""),
            "machine JSON output must preserve raw process_name, got: {json_out:?}"
        );
    }

    #[fuchsia::test]
    fn test_vmo_reference_display_preserves_printable_utf8() {
        let reference =
            VmoReference {
                pid: 7, process_name: "app-日本語-🚀".to_string(), fd: 1, koid: 200
            };
        assert_eq!(reference.to_string(), "pid: 7, name: app-日本語-🚀, fd: 1\n");
    }
}
