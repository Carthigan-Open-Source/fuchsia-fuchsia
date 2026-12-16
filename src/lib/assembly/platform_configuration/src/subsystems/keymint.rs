// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::{Context as _, ensure};
use assembly_config_capabilities::{Config, ConfigValueType};
use assembly_config_schema::platform_settings::keymint_config::KeymintConfig;

/// Configuration capability for the OS version.
const KEYMINT_OS_VERSION_CONFIG: &str = "fuchsia.keymint.OsVersion";
/// Configuration capability for the OS security patch level.
const KEYMINT_SECURITY_PATCH_CONFIG: &str = "fuchsia.keymint.SecurityPatch";
/// Configuration capability for the vendor security patch level.
const KEYMINT_VENDOR_SECURITY_PATCH_CONFIG: &str = "fuchsia.keymint.VendorSecurityPatch";
/// Maximum string length for the `fuchsia.keymint.*` capabilities.
const KEYMINT_BUILD_INFO_MAX_SIZE: u32 = 32;

pub(crate) struct KeymintSubsystem;
impl DefineSubsystemConfiguration<KeymintConfig> for KeymintSubsystem {
    fn define_configuration(
        _context: &ConfigurationContext<'_>,
        keymint_config: &KeymintConfig,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let KeymintConfig { os_version, security_patch, vendor_security_patch } = keymint_config;

        // KeyMint accepts these values only once per boot, so a partial config
        // would lock in a mix of real values and stale CML defaults.
        let fields = [os_version, security_patch, vendor_security_patch];
        ensure!(
            fields.iter().all(|f| f.is_some()) || fields.iter().all(|f| f.is_none()),
            "'os_version', 'security_patch', and 'vendor_security_patch' must all be set or all \
             omitted"
        );

        if let Some(os_version) = os_version.as_deref() {
            validate_os_version(os_version).context("Invalid 'os_version'")?;
        }
        if let Some(security_patch) = security_patch.as_deref() {
            validate_patch_level(security_patch).context("Invalid 'security_patch'")?;
        }
        if let Some(vendor_security_patch) = vendor_security_patch.as_deref() {
            validate_patch_level(vendor_security_patch)
                .context("Invalid 'vendor_security_patch'")?;
        }

        // When the fields are omitted, set the capabilities to `void` so that
        // KeyMint components fall back to their CML defaults.
        // TODO(https://fxbug.dev/588391174): Require these on `user` builds once
        // products without Android have a versioning scheme.
        for (capability, value) in [
            (KEYMINT_OS_VERSION_CONFIG, os_version.as_deref()),
            (KEYMINT_SECURITY_PATCH_CONFIG, security_patch.as_deref()),
            (KEYMINT_VENDOR_SECURITY_PATCH_CONFIG, vendor_security_patch.as_deref()),
        ] {
            let config = match value {
                Some(v) => Config::new(
                    ConfigValueType::String { max_size: KEYMINT_BUILD_INFO_MAX_SIZE },
                    v.into(),
                ),
                None => Config::new_void(),
            };
            builder.set_config_capability(capability, config)?;
        }

        Ok(())
    }
}

/// Returns whether `s` is `min..=max` ASCII digits.
fn is_digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// Validates an OS version string.
///
/// KeyMint requires `major[.minor[.subminor]]`, with one or two digits per
/// component. Version 0 is rejected because KeyMint lets keys "upgrade" to
/// version 0 from any version, which bypasses OS version rollback protection.
fn validate_os_version(os_version: &str) -> anyhow::Result<()> {
    let parts: Vec<&str> = os_version.split('.').collect();
    ensure!(
        parts.len() <= 3 && parts.iter().all(|p| is_digits(p, 1, 2)),
        "expected 'major[.minor[.subminor]]' with 1-2 digits each, got '{os_version}'"
    );
    ensure!(
        parts.iter().any(|p| p.parse::<u32>() != Ok(0)),
        "OS version must not be 0, got '{os_version}'"
    );
    Ok(())
}

