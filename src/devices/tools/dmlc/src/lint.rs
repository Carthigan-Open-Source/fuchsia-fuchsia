// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::LintArgs;
use crate::json5_span::{Json5SpanIndex, PathSeg, Span};
use anyhow::Context;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

const COMPAT_SHARD_WITH_PREFIX: &str = "//sdk/lib/driver/compat/compat.shard.cml";
const COMPAT_SHARD_NO_PREFIX: &str = "sdk/lib/driver/compat/compat.shard.cml";
const COMPAT_BINARY: &str = "driver/compat.so";
const INSPECT_SHARD: &str = "inspect/client.shard.cml";
const SYSLOG_SHARD: &str = "syslog/client.shard.cml";
const DRIVER_SHARD: &str = "driver_component/driver.shard.cml";
const PDEV_SHARD: &str = "driver/platform-device.shard.cml";
const PDEV_SHARD_EXEMPT_PATH: &str = "build/bazel/rules/drivers/tests/meta/test-pdev-driver.dml";
const PDEV_SERVICE: &str = "fuchsia.hardware.platform.device.Service";

/// Valid top-level fields on `DriverDml` in `src/devices/tools/dmlc/src/parser.rs`
/// (plus `"constants"`, which is extracted before deserialization).
const DRIVER_TOP_LEVEL_FIELDS: &[&str] = &[
    "name",
    "composite_name",
    "include",
    "constants",
    "include_inspect",
    "program",
    "capabilities",
    "use",
    "expose",
    "facets",
];

/// Valid top-level fields on `ConstantsShard` in `src/devices/tools/dmlc/src/constants.rs`.
const CONSTANTS_TOP_LEVEL_FIELDS: &[&str] = &["include", "constants"];

/// Valid top-level fields on `DmlInput` in `src/devices/tools/dmlc/src/parser.rs`
/// (plus `"constants"`, which is extracted before deserialization).
const BOARD_TOP_LEVEL_FIELDS: &[&str] = &[
    "name",
    "program",
    "include",
    "constants",
    "children",
    "offer",
    "metadata_mappings",
    "use",
    "iommus",
];

/// Valid fields on `DmlChild` in `src/devices/tools/dmlc/src/parser.rs`.
const BOARD_CHILD_FIELDS: &[&str] =
    &["name", "id", "url", "compatible", "metadata", "disabled", "driver_host", "publish_priority"];

/// Valid fields on `DmlIommu` in `src/devices/tools/dmlc/src/parser.rs`.
const BOARD_IOMMU_FIELDS: &[&str] = &["name", "arm_smmu", "stub_iommu"];

/// Valid fields on `DmlBind` in `src/devices/tools/dmlc/src/parser.rs`.
const BIND_FIELDS: &[&str] =
    &["protocol", "service", "compat", "pci", "usb", "acpi", "node_name", "one_of", "rules"];

/// Valid fields on bus shorthand structs in `src/devices/tools/dmlc/src/parser.rs`.
const PCI_BIND_FIELDS: &[&str] = &["vid", "did", "class", "subclass", "interface"];
const USB_BIND_FIELDS: &[&str] = &["vid", "pid", "class", "subclass", "protocol"];
const ACPI_BIND_FIELDS: &[&str] = &["hid", "first_cid", "bus_type"];

const LEGACY_PCI_FIELDS: &[&str] = &["pci_class", "pci_subclass", "pci_interface"];
const LEGACY_PDEV_FIELDS: &[&str] = &["vid", "pid", "did", "instance_id"];

/// Severity level of a DML lint finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LintLevel {
    Error,
    Warning,
}

impl LintLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// A single diagnostic produced by `dmlc lint`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LintFinding {
    pub filepath: String,
    pub rule: &'static str,
    pub level: LintLevel,
    pub message: String,
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Constants,
    Board,
    Driver,
}

fn is_constants_path(filepath: &str) -> bool {
    filepath.ends_with(".constants.dml") || filepath.ends_with("_constants.dml")
}

fn classify_file(filepath: &str, root: &Map<String, Value>) -> FileKind {
    let is_shard_path = filepath.ends_with(".shard.dml");
    let has_board_fields = root.contains_key("children")
        || root.contains_key("offer")
        || root.contains_key("metadata_mappings")
        || root.contains_key("iommus");

    if is_constants_path(filepath)
        || (root.contains_key("constants")
            && !is_shard_path
            && !has_board_fields
            && !root.contains_key("name")
            && !root.contains_key("program")
            && !root.contains_key("use")
            && !root.contains_key("capabilities")
            && !root.contains_key("expose")
            && !root.contains_key("service"))
    {
        return FileKind::Constants;
    }

    let includes_board_shard = root.get("include").and_then(|v| v.as_array()).is_some_and(|arr| {
        arr.iter().any(|item| item.as_str().is_some_and(|s| s.ends_with(".shard.dml")))
    });

    if is_shard_path || has_board_fields || includes_board_shard {
        FileKind::Board
    } else {
        FileKind::Driver
    }
}

#[derive(Clone, Copy)]
enum ShorthandValueKind {
    /// Any `RuleValue` accepted by `emit_property_rule` (`Option<Value>`).
    RuleValue,
    /// Single scalar string only (`Option<String>`, e.g. `DmlBind.service`).
    ScalarString,
    /// String `RuleValue` accepted by `emit_string_property_rule` (`DmlBind.compat`).
    StringRuleValue,
}

impl ShorthandValueKind {
    fn accepts(self, val: &Value) -> bool {
        match self {
            Self::RuleValue => !val.is_null() && !val.is_object(),
            Self::ScalarString => val.is_string(),
            Self::StringRuleValue => is_string_rule_value(val),
        }
    }
}

