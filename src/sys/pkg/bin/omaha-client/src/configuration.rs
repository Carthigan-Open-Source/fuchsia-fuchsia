// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::app_set::{AppIdSource, AppMetadata, EagerPackage, FuchsiaAppSet};
use anyhow::{Error, anyhow};
use base64::Engine as _;
use channel_config::{ChannelConfig, ChannelConfigs};
use eager_package_config::omaha_client::{EagerPackageConfig, EagerPackageConfigs};
use fidl_fuchsia_pkg::{self as fpkg, CupMarker, CupProxy, GetInfoError};
use log::{error, info, warn};
use omaha_client::common::App;
use omaha_client::configuration::{Config, Updater};
use omaha_client::cup_ecdsa::{PublicKey, PublicKeyAndId, PublicKeys};
use omaha_client::protocol::Cohort;
use omaha_client::protocol::request::OS;
use omaha_client::version::Version;
use p256::pkcs8::DecodePublicKey as _;
use std::collections::HashMap;
use std::{fs, io};

// TODO: This is not 0.0.0.0 because that would cause state machine to not start. We should find a
// better way to achieve that when build version is invalid.
const MINIMUM_VALID_VERSION: [u32; 4] = [0, 0, 0, 1];

/// This struct is the overall "configuration" of the omaha client.  Minus the PolicyConfig.  That
/// should probably be included in here as well, eventually.
pub struct ClientConfiguration {
    pub platform_config: omaha_client::configuration::Config,
    pub app_set: FuchsiaAppSet,
    pub channel_data: ChannelData,
}

/// This wraps up all the channel-related configuration (name, appid, config, and any other params
/// that they might have).  Mostly as a grouping for returning from fns in a cleaner way than a
/// tuple provides.
pub struct ChannelData {
    pub source: ChannelSource,
    pub name: Option<String>,
    pub config: Option<ChannelConfig>,
}

/// The source of the channel configuration.
#[derive(Debug, Eq, PartialEq)]
pub enum ChannelSource {
    MinFS,
    Default,
    VbMeta,
}

fn get_appid(
    vbmeta_appid: Option<String>,
    channel_config: &Option<ChannelConfig>,
) -> (String, AppIdSource) {
    if let Some(appid) = vbmeta_appid {
        return (appid, AppIdSource::VbMetadata);
    }

    // If no appid in vbmeta, look up the appid of the channel from the channel config.
    if let Some(config) = channel_config
        && let Some(appid) = &config.appid
    {
        return (appid.clone(), AppIdSource::ChannelConfig);
    }

    (String::new(), AppIdSource::DefaultEmpty)
}