/// Validates a security patch level string.
///
/// KeyMint requires `YYYY-MM-DD`, with month in `1..=12` and day in `1..=31`.
/// Year 0 is also rejected.
fn validate_patch_level(patch: &str) -> anyhow::Result<()> {
    let parts: Vec<&str> = patch.split('-').collect();
    ensure!(
        parts.len() == 3
            && is_digits(parts[0], 4, 4)
            && is_digits(parts[1], 2, 2)
            && is_digits(parts[2], 2, 2),
        "expected 'YYYY-MM-DD', got '{patch}'"
    );
    let year: u32 = parts[0].parse().with_context(|| format!("invalid year in '{patch}'"))?;
    ensure!(year > 0, "year must not be 0000 in '{patch}'");
    let month: u32 = parts[1].parse().with_context(|| format!("invalid month in '{patch}'"))?;
    ensure!((1..=12).contains(&month), "month must be in 01..=12 in '{patch}'");
    let day: u32 = parts[2].parse().with_context(|| format!("invalid day in '{patch}'"))?;
    ensure!((1..=31).contains(&day), "day must be in 01..=31 in '{patch}'");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::CompletedConfiguration;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::BoardConfig;

    /// Runs the keymint subsystem on `keymint_config`.
    fn define(keymint_config: KeymintConfig) -> anyhow::Result<CompletedConfiguration> {
        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder = ConfigurationBuilderImpl::default();
        KeymintSubsystem::define_configuration(&context, &keymint_config, &mut builder)?;
        Ok(builder.build())
    }

    /// Returns the expected config capability for a `fuchsia.keymint.*` string value.
    fn string_config(value: &str) -> Config {
        Config::new(ConfigValueType::String { max_size: KEYMINT_BUILD_INFO_MAX_SIZE }, value.into())
    }

    /// Returns a complete, valid `KeymintConfig`.
    fn valid_config() -> KeymintConfig {
        KeymintConfig {
            os_version: Some("16.1".into()),
            security_patch: Some("2026-04-01".into()),
            vendor_security_patch: Some("2026-04-05".into()),
        }
    }

    #[test]
    fn test_keymint_capabilities() {
        let config = define(valid_config()).unwrap();

        let caps = &config.configuration_capabilities;
        assert_eq!(caps[KEYMINT_OS_VERSION_CONFIG], string_config("16.1"));
        assert_eq!(caps[KEYMINT_SECURITY_PATCH_CONFIG], string_config("2026-04-01"));
        assert_eq!(caps[KEYMINT_VENDOR_SECURITY_PATCH_CONFIG], string_config("2026-04-05"));
    }

    #[test]
    fn test_keymint_defaults_to_void() {
        let config = define(KeymintConfig::default()).unwrap();

        let caps = &config.configuration_capabilities;
        assert_eq!(caps[KEYMINT_OS_VERSION_CONFIG], Config::new_void());
        assert_eq!(caps[KEYMINT_SECURITY_PATCH_CONFIG], Config::new_void());
        assert_eq!(caps[KEYMINT_VENDOR_SECURITY_PATCH_CONFIG], Config::new_void());
    }

    #[test]
    fn test_keymint_rejects_partial_config() {
        assert!(define(KeymintConfig { os_version: None, ..valid_config() }).is_err());
        assert!(define(KeymintConfig { security_patch: None, ..valid_config() }).is_err());
        assert!(define(KeymintConfig { vendor_security_patch: None, ..valid_config() }).is_err());
    }

    #[test]
    fn test_keymint_accepts_valid_os_version() {
        for os_version in ["1", "17", "17.1", "17.01", "17.1.2", "0.1", "99.99.99"] {
            let config = KeymintConfig { os_version: Some(os_version.into()), ..valid_config() };
            assert!(define(config).is_ok(), "{os_version}");
        }
    }

    #[test]
    fn test_keymint_rejects_invalid_os_version() {
        for os_version in [
            "", "abc", "123", "+1", "16.", "16.100", "16.1.2.3", "999999.0", "0", "00", "0.0",
            "0.0.0",
        ] {
            let config = KeymintConfig { os_version: Some(os_version.into()), ..valid_config() };
            assert!(define(config).is_err(), "{os_version}");
        }
    }

    #[test]
    fn test_keymint_accepts_valid_patch_levels() {
        for patch in ["2026-01-01", "2026-12-31", "1999-06-15"] {
            let config = KeymintConfig { security_patch: Some(patch.into()), ..valid_config() };
            assert!(define(config).is_ok(), "security_patch {patch}");

            let config =
                KeymintConfig { vendor_security_patch: Some(patch.into()), ..valid_config() };
            assert!(define(config).is_ok(), "vendor_security_patch {patch}");
        }
    }

    #[test]
    fn test_keymint_rejects_invalid_patch_levels() {
        for patch in [
            "",
            "2026-04",
            "2026-13-01",
            "2026-00-01",
            "2026-04-32",
            "2026-4-1",
            "+026-04-01",
            "0000-01-01",
        ] {
            let config = KeymintConfig { security_patch: Some(patch.into()), ..valid_config() };
            assert!(define(config).is_err(), "security_patch {patch}");

            let config =
                KeymintConfig { vendor_security_patch: Some(patch.into()), ..valid_config() };
            assert!(define(config).is_err(), "vendor_security_patch {patch}");
        }
    }
}
