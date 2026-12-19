// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_build_version::VersionInfo;
use fho::{FfxContext, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io::Write;

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, JsonSchema)]
pub struct Versions {
    pub tool_version: VersionInfo,
    /// Preserved for backwards compatibility with external JSON schema consumers.
    pub daemon_version: Option<VersionInfo>,
}

pub fn format_version_info(header: &str, info: &VersionInfo, verbose: bool) -> String {
    let build_version = info.build_version.as_deref().unwrap_or("(unknown build version)");
    if !verbose {
        return build_version.to_owned();
    }

    // Convert the ABI revision back to hex string so that it matches
    // the format in //sdk/version_history.json.
    let abi_revision = match info.abi_revision {
        Some(abi) => format!("{:#X}", abi),
        None => String::from("(unknown ABI revision)"),
    };
    let api_level = match info.api_level {
        Some(api) => format!("{}", api),
        None => String::from("(unknown API level)"),
    };

    format!(
        "\
{header}:
  abi-revision: {abi_revision}
  api-level: {api_level}
  build-version: {build_version}",
    )
}

pub fn format_versions<W: Write>(version_info: &Versions, verbose: bool, w: &mut W) -> Result<()> {
    writeln!(w, "{}", format_version_info("ffx", &version_info.tool_version, verbose)).bug()?;

    if let Some(daemon_version_info) = version_info.daemon_version.as_ref() {
        writeln!(w, "\n{}", format_version_info("daemon", daemon_version_info, verbose)).bug()?;
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    pub const FAKE_FRONTEND_BUILD_VERSION: &str = "fake frontend build";
    pub const FAKE_ABI_REVISION: u64 = 17063755220075245312;
    pub const FAKE_API_LEVEL: u64 = 7;

    pub fn frontend_info() -> VersionInfo {
        VersionInfo {
            build_version: Some(FAKE_FRONTEND_BUILD_VERSION.to_string()),
            abi_revision: Some(FAKE_ABI_REVISION),
            api_level: Some(FAKE_API_LEVEL),
            ..Default::default()
        }
    }

    fn run_version_test(
        tool_version: VersionInfo,
        daemon_version: Option<VersionInfo>,
        verbose: bool,
    ) -> String {
        let mut writer = Vec::new();
        let versions = Versions { tool_version, daemon_version };
        let result = format_versions(&versions, verbose, &mut writer);
        assert!(result.is_ok());
        String::from_utf8(writer).unwrap()
    }

    #[test]
    fn test_success() {
        let output = run_version_test(frontend_info(), None, false);
        assert_eq!(output, format!("{}\n", FAKE_FRONTEND_BUILD_VERSION));
    }

    #[test]
    fn test_empty_version_info_not_verbose() {
        let output = run_version_test(VersionInfo::default(), None, false);
        assert_eq!(output, "(unknown build version)\n");
    }

    #[test]
    fn test_success_verbose() {
        let output = run_version_test(frontend_info(), None, true);
        assert_eq!(
            output,
            format!(
                "\
ffx:
  abi-revision: {FAKE_ABI_REVISION:#X}
  api-level: {FAKE_API_LEVEL}
  build-version: {FAKE_FRONTEND_BUILD_VERSION}
"
            )
        );
    }

    #[test]
    fn test_empty_version_info_verbose() {
        let output = run_version_test(VersionInfo::default(), None, true);
        assert_eq!(
            output,
            "\
ffx:
  abi-revision: (unknown ABI revision)
  api-level: (unknown API level)
  build-version: (unknown build version)
"
        );
    }
}