impl ClientConfiguration {
    /// Given an (optional) set of ChannelConfigs, load all the other configs that are needed, and
    /// construct an overall configuration struct that can then be used.
    /// TODO: Move the reading of channel_configs.json into this.
    pub async fn initialize(
        channel_configs: Option<&ChannelConfigs>,
        config: &omaha_client_structured_config::Config,
    ) -> Result<Self, Error> {
        let version = get_version()?;
        let vbmeta_data = VbMetaData::from_config(config);
        let eager_package_configs = match EagerPackageConfigs::from_namespace() {
            Ok(eager_package_configs) => Some(eager_package_configs),
            Err(e) => {
                match e.downcast_ref::<std::io::Error>() {
                    Some(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {}
                    _ => error!(
                        "Failed to load eager package config from namespace: {:#}",
                        anyhow!(e)
                    ),
                }
                None
            }
        };
        let public_keys = get_public_keys(config, eager_package_configs.as_ref())?;
        Ok(Self::initialize_from(
            &version,
            channel_configs,
            vbmeta_data,
            eager_package_configs,
            public_keys,
        )
        .await)
    }

    async fn initialize_from(
        version: &str,
        channel_configs: Option<&ChannelConfigs>,
        VbMetaData { appid: vbmeta_appid, channel_name, realm_id, product_id, service_url }: VbMetaData,
        eager_package_configs: Option<EagerPackageConfigs>,
        public_keys: Option<PublicKeys>,
    ) -> Self {
        let (channel_name, channel_source) = if channel_name.is_some() {
            (channel_name, ChannelSource::VbMeta)
        } else {
            // The channel wasn't found in VBMeta, so instead look for a default channel in the
            // channel configuration.
            if let Some(ChannelConfigs { default_channel: Some(name), .. }) = channel_configs {
                (Some(name.clone()), ChannelSource::Default)
            } else {
                // Channel will be loaded from `Storage` by state machine.
                (None, ChannelSource::MinFS)
            }
        };

        // Locate the channel config for the channel, if it exists.
        let channel_config = if let (Some(name), Some(configs)) = (&channel_name, channel_configs) {
            configs.get_channel(name)
        } else {
            None
        };

        let (appid, appid_source) = get_appid(vbmeta_appid, &channel_config);

        // Construct the Fuchsia system app.
        let mut extra_fields: Vec<(String, String)> =
            vec![("channel".to_string(), channel_name.clone().unwrap_or_default())];
        if let Some(product_id) = product_id {
            extra_fields.push(("product_id".to_string(), product_id));
        }
        if let Some(realm_id) = realm_id {
            extra_fields.push(("realm_id".to_string(), realm_id));
        }
        let app = App::builder()
            .id(appid.clone())
            .version(Self::parse_version(version))
            .cohort(Cohort {
                hint: channel_name.clone(),
                name: channel_name.clone(),
                ..Cohort::default()
            })
            .extra_fields(HashMap::from_iter(extra_fields))
            .build();
        let mut app_set = FuchsiaAppSet::new(app, AppMetadata { appid_source });

        let platform_config =
            get_config(version, eager_package_configs.as_ref(), public_keys, service_url);

        if let Some(eager_package_configs) = eager_package_configs {
            let proxy = fuchsia_component::client::connect_to_protocol::<CupMarker>()
                .map_err(|e: Error| error!("Failed to connect to Cup protocol {:#}", e))
                .ok();
            Self::add_eager_packages(&mut app_set, eager_package_configs, proxy).await
        }

        ClientConfiguration {
            platform_config,
            app_set,
            channel_data: ChannelData {
                source: channel_source,
                name: channel_name,
                config: channel_config,
            },
        }
    }

    /// Add all eager packages in eager package config to app set.
    /// Also adds Omaha config to platform_config.
    async fn add_eager_packages(
        app_set: &mut FuchsiaAppSet,
        eager_package_configs: EagerPackageConfigs,
        cup: Option<CupProxy>,
    ) {
        for package in eager_package_configs.packages {
            let (version, channel_config) =
                Self::get_eager_package_version_and_channel(&package, &cup).await;

            let appid = match channel_config.as_ref().and_then(|c| c.appid.as_ref()) {
                Some(appid) => appid,
                None => {
                    error!("no appid for package '{}'", package.url);
                    ""
                }
            };

            let app_builder = App::builder().id(appid).version(version);
            let app = if let Some(channel_config) = channel_config {
                app_builder
                    .cohort(Cohort {
                        hint: Some(channel_config.name.clone()),
                        name: Some(channel_config.name.clone()),
                        ..Cohort::default()
                    })
                    .extra_fields([("channel".to_string(), channel_config.name)])
                    .build()
            } else {
                app_builder.build()
            };

            app_set.add_eager_package(EagerPackage::new(app, Some(package.channel_config)));
        }
    }

    async fn get_eager_package_version_and_channel(
        package: &EagerPackageConfig,
        cup: &Option<CupProxy>,
    ) -> (Version, Option<ChannelConfig>) {
        let default_version = Version::from(MINIMUM_VALID_VERSION);
        if let Some(cup) = cup {
            match cup.get_info(&fpkg::PackageUrl { url: package.url.to_string() }).await {
                Ok(Ok((cup_version, cup_channel))) => {
                    let channel_config =
                        package.channel_config.get_channel(&cup_channel).or_else(|| {
                            error!(
                                "'{}' channel from CUP for package '{}' is not a known channel",
                                cup_channel, package.url
                            );
                            package.channel_config.get_default_channel()
                        });
                    let version = cup_version.parse().unwrap_or_else(|e| {
                        error!(
                            "Unable to parse '{}' as Omaha version format: {:?}",
                            cup_version, e
                        );
                        default_version
                    });
                    return (version, channel_config);
                }
                Ok(Err(GetInfoError::NotAvailable)) => {
                    info!("Eager package '{}' not currently available on the device", package.url);
                }
                Ok(Err(e)) => {
                    error!(
                        "Failed to get info about eager package '{}' from CUP: {:?}",
                        package.url, e
                    );
                }
                Err(e) => error!("Failed to send request to fuchsia.pkg.Cup: {:#}", anyhow!(e)),
            }
        }

        (default_version, package.channel_config.get_default_channel())
    }

    /// Helper to wrap the parsing of a version string, logging any parse errors and making sure
    /// that there's still some valid value as a result.
    fn parse_version(version: &str) -> Version {
        match version.parse::<Version>() {
            Ok(parsed_version) => parsed_version,
            Err(e) => {
                error!("Unable to parse '{}' as Omaha version format: {:?}", version, e);
                Version::from([0])
            }
        }
    }
}

fn parse_public_keys_from_config(
    config: &omaha_client_structured_config::Config,
) -> Result<Option<PublicKeys>, Error> {
    if config.cup_public_key.is_empty() {
        return Ok(None);
    }
    let key =
        config.cup_public_key.parse().map_err(|e| anyhow!("parsing cup_public_key PEM: {e}"))?;
    Ok(Some(PublicKeys {
        latest: PublicKeyAndId { id: config.cup_public_key_id, key },
        historical: vec![],
    }))
}

fn parse_base64_public_key(b64: &str) -> Result<PublicKey, Error> {
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| anyhow!("decoding omaha_cup_public_key base64: {e}"))?;
    PublicKey::from_public_key_der(&der).map_err(|e| anyhow!("parsing omaha_cup_public_key: {e}"))
}

