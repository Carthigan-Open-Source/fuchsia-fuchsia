// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compiled Fuchsia component manifest (`.cm`) ingestion for TRF codegen.
//!
//! Decodes `fuchsia.component.decl/Component` binaries produced by `cmc` via `cm_rust`,
//! ensuring all `.cml` `include:` shards, syntax, and config schemas are already resolved
//! and validated by Component Framework tooling.

use crate::parser::ConfigValue;
use anyhow::{Context, Result};
use cm_rust::{
    ComponentDecl, ConfigNestedValueType, ConfigValueType, ExposeDecl, ExposeSource, ExposeTarget,
    UseDecl, UseSource,
};
use fidl_fuchsia_component_decl_common as fdecl;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Supported Fuchsia Component Framework configuration schema types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigType {
    Boolean,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Int8,
    Int16,
    Int32,
    Int64,
    String,
    Vector,
    VectorOf(Box<ConfigType>),
}

/// Derives a `ConfigType` from a parsed Rust literal `ConfigValue`.
pub fn derive_config_type(config_value: &ConfigValue) -> ConfigType {
    match config_value {
        ConfigValue::Boolean(_) => ConfigType::Boolean,
        ConfigValue::Integer(integer_value) => {
            if (i64::MIN as i128..=i64::MAX as i128).contains(integer_value) {
                ConfigType::Int64
            } else {
                ConfigType::Uint64
            }
        }
        ConfigValue::String(_) => ConfigType::String,
        ConfigValue::Vector(elements) => match elements.first() {
            None => ConfigType::Vector,
            Some(first) => ConfigType::VectorOf(Box::new(derive_config_type(first))),
        },
    }
}

impl ConfigType {
    /// Returns true if this `ConfigType` represents a scalar integer type.
    pub fn is_integer_scalar(&self) -> bool {
        matches!(
            self,
            ConfigType::Uint8
                | ConfigType::Uint16
                | ConfigType::Uint32
                | ConfigType::Uint64
                | ConfigType::Int8
                | ConfigType::Int16
                | ConfigType::Int32
                | ConfigType::Int64
        )
    }

    /// Returns true if an integer literal `integer_value` fits within the numeric bounds of this
    /// `ConfigType`.
    pub fn matches_integer_bounds(&self, integer_value: i128) -> bool {
        match self {
            ConfigType::Int64 => (i64::MIN as i128..=i64::MAX as i128).contains(&integer_value),
            ConfigType::Int8 => (i8::MIN as i128..=i8::MAX as i128).contains(&integer_value),
            ConfigType::Int16 => (i16::MIN as i128..=i16::MAX as i128).contains(&integer_value),
            ConfigType::Int32 => (i32::MIN as i128..=i32::MAX as i128).contains(&integer_value),
            ConfigType::Uint8 => (0..=u8::MAX as i128).contains(&integer_value),
            ConfigType::Uint16 => (0..=u16::MAX as i128).contains(&integer_value),
            ConfigType::Uint32 => (0..=u32::MAX as i128).contains(&integer_value),
            ConfigType::Uint64 => (0..=u64::MAX as i128).contains(&integer_value),
            _ => false,
        }
    }

    fn matches_vector_elements(&self, elements: &[ConfigValue]) -> bool {
        match self {
            ConfigType::Vector => match elements.first() {
                None => true,
                Some(first_element) => {
                    let element_type = derive_config_type(first_element);
                    elements.iter().all(|element| element_type.matches_value(element))
                }
            },
            ConfigType::VectorOf(element_type) => {
                elements.iter().all(|element| element_type.matches_value(element))
            }
            _ => false,
        }
    }

    /// Returns true if a parsed `ConfigValue` from `#[trf::test(config(...))]` is compatible
    /// with this expected manifest `ConfigType`.
    pub fn matches_value(&self, config_value: &ConfigValue) -> bool {
        match (self, config_value) {
            (ConfigType::Boolean, ConfigValue::Boolean(_)) => true,
            (ConfigType::String, ConfigValue::String(_)) => true,
            (scalar_type, ConfigValue::Integer(integer_value))
                if scalar_type.is_integer_scalar() =>
            {
                scalar_type.matches_integer_bounds(*integer_value)
            }
            (vector_type, ConfigValue::Vector(elements)) => {
                vector_type.matches_vector_elements(elements)
            }
            _ => false,
        }
    }
}