fn is_string_rule_value(val: &Value) -> bool {
    match val {
        Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum ShorthandLocation {
    /// Top-level field on `DmlBind` (e.g. `protocol`, `service`, `compat`, `node_name`).
    Top(&'static str),
    /// Nested field inside a bus sub-object (e.g. `pci.vid`, `usb.vid`).
    Nested(&'static str, &'static str),
}

impl ShorthandLocation {
    fn is_set_in(self, bind_obj: &Map<String, Value>) -> bool {
        let has_field =
            |obj: &Map<String, Value>, k: &str| obj.get(k).is_some_and(|v| !v.is_null());
        let has_nested = |parent: &str, child: &str| {
            bind_obj
                .get(parent)
                .and_then(|v| v.as_object())
                .is_some_and(|sub| has_field(sub, child))
        };
        match self {
            Self::Top(field) => has_field(bind_obj, field),
            Self::Nested(parent, child) => has_nested(parent, child),
        }
    }
}

#[derive(Clone, Copy)]
struct ShorthandSpec {
    suggestion: &'static str,
    location: ShorthandLocation,
    value_kind: ShorthandValueKind,
}

impl ShorthandSpec {
    const fn new(
        suggestion: &'static str,
        location: ShorthandLocation,
        value_kind: ShorthandValueKind,
    ) -> Self {
        Self { suggestion, location, value_kind }
    }
}

fn shorthand_for_rule_key(key: &str) -> Option<ShorthandSpec> {
    match key {
        "fuchsia.BIND_PROTOCOL" => Some(ShorthandSpec::new(
            "protocol: ...",
            ShorthandLocation::Top("protocol"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.Service" => Some(ShorthandSpec::new(
            "service: ...",
            ShorthandLocation::Top("service"),
            ShorthandValueKind::ScalarString,
        )),
        "fuchsia.COMPATIBLE" => Some(ShorthandSpec::new(
            "compat: ...",
            ShorthandLocation::Top("compat"),
            ShorthandValueKind::StringRuleValue,
        )),
        "fuchsia.pci.VID" => Some(ShorthandSpec::new(
            "pci: { vid: ... }",
            ShorthandLocation::Nested("pci", "vid"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.pci.DID" => Some(ShorthandSpec::new(
            "pci: { did: ... }",
            ShorthandLocation::Nested("pci", "did"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.pci.CLASS" => Some(ShorthandSpec::new(
            "pci: { class: ... }",
            ShorthandLocation::Nested("pci", "class"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.pci.SUBCLASS" => Some(ShorthandSpec::new(
            "pci: { subclass: ... }",
            ShorthandLocation::Nested("pci", "subclass"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.pci.INTERFACE" => Some(ShorthandSpec::new(
            "pci: { interface: ... }",
            ShorthandLocation::Nested("pci", "interface"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.usb.VID" => Some(ShorthandSpec::new(
            "usb: { vid: ... }",
            ShorthandLocation::Nested("usb", "vid"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.usb.PID" => Some(ShorthandSpec::new(
            "usb: { pid: ... }",
            ShorthandLocation::Nested("usb", "pid"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.usb.CLASS" => Some(ShorthandSpec::new(
            "usb: { class: ... }",
            ShorthandLocation::Nested("usb", "class"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.usb.SUBCLASS" => Some(ShorthandSpec::new(
            "usb: { subclass: ... }",
            ShorthandLocation::Nested("usb", "subclass"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.usb.PROTOCOL" => Some(ShorthandSpec::new(
            "usb: { protocol: ... }",
            ShorthandLocation::Nested("usb", "protocol"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.acpi.HID" => Some(ShorthandSpec::new(
            "acpi: { hid: ... }",
            ShorthandLocation::Nested("acpi", "hid"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.acpi.FIRST_CID" => Some(ShorthandSpec::new(
            "acpi: { first_cid: ... }",
            ShorthandLocation::Nested("acpi", "first_cid"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.acpi.BUS_TYPE" => Some(ShorthandSpec::new(
            "acpi: { bus_type: ... }",
            ShorthandLocation::Nested("acpi", "bus_type"),
            ShorthandValueKind::RuleValue,
        )),
        "fuchsia.NAME" => Some(ShorthandSpec::new(
            "node_name: ...",
            ShorthandLocation::Top("node_name"),
            ShorthandValueKind::RuleValue,
        )),
        _ => None,
    }
}

fn legacy_bind_property(key: &str) -> Option<(LintLevel, String)> {
    match key {
        "fuchsia.BIND_COMPOSITE" => Some((
            LintLevel::Warning,
            "Deprecated bind property 'fuchsia.BIND_COMPOSITE'; remove it (composite nodes no longer require matching 'fuchsia.BIND_COMPOSITE')."
                .to_string(),
        )),
        "fuchsia.BIND_INIT_STEP" => Some((
            LintLevel::Error,
            "Deprecated bind property 'fuchsia.BIND_INIT_STEP'; avoid init-step bind rules (or declare a 'fuchsia.<subsys>.Init' service parent if still required)."
                .to_string(),
        )),
        "fuchsia.BIND_ACPI_ID" => Some((
            LintLevel::Warning,
            "Deprecated bind property 'fuchsia.BIND_ACPI_ID'; match on 'acpi: { hid: ... }' or 'acpi: { first_cid: ... }' instead."
                .to_string(),
        )),
        "fuchsia.BIND_PLATFORM_DEV_INTERRUPT_ID" => Some((
            LintLevel::Error,
            "Deprecated bind property 'fuchsia.BIND_PLATFORM_DEV_INTERRUPT_ID'; remove it and bind on explicit interrupt service capabilities instead."
                .to_string(),
        )),
        "fuchsia.BIND_SERIAL_CLASS" => Some((
            LintLevel::Warning,
            "Deprecated bind property 'fuchsia.BIND_SERIAL_CLASS'; use 'fuchsia.serial.CLASS' instead."
                .to_string(),
        )),
        "fuchsia.test.TEST_CHILD" => Some((
            LintLevel::Warning,
            "Deprecated bind property 'fuchsia.test.TEST_CHILD'; match on an explicit 'compat' or service capability instead."
                .to_string(),
        )),
        "fuchsia.BIND_PCI_REVISION" | "fuchsia.BIND_USB_INTERFACE_NUMBER" => Some((
            LintLevel::Error,
            format!("Removed bind property '{key}'; this property is no longer published or supported."),
        )),
        "fuchsia.BIND_PLATFORM_DEV_VID"
        | "fuchsia.BIND_PLATFORM_DEV_PID"
        | "fuchsia.BIND_PLATFORM_DEV_DID"
        | "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID" => Some((
            LintLevel::Error,
            format!(
                "Legacy platform-device bind property '{key}' is no longer supported; match on 'compat' instead."
            ),
        )),
        _ => None,
    }
}

fn format_label_list(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [single] => (*single).to_string(),
        [first, second] => format!("{first} and {second}"),
        [head @ .., last] => format!("{}, and {last}", head.join(", ")),
    }
}

struct ParentUseOccurrence {
    index: usize,
    name_key: &'static str,
    is_primary: bool,
    has_bind: bool,
    is_init_step: bool,
}

struct Linter<'a> {
    filepath: &'a str,
    spans: Json5SpanIndex,
    findings: Vec<LintFinding>,
}

impl<'a> Linter<'a> {
    fn new(filepath: &'a str, source: &str) -> Self {
        Self { filepath, spans: Json5SpanIndex::parse(source), findings: Vec::new() }
    }

    fn emit(&mut self, rule: &'static str, level: LintLevel, message: String, span: Span) {
        self.findings.push(LintFinding {
            filepath: self.filepath.to_string(),
            rule,
            level,
            message,
            line: span.line,
            col: span.col,
            end_line: span.end_line,
            end_col: span.end_col,
        });
    }

    fn lint_root(&mut self, root: &Map<String, Value>) {
        let kind = classify_file(self.filepath, root);
        match kind {
            FileKind::Constants => self.lint_constants(root),
            FileKind::Board => self.lint_board(root),
            FileKind::Driver => self.lint_driver(root),
        }
    }

    fn lint_constants(&mut self, root: &Map<String, Value>) {
        for key in root.keys() {
            if !CONSTANTS_TOP_LEVEL_FIELDS.contains(&key.as_str()) {
                let span = self.spans.key_span(&[PathSeg::Key(key.clone())]);
                self.emit(
                    "unknown-field",
                    LintLevel::Error,
                    format!("Unknown top-level field '{key}' in constants DML."),
                    span,
                );
            }
        }

        if let Some(includes) = root.get("include").and_then(|v| v.as_array()) {
            self.lint_include_common(includes);
        }
    }

    fn lint_include_common(&mut self, includes: &[Value]) {
        if includes.is_empty() {
            self.emit(
                "empty-block",
                LintLevel::Warning,
                "Empty 'include: []' is redundant and can be removed.".to_string(),
                self.spans.entry_span(&[PathSeg::Key("include".into())]),
            );
            return;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for (idx, inc_val) in includes.iter().enumerate() {
            let Some(inc) = inc_val.as_str() else {
                continue;
            };
            if !seen.insert(inc) {
                let span =
                    self.spans.entry_span(&[PathSeg::Key("include".into()), PathSeg::Index(idx)]);
                self.emit(
                    "duplicate-include",
                    LintLevel::Error,
                    format!("Duplicate entry '{inc}' in 'include'."),
                    span,
                );
            }
        }
    }
    fn lint_board(&mut self, root: &Map<String, Value>) {
        for key in root.keys() {
            if !BOARD_TOP_LEVEL_FIELDS.contains(&key.as_str()) {
                let span = self.spans.key_span(&[PathSeg::Key(key.clone())]);
                self.emit(
                    "unknown-field",
                    LintLevel::Error,
                    format!("Unknown top-level field '{key}' in board DML."),
                    span,
                );
            }
        }

        if let Some(includes) = root.get("include").and_then(|v| v.as_array()) {
            self.lint_include_common(includes);
        }

        if let Some(children) = root.get("children").and_then(|v| v.as_array()) {
            let mut seen_child_names: HashSet<&str> = HashSet::new();
            for (idx, child_val) in children.iter().enumerate() {
                let Some(child_obj) = child_val.as_object() else {
                    continue;
                };
                for key in child_obj.keys() {
                    if !BOARD_CHILD_FIELDS.contains(&key.as_str()) {
                        let span = self.spans.key_span(&[
                            PathSeg::Key("children".into()),
                            PathSeg::Index(idx),
                            PathSeg::Key(key.clone()),
                        ]);
                        self.emit(
                            "unknown-field",
                            LintLevel::Error,
                            format!("Unknown field '{key}' in board 'children' entry."),
                            span,
                        );
                    }
                }
                if let Some(child_name) = child_obj.get("name").and_then(|v| v.as_str())
                    && !seen_child_names.insert(child_name)
                {
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("children".into()),
                        PathSeg::Index(idx),
                        PathSeg::Key("name".into()),
                    ]);
                    self.emit(
                        "duplicate-child-name",
                        LintLevel::Error,
                        format!("Duplicate child name '{child_name}' in board 'children'."),
                        span,
                    );
                }
            }
        }

        if let Some(iommus) = root.get("iommus").and_then(|v| v.as_array()) {
            for (idx, iommu_val) in iommus.iter().enumerate() {
                let Some(iommu_obj) = iommu_val.as_object() else {
                    continue;
                };
                for key in iommu_obj.keys() {
                    if !BOARD_IOMMU_FIELDS.contains(&key.as_str()) {
                        let span = self.spans.key_span(&[
                            PathSeg::Key("iommus".into()),
                            PathSeg::Index(idx),
                            PathSeg::Key(key.clone()),
                        ]);
                        self.emit(
                            "unknown-field",
                            LintLevel::Error,
                            format!("Unknown field '{key}' in board 'iommus' entry."),
                            span,
                        );
                    }
                }
            }
        }

        // Flag legacy platform-device vid/pid/did/instance_id on platform-device offers.
        // Non-pdev offers (such as `fuchsia.hardware.sdio.Service`) legitimately use `vid`/`pid`.
        if let Some(offers) = root.get("offer").and_then(|v| v.as_array()) {
            for (idx, offer_val) in offers.iter().enumerate() {
                let Some(offer_obj) = offer_val.as_object() else {
                    continue;
                };
                if offer_obj.get("service").and_then(|v| v.as_str()) != Some(PDEV_SERVICE) {
                    continue;
                }
                let offer_path = vec![PathSeg::Key("offer".into()), PathSeg::Index(idx)];
                self.check_board_pdev_offer_legacy_fields(offer_obj, &offer_path);
                for sub_key in ["constraints", "properties"] {
                    if let Some(sub_obj) = offer_obj.get(sub_key).and_then(|v| v.as_object()) {
                        let mut sub_path = offer_path.clone();
                        sub_path.push(PathSeg::Key(sub_key.into()));
                        self.check_board_pdev_offer_legacy_fields(sub_obj, &sub_path);
                    }
                }
            }
        }

        if let Some(program) = root.get("program").and_then(|v| v.as_object()) {
            self.lint_program_bind(program);
        }

        if let Some(use_entries) = root.get("use").and_then(|v| v.as_array()) {
            self.lint_use_entries(use_entries, /* is_driver= */ false);
        }
    }

    fn check_board_pdev_offer_legacy_fields(
        &mut self,
        obj: &Map<String, Value>,
        base_path: &[PathSeg],
    ) {
        for &key in LEGACY_PDEV_FIELDS {
            if obj.contains_key(key) {
                let mut p = base_path.to_vec();
                p.push(PathSeg::Key(key.into()));
                self.emit(
                    "legacy-vid-pid-did",
                    LintLevel::Error,
                    format!(
                        "Legacy platform-device field '{key}' in '{PDEV_SERVICE}' offer is not supported; match devices via 'compatible' on 'children' instead."
                    ),
                    self.spans.entry_span(&p),
                );
            }
        }
    }

    fn lint_driver(&mut self, root: &Map<String, Value>) {
        // 2. unknown-field
        for key in root.keys() {
            if !DRIVER_TOP_LEVEL_FIELDS.contains(&key.as_str()) {
                let span = self.spans.key_span(&[PathSeg::Key(key.clone())]);
                self.emit(
                    "unknown-field",
                    LintLevel::Error,
                    format!("Unknown top-level field '{key}' in driver DML."),
                    span,
                );
            }
        }

        let driver_name = root.get("name").and_then(|v| v.as_str());

        // 20. redundant-defaults-misc: include_inspect: true, composite_name == name
        if root.get("include_inspect") == Some(&Value::Bool(true)) {
            let span = self.spans.entry_span(&[PathSeg::Key("include_inspect".into())]);
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Error,
                "Redundant 'include_inspect: true'; 'inspect/client.shard.cml' is included by default."
                    .to_string(),
                span,
            );
        }
        if let Some(comp_name) = root.get("composite_name").and_then(|v| v.as_str())
            && let Some(name) = driver_name
            && comp_name == name.replace('-', "_")
        {
            let span = self.spans.entry_span(&[PathSeg::Key("composite_name".into())]);
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Error,
                format!(
                    "Redundant 'composite_name: \"{comp_name}\"'; it already defaults to 'name' with '-' replaced by '_'."
                ),
                span,
            );
        }

        let has_compat_program = root
            .get("program")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("compat"))
            .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));

        // Program rules (6, 7, 8, redundant-compat-binary, plus bind checks)
        if let Some(program) = root.get("program").and_then(|v| v.as_object()) {
            if program.is_empty() {
                let span = self.spans.entry_span(&[PathSeg::Key("program".into())]);
                self.emit(
                    "empty-program",
                    LintLevel::Error,
                    "Empty 'program: {}' block is redundant and can be removed.".to_string(),
                    span,
                );
            } else {
                if program.get("runner").and_then(|v| v.as_str()) == Some("driver") {
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("program".into()),
                        PathSeg::Key("runner".into()),
                    ]);
                    self.emit(
                        "redundant-program-runner",
                        LintLevel::Error,
                        "Redundant 'program.runner: \"driver\"'; dmlc sets this by default."
                            .to_string(),
                        span,
                    );
                }

                let compat_unset = !program.contains_key("compat");
                if compat_unset
                    && let Some(name) = driver_name
                    && let Some(binary) = program.get("binary").and_then(|v| v.as_str())
                    && binary == format!("driver/{name}.so")
                {
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("program".into()),
                        PathSeg::Key("binary".into()),
                    ]);
                    self.emit(
                        "redundant-program-binary",
                        LintLevel::Error,
                        format!(
                            "Redundant 'program.binary: \"{binary}\"'; dmlc defaults 'program.binary' to 'driver/<name>.so'."
                        ),
                        span,
                    );
                } else if has_compat_program
                    && program.get("binary").and_then(|v| v.as_str()) == Some(COMPAT_BINARY)
                {
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("program".into()),
                        PathSeg::Key("binary".into()),
                    ]);
                    self.emit(
                        "redundant-compat-binary",
                        LintLevel::Error,
                        format!(
                            "Redundant 'program.binary: \"{COMPAT_BINARY}\"'; 'compat.shard.cml' (auto-included via 'program.compat') already sets it."
                        ),
                        span,
                    );
                }

                self.lint_program_bind(program);
                self.lint_program_devfs_class_names(program);
            }
        }

        // Include rules (13, 14, 15, 16, empty-block, duplicate-include)
        let include_inspect_enabled =
            root.get("include_inspect").and_then(|v| v.as_bool()).unwrap_or(true);
        if let Some(includes) = root.get("include").and_then(|v| v.as_array()) {
            self.lint_include_common(includes);
            for (idx, inc_val) in includes.iter().enumerate() {
                let Some(inc) = inc_val.as_str() else {
                    continue;
                };
                let span =
                    self.spans.entry_span(&[PathSeg::Key("include".into()), PathSeg::Index(idx)]);
                if has_compat_program
                    && (inc == COMPAT_SHARD_WITH_PREFIX || inc == COMPAT_SHARD_NO_PREFIX)
                {
                    self.emit(
                        "redundant-compat-shard",
                        LintLevel::Error,
                        format!(
                            "Redundant '{inc}' in 'include'; dmlc automatically includes it when 'program.compat' is set."
                        ),
                        span,
                    );
                } else if inc == SYSLOG_SHARD {
                    self.emit(
                        "redundant-default-shard",
                        LintLevel::Error,
                        format!(
                            "Redundant '{SYSLOG_SHARD}' in 'include'; dmlc includes it by default."
                        ),
                        span,
                    );
                } else if inc == INSPECT_SHARD && include_inspect_enabled {
                    self.emit(
                        "redundant-default-shard",
                        LintLevel::Error,
                        format!(
                            "Redundant '{INSPECT_SHARD}' in 'include'; dmlc includes it by default unless 'include_inspect: false'."
                        ),
                        span,
                    );
                } else if has_compat_program && inc == DRIVER_SHARD {
                    self.emit(
                        "redundant-driver-shard-with-compat",
                        LintLevel::Error,
                        format!(
                            "Redundant '{DRIVER_SHARD}' in 'include'; '{COMPAT_SHARD_WITH_PREFIX}' (auto-included via 'program.compat') already includes it."
                        ),
                        span,
                    );
                } else if inc == PDEV_SHARD && !self.filepath.contains(PDEV_SHARD_EXEMPT_PATH) {
                    self.emit(
                        "redundant-pdev-shard",
                        LintLevel::Error,
                        format!(
                            "Avoid '{PDEV_SHARD}' in 'include'; declare platform-device 'use' entries directly in DML instead."
                        ),
                        span,
                    );
                }
            }
        }

        // Capabilities: reject legacy `metadata` schema entries and validate `devfs_class`.
        if let Some(capabilities) = root.get("capabilities").and_then(|v| v.as_array()) {
            for (idx, cap_val) in capabilities.iter().enumerate() {
                if cap_val.as_object().is_some_and(|obj| obj.contains_key("metadata")) {
                    let span = self.spans.key_span(&[
                        PathSeg::Key("capabilities".into()),
                        PathSeg::Index(idx),
                        PathSeg::Key("metadata".into()),
                    ]);
                    self.emit(
                        "legacy-metadata-schema",
                        LintLevel::Error,
                        "Legacy 'capabilities[].metadata' schema is no longer supported; use a '{ driver_config: ... }' capability entry instead."
                            .to_string(),
                        span,
                    );
                }
            }
            self.lint_capabilities_devfs_class(capabilities);
        }

        // Use rules (5, 9, 10, 11, 12, 19, 20, plus structural & bind rules)
        if let Some(use_entries) = root.get("use").and_then(|v| v.as_array()) {
            self.lint_use_entries(use_entries, /* is_driver= */ true);
        }
    }

    fn lint_program_devfs_class_names(&mut self, program: &Map<String, Value>) {
        if program.contains_key("devfs_class_names") {
            let span = self.spans.key_span(&[
                PathSeg::Key("program".into()),
                PathSeg::Key("devfs_class_names".into()),
            ]);
            self.emit(
                crate::devfs::PROGRAM_DEVFS_CLASS_NAMES_RULE,
                LintLevel::Error,
                crate::devfs::PROGRAM_DEVFS_CLASS_NAMES_ERROR.to_string(),
                span,
            );
        }
    }

    fn lint_capabilities_devfs_class(&mut self, capabilities: &[Value]) {
        let (_, errors) = crate::devfs::extract_and_validate_devfs_classes(capabilities);
        for err in errors {
            let mut path =
                vec![PathSeg::Key("capabilities".into()), PathSeg::Index(err.cap_index())];
            if !err.is_entry_level() {
                path.push(PathSeg::Key("devfs_class".into()));
                if let Some(elem_idx) = err.elem_index() {
                    path.push(PathSeg::Index(elem_idx));
                }
            }
            self.emit(
                err.lint_rule(),
                LintLevel::Error,
                err.message(),
                self.spans.entry_span(&path),
            );
        }
    }

    fn lint_program_bind(&mut self, program: &Map<String, Value>) {
        if let Some(bind_val) = program.get("bind") {
            let bind_path = vec![PathSeg::Key("program".into()), PathSeg::Key("bind".into())];
            self.lint_bind_container(bind_val, &bind_path);
        }
    }

    fn lint_bind_container(&mut self, bind_val: &Value, bind_path: &[PathSeg]) {
        let Some(bind_obj) = bind_val.as_object() else {
            return;
        };
        if bind_obj.is_empty() {
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Error,
                "Empty 'bind: {}' block is redundant and can be removed.".to_string(),
                self.spans.entry_span(bind_path),
            );
            return;
        }
        self.lint_bind_object(bind_obj, bind_path);
    }

    fn check_duplicate_parent_names(&mut self, use_entries: &[Value]) {
        let mut parent_occurrences: BTreeMap<&str, Vec<ParentUseOccurrence>> = BTreeMap::new();
        let mut first_primary_name: Option<&str> = None;

        for (idx, entry) in use_entries.iter().enumerate() {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let parent_name_entry = obj
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| ("name", s))
                .or_else(|| {
                    obj.get("instance_name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| ("instance_name", s))
                });
            let Some((name_key, parent_name)) = parent_name_entry else {
                continue;
            };

            let generates_bind = obj
                .get("generate_bind_rule")
                .or_else(|| obj.get("generate_bind_rules"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !generates_bind {
                continue;
            }

            let is_primary = obj.get("primary").and_then(|v| v.as_bool()).unwrap_or(false);
            if is_primary {
                if let Some(first_name) = first_primary_name {
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("use".into()),
                        PathSeg::Index(idx),
                        PathSeg::Key("primary".into()),
                    ]);
                    self.emit(
                        "duplicate-primary-parent",
                        LintLevel::Error,
                        format!(
                            "Duplicate 'primary: true' on parent '{parent_name}'; parent '{first_name}' is already marked primary."
                        ),
                        span,
                    );
                } else {
                    first_primary_name = Some(parent_name);
                }
            }

            let is_init_step = obj
                .get("service")
                .and_then(|v| v.as_str())
                .is_some_and(crate::driver_compiler::is_init_step_service);
            parent_occurrences.entry(parent_name).or_default().push(ParentUseOccurrence {
                index: idx,
                name_key,
                is_primary,
                has_bind: obj.contains_key("bind"),
                is_init_step,
            });
        }

        for (parent_name, occurrences) in &parent_occurrences {
            if occurrences.len() <= 1 {
                continue;
            }
            if first_primary_name == Some(*parent_name) {
                for occ in occurrences {
                    // Duplicate `primary: true` entries were already reported as
                    // `duplicate-primary-parent` above.
                    if occ.is_primary {
                        continue;
                    }
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("use".into()),
                        PathSeg::Index(occ.index),
                        PathSeg::Key(occ.name_key.into()),
                    ]);
                    if occ.is_init_step {
                        self.emit(
                            "duplicate-parent-name",
                            LintLevel::Error,
                            format!(
                                "Duplicate parent name '{parent_name}' on init-step entry matches primary parent; dmlc drops both its bind rule and CML entry."
                            ),
                            span,
                        );
                    } else if occ.has_bind {
                        self.emit(
                            "duplicate-parent-name",
                            LintLevel::Error,
                            format!(
                                "Duplicate parent name '{parent_name}' matches primary parent; dmlc ignores bind rules on non-primary entries with the primary parent's name."
                            ),
                            span,
                        );
                    } else {
                        self.emit(
                            "duplicate-parent-name",
                            LintLevel::Warning,
                            format!(
                                "Duplicate parent name '{parent_name}' matches primary parent; dmlc ignores bind rules on non-primary entries with the primary parent's name. Omit '{}' to declare a bare capability use instead.",
                                occ.name_key
                            ),
                            span,
                        );
                    }
                }
            } else {
                for occ in &occurrences[1..] {
                    if occ.is_primary {
                        continue;
                    }
                    let span = self.spans.entry_span(&[
                        PathSeg::Key("use".into()),
                        PathSeg::Index(occ.index),
                        PathSeg::Key(occ.name_key.into()),
                    ]);
                    self.emit(
                        "duplicate-parent-name",
                        LintLevel::Error,
                        format!(
                            "Duplicate parent name '{parent_name}' in 'use'; merge rules into a single parent entry or use distinct parent names."
                        ),
                        span,
                    );
                }
            }
        }
    }

    fn lint_use_entries(&mut self, use_entries: &[Value], is_driver: bool) {
        // Pre-pass for duplicate-bare-service and duplicate-parent-name / duplicate-primary-parent.
        let mut required_named_services: HashSet<&str> = HashSet::new();
        if is_driver {
            self.check_duplicate_parent_names(use_entries);
            for entry in use_entries {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let is_named =
                    obj.get("name").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
                        || obj
                            .get("instance_name")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty());
                if !is_named {
                    continue;
                }
                let is_required = matches!(
                    obj.get("availability").and_then(|v| v.as_str()),
                    None | Some("required")
                );
                if !is_required {
                    continue;
                }
                if obj.contains_key("from") || obj.contains_key("as") || obj.contains_key("path") {
                    continue;
                }
                if let Some(svc) = obj.get("service").and_then(|v| v.as_str())
                    && !crate::driver_compiler::is_init_step_service(svc)
                {
                    required_named_services.insert(svc);
                }
            }
        }

        let mut seen_bare_services: HashSet<&str> = HashSet::new();
        let mut seen_bare_protocols: HashSet<&str> = HashSet::new();

        for (idx, entry) in use_entries.iter().enumerate() {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let entry_path = vec![PathSeg::Key("use".into()), PathSeg::Index(idx)];

            // 4. legacy-pci-field directly on use entry
            self.check_legacy_pci_fields(obj, &entry_path);

            // 5. bind-protocol-in-service on use.service / use.protocol
            self.check_bind_protocol_in_capability(obj, &entry_path, "service");
            self.check_bind_protocol_in_capability(obj, &entry_path, "protocol");

            // 19. deprecated-alias: instance_name, generate_bind_rules
            if obj.contains_key("instance_name") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("instance_name".into()));
                self.emit(
                    "deprecated-alias",
                    LintLevel::Error,
                    "Deprecated alias 'instance_name'; use 'name' instead.".to_string(),
                    self.spans.key_span(&p),
                );
            }
            if obj.contains_key("generate_bind_rules") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("generate_bind_rules".into()));
                self.emit(
                    "deprecated-alias",
                    LintLevel::Error,
                    "Deprecated alias 'generate_bind_rules'; remove it (or omit 'name' instead of disabling bind rule generation).".to_string(),
                    self.spans.entry_span(&p),
                );
            }

            // 9. redundant-generate-bind-rule
            if is_driver && let Some(gen_val) = obj.get("generate_bind_rule") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("generate_bind_rule".into()));
                let msg = match gen_val.as_bool() {
                    Some(true) => {
                        "Explicit 'generate_bind_rule: true' is redundant; it is the default."
                            .to_string()
                    }
                    Some(false) => {
                        "Avoid 'generate_bind_rule: false'; omit 'name' instead to skip bind rule generation."
                            .to_string()
                    }
                    None => "Explicit 'generate_bind_rule' is redundant and should be removed."
                        .to_string(),
                };
                self.emit(
                    "redundant-generate-bind-rule",
                    LintLevel::Error,
                    msg,
                    self.spans.entry_span(&p),
                );
            }

            // 20. redundant-defaults-misc: availability: "required"
            if obj.get("availability").and_then(|v| v.as_str()) == Some("required") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("availability".into()));
                self.emit(
                    "redundant-defaults-misc",
                    LintLevel::Error,
                    "Redundant 'availability: \"required\"'; 'required' is the default."
                        .to_string(),
                    self.spans.entry_span(&p),
                );
            }
            if obj.contains_key("transport") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("transport".into()));
                self.emit(
                    "unknown-field",
                    LintLevel::Error,
                    "Unknown field 'transport' in 'use' entry; 'transport' is no longer supported."
                        .to_string(),
                    self.spans.key_span(&p),
                );
            }

            let is_primary = obj.get("primary").and_then(|v| v.as_bool()).unwrap_or(false);
            let parent_name =
                obj.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).or_else(|| {
                    obj.get("instance_name").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                });
            let is_named = parent_name.is_some();
            let top_service = obj.get("service").and_then(|v| v.as_str());
            let has_parent_capability = obj
                .get("service")
                .or_else(|| obj.get("protocol"))
                .and_then(|v| v.as_str())
                .is_some();
            let has_bind = obj.contains_key("bind");
            let is_init_step =
                top_service.is_some_and(crate::driver_compiler::is_init_step_service);

            // optional-primary-parent
            if is_driver
                && is_primary
                && obj.get("availability").and_then(|v| v.as_str()) == Some("optional")
            {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("availability".into()));
                self.emit(
                    "optional-primary-parent",
                    LintLevel::Error,
                    "Primary parent 'use' entry cannot have 'availability: \"optional\"'; primary parents are always required in bind rules."
                        .to_string(),
                    self.spans.entry_span(&p),
                );
            }

            // unnamed-use-bind
            if is_driver && !is_named {
                let mut unnamed_features: Vec<(&'static str, &'static str)> = Vec::new();
                if is_primary {
                    unnamed_features.push(("primary", "'primary: true'"));
                }
                if has_bind {
                    unnamed_features.push(("bind", "'bind'"));
                }
                if is_init_step {
                    unnamed_features.push(("service", "init-step 'service'"));
                }
                if !unnamed_features.is_empty() {
                    let span = if unnamed_features.len() == 1 {
                        let mut p = entry_path.clone();
                        p.push(PathSeg::Key(unnamed_features[0].0.into()));
                        self.spans.entry_span(&p)
                    } else {
                        self.spans.entry_span(&entry_path)
                    };
                    let labels: Vec<&str> =
                        unnamed_features.iter().map(|(_, label)| *label).collect();
                    let joined = format_label_list(&labels);
                    let msg = if is_init_step {
                        format!(
                            "Unnamed 'use' entry sets {joined} without 'name'; dmlc ignores bind rules and omits init-step entries from CML when 'name' is omitted."
                        )
                    } else {
                        format!(
                            "Unnamed 'use' entry sets {joined} without 'name'; dmlc ignores it on unnamed 'use' entries."
                        )
                    };
                    self.emit("unnamed-use-bind", LintLevel::Error, msg, span);
                }
            }

            let is_bare = !is_named
                && !is_primary
                && !has_bind
                && !is_init_step
                && !obj.contains_key("from")
                && !obj.contains_key("as")
                && !obj.contains_key("path");

            // 12. duplicate-bare-service
            let mut emitted_duplicate_bare_service = false;
            if is_driver
                && is_bare
                && let Some(svc) = top_service
                && required_named_services.contains(svc)
            {
                self.emit(
                    "duplicate-bare-service",
                    LintLevel::Error,
                    format!(
                        "Duplicate bare '{{ service: \"{svc}\" }}' entry; a required named parent in 'use' already declares this service in the generated CML."
                    ),
                    self.spans.entry_span(&entry_path),
                );
                emitted_duplicate_bare_service = true;
            }

            // duplicate-use-entry: duplicates within service/protocol arrays (any entry) and
            // across bare service/protocol entries (without double-reporting duplicate-bare-service).
            for (cap_key, seen_bare) in
                [("service", &mut seen_bare_services), ("protocol", &mut seen_bare_protocols)]
            {
                let Some(cap_val) = obj.get(cap_key) else {
                    continue;
                };
                match cap_val {
                    Value::String(cap_name) => {
                        if is_bare
                            && !(cap_key == "service" && emitted_duplicate_bare_service)
                            && !seen_bare.insert(cap_name.as_str())
                        {
                            self.emit(
                                "duplicate-use-entry",
                                LintLevel::Error,
                                format!("Duplicate bare '{{ {cap_key}: \"{cap_name}\" }}' entry in 'use'."),
                                self.spans.entry_span(&entry_path),
                            );
                        }
                    }
                    Value::Array(items) => {
                        let mut in_array_seen: HashSet<&str> = HashSet::new();
                        for (item_idx, item) in items.iter().enumerate() {
                            let Some(cap_name) = item.as_str() else {
                                continue;
                            };
                            let mut item_path = entry_path.clone();
                            item_path.push(PathSeg::Key(cap_key.into()));
                            item_path.push(PathSeg::Index(item_idx));
                            if !in_array_seen.insert(cap_name) {
                                self.emit(
                                    "duplicate-use-entry",
                                    LintLevel::Error,
                                    format!("Duplicate '{cap_name}' in 'use' '{cap_key}' list."),
                                    self.spans.entry_span(&item_path),
                                );
                            } else if is_bare && !seen_bare.insert(cap_name) {
                                self.emit(
                                    "duplicate-use-entry",
                                    LintLevel::Error,
                                    format!("Duplicate bare {cap_key} '{cap_name}' in 'use'."),
                                    self.spans.entry_span(&item_path),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Check bind block inside use entry
            if let Some(bind_val) = obj.get("bind") {
                let mut bind_path = entry_path.clone();
                bind_path.push(PathSeg::Key("bind".into()));

                if is_driver
                    && let Some(bind_obj) = bind_val.as_object()
                    && let Some(bind_svc) = bind_obj.get("service").and_then(|v| v.as_str())
                {
                    let mut svc_path = bind_path.clone();
                    svc_path.push(PathSeg::Key("service".into()));
                    if is_primary && let Some(svc) = top_service {
                        // `driver_compiler.rs` suppresses top-level
                        // `fuchsia.hardware.platform.device.Service` from `primary_bind.service`
                        // and falls back to `bind.service`, so `bind.service` is NOT redundant in
                        // that case.
                        if svc != PDEV_SERVICE {
                            let msg = if svc == bind_svc {
                                format!(
                                    "Redundant 'bind.service: \"{bind_svc}\"' duplicates top-level 'service' on primary parent; remove 'bind.service'."
                                )
                            } else {
                                "Primary parent 'use' entry specifies both top-level 'service' and 'bind.service'; remove 'bind.service'."
                                    .to_string()
                            };
                            self.emit(
                                "redundant-primary-bind-service",
                                LintLevel::Error,
                                msg,
                                self.spans.entry_span(&svc_path),
                            );
                        }
                    } else if is_named && !(is_primary && bind_svc == PDEV_SERVICE) {
                        self.emit(
                            "nested-bind-service",
                            LintLevel::Error,
                            format!(
                                "Avoid nesting 'service: \"{bind_svc}\"' inside 'bind' on a named 'use' entry; declare top-level 'service' on the 'use' entry instead."
                            ),
                            self.spans.entry_span(&svc_path),
                        );
                    }
                }

                if is_driver
                    && let Some(parent_name) = parent_name
                    && let Some(bind_obj) = bind_val.as_object()
                {
                    self.check_composite_parent_node_name(
                        parent_name,
                        has_parent_capability,
                        bind_obj,
                        &bind_path,
                    );
                }

                self.lint_bind_container(bind_val, &bind_path);
            }
        }
    }

    fn bind_obj_has_non_node_name_constraint(bind_obj: &Map<String, Value>) -> bool {
        bind_obj.get("protocol").is_some_and(|v| !v.is_null())
            || bind_obj.get("service").is_some_and(|v| !v.is_null())
            || bind_obj.get("compat").is_some_and(|v| !v.is_null())
            || bind_obj
                .get("pci")
                .and_then(|v| v.as_object())
                .is_some_and(|m| m.values().any(|v| !v.is_null()))
            || bind_obj
                .get("usb")
                .and_then(|v| v.as_object())
                .is_some_and(|m| m.values().any(|v| !v.is_null()))
            || bind_obj
                .get("acpi")
                .and_then(|v| v.as_object())
                .is_some_and(|m| m.values().any(|v| !v.is_null()))
            || bind_obj.get("rules").and_then(|v| v.as_object()).is_some_and(|m| !m.is_empty())
    }

    fn check_composite_node_name_value(
        &mut self,
        parent_name: &str,
        node_name: &Value,
        has_other_constraint: bool,
        node_name_path: &[PathSeg],
    ) {
        match node_name {
            Value::String(s) if s == parent_name => {
                if has_other_constraint {
                    self.emit(
                        "redundant-node-name",
                        LintLevel::Error,
                        format!(
                            "Redundant 'node_name: \"{s}\"' on composite parent '{parent_name}': driver-index already enforces fuchsia.NAME parity with the parent name; omit 'node_name' and ensure producers publish fuchsia.NAME."
                        ),
                        self.spans.entry_span(node_name_path),
                    );
                }
            }
            Value::Array(_) => {
                self.emit(
                    "invalid-node-name",
                    LintLevel::Error,
                    format!(
                        "Invalid array 'node_name' on composite parent '{parent_name}': driver-index rejects any parent whose fuchsia.NAME != \"{parent_name}\" before running bind bytecode."
                    ),
                    self.spans.entry_span(node_name_path),
                );
            }
            other => {
                self.emit(
                    "invalid-node-name",
                    LintLevel::Error,
                    format!(
                        "Unsatisfiable 'node_name: {other}' on composite parent '{parent_name}': driver-index rejects any parent whose fuchsia.NAME != \"{parent_name}\" before running bind bytecode."
                    ),
                    self.spans.entry_span(node_name_path),
                );
            }
        }
    }

    fn check_composite_parent_node_name(
        &mut self,
        parent_name: &str,
        has_parent_capability: bool,
        bind_obj: &Map<String, Value>,
        bind_path: &[PathSeg],
    ) {
        let one_of = bind_obj.get("one_of").and_then(|v| v.as_array());
        let has_one_of = one_of.is_some_and(|v| !v.is_empty());
        let has_outer_other =
            has_parent_capability || Self::bind_obj_has_non_node_name_constraint(bind_obj);

        if let Some(node_name) = bind_obj.get("node_name").filter(|v| !v.is_null()) {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("node_name".into()));
            self.check_composite_node_name_value(
                parent_name,
                node_name,
                has_outer_other || has_one_of,
                &p,
            );
        }

        if let Some(alts) = one_of {
            let mut one_of_path = bind_path.to_vec();
            one_of_path.push(PathSeg::Key("one_of".into()));
            for (idx, alt) in alts.iter().enumerate() {
                if let Some(alt_obj) = alt.as_object()
                    && let Some(node_name) = alt_obj.get("node_name").filter(|v| !v.is_null())
                {
                    let mut p = one_of_path.clone();
                    p.push(PathSeg::Index(idx));
                    p.push(PathSeg::Key("node_name".into()));
                    let has_other = has_outer_other
                        || bind_obj.get("node_name").is_some_and(|v| !v.is_null())
                        || Self::bind_obj_has_non_node_name_constraint(alt_obj)
                        || alts.len() > 1;
                    self.check_composite_node_name_value(parent_name, node_name, has_other, &p);
                }
            }
        }
    }

    fn lint_bind_object(&mut self, bind_obj: &Map<String, Value>, bind_path: &[PathSeg]) {
        // Unknown bind fields (excluding keys that have dedicated diagnostics below).
        for key in bind_obj.keys() {
            if !BIND_FIELDS.contains(&key.as_str())
                && !LEGACY_PCI_FIELDS.contains(&key.as_str())
                && !LEGACY_PDEV_FIELDS.contains(&key.as_str())
                && key != "name"
            {
                let mut p = bind_path.to_vec();
                p.push(PathSeg::Key(key.clone()));
                self.emit(
                    "unknown-field",
                    LintLevel::Error,
                    format!("Unknown field '{key}' in 'bind' block."),
                    self.spans.key_span(&p),
                );
            }
        }

        // 4. legacy-pci-field
        self.check_legacy_pci_fields(bind_obj, bind_path);

        // 5. bind-protocol-in-service (in bind.service only; bind.protocol legitimately holds BIND_PROTOCOL)
        self.check_bind_protocol_in_capability(bind_obj, bind_path, "service");

        // legacy-platform-bind-protocol on protocol
        let has_compat = bind_obj.contains_key("compat");
        if let Some(val) = bind_obj.get("protocol") {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("protocol".into()));
            self.check_legacy_platform_bind_protocol_value(val, &p, has_compat);
        }

        // 3. rules: empty-block, legacy-bind-property, legacy-platform-bind-protocol, shorthand-in-rules
        if let Some(rules) = bind_obj.get("rules").and_then(|v| v.as_object()) {
            let mut rules_path = bind_path.to_vec();
            rules_path.push(PathSeg::Key("rules".into()));
            if rules.is_empty() {
                self.emit(
                    "empty-block",
                    LintLevel::Error,
                    "Empty 'rules: {}' block is redundant and can be removed.".to_string(),
                    self.spans.entry_span(&rules_path),
                );
            } else {
                for (key, val) in rules {
                    let mut p = rules_path.clone();
                    p.push(PathSeg::Key(key.clone()));
                    if let Some((level, msg)) = legacy_bind_property(key) {
                        self.emit("legacy-bind-property", level, msg, self.spans.entry_span(&p));
                    } else {
                        if key == "fuchsia.BIND_PROTOCOL"
                            && self.check_legacy_platform_bind_protocol_value(val, &p, has_compat)
                        {
                            continue;
                        }
                        if let Some(spec) = shorthand_for_rule_key(key)
                            && !spec.location.is_set_in(bind_obj)
                            && spec.value_kind.accepts(val)
                        {
                            self.emit(
                                "shorthand-in-rules",
                                LintLevel::Error,
                                format!(
                                    "Bind rule key '{key}' in 'rules' has a first-class shorthand; use '{}' instead.",
                                    spec.suggestion
                                ),
                                self.spans.entry_span(&p),
                            );
                        }
                    }
                }
            }
        }

        // Bus shorthand blocks: empty-block and unknown-field validation.
        for (bus_key, valid_fields) in
            [("pci", PCI_BIND_FIELDS), ("usb", USB_BIND_FIELDS), ("acpi", ACPI_BIND_FIELDS)]
        {
            if let Some(bus_obj) = bind_obj.get(bus_key).and_then(|v| v.as_object()) {
                let mut bus_path = bind_path.to_vec();
                bus_path.push(PathSeg::Key(bus_key.into()));
                if bus_obj.is_empty() {
                    self.emit(
                        "empty-block",
                        LintLevel::Error,
                        format!("Empty '{bus_key}: {{}}' block is redundant and can be removed."),
                        self.spans.entry_span(&bus_path),
                    );
                } else {
                    for key in bus_obj.keys() {
                        if !valid_fields.contains(&key.as_str()) {
                            let mut field_path = bus_path.clone();
                            field_path.push(PathSeg::Key(key.clone()));
                            self.emit(
                                "unknown-field",
                                LintLevel::Error,
                                format!("Unknown field '{key}' in '{bus_key}' bind block."),
                                self.spans.key_span(&field_path),
                            );
                        }
                    }
                }
            }
        }

        // 17. legacy-vid-pid-did (top-level on bind object only; never inside pci/usb)
        for &key in LEGACY_PDEV_FIELDS {
            if bind_obj.contains_key(key) {
                let mut p = bind_path.to_vec();
                p.push(PathSeg::Key(key.into()));
                self.emit(
                    "legacy-vid-pid-did",
                    LintLevel::Error,
                    format!(
                        "Legacy platform-device field '{key}' is no longer supported; match on 'compat' instead."
                    ),
                    self.spans.entry_span(&p),
                );
            }
        }

        // 19. deprecated-alias: bind.name
        if bind_obj.contains_key("name") {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("name".into()));
            self.emit(
                "deprecated-alias",
                LintLevel::Error,
                "Deprecated alias 'bind.name'; use top-level 'composite_name' instead.".to_string(),
                self.spans.key_span(&p),
            );
        }

        // Recurse into `one_of`.
        if let Some(one_of) = bind_obj.get("one_of").and_then(|v| v.as_array()) {
            let mut one_of_path = bind_path.to_vec();
            one_of_path.push(PathSeg::Key("one_of".into()));
            if one_of.is_empty() {
                self.emit(
                    "empty-block",
                    LintLevel::Error,
                    "Empty 'one_of: []' is invalid; remove it or add at least two alternatives."
                        .to_string(),
                    self.spans.entry_span(&one_of_path),
                );
            } else if one_of.len() == 1 {
                self.emit(
                    "single-branch-one-of",
                    LintLevel::Warning,
                    "Single-branch 'one_of' is redundant; flatten its rules directly into the enclosing bind block."
                        .to_string(),
                    self.spans.entry_span(&one_of_path),
                );
            }
            for (idx, alt) in one_of.iter().enumerate() {
                if let Some(alt_obj) = alt.as_object() {
                    let mut p = one_of_path.clone();
                    p.push(PathSeg::Index(idx));
                    self.lint_bind_object(alt_obj, &p);
                }
            }
        }
    }

    fn check_legacy_pci_fields(&mut self, obj: &Map<String, Value>, base_path: &[PathSeg]) {
        for &key in LEGACY_PCI_FIELDS {
            if obj.contains_key(key) {
                let mut p = base_path.to_vec();
                p.push(PathSeg::Key(key.into()));
                self.emit(
                    "legacy-pci-field",
                    LintLevel::Error,
                    format!(
                        "Legacy flat PCI field '{key}' is no longer supported; use structured 'pci: {{ ... }}' instead."
                    ),
                    self.spans.entry_span(&p),
                );
            }
        }
    }

    fn check_bind_protocol_in_capability(
        &mut self,
        obj: &Map<String, Value>,
        base_path: &[PathSeg],
        key: &str,
    ) {
        let Some(val) = obj.get(key) else {
            return;
        };
        let mut key_path = base_path.to_vec();
        key_path.push(PathSeg::Key(key.into()));
        match val {
            Value::String(name) if name.contains(".BIND_PROTOCOL.") => {
                self.emit(
                    "bind-protocol-in-service",
                    LintLevel::Error,
                    format!(
                        "Capability '{name}' contains '.BIND_PROTOCOL.'; put it in 'bind: {{ protocol: \"{name}\" }}' instead of '{key}'."
                    ),
                    self.spans.entry_span(&key_path),
                );
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    if let Some(name) = item.as_str()
                        && name.contains(".BIND_PROTOCOL.")
                    {
                        let mut item_path = key_path.clone();
                        item_path.push(PathSeg::Index(idx));
                        self.emit(
                            "bind-protocol-in-service",
                            LintLevel::Error,
                            format!(
                                "Capability '{name}' contains '.BIND_PROTOCOL.'; put it in 'bind: {{ protocol: \"{name}\" }}' instead of '{key}'."
                            ),
                            self.spans.entry_span(&item_path),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn check_legacy_platform_bind_protocol_value(
        &mut self,
        val: &Value,
        path: &[PathSeg],
        has_compat: bool,
    ) -> bool {
        match val {
            Value::String(s) if s.starts_with("fuchsia.platform.BIND_PROTOCOL.") => {
                let msg = if s == "fuchsia.platform.BIND_PROTOCOL.DEVICE" && has_compat {
                    "Legacy platform bind protocol 'fuchsia.platform.BIND_PROTOCOL.DEVICE' is redundant when 'compat' is present; remove it because 'compat' already uniquely identifies the platform device.".to_string()
                } else {
                    format!(
                        "Legacy platform bind protocol '{s}' is no longer supported; match on 'compat' or 'service: \"fuchsia.hardware.platform.device.Service\"' instead."
                    )
                };
                self.emit(
                    "legacy-platform-bind-protocol",
                    LintLevel::Error,
                    msg,
                    self.spans.entry_span(path),
                );
                true
            }
            Value::Array(items) => {
                let mut emitted = false;
                for (idx, item) in items.iter().enumerate() {
                    let mut item_path = path.to_vec();
                    item_path.push(PathSeg::Index(idx));
                    emitted |= self
                        .check_legacy_platform_bind_protocol_value(item, &item_path, has_compat);
                }
                emitted
            }
            _ => false,
        }
    }
}

/// Lints a single DML document string, echoing `filepath` verbatim on every
/// finding.
pub fn lint_str(filepath: &str, content: &str) -> Vec<LintFinding> {
    let parsed: Result<Value, serde_json5::Error> = serde_json5::from_str(content);
    let value = match parsed {
        Ok(v) => v,
        Err(err) => {
            let (line, col) = match &err {
                serde_json5::Error::Message { location: Some(loc), .. } => (loc.line, loc.column),
                _ => (1, 1),
            };
            return vec![LintFinding {
                filepath: filepath.to_string(),
                rule: "parse-error",
                level: LintLevel::Error,
                message: format!("JSON5 parse error: {err}"),
                line,
                col,
                end_line: line,
                end_col: col,
            }];
        }
    };

    let mut linter = Linter::new(filepath, content);
    match value.as_object() {
        Some(root) => linter.lint_root(root),
        None => {
            let span = linter.spans.value_span(&[]);
            linter.emit(
                "parse-error",
                LintLevel::Error,
                "Top-level DML value must be a JSON5 object.".to_string(),
                span,
            );
        }
    }

    linter.findings.sort_by(|a, b| {
        (a.line, a.col, a.end_line, a.end_col, a.rule, &a.message)
            .cmp(&(b.line, b.col, b.end_line, b.end_col, b.rule, &b.message))
    });
    linter.findings
}

/// Executes the `dmlc lint` CLI subcommand.
///
/// Returns `Ok(true)` if any `Error`-level findings were emitted, or `Ok(false)`
/// if all files are clean or only have `Warning`-level findings.
pub fn run_lint(args: &LintArgs) -> Result<bool, anyhow::Error> {
    if args.format != "text" && args.format != "json" {
        anyhow::bail!("Unsupported --format '{}': expected 'text' or 'json'", args.format);
    }

    let mut findings = Vec::new();
    for filepath in &args.files {
        let content = std::fs::read_to_string(filepath)
            .with_context(|| format!("Failed to read {filepath}"))?;
        findings.extend(lint_str(filepath, &content));
    }

    let formatted = if args.format == "json" {
        format!("{}\n", serde_json::to_string_pretty(&findings)?)
    } else {
        let mut out = String::new();
        for f in &findings {
            out.push_str(&format!(
                "{}:{}:{}: {}: {} [{}]\n",
                f.filepath,
                f.line,
                f.col,
                f.level.as_str(),
                f.message,
                f.rule
            ));
        }
        out
    };

    if let Some(output_path) = &args.output {
        std::fs::write(output_path, &formatted)
            .with_context(|| format!("Failed to write lint output to {}", output_path.display()))?;
    } else {
        print!("{formatted}");
    }

    let has_errors = findings.iter().any(|f| f.level == LintLevel::Error);
    Ok(has_errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_by_rule<'a>(findings: &'a [LintFinding], rule: &str) -> Vec<&'a LintFinding> {
        findings.iter().filter(|f| f.rule == rule).collect()
    }

    #[test]
    fn test_clean_driver_has_zero_findings() {
        let dml = r#"{
    name: "clean_driver",
    capabilities: [
        { service: "fuchsia.example.Service" },
    ],
    use: [
        { service: "fuchsia.driver.compat.Service" },
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
            bind: { compat: "vendor,clean-device" },
        },
        {
            name: "gpio-reset",
            service: "fuchsia.hardware.gpio.Service",
            availability: "optional",
        },
        {
            name: "gpio-init",
            service: "fuchsia.gpio.Init",
        },
    ],
    expose: [
        {
            service: "fuchsia.example.Service",
            from: "self",
        },
    ],
}"#;
        let findings = lint_str("src/drivers/clean/meta/clean.dml", dml);
        assert!(findings.is_empty(), "Expected 0 findings, got: {findings:?}");
    }

    #[test]
    fn test_board_and_shard_classification() {
        // Board shard has children/offer and no driver top-level validation error.
        let shard = r#"{
    children: [
        { name: "clock", compatible: "fuchsia,clock" },
    ],
}"#;
        assert!(lint_str("boards/foo/clock.shard.dml", shard).is_empty());

        // Board with `.dml` include, `program.driver_name`, removed `offers` alias + shorthand rule.
        let board = r#"{
    name: "test-board",
    include: [ "clock.shard.dml" ],
    program: {
        driver_name: "test_board",
        bind: {
            rules: {
                "fuchsia.COMPATIBLE": "fuchsia,board",
            },
        },
    },
    offers: [],
}"#;
        let findings = lint_str("boards/test/test-board.dml", board);
        let unknown = find_by_rule(&findings, "unknown-field");
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].level, LintLevel::Error);
        assert_eq!(unknown[0].line, 12);
        let shorthand = find_by_rule(&findings, "shorthand-in-rules");
        assert_eq!(shorthand.len(), 1);
        assert_eq!(shorthand[0].level, LintLevel::Error);
        assert_eq!(shorthand[0].line, 8);
    }

    #[test]
    fn test_parse_error_with_location() {
        let bad = "{\n  name: \"foo\",\n  broken: [\n}\n";
        let findings = lint_str("meta/bad.dml", bad);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule, "parse-error");
        assert_eq!(findings[0].level, LintLevel::Error);
        assert_eq!(findings[0].filepath, "meta/bad.dml");
        assert!(findings[0].line >= 3);
    }

    #[test]
    fn test_unknown_field_on_driver() {
        let dml = "{\n    name: \"drv\",\n    composite: \"bad\",\n}\n";
        let findings = lint_str("meta/drv.dml", dml);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule, "unknown-field");
        assert_eq!(findings[0].level, LintLevel::Error);
        assert_eq!(findings[0].line, 3);
        assert_eq!(findings[0].col, 5);
        assert_eq!(findings[0].end_line, 3);
        assert_eq!(findings[0].end_col, 14);
    }

    #[test]
    fn test_all_shorthand_rules_and_nested_one_of() {
        let all_keys = [
            "fuchsia.BIND_PROTOCOL",
            "fuchsia.Service",
            "fuchsia.COMPATIBLE",
            "fuchsia.pci.VID",
            "fuchsia.pci.DID",
            "fuchsia.pci.CLASS",
            "fuchsia.pci.SUBCLASS",
            "fuchsia.pci.INTERFACE",
            "fuchsia.usb.VID",
            "fuchsia.usb.PID",
            "fuchsia.usb.CLASS",
            "fuchsia.usb.SUBCLASS",
            "fuchsia.usb.PROTOCOL",
            "fuchsia.acpi.HID",
            "fuchsia.acpi.FIRST_CID",
            "fuchsia.acpi.BUS_TYPE",
            "fuchsia.NAME",
        ];
        assert_eq!(all_keys.len(), 17);

        for key in all_keys {
            let dml = format!(
                "{{ name: \"d\", program: {{ bind: {{ one_of: [ {{ rules: {{ \"{key}\": \"example\" }} }}, {{ compat: \"vendor,other\" }} ] }} }} }}"
            );
            let findings = lint_str("meta/d.dml", &dml);
            let hits = find_by_rule(&findings, "shorthand-in-rules");
            assert_eq!(hits.len(), 1, "Expected shorthand-in-rules for {key}, got {findings:?}");
            assert_eq!(hits[0].level, LintLevel::Error);
            assert!(
                find_by_rule(&findings, "legacy-bind-property").is_empty(),
                "Expected no legacy-bind-property overlap for {key}, got {findings:?}"
            );
        }

        // Custom and removed/relaxed rule keys without shorthand enforcement are allowed.
        for allowed in [
            "fuchsia.BIND_AUTOBIND",
            "fuchsia.pci.TOPO",
            "fuchsia.sdio.FUNCTION",
            "fuchsia.ID",
            "fuchsia.nand.CLASS",
        ] {
            let dml = format!(
                r#"{{ name: "d", program: {{ bind: {{ rules: {{ "{allowed}": 0 }} }} }} }}"#
            );
            assert!(
                lint_str("meta/d.dml", &dml).is_empty(),
                "Expected {allowed} to be allowed in rules"
            );
        }
    }

    #[test]
    fn test_shorthand_in_rules_skips_unrepresentable_and_populated() {
        // `rules["fuchsia.Service"]` with array or non-string cannot use
        // `service: ...` (`Option<String>`).
        for unrepresentable in [
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.Service": ["fuchsia.a.Service", "fuchsia.b.Service"] } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.Service": 1 } } } }"#,
        ] {
            let findings = lint_str("meta/d.dml", unrepresentable);
            assert!(
                find_by_rule(&findings, "shorthand-in-rules").is_empty(),
                "Expected no shorthand-in-rules for {unrepresentable}, got: {findings:?}"
            );
        }

        // Plain string `rules["fuchsia.Service"]` when `bind.service` is unset -> error.
        let service_scalar = r#"{
    name: "d",
    program: {
        bind: {
            rules: { "fuchsia.Service": "fuchsia.a.Service" },
        },
    },
}"#;
        let findings = lint_str("meta/d.dml", service_scalar);
        let hits = find_by_rule(&findings, "shorthand-in-rules");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].level, LintLevel::Error);

        // Plain string `rules["fuchsia.Service"]` when `bind.service` is already set -> skipped.
        let service_populated = r#"{
    name: "d",
    program: {
        bind: {
            service: "fuchsia.a.Service",
            rules: { "fuchsia.Service": "fuchsia.b.Service" },
        },
    },
}"#;
        assert!(
            find_by_rule(&lint_str("meta/d.dml", service_populated), "shorthand-in-rules")
                .is_empty()
        );

        // `protocol:` + `rules["fuchsia.BIND_PROTOCOL"]` (like fake_driver.dml) -> skipped.
        let fake_driver_pattern = r#"{
    name: "fake_driver",
    program: {
        bind: {
            protocol: "fuchsia.test.BIND_PROTOCOL.PARENT",
            rules: { "fuchsia.BIND_PROTOCOL": "fuchsia.test.BIND_PROTOCOL.DEVICE" },
        },
    },
}"#;
        assert!(lint_str("meta/fake_driver.dml", fake_driver_pattern).is_empty());

        // `compat:` accepts string and string array, but not numbers or objects.
        for representable_compat in [
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": "vendor,a" } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": ["vendor,a", "vendor,b"] } } } }"#,
        ] {
            let findings = lint_str("meta/d.dml", representable_compat);
            assert_eq!(
                find_by_rule(&findings, "shorthand-in-rules").len(),
                1,
                "Expected shorthand-in-rules for {representable_compat}, got: {findings:?}"
            );
        }
        for unrepresentable_compat in [
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": 1 } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": [1, 2] } } } }"#,
            r#"{ name: "d", program: { bind: { compat: "vendor,a", rules: { "fuchsia.COMPATIBLE": "vendor,b" } } } }"#,
        ] {
            let findings = lint_str("meta/d.dml", unrepresentable_compat);
            assert!(
                find_by_rule(&findings, "shorthand-in-rules").is_empty(),
                "Expected no shorthand-in-rules for {unrepresentable_compat}, got: {findings:?}"
            );
        }

        // Nested bus shorthand: populated `pci.vid` skips `fuchsia.pci.VID`, while unset `pci.did`
        // still flags `fuchsia.pci.DID`.
        let nested_bus = r#"{
    name: "d",
    program: {
        bind: {
            pci: { vid: "0x8086" },
            rules: {
                "fuchsia.pci.VID": "0x1234",
                "fuchsia.pci.DID": "0x5678",
            },
        },
    },
}"#;
        let bus_findings = lint_str("meta/d.dml", nested_bus);
        let bus_hits = find_by_rule(&bus_findings, "shorthand-in-rules");
        assert_eq!(bus_hits.len(), 1, "Expected only fuchsia.pci.DID to be flagged: {bus_hits:?}");
        assert!(bus_hits[0].message.contains("fuchsia.pci.DID"));

        // Populated `usb.vid` suppresses `fuchsia.usb.VID`, and
        // `node_name` suppresses `fuchsia.NAME`.
        let usb_populated = r#"{
    name: "d",
    program: {
        bind: {
            usb: { vid: "0x18d1" },
            rules: {
                "fuchsia.usb.VID": "0x1234",
            },
        },
    },
}"#;
        assert!(lint_str("meta/d.dml", usb_populated).is_empty());
        let node_name_populated = r#"{
    name: "d",
    program: {
        bind: {
            node_name: "foo",
            rules: { "fuchsia.NAME": "bar" },
        },
    },
}"#;
        assert!(lint_str("meta/d.dml", node_name_populated).is_empty());
    }

    #[test]
    fn test_legacy_pci_field() {
        let dml = r#"{
    name: "pci_drv",
    program: {
        bind: {
            pci_class: 1,
            pci_subclass: 2,
            pci_interface: 3,
        },
    },
}"#;
        let findings = lint_str("meta/pci.dml", dml);
        let hits = find_by_rule(&findings, "legacy-pci-field");
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(hits[0].line, 5);
        assert_eq!(hits[1].line, 6);
        assert_eq!(hits[2].line, 7);
    }

    #[test]
    fn test_bind_protocol_in_service() {
        let dml = r#"{
    name: "drv",
    use: [
        { name: "a", service: "fuchsia.acpi.BIND_PROTOCOL.DEVICE" },
        { name: "b", protocol: "fuchsia.usb.BIND_PROTOCOL.DEVICE" },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let hits = find_by_rule(&findings, "bind-protocol-in-service");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(hits[0].line, 4);
        assert_eq!(hits[1].line, 5);

        // `bind.protocol` legitimately holds BIND_PROTOCOL values.
        let valid_bind_proto = r#"{
    name: "drv",
    program: {
        bind: { protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE" },
    },
}"#;
        assert!(lint_str("meta/drv.dml", valid_bind_proto).is_empty());
    }

    #[test]
    fn test_legacy_platform_bind_protocol() {
        // Scalar protocol without compat -> suggests compat or pdev Service.
        let scalar_no_compat = r#"{
    name: "drv",
    program: {
        bind: { protocol: "fuchsia.platform.BIND_PROTOCOL.DEVICE" },
    },
}"#;
        let findings = lint_str("meta/drv.dml", scalar_no_compat);
        let hits = find_by_rule(&findings, "legacy-platform-bind-protocol");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);
        assert!(
            hits[0].message.contains("fuchsia.hardware.platform.device.Service"),
            "Unexpected message: {}",
            hits[0].message
        );

        // Scalar protocol == DEVICE with compat -> tells author to remove it.
        let scalar_with_compat = r#"{
    name: "drv",
    program: {
        bind: {
            compat: "vendor,dev",
            protocol: "fuchsia.platform.BIND_PROTOCOL.DEVICE",
        },
    },
}"#;
        let findings = lint_str("meta/drv.dml", scalar_with_compat);
        let hits = find_by_rule(&findings, "legacy-platform-bind-protocol");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);
        assert!(
            hits[0].message.contains("already uniquely identifies"),
            "Unexpected message: {}",
            hits[0].message
        );

        // Non-DEVICE platform protocol even with compat -> suggests compat or pdev Service.
        let misc_with_compat = r#"{
    name: "drv",
    program: {
        bind: {
            compat: "vendor,dev",
            protocol: "fuchsia.platform.BIND_PROTOCOL.MISC",
        },
    },
}"#;
        let findings = lint_str("meta/drv.dml", misc_with_compat);
        let hits = find_by_rule(&findings, "legacy-platform-bind-protocol");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert!(hits[0].message.contains("fuchsia.hardware.platform.device.Service"));

        // protocol (in bind), rules["fuchsia.BIND_PROTOCOL"], array, and one_of.
        let complex = r#"{
    name: "drv",
    use: [
        {
            name: "p0",
            primary: true,
            bind: {
                protocol: "fuchsia.platform.BIND_PROTOCOL.DEVICE",
            },
        },
        {
            name: "p1",
            service: "fuchsia.hardware.platform.device.Service",
            bind: {
                protocol: "fuchsia.platform.BIND_PROTOCOL.BUS",
                rules: {
                    "fuchsia.BIND_PROTOCOL": "fuchsia.platform.BIND_PROTOCOL.DEVICE",
                },
                one_of: [
                    {
                        protocol: [
                            "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                            "fuchsia.platform.BIND_PROTOCOL.DEVICE",
                        ],
                    },
                    {
                        protocol: "fuchsia.platform.BIND_PROTOCOL.MISC",
                    },
                ],
            },
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", complex);
        let hits = find_by_rule(&findings, "legacy-platform-bind-protocol");
        assert_eq!(hits.len(), 5, "Expected 5 findings, got: {hits:?}");
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));

        // Non-platform protocols must NOT trigger legacy-platform-bind-protocol.
        let clean = r#"{
    name: "drv",
    use: [
        {
            name: "acpi",
            primary: true,
            bind: {
                protocol: "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
            },
        },
    ],
}"#;
        assert!(
            find_by_rule(&lint_str("meta/drv.dml", clean), "legacy-platform-bind-protocol")
                .is_empty()
        );
    }

    #[test]
    fn test_legacy_platform_bind_protocol_in_rules_skips_shorthand() {
        // Legacy platform BIND_PROTOCOL in `rules` without `protocol:` must emit
        // `legacy-platform-bind-protocol` and NOT a contradictory `shorthand-in-rules`.
        for dml in [
            r#"{
    name: "drv",
    program: {
        bind: {
            rules: {
                "fuchsia.BIND_PROTOCOL": "fuchsia.platform.BIND_PROTOCOL.DEVICE",
            },
        },
    },
}"#,
            r#"{
    name: "drv",
    program: {
        bind: {
            rules: {
                "fuchsia.BIND_PROTOCOL": [
                    "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                    "fuchsia.platform.BIND_PROTOCOL.DEVICE",
                ],
            },
        },
    },
}"#,
        ] {
            let findings = lint_str("meta/drv.dml", dml);
            let legacy_hits = find_by_rule(&findings, "legacy-platform-bind-protocol");
            assert_eq!(
                legacy_hits.len(),
                1,
                "Expected legacy finding for {dml}, got: {findings:?}"
            );
            assert_eq!(legacy_hits[0].level, LintLevel::Error);
            assert!(
                find_by_rule(&findings, "shorthand-in-rules").is_empty(),
                "Expected no shorthand-in-rules for {dml}, got: {findings:?}"
            );
        }

        // Non-platform `fuchsia.BIND_PROTOCOL` in `rules` must still emit `shorthand-in-rules`.
        let non_platform = r#"{
    name: "drv",
    program: {
        bind: {
            rules: {
                "fuchsia.BIND_PROTOCOL": "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
            },
        },
    },
}"#;
        let findings = lint_str("meta/drv.dml", non_platform);
        assert!(find_by_rule(&findings, "legacy-platform-bind-protocol").is_empty());
        let shorthand_hits = find_by_rule(&findings, "shorthand-in-rules");
        assert_eq!(shorthand_hits.len(), 1, "Expected shorthand-in-rules, got: {findings:?}");
        assert_eq!(shorthand_hits[0].level, LintLevel::Error);
    }

    #[test]
    fn test_program_rules_runner_binary_empty() {
        let dml = r#"{
    name: "foo",
    program: {
        runner: "driver",
        binary: "driver/foo.so",
    },
}"#;
        let findings = lint_str("meta/foo.dml", dml);
        let runner = find_by_rule(&findings, "redundant-program-runner");
        assert_eq!(runner.len(), 1);
        assert_eq!(runner[0].level, LintLevel::Error);
        assert_eq!(runner[0].line, 4);
        let binary = find_by_rule(&findings, "redundant-program-binary");
        assert_eq!(binary.len(), 1);
        assert_eq!(binary[0].level, LintLevel::Error);
        assert_eq!(binary[0].line, 5);

        // When program.compat is set, binary is NOT flagged as redundant-program-binary.
        let compat_dml = r#"{
    name: "foo",
    program: {
        compat: "driver/foo.so",
        binary: "driver/foo.so",
    },
}"#;
        assert!(
            find_by_rule(&lint_str("meta/foo.dml", compat_dml), "redundant-program-binary")
                .is_empty()
        );

        // Empty program: {}
        let empty_prog = "{\n    name: \"foo\",\n    program: {},\n}\n";
        let empty_findings = lint_str("meta/foo.dml", empty_prog);
        assert_eq!(empty_findings.len(), 1);
        assert_eq!(empty_findings[0].rule, "empty-program");
        assert_eq!(empty_findings[0].level, LintLevel::Error);
        assert_eq!(empty_findings[0].line, 3);
    }

    #[test]
    fn test_generate_bind_rule_and_bind_service_rules() {
        let dml = r#"{
    name: "drv",
    use: [
        {
            name: "p",
            primary: true,
            service: "fuchsia.hardware.pci.Service",
            bind: { service: "fuchsia.hardware.pci.Service" },
        },
        {
            name: "child",
            bind: { service: "fuchsia.hardware.gpio.Service" },
        },
        {
            name: "meta",
            service: "fuchsia.boot.metadata.PartitionMap",
            generate_bind_rule: false,
        },
        {
            name: "meta2",
            service: "fuchsia.hardware.clock.Service",
            generate_bind_rule: true,
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let primary_dup = find_by_rule(&findings, "redundant-primary-bind-service");
        assert_eq!(primary_dup.len(), 1);
        assert_eq!(primary_dup[0].level, LintLevel::Error);
        assert_eq!(primary_dup[0].line, 8);

        let nested = find_by_rule(&findings, "nested-bind-service");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].level, LintLevel::Error);
        assert_eq!(nested[0].line, 12);

        let gen_findings = find_by_rule(&findings, "redundant-generate-bind-rule");
        assert_eq!(gen_findings.len(), 2);
        assert!(gen_findings.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(gen_findings[0].line, 17);
        assert_eq!(gen_findings[1].line, 22);

        // Primary parent with mismatching non-pdev top-level service and bind.service -> error.
        let mismatch = r#"{
    name: "drv",
    use: [
        {
            name: "p",
            primary: true,
            service: "fuchsia.hardware.pci.Service",
            bind: { service: "fuchsia.hardware.gpio.Service" },
        },
    ],
}"#;
        let mismatch_findings = lint_str("meta/drv.dml", mismatch);
        let mismatch_hits = find_by_rule(&mismatch_findings, "redundant-primary-bind-service");
        assert_eq!(mismatch_hits.len(), 1);
        assert_eq!(mismatch_hits[0].level, LintLevel::Error);
    }

    #[test]
    fn test_primary_pdev_service_allows_bind_service() {
        // `driver_compiler.rs` suppresses top-level `fuchsia.hardware.platform.device.Service`
        // from `primary_bind.service` and falls back to `bind.service`, so `bind.service` is NOT
        // redundant (and must not trigger `nested-bind-service` either).
        for valid_pdev in [
            r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            primary: true,
            service: "fuchsia.hardware.platform.device.Service",
            bind: { service: "fuchsia.hardware.platform.device.Service" },
        },
    ],
}"#,
            r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            primary: true,
            service: "fuchsia.hardware.platform.device.Service",
            bind: {
                compat: "vendor,dev",
                service: "fuchsia.hardware.platform.device.Service",
            },
        },
    ],
}"#,
            r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            primary: true,
            service: "fuchsia.hardware.platform.device.Service",
            bind: { service: "fuchsia.hardware.other.Service" },
        },
    ],
}"#,
            r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            primary: true,
            bind: { service: "fuchsia.hardware.platform.device.Service" },
        },
    ],
}"#,
        ] {
            let findings = lint_str("meta/drv.dml", valid_pdev);
            assert!(
                findings.is_empty(),
                "Expected no findings for primary pdev bind.service:\n{valid_pdev}\ngot: {findings:?}"
            );
        }

        // Non-primary parents do NOT suppress `fuchsia.hardware.platform.device.Service`, so
        // nesting `bind.service` on a non-primary named parent still triggers `nested-bind-service`.
        let non_primary_pdev = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            bind: { service: "fuchsia.hardware.platform.device.Service" },
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", non_primary_pdev);
        let nested = find_by_rule(&findings, "nested-bind-service");
        assert_eq!(nested.len(), 1, "Expected nested-bind-service, got: {findings:?}");
        assert_eq!(nested[0].level, LintLevel::Error);

        // Primary parent without top-level `service` and with a non-pdev `bind.service` still
        // triggers `nested-bind-service`.
        let primary_non_pdev = r#"{
    name: "drv",
    use: [
        {
            name: "pci",
            primary: true,
            bind: { service: "fuchsia.hardware.pci.Service" },
        },
    ],
}"#;
        let primary_findings = lint_str("meta/drv.dml", primary_non_pdev);
        let primary_nested = find_by_rule(&primary_findings, "nested-bind-service");
        assert_eq!(
            primary_nested.len(),
            1,
            "Expected nested-bind-service, got: {primary_findings:?}"
        );
        assert_eq!(primary_nested[0].level, LintLevel::Error);
    }

    #[test]
    fn test_duplicate_bare_service_required_vs_optional_and_init() {
        let dml = r#"{
    name: "drv",
    use: [
        { service: "fuchsia.hardware.clock.Service" },
        { service: "fuchsia.hardware.gpio.Service" },
        { service: "fuchsia.gpio.Init" },
        {
            name: "clk",
            service: "fuchsia.hardware.clock.Service",
        },
        {
            name: "gpio-opt",
            service: "fuchsia.hardware.gpio.Service",
            availability: "optional",
        },
        {
            name: "gpio-init",
            service: "fuchsia.gpio.Init",
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let dups = find_by_rule(&findings, "duplicate-bare-service");
        assert_eq!(dups.len(), 1, "Only required clock service should be flagged: {findings:?}");
        assert_eq!(dups[0].level, LintLevel::Error);
        assert_eq!(dups[0].line, 4);
    }

    #[test]
    fn test_include_shard_rules_and_exemption() {
        let dml = r#"{
    name: "compat_drv",
    include: [
        "//sdk/lib/driver/compat/compat.shard.cml",
        "sdk/lib/driver/compat/compat.shard.cml",
        "inspect/client.shard.cml",
        "syslog/client.shard.cml",
        "driver_component/driver.shard.cml",
        "driver/platform-device.shard.cml",
    ],
    program: {
        compat: "driver/compat_drv.so",
    },
}"#;
        let findings = lint_str("src/drivers/foo/meta/foo.dml", dml);
        assert_eq!(find_by_rule(&findings, "redundant-compat-shard").len(), 2);
        assert_eq!(find_by_rule(&findings, "redundant-default-shard").len(), 2);
        assert_eq!(find_by_rule(&findings, "redundant-driver-shard-with-compat").len(), 1);
        let pdev = find_by_rule(&findings, "redundant-pdev-shard");
        assert_eq!(pdev.len(), 1);
        assert_eq!(pdev[0].level, LintLevel::Error);

        // include_inspect: false suppresses inspect/client.shard.cml default-shard error.
        let no_inspect = r#"{
    name: "drv",
    include_inspect: false,
    include: [ "inspect/client.shard.cml" ],
}"#;
        assert!(
            find_by_rule(&lint_str("meta/drv.dml", no_inspect), "redundant-default-shard")
                .is_empty()
        );

        // Exempt test-pdev-driver.dml path.
        let pdev_test = r#"{
    name: "test_pdev_driver",
    include: [ "driver/platform-device.shard.cml" ],
}"#;
        assert!(
            lint_str("build/bazel/rules/drivers/tests/meta/test-pdev-driver.dml", pdev_test)
                .is_empty()
        );
    }

    #[test]
    fn test_legacy_vid_pid_did_errors_and_bus_exclusions() {
        // Removed top-level vid/pid/did/instance_id -> Error.
        let top_level_dml = r#"{
    name: "drv",
    program: {
        bind: {
            vid: 1,
            pid: 2,
            did: 3,
            instance_id: 4,
        },
    },
}"#;
        let top_findings = lint_str("meta/drv.dml", top_level_dml);
        let hits = find_by_rule(&top_findings, "legacy-vid-pid-did");
        assert_eq!(hits.len(), 4);
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));

        // pci/usb vid/pid/did must NOT be flagged!
        let bus_dml = r#"{
    name: "bus_drv",
    program: {
        bind: {
            pci: { vid: "0x8086", did: "0x1234" },
            usb: { vid: "0x18d1", pid: "0x4e11" },
        },
    },
}"#;
        assert!(lint_str("meta/bus.dml", bus_dml).is_empty());
    }

    #[test]
    fn test_removed_fields_deprecated_aliases_and_redundant_defaults_misc() {
        let dml = r#"{
    name: "my-drv",
    composite_name: "my_drv",
    include_inspect: true,
    driver_configs: [],
    capabilities: [
        {
            service: "fuchsia.sample.Service",
            metadata: { id: "fuchsia.sample.Metadata", schema: {} },
        },
    ],
    program: {
        bind: {
            name: "custom",
            match_name: true,
            transport: "Zircon",
            sdio: { function: 1 },
            id: 1,
            usb: { interface: 1 },
        },
    },
    use: [
        {
            instance_name: "p",
            service: "fuchsia.hardware.gpio.Service",
            availability: "required",
            transport: "Zircon",
            generate_bind_rules: true,
            bind: {},
        },
        {
            name: "b",
            bind: {
                banjo: "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
                transport: "Banjo",
            },
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);

        // Deprecated aliases (all Error): bind.name, use.instance_name, use.generate_bind_rules.
        let aliases = find_by_rule(&findings, "deprecated-alias");
        assert_eq!(aliases.len(), 3, "Got aliases: {aliases:?}");
        assert!(aliases.iter().all(|f| f.level == LintLevel::Error));

        // Legacy metadata schema capability -> Error.
        let legacy_meta = find_by_rule(&findings, "legacy-metadata-schema");
        assert_eq!(legacy_meta.len(), 1, "Got legacy_meta: {legacy_meta:?}");
        assert_eq!(legacy_meta[0].level, LintLevel::Error);

        // Removed/unknown fields (all Error): top-level driver_configs, program.bind.match_name,
        // program.bind.transport, program.bind.sdio, program.bind.id, usb.interface,
        // use[0].transport, use[1].bind.banjo, use[1].bind.transport -> 9 findings.
        let unknown = find_by_rule(&findings, "unknown-field");
        assert_eq!(unknown.len(), 9, "Got unknown: {unknown:?}");
        assert!(unknown.iter().all(|f| f.level == LintLevel::Error));

        // Redundant defaults (Error): composite_name == name.replace('-', "_"),
        // include_inspect: true, use[0].availability: "required", use[0].bind: {} -> 4 findings.
        let defaults = find_by_rule(&findings, "redundant-defaults-misc");
        assert_eq!(defaults.len(), 4, "Got defaults: {defaults:?}");
        assert!(defaults.iter().all(|f| f.level == LintLevel::Error));

        // Non-redundant composite_name (differs from name.replace('-', "_")) must NOT be flagged.
        let custom_comp = r#"{
    name: "aml-mipicsi",
    composite_name: "aml_mipi",
}"#;
        assert!(lint_str("meta/aml-mipicsi.dml", custom_comp).is_empty());
    }

    #[test]
    fn test_run_lint_json_output_and_exit_status() {
        let temp_dir = std::env::temp_dir().join("test_dmlc_run_lint_json");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let warn_path = temp_dir.join("warn.dml");
        std::fs::write(&warn_path, "{ name: \"w\", include: [] }\n").unwrap();
        let out_path = temp_dir.join("out.json");

        // Warning only -> returns Ok(false) (exit 0), but still writes JSON findings.
        let warn_args = LintArgs {
            format: "json".to_string(),
            output: Some(out_path.clone()),
            files: vec![warn_path.to_str().unwrap().to_string()],
        };
        assert!(!run_lint(&warn_args).unwrap());
        let json_str = std::fs::read_to_string(&out_path).unwrap();
        let decoded: Value = serde_json::from_str(&json_str).unwrap();
        let arr = decoded.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["level"], "warning");
        assert_eq!(arr[0]["rule"], "empty-block");
        assert_eq!(arr[0]["filepath"], warn_path.to_str().unwrap());

        // Error -> returns Ok(true) (exit 1).
        let err_path = temp_dir.join("err.dml");
        std::fs::write(&err_path, "{ name: \"e\", program: {} }\n").unwrap();
        let err_args = LintArgs {
            format: "json".to_string(),
            output: Some(out_path.clone()),
            files: vec![err_path.to_str().unwrap().to_string()],
        };
        assert!(run_lint(&err_args).unwrap());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
    #[test]
    fn test_constants_file_classification_and_unknown_field() {
        let valid_constants = r#"{
    include: [ "base.constants.dml" ],
    constants: {
        pci: {
            VID: { INTEL: 0x8086 },
        },
    },
}"#;
        for path in [
            "sdk/lib/driver/dml/pci.constants.dml",
            "sdk/lib/driver/dml/pci_constants.dml",
            "build/bazel/rules/drivers/tests/meta/test-constants.dml",
            "build/bazel/rules/drivers/tests/meta/test-constants-child.dml",
        ] {
            let findings = lint_str(path, valid_constants);
            assert!(
                findings.is_empty(),
                "Expected 0 findings for valid constants file {path}, got: {findings:?}"
            );
        }

        let invalid_constants = "{\n    constants: {\n        A: 1,\n    },\n    bogus: true,\n}\n";
        for path in [
            "sdk/lib/driver/dml/pci.constants.dml",
            "sdk/lib/driver/dml/pci_constants.dml",
            "build/bazel/rules/drivers/tests/meta/test-constants.dml",
        ] {
            let findings = lint_str(path, invalid_constants);
            let unknown = find_by_rule(&findings, "unknown-field");
            assert_eq!(unknown.len(), 1, "Expected unknown-field for {path}, got: {findings:?}");
            assert_eq!(unknown[0].level, LintLevel::Error);
            assert_eq!(unknown[0].line, 5);
            assert_eq!(unknown[0].col, 5);
            assert_eq!(unknown[0].end_line, 5);
            assert_eq!(unknown[0].end_col, 10);
        }

        // A `.constants.dml` / `_constants.dml` file with a driver field like `name` is still
        // classified as `FileKind::Constants` and flagged with `unknown-field`.
        let named_constants = "{\n    name: \"oops\",\n    constants: { A: 1 },\n}\n";
        for path in ["meta/foo.constants.dml", "meta/foo_constants.dml"] {
            let findings = lint_str(path, named_constants);
            let unknown = find_by_rule(&findings, "unknown-field");
            assert_eq!(unknown.len(), 1, "Expected unknown-field for {path}, got: {findings:?}");
            assert_eq!(unknown[0].level, LintLevel::Error);
            assert_eq!(unknown[0].line, 2);
        }

        // Empty and duplicate `include` entries are also checked in constants files.
        let empty_include_constants = "{\n    include: [],\n    constants: { A: 1 },\n}\n";
        let empty_findings = lint_str("meta/foo.constants.dml", empty_include_constants);
        let empty_hits = find_by_rule(&empty_findings, "empty-block");
        assert_eq!(empty_hits.len(), 1, "Expected empty-block, got: {empty_findings:?}");
        assert_eq!(empty_hits[0].level, LintLevel::Warning);
        assert_eq!(empty_hits[0].line, 2);

        let dup_include_constants = "{\n    include: [\n        \"a.constants.dml\",\n        \"a.constants.dml\",\n    ],\n    constants: { A: 1 },\n}\n";
        let dup_findings = lint_str("meta/foo.constants.dml", dup_include_constants);
        let dup_hits = find_by_rule(&dup_findings, "duplicate-include");
        assert_eq!(dup_hits.len(), 1, "Expected duplicate-include, got: {dup_findings:?}");
        assert_eq!(dup_hits[0].level, LintLevel::Error);
        assert_eq!(dup_hits[0].line, 4);
    }

    #[test]
    fn test_driver_with_inline_constants_and_constants_include() {
        let clean_driver = r#"{
    name: "pci_driver",
    include: [
        "driver/dml/pci.constants.dml",
        "//sdk/lib/driver/dml/pci_constants.dml",
        "test-constants.dml",
    ],
    constants: {
        LOCAL_DID: 0x1234,
    },
    program: {
        bind: {
            pci: {
                vid: "pci.VID.INTEL",
                did: "LOCAL_DID",
            },
        },
    },
}"#;
        let clean_findings = lint_str("src/drivers/pci/meta/pci_driver.dml", clean_driver);
        assert!(
            clean_findings.is_empty(),
            "Expected 0 findings for clean driver with constants, got: {clean_findings:?}"
        );

        // Including `.constants.dml` / `_constants.dml` / `test-constants.dml` must NOT classify
        // the driver as `FileKind::Board`; driver lint rules must still fire.
        let linted_driver = r#"{
    name: "pci_driver",
    include: [
        "//sdk/lib/driver/dml/pci_constants.dml",
        "foo.constants.dml",
        "test-constants.dml",
        "syslog/client.shard.cml",
    ],
    constants: {
        LOCAL_DID: 0x1234,
    },
    program: {
        bind: {
            rules: {
                "fuchsia.COMPATIBLE": "vendor,device",
            },
        },
    },
}"#;
        let findings = lint_str("src/drivers/pci/meta/pci_driver.dml", linted_driver);
        assert!(
            find_by_rule(&findings, "unknown-field").is_empty(),
            "Did not expect unknown-field on 'constants', got: {findings:?}"
        );
        let default_shard = find_by_rule(&findings, "redundant-default-shard");
        assert_eq!(default_shard.len(), 1, "Expected redundant-default-shard, got: {findings:?}");
        assert_eq!(default_shard[0].level, LintLevel::Error);
        let shorthand = find_by_rule(&findings, "shorthand-in-rules");
        assert_eq!(shorthand.len(), 1, "Expected shorthand-in-rules, got: {findings:?}");
        assert_eq!(shorthand[0].level, LintLevel::Error);
    }

    #[test]
    fn test_board_shard_with_constants_stays_board() {
        let board_shard = r#"{
    include: [ "g12b-clk.constants.dml" ],
    constants: {
        local_clk: { AUDIO: 1 },
    },
    children: [
        { name: "audio", compatible: "vendor,audio" },
    ],
    offers: [],
}"#;
        let findings = lint_str("boards/vim3/audio.shard.dml", board_shard);
        let unknowns = find_by_rule(&findings, "unknown-field");
        assert_eq!(
            unknowns.len(),
            1,
            "Expected unknown-field for removed 'offers', got: {findings:?}"
        );
        assert_eq!(unknowns[0].level, LintLevel::Error);
        assert_eq!(unknowns[0].line, 9);
        assert!(unknowns[0].message.contains("board DML"));

        // Root board DML with inline `constants` is also valid under `BOARD_TOP_LEVEL_FIELDS`.
        let root_board = r#"{
    name: "vim3",
    include: [ "audio.shard.dml", "g12b-clk.constants.dml" ],
    constants: {
        board_clk: { MAIN: 2 },
    },
    children: [
        { name: "clock", compatible: "vendor,clock" },
    ],
}"#;
        let root_findings = lint_str("boards/vim3/vim3.dml", root_board);
        assert!(
            root_findings.is_empty(),
            "Expected 0 findings for root board DML with constants, got: {root_findings:?}"
        );
    }

    #[test]
    fn test_board_unknown_fields_and_duplicate_child_name() {
        let clean_board = r##"{
    name: "clean-board",
    include: [ "sub.shard.dml" ],
    program: {
        driver_name: "clean_board",
        bind: {
            service: "fuchsia.hardware.platform.bus.Service",
            compat: "vendor,clean-board",
        },
    },
    children: [
        {
            name: "clock",
            id: 1,
            url: "fuchsia-pkg://fuchsia.com/clock#meta/clock.cm",
            compatible: "vendor,clock",
            disabled: false,
            driver_host: "#core",
            publish_priority: 10,
            metadata: [],
        },
        {
            name: "gpio",
            compatible: "vendor,gpio",
        },
    ],
    iommus: [
        {
            name: "smmu0",
            arm_smmu: { base_address: 4096 },
        },
        {
            name: "stub0",
            stub_iommu: {},
        },
    ],
    offer: [
        {
            from: "#clock",
            to: "#gpio",
            driver_config: "vendor.gpio.Config",
            custom_extra_field: 42,
        },
    ],
}"##;
        let clean_findings = lint_str("boards/clean/clean.dml", clean_board);
        assert!(clean_findings.is_empty(), "Expected clean board, got: {clean_findings:?}");

        let bad_board = r##"{
    name: "bad-board",
    bogus_top: 1,
    children: [
        {
            name: "dup-dev",
            compatible: "vendor,a",
            bogus_child: true,
        },
        {
            name: "dup-dev",
            compatible: "vendor,b",
        },
    ],
    iommus: [
        {
            name: "smmu0",
            stub_iommu: {},
            bogus_iommu: 3,
        },
    ],
    offer: [
        {
            from: "parent",
            to: "#dup-dev",
            driver_config: "vendor.dev.Config",
            extra_allowed_field: "ok",
        },
    ],
}"##;
        let findings = lint_str("boards/bad/bad.dml", bad_board);
        let unknowns = find_by_rule(&findings, "unknown-field");
        assert_eq!(unknowns.len(), 3, "Expected 3 unknown-field findings, got: {unknowns:?}");
        assert!(unknowns.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(unknowns[0].line, 3);
        assert_eq!(unknowns[0].col, 5);
        assert_eq!(unknowns[0].end_col, 14);
        assert_eq!(unknowns[1].line, 8);
        assert_eq!(unknowns[1].col, 13);
        assert_eq!(unknowns[1].end_col, 24);
        assert_eq!(unknowns[2].line, 19);
        assert_eq!(unknowns[2].col, 13);
        assert_eq!(unknowns[2].end_col, 24);

        let dups = find_by_rule(&findings, "duplicate-child-name");
        assert_eq!(dups.len(), 1, "Expected 1 duplicate-child-name, got: {dups:?}");
        assert_eq!(dups[0].level, LintLevel::Error);
        assert_eq!(dups[0].line, 11);
    }

    #[test]
    fn test_board_legacy_pdev_offer_fields_and_sdio_exclusion() {
        let board = r##"{
    children: [
        { name: "wifi", compatible: "vendor,wifi" },
    ],
    offer: [
        {
            name: "sdio-fn1",
            service: "fuchsia.hardware.sdio.Service",
            from: "parent",
            to: "#wifi",
            constraints: {
                vid: 720,
                pid: 17281,
                function: 1,
            },
        },
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            from: "parent",
            to: "#wifi",
            vid: 1,
            constraints: {
                pid: 2,
                did: 3,
            },
            properties: {
                instance_id: 0,
            },
        },
    ],
}"##;
        let findings = lint_str("boards/foo/wifi.shard.dml", board);
        let hits = find_by_rule(&findings, "legacy-vid-pid-did");
        assert_eq!(hits.len(), 4, "Expected 4 legacy-vid-pid-did findings, got: {findings:?}");
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(hits[0].line, 22);
        assert_eq!(hits[1].line, 24);
        assert_eq!(hits[2].line, 25);
        assert_eq!(hits[3].line, 28);
    }

    #[test]
    fn test_duplicate_parent_name() {
        // Non-primary duplicate service entries -> Error on second entry.
        let dup_non_primary = r#"{
    name: "drv",
    use: [
        {
            name: "gpio-a",
            service: "fuchsia.hardware.gpio.Service",
        },
        {
            name: "gpio-a",
            service: "fuchsia.hardware.clock.Service",
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dup_non_primary);
        let hits = find_by_rule(&findings, "duplicate-parent-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);
        assert_eq!(hits[0].line, 9);

        // Service-only non-primary entry sharing primary parent name (e.g. dwc2/max98373) -> Warning.
        let primary_service_split = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.boot.metadata.MacAddressMetadata",
        },
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
            bind: { compat: "vendor,dev" },
        },
    ],
}"#;
        let split_findings = lint_str("meta/drv.dml", primary_service_split);
        let split_hits = find_by_rule(&split_findings, "duplicate-parent-name");
        assert_eq!(split_hits.len(), 1, "Got: {split_findings:?}");
        assert_eq!(split_hits[0].level, LintLevel::Warning);
        assert_eq!(split_hits[0].line, 5);

        // Non-primary entry with `bind` sharing primary parent name -> Error (bind rules dropped).
        let primary_bind_conflict = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
            bind: { compat: "vendor,dev" },
        },
        {
            name: "pdev",
            bind: { rules: { "fuchsia.ID": 1 } },
        },
    ],
}"#;
        let conflict_findings = lint_str("meta/drv.dml", primary_bind_conflict);
        let conflict_hits = find_by_rule(&conflict_findings, "duplicate-parent-name");
        assert_eq!(conflict_hits.len(), 1, "Got: {conflict_findings:?}");
        assert_eq!(conflict_hits[0].level, LintLevel::Error);
        assert_eq!(conflict_hits[0].line, 11);

        // Non-primary `.Init` colliding with primary parent name -> Error (dropped from both
        // bind rules and CML).
        let primary_init_conflict = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
            bind: { compat: "vendor,dev" },
        },
        {
            name: "pdev",
            service: "fuchsia.gpio.Init",
        },
    ],
}"#;
        let init_conflict_findings = lint_str("meta/drv.dml", primary_init_conflict);
        let init_conflict_hits = find_by_rule(&init_conflict_findings, "duplicate-parent-name");
        assert_eq!(init_conflict_hits.len(), 1, "Got: {init_conflict_findings:?}");
        assert_eq!(init_conflict_hits[0].level, LintLevel::Error);
        assert_eq!(init_conflict_hits[0].line, 11);

        // Multiple `primary: true` entries with distinct parent names -> duplicate-primary-parent Error.
        let distinct_primaries = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
            bind: { compat: "vendor,dev" },
        },
        {
            name: "i2c",
            service: "fuchsia.hardware.i2c.Service",
            primary: true,
        },
    ],
}"#;
        let distinct_primary_findings = lint_str("meta/drv.dml", distinct_primaries);
        let distinct_primary_hits =
            find_by_rule(&distinct_primary_findings, "duplicate-primary-parent");
        assert_eq!(distinct_primary_hits.len(), 1, "Got: {distinct_primary_findings:?}");
        assert_eq!(distinct_primary_hits[0].level, LintLevel::Error);
        assert_eq!(distinct_primary_hits[0].line, 13);
        assert!(find_by_rule(&distinct_primary_findings, "duplicate-parent-name").is_empty());

        // Multiple `primary: true` entries with the same parent name -> single
        // `duplicate-primary-parent` Error (not double-reported as `duplicate-parent-name`).
        let same_name_primaries = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            primary: true,
        },
        {
            name: "pdev",
            service: "fuchsia.hardware.i2c.Service",
            primary: true,
        },
    ],
}"#;
        let same_name_findings = lint_str("meta/drv.dml", same_name_primaries);
        let same_name_primary_hits = find_by_rule(&same_name_findings, "duplicate-primary-parent");
        assert_eq!(same_name_primary_hits.len(), 1, "Got: {same_name_findings:?}");
        assert_eq!(same_name_primary_hits[0].level, LintLevel::Error);
        assert_eq!(same_name_primary_hits[0].line, 12);
        assert!(find_by_rule(&same_name_findings, "duplicate-parent-name").is_empty());
    }

    #[test]
    fn test_optional_primary_parent_and_unnamed_use_bind() {
        let dml = r#"{
    name: "drv",
    use: [
        {
            name: "pdev",
            service: "fuchsia.hardware.platform.device.Service",
            availability: "optional",
            primary: true,
            bind: { compat: "vendor,dev" },
        },
        {
            service: "fuchsia.hardware.gpio.Service",
            bind: { rules: { "fuchsia.ID": 1 } },
        },
        {
            service: "fuchsia.hardware.clock.Service",
            primary: true,
        },
        {
            service: "fuchsia.hardware.i2c.Service",
            primary: true,
            bind: { rules: { "fuchsia.ID": 2 } },
        },
        {
            service: "fuchsia.gpio.Init",
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);

        let opt_primary = find_by_rule(&findings, "optional-primary-parent");
        assert_eq!(opt_primary.len(), 1, "Got: {findings:?}");
        assert_eq!(opt_primary[0].level, LintLevel::Error);
        assert_eq!(opt_primary[0].line, 7);

        let unnamed = find_by_rule(&findings, "unnamed-use-bind");
        assert_eq!(unnamed.len(), 4, "Got: {findings:?}");
        assert!(unnamed.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(unnamed[0].line, 13);
        assert_eq!(unnamed[1].line, 17);
        assert_eq!(unnamed[2].line, 19);
        assert_eq!(unnamed[3].line, 25);
        assert!(
            unnamed[2].message.contains("'primary: true' and 'bind'"),
            "Unexpected message: {}",
            unnamed[2].message
        );
    }

    #[test]
    fn test_empty_blocks_and_single_branch_one_of() {
        let dml = r#"{
    name: "drv",
    include: [],
    program: {
        bind: {
            rules: {},
            pci: {},
            usb: {},
            acpi: {},
            one_of: [],
        },
    },
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let empty = find_by_rule(&findings, "empty-block");
        assert_eq!(empty.len(), 6, "Expected 6 empty-block findings, got: {empty:?}");
        // include: [] -> Warning (line 3); rules/pci/usb/acpi/one_of -> Error (lines 6..10).
        assert_eq!(empty[0].level, LintLevel::Warning);
        assert_eq!(empty[0].line, 3);
        for (i, expected_line) in (6..=10).enumerate() {
            assert_eq!(empty[i + 1].level, LintLevel::Error);
            assert_eq!(empty[i + 1].line, expected_line);
        }

        // Single-branch one_of -> Warning (and still recurses into its branch!).
        let single_one_of = r#"{
    name: "drv",
    program: {
        bind: {
            one_of: [
                {
                    rules: { "fuchsia.COMPATIBLE": "vendor,dev" },
                },
            ],
        },
    },
}"#;
        let single_findings = lint_str("meta/drv.dml", single_one_of);
        let single_hits = find_by_rule(&single_findings, "single-branch-one-of");
        assert_eq!(single_hits.len(), 1);
        assert_eq!(single_hits[0].level, LintLevel::Warning);
        assert_eq!(single_hits[0].line, 5);
        assert_eq!(find_by_rule(&single_findings, "shorthand-in-rules").len(), 1);

        // Two-branch one_of -> clean.
        let two_branches = r#"{
    name: "drv",
    program: {
        bind: {
            one_of: [
                { compat: "vendor,a" },
                { compat: "vendor,b" },
            ],
        },
    },
}"#;
        assert!(lint_str("meta/drv.dml", two_branches).is_empty());
    }

    #[test]
    fn test_bus_bind_unknown_fields() {
        let dml = r#"{
    name: "drv",
    program: {
        bind: {
            pci: { vid: "0x8086", revision: 1, topo: "0x0000aa" },
            usb: { vid: "0x18d1", interface_number: 0, interface: 1, bind_protocol: "p" },
            acpi: { hid: "PNP0501", bogus_acpi: 3 },
        },
    },
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let unknowns = find_by_rule(&findings, "unknown-field");
        assert_eq!(unknowns.len(), 6, "Got: {unknowns:?}");
        assert!(unknowns.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(unknowns[0].line, 5);
        assert_eq!(unknowns[1].line, 5);
        assert_eq!(unknowns[2].line, 6);
        assert_eq!(unknowns[3].line, 6);
        assert_eq!(unknowns[4].line, 6);
        assert_eq!(unknowns[5].line, 7);
    }

    #[test]
    fn test_duplicate_include_driver_and_board() {
        let driver = r#"{
    name: "drv",
    include: [
        "driver_component/power_managed_dispatchers.shard.cml",
        "driver_component/power_managed_dispatchers.shard.cml",
    ],
}"#;
        let driver_findings = lint_str("meta/drv.dml", driver);
        let driver_hits = find_by_rule(&driver_findings, "duplicate-include");
        assert_eq!(driver_hits.len(), 1);
        assert_eq!(driver_hits[0].level, LintLevel::Error);
        assert_eq!(driver_hits[0].line, 5);

        let board = r#"{
    name: "brd",
    include: [
        "clock.shard.dml",
        "gpio.shard.dml",
        "clock.shard.dml",
    ],
}"#;
        let board_findings = lint_str("boards/brd/brd.dml", board);
        let board_hits = find_by_rule(&board_findings, "duplicate-include");
        assert_eq!(board_hits.len(), 1);
        assert_eq!(board_hits[0].level, LintLevel::Error);
        assert_eq!(board_hits[0].line, 6);
    }

    #[test]
    fn test_duplicate_use_entry_and_no_double_report() {
        let dml = r#"{
    name: "drv",
    use: [
        { service: "fuchsia.a.Service" },
        { service: "fuchsia.a.Service" },
        { protocol: "fuchsia.b.Protocol" },
        { protocol: [ "fuchsia.b.Protocol", "fuchsia.c.Protocol", "fuchsia.c.Protocol" ] },
        { service: [ "fuchsia.d.Service", "fuchsia.d.Service" ] },
        { protocol: "fuchsia.e.Protocol", from: "framework" },
        { protocol: "fuchsia.e.Protocol", from: "parent" },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);
        let dups = find_by_rule(&findings, "duplicate-use-entry");
        assert_eq!(dups.len(), 4, "Got: {findings:?}");
        assert!(dups.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(dups[0].line, 5);
        assert_eq!(dups[1].line, 7);
        assert_eq!(dups[2].line, 7);
        assert_eq!(dups[3].line, 8);

        // Bare service colliding with a required named parent emits ONLY `duplicate-bare-service`,
        // never double-reported as `duplicate-use-entry`.
        let named_collision = r#"{
    name: "drv",
    use: [
        { name: "clk", service: "fuchsia.hardware.clock.Service" },
        { service: "fuchsia.hardware.clock.Service" },
        { service: "fuchsia.hardware.clock.Service" },
    ],
}"#;
        let collision_findings = lint_str("meta/drv.dml", named_collision);
        assert_eq!(find_by_rule(&collision_findings, "duplicate-bare-service").len(), 2);
        assert!(find_by_rule(&collision_findings, "duplicate-use-entry").is_empty());
    }

    #[test]
    fn test_redundant_compat_binary() {
        let redundant = r#"{
    name: "compat_drv",
    program: {
        compat: "driver/compat_drv.so",
        binary: "driver/compat.so",
    },
}"#;
        let findings = lint_str("meta/compat_drv.dml", redundant);
        let hits = find_by_rule(&findings, "redundant-compat-binary");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);
        assert_eq!(hits[0].line, 5);

        // Without `program.compat`, `binary: "driver/compat.so"` is not flagged.
        let no_compat = r#"{
    name: "other",
    program: {
        binary: "driver/compat.so",
    },
}"#;
        assert!(lint_str("meta/other.dml", no_compat).is_empty());
    }

    #[test]
    fn test_legacy_bind_properties_and_disjoint_from_shorthand() {
        let warning_keys = [
            "fuchsia.BIND_COMPOSITE",
            "fuchsia.BIND_ACPI_ID",
            "fuchsia.BIND_SERIAL_CLASS",
            "fuchsia.test.TEST_CHILD",
        ];
        for key in warning_keys {
            assert!(
                shorthand_for_rule_key(key).is_none(),
                "Legacy key {key} must not overlap shorthand_for_rule_key"
            );
            let dml =
                format!(r#"{{ name: "d", program: {{ bind: {{ rules: {{ "{key}": 1 }} }} }} }}"#);
            let findings = lint_str("meta/d.dml", &dml);
            let hits = find_by_rule(&findings, "legacy-bind-property");
            assert_eq!(hits.len(), 1, "Expected legacy-bind-property for {key}, got {findings:?}");
            assert_eq!(hits[0].level, LintLevel::Warning);
            assert!(find_by_rule(&findings, "shorthand-in-rules").is_empty());
            if key == "fuchsia.BIND_SERIAL_CLASS" {
                assert!(hits[0].message.contains("fuchsia.serial.CLASS"));
            }
        }

        let error_keys = [
            "fuchsia.BIND_INIT_STEP",
            "fuchsia.BIND_PLATFORM_DEV_INTERRUPT_ID",
            "fuchsia.BIND_PCI_REVISION",
            "fuchsia.BIND_USB_INTERFACE_NUMBER",
            "fuchsia.BIND_PLATFORM_DEV_VID",
            "fuchsia.BIND_PLATFORM_DEV_PID",
            "fuchsia.BIND_PLATFORM_DEV_DID",
            "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID",
        ];
        for key in error_keys {
            assert!(
                shorthand_for_rule_key(key).is_none(),
                "Legacy key {key} must not overlap shorthand_for_rule_key"
            );
            let dml =
                format!(r#"{{ name: "d", program: {{ bind: {{ rules: {{ "{key}": 1 }} }} }} }}"#);
            let findings = lint_str("meta/d.dml", &dml);
            let hits = find_by_rule(&findings, "legacy-bind-property");
            assert_eq!(hits.len(), 1, "Expected legacy-bind-property for {key}, got {findings:?}");
            assert_eq!(hits[0].level, LintLevel::Error);
            assert!(find_by_rule(&findings, "shorthand-in-rules").is_empty());
        }

        // `fuchsia.BIND_PLATFORM_DEV_*` combined with `compat:` escalates to Error.
        let pdev_with_compat = r#"{
    name: "d",
    program: {
        bind: {
            one_of: [
                { compat: "vendor,dev" },
                {
                    rules: {
                        "fuchsia.BIND_PLATFORM_DEV_VID": 1,
                        "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID": 0,
                    },
                },
            ],
        },
    },
}"#;
        let compat_findings = lint_str("meta/d.dml", pdev_with_compat);
        let compat_hits = find_by_rule(&compat_findings, "legacy-bind-property");
        assert_eq!(compat_hits.len(), 2, "Got: {compat_findings:?}");
        assert!(compat_hits.iter().all(|f| f.level == LintLevel::Error));
    }

    #[test]
    fn test_composite_parent_node_name() {
        // 1. Non-composite `program.bind` `node_name` is allowed (even alongside other rules or arrays).
        let non_composite = r#"{
    name: "d",
    program: {
        bind: {
            service: "fuchsia.hardware.i2c.Service",
            node_name: ["temp-0", "temp-1"],
        },
    },
}"#;
        assert!(lint_str("meta/d.dml", non_composite).is_empty());

        // 2. Sole-property composite parent (`node_name == name`, no service/protocol/other fields)
        //    is allowed.
        let sole_parent = r#"{
    name: "d",
    use: [
        { name: "pdev", service: "fuchsia.hardware.platform.device.Service", primary: true, bind: { compat: "vendor,d" } },
        { name: "interrupt-controller-0", bind: { node_name: "interrupt-controller-0" } },
    ],
}"#;
        assert!(lint_str("meta/d.dml", sole_parent).is_empty());

        // 3. Composite parent with `service` + `bind: { node_name: "<same>" }` -> redundant-node-name.
        let with_service = r#"{
    name: "d",
    use: [
        { name: "pdev", service: "fuchsia.hardware.platform.device.Service", primary: true, bind: { compat: "vendor,d" } },
        { name: "register-reset", service: "fuchsia.hardware.registers.Service", bind: { node_name: "register-reset" } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", with_service);
        let hits = find_by_rule(&findings, "redundant-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 4. Composite parent with `bind: { node_name: "<same>", rules: { "fuchsia.ID": 0 } }` -> redundant-node-name.
        let with_rules = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        { name: "adc-0", bind: { node_name: "adc-0", rules: { "fuchsia.ID": 0 } } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", with_rules);
        let hits = find_by_rule(&findings, "redundant-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 5. Composite parent with `bind: { node_name: "<different>" }` -> invalid-node-name.
        let mismatched = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        { name: "interrupt-controller-0", bind: { node_name: "other" } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", mismatched);
        let hits = find_by_rule(&findings, "invalid-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 6. Composite parent with array `node_name` -> invalid-node-name.
        let array_name = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        { name: "interrupt-controller-0", bind: { node_name: ["interrupt-controller-0", "other"] } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", array_name);
        let hits = find_by_rule(&findings, "invalid-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 7. Composite parent with `one_of` branch containing redundant `node_name` -> redundant-node-name.
        let one_of_redundant = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        {
            name: "adc-0",
            bind: {
                one_of: [
                    { node_name: "adc-0", rules: { "fuchsia.ID": 0 } },
                    { node_name: "adc-0", rules: { "fuchsia.ID": 1 } },
                ],
            },
        },
    ],
}"#;
        let findings = lint_str("meta/d.dml", one_of_redundant);
        let hits = find_by_rule(&findings, "redundant-node-name");
        assert_eq!(hits.len(), 2, "Got: {findings:?}");
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));

        // 8. Primary parent with `service` + `node_name` and parent with `protocol` + `node_name`.
        let primary_and_proto = r#"{
    name: "d",
    use: [
        { name: "pdev", service: "fuchsia.hardware.platform.device.Service", primary: true, bind: { node_name: "pdev" } },
        { name: "proto-parent", protocol: "fuchsia.foo.Protocol", bind: { node_name: "proto-parent" } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", primary_and_proto);
        let hits = find_by_rule(&findings, "redundant-node-name");
        assert_eq!(hits.len(), 2, "Got: {findings:?}");
        assert!(hits.iter().all(|f| f.level == LintLevel::Error));

        // 9. Array `protocol` emits no `fuchsia.Service` bind rule in `driver_compiler`, so sole
        //    `bind: { node_name: "foo" }` is allowed (parity with `driver_compiler`).
        let array_proto_sole = r#"{
    name: "d",
    use: [
        { name: "pdev", service: "fuchsia.hardware.platform.device.Service", primary: true, bind: { compat: "vendor,d" } },
        { name: "foo", protocol: ["fuchsia.foo.A", "fuchsia.foo.B"], bind: { node_name: "foo" } },
    ],
}"#;
        assert!(lint_str("meta/d.dml", array_proto_sole).is_empty());

        // 10. 1-element array `node_name: ["x"]` on composite parent -> invalid-node-name.
        let single_elem_array = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        { name: "x", bind: { node_name: ["x"] } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", single_elem_array);
        let hits = find_by_rule(&findings, "invalid-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 11. Multi-branch `one_of: [{ node_name: "x" }, { compat: "vendor,a" }]` -> redundant-node-name.
        let one_of_mixed = r#"{
    name: "d",
    use: [
        { name: "pdev", primary: true, bind: { compat: "vendor,d" } },
        { name: "x", bind: { one_of: [ { node_name: "x" }, { compat: "vendor,a" } ] } },
    ],
}"#;
        let findings = lint_str("meta/d.dml", one_of_mixed);
        let hits = find_by_rule(&findings, "redundant-node-name");
        assert_eq!(hits.len(), 1, "Got: {findings:?}");
        assert_eq!(hits[0].level, LintLevel::Error);

        // 12. Sole-property primary parent `{ name: "foo", primary: true, bind: { node_name: "foo" } }` -> allowed.
        let sole_primary = r#"{
    name: "d",
    use: [
        { name: "foo", primary: true, bind: { node_name: "foo" } },
    ],
}"#;
        assert!(lint_str("meta/d.dml", sole_primary).is_empty());
    }

    #[test]
    fn test_capabilities_devfs_class_validation() {
        // Valid single string, array, and multiple entries with sibling service.
        let valid = r#"{
    name: "d",
    capabilities: [
        { service: "fuchsia.hardware.adc.Service" },
        { devfs_class: "adc" },
        { devfs_class: [ "audio-input", "audio-output", "midi" ] },
    ],
}"#;
        assert!(
            lint_str("meta/d.dml", valid).is_empty(),
            "Expected valid devfs_class entries to have 0 findings: {:?}",
            lint_str("meta/d.dml", valid)
        );

        // program.devfs_class_names rejected alone.
        let legacy_only = r#"{
    name: "d",
    program: {
        devfs_class_names: [ "gpio" ],
    },
}"#;
        let findings = lint_str("meta/d.dml", legacy_only);
        let legacy = find_by_rule(&findings, "legacy-program-devfs-class-names");
        assert_eq!(legacy.len(), 1, "Got: {findings:?}");
        assert_eq!(legacy[0].level, LintLevel::Error);
        assert_eq!(legacy[0].line, 4);
        assert!(legacy[0].message.contains("capabilities"));

        // program.devfs_class_names rejected alongside capabilities[].devfs_class.
        let legacy_and_cap = r#"{
    name: "d",
    program: {
        devfs_class_names: [ "gpio" ],
    },
    capabilities: [
        { devfs_class: "gpio" },
    ],
}"#;
        let findings = lint_str("meta/d.dml", legacy_and_cap);
        let legacy = find_by_rule(&findings, "legacy-program-devfs-class-names");
        assert_eq!(legacy.len(), 1, "Got: {findings:?}");
        assert_eq!(legacy[0].line, 4);

        // Empty array, empty string, wrong type, mixed keys, cross-entry dup, unknown.
        let bad = r#"{
    name: "d",
    capabilities: [
        { devfs_class: [] },
        { devfs_class: "" },
        { devfs_class: 42 },
        { service: "fuchsia.foo.Service", devfs_class: "adc" },
        {
            devfs_class: [
                "gpio",
                123,
                "",
                "gpio",
                "adc",
                "not-a-real-class",
            ],
        },
        { devfs_class: "also-unknown" },
    ],
}"#;
        let findings = lint_str("meta/d.dml", bad);

        let invalid = find_by_rule(&findings, "invalid-devfs-class");
        assert_eq!(invalid.len(), 6, "Got: {findings:?}");
        assert!(invalid.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(invalid[0].line, 4); // empty array
        assert_eq!(invalid[1].line, 5); // empty string
        assert_eq!(invalid[2].line, 6); // wrong type
        assert_eq!(invalid[3].line, 7); // mixed keys
        assert_eq!(invalid[4].line, 11); // non-string element
        assert_eq!(invalid[5].line, 12); // empty string element

        let dup = find_by_rule(&findings, "duplicate-devfs-class-name");
        assert_eq!(dup.len(), 2, "Got: {findings:?}");
        assert!(dup.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(dup[0].line, 13); // within-array duplicate
        assert!(dup[0].message.contains("'gpio'"));
        assert_eq!(dup[1].line, 14); // cross-entry duplicate
        assert!(dup[1].message.contains("'adc'"));

        let unknown = find_by_rule(&findings, "unknown-devfs-class-name");
        assert_eq!(unknown.len(), 2, "Got: {findings:?}");
        assert!(unknown.iter().all(|f| f.level == LintLevel::Error));
        assert_eq!(unknown[0].line, 15);
        assert!(unknown[0].message.contains("'not-a-real-class'"));
        assert!(
            unknown[0].message.contains("//src/devices/bin/driver_manager/devfs/class_names.h")
        );
        assert_eq!(unknown[1].line, 18);
        assert!(unknown[1].message.contains("'also-unknown'"));
    }
}
