// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::constants::{ConstantTable, IncludeOptions, resolve_include_path};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

pub use crate::property_def::*;

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct PciBind {
    pub vid: Option<Value>,
    pub did: Option<Value>,
    pub class: Option<Value>,
    pub subclass: Option<Value>,
    pub interface: Option<Value>,
    pub topo: Option<Value>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct UsbBind {
    pub vid: Option<Value>,
    pub pid: Option<Value>,
    pub class: Option<Value>,
    pub subclass: Option<Value>,
    pub protocol: Option<Value>,
    pub bind_protocol: Option<String>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct AcpiBind {
    pub hid: Option<Value>,
    pub first_cid: Option<Value>,
    pub bus_type: Option<Value>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SdioBind {
    pub vid: Option<Value>,
    pub pid: Option<Value>,
    pub function: Option<Value>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct BindPrimary {
    pub node: String,
    pub compat: Option<Value>,
    pub protocol: Option<Value>,
    pub service: Option<String>,
    pub banjo: Option<String>,
    pub transport: Option<String>,
    pub pci: Option<PciBind>,
    pub usb: Option<UsbBind>,
    pub acpi: Option<AcpiBind>,
    pub sdio: Option<SdioBind>,
    pub id: Option<Value>,
    pub nand: Option<Value>,
    pub node_name: Option<Value>,
    pub match_name: Option<bool>,
    pub one_of: Option<Vec<DmlBind>>,
    pub rules: Option<HashMap<String, Value>>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct DmlBind {
    pub protocol: Option<Value>,
    pub service: Option<String>,
    pub banjo: Option<String>,
    pub transport: Option<String>,
    pub compat: Option<Value>,
    pub pci: Option<PciBind>,
    pub usb: Option<UsbBind>,
    pub acpi: Option<AcpiBind>,
    pub sdio: Option<SdioBind>,
    pub id: Option<Value>,
    pub nand: Option<Value>,
    pub node_name: Option<Value>,
    pub match_name: Option<bool>,
    pub primary: Option<BindPrimary>,
    pub one_of: Option<Vec<DmlBind>>,
    pub rules: Option<HashMap<String, Value>>,
    #[serde(alias = "name")]
    pub composite_name: Option<String>,
}

#[derive(Deserialize, Debug, Default, Clone)]
pub struct DmlProgram {
    pub driver_name: Option<String>,
    #[serde(alias = "requirements")]
    pub bind: Option<DmlBind>,
}

#[derive(Deserialize, Debug, Default)]
pub struct DmlInput {
    pub name: Option<String>,
    #[serde(default)]
    pub program: DmlProgram,
    #[serde(default)]
    #[allow(dead_code)]
    pub include: Vec<String>,
    #[serde(default)]
    pub children: Vec<DmlChild>,
    #[serde(default, alias = "offers")]
    pub offer: Vec<DmlOffer>,
    #[serde(default)]
    pub metadata_mappings: Vec<MetadataMapping>,
    #[serde(default, rename = "use")]
    pub use_entries: Vec<Value>,
    #[serde(default)]
    pub iommus: Vec<DmlIommu>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DmlArmSmmu {
    pub base_address: u64,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DmlStubIommu {}

/// Definition of an IOMMU within DML.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DmlIommu {
    pub name: String,

    /// Must be [`None`] if [`stub_iommu`](Self::stub_iommu) is [`Some`].
    pub arm_smmu: Option<DmlArmSmmu>,

    /// Must be [`None`] if [`arm_smmu`](Self::arm_smmu) is [`Some`].
    pub stub_iommu: Option<DmlStubIommu>,
}

impl DmlIommu {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        match (&self.arm_smmu, &self.stub_iommu) {
            (Some(_), None) | (None, Some(_)) => Ok(()),
            (Some(_), Some(_)) => {
                anyhow::bail!(
                    "IOMMU '{}' cannot specify both 'arm_smmu' and 'stub_iommu'",
                    self.name
                );
            }
            (None, None) => {
                anyhow::bail!(
                    "IOMMU '{}' must specify either 'arm_smmu' or 'stub_iommu'",
                    self.name
                );
            }
        }
    }
}

impl DmlInput {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        for iommu in &self.iommus {
            iommu.validate()?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct DmlStaticMetadata {
    pub id: String,
    pub data: Option<Vec<u8>>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct DmlChild {
    pub name: String,
    pub id: Option<u32>,
    pub url: Option<String>,
    pub compatible: Option<String>,
    #[serde(default)]
    pub metadata: Vec<DmlStaticMetadata>,
    pub disabled: Option<bool>,
    pub driver_host: Option<String>,
    /// Devices with a higher priority are published first. See `Device.publish_priority`.
    pub publish_priority: Option<u32>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DmlOffer {
    #[serde(default)]
    pub from: Option<String>,
    pub to: String,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub driver_config: Option<String>,
    #[serde(default)]
    pub constraints: Option<Value>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct DriverDml {
    pub name: String,
    #[serde(default, alias = "composite_name")]
    pub composite_name: Option<String>,
    #[serde(default)]
    pub include: Vec<String>,
    /// Whether the generated CML includes `inspect/client.shard.cml`. Defaults to true.
    #[serde(default = "default_true")]
    pub include_inspect: bool,
    #[serde(default)]
    pub program: Value,
    #[serde(default)]
    pub capabilities: Vec<Value>,
    #[serde(default, rename = "use")]
    pub use_entries: Vec<Value>,
    #[serde(default)]
    pub expose: Vec<Value>,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub facets: Option<Value>,
    #[serde(default)]
    pub driver_configs: Vec<DriverConfigDef>,
    #[serde(default)]
    pub service_constraints: Vec<ServiceConstraintDef>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DriverCapability {
    #[serde(rename = "service", default)]
    pub service: Option<String>,
    #[serde(default, alias = "metadata")]
    pub constraints: Option<DriverMetadataSchemaDef>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct DriverMetadataSchemaDef {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub schema: Option<Value>,
}

impl DriverMetadataSchemaDef {
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct MetadataAggregationDef {
    pub service: String,
    pub field: String,
    #[serde(default)]
    pub use_node_name: bool,
}

#[derive(Deserialize, Debug, Clone)]
pub struct MetadataMapping {
    pub metadata_id: String,
    pub aggregations: Vec<MetadataAggregationDef>,
}

// Simplified AST for JSON Schema
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Bool,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Int8,
    Int16,
    Int32,
    Int64,
    String,
    Vector(Box<Type>),
    Struct(String),
    Enum(String),
    ProviderId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub ty: Type,
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructDef {
    pub name: String,
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnumDef {
    pub name: String,
    pub variants: Vec<String>,
}

pub const DEFAULT_ROOT_STRUCT_NAME: &str = "Root";

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

pub fn to_pascal_case(s: &str) -> String {
    s.split(['_', '-']).filter(|part| !part.is_empty()).map(capitalize).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    pub id: String,
    pub enums: HashMap<String, EnumDef>,
    pub structs: HashMap<String, StructDef>,
    pub root_layout: StructDef,
}

impl Schema {
    /// Determines the name for the generated root metadata struct.
    ///
    /// Naming precedence:
    /// 1. If the schema has an explicit root name (from a JSON schema `title` or
    ///    the last dot-separated segment of `driver_config`), use that name.
    /// 2. If there is only a single schema (`total_schemas == 1`), default to
    ///    `<PascalDriverName>Metadata` (preserving backwards compatibility).
    /// 3. If there are multiple schemas and no explicit root name, fall back to
    ///    the PascalCase last dot-separated segment of the schema `id`.
    pub fn root_struct_name(&self, normalized_driver_name: &str, total_schemas: usize) -> String {
        if self.root_layout.name != DEFAULT_ROOT_STRUCT_NAME {
            self.root_layout.name.clone()
        } else if total_schemas == 1 {
            format!("{}Metadata", to_pascal_case(normalized_driver_name))
        } else {
            let last_part = self.id.rsplit('.').next().unwrap_or(normalized_driver_name);
            to_pascal_case(last_part)
        }
    }
}

fn collect_raw_dml_files(
    path: &Path,
    is_root: bool,
    opts: &IncludeOptions<'_>,
    visiting: &mut HashSet<PathBuf>,
    processed: &mut HashSet<PathBuf>,
    collected: &mut Vec<(PathBuf, Value)>,
    included_deps: &mut Vec<PathBuf>,
) -> Result<(), anyhow::Error> {
    let canonical =
        path.canonicalize().with_context(|| format!("Failed to resolve {}", path.display()))?;
    if visiting.contains(&canonical) {
        anyhow::bail!("Circular include detected: {}", canonical.display());
    }
    if processed.contains(&canonical) {
        return Ok(());
    }

    visiting.insert(canonical.clone());
    if !is_root {
        included_deps.push(path.to_path_buf());
    }

    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let raw_value: Value = serde_json5::from_reader(file)
        .with_context(|| format!("Failed to parse {}", path.display()))?;

    let includes: Vec<String> = match raw_value.as_object().and_then(|obj| obj.get("include")) {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|entry| {
                entry.as_str().map(str::to_string).ok_or_else(|| {
                    anyhow::anyhow!(
                        "'include' entries in {} must be strings, got {:?}",
                        path.display(),
                        entry
                    )
                })
            })
            .collect::<Result<_, _>>()?,
        Some(other) => {
            anyhow::bail!(
                "'include' in {} must be an array of strings, got {:?}",
                path.display(),
                other
            );
        }
    };

    for include in &includes {
        let include_path = resolve_include_path(include, path, opts)?;
        collect_raw_dml_files(
            &include_path,
            false,
            opts,
            visiting,
            processed,
            collected,
            included_deps,
        )?;
    }

    visiting.remove(&canonical);
    processed.insert(canonical);
    collected.push((path.to_path_buf(), raw_value));

    Ok(())
}

pub fn load_dml_file_root_with_includes(
    path: &Path,
    opts: &IncludeOptions<'_>,
) -> Result<(DmlInput, Vec<PathBuf>), anyhow::Error> {
    let mut table = ConstantTable::default();
    let mut visiting = HashSet::new();
    let mut processed = HashSet::new();
    let mut collected = Vec::new();
    let mut included_deps = Vec::new();
    collect_raw_dml_files(
        path,
        true,
        opts,
        &mut visiting,
        &mut processed,
        &mut collected,
        &mut included_deps,
    )?;

    // Pass 1: Merge constants from every shard and the root manifest so
    // references are order-independent across included shards.
    for (file_path, raw_val) in &mut collected {
        if let Some(obj) = raw_val.as_object_mut() {
            if let Some(constants_val) = obj.remove("constants") {
                table.merge_value(&constants_val, &file_path.display().to_string())?;
            }
        }
    }

    // Pass 2: Resolve all constant references across every collected manifest.
    for (file_path, raw_val) in &mut collected {
        table
            .resolve_board_dml(raw_val)
            .with_context(|| format!("Failed to resolve constants in {}", file_path.display()))?;
    }

    // Pass 3: Deserialize each resolved manifest and merge in DFS include order
    // (included shards first, then root).
    let mut all_children = Vec::new();
    let mut all_offers = Vec::new();
    let mut all_mappings = Vec::new();
    let mut all_use_entries = Vec::new();
    let mut all_iommus = Vec::new();

    let (root_path, root_val) = collected
        .pop()
        .ok_or_else(|| anyhow::anyhow!("Failed to load root DML file {}", path.display()))?;

    for (file_path, raw_val) in collected {
        let shard_input: DmlInput = serde_json::from_value(raw_val)
            .with_context(|| format!("Failed to parse {}", file_path.display()))?;
        shard_input.validate()?;
        all_children.extend(shard_input.children);
        all_offers.extend(shard_input.offer);
        all_mappings.extend(shard_input.metadata_mappings);
        all_use_entries.extend(shard_input.use_entries);
        all_iommus.extend(shard_input.iommus);
    }

    let mut root_input: DmlInput = serde_json::from_value(root_val)
        .with_context(|| format!("Failed to parse {}", root_path.display()))?;

    all_children.extend(root_input.children);
    all_offers.extend(root_input.offer);
    all_mappings.extend(root_input.metadata_mappings);
    all_use_entries.extend(root_input.use_entries);
    all_iommus.extend(root_input.iommus);

    root_input.children = all_children;
    root_input.offer = all_offers;
    root_input.metadata_mappings = all_mappings;
    root_input.use_entries = all_use_entries;
    root_input.iommus = all_iommus;

    root_input.validate()?;
    Ok((root_input, included_deps))
}

#[cfg(test)]
pub fn load_dml_file_root(path: &Path) -> Result<DmlInput, anyhow::Error> {
    load_dml_file_root_with_includes(path, &IncludeOptions::default()).map(|(input, _)| input)
}

pub fn load_driver_dml_with_includes(
    path: &Path,
    opts: &IncludeOptions<'_>,
) -> Result<(DriverDml, Vec<PathBuf>), anyhow::Error> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut raw_val: Value = serde_json5::from_reader(file)
        .with_context(|| format!("Failed to parse {}", path.display()))?;

    let mut table = ConstantTable::default();
    let canonical_root =
        path.canonicalize().with_context(|| format!("Failed to resolve {}", path.display()))?;
    let mut visiting = HashSet::from([canonical_root]);
    let mut processed = HashSet::new();
    let mut included_deps = Vec::new();

    if let Some(obj) = raw_val.as_object_mut() {
        if let Some(include_val) = obj.get_mut("include") {
            let Value::Array(arr) = include_val else {
                anyhow::bail!(
                    "'include' in {} must be an array of strings, got {:?}",
                    path.display(),
                    include_val
                );
            };
            let mut retained = Vec::with_capacity(arr.len());
            for entry in arr.drain(..) {
                let inc = entry.as_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "'include' entries in {} must be strings, got {:?}",
                        path.display(),
                        entry
                    )
                })?;
                if inc.ends_with(".dml") {
                    let resolved = resolve_include_path(inc, path, opts)?;
                    table.load_dml_include(
                        &resolved,
                        opts,
                        &mut visiting,
                        &mut processed,
                        &mut included_deps,
                    )?;
                } else {
                    retained.push(entry);
                }
            }
            *arr = retained;
        }
        if let Some(constants_val) = obj.remove("constants") {
            table.merge_value(&constants_val, &path.display().to_string())?;
        }
    }

    table
        .resolve_driver_dml(&mut raw_val)
        .with_context(|| format!("Failed to resolve constants in {}", path.display()))?;

    let mut driver_dml: DriverDml = serde_json::from_value(raw_val)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    for cap_val in &driver_dml.capabilities {
        if let Some(obj) = cap_val.as_object() {
            if obj.contains_key("driver_config") {
                let config_def: DriverConfigDef = serde_json::from_value(cap_val.clone())
                    .with_context(|| {
                        format!("Failed to parse driver_config capability in {}", path.display())
                    })?;
                driver_dml.driver_configs.push(config_def);
            } else if obj.contains_key("service")
                && (obj.contains_key("constraints") || obj.contains_key("defs"))
            {
                let constraint_def: ServiceConstraintDef = serde_json::from_value(cap_val.clone())
                    .with_context(|| {
                        format!(
                            "Failed to parse service constraint capability in {}",
                            path.display()
                        )
                    })?;
                driver_dml.service_constraints.push(constraint_def);
            }
        }
    }
    for config in &driver_dml.driver_configs {
        config.validate()?;
    }
    for constraint in &driver_dml.service_constraints {
        constraint.validate()?;
    }
    Ok((driver_dml, included_deps))
}

#[cfg(test)]
pub fn load_driver_dml(path: &Path) -> Result<DriverDml, anyhow::Error> {
    load_driver_dml_with_includes(path, &IncludeOptions::default()).map(|(driver, _)| driver)
}

pub fn parse_json_schema(schema_val: &Value, config_id: &str) -> Result<Schema, anyhow::Error> {
    let mut enums = HashMap::new();
    let mut structs = HashMap::new();

    if let Some(defs) = schema_val.get("definitions").and_then(|v| v.as_object()) {
        // Pass 1: Parse all enums
        for (name, def) in defs {
            if let Some(variants) = def.get("enum").and_then(|v| v.as_array()) {
                let variants: Vec<String> = variants
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .ok_or_else(|| anyhow::anyhow!("Enum variant must be string"))
                            .map(|s| s.to_string())
                    })
                    .collect::<Result<_, _>>()?;
                enums.insert(name.clone(), EnumDef { name: name.clone(), variants });
            }
        }
        // Pass 2: Parse all structs
        for (name, def) in defs {
            if def.get("type").and_then(|v| v.as_str()) == Some("object") {
                let fields = parse_properties(def, &enums)?;
                structs.insert(name.clone(), StructDef { name: name.clone(), fields });
            }
        }
    }

    if schema_val.get("type").and_then(|v| v.as_str()) != Some("object") {
        anyhow::bail!("Root schema must be of type 'object'");
    }
    let root_name = schema_val
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| DEFAULT_ROOT_STRUCT_NAME.to_string());
    let root_fields = parse_properties(schema_val, &enums)?;
    let root_layout = StructDef { name: root_name, fields: root_fields };

    Ok(Schema { id: config_id.to_string(), enums, structs, root_layout })
}

fn parse_properties(
    obj_val: &Value,
    enums: &HashMap<String, EnumDef>,
) -> Result<Vec<Field>, anyhow::Error> {
    let mut fields = Vec::new();
    let properties = obj_val
        .get("properties")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("Missing 'properties' in object definition"))?;
    let required: HashSet<String> = match obj_val.get("required") {
        Some(Value::Array(arr)) => {
            let mut required_fields = HashSet::new();
            for v in arr {
                let s = v.as_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "JSON Schema 'required' array elements must be strings: {:?}",
                        v
                    )
                })?;
                required_fields.insert(s.to_string());
            }
            required_fields
        }
        Some(_) => anyhow::bail!("JSON Schema 'required' must be an array"),
        None => HashSet::new(),
    };

    for (name, prop) in properties {
        let ty = parse_type(prop, enums)?;
        let optional = !required.contains(name);
        fields.push(Field { name: name.clone(), ty, optional });
    }
    Ok(fields)
}

fn parse_type(prop_val: &Value, enums: &HashMap<String, EnumDef>) -> Result<Type, anyhow::Error> {
    if let Some(ref_path) = prop_val.get("$ref").and_then(|v| v.as_str()) {
        let name = ref_path
            .split('/')
            .next_back()
            .ok_or_else(|| anyhow::anyhow!("Invalid $ref: {}", ref_path))?;
        if enums.contains_key(name) {
            return Ok(Type::Enum(name.to_string()));
        } else {
            return Ok(Type::Struct(name.to_string()));
        }
    }

    let type_str = prop_val
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'type' in property: {:?}", prop_val))?;

    match type_str {
        "boolean" => Ok(Type::Bool),
        "string" => Ok(Type::String),
        "integer" => {
            if let Some(fuchsia_type) = prop_val.get("fuchsia_type").and_then(|v| v.as_str()) {
                match fuchsia_type {
                    "uint8" => Ok(Type::Uint8),
                    "uint16" => Ok(Type::Uint16),
                    "uint32" => Ok(Type::Uint32),
                    "uint64" => Ok(Type::Uint64),
                    "int8" => Ok(Type::Int8),
                    "int16" => Ok(Type::Int16),
                    "int32" => Ok(Type::Int32),
                    "int64" => Ok(Type::Int64),
                    "provider_id" => Ok(Type::ProviderId),
                    _ => anyhow::bail!("Unsupported fuchsia_type: {}", fuchsia_type),
                }
            } else {
                Ok(Type::Uint32)
            }
        }
        "array" => {
            let items_val = prop_val
                .get("items")
                .ok_or_else(|| anyhow::anyhow!("Missing 'items' in array property"))?;
            let item_ty = parse_type(items_val, enums)?;
            Ok(Type::Vector(Box::new(item_ty)))
        }
        _ => anyhow::bail!("Unsupported JSON Schema type: {}", type_str),
    }
}

struct PeerSchemaInfo<'a> {
    enums: HashMap<String, EnumDef>,
    defs: Option<&'a HashMap<String, PropertyDef>>,
    root_struct_name: String,
}

fn parse_enums_from_defs(
    defs: Option<&HashMap<String, PropertyDef>>,
) -> Result<HashMap<String, EnumDef>, anyhow::Error> {
    let mut enums = HashMap::new();
    if let Some(defs) = defs {
        for (name, def) in defs {
            if let Some(variants_val) = &def.enum_values {
                if let Some(arr) = variants_val.as_array() {
                    let variants: Vec<String> = arr
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .ok_or_else(|| anyhow::anyhow!("Enum variant must be string"))
                                .map(|s| s.to_string())
                        })
                        .collect::<Result<_, _>>()?;
                    enums.insert(name.clone(), EnumDef { name: name.clone(), variants });
                }
            }
        }
    }
    Ok(enums)
}

