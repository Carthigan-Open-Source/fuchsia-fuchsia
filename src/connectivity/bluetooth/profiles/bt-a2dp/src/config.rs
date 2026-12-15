// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use a2dp_profile_config::Config;
use anyhow::{Error, format_err};
use fidl_fuchsia_bluetooth as fidl_bt;
use std::collections::HashSet;
use thiserror::Error;

use crate::media::AudioSourceType;

pub(crate) const DEFAULT_DOMAIN: &str = "Bluetooth";
pub(crate) const DEFAULT_INITIATOR_DELAY: zx::MonotonicDuration =
    zx::MonotonicDuration::from_millis(500);
pub(crate) const DEFAULT_SOURCE_FLUSH_TIMEOUT: zx::MonotonicDuration =
    bt_avdtp::StreamEndpoint::DEFAULT_SOURCE_FLUSH_TIMEOUT;
/// Maximum BR/EDR automatic flush timeout in milliseconds (Core Spec v7.0, Vol 4, Part E, Section 7.3.30:
/// `0x07FF` * 0.625 ms = 1279.375 ms, truncated).
pub(crate) const MAX_SOURCE_FLUSH_TIMEOUT_MS: u32 = 1279;

/// The MAX receive SDU size to ask the Profile Server when connecting or accepting a L2CAP
/// connection.
/// This is a compromise between packets containing more audio data and limiting retransmission
/// cost in the case of a flaky link.  The current default fits within a single 3-DH5 packet after
/// ACL and L2CAP headers are added.
pub(crate) const MAX_RX_SDU_SIZE: u16 = 1014;

/// Parses the ChannelMode
///
/// Returns an Error if the provided argument is an invalid string.
fn channel_mode_from_str(channel_mode: String) -> Result<fidl_bt::ChannelMode, Error> {
    match channel_mode.as_str() {
        "basic" => Ok(fidl_bt::ChannelMode::Basic),
        "ertm" => Ok(fidl_bt::ChannelMode::EnhancedRetransmission),
        s => return Err(format_err!("invalid channel mode: {}", s)),
    }
}

/// Configuration parameters for A2DP.
/// Typically loaded from a config file provided during build.
/// See [`A2dpConfiguration::load_default`]
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct A2dpConfiguration {
    /// The media session domain which is reported to the Fuchsia media system.
    pub domain: String,
    /// The source for audio sent to sinks connected to this profile, if None, source is disabled.
    pub source: Option<AudioSourceType>,
    /// Mode used for A2DP signaling channel establishment.
    pub channel_mode: fidl_bt::ChannelMode,
    /// Enable sink streams. defaults to true.
    pub enable_sink: bool,
    /// Enable AVRCP-Target. defaults to true.
    pub enable_avrcp_target: bool,
    /// Enable using the AAC codec.  Has no effect if AAC is not available. defaults to true.
    pub enable_aac: bool,
    /// Duration for A2DP to wait before assuming role of the initiator.
    /// If a signaling channel has not been established by this time, A2DP will
    /// create the signaling channel, configure, open and start the stream. Defaults
    /// to 500 milliseconds. Set to 0 to disable initiation.
    pub initiator_delay: zx::MonotonicDuration,
    /// Automatic flush timeout for A2DP source L2CAP media transport channels.
    /// `None` disables setting an automatic flush timeout. Defaults to 100 milliseconds.
    pub source_flush_timeout: Option<zx::MonotonicDuration>,
}

impl Default for A2dpConfiguration {
    fn default() -> Self {
        A2dpConfiguration {
            domain: DEFAULT_DOMAIN.into(),
            source: Some(AudioSourceType::AudioOut),
            channel_mode: fidl_bt::ChannelMode::Basic,
            enable_sink: true,
            enable_avrcp_target: true,
            enable_aac: true,
            initiator_delay: DEFAULT_INITIATOR_DELAY,
            source_flush_timeout: Some(DEFAULT_SOURCE_FLUSH_TIMEOUT),
        }
    }
}

/// Problems that can exist with a configuration not covered by syntax errors.
#[derive(Error, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConfigurationError {
    #[error("Must enable at least one of source or sink")]
    NoProfilesEnabled,
}

impl A2dpConfiguration {
    /// Loads configuration using the default method
    /// Returns Error if there are syntax or configuration errors.
    pub fn load_default() -> Result<Self, Error> {
        let config = Config::take_from_startup_handle();
        Self::load_default_with_config(config)
    }

    /// Loads configuration using the default method
    /// The defaults are used, `str_config` overriding them.
    /// Returns Error if there are syntax or configuration errors.
    fn load_default_with_config(str_config: Config) -> Result<Self, Error> {
        let configured = Self::default();
        let merged = configured.merge(str_config)?;
        let problems = merged.errors();
        if !problems.is_empty() {
            return Err(format_err!("Configuration unsupported: {:?}", problems));
        }
        Ok(merged)
    }

