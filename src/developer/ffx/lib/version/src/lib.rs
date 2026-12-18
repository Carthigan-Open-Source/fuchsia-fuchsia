// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::sync::LazyLock;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VersionInfo {
    /// Deprecated (always `None`). Preserved for backwards compatibility with
    /// external JSON schema consumers.
    pub commit_hash: Option<String>,
    /// Deprecated (always `None`). Preserved for backwards compatibility with
    /// external JSON schema consumers.
    pub commit_timestamp: Option<u64>,
    /// The build version, pulled from //build/info.
    pub build_version: Option<String>,
    /// The ABI revision denotes the semantics of the Fuchsia System Interface
    /// that an application expects the platform to provide. The number
    /// has no ordering relationship (higher is not newer or older).
    /// Can be mapped to an api_level using //sdk/version_history.json.
    pub abi_revision: Option<u64>,
    /// The API level denotes a set of APIs available when building an
    /// application for a given release of the FUCHSIA IDK. Higher number
    /// means newer.
    /// Can be mapped to an abi_revision using //sdk/version_history.json.
    pub api_level: Option<u64>,
    /// Path of the actual FFX executable.
    pub exec_path: Option<String>,
    /// Build ID of the FFX executable.
    pub build_id: Option<String>,
}

type VersionBuf = [u8; 64];

#[used]
#[unsafe(no_mangle)]
#[cfg_attr(target_os = "macos", unsafe(link_section = ".FFX_BUILD,.ffx_build"))]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".ffx_build"))]
static BUILD_VERSION: VersionBuf = ['v' as u8; 64];

pub fn build_info() -> VersionInfo {
    static CACHED_BUILD_INFO: LazyLock<VersionInfo> = LazyLock::new(|| {
        // SAFETY: We're using read_volatile to prevent the compiler from optimizing
        // on the value of the static provided in this file, since it will be
        // overridden in a later build step. The value we read is the same type as
        // the original static.
        let build_version =
            &unsafe { (BUILD_VERSION.as_ptr() as *const VersionBuf).read_volatile() };

        let null_char = |b: &u8| *b == 0;
        let build_version = &build_version
            [..build_version.iter().position(null_char).unwrap_or(build_version.len())];
        build_info_impl(
            &CString::new(build_version)
                .expect("ffx build error: invalid version string format embedded")
                .to_string_lossy(),
        )
    });
    CACHED_BUILD_INFO.clone()
}

/// Constructs [`VersionInfo`] using an externally supplied `build_version`
/// (for example, read from subtool metadata) instead of the `.ffx_build` section.
pub fn build_info_with_version(build_version: Option<String>) -> VersionInfo {
    build_info_impl(build_version.as_deref().unwrap_or_default())
}

fn build_info_impl(raw_build_version: &str) -> VersionInfo {
    let vh = version_history_data::HISTORY.get_misleading_version_for_ffx();
    let trimmed = raw_build_version.trim();
    let build_version = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };

    VersionInfo {
        build_version,
        abi_revision: Some(vh.abi_revision.as_u64()),
        api_level: Some(
            #[allow(deprecated)]
            vh.api_level.as_u64(),
        ),
        exec_path: std::env::current_exe().map(|x| x.to_string_lossy().to_string()).ok(),
        ..Default::default()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const FAKE_BUILD_VERSION: &str = "20201118";

    #[test]
    fn test_build_info_valid() {
        let result = build_info_impl(FAKE_BUILD_VERSION);

        let version = version_history_data::HISTORY.get_misleading_version_for_ffx();
        assert_eq!(
            result,
            VersionInfo {
                commit_hash: None,
                commit_timestamp: None,
                build_version: Some(FAKE_BUILD_VERSION.to_string()),
                abi_revision: Some(version.abi_revision.as_u64()),
                api_level: Some(
                    #[allow(deprecated)]
                    version.api_level.as_u64()
                ),
                exec_path: std::env::current_exe().map(|x| x.to_string_lossy().to_string()).ok(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn test_build_info_trims_whitespace() {
        let result = build_info_impl(&format!("  {FAKE_BUILD_VERSION}\n"));
        assert_eq!(result.build_version.as_deref(), Some(FAKE_BUILD_VERSION));
    }

    #[test]
    fn test_build_info_empty() {
        let version = version_history_data::HISTORY.get_misleading_version_for_ffx();
        let expected = VersionInfo {
            commit_hash: None,
            commit_timestamp: None,
            build_version: None,
            abi_revision: Some(version.abi_revision.as_u64()),
            api_level: Some(
                #[allow(deprecated)]
                version.api_level.as_u64(),
            ),
            exec_path: std::env::current_exe().map(|x| x.to_string_lossy().to_string()).ok(),
            ..Default::default()
        };

        assert_eq!(build_info_impl(""), expected);
        assert_eq!(build_info_impl("   \n"), expected);
    }

    #[test]
    fn test_build_info_with_version() {
        assert_eq!(
            build_info_with_version(Some(format!("  {FAKE_BUILD_VERSION}\n"))).build_version,
            Some(FAKE_BUILD_VERSION.to_string())
        );
        assert_eq!(build_info_with_version(None).build_version, None);
        assert_eq!(build_info_with_version(Some("  \n".to_string())).build_version, None);
    }
}
