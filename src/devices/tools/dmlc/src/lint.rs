// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::LintArgs;
use crate::json5_span::{Json5SpanIndex, PathSeg, Span};
use anyhow::Context;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashSet;

const COMPAT_SHARD_WITH_PREFIX: &str = "//sdk/lib/driver/compat/compat.shard.cml";
const COMPAT_SHARD_NO_PREFIX: &str = "sdk/lib/driver/compat/compat.shard.cml";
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
    "config",
    "facets",
    "driver_configs",
    "service_constraints",
];

/// Valid top-level fields on `ConstantsShard` in `src/devices/tools/dmlc/src/constants.rs`.
const CONSTANTS_TOP_LEVEL_FIELDS: &[&str] = &["include", "constants"];

const LEGACY_PCI_FIELDS: &[&str] = &["pci_class", "pci_subclass", "pci_interface"];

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
    ServiceSchema,
    Constants,
    Board,
    Driver,
}

fn is_constants_path(filepath: &str) -> bool {
    filepath.ends_with(".constants.dml") || filepath.ends_with("_constants.dml")
}

fn classify_file(filepath: &str, root: &Map<String, Value>) -> FileKind {
    if root.contains_key("service")
        && (root.contains_key("constraints")
            || root.contains_key("properties")
            || root.contains_key("defs"))
        && !root.contains_key("name")
    {
        return FileKind::ServiceSchema;
    }

    let is_shard_path = filepath.ends_with(".shard.dml");
    let has_board_fields = root.contains_key("children")
        || root.contains_key("offer")
        || root.contains_key("offers")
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
            Self::RuleValue => !val.is_null(),
            Self::ScalarString => val.is_string(),
            Self::StringRuleValue => is_string_rule_value(val),
        }
    }
}