fn parse_vbmeta_public_keys(id: &str, key_b64: &str) -> Option<PublicKeys> {
    let id = match id.parse() {
        Ok(id) => id,
        Err(e) => {
            error!(
                "Ignoring VBMeta CUP public key override: invalid omaha_cup_public_key_id {id:?}: {e}"
            );
            return None;
        }
    };
    let key = match parse_base64_public_key(key_b64) {
        Ok(key) => key,
        Err(e) => {
            error!("Ignoring VBMeta CUP public key override: {e:#}");
            return None;
        }
    };
    Some(PublicKeys { latest: PublicKeyAndId { id, key }, historical: vec![] })
}

/// Selects the Omaha CUP public keys from the available sources, in priority order:
/// 1. VBMeta boot-arg override (when allowed on non-user builds), so E2E OTA tests can use a
///    mock Omaha server key even when production keys are baked into the image.
/// 2. `eager_package_config.json`, preserving existing behavior for products with eager packages
///    (which share those keys with `pkg-resolver`).
/// 3. Standalone `cup_public_key` structured config, for products without eager packages.
fn get_public_keys(
    config: &omaha_client_structured_config::Config,
    eager_package_configs: Option<&EagerPackageConfigs>,
) -> Result<Option<PublicKeys>, Error> {
    let vbmeta_keys = if config.vbmeta_cup_public_key.is_empty()
        && config.vbmeta_cup_public_key_id.is_empty()
    {
        None
    } else if !config.allow_vbmeta_cup_public_key_override {
        warn!("Ignoring VBMeta CUP public key override because overrides are disabled");
        None
    } else {
        parse_vbmeta_public_keys(&config.vbmeta_cup_public_key_id, &config.vbmeta_cup_public_key)
    };
    let eager_keys = eager_package_configs.map(|epc| &epc.server.public_keys);

    match (vbmeta_keys, eager_keys) {
        (Some(vbmeta), _) => {
            info!("Using VBMeta CUP public key override (key_id={})", vbmeta.latest.id);
            Ok(Some(vbmeta))
        }
        (None, Some(eager)) => {
            if !config.cup_public_key.is_empty() {
                warn!(
                    "Both eager_package_config.json and standalone cup_public_key are configured; \
                     using public keys from eager_package_config.json"
                );
            }
            Ok(Some(eager.clone()))
        }
        (None, None) => parse_public_keys_from_config(config),
    }
}

pub fn get_config(
    version: &str,
    eager_package_configs: Option<&EagerPackageConfigs>,
    omaha_public_keys: Option<PublicKeys>,
    vbmeta_service_url: Option<String>,
) -> Config {
    // If eager_package_configs defines a service_url and vbmeta does too,
    // vbmeta should override the value in eager_package_configs.
    let service_url: Option<String> = vbmeta_service_url
        .or_else(|| eager_package_configs.map(|epc| epc.server.service_url.clone()));

    let service_url = service_url
        .unwrap_or_else(|| "https://clients2.google.com/service/update2/fuchsia/json".to_string());
    Config {
        updater: Updater { name: "Fuchsia".to_string(), version: Version::from([0, 0, 1, 0]) },

        os: OS {
            platform: "Fuchsia".to_string(),
            version: version.to_string(),
            service_pack: "".to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },

        service_url,
        omaha_public_keys,
    }
}