pub fn parse_driver_schemas(driver_dml: &DriverDml) -> Result<Vec<Schema>, anyhow::Error> {
    let mut peers: HashMap<String, PeerSchemaInfo<'_>> = HashMap::new();

    for config in &driver_dml.driver_configs {
        let enums = parse_enums_from_defs(config.defs.as_ref())?;
        let last_segment = config.driver_config.rsplit('.').next().unwrap_or("");
        let pascal = to_pascal_case(last_segment);
        let root_struct_name =
            if pascal.is_empty() { DEFAULT_ROOT_STRUCT_NAME.to_string() } else { pascal };
        peers.insert(
            config.driver_config.clone(),
            PeerSchemaInfo { enums, defs: config.defs.as_ref(), root_struct_name },
        );
    }

    for constraint in &driver_dml.service_constraints {
        let enums = parse_enums_from_defs(constraint.defs.as_ref())?;
        let root_struct_name =
            to_pascal_case(constraint.service.rsplit('.').next().unwrap_or(&constraint.service));
        peers.insert(
            constraint.service.clone(),
            PeerSchemaInfo { enums, defs: constraint.defs.as_ref(), root_struct_name },
        );
    }

    let mut schemas = Vec::new();
    for config in &driver_dml.driver_configs {
        schemas.push(parse_driver_config_schema_with_peers(config, Some(&peers))?);
    }
    for constraint in &driver_dml.service_constraints {
        schemas.push(parse_service_constraint_schema_with_peers(constraint, Some(&peers))?);
    }
    Ok(schemas)
}

