// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_le_device_info_service_config::Config;

/// Values exposed by the Device Information Service. Unset (`None`) fields are omitted
/// (DIS v1.1, Section 3).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceInfo {
    pub manufacturer_name: Option<String>,
    pub model_number: Option<String>,
    pub serial_number: Option<String>,
    pub hardware_revision: Option<String>,
    pub firmware_revision: Option<String>,
    pub software_revision: Option<String>,
}

impl From<Config> for DeviceInfo {
    fn from(config: Config) -> Self {
        Self {
            manufacturer_name: non_empty(config.manufacturer_name),
            model_number: non_empty(config.model_number),
            serial_number: non_empty(config.serial_number),
            hardware_revision: non_empty(config.hardware_revision),
            firmware_revision: non_empty(config.firmware_revision),
            software_revision: non_empty(config.software_revision),
        }
    }
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn each_configuration_value_sets_its_own_field() {
        let config = Config {
            manufacturer_name: "manufacturer".to_string(),
            model_number: "model".to_string(),
            serial_number: "serial".to_string(),
            hardware_revision: "hardware".to_string(),
            firmware_revision: "firmware".to_string(),
            software_revision: "software".to_string(),
            security: "none".to_string(),
        };

        assert_eq!(
            DeviceInfo::from(config),
            DeviceInfo {
                manufacturer_name: Some("manufacturer".to_string()),
                model_number: Some("model".to_string()),
                serial_number: Some("serial".to_string()),
                hardware_revision: Some("hardware".to_string()),
                firmware_revision: Some("firmware".to_string()),
                software_revision: Some("software".to_string()),
            }
        );
    }

    #[fuchsia::test]
    fn empty_configuration_values_are_not_set() {
        let config = Config {
            manufacturer_name: "Example Manufacturer".to_string(),
            model_number: String::new(),
            serial_number: String::new(),
            hardware_revision: "B".to_string(),
            firmware_revision: String::new(),
            software_revision: "1.2.3".to_string(),
            security: "none".to_string(),
        };

        assert_eq!(
            DeviceInfo::from(config),
            DeviceInfo {
                manufacturer_name: Some("Example Manufacturer".to_string()),
                hardware_revision: Some("B".to_string()),
                software_revision: Some("1.2.3".to_string()),
                ..Default::default()
            }
        );
    }
}