pub fn get_version() -> Result<String, io::Error> {
    fs::read_to_string("/config/build-info/version").map(|s| s.trim_end().to_string())
}

#[derive(Debug, Default, Eq, PartialEq)]
struct VbMetaData {
    appid: Option<String>,
    channel_name: Option<String>,
    realm_id: Option<String>,
    product_id: Option<String>,
    service_url: Option<String>,
}

impl VbMetaData {
    fn from_config(config: &omaha_client_structured_config::Config) -> Self {
        let none_if_empty = |s: &String| if s.is_empty() { None } else { Some(s.clone()) };
        Self {
            appid: none_if_empty(&config.app_id),
            channel_name: none_if_empty(&config.ota_channel),
            realm_id: none_if_empty(&config.ota_realm),
            product_id: none_if_empty(&config.product_id),
            service_url: none_if_empty(&config.omaha_url),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eager_package_config::omaha_client::OmahaServer;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_pkg::CupRequest;
    use fuchsia_url::fuchsia_pkg::UnpinnedAbsolutePackageUrl;
    use futures::prelude::*;
    use omaha_client::app_set::AppSet;
    use omaha_client::cup_ecdsa::test_support::{
        RAW_PUBLIC_KEY_FOR_TEST, make_default_public_key_for_test,
        make_default_public_keys_for_test,
    };

    #[fuchsia::test]
    async fn test_get_config() {
        let client_config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            None,
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        let config = client_config.platform_config;
        assert_eq!(config.updater.name, "Fuchsia");
        let os = config.os;
        assert_eq!(os.platform, "Fuchsia");
        assert_eq!(os.version, "1.2.3.4");
        assert_eq!(os.arch, std::env::consts::ARCH);
        assert_eq!(config.service_url, "https://clients2.google.com/service/update2/fuchsia/json");
    }

    #[fuchsia::test]
    async fn test_get_config_service_url() {
        // If EagerPackageConfigs is present, use that service_url
        // whether or not vbmeta provides one.
        assert_eq!(
            get_config(
                "1.2.3.4",
                Some(&EagerPackageConfigs {
                    server: OmahaServer {
                        service_url: "foo".to_string(),
                        public_keys: make_default_public_keys_for_test(),
                    },
                    packages: vec![],
                }),
                None,
                /*vbmeta_service_url=*/ None,
            )
            .service_url,
            "foo"
        );
        assert_eq!(
            get_config(
                "1.2.3.4",
                Some(&EagerPackageConfigs {
                    server: OmahaServer {
                        service_url: "foo".to_string(),
                        public_keys: make_default_public_keys_for_test(),
                    },
                    packages: vec![],
                }),
                None,
                /*vbmeta_service_url=*/ Some("bar".to_string()),
            )
            .service_url,
            "bar"
        );
        // If EagerPackageConfigs is not present, use the service_url from
        // vbmeta if it is available.
        assert_eq!(
            get_config("1.2.3.4", None, None, /*vbmeta_service_url=*/ Some("bar".to_string()))
                .service_url,
            "bar"
        );
        // If neither source is present, fall back to a hard-coded string used
        // in integration/e2e testing.
        assert_eq!(
            get_config("1.2.3.4", None, None, None).service_url,
            "https://clients2.google.com/service/update2/fuchsia/json"
        );
    }

    fn make_empty_structured_config() -> omaha_client_structured_config::Config {
        omaha_client_structured_config::Config {
            app_id: "".to_string(),
            allow_vbmeta_cup_public_key_override: false,
            cup_public_key: "".to_string(),
            cup_public_key_id: 0,
            ota_channel: "".to_string(),
            ota_realm: "".to_string(),
            product_id: "".to_string(),
            omaha_url: "".to_string(),
            periodic_interval_minutes: 0,
            startup_delay_seconds: 0,
            allow_reboot_when_idle: false,
            retry_delay_seconds: 0,
            fuzz_percentage_range: 0,
            vbmeta_cup_public_key: "".to_string(),
            vbmeta_cup_public_key_id: "".to_string(),
        }
    }

    fn raw_public_key_base64() -> String {
        RAW_PUBLIC_KEY_FOR_TEST.lines().filter(|line| !line.starts_with("-----")).collect()
    }

    #[test]
    fn test_get_public_keys() {
        let b64_key = raw_public_key_base64();
        let standalone_keys = PublicKeys {
            latest: PublicKeyAndId { id: 16, key: make_default_public_key_for_test() },
            historical: vec![],
        };
        let vbmeta_keys = PublicKeys {
            latest: PublicKeyAndId { id: 99, key: make_default_public_key_for_test() },
            historical: vec![],
        };
        let eager_keys = make_default_public_keys_for_test();
        let eager_configs = EagerPackageConfigs {
            server: OmahaServer {
                service_url: "https://example.com".to_string(),
                public_keys: eager_keys.clone(),
            },
            packages: vec![],
        };

        let make_standalone_config = |id: u64, pem: &str| {
            let mut config = make_empty_structured_config();
            config.cup_public_key_id = id;
            config.cup_public_key = pem.to_string();
            config
        };
        let make_vbmeta_config = |allow: bool, id: &str, key: &str| {
            let mut config = make_empty_structured_config();
            config.allow_vbmeta_cup_public_key_override = allow;
            config.vbmeta_cup_public_key_id = id.to_string();
            config.vbmeta_cup_public_key = key.to_string();
            config
        };

        // Neither source present -> None.
        assert_eq!(get_public_keys(&make_empty_structured_config(), None).unwrap(), None);

        // Standalone public keys without eager_package_config -> standalone keys.
        assert_eq!(
            get_public_keys(&make_standalone_config(16, RAW_PUBLIC_KEY_FOR_TEST), None).unwrap(),
            Some(standalone_keys.clone())
        );

        // Invalid standalone PEM -> error.
        assert!(get_public_keys(&make_standalone_config(16, "not-a-pem-key"), None).is_err());

        // Eager package config without standalone public keys -> eager keys.
        assert_eq!(
            get_public_keys(&make_empty_structured_config(), Some(&eager_configs)).unwrap(),
            Some(eager_keys.clone())
        );

        // Eager + standalone -> eager package config public keys take precedence.
        assert_eq!(
            get_public_keys(
                &make_standalone_config(16, RAW_PUBLIC_KEY_FOR_TEST),
                Some(&eager_configs),
            )
            .unwrap(),
            Some(eager_keys.clone())
        );

        // VBMeta disabled (user build): ignored even if set or malformed.
        assert_eq!(
            get_public_keys(&make_vbmeta_config(false, "99", &b64_key), Some(&eager_configs))
                .unwrap(),
            Some(eager_keys)
        );
        assert_eq!(
            get_public_keys(&make_vbmeta_config(false, "not-a-number", "bad"), None).unwrap(),
            None
        );

        // VBMeta enabled and unset -> None.
        assert_eq!(get_public_keys(&make_vbmeta_config(true, "", ""), None).unwrap(), None);

        // VBMeta enabled and valid -> overrides both eager and standalone keys.
        let mut all_sources = make_standalone_config(16, RAW_PUBLIC_KEY_FOR_TEST);
        all_sources.allow_vbmeta_cup_public_key_override = true;
        all_sources.vbmeta_cup_public_key_id = "99".to_string();
        all_sources.vbmeta_cup_public_key = b64_key.clone();
        assert_eq!(get_public_keys(&all_sources, Some(&eager_configs)).unwrap(), Some(vbmeta_keys));

        // VBMeta enabled with partial or invalid input -> ignored (falls back instead of crashing).
        for (id, key) in [
            ("99", ""),
            ("", b64_key.as_str()),
            ("not-a-u64", b64_key.as_str()),
            ("99", "not-base64"),
            ("99", RAW_PUBLIC_KEY_FOR_TEST),
        ] {
            let mut config = make_standalone_config(16, RAW_PUBLIC_KEY_FOR_TEST);
            config.allow_vbmeta_cup_public_key_override = true;
            config.vbmeta_cup_public_key_id = id.to_string();
            config.vbmeta_cup_public_key = key.to_string();
            assert_eq!(
                get_public_keys(&config, None).unwrap(),
                Some(standalone_keys.clone()),
                "expected fallback for vbmeta id={id:?}, key={key:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_get_app_set_config_read_init() {
        let config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            None,
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        assert_eq!(config.channel_data.source, ChannelSource::MinFS);
        assert_eq!(
            config.app_set.get_system_app_metadata().appid_source,
            AppIdSource::DefaultEmpty
        );
        let apps = config.app_set.get_apps();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "");
        assert_eq!(apps[0].version, Version::from([1, 2, 3, 4]));
        assert_eq!(apps[0].cohort.name, None);
        assert_eq!(apps[0].cohort.hint, None);
        assert_eq!(apps[0].extra_fields.get("product_id"), None);
        assert_eq!(apps[0].extra_fields.get("realm_id"), None);
    }

    #[test]
    fn test_vbmetadata_from_config_empty_strings() {
        let config = make_empty_structured_config();
        let metadata = VbMetaData::from_config(&config);
        assert_eq!(metadata.appid, None);
        assert_eq!(metadata.channel_name, None);
        assert_eq!(metadata.realm_id, None);
        assert_eq!(metadata.product_id, None);
        assert_eq!(metadata.service_url, None);
    }

    #[fuchsia::test]
    async fn test_get_app_set_default_channel() {
        let config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            Some(&ChannelConfigs {
                default_channel: Some("default-channel".to_string()),
                known_channels: vec![],
            }),
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        assert_eq!(config.channel_data.source, ChannelSource::Default);
        assert_eq!(
            config.app_set.get_system_app_metadata().appid_source,
            AppIdSource::DefaultEmpty
        );
        let apps = config.app_set.get_apps();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "");
        assert_eq!(apps[0].version, Version::from([1, 2, 3, 4]));
        assert_eq!(apps[0].cohort.name, Some("default-channel".to_string()));
        assert_eq!(apps[0].cohort.hint, Some("default-channel".to_string()));
    }

    #[fuchsia::test]
    async fn test_channel_data_configured() {
        let channel_config = ChannelConfig::with_appid_for_test("some-channel", "some-appid");
        let channel_configs = ChannelConfigs {
            default_channel: Some(channel_config.name.clone()),
            known_channels: vec![channel_config.clone()],
        };
        let config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            Some(&channel_configs),
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        let channel_data = config.channel_data;

        assert_eq!(channel_data.source, ChannelSource::Default);
        assert_eq!(channel_data.name, Some("some-channel".to_string()));
        assert_eq!(channel_data.config, Some(channel_config));
    }

    #[fuchsia::test]
    async fn test_get_app_set_appid_from_channel_configs() {
        let config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            Some(&ChannelConfigs {
                default_channel: Some("some-channel".to_string()),
                known_channels: vec![
                    ChannelConfig::new_for_test("no-appid-channel"),
                    ChannelConfig::with_appid_for_test("wrong-channel", "wrong-appid"),
                    ChannelConfig::with_appid_for_test("some-channel", "some-appid"),
                    ChannelConfig::with_appid_for_test("some-other-channel", "some-other-appid"),
                ],
            }),
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        assert_eq!(config.channel_data.source, ChannelSource::Default);
        let apps = config.app_set.get_apps();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "some-appid");
        assert_eq!(apps[0].version, Version::from([1, 2, 3, 4]));
        assert_eq!(apps[0].cohort.name, Some("some-channel".to_string()));
        assert_eq!(apps[0].cohort.hint, Some("some-channel".to_string()));
    }

    #[fuchsia::test]
    async fn test_get_app_set_invalid_version() {
        let config = ClientConfiguration::initialize_from(
            "invalid version",
            None,
            VbMetaData::default(),
            None,
            None,
        )
        .await;
        let apps = config.app_set.get_apps();
        assert_eq!(apps[0].version, Version::from([0]));
    }

    #[fuchsia::test]
    async fn test_get_init_from_vbmeta() {
        let config = ClientConfiguration::initialize_from(
            "1.2.3.4",
            Some(&ChannelConfigs {
                default_channel: Some("wrong-channel".to_string()),
                known_channels: vec![ChannelConfig::with_appid_for_test(
                    "wrong-channel",
                    "wrong-appid",
                )],
            }),
            VbMetaData {
                appid: Some("vbmeta-appid".to_string()),
                channel_name: Some("vbmeta-channel".to_string()),
                realm_id: Some("vbmeta-realm".to_string()),
                product_id: Some("vbmeta-product".to_string()),
                service_url: Some("vbmeta-url".to_string()),
            },
            None,
            None,
        )
        .await;
        assert_eq!(config.channel_data.source, ChannelSource::VbMeta);
        assert_eq!(config.channel_data.name, Some("vbmeta-channel".to_string()));
        assert_eq!(config.channel_data.config, None);
        let apps = config.app_set.get_apps();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "vbmeta-appid");
        assert_eq!(apps[0].version, Version::from([1, 2, 3, 4]));
        assert_eq!(apps[0].cohort.name, Some("vbmeta-channel".to_string()));
        assert_eq!(apps[0].cohort.hint, Some("vbmeta-channel".to_string()));
        assert_eq!(
            apps[0].extra_fields,
            HashMap::from([
                ("channel".to_string(), "vbmeta-channel".to_string()),
                ("product_id".to_string(), "vbmeta-product".to_string()),
                ("realm_id".to_string(), "vbmeta-realm".to_string())
            ])
        );
    }