/// Extracted protocols and configuration metadata from a compiled `.cm` component manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ComponentManifest {
    pub used_protocols: Vec<String>,
    pub exposed_protocols: Vec<String>,
    pub config_schema: HashMap<String, ConfigType>,
    /// Mapping from structured config key to configuration capability name
    /// (from `use: [{ config: "<cap_name>", key: "<key>", ... }]`).
    #[serde(default)]
    pub config_capabilities: BTreeMap<String, String>,
}

pub(crate) fn push_unique(items: &mut Vec<String>, candidate: &str) {
    if !items.iter().any(|existing| existing == candidate) {
        items.push(candidate.to_string());
    }
}

fn convert_nested_value_type(nested: &ConfigNestedValueType) -> ConfigType {
    match nested {
        ConfigNestedValueType::Bool => ConfigType::Boolean,
        ConfigNestedValueType::Uint8 => ConfigType::Uint8,
        ConfigNestedValueType::Uint16 => ConfigType::Uint16,
        ConfigNestedValueType::Uint32 => ConfigType::Uint32,
        ConfigNestedValueType::Uint64 => ConfigType::Uint64,
        ConfigNestedValueType::Int8 => ConfigType::Int8,
        ConfigNestedValueType::Int16 => ConfigType::Int16,
        ConfigNestedValueType::Int32 => ConfigType::Int32,
        ConfigNestedValueType::Int64 => ConfigType::Int64,
        ConfigNestedValueType::String { .. } => ConfigType::String,
    }
}

fn convert_config_value_type(value_type: &ConfigValueType) -> ConfigType {
    match value_type {
        ConfigValueType::Bool => ConfigType::Boolean,
        ConfigValueType::Uint8 => ConfigType::Uint8,
        ConfigValueType::Uint16 => ConfigType::Uint16,
        ConfigValueType::Uint32 => ConfigType::Uint32,
        ConfigValueType::Uint64 => ConfigType::Uint64,
        ConfigValueType::Int8 => ConfigType::Int8,
        ConfigValueType::Int16 => ConfigType::Int16,
        ConfigValueType::Int32 => ConfigType::Int32,
        ConfigValueType::Int64 => ConfigType::Int64,
        ConfigValueType::String { .. } => ConfigType::String,
        ConfigValueType::Vector { nested_type, .. } => {
            ConfigType::VectorOf(Box::new(convert_nested_value_type(nested_type)))
        }
    }
}

impl ComponentManifest {
    /// Parses a compiled binary `.cm` manifest (`fuchsia.component.decl/Component`).
    pub fn parse_cm_bytes(bytes: &[u8]) -> Result<Self> {
        let fidl_component: fdecl::Component = fidl::unpersist(bytes).context(
            "Failed to decode compiled binary .cm manifest as fuchsia.component.decl/Component",
        )?;
        let decl = ComponentDecl::try_from(fidl_component)
            .map_err(|err| anyhow::anyhow!("Invalid compiled .cm manifest: {err}"))?;
        Ok(Self::from_component_decl(&decl))
    }

