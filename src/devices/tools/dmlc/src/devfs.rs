// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde_json::Value;
use std::collections::HashSet;

pub(crate) const CLASS_NAMES_HEADER_PATH: &str =
    "//src/devices/bin/driver_manager/devfs/class_names.h";

pub(crate) const PROGRAM_DEVFS_CLASS_NAMES_RULE: &str = "legacy-program-devfs-class-names";

pub(crate) const PROGRAM_DEVFS_CLASS_NAMES_ERROR: &str = "'program.devfs_class_names' is not \
    supported in DML; declare '{ devfs_class: ... }' in 'capabilities' instead.";

// Canonical list of recognized `/dev/class/<name>` directory names.
//
// When removing an entry here, first remove any `capabilities[].devfs_class`
// declarations referencing it from driver `.dml` manifests (including external
// repos such as `vendor/google`) so cross-repo soft transitions do not break
// compilation.
//
// LINT.IfChange(devfs_class_names)
pub(crate) const KNOWN_DEVFS_CLASS_NAMES: &[&str] = &[
    "acpi",
    "adc",
    "audio-composite",
    "audio-input",
    "audio-output",
    "battery",
    "clock-impl",
    "codec",
    "cpu-ctrl",
    "dai",
    "devfs_service_test",
    "display-coordinator",
    "goldfish-address-space",
    "goldfish-control",
    "goldfish-pipe",
    "goldfish-sync",
    "gpio",
    "gpu",
    "hrtimer",
    "i2c",
    "input",
    "light",
    "media-codec",
    "midi",
    "ot-radio",
    "power",
    "power-sensor",
    "radar",
    "registers",
    "rtc",
    "sdio",
    "securemem",
    "serial",
    "skip-block",
    "spi",
    "temperature",
    "test",
    "test-asix-function",
    "thermal",
    "tpm",
    "usb-device",
    "usb-tester",
    "virtual-bus-test",
];
// LINT.ThenChange(
//   //src/devices/bin/driver_manager/devfs/class_names.h:devfs_class_names,
//   //src/devices/bin/driver_manager_rust/devfs/src/class_names.rs:devfs_class_names,
// )

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DevfsClassError {
    MixedKeys { cap_index: usize },
    InvalidType { cap_index: usize },
    EmptyArray { cap_index: usize },
    NonStringElement { cap_index: usize, elem_index: usize },
    EmptyString { cap_index: usize, elem_index: Option<usize> },
    Duplicate { cap_index: usize, elem_index: Option<usize>, name: String },
    Unknown { cap_index: usize, elem_index: Option<usize>, name: String },
}

impl DevfsClassError {
    pub(crate) fn cap_index(&self) -> usize {
        match self {
            Self::MixedKeys { cap_index }
            | Self::InvalidType { cap_index }
            | Self::EmptyArray { cap_index }
            | Self::NonStringElement { cap_index, .. }
            | Self::EmptyString { cap_index, .. }
            | Self::Duplicate { cap_index, .. }
            | Self::Unknown { cap_index, .. } => *cap_index,
        }
    }

    pub(crate) fn elem_index(&self) -> Option<usize> {
        match self {
            Self::MixedKeys { .. } | Self::InvalidType { .. } | Self::EmptyArray { .. } => None,
            Self::NonStringElement { elem_index, .. } => Some(*elem_index),
            Self::EmptyString { elem_index, .. }
            | Self::Duplicate { elem_index, .. }
            | Self::Unknown { elem_index, .. } => *elem_index,
        }
    }

    pub(crate) fn is_entry_level(&self) -> bool {
        matches!(self, Self::MixedKeys { .. })
    }