#[cfg(test)]
pub fn parse_driver_config_schema(config: &DriverConfigDef) -> Result<Schema, anyhow::Error> {
    parse_driver_config_schema_with_peers(config, None)
}

fn parse_driver_config_schema_with_peers(
    config: &DriverConfigDef,
    peers: Option<&HashMap<String, PeerSchemaInfo<'_>>>,
) -> Result<Schema, anyhow::Error> {
    let enums = parse_enums_from_defs(config.defs.as_ref())?;
    let mut structs = HashMap::new();

    if let Some(defs) = &config.defs {
        // Parse all structs from defs (excluding enums and bits)
        for (name, def) in defs {
            if def.enum_values.is_none() && def.property_type.as_deref() != Some("bits") {
                let fields =
                    parse_property_def_fields_with_peers(def, &enums, config.defs.as_ref(), peers)?;
                structs.insert(name.clone(), StructDef { name: name.clone(), fields });
            }
        }
    }

    let last_segment = config.driver_config.rsplit('.').next().unwrap_or("");
    let pascal = to_pascal_case(last_segment);
    let root_name = if pascal.is_empty() { DEFAULT_ROOT_STRUCT_NAME.to_string() } else { pascal };
    let mut root_fields = Vec::new();
    let required_set: HashSet<&str> = config
        .required
        .as_ref()
        .map(|r| r.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();

    let mut sorted_props: Vec<_> = config.properties.iter().collect();
    sorted_props.sort_by_key(|&(k, _)| k);
    for (name, prop) in sorted_props {
        let ty = parse_property_def_type_with_peers(prop, &enums, config.defs.as_ref(), peers)?;
        let optional = !required_set.contains(name.as_str());
        root_fields.push(Field { name: name.clone(), ty, optional });
    }

    let root_layout = StructDef { name: root_name, fields: root_fields };
    Ok(Schema { id: config.driver_config.clone(), enums, structs, root_layout })
}

fn parse_service_constraint_schema_with_peers(
    constraint: &ServiceConstraintDef,
    peers: Option<&HashMap<String, PeerSchemaInfo<'_>>>,
) -> Result<Schema, anyhow::Error> {
    let enums = parse_enums_from_defs(constraint.defs.as_ref())?;
    let mut structs = HashMap::new();

    if let Some(defs) = &constraint.defs {
        // Parse all structs from defs (excluding enums and bits)
        for (name, def) in defs {
            if def.enum_values.is_none() && def.property_type.as_deref() != Some("bits") {
                let fields = parse_property_def_fields_with_peers(
                    def,
                    &enums,
                    constraint.defs.as_ref(),
                    peers,
                )?;
                structs.insert(name.clone(), StructDef { name: name.clone(), fields });
            }
        }
    }

    let root_name = DEFAULT_ROOT_STRUCT_NAME.to_string();
    let mut root_fields = Vec::new();
    let required_set: HashSet<&str> = constraint
        .required
        .as_ref()
        .map(|r| r.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();

    let mut sorted_props: Vec<_> = constraint.constraints.iter().collect();
    sorted_props.sort_by_key(|&(k, _)| k);
    for (name, prop) in sorted_props {
        let ty = parse_property_def_type_with_peers(prop, &enums, constraint.defs.as_ref(), peers)?;
        let optional = !required_set.contains(name.as_str());
        root_fields.push(Field { name: name.clone(), ty, optional });
    }

    let root_layout = StructDef { name: root_name, fields: root_fields };
    Ok(Schema { id: constraint.service.clone(), enums, structs, root_layout })
}

fn parse_property_def_fields_with_peers(
    def: &PropertyDef,
    enums: &HashMap<String, EnumDef>,
    defs: Option<&HashMap<String, PropertyDef>>,
    peers: Option<&HashMap<String, PeerSchemaInfo<'_>>>,
) -> Result<Vec<Field>, anyhow::Error> {
    let mut fields = Vec::new();
    let required_set: HashSet<&str> =
        def.required.as_ref().map(|r| r.iter().map(|s| s.as_str()).collect()).unwrap_or_default();

    if let Some(props) = &def.properties {
        let mut sorted_props: Vec<_> = props.iter().collect();
        sorted_props.sort_by_key(|&(k, _)| k);
        for (name, prop) in sorted_props {
            let ty = parse_property_def_type_with_peers(prop, enums, defs, peers)?;
            let optional = !required_set.contains(name.as_str());
            fields.push(Field { name: name.clone(), ty, optional });
        }
    }
    Ok(fields)
}

fn resolve_bits_type(def: &PropertyDef) -> Type {
    match def.underlying_type.as_deref() {
        Some("uint8") => Type::Uint8,
        Some("uint16") => Type::Uint16,
        Some("uint64") => Type::Uint64,
        _ => Type::Uint32,
    }
}

fn parse_property_def_type_with_peers(
    prop: &PropertyDef,
    enums: &HashMap<String, EnumDef>,
    defs: Option<&HashMap<String, PropertyDef>>,
    peers: Option<&HashMap<String, PeerSchemaInfo<'_>>>,
) -> Result<Type, anyhow::Error> {
    if let Some(ref_path) = &prop.reference {
        if let Some(peers) = peers {
            let trimmed = ref_path.trim_start_matches('#').trim_start_matches('/');
            if let Some(peer) = peers.get(trimmed) {
                return Ok(Type::Struct(peer.root_struct_name.clone()));
            }
            if let Some((schema_id, rest)) = trimmed.split_once('/') {
                if let Some(peer) = peers.get(schema_id) {
                    if rest.is_empty() || rest == "constraints" || rest == "properties" {
                        return Ok(Type::Struct(peer.root_struct_name.clone()));
                    }
                    let target_name = rest
                        .split('/')
                        .next_back()
                        .ok_or_else(|| anyhow::anyhow!("Invalid ref: {}", ref_path))?;
                    if peer.enums.contains_key(target_name) {
                        return Ok(Type::Enum(target_name.to_string()));
                    } else if let Some(target_def) = peer.defs.and_then(|d| d.get(target_name)) {
                        if target_def.property_type.as_deref() == Some("bits") {
                            return Ok(resolve_bits_type(target_def));
                        } else {
                            return Ok(Type::Struct(target_name.to_string()));
                        }
                    } else {
                        anyhow::bail!(
                            "Referenced definition '{}' not found in schema '{}'",
                            target_name,
                            schema_id
                        );
                    }
                }
            }
        }

        let name = ref_path
            .split('/')
            .next_back()
            .ok_or_else(|| anyhow::anyhow!("Invalid ref: {}", ref_path))?;
        if enums.contains_key(name) {
            return Ok(Type::Enum(name.to_string()));
        } else if let Some(target_def) = defs.and_then(|d| d.get(name)) {
            if target_def.property_type.as_deref() == Some("bits") {
                return Ok(resolve_bits_type(target_def));
            } else {
                return Ok(Type::Struct(name.to_string()));
            }
        } else {
            return Ok(Type::Struct(name.to_string()));
        }
    }

    let type_str = prop
        .property_type
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Missing 'type' in property definition: {:?}", prop))?;

    match type_str {
        "bool" => Ok(Type::Bool),
        "string" => Ok(Type::String),
        "uint8" => Ok(Type::Uint8),
        "uint16" => Ok(Type::Uint16),
        "uint32" => Ok(Type::Uint32),
        "uint64" => Ok(Type::Uint64),
        "int8" => Ok(Type::Int8),
        "int16" => Ok(Type::Int16),
        "int32" => Ok(Type::Int32),
        "int64" => Ok(Type::Int64),
        "provider_id" => Ok(Type::ProviderId),
        "bits" => Ok(resolve_bits_type(prop)),
        "vector" => {
            let elem = prop
                .element
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Missing 'element' in vector property"))?;
            let item_ty = parse_property_def_type_with_peers(elem, enums, defs, peers)?;
            Ok(Type::Vector(Box::new(item_ty)))
        }
        "object" => Ok(Type::Struct("object".to_string())),
        _ => anyhow::bail!("Unsupported property type: {}", type_str),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_circular_include_error() {
        let temp_dir = std::env::temp_dir().join("test_temp_circular");
        fs::create_dir_all(&temp_dir).unwrap();

        let file1 = temp_dir.join("a.dml");
        let file2 = temp_dir.join("b.dml");

        // a.dml includes b.dml
        fs::write(&file1, r#"{"include": ["b.dml"]}"#).unwrap();
        // b.dml includes a.dml
        fs::write(&file2, r#"{"include": ["a.dml"]}"#).unwrap();

        let res = load_dml_file_root(&file1);

        // Clean up
        let _ = fs::remove_file(&file1);
        let _ = fs::remove_file(&file2);
        let _ = fs::remove_dir(&temp_dir);

        assert!(res.is_err());
        let err_msg = format!("{}", res.err().unwrap());
        assert!(
            err_msg.contains("Circular include detected"),
            "Expected circular include error, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_diamond_include_success() {
        let temp_dir = std::env::temp_dir().join("test_temp_diamond");
        fs::create_dir_all(&temp_dir).unwrap();

        let file_a = temp_dir.join("a.dml");
        let file_b = temp_dir.join("b.dml");
        let file_c = temp_dir.join("c.dml");
        let file_d = temp_dir.join("d.dml");

        // d.dml has some children
        fs::write(&file_d, r#"{"children": [{"name": "child_d"}]}"#).unwrap();
        // b.dml includes d.dml
        fs::write(&file_b, r#"{"include": ["d.dml"]}"#).unwrap();
        // c.dml includes d.dml
        fs::write(&file_c, r#"{"include": ["d.dml"]}"#).unwrap();
        // a.dml includes b.dml and c.dml
        fs::write(&file_a, r#"{"include": ["b.dml", "c.dml"]}"#).unwrap();

        let res = load_dml_file_root(&file_a);

        // Clean up
        let _ = fs::remove_file(&file_a);
        let _ = fs::remove_file(&file_b);
        let _ = fs::remove_file(&file_c);
        let _ = fs::remove_file(&file_d);
        let _ = fs::remove_dir(&temp_dir);

        assert!(res.is_ok());
        let input = res.unwrap();
        // child_d should be included exactly once because of the processed cache
        let child_names: Vec<String> = input.children.iter().map(|c| c.name.clone()).collect();
        assert_eq!(child_names, vec!["child_d"]);
    }

    #[test]
    fn test_dml_schema_is_valid_json() {
        let schema_str = include_str!("../dml.schema.json");
        let parsed: Result<serde_json::Value, _> = serde_json::from_str(schema_str);
        assert!(parsed.is_ok(), "dml.schema.json is not valid JSON: {:?}", parsed.err());
        let val = parsed.unwrap();
        assert_eq!(
            val.get("$schema").and_then(|v| v.as_str()),
            Some("http://json-schema.org/draft-07/schema#")
        );
        let props = val
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("missing properties in schema");
        assert!(
            props.contains_key("constants"),
            "Missing top-level 'constants' in dml.schema.json"
        );
        let defs = val
            .get("definitions")
            .and_then(|v| v.as_object())
            .expect("missing definitions in schema");
        for key in [
            "ConstantValue",
            "ConstantMap",
            "PciBind",
            "UsbBind",
            "AcpiBind",
            "SdioBind",
            "DmlBind",
            "BindPrimary",
            "Program",
            "UseEntry",
            "BoardChild",
            "BoardOffer",
            "MetadataMapping",
        ] {
            assert!(defs.contains_key(key), "Missing key definition '{}' in dml.schema.json", key);
        }
    }
    #[test]
    fn test_board_dml_offer_and_offers_alias() {
        let json_offer = r##"{
            "offer": [
                {
                    "from": "parent",
                    "to": "#child",
                    "service": "fuchsia.hardware.gpio.Service"
                }
            ]
        }"##;
        let parsed_offer: DmlInput = serde_json5::from_str(json_offer).unwrap();
        assert_eq!(parsed_offer.offer.len(), 1);
        assert_eq!(parsed_offer.offer[0].to, "#child");

        let json_offers = r##"{
            "offers": [
                {
                    "from": "parent",
                    "to": "#child2",
                    "service": "fuchsia.hardware.gpio.Service"
                }
            ]
        }"##;
        let parsed_offers: DmlInput = serde_json5::from_str(json_offers).unwrap();
        assert_eq!(parsed_offers.offer.len(), 1);
        assert_eq!(parsed_offers.offer[0].to, "#child2");
    }

    #[test]
    fn test_board_dml_include_offer_merging() {
        let temp_dir = std::env::temp_dir().join("test_temp_offer_merging");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let shard_offer = temp_dir.join("shard_offer.dml");
        let shard_offers = temp_dir.join("shard_offers.dml");
        let root_file = temp_dir.join("root.dml");

        // shard_offer.dml uses modern "offer"
        fs::write(
            &shard_offer,
            r##"{
                "offer": [
                    {
                        "from": "parent",
                        "to": "#child1",
                        "service": "fuchsia.hardware.gpio.Service"
                    }
                ]
            }"##,
        )
        .unwrap();

        // shard_offers.dml uses legacy "offers"
        fs::write(
            &shard_offers,
            r##"{
                "offers": [
                    {
                        "from": "parent",
                        "to": "#child2",
                        "service": "fuchsia.hardware.i2c.Service"
                    }
                ]
            }"##,
        )
        .unwrap();

        // root.dml includes both shards and defines its own "offer"
        fs::write(
            &root_file,
            r##"{
                "include": ["shard_offer.dml", "shard_offers.dml"],
                "offer": [
                    {
                        "from": "parent",
                        "to": "#child3",
                        "service": "fuchsia.hardware.clock.Service"
                    }
                ]
            }"##,
        )
        .unwrap();

        let res = load_dml_file_root(&root_file);

        // Clean up
        let _ = fs::remove_file(&shard_offer);
        let _ = fs::remove_file(&shard_offers);
        let _ = fs::remove_file(&root_file);
        let _ = fs::remove_dir(&temp_dir);

        assert!(res.is_ok(), "Failed to load root file with included offers: {:?}", res.err());
        let input = res.unwrap();
        assert_eq!(input.offer.len(), 3);
        assert_eq!(input.offer[0].to, "#child1");
        assert_eq!(input.offer[1].to, "#child2");
        assert_eq!(input.offer[2].to, "#child3");
    }

    #[test]
    fn test_parse_config_offer() {
        let sample = r##"{
  offers: [
    {
      driver_config: "fuchsia.buttons.GpioButtonsMetadata",
      from: "#gpio-controller-ff634400",
      to: "#gpio-buttons",
      buttons: [
        {
          gpio_a_index: 0,
          id: "POWER"
        }
      ]
    }
  ]
}"##;
        let input: DmlInput = serde_json5::from_str(sample).expect("Failed to parse config offer");
        assert_eq!(input.offer.len(), 1);
        let offer = &input.offer[0];
        assert_eq!(offer.driver_config.as_deref(), Some("fuchsia.buttons.GpioButtonsMetadata"));
        assert_eq!(offer.from.as_deref(), Some("#gpio-controller-ff634400"));
        assert_eq!(offer.to, "#gpio-buttons");
        assert!(offer.extra.contains_key("buttons"));
    }

    #[test]
    fn test_parse_offer_missing_to_fails() {
        let sample = r##"{
  offers: [
    {
      service: "fuchsia.hardware.gpio.Service",
      from: "#gpio-controller"
    }
  ]
}"##;
        let res: Result<DmlInput, _> = serde_json5::from_str(sample);
        assert!(res.is_err(), "Expected parsing to fail when 'to' field is missing from offer");
    }

    #[test]
    fn test_parse_buttons_driver_dml() {
        let sample = r##"{
  name: "buttons",
  capabilities: [
    {
      service: "fuchsia.hardware.buttons.Service",
    },
    {
      driver_config: "fuchsia.buttons.GpioButtonsMetadata",
      defs: {
        DirectGpioButton: {
          type: "object",
          properties: {},
        },
        MatrixGpioButton: {
          type: "object",
          properties: {
            gpio_b_index: {
              type: "uint8",
            },
          },
        },
        GpioButtonType: {
          type: "object",
          properties: {
            direct: {
              ref: "#/DirectGpioButton",
            },
            matrix: {
              ref: "#/MatrixGpioButton",
            },
          },
          oneOf: [
            [
              "direct",
              "matrix",
            ],
          ],
        },
        GpioButtonId: {
          type: "string",
          enum: [
            "VOLUME_UP",
            "VOLUME_DOWN",
            "FDR",
            "MIC_MUTE",
            "PLAY_PAUSE",
            "KEY_A",
            "KEY_M",
            "CAM_MUTE",
            "MIC_AND_CAM_MUTE",
            "FUNCTION",
            "POWER",
          ],
        },
        InterruptGpio: {
          type: "object",
          properties: {},
        },
        MatrixOutputGpio: {
          type: "object",
          properties: {
            output_value: {
              type: "uint8",
            },
          },
        },
        PollGpio: {
          type: "object",
          properties: {
            period: {
              type: "int64",
            },
          },
        },
        GpioType: {
          type: "object",
          properties: {
            interrupt: {
              ref: "#/InterruptGpio",
            },
            matrix_output: {
              ref: "#/MatrixOutputGpio",
            },
            poll: {
              ref: "#/PollGpio",
            },
          },
        },
        GpioFlag: {
          type: "bits",
          underlying_type: "uint32",
          bits: {
            INVERTED: 0x80,
          },
        },
        GpioButtonConfig: {
          type: "object",
          properties: {
            type: {
              ref: "#/GpioButtonType",
            },
            gpio_a_index: {
              type: "uint8",
            },
            gpio_delay: {
              type: "int64",
            },
            id: {
              ref: "#/GpioButtonId",
            },
          },
        },
        GpioConfig: {
          type: "object",
          properties: {
            type: {
              ref: "#/GpioType",
            },
            flags: {
              ref: "#/GpioFlag",
            },
          },
        },
      },
      properties: {
        buttons: {
          type: "vector",
          element: {
            ref: "#/GpioButtonConfig",
          },
          max_count: 1000,
        },
        gpios: {
          type: "vector",
          element: {
            ref: "#/GpioConfig",
          },
          max_count: 1000,
        },
      },
    },
  ],
}"##;

        let temp_dir = std::env::temp_dir().join("test_temp_buttons_dml");
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("buttons.dml");
        fs::write(&file_path, sample).unwrap();

        let driver_dml = load_driver_dml(&file_path).expect("Failed to parse buttons driver DML");
        assert_eq!(driver_dml.driver_configs.len(), 1);
        assert_eq!(
            driver_dml.driver_configs[0].driver_config,
            "fuchsia.buttons.GpioButtonsMetadata"
        );
        for config in &driver_dml.driver_configs {
            assert!(config.validate().is_ok());
        }

        let _ = fs::remove_file(&file_path);
        let _ = fs::remove_dir(&temp_dir);
    }

    #[test]
    fn test_load_driver_dml_invalid_schema() {
        let invalid_config_sample = r#"{
  name: "invalid_config_driver",
  capabilities: [
    {
      driver_config: 12345, // invalid type for driver_config (should be string)
      properties: {},
    },
  ],
}"#;

        let temp_dir = std::env::temp_dir().join("test_temp_invalid_dml");
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("invalid.dml");
        fs::write(&file_path, invalid_config_sample).unwrap();

        let res = load_driver_dml(&file_path);
        assert!(res.is_err());
        let err_msg = format!("{:#}", res.unwrap_err());
        assert!(err_msg.contains("Failed to parse driver_config capability"));

        let invalid_service_sample = r#"{
  name: "invalid_service_driver",
  capabilities: [
    {
      service: 12345, // invalid type for service (should be string)
      constraints: {},
    },
  ],
}"#;
        fs::write(&file_path, invalid_service_sample).unwrap();

        let res = load_driver_dml(&file_path);
        assert!(res.is_err());
        let err_msg = format!("{:#}", res.unwrap_err());
        assert!(err_msg.contains("Failed to parse service constraint capability"));

        let _ = fs::remove_file(&file_path);
        let _ = fs::remove_dir(&temp_dir);
    }

    #[test]
    fn test_dml_child_disabled() {
        let child_none = DmlChild {
            name: "test".to_string(),
            id: None,
            url: None,
            compatible: None,
            metadata: vec![],
            disabled: None,
            driver_host: None,
            publish_priority: None,
        };
        assert_eq!(child_none.disabled, None);
        assert_eq!(child_none.driver_host, None);
        assert_eq!(child_none.publish_priority, None);

        let child_disabled = DmlChild { disabled: Some(true), ..child_none.clone() };
        assert_eq!(child_disabled.disabled, Some(true));

        let child_enabled = DmlChild { disabled: Some(false), ..child_none.clone() };
        assert_eq!(child_enabled.disabled, Some(false));

        // Test serde deserialization with JSON5 / JSON
        let parsed_disabled: DmlChild = serde_json5::from_str(
            r##"{
                name: "parsed_child",
                disabled: true,
                driver_host: "#gpio",
                publish_priority: 10
            }"##,
        )
        .unwrap();
        assert_eq!(parsed_disabled.disabled, Some(true));
        assert_eq!(parsed_disabled.driver_host.as_deref(), Some("#gpio"));
        assert_eq!(parsed_disabled.publish_priority, Some(10));

        let parsed_enabled: DmlChild = serde_json5::from_str(
            r#"{
                name: "parsed_enabled",
                disabled: false
            }"#,
        )
        .unwrap();
        assert_eq!(parsed_enabled.disabled, Some(false));
    }

    #[test]
    fn test_to_pascal_case() {
        assert_eq!(to_pascal_case("dw_spi"), "DwSpi");
        assert_eq!(to_pascal_case("my-hyphenated-driver"), "MyHyphenatedDriver");
        assert_eq!(to_pascal_case("SpiBusMetadata"), "SpiBusMetadata");
        assert_eq!(to_pascal_case("aml_meson_power"), "AmlMesonPower");
        assert_eq!(to_pascal_case("mixed-snake_andCamel"), "MixedSnakeAndCamel");
        assert_eq!(to_pascal_case("__leading--and__trailing--"), "LeadingAndTrailing");
        assert_eq!(to_pascal_case(""), "");
        assert_eq!(to_pascal_case("___---"), "");
    }

    #[test]
    fn test_parse_driver_config_schema_root_struct_name() {
        // Single-schema and multi-schema driver_config should use the PascalCase last segment.
        let spi_config = DriverConfigDef {
            driver_config: "fuchsia.hardware.spi.businfo.SpiBusMetadata".to_string(),
            ..Default::default()
        };
        let spi_schema = parse_driver_config_schema(&spi_config).unwrap();
        assert_eq!(spi_schema.root_layout.name, "SpiBusMetadata");
        assert_eq!(spi_schema.root_struct_name("dw_spi", 1), "SpiBusMetadata");
        assert_eq!(spi_schema.root_struct_name("dw_spi", 2), "SpiBusMetadata");

        // Snake-case driver_config segment is converted to PascalCase.
        let snake_config = DriverConfigDef {
            driver_config: "fuchsia.test.my_driver_config".to_string(),
            ..Default::default()
        };
        let snake_schema = parse_driver_config_schema(&snake_config).unwrap();
        assert_eq!(snake_schema.root_layout.name, "MyDriverConfig");
        assert_eq!(snake_schema.root_struct_name("my_driver", 1), "MyDriverConfig");
        assert_eq!(snake_schema.root_struct_name("my_driver", 2), "MyDriverConfig");

        // Empty driver_config falls back to DEFAULT_ROOT_STRUCT_NAME, then driver name / id.
        let empty_config = DriverConfigDef { driver_config: String::new(), ..Default::default() };
        let empty_schema = parse_driver_config_schema(&empty_config).unwrap();
        assert_eq!(empty_schema.root_layout.name, DEFAULT_ROOT_STRUCT_NAME);
        assert_eq!(empty_schema.root_struct_name("dw_spi", 1), "DwSpiMetadata");
        assert_eq!(
            empty_schema.root_struct_name("my-hyphenated-driver", 1),
            "MyHyphenatedDriverMetadata"
        );

        // Multi-schema fallback without explicit root name uses PascalCase last segment of id.
        let multi_fallback_schema = Schema {
            id: "fuchsia.test.some_metadata".to_string(),
            enums: HashMap::new(),
            structs: HashMap::new(),
            root_layout: StructDef { name: DEFAULT_ROOT_STRUCT_NAME.to_string(), fields: vec![] },
        };
        assert_eq!(multi_fallback_schema.root_struct_name("dw_spi", 2), "SomeMetadata");
        assert_eq!(multi_fallback_schema.root_struct_name("dw_spi", 1), "DwSpiMetadata");
    }

    #[test]
    fn test_parse_driver_schemas_cross_schema_refs() {
        let sample = r##"{
  name: "gpio",
  capabilities: [
    {
      service: "fuchsia.hardware.gpio.Service",
      defs: {
        Pull: {
          type: "string",
          enum: [ "Down", "None", "Up" ],
        },
      },
      constraints: {
        pin: { type: "uint32" },
        pull: { ref: "#/defs/Pull" },
      },
      required: [ "pin" ],
    },
    {
      service: "fuchsia.hardware.pin.PinStatesService",
      defs: {
        PinState: {
          type: "object",
          properties: {
            name: { type: "string", max_size: 64 },
            pull: { ref: "fuchsia.hardware.gpio.Service/defs/Pull" },
          },
          required: [ "name" ],
        },
      },
      constraints: {
        name: { type: "string", max_size: 64 },
        states: {
          type: "vector",
          max_count: "MAX",
          element: { ref: "#/defs/PinState" },
        },
      },
    },
    {
      driver_config: "fuchsia.hardware.pinimpl.Metadata",
      properties: {
        controller_id: { type: "provider_id" },
        pins: {
          type: "vector",
          max_count: "MAX",
          element: { ref: "fuchsia.hardware.gpio.Service/constraints" },
        },
        device_pin_states: {
          type: "vector",
          max_count: "MAX",
          element: { ref: "fuchsia.hardware.pin.PinStatesService/constraints" },
        },
      },
    },
  ],
}"##;

        let temp_dir = std::env::temp_dir().join("test_temp_cross_schema_refs");
        fs::create_dir_all(&temp_dir).unwrap();
        let file_path = temp_dir.join("gpio.dml");
        fs::write(&file_path, sample).unwrap();

        let driver_dml = load_driver_dml(&file_path).unwrap();

        let schemas = parse_driver_schemas(&driver_dml).unwrap();
        assert_eq!(schemas.len(), 3);

        let metadata_schema =
            schemas.iter().find(|s| s.id == "fuchsia.hardware.pinimpl.Metadata").unwrap();
        assert!(metadata_schema.root_layout.fields.contains(&Field {
            name: "controller_id".to_string(),
            ty: Type::ProviderId,
            optional: true,
        }));
        assert!(metadata_schema.root_layout.fields.contains(&Field {
            name: "pins".to_string(),
            ty: Type::Vector(Box::new(Type::Struct("Service".to_string()))),
            optional: true,
        }));
        assert!(metadata_schema.root_layout.fields.contains(&Field {
            name: "device_pin_states".to_string(),
            ty: Type::Vector(Box::new(Type::Struct("PinStatesService".to_string()))),
            optional: true,
        }));

        let _ = fs::remove_file(&file_path);
        let _ = fs::remove_dir(&temp_dir);
    }

    #[test]
    fn test_board_dml_cross_shard_constants_order_independent() {
        let temp_dir = std::env::temp_dir().join("test_temp_cross_shard_constants");
        let _ = fs::remove_dir_all(&temp_dir);
        let root_dir = temp_dir.join("repo");
        let sdk_lib_dir = root_dir.join("sdk/lib");
        let board_dir = root_dir.join("board/meta");
        fs::create_dir_all(sdk_lib_dir.join("driver/dml")).unwrap();
        fs::create_dir_all(root_dir.join("shared")).unwrap();
        fs::create_dir_all(&board_dir).unwrap();

        let consumer_shard = board_dir.join("a_consumer.shard.dml");
        let clock_shard = board_dir.join("z_clock.shard.dml");
        let sdk_constants = sdk_lib_dir.join("driver/dml/board.constants.dml");
        let rooted_constants = root_dir.join("shared/extra.constants.dml");
        let root_file = board_dir.join("board.dml");

        // Included first, referencing constants from z_clock.shard.dml,
        // an --includepath file, and a '//'-prefixed --includeroot file.
        fs::write(
            &consumer_shard,
            r##"{
                include: [
                    "driver/dml/board.constants.dml",
                    "//shared/extra.constants.dml",
                ],
                offer: [
                    {
                        from: "#clock-controller",
                        to: "#audio-device",
                        service: "fuchsia.hardware.clock.Service",
                        name: "audio-clk",
                        constraints: {
                            clock_id: "g12b_clk.AUDIO",
                            shared_pin: "board.SHARED_PIN",
                            extra_id: "extra.ID",
                        },
                    },
                ],
            }"##,
        )
        .unwrap();

        fs::write(
            &clock_shard,
            r##"{
                constants: {
                    g12b_clk: {
                        AUDIO: 0x1000b,
                    },
                },
                children: [
                    { name: "clock-controller" },
                    { name: "audio-device" },
                ],
            }"##,
        )
        .unwrap();

        fs::write(
            &sdk_constants,
            r##"{
                constants: {
                    board: {
                        SHARED_PIN: 42,
                    },
                },
            }"##,
        )
        .unwrap();

        fs::write(
            &rooted_constants,
            r##"{
                constants: {
                    extra: {
                        ID: 7,
                    },
                },
            }"##,
        )
        .unwrap();

        fs::write(
            &root_file,
            r##"{
                name: "test_board",
                include: [
                    "a_consumer.shard.dml",
                    "z_clock.shard.dml",
                ],
            }"##,
        )
        .unwrap();

        let includepath = vec![sdk_lib_dir];
        let opts = IncludeOptions { includeroot: Some(&root_dir), includepath: &includepath };
        let (input, deps) = load_dml_file_root_with_includes(&root_file, &opts).unwrap();
        assert_eq!(input.offer.len(), 1);
        let constraints = input.offer[0].constraints.as_ref().unwrap();
        assert_eq!(constraints["clock_id"], serde_json::json!(65547));
        assert_eq!(constraints["shared_pin"], serde_json::json!(42));
        assert_eq!(constraints["extra_id"], serde_json::json!(7));
        assert_eq!(deps, vec![consumer_shard, sdk_constants, rooted_constants, clock_shard]);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_driver_dml_includes_and_cml_stripping() {
        let temp_dir = std::env::temp_dir().join("test_temp_driver_dml_includes");
        let _ = fs::remove_dir_all(&temp_dir);
        let root_dir = temp_dir.join("repo");
        let sdk_lib_dir = root_dir.join("sdk/lib");
        let driver_meta = root_dir.join("src/driver/meta");
        fs::create_dir_all(sdk_lib_dir.join("driver/dml")).unwrap();
        fs::create_dir_all(root_dir.join("shared")).unwrap();
        fs::create_dir_all(&driver_meta).unwrap();

        let common_path = driver_meta.join("common.constants.dml");
        let local_path = driver_meta.join("local.constants.dml");
        let sdk_pci = sdk_lib_dir.join("driver/dml/pci.constants.dml");
        let rooted_usb = root_dir.join("shared/usb.constants.dml");
        let driver_path = driver_meta.join("driver.dml");

        fs::write(&common_path, r#"{ constants: { common: { REV: 3 } } }"#).unwrap();
        fs::write(
            &local_path,
            r#"{ include: [ "common.constants.dml" ], constants: { LOCAL_DID: 0x1234 } }"#,
        )
        .unwrap();
        fs::write(&sdk_pci, r#"{ constants: { pci: { VID: { INTEL: 0x8086 } } } }"#).unwrap();
        fs::write(&rooted_usb, r#"{ constants: { usb: { VID: { GOOGLE: 0x18d1 } } } }"#).unwrap();
        fs::write(
            &driver_path,
            r#"{
                name: "test_driver",
                include: [
                    "driver/dml/pci.constants.dml",
                    "//shared/usb.constants.dml",
                    "local.constants.dml",
                    "common.constants.dml",
                    "driver_component/driver.shard.cml",
                ],
                program: {
                    bind: {
                        pci: {
                            vid: "pci.VID.INTEL",
                            did: "LOCAL_DID",
                            revision: "common.REV",
                        },
                        usb: {
                            vid: "usb.VID.GOOGLE",
                        },
                    },
                },
            }"#,
        )
        .unwrap();

        let includepath = vec![sdk_lib_dir];
        let opts = IncludeOptions { includeroot: Some(&root_dir), includepath: &includepath };
        let (driver, deps) = load_driver_dml_with_includes(&driver_path, &opts).unwrap();

        // Only non-.dml entries remain in driver.include for CML generation.
        assert_eq!(driver.include, vec!["driver_component/driver.shard.cml"]);
        assert_eq!(deps, vec![sdk_pci, rooted_usb, local_path, common_path]);
        assert_eq!(driver.program["bind"]["pci"]["vid"], serde_json::json!(0x8086));
        assert_eq!(driver.program["bind"]["pci"]["did"], serde_json::json!(0x1234));
        assert_eq!(driver.program["bind"]["pci"]["revision"], serde_json::json!(3));
        assert_eq!(driver.program["bind"]["usb"]["vid"], serde_json::json!(0x18d1));

        // Self-including driver DML fails with a circular include error.
        let self_inc = driver_meta.join("self_inc.dml");
        fs::write(&self_inc, r#"{ name: "self_inc", include: [ "self_inc.dml" ] }"#).unwrap();
        let err = load_driver_dml_with_includes(&self_inc, &opts).unwrap_err().to_string();
        assert!(err.contains("Circular include detected"), "Unexpected error: {err}");

        // Invalid include type / entry in driver DML fails cleanly.
        let bad_inc = driver_meta.join("bad_inc.dml");
        fs::write(&bad_inc, r#"{ name: "bad", include: "not_array.dml" }"#).unwrap();
        let err = load_driver_dml_with_includes(&bad_inc, &opts).unwrap_err().to_string();
        assert!(err.contains("must be an array of strings"), "Unexpected error: {err}");

        let bad_entry = driver_meta.join("bad_entry.dml");
        fs::write(&bad_entry, r#"{ name: "bad", include: [42] }"#).unwrap();
        let err = load_driver_dml_with_includes(&bad_entry, &opts).unwrap_err().to_string();
        assert!(err.contains("must be strings"), "Unexpected error: {err}");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_board_dml_invalid_include_type_errors() {
        let temp_dir = std::env::temp_dir().join("test_temp_invalid_include_type");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let bad_include = temp_dir.join("bad_include.dml");
        fs::write(&bad_include, r#"{ include: "not_an_array.dml" }"#).unwrap();
        let err = load_dml_file_root(&bad_include).unwrap_err().to_string();
        assert!(err.contains("must be an array of strings"), "Unexpected error: {err}");

        let bad_entry = temp_dir.join("bad_entry.dml");
        fs::write(&bad_entry, r#"{ include: [123] }"#).unwrap();
        let err = load_dml_file_root(&bad_entry).unwrap_err().to_string();
        assert!(err.contains("must be strings"), "Unexpected error: {err}");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