    pub fn merge(self, str_config: Config) -> Result<Self, Error> {
        let Config {
            domain,
            source_type,
            channel_mode,
            enable_sink,
            enable_avrcp_target,
            enable_aac,
            initiator_delay,
            source_flush_timeout,
        } = str_config;
        let source = if source_type == "none" { None } else { Some(source_type.parse()?) };
        let channel_mode = channel_mode_from_str(channel_mode)?;
        let initiator_delay = zx::MonotonicDuration::from_millis(initiator_delay.into());
        let source_flush_timeout = match source_flush_timeout {
            0 => None,
            ms if ms <= MAX_SOURCE_FLUSH_TIMEOUT_MS => {
                Some(zx::MonotonicDuration::from_millis(ms.into()))
            }
            ms => {
                return Err(format_err!(
                    "source_flush_timeout ({ms} ms) exceeds HCI maximum ({MAX_SOURCE_FLUSH_TIMEOUT_MS} ms)"
                ));
            }
        };
        Ok(Self {
            domain,
            source,
            channel_mode,
            enable_sink,
            enable_avrcp_target,
            enable_aac,
            initiator_delay,
            source_flush_timeout,
            ..self
        })
    }

    /// Returns the set of preferred channel parameters for outgoing and incoming L2CAP connections.
    pub fn channel_parameters(&self) -> fidl_bt::ChannelParameters {
        fidl_bt::ChannelParameters {
            channel_mode: Some(self.channel_mode),
            max_rx_packet_size: Some(MAX_RX_SDU_SIZE),
            ..Default::default()
        }
    }

    /// Returns a set of configuration problems with the current configuration.
    pub fn errors(&self) -> HashSet<ConfigurationError> {
        let mut e = HashSet::new();
        if !(self.enable_sink || self.source.is_some()) {
            let _ = e.insert(ConfigurationError::NoProfilesEnabled);
        }
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    #[test]
    fn test_channel_mode_from_str() {
        let channel_string = "basic".to_string();
        assert_matches!(channel_mode_from_str(channel_string), Ok(fidl_bt::ChannelMode::Basic));

        let channel_string = "ertm".to_string();
        assert_matches!(
            channel_mode_from_str(channel_string),
            Ok(fidl_bt::ChannelMode::EnhancedRetransmission)
        );

        let channel_string = "foobar123".to_string();
        assert!(channel_mode_from_str(channel_string).is_err());
    }

    fn default_test_config() -> Config {
        Config {
            domain: "Bluetooth".to_string(),
            source_type: "none".to_string(),
            channel_mode: "basic".to_string(),
            enable_sink: true,
            enable_avrcp_target: true,
            enable_aac: true,
            initiator_delay: 500,
            source_flush_timeout: 100,
        }
    }

    #[test]
    fn test_source_from_str() {
        let result = A2dpConfiguration::default().merge(default_test_config()).unwrap();
        assert_eq!(None, result.source);

        let config = Config { source_type: "audio_out".to_string(), ..default_test_config() };
        let result = A2dpConfiguration::default().merge(config).unwrap();
        assert_eq!(Some(AudioSourceType::AudioOut), result.source);
    }

    #[test]
    fn test_source_flush_timeout_config() {
        let make_config = |source_flush_timeout| Config {
            source_type: "offload".to_string(),
            enable_sink: false,
            source_flush_timeout,
            ..default_test_config()
        };

        let disabled = A2dpConfiguration::default().merge(make_config(0)).unwrap();
        assert_eq!(None, disabled.source_flush_timeout);

        let custom = A2dpConfiguration::default().merge(make_config(500)).unwrap();
        assert_eq!(Some(zx::MonotonicDuration::from_millis(500)), custom.source_flush_timeout);

        let max =
            A2dpConfiguration::default().merge(make_config(MAX_SOURCE_FLUSH_TIMEOUT_MS)).unwrap();
        assert_eq!(
            Some(zx::MonotonicDuration::from_millis(MAX_SOURCE_FLUSH_TIMEOUT_MS.into())),
            max.source_flush_timeout
        );

        assert!(
            A2dpConfiguration::default()
                .merge(make_config(MAX_SOURCE_FLUSH_TIMEOUT_MS + 1))
                .is_err()
        );
    }

    #[test]
    fn unsupported_configs() {
        let config = A2dpConfiguration { source: None, enable_sink: false, ..Default::default() };
        let problems = config.errors();
        assert!(problems.contains(&ConfigurationError::NoProfilesEnabled));
    }

    #[test]
    fn generates_correct_parameters() {
        let mut config = A2dpConfiguration::default();
        assert_eq!(Some(MAX_RX_SDU_SIZE), config.channel_parameters().max_rx_packet_size);
        assert_eq!(Some(fidl_bt::ChannelMode::Basic), config.channel_parameters().channel_mode);
        config.channel_mode = fidl_bt::ChannelMode::EnhancedRetransmission;
        assert_eq!(
            Some(fidl_bt::ChannelMode::EnhancedRetransmission),
            config.channel_parameters().channel_mode
        );
    }
}