    /// Extracts TRF-relevant protocols and config schemas from a `cm_rust::ComponentDecl`.
    pub fn from_component_decl(decl: &ComponentDecl) -> Self {
        let mut used_protocols = Vec::new();
        let mut exposed_protocols = Vec::new();
        let mut config_schema = HashMap::new();
        let mut config_capabilities = BTreeMap::new();

        for use_decl in &decl.uses {
            match use_decl {
                UseDecl::Protocol(protocol_use) => {
                    if matches!(protocol_use.source, UseSource::Parent) {
                        push_unique(&mut used_protocols, protocol_use.source_name.as_str());
                    }
                }
                UseDecl::Config(config_use) => {
                    if matches!(config_use.source, UseSource::Parent) {
                        let config_type = convert_config_value_type(&config_use.type_);
                        config_schema.insert(config_use.target_name.to_string(), config_type);
                        config_capabilities.insert(
                            config_use.target_name.to_string(),
                            config_use.source_name.to_string(),
                        );
                    }
                }
                _ => {}
            }
        }

        for expose_decl in &decl.exposes {
            if let ExposeDecl::Protocol(protocol_expose) = expose_decl {
                if matches!(protocol_expose.source, ExposeSource::Framework)
                    || matches!(protocol_expose.target, ExposeTarget::Framework)
                {
                    continue;
                }
                push_unique(&mut exposed_protocols, protocol_expose.target_name.as_str());
            }
        }

        if let Some(config_decl) = &decl.config {
            for field in &config_decl.fields {
                config_schema
                    .entry(field.key.to_string())
                    .or_insert_with(|| convert_config_value_type(&field.type_));
            }
        }

        Self { used_protocols, exposed_protocols, config_schema, config_capabilities }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_compiled_cm_binary_manifest() {
        let component = fdecl::Component {
            uses: Some(vec![
                fdecl::Use::Protocol(fdecl::UseProtocol {
                    source: Some(fdecl::Ref::Parent(fdecl::ParentRef {})),
                    source_name: Some("fuchsia.logger.LogSink".to_string()),
                    target_path: Some("/svc/fuchsia.logger.LogSink".to_string()),
                    dependency_type: Some(fdecl::DependencyType::Strong),
                    availability: Some(fdecl::Availability::Required),
                    ..Default::default()
                }),
                fdecl::Use::Protocol(fdecl::UseProtocol {
                    source: Some(fdecl::Ref::Framework(fdecl::FrameworkRef {})),
                    source_name: Some("fuchsia.component.Realm".to_string()),
                    target_path: Some("/svc/fuchsia.component.Realm".to_string()),
                    dependency_type: Some(fdecl::DependencyType::Strong),
                    availability: Some(fdecl::Availability::Required),
                    ..Default::default()
                }),
                fdecl::Use::Config(fdecl::UseConfiguration {
                    source: Some(fdecl::Ref::Parent(fdecl::ParentRef {})),
                    source_name: Some("fuchsia.examples.reverser.SwitchCase".to_string()),
                    target_name: Some("switch_case".to_string()),
                    type_: Some(fdecl::ConfigType {
                        layout: fdecl::ConfigTypeLayout::Bool,
                        parameters: Some(vec![]),
                        constraints: vec![],
                    }),
                    availability: Some(fdecl::Availability::Required),
                    ..Default::default()
                }),
            ]),
            exposes: Some(vec![
                fdecl::Expose::Protocol(fdecl::ExposeProtocol {
                    source: Some(fdecl::Ref::Self_(fdecl::SelfRef {})),
                    source_name: Some("fuchsia.examples.reverser.Reverser".to_string()),
                    target: Some(fdecl::Ref::Parent(fdecl::ParentRef {})),
                    target_name: Some("fuchsia.examples.reverser.Reverser".to_string()),
                    availability: Some(fdecl::Availability::Required),
                    ..Default::default()
                }),
                fdecl::Expose::Protocol(fdecl::ExposeProtocol {
                    source: Some(fdecl::Ref::Framework(fdecl::FrameworkRef {})),
                    source_name: Some("fuchsia.component.Binder".to_string()),
                    target: Some(fdecl::Ref::Parent(fdecl::ParentRef {})),
                    target_name: Some("fuchsia.component.Binder".to_string()),
                    availability: Some(fdecl::Availability::Required),
                    ..Default::default()
                }),
            ]),
            capabilities: Some(vec![fdecl::Capability::Protocol(fdecl::Protocol {
                name: Some("fuchsia.examples.reverser.Reverser".to_string()),
                source_path: Some("/svc/fuchsia.examples.reverser.Reverser".to_string()),
                ..Default::default()
            })]),
            config: Some(fdecl::ConfigSchema {
                fields: Some(vec![
                    fdecl::ConfigField {
                        key: Some("max_retries".to_string()),
                        type_: Some(fdecl::ConfigType {
                            layout: fdecl::ConfigTypeLayout::Uint32,
                            parameters: Some(vec![]),
                            constraints: vec![],
                        }),
                        ..Default::default()
                    },
                    fdecl::ConfigField {
                        key: Some("tags".to_string()),
                        type_: Some(fdecl::ConfigType {
                            layout: fdecl::ConfigTypeLayout::Vector,
                            parameters: Some(vec![fdecl::LayoutParameter::NestedType(
                                fdecl::ConfigType {
                                    layout: fdecl::ConfigTypeLayout::String,
                                    parameters: Some(vec![]),
                                    constraints: vec![fdecl::LayoutConstraint::MaxSize(64)],
                                },
                            )]),
                            constraints: vec![fdecl::LayoutConstraint::MaxSize(10)],
                        }),
                        ..Default::default()
                    },
                ]),
                checksum: Some(fdecl::ConfigChecksum::Sha256([0u8; 32])),
                value_source: Some(fdecl::ConfigValueSource::PackagePath(
                    "meta/test.cvf".to_string(),
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let bytes = fidl::persist(&component).expect("should persist fdecl::Component");
        let parsed = ComponentManifest::parse_cm_bytes(&bytes).expect("should parse .cm bytes");

        assert_eq!(parsed.used_protocols, vec!["fuchsia.logger.LogSink"]);
        assert_eq!(parsed.exposed_protocols, vec!["fuchsia.examples.reverser.Reverser"]);
        assert_eq!(parsed.config_schema.get("switch_case"), Some(&ConfigType::Boolean));
        assert_eq!(parsed.config_schema.get("max_retries"), Some(&ConfigType::Uint32));
        assert_eq!(
            parsed.config_schema.get("tags"),
            Some(&ConfigType::VectorOf(Box::new(ConfigType::String)))
        );
        assert_eq!(
            parsed.config_capabilities.get("switch_case").map(String::as_str),
            Some("fuchsia.examples.reverser.SwitchCase")
        );
        assert!(!parsed.config_capabilities.contains_key("max_retries"));
    }

    #[test]
    fn test_parse_cm_bytes_rejects_invalid_bytes() {
        let err = ComponentManifest::parse_cm_bytes(b"not a valid fidl cm binary").unwrap_err();
        assert!(err.to_string().contains("Failed to decode compiled binary .cm manifest"));
    }

    #[test]
    fn test_parse_cm_bytes_rejects_invalid_component_decl_and_ignores_non_parent_config_use() {
        // Missing required fields on UseProtocol triggers ComponentDecl::try_from error instead of panic.
        let invalid_component = fdecl::Component {
            uses: Some(vec![fdecl::Use::Protocol(fdecl::UseProtocol {
                source: None,
                source_name: None,
                target_path: None,
                ..Default::default()
            })]),
            ..Default::default()
        };
        let invalid_bytes = fidl::persist(&invalid_component).expect("should persist");
        let err = ComponentManifest::parse_cm_bytes(&invalid_bytes).unwrap_err();
        assert!(err.to_string().contains("Invalid compiled .cm manifest"));

        // UseDecl::Config from `self` (not `parent`) must not populate config_schema or config_capabilities.
        let self_config_component = fdecl::Component {
            capabilities: Some(vec![fdecl::Capability::Config(fdecl::Configuration {
                name: Some("fuchsia.example.SelfFlag".to_string()),
                value: Some(fdecl::ConfigValue::Single(fdecl::ConfigSingleValue::Bool(true))),
                ..Default::default()
            })]),
            uses: Some(vec![fdecl::Use::Config(fdecl::UseConfiguration {
                source: Some(fdecl::Ref::Self_(fdecl::SelfRef {})),
                source_name: Some("fuchsia.example.SelfFlag".to_string()),
                target_name: Some("self_flag".to_string()),
                type_: Some(fdecl::ConfigType {
                    layout: fdecl::ConfigTypeLayout::Bool,
                    parameters: Some(vec![]),
                    constraints: vec![],
                }),
                availability: Some(fdecl::Availability::Required),
                ..Default::default()
            })]),
            ..Default::default()
        };
        let self_bytes = fidl::persist(&self_config_component).expect("should persist");
        let parsed = ComponentManifest::parse_cm_bytes(&self_bytes).expect("should parse");
        assert!(!parsed.config_schema.contains_key("self_flag"));
        assert!(!parsed.config_capabilities.contains_key("self_flag"));
    }
}