fn is_string_rule_value(val: &Value) -> bool {
    match val {
        Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        Value::Object(map) => {
            map.len() == 1
                && map.get("neq").is_some_and(|neq_val| match neq_val {
                    Value::String(_) => true,
                    Value::Array(items) => !items.is_empty() && items.iter().all(Value::is_string),
                    _ => false,
                })
        }
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum ShorthandLocation {
    /// Top-level field on `DmlBind` (e.g. `service`, `compat`, `id`).
    Top(&'static str),
    /// Nested field inside a bus sub-object (e.g. `pci.vid`, `usb.vid`).
    Nested(&'static str, &'static str),
    /// `protocol` (also occupied by `banjo` or `usb.bind_protocol`).
    Protocol,
    /// `node_name` (also occupied by `match_name: true`).
    NodeName,
    /// `usb.interface_number` (also occupied by deprecated alias `usb.interface`).
    UsbInterfaceNumber,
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
            Self::Protocol => {
                has_field(bind_obj, "protocol")
                    || has_field(bind_obj, "banjo")
                    || has_nested("usb", "bind_protocol")
            }
            Self::NodeName => {
                has_field(bind_obj, "node_name")
                    || bind_obj.get("match_name") == Some(&Value::Bool(true))
            }
            Self::UsbInterfaceNumber => {
                has_nested("usb", "interface_number") || has_nested("usb", "interface")
            }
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
    use ShorthandLocation as Loc;
    use ShorthandValueKind as Kind;

    match key {
        "fuchsia.BIND_PROTOCOL" => {
            Some(ShorthandSpec::new("protocol: ...", Loc::Protocol, Kind::RuleValue))
        }
        "fuchsia.Service" => {
            Some(ShorthandSpec::new("service: ...", Loc::Top("service"), Kind::ScalarString))
        }
        "fuchsia.BIND_PLATFORM_DEV_VID" => {
            Some(ShorthandSpec::new("vid: ...", Loc::Top("vid"), Kind::RuleValue))
        }
        "fuchsia.BIND_PLATFORM_DEV_PID" => {
            Some(ShorthandSpec::new("pid: ...", Loc::Top("pid"), Kind::RuleValue))
        }
        "fuchsia.BIND_PLATFORM_DEV_DID" => {
            Some(ShorthandSpec::new("did: ...", Loc::Top("did"), Kind::RuleValue))
        }
        "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID" => {
            Some(ShorthandSpec::new("instance_id: ...", Loc::Top("instance_id"), Kind::RuleValue))
        }
        "fuchsia.COMPATIBLE" => {
            Some(ShorthandSpec::new("compat: ...", Loc::Top("compat"), Kind::StringRuleValue))
        }
        "fuchsia.BIND_PCI_VID" => Some(ShorthandSpec::new(
            "pci: { vid: ... }",
            Loc::Nested("pci", "vid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_DID" => Some(ShorthandSpec::new(
            "pci: { did: ... }",
            Loc::Nested("pci", "did"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_CLASS" => Some(ShorthandSpec::new(
            "pci: { class: ... }",
            Loc::Nested("pci", "class"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_SUBCLASS" => Some(ShorthandSpec::new(
            "pci: { subclass: ... }",
            Loc::Nested("pci", "subclass"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_INTERFACE" => Some(ShorthandSpec::new(
            "pci: { interface: ... }",
            Loc::Nested("pci", "interface"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_REVISION" => Some(ShorthandSpec::new(
            "pci: { revision: ... }",
            Loc::Nested("pci", "revision"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_PCI_TOPO" => Some(ShorthandSpec::new(
            "pci: { topo: ... }",
            Loc::Nested("pci", "topo"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_VID" => Some(ShorthandSpec::new(
            "usb: { vid: ... }",
            Loc::Nested("usb", "vid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_PID" => Some(ShorthandSpec::new(
            "usb: { pid: ... }",
            Loc::Nested("usb", "pid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_CLASS" => Some(ShorthandSpec::new(
            "usb: { class: ... }",
            Loc::Nested("usb", "class"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_SUBCLASS" => Some(ShorthandSpec::new(
            "usb: { subclass: ... }",
            Loc::Nested("usb", "subclass"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_PROTOCOL" => Some(ShorthandSpec::new(
            "usb: { protocol: ... }",
            Loc::Nested("usb", "protocol"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_USB_INTERFACE_NUMBER" => Some(ShorthandSpec::new(
            "usb: { interface_number: ... }",
            Loc::UsbInterfaceNumber,
            Kind::RuleValue,
        )),
        "fuchsia.BIND_SDIO_VID" => Some(ShorthandSpec::new(
            "sdio: { vid: ... }",
            Loc::Nested("sdio", "vid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_SDIO_PID" => Some(ShorthandSpec::new(
            "sdio: { pid: ... }",
            Loc::Nested("sdio", "pid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_SDIO_FUNCTION" => Some(ShorthandSpec::new(
            "sdio: { function: ... }",
            Loc::Nested("sdio", "function"),
            Kind::RuleValue,
        )),
        "fuchsia.acpi.HID" => Some(ShorthandSpec::new(
            "acpi: { hid: ... }",
            Loc::Nested("acpi", "hid"),
            Kind::RuleValue,
        )),
        "fuchsia.acpi.FIRST_CID" => Some(ShorthandSpec::new(
            "acpi: { first_cid: ... }",
            Loc::Nested("acpi", "first_cid"),
            Kind::RuleValue,
        )),
        "fuchsia.BIND_ACPI_BUS_TYPE" => Some(ShorthandSpec::new(
            "acpi: { bus_type: ... }",
            Loc::Nested("acpi", "bus_type"),
            Kind::RuleValue,
        )),
        "fuchsia.NAME" => {
            Some(ShorthandSpec::new("node_name: ...", Loc::NodeName, Kind::RuleValue))
        }
        "fuchsia.ID" => Some(ShorthandSpec::new("id: ...", Loc::Top("id"), Kind::RuleValue)),
        "fuchsia.BIND_NAND_CLASS" => {
            Some(ShorthandSpec::new("nand: ...", Loc::Top("nand"), Kind::RuleValue))
        }
        _ => None,
    }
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
            FileKind::ServiceSchema => {}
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
    }

    fn lint_board(&mut self, root: &Map<String, Value>) {
        if root.contains_key("offers") {
            let span = self.spans.key_span(&[PathSeg::Key("offers".into())]);
            self.emit(
                "deprecated-alias",
                LintLevel::Warning,
                "Deprecated alias 'offers'; use 'offer' instead.".to_string(),
                span,
            );
        }

        let name = root.get("name").and_then(|v| v.as_str());
        if let Some(comp_name) = root.get("composite_name").and_then(|v| v.as_str())
            && Some(comp_name) == name
        {
            let span = self.spans.entry_span(&[PathSeg::Key("composite_name".into())]);
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Warning,
                format!(
                    "Redundant 'composite_name: \"{comp_name}\"'; it already defaults to 'name'."
                ),
                span,
            );
        }

        if let Some(program) = root.get("program").and_then(|v| v.as_object()) {
            self.lint_program_bind(program, name);
        }

        if let Some(use_entries) = root.get("use").and_then(|v| v.as_array()) {
            self.lint_use_entries(use_entries, name, /* is_driver= */ false);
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
                LintLevel::Warning,
                "Redundant 'include_inspect: true'; 'inspect/client.shard.cml' is included by default."
                    .to_string(),
                span,
            );
        }
        if let Some(comp_name) = root.get("composite_name").and_then(|v| v.as_str())
            && Some(comp_name) == driver_name
        {
            let span = self.spans.entry_span(&[PathSeg::Key("composite_name".into())]);
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Warning,
                format!(
                    "Redundant 'composite_name: \"{comp_name}\"'; it already defaults to 'name'."
                ),
                span,
            );
        }

        let has_compat_program = root
            .get("program")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("compat"))
            .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));

        // Program rules (6, 7, 8, plus bind checks)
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
                }

                self.lint_program_bind(program, driver_name);
            }
        }

        // Include rules (13, 14, 15, 16)
        let include_inspect_enabled =
            root.get("include_inspect").and_then(|v| v.as_bool()).unwrap_or(true);
        if let Some(includes) = root.get("include").and_then(|v| v.as_array()) {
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
                        LintLevel::Warning,
                        format!(
                            "Avoid '{PDEV_SHARD}' in 'include'; declare platform-device 'use' entries directly in DML instead."
                        ),
                        span,
                    );
                }
            }
        }

        // Use rules (5, 9, 10, 11, 12, 19, 20, plus bind rules)
        if let Some(use_entries) = root.get("use").and_then(|v| v.as_array()) {
            self.lint_use_entries(use_entries, driver_name, /* is_driver= */ true);
        }
    }

    fn lint_program_bind(&mut self, program: &Map<String, Value>, driver_name: Option<&str>) {
        if let Some(req_val) = program.get("requirements") {
            let req_path =
                vec![PathSeg::Key("program".into()), PathSeg::Key("requirements".into())];
            self.emit(
                "deprecated-alias",
                LintLevel::Warning,
                "Deprecated alias 'program.requirements'; use 'program.bind' (or 'use' entries for composite parents) instead.".to_string(),
                self.spans.key_span(&req_path),
            );
            self.lint_bind_container(req_val, &req_path, driver_name);
        }

        if let Some(bind_val) = program.get("bind") {
            let bind_path = vec![PathSeg::Key("program".into()), PathSeg::Key("bind".into())];
            self.lint_bind_container(bind_val, &bind_path, driver_name);
        }
    }

    fn lint_bind_container(
        &mut self,
        bind_val: &Value,
        bind_path: &[PathSeg],
        driver_name: Option<&str>,
    ) {
        let Some(bind_obj) = bind_val.as_object() else {
            return;
        };
        if bind_obj.is_empty() {
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Warning,
                "Empty 'bind: {}' block is redundant and can be removed.".to_string(),
                self.spans.entry_span(bind_path),
            );
            return;
        }
        self.lint_bind_object(bind_obj, bind_path, driver_name, false);
    }

    fn lint_use_entries(
        &mut self,
        use_entries: &[Value],
        driver_name: Option<&str>,
        is_driver: bool,
    ) {
        // Pre-pass for duplicate-bare-service: collect services declared by required named parents.
        let mut required_named_services: HashSet<&str> = HashSet::new();
        if is_driver {
            for entry in use_entries {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let is_named = obj.get("name").and_then(|v| v.as_str()).is_some()
                    || obj.get("instance_name").and_then(|v| v.as_str()).is_some();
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
                if obj.contains_key("banjo")
                    || obj.contains_key("from")
                    || obj.contains_key("as")
                    || obj.contains_key("path")
                {
                    continue;
                }
                if let Some(svc) = obj.get("service").and_then(|v| v.as_str())
                    && !svc.ends_with(".Init")
                {
                    required_named_services.insert(svc);
                }
            }
        }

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

            // 19. deprecated-alias: instance_name, generate_bind_rules, requirements
            if obj.contains_key("instance_name") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("instance_name".into()));
                self.emit(
                    "deprecated-alias",
                    LintLevel::Warning,
                    "Deprecated alias 'instance_name'; use 'name' instead.".to_string(),
                    self.spans.key_span(&p),
                );
            }
            if obj.contains_key("generate_bind_rules") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("generate_bind_rules".into()));
                self.emit(
                    "deprecated-alias",
                    LintLevel::Warning,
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

            // 20. redundant-defaults-misc: availability: "required", default transport
            if obj.get("availability").and_then(|v| v.as_str()) == Some("required") {
                let mut p = entry_path.clone();
                p.push(PathSeg::Key("availability".into()));
                self.emit(
                    "redundant-defaults-misc",
                    LintLevel::Warning,
                    "Redundant 'availability: \"required\"'; 'required' is the default."
                        .to_string(),
                    self.spans.entry_span(&p),
                );
            }
            self.check_default_transport(obj, &entry_path);

            let is_primary = obj.get("primary").and_then(|v| v.as_bool()).unwrap_or(false);
            let is_named = obj.contains_key("name") || obj.contains_key("instance_name");
            let top_service = obj.get("service").and_then(|v| v.as_str());

            // 12. duplicate-bare-service
            if is_driver
                && let Some(svc) = top_service
                && !svc.ends_with(".Init")
                && !is_named
                && !is_primary
                && !obj.contains_key("bind")
                && !obj.contains_key("requirements")
                && !obj.contains_key("banjo")
                && !obj.contains_key("from")
                && !obj.contains_key("as")
                && !obj.contains_key("path")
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
            }

            // Check bind / requirements blocks inside use entry
            for bind_key in ["bind", "requirements"] {
                let Some(bind_val) = obj.get(bind_key) else {
                    continue;
                };
                let mut bind_path = entry_path.clone();
                bind_path.push(PathSeg::Key(bind_key.into()));

                if bind_key == "requirements" {
                    self.emit(
                        "deprecated-alias",
                        LintLevel::Warning,
                        "Deprecated alias 'requirements' in 'use' entry; use 'bind' instead."
                            .to_string(),
                        self.spans.key_span(&bind_path),
                    );
                }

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

                self.lint_bind_container(bind_val, &bind_path, driver_name);
            }
        }
    }

    fn lint_bind_object(
        &mut self,
        bind_obj: &Map<String, Value>,
        bind_path: &[PathSeg],
        driver_name: Option<&str>,
        compat_in_scope: bool,
    ) {
        let scope_has_compat = compat_in_scope || bind_obj_contains_compat(bind_obj);

        // 4. legacy-pci-field
        self.check_legacy_pci_fields(bind_obj, bind_path);

        // 5. bind-protocol-in-service (in bind.service only; bind.protocol legitimately holds BIND_PROTOCOL)
        self.check_bind_protocol_in_capability(bind_obj, bind_path, "service");

        // 3. shorthand-in-rules
        if let Some(rules) = bind_obj.get("rules").and_then(|v| v.as_object()) {
            for (key, val) in rules {
                if let Some(spec) = shorthand_for_rule_key(key)
                    && !spec.location.is_set_in(bind_obj)
                    && spec.value_kind.accepts(val)
                {
                    let mut p = bind_path.to_vec();
                    p.push(PathSeg::Key("rules".into()));
                    p.push(PathSeg::Key(key.clone()));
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

        // 17. legacy-vid-pid-did (top-level on bind object only; never inside pci/usb/sdio)
        for key in ["vid", "pid", "did"] {
            if bind_obj.contains_key(key) {
                let mut p = bind_path.to_vec();
                p.push(PathSeg::Key(key.into()));
                let (level, msg) = if scope_has_compat {
                    (
                        LintLevel::Error,
                        format!(
                            "Legacy platform-device field '{key}' cannot be combined with 'compat' in the same bind block or sibling 'one_of' branch; use 'compat' alone."
                        ),
                    )
                } else {
                    (
                        LintLevel::Warning,
                        format!(
                            "Legacy platform-device field '{key}' is deprecated; prefer matching on 'compat' instead."
                        ),
                    )
                };
                self.emit("legacy-vid-pid-did", level, msg, self.spans.entry_span(&p));
            }
        }

        // 18. match-name
        if bind_obj.get("match_name") == Some(&Value::Bool(true)) {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("match_name".into()));
            self.emit(
                "match-name",
                LintLevel::Warning,
                "Avoid 'match_name: true'; match on explicit properties or 'node_name' instead."
                    .to_string(),
                self.spans.entry_span(&p),
            );
        }

        // 19. deprecated-alias: usb.interface, bind.name
        if let Some(usb) = bind_obj.get("usb").and_then(|v| v.as_object())
            && usb.contains_key("interface")
        {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("usb".into()));
            p.push(PathSeg::Key("interface".into()));
            self.emit(
                "deprecated-alias",
                LintLevel::Warning,
                "Deprecated alias 'usb.interface'; use 'usb.interface_number' instead.".to_string(),
                self.spans.key_span(&p),
            );
        }
        if bind_obj.contains_key("name") {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("name".into()));
            self.emit(
                "deprecated-alias",
                LintLevel::Warning,
                "Deprecated alias 'bind.name'; use top-level 'composite_name' instead.".to_string(),
                self.spans.key_span(&p),
            );
        }

        // 20. redundant-defaults-misc: default transport, composite_name == name
        self.check_default_transport(bind_obj, bind_path);
        if let Some(comp_name) = bind_obj.get("composite_name").and_then(|v| v.as_str())
            && Some(comp_name) == driver_name
        {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("composite_name".into()));
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Warning,
                format!(
                    "Redundant 'composite_name: \"{comp_name}\"'; it already defaults to 'name'."
                ),
                self.spans.entry_span(&p),
            );
        }

        // Recurse into `primary` and `one_of`.
        if let Some(primary) = bind_obj.get("primary").and_then(|v| v.as_object()) {
            let mut p = bind_path.to_vec();
            p.push(PathSeg::Key("primary".into()));
            self.lint_bind_object(primary, &p, driver_name, scope_has_compat);
        }
        if let Some(one_of) = bind_obj.get("one_of").and_then(|v| v.as_array()) {
            for (idx, alt) in one_of.iter().enumerate() {
                if let Some(alt_obj) = alt.as_object() {
                    let mut p = bind_path.to_vec();
                    p.push(PathSeg::Key("one_of".into()));
                    p.push(PathSeg::Index(idx));
                    self.lint_bind_object(alt_obj, &p, driver_name, scope_has_compat);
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
                        "Capability '{name}' contains '.BIND_PROTOCOL.'; use 'banjo: \"{name}\"' instead of '{key}'."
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
                                "Capability '{name}' contains '.BIND_PROTOCOL.'; use 'banjo: \"{name}\"' instead of '{key}'."
                            ),
                            self.spans.entry_span(&item_path),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn check_default_transport(&mut self, obj: &Map<String, Value>, base_path: &[PathSeg]) {
        let Some(transport) = obj.get("transport").and_then(|v| v.as_str()) else {
            return;
        };
        let is_banjo = obj.contains_key("banjo");
        let is_redundant =
            (!is_banjo && transport == "Zircon") || (is_banjo && transport == "Banjo");
        if is_redundant {
            let mut p = base_path.to_vec();
            p.push(PathSeg::Key("transport".into()));
            self.emit(
                "redundant-defaults-misc",
                LintLevel::Warning,
                format!("Redundant default 'transport: \"{transport}\"'; it can be omitted."),
                self.spans.entry_span(&p),
            );
        }
    }
}

fn bind_obj_contains_compat(bind_obj: &Map<String, Value>) -> bool {
    if bind_obj.contains_key("compat") {
        return true;
    }
    if let Some(primary) = bind_obj.get("primary").and_then(|v| v.as_object())
        && bind_obj_contains_compat(primary)
    {
        return true;
    }
    if let Some(one_of) = bind_obj.get("one_of").and_then(|v| v.as_array())
        && one_of.iter().filter_map(|v| v.as_object()).any(bind_obj_contains_compat)
    {
        return true;
    }
    false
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
    include: [],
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
    fn test_service_schema_skipped() {
        let schema = r#"{
    service: "fuchsia.hardware.gpio.Service",
    constraints: {
        pin: { type: "uint32" },
    },
    defs: {},
}"#;
        let findings = lint_str("src/devices/gpio/gpio.schema.dml", schema);
        assert!(findings.is_empty(), "Expected service schema to be skipped, got: {findings:?}");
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

        // Board with `.dml` include, `program.driver_name`, and `offers` alias + shorthand rule.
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
        assert_eq!(find_by_rule(&findings, "unknown-field").len(), 0);
        let shorthand = find_by_rule(&findings, "shorthand-in-rules");
        assert_eq!(shorthand.len(), 1);
        assert_eq!(shorthand[0].level, LintLevel::Error);
        assert_eq!(shorthand[0].line, 8);
        let offers = find_by_rule(&findings, "deprecated-alias");
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].level, LintLevel::Warning);
        assert_eq!(offers[0].line, 12);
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
    fn test_all_29_shorthand_rules_and_nested_one_of() {
        let all_keys = [
            "fuchsia.BIND_PROTOCOL",
            "fuchsia.Service",
            "fuchsia.BIND_PLATFORM_DEV_VID",
            "fuchsia.BIND_PLATFORM_DEV_PID",
            "fuchsia.BIND_PLATFORM_DEV_DID",
            "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID",
            "fuchsia.COMPATIBLE",
            "fuchsia.BIND_PCI_VID",
            "fuchsia.BIND_PCI_DID",
            "fuchsia.BIND_PCI_CLASS",
            "fuchsia.BIND_PCI_SUBCLASS",
            "fuchsia.BIND_PCI_INTERFACE",
            "fuchsia.BIND_PCI_REVISION",
            "fuchsia.BIND_PCI_TOPO",
            "fuchsia.BIND_USB_VID",
            "fuchsia.BIND_USB_PID",
            "fuchsia.BIND_USB_CLASS",
            "fuchsia.BIND_USB_SUBCLASS",
            "fuchsia.BIND_USB_PROTOCOL",
            "fuchsia.BIND_USB_INTERFACE_NUMBER",
            "fuchsia.BIND_SDIO_VID",
            "fuchsia.BIND_SDIO_PID",
            "fuchsia.BIND_SDIO_FUNCTION",
            "fuchsia.acpi.HID",
            "fuchsia.acpi.FIRST_CID",
            "fuchsia.BIND_ACPI_BUS_TYPE",
            "fuchsia.NAME",
            "fuchsia.ID",
            "fuchsia.BIND_NAND_CLASS",
        ];
        assert_eq!(all_keys.len(), 29);

        for key in all_keys {
            let dml = format!(
                "{{ name: \"d\", program: {{ bind: {{ one_of: [ {{ rules: {{ \"{key}\": \"example\" }} }} ] }} }} }}"
            );
            let findings = lint_str("meta/d.dml", &dml);
            let hits = find_by_rule(&findings, "shorthand-in-rules");
            assert_eq!(hits.len(), 1, "Expected shorthand-in-rules for {key}, got {findings:?}");
            assert_eq!(hits[0].level, LintLevel::Error);
        }

        // Custom rule without shorthand is allowed.
        let custom =
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.BIND_AUTOBIND": 0 } } } }"#;
        assert!(lint_str("meta/d.dml", custom).is_empty());
    }

    #[test]
    fn test_shorthand_in_rules_skips_unrepresentable_and_populated() {
        // `rules["fuchsia.Service"]` with array, `{ neq: ... }`, or non-string cannot use
        // `service: ...` (`Option<String>`).
        for unrepresentable in [
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.Service": ["fuchsia.a.Service", "fuchsia.b.Service"] } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.Service": { neq: "fuchsia.a.Service" } } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.Service": { neq: ["fuchsia.a.Service", "fuchsia.b.Service"] } } } } }"#,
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

        // `banjo:` or `usb.bind_protocol:` already occupies `fuchsia.BIND_PROTOCOL` -> skipped.
        for proto_occupied in [
            r#"{ name: "d", program: { bind: { banjo: "fuchsia.test.BIND_PROTOCOL.PARENT", rules: { "fuchsia.BIND_PROTOCOL": "fuchsia.test.BIND_PROTOCOL.DEVICE" } } } }"#,
            r#"{ name: "d", program: { bind: { usb: { bind_protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE" }, rules: { "fuchsia.BIND_PROTOCOL": "fuchsia.usb.BIND_PROTOCOL.DEVICE" } } } }"#,
        ] {
            let findings = lint_str("meta/d.dml", proto_occupied);
            assert!(
                find_by_rule(&findings, "shorthand-in-rules").is_empty(),
                "Expected no shorthand-in-rules for {proto_occupied}, got: {findings:?}"
            );
        }

        // `compat:` accepts string, string array, and `{ neq: ... }` of strings, but not numbers.
        for representable_compat in [
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": "vendor,a" } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": ["vendor,a", "vendor,b"] } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": { neq: "vendor,a" } } } } }"#,
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": { neq: ["vendor,a", "vendor,b"] } } } } }"#,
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
            r#"{ name: "d", program: { bind: { rules: { "fuchsia.COMPATIBLE": { neq: 1 } } } } }"#,
            r#"{ name: "d", program: { bind: { compat: "vendor,a", rules: { "fuchsia.COMPATIBLE": "vendor,b" } } } }"#,
        ] {
            let findings = lint_str("meta/d.dml", unrepresentable_compat);
            assert!(
                find_by_rule(&findings, "shorthand-in-rules").is_empty(),
                "Expected no shorthand-in-rules for {unrepresentable_compat}, got: {findings:?}"
            );
        }

        // Nested bus shorthand: populated `pci.vid` skips `BIND_PCI_VID`, while unset `pci.did`
        // still flags `BIND_PCI_DID`.
        let nested_bus = r#"{
    name: "d",
    program: {
        bind: {
            pci: { vid: "0x8086" },
            rules: {
                "fuchsia.BIND_PCI_VID": { neq: "0x1234" },
                "fuchsia.BIND_PCI_DID": "0x5678",
            },
        },
    },
}"#;
        let bus_findings = lint_str("meta/d.dml", nested_bus);
        let bus_hits = find_by_rule(&bus_findings, "shorthand-in-rules");
        assert_eq!(bus_hits.len(), 1, "Expected only BIND_PCI_DID to be flagged: {bus_hits:?}");
        assert!(bus_hits[0].message.contains("fuchsia.BIND_PCI_DID"));

        // `usb.interface` (alias for `usb.interface_number`), `match_name: true`, and `node_name`
        // suppress their respective shorthand rules.
        let alias_and_match_name = r#"{
    name: "d",
    program: {
        bind: {
            usb: { interface: 0 },
            match_name: true,
            rules: {
                "fuchsia.BIND_USB_INTERFACE_NUMBER": 1,
                "fuchsia.NAME": { neq: "skip" },
            },
        },
    },
}"#;
        assert!(
            find_by_rule(&lint_str("meta/d.dml", alias_and_match_name), "shorthand-in-rules")
                .is_empty()
        );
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
        { name: "a", service: "fuchsia.gpio.BIND_PROTOCOL.DEVICE" },
        { name: "b", protocol: "fuchsia.clock.BIND_PROTOCOL.DEVICE" },
        { name: "c", banjo: "fuchsia.i2c.BIND_PROTOCOL.DEVICE" },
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
        bind: { protocol: "fuchsia.platform.BIND_PROTOCOL.DEVICE" },
    },
}"#;
        assert!(lint_str("meta/drv.dml", valid_bind_proto).is_empty());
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
        assert_eq!(pdev[0].level, LintLevel::Warning);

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
    fn test_legacy_vid_pid_did_warning_vs_error_and_bus_exclusions() {
        // Standalone vid/pid/did -> Warning.
        let warn_dml = r#"{
    name: "drv",
    program: {
        bind: {
            vid: 1,
            pid: 2,
            did: 3,
        },
    },
}"#;
        let warn_findings = lint_str("meta/drv.dml", warn_dml);
        let hits = find_by_rule(&warn_findings, "legacy-vid-pid-did");
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|f| f.level == LintLevel::Warning));

        // Sibling one_of with compat -> Error!
        let err_dml = r#"{
    name: "drv",
    program: {
        bind: {
            one_of: [
                { compat: "vendor,dev" },
                { vid: 1, did: 2 },
            ],
        },
    },
}"#;
        let err_findings = lint_str("meta/drv.dml", err_dml);
        let err_hits = find_by_rule(&err_findings, "legacy-vid-pid-did");
        assert_eq!(err_hits.len(), 2);
        assert!(err_hits.iter().all(|f| f.level == LintLevel::Error));

        // pci/usb/sdio vid/pid/did must NOT be flagged!
        let bus_dml = r#"{
    name: "bus_drv",
    program: {
        bind: {
            pci: { vid: "0x8086", did: "0x1234" },
            usb: { vid: "0x18d1", pid: "0x4e11" },
            sdio: { vid: 1, pid: 2 },
        },
    },
}"#;
        assert!(lint_str("meta/bus.dml", bus_dml).is_empty());
    }

    #[test]
    fn test_match_name_deprecated_aliases_and_redundant_defaults_misc() {
        let dml = r#"{
    name: "drv",
    composite_name: "drv",
    include_inspect: true,
    program: {
        requirements: {
            name: "custom",
            match_name: true,
            transport: "Zircon",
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
            requirements: {},
        },
        {
            name: "b",
            banjo: "fuchsia.gpio.BIND_PROTOCOL.DEVICE",
            transport: "Banjo",
        },
    ],
}"#;
        let findings = lint_str("meta/drv.dml", dml);

        let match_name = find_by_rule(&findings, "match-name");
        assert_eq!(match_name.len(), 1);
        assert_eq!(match_name[0].level, LintLevel::Warning);
        assert_eq!(match_name[0].line, 8);

        // Deprecated aliases: program.requirements, bind.name, usb.interface,
        // use.instance_name, use.generate_bind_rules, use.requirements -> 6 findings.
        let aliases = find_by_rule(&findings, "deprecated-alias");
        assert_eq!(aliases.len(), 6, "Got aliases: {aliases:?}");
        assert!(aliases.iter().all(|f| f.level == LintLevel::Warning));

        // Redundant defaults: composite_name == name, include_inspect: true,
        // program.requirements.transport: "Zircon", use[0].availability: "required",
        // use[0].transport: "Zircon", use[0].requirements: {}, use[1].transport: "Banjo" -> 7 findings.
        let defaults = find_by_rule(&findings, "redundant-defaults-misc");
        assert_eq!(defaults.len(), 7, "Got defaults: {defaults:?}");
        assert!(defaults.iter().all(|f| f.level == LintLevel::Warning));
    }

    #[test]
    fn test_run_lint_json_output_and_exit_status() {
        let temp_dir = std::env::temp_dir().join("test_dmlc_run_lint_json");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let warn_path = temp_dir.join("warn.dml");
        std::fs::write(&warn_path, "{ name: \"w\", include_inspect: true }\n").unwrap();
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
        assert_eq!(arr[0]["rule"], "redundant-defaults-misc");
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
        assert!(
            find_by_rule(&findings, "unknown-field").is_empty(),
            "Board shard must not be classified as Constants or Driver: {findings:?}"
        );
        let aliases = find_by_rule(&findings, "deprecated-alias");
        assert_eq!(aliases.len(), 1, "Expected board lint rules to run, got: {findings:?}");
        assert_eq!(aliases[0].level, LintLevel::Warning);
    }
}