    #[fuchsia::test]
    async fn test_get_data_from_vbmeta() {
        let config = omaha_client_structured_config::Config {
            allow_reboot_when_idle: true,
            allow_vbmeta_cup_public_key_override: false,
            cup_public_key: "".to_string(),
            cup_public_key_id: 0,
            fuzz_percentage_range: 201,
            periodic_interval_minutes: 1,
            retry_delay_seconds: 1,
            startup_delay_seconds: 1,
            app_id: "test-appid".to_owned(),
            ota_channel: "test-channel".to_owned(),
            ota_realm: "test-realm".to_owned(),
            product_id: "test-product".to_owned(),
            omaha_url: "test-url".to_owned(),
            vbmeta_cup_public_key: "".to_string(),
            vbmeta_cup_public_key_id: "".to_string(),
        };
        assert_eq!(
            VbMetaData::from_config(&config),
            VbMetaData {
                appid: Some("test-appid".to_string()),
                channel_name: Some("test-channel".to_string()),
                realm_id: Some("test-realm".to_string()),
                product_id: Some("test-product".to_string()),
                service_url: Some("test-url".to_string()),
            }
        );
    }

    #[fuchsia::test]
    async fn test_add_eager_packages() {
        let platform_config = get_config("1.0.0.0", None, None, None);
        let system_app = App::builder().id("system_app_id").version([1]).build();
        let app_metadata = AppMetadata { appid_source: AppIdSource::VbMetadata };
        let mut app_set = FuchsiaAppSet::new(system_app.clone(), app_metadata);

        let public_keys = PublicKeys {
            latest: PublicKeyAndId {
                id: 123.try_into().unwrap(),
                key: make_default_public_key_for_test(),
            },
            historical: vec![],
        };

        assert!(platform_config.omaha_public_keys.is_none());
        let config = EagerPackageConfigs {
            server: OmahaServer {
                service_url: "https://example.com".into(),
                public_keys: public_keys.clone(),
            },
            packages: vec![
                EagerPackageConfig {
                    url: UnpinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.com/package")
                        .unwrap(),
                    flavor: Some("debug".into()),
                    channel_config: ChannelConfigs {
                        default_channel: Some("stable".into()),
                        known_channels: vec![
                            ChannelConfig {
                                name: "stable".into(),
                                repo: "stable".into(),
                                appid: Some("1a2b3c4d".into()),
                                check_interval_secs: None,
                            },
                            ChannelConfig {
                                name: "beta".into(),
                                repo: "beta".into(),
                                appid: Some("1a2b3c4d".into()),
                                check_interval_secs: None,
                            },
                            ChannelConfig {
                                name: "alpha".into(),
                                repo: "alpha".into(),
                                appid: Some("1a2b3c4d".into()),
                                check_interval_secs: None,
                            },
                            ChannelConfig {
                                name: "test".into(),
                                repo: "test".into(),
                                appid: Some("2b3c4d5e".into()),
                                check_interval_secs: None,
                            },
                        ],
                    },
                },
                EagerPackageConfig {
                    url: UnpinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.com/package2")
                        .unwrap(),
                    flavor: None,
                    channel_config: ChannelConfigs {
                        default_channel: None,
                        known_channels: vec![ChannelConfig {
                            name: "stable".into(),
                            repo: "stable".into(),
                            appid: Some("3c4d5e6f".into()),
                            check_interval_secs: None,
                        }],
                    },
                },
            ],
        };
        // without CUP
        ClientConfiguration::add_eager_packages(&mut app_set, config.clone(), None).await;

        // add_eager_packages does not set public keys; get_config does.
        assert!(platform_config.omaha_public_keys.is_none());

        let package_app = App::builder()
            .id("1a2b3c4d")
            .version(MINIMUM_VALID_VERSION)
            .cohort(Cohort {
                hint: Some("stable".into()),
                name: Some("stable".into()),
                ..Cohort::default()
            })
            .extra_fields([("channel".to_string(), "stable".to_string())])
            .build();
        let package2_app = App::builder().id("").version(MINIMUM_VALID_VERSION).build();
        assert_eq!(app_set.get_apps(), vec![system_app.clone(), package_app, package2_app]);

        // now with CUP
        let app_metadata = AppMetadata { appid_source: AppIdSource::VbMetadata };
        let mut app_set = FuchsiaAppSet::new(system_app.clone(), app_metadata);
        let (proxy, mut stream) = create_proxy_and_stream::<CupMarker>();
        let stream_fut = async move {
            while let Some(request) = stream.next().await {
                match request {
                    Ok(CupRequest::GetInfo { url, responder }) => {
                        let response = match url.url.as_str() {
                            "fuchsia-pkg://example.com/package" => ("1.2.3", "beta"),
                            "fuchsia-pkg://example.com/package2" => ("4.5.6", "stable"),
                            url => panic!("unexpected url {url}"),
                        };
                        responder.send(Ok(response)).unwrap();
                    }
                    request => panic!("Unexpected request: {request:?}"),
                }
            }
        };
        let fut = ClientConfiguration::add_eager_packages(&mut app_set, config, Some(proxy));
        future::join(fut, stream_fut).await;
        let package_app = App::builder()
            .id("1a2b3c4d")
            .version([1, 2, 3, 0])
            .cohort(Cohort {
                hint: Some("beta".into()),
                name: Some("beta".into()),
                ..Cohort::default()
            })
            .extra_fields([("channel".to_string(), "beta".to_string())])
            .build();
        let package2_app = App::builder()
            .id("3c4d5e6f")
            .version([4, 5, 6, 0])
            .cohort(Cohort {
                hint: Some("stable".into()),
                name: Some("stable".into()),
                ..Cohort::default()
            })
            .extra_fields([("channel".to_string(), "stable".to_string())])
            .build();
        assert_eq!(app_set.get_apps(), vec![system_app, package_app, package2_app]);
    }