    pub(crate) fn lint_rule(&self) -> &'static str {
        match self {
            Self::MixedKeys { .. }
            | Self::InvalidType { .. }
            | Self::EmptyArray { .. }
            | Self::NonStringElement { .. }
            | Self::EmptyString { .. } => "invalid-devfs-class",
            Self::Duplicate { .. } => "duplicate-devfs-class-name",
            Self::Unknown { .. } => "unknown-devfs-class-name",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::MixedKeys { cap_index } => {
                format!(
                    "'capabilities[{cap_index}]' cannot combine 'devfs_class' with other \
                     capability keys."
                )
            }
            Self::InvalidType { cap_index } => {
                format!(
                    "'capabilities[{cap_index}].devfs_class' must be a non-empty string or \
                     non-empty array of devfs class name strings."
                )
            }
            Self::EmptyArray { cap_index } => {
                format!(
                    "'capabilities[{cap_index}].devfs_class' must not be empty; omit the entry \
                     if the driver does not publish any devfs class."
                )
            }
            Self::NonStringElement { cap_index, elem_index } => {
                format!(
                    "'capabilities[{cap_index}].devfs_class[{elem_index}]' must be a non-empty \
                     string."
                )
            }
            Self::EmptyString { cap_index, elem_index: None } => {
                format!("'capabilities[{cap_index}].devfs_class' must not be an empty string.")
            }
            Self::EmptyString { cap_index, elem_index: Some(elem_index) } => {
                format!(
                    "'capabilities[{cap_index}].devfs_class[{elem_index}]' must not be an empty \
                     string."
                )
            }
            Self::Duplicate { name, .. } => {
                format!("Duplicate devfs class name '{name}' in 'capabilities[].devfs_class'.")
            }
            Self::Unknown { name, .. } => {
                format!(
                    "Unknown devfs class name '{name}' in 'capabilities[].devfs_class'. \
                     Valid class names are listed in {CLASS_NAMES_HEADER_PATH}."
                )
            }
        }
    }
}

pub(crate) fn is_known_devfs_class_name(name: &str) -> bool {
    KNOWN_DEVFS_CLASS_NAMES.binary_search(&name).is_ok()
}

fn validate_single_class_name<'a>(
    name: &'a str,
    cap_index: usize,
    elem_index: Option<usize>,
    seen: &mut HashSet<&'a str>,
    names: &mut Vec<String>,
    errors: &mut Vec<DevfsClassError>,
) {
    if name.is_empty() {
        errors.push(DevfsClassError::EmptyString { cap_index, elem_index });
        return;
    }
    if !seen.insert(name) {
        errors.push(DevfsClassError::Duplicate { cap_index, elem_index, name: name.to_string() });
        return;
    }
    if !is_known_devfs_class_name(name) {
        errors.push(DevfsClassError::Unknown { cap_index, elem_index, name: name.to_string() });
        return;
    }
    names.push(name.to_string());
}

