// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::types::LightType;
use anyhow::{Error, bail};
use serde::{Deserialize, Serialize};
use settings_common::config::default_settings::DefaultSetting;
use settings_common::inspect::config_logger::InspectConfigLogger;
use std::rc::Rc;
use std::sync::Mutex;

#[derive(PartialEq, Debug, Clone, Deserialize)]
pub struct LightHardwareConfiguration {
    /// List of light groups to surface to clients of the API.
    pub light_groups: Vec<LightGroupConfiguration>,
}

#[derive(PartialEq, Debug, Clone, Deserialize)]
#[serde(try_from = "RawLightGroupConfiguration")]
pub struct LightGroupConfiguration {
    /// Name of the light group.
    ///
    /// Must be unique as this is the primary identifier for light groups.
    pub name: String,

    /// Each light in the underlying fuchsia.hardware.light API has a unique, fixed index. We need
    /// to remember the index of the lights in this light group in order to write values back.
    pub hardware_index: Vec<u32>,

    /// Type of values the light group supports, must match the underlying type of all the lights in
    /// the group.
    pub light_type: LightType,

    /// True if the values of this light group should be persisted across reboots and restored when
    /// the settings service starts.
    pub persist: bool,

    /// A list of conditions under which the "enabled" field of the light group should be false,
    /// which signals to clients the light's state is being overridden by external conditions, such
    /// as an LED dedicated to showing that a device's mic is muted that is off when the mic is not
    /// muted.
    ///
    /// Lights that are disabled can still have their value set, but the changes may not be
    /// noticeable to the user until the condition disabling/overriding ends.
    pub disable_conditions: Vec<DisableConditions>,

    /// Optional minimum brightness allowed when setting this light group's values.
    /// Defaults to `0.0` when unset. Only valid for `LightType::Brightness`.
    pub min_brightness: Option<f32>,

    /// Optional maximum brightness allowed when setting this light group's values.
    /// Defaults to `1.0` when unset. Only valid for `LightType::Brightness`.
    pub max_brightness: Option<f32>,
}

#[derive(Deserialize)]
struct RawLightGroupConfiguration {
    name: String,
    hardware_index: Vec<u32>,
    light_type: LightType,
    persist: bool,
    disable_conditions: Vec<DisableConditions>,
    #[serde(default)]
    min_brightness: Option<f32>,
    #[serde(default)]
    max_brightness: Option<f32>,
}

impl TryFrom<RawLightGroupConfiguration> for LightGroupConfiguration {
    type Error = Error;

    fn try_from(raw: RawLightGroupConfiguration) -> Result<Self, Self::Error> {
        let config = Self {
            name: raw.name,
            hardware_index: raw.hardware_index,
            light_type: raw.light_type,
            persist: raw.persist,
            disable_conditions: raw.disable_conditions,
            min_brightness: raw.min_brightness,
            max_brightness: raw.max_brightness,
        };
        config.validate()?;
        Ok(config)
    }
}

impl LightHardwareConfiguration {
    pub fn validate(&self) -> Result<(), Error> {
        for group in &self.light_groups {
            group.validate()?;
        }
        Ok(())
    }
}

impl LightGroupConfiguration {
    pub fn validate(&self) -> Result<(), Error> {
        if self.min_brightness.is_none() && self.max_brightness.is_none() {
            return Ok(());
        }

        if self.light_type != LightType::Brightness {
            bail!(
                "light group {:?} sets brightness bounds for non-Brightness light type {:?}",
                self.name,
                self.light_type
            );
        }

        if let Some(min) = self.min_brightness
            && !(0.0..=1.0).contains(&min)
        {
            bail!("light group {:?} has out-of-range min_brightness: {min}", self.name);
        }

        if let Some(max) = self.max_brightness
            && !(0.0..=1.0).contains(&max)
        {
            bail!("light group {:?} has out-of-range max_brightness: {max}", self.name);
        }

        let min = self.min_brightness.unwrap_or(0.0);
        let max = self.max_brightness.unwrap_or(1.0);
        if min > max {
            bail!(
                "light group {:?} has min_brightness ({min}) greater than max_brightness ({max})",
                self.name
            );
        }

        Ok(())
    }
}

#[derive(PartialEq, Debug, Clone, Serialize, Deserialize)]
pub enum DisableConditions {
    /// Signals that the light group should be marked as disabled when the device's mic switch is
    /// set to "on".
    MicSwitch,
}