    #[fuchsia::test]
    async fn test_get_eager_package_version_and_channel_fallback() {
        let (proxy, mut stream) = create_proxy_and_stream::<CupMarker>();
        let stream_fut = async move {
            match stream.next().await.unwrap() {
                Ok(CupRequest::GetInfo { url, responder }) => {
                    assert_eq!(url.url, "fuchsia-pkg://example.com/package");
                    responder.send(Ok(("abc", "beta"))).unwrap();
                }
                request => panic!("Unexpected request: {request:?}"),
            }
        };
        let stable_channel_config = ChannelConfig {
            name: "stable".into(),
            repo: "stable".into(),
            appid: Some("1a2b3c4d".into()),
            check_interval_secs: None,
        };
        let config = EagerPackageConfig {
            url: UnpinnedAbsolutePackageUrl::parse("fuchsia-pkg://example.com/package").unwrap(),
            flavor: Some("debug".into()),
            channel_config: ChannelConfigs {
                default_channel: Some("stable".into()),
                known_channels: vec![stable_channel_config.clone()],
            },
        };
        // unknown channel or invalid version fallback to default
        let ((version, channel_config), ()) = future::join(
            ClientConfiguration::get_eager_package_version_and_channel(&config, &Some(proxy)),
            stream_fut,
        )
        .await;
        assert_eq!(channel_config.unwrap(), stable_channel_config);
        assert_eq!(version, MINIMUM_VALID_VERSION.into());

        // GetInfoError fallback to default
        let (proxy, mut stream) = create_proxy_and_stream::<CupMarker>();
        let stream_fut = async move {
            match stream.next().await.unwrap() {
                Ok(CupRequest::GetInfo { url, responder }) => {
                    assert_eq!(url.url, "fuchsia-pkg://example.com/package");
                    responder.send(Err(GetInfoError::NotAvailable)).unwrap();
                }
                request => panic!("Unexpected request: {request:?}"),
            }
        };
        let ((version, channel_config), ()) = future::join(
            ClientConfiguration::get_eager_package_version_and_channel(&config, &Some(proxy)),
            stream_fut,
        )
        .await;
        assert_eq!(channel_config.unwrap(), stable_channel_config);
        assert_eq!(version, MINIMUM_VALID_VERSION.into());

        // no proxy fallback to default
        let (version, channel_config) =
            ClientConfiguration::get_eager_package_version_and_channel(&config, &None).await;
        assert_eq!(channel_config.unwrap(), stable_channel_config);
        assert_eq!(version, MINIMUM_VALID_VERSION.into());
    }
}