/// Validates all `capabilities[].devfs_class` entries and extracts the flattened
/// list of devfs class names in declaration order.
///
/// Returns `None` for the class name list when no capability entry contains
/// `devfs_class`. Empty arrays (`[]`), empty strings (`""`), mixed-key
/// capability objects, duplicates (within an array or across entries), wrong
/// types, and unknown class names are reported in the returned error vector.
pub(crate) fn extract_and_validate_devfs_classes(
    capabilities: &[Value],
) -> (Option<Vec<String>>, Vec<DevfsClassError>) {
    let mut found_any = false;
    let mut names = Vec::new();
    let mut errors = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for (cap_index, cap_val) in capabilities.iter().enumerate() {
        let Some(obj) = cap_val.as_object() else {
            continue;
        };
        let Some(devfs_val) = obj.get("devfs_class") else {
            continue;
        };
        found_any = true;
        if obj.len() > 1 {
            errors.push(DevfsClassError::MixedKeys { cap_index });
        }
        match devfs_val {
            Value::String(name) => {
                validate_single_class_name(
                    name,
                    cap_index,
                    None,
                    &mut seen,
                    &mut names,
                    &mut errors,
                );
            }
            Value::Array(items) => {
                if items.is_empty() {
                    errors.push(DevfsClassError::EmptyArray { cap_index });
                    continue;
                }
                for (elem_index, item) in items.iter().enumerate() {
                    let Some(name) = item.as_str() else {
                        errors.push(DevfsClassError::NonStringElement { cap_index, elem_index });
                        continue;
                    };
                    validate_single_class_name(
                        name,
                        cap_index,
                        Some(elem_index),
                        &mut seen,
                        &mut names,
                        &mut errors,
                    );
                }
            }
            _ => {
                errors.push(DevfsClassError::InvalidType { cap_index });
            }
        }
    }

    (found_any.then_some(names), errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_known_devfs_class_names_sorted_unique_and_matches_schema() {
        assert_eq!(KNOWN_DEVFS_CLASS_NAMES.len(), 43);
        for pair in KNOWN_DEVFS_CLASS_NAMES.windows(2) {
            assert!(
                pair[0] < pair[1],
                "KNOWN_DEVFS_CLASS_NAMES must be strictly sorted with no duplicates: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }

        let schema: Value =
            serde_json::from_str(include_str!("../dml.schema.json")).expect("valid schema JSON");
        assert!(
            schema.pointer("/definitions/Program/properties/devfs_class_names").is_none(),
            "definitions.Program.properties.devfs_class_names should be removed"
        );

        let schema_enum = schema
            .pointer("/definitions/DevfsClassName/enum")
            .and_then(Value::as_array)
            .expect("missing definitions.DevfsClassName.enum");
        let schema_names: Vec<&str> = schema_enum
            .iter()
            .map(|v| v.as_str().expect("schema enum entries must be strings"))
            .collect();

        assert_eq!(
            KNOWN_DEVFS_CLASS_NAMES,
            schema_names.as_slice(),
            "KNOWN_DEVFS_CLASS_NAMES must exactly match dml.schema.json DevfsClassName enum"
        );

        let cap_one_of = schema
            .pointer("/definitions/CapabilityEntry/properties/devfs_class/oneOf")
            .and_then(Value::as_array)
            .expect("missing definitions.CapabilityEntry.properties.devfs_class.oneOf");
        assert_eq!(cap_one_of.len(), 2);
        assert_eq!(cap_one_of[0]["$ref"], "#/definitions/DevfsClassName");
        assert_eq!(cap_one_of[1]["type"], "array");
        assert_eq!(cap_one_of[1]["minItems"], 1);
        assert_eq!(cap_one_of[1]["uniqueItems"], true);
        assert_eq!(cap_one_of[1]["items"]["$ref"], "#/definitions/DevfsClassName");
    }

    #[test]
    fn test_extract_and_validate_devfs_classes_valid() {
        assert_eq!(
            extract_and_validate_devfs_classes(&[json!({ "service": "fuchsia.foo.Service" })]),
            (None, vec![])
        );
        assert_eq!(
            extract_and_validate_devfs_classes(&[json!({ "devfs_class": "adc" })]),
            (Some(vec!["adc".to_string()]), vec![])
        );
        assert_eq!(
            extract_and_validate_devfs_classes(&[
                json!({ "devfs_class": "power" }),
                json!({ "service": "fuchsia.foo.Service" }),
                json!({ "devfs_class": ["audio-output", "midi", "audio-input"] }),
            ]),
            (
                Some(vec![
                    "power".to_string(),
                    "audio-output".to_string(),
                    "midi".to_string(),
                    "audio-input".to_string(),
                ]),
                vec![],
            )
        );
    }

    #[test]
    fn test_extract_and_validate_devfs_classes_errors() {
        let caps = vec![
            json!({ "service": "fuchsia.foo.Service", "devfs_class": "adc" }),
            json!({ "devfs_class": [] }),
            json!({ "devfs_class": "" }),
            json!({ "devfs_class": 42 }),
            json!({ "devfs_class": ["gpio", 123, "", "gpio", "adc", "not-a-real-class"] }),
        ];
        let (_, errors) = extract_and_validate_devfs_classes(&caps);
        assert_eq!(
            errors,
            vec![
                DevfsClassError::MixedKeys { cap_index: 0 },
                DevfsClassError::EmptyArray { cap_index: 1 },
                DevfsClassError::EmptyString { cap_index: 2, elem_index: None },
                DevfsClassError::InvalidType { cap_index: 3 },
                DevfsClassError::NonStringElement { cap_index: 4, elem_index: 1 },
                DevfsClassError::EmptyString { cap_index: 4, elem_index: Some(2) },
                DevfsClassError::Duplicate {
                    cap_index: 4,
                    elem_index: Some(3),
                    name: "gpio".to_string(),
                },
                DevfsClassError::Duplicate {
                    cap_index: 4,
                    elem_index: Some(4),
                    name: "adc".to_string(),
                },
                DevfsClassError::Unknown {
                    cap_index: 4,
                    elem_index: Some(5),
                    name: "not-a-real-class".to_string(),
                },
            ]
        );
    }
}