pub fn build_light_default_settings(
    config_logger: Rc<Mutex<InspectConfigLogger>>,
) -> DefaultSetting<LightHardwareConfiguration, &'static str> {
    DefaultSetting::new(None, "/config/data/light_hardware_config.json", config_logger)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_group(
        light_type: LightType,
        min_brightness: Option<f32>,
        max_brightness: Option<f32>,
    ) -> LightGroupConfiguration {
        LightGroupConfiguration {
            name: "test_led".to_string(),
            hardware_index: vec![0],
            light_type,
            persist: false,
            disable_conditions: vec![],
            min_brightness,
            max_brightness,
        }
    }

    #[fuchsia::test]
    fn test_validate_brightness_bounds() {
        assert!(make_group(LightType::Brightness, None, None).validate().is_ok());
        assert!(make_group(LightType::Brightness, Some(0.0), Some(1.0)).validate().is_ok());
        assert!(make_group(LightType::Brightness, Some(0.0), None).validate().is_ok());
        assert!(make_group(LightType::Brightness, None, Some(1.0)).validate().is_ok());
        assert!(make_group(LightType::Brightness, Some(0.01), None).validate().is_ok());
        assert!(make_group(LightType::Brightness, None, Some(0.6105)).validate().is_ok());
        assert!(make_group(LightType::Brightness, Some(0.01), Some(0.3)).validate().is_ok());
        assert!(make_group(LightType::Brightness, Some(0.5), Some(0.5)).validate().is_ok());
        assert!(make_group(LightType::Simple, None, None).validate().is_ok());
        assert!(make_group(LightType::Rgb, None, None).validate().is_ok());

        assert!(make_group(LightType::Brightness, Some(-0.1), None).validate().is_err());
        assert!(make_group(LightType::Brightness, Some(1.1), None).validate().is_err());
        assert!(make_group(LightType::Brightness, Some(f32::NAN), None).validate().is_err());
        assert!(make_group(LightType::Brightness, Some(f32::INFINITY), None).validate().is_err());
        assert!(
            make_group(LightType::Brightness, Some(f32::NEG_INFINITY), None).validate().is_err()
        );
        assert!(make_group(LightType::Brightness, None, Some(-0.1)).validate().is_err());
        assert!(make_group(LightType::Brightness, None, Some(1.1)).validate().is_err());
        assert!(make_group(LightType::Brightness, None, Some(f32::NAN)).validate().is_err());
        assert!(make_group(LightType::Brightness, None, Some(f32::INFINITY)).validate().is_err());
        assert!(
            make_group(LightType::Brightness, None, Some(f32::NEG_INFINITY)).validate().is_err()
        );
        assert!(make_group(LightType::Brightness, Some(0.5), Some(0.4)).validate().is_err());
        assert!(make_group(LightType::Simple, Some(0.1), None).validate().is_err());
        assert!(make_group(LightType::Rgb, None, Some(0.9)).validate().is_err());
    }

    #[fuchsia::test]
    fn test_deserialize_brightness_bounds() {
        let valid_json = r#"{
            "light_groups": [
                {
                    "name": "omitted",
                    "hardware_index": [0],
                    "light_type": "Brightness",
                    "persist": false,
                    "disable_conditions": []
                },
                {
                    "name": "explicit",
                    "hardware_index": [1],
                    "light_type": "Brightness",
                    "persist": false,
                    "disable_conditions": ["MicSwitch"],
                    "min_brightness": 0.01,
                    "max_brightness": 0.3
                },
                {
                    "name": "nulls",
                    "hardware_index": [2],
                    "light_type": "Brightness",
                    "persist": false,
                    "disable_conditions": [],
                    "min_brightness": null,
                    "max_brightness": null
                }
            ]
        }"#;
        let config: LightHardwareConfiguration =
            serde_json::from_str(valid_json).expect("valid config should deserialize");
        assert_eq!(config.light_groups[0].min_brightness, None);
        assert_eq!(config.light_groups[0].max_brightness, None);
        assert_eq!(config.light_groups[1].min_brightness, Some(0.01));
        assert_eq!(config.light_groups[1].max_brightness, Some(0.3));
        assert_eq!(config.light_groups[2].min_brightness, None);
        assert_eq!(config.light_groups[2].max_brightness, None);

        for invalid_json in [
            r#"{
                "light_groups": [{
                    "name": "inverted",
                    "hardware_index": [0],
                    "light_type": "Brightness",
                    "persist": false,
                    "disable_conditions": [],
                    "min_brightness": 0.5,
                    "max_brightness": 0.2
                }]
            }"#,
            r#"{
                "light_groups": [{
                    "name": "out_of_range",
                    "hardware_index": [0],
                    "light_type": "Brightness",
                    "persist": false,
                    "disable_conditions": [],
                    "max_brightness": 1.5
                }]
            }"#,
            r#"{
                "light_groups": [{
                    "name": "non_brightness",
                    "hardware_index": [0],
                    "light_type": "Simple",
                    "persist": false,
                    "disable_conditions": [],
                    "min_brightness": 0.1
                }]
            }"#,
        ] {
            assert!(
                serde_json::from_str::<LightHardwareConfiguration>(invalid_json).is_err(),
                "expected deserialization failure for {invalid_json}"
            );
        }
    }
}
