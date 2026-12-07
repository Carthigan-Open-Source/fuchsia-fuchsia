// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::parser::DmlBind;
use anyhow::anyhow;
use serde_json::Value;
use std::collections::HashMap;

fn shorthand_for_rule_key(key: &str) -> Option<&'static str> {
    match key {
        "fuchsia.BIND_PROTOCOL" => Some("protocol: ..."),
        "fuchsia.Service" => Some("service: ..."),
        "fuchsia.COMPATIBLE" => Some("compat: ..."),
        "fuchsia.pci.VID" => Some("pci: { vid: ... }"),
        "fuchsia.pci.DID" => Some("pci: { did: ... }"),
        "fuchsia.pci.CLASS" => Some("pci: { class: ... }"),
        "fuchsia.pci.SUBCLASS" => Some("pci: { subclass: ... }"),
        "fuchsia.pci.INTERFACE" => Some("pci: { interface: ... }"),
        "fuchsia.usb.VID" => Some("usb: { vid: ... }"),
        "fuchsia.usb.PID" => Some("usb: { pid: ... }"),
        "fuchsia.usb.CLASS" => Some("usb: { class: ... }"),
        "fuchsia.usb.SUBCLASS" => Some("usb: { subclass: ... }"),
        "fuchsia.usb.PROTOCOL" => Some("usb: { protocol: ... }"),
        "fuchsia.acpi.HID" => Some("acpi: { hid: ... }"),
        "fuchsia.acpi.FIRST_CID" => Some("acpi: { first_cid: ... }"),
        "fuchsia.acpi.BUS_TYPE" => Some("acpi: { bus_type: ... }"),
        "fuchsia.NAME" => Some("node_name: ..."),
        _ => None,
    }
}

fn validate_rules_map(rules: &HashMap<String, Value>) -> Result<(), anyhow::Error> {
    let mut sorted_keys: Vec<_> = rules.keys().collect();
    sorted_keys.sort_unstable();
    for key in sorted_keys {
        if let Some(shorthand) = shorthand_for_rule_key(key) {
            return Err(anyhow!(
                "Bind rule key '{}' in 'rules' has a first-class shorthand; use '{}' instead.",
                key,
                shorthand
            ));
        }
    }
    Ok(())
}

/// Validates that `bind` (and its `one_of` alternatives) does not use a bind property key
/// in `rules` that has a first-class shorthand field.
pub fn validate_no_shorthand_rules(bind: &DmlBind) -> Result<(), anyhow::Error> {
    if let Some(rules) = &bind.rules {
        validate_rules_map(rules)?;
    }
    for alt in bind.one_of.iter().flatten() {
        if alt.one_of.is_some() {
            return Err(anyhow!("Nested 'one_of' is not supported"));
        }
        if let Some(rules) = &alt.rules {
            validate_rules_map(rules)?;
        }
    }
    Ok(())
}

fn has_non_node_name_constraint(bind: &DmlBind) -> bool {
    bind.protocol.is_some()
        || bind.service.is_some()
        || bind.compat.is_some()
        || bind.pci.as_ref().is_some_and(|p| {
            p.vid.is_some()
                || p.did.is_some()
                || p.class.is_some()
                || p.subclass.is_some()
                || p.interface.is_some()
        })
        || bind.usb.as_ref().is_some_and(|u| {
            u.vid.is_some()
                || u.pid.is_some()
                || u.class.is_some()
                || u.subclass.is_some()
                || u.protocol.is_some()
        })
        || bind
            .acpi
            .as_ref()
            .is_some_and(|a| a.hid.is_some() || a.first_cid.is_some() || a.bus_type.is_some())
        || bind.rules.as_ref().is_some_and(|r| !r.is_empty())
}

fn validate_composite_node_name_value(
    parent_name: &str,
    node_name: &Value,
    has_other_constraint: bool,
) -> Result<(), anyhow::Error> {
    match node_name {
        Value::String(s) if s == parent_name => {
            if has_other_constraint {
                return Err(anyhow!(
                    "Redundant 'node_name: \"{s}\"' on composite parent '{parent_name}': driver-index already enforces fuchsia.NAME parity with the parent name. Omit 'node_name' and ensure producers publish fuchsia.NAME."
                ));
            }
            Ok(())
        }
        Value::Array(_) => Err(anyhow!(
            "Invalid array 'node_name' on composite parent '{parent_name}': driver-index rejects any parent whose fuchsia.NAME != \"{parent_name}\" before running bind bytecode."
        )),
        other => Err(anyhow!(
            "Unsatisfiable 'node_name: {other}' on composite parent '{parent_name}': driver-index rejects any parent whose fuchsia.NAME != \"{parent_name}\" before running bind bytecode."
        )),
    }
}

/// Validates `node_name` usage on a composite parent's `bind` block (and its `one_of` branches).
///
/// On composite parents:
/// - `node_name` with a value `!= parent_name` or an array `[...]` is unsatisfiable in
///   `driver-index` and rejected.
/// - `node_name: <parent_name>` is redundant and rejected whenever the parent already has any
///   other bind constraint (`service`, `protocol`, any other `bind:` field, or `one_of`).
/// - `node_name: <parent_name>` is allowed only when it is the sole bind constraint on the parent.
pub fn validate_composite_parent_node_name(
    parent_name: &str,
    has_parent_capability: bool,
    bind: &DmlBind,
) -> Result<(), anyhow::Error> {
    let has_one_of = bind.one_of.as_ref().is_some_and(|v| !v.is_empty());
    let has_outer_other = has_parent_capability || has_non_node_name_constraint(bind);

    if let Some(node_name) = &bind.node_name {
        validate_composite_node_name_value(parent_name, node_name, has_outer_other || has_one_of)?;
    }

    if let Some(alts) = &bind.one_of {
        for alt in alts {
            if let Some(node_name) = &alt.node_name {
                let has_other = has_outer_other
                    || bind.node_name.is_some()
                    || has_non_node_name_constraint(alt)
                    || alts.len() > 1;
                validate_composite_node_name_value(parent_name, node_name, has_other)?;
            }
        }
    }

    Ok(())
}

#[derive(Clone, Debug)]
pub struct PrimaryParent {
    pub node: String,
    pub bind: DmlBind,
}

#[derive(Clone, Debug)]
pub struct AdditionalParentInfo {
    pub parent_name: String,
    pub service_name: Option<String>,
    pub optional: bool,
    pub bind: Option<DmlBind>,
}

fn format_bind_val(val: &Value) -> Result<String, anyhow::Error> {
    match val {
        Value::Number(n) => Ok(n.to_string()),
        Value::String(s) => {
            if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
                Ok(s.clone())
            } else if s.contains('.')
                || s.starts_with("0x")
                || s.starts_with("0X")
                || (!s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            {
                Ok(s.clone())
            } else {
                Ok(format!("\"{}\"", s))
            }
        }
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(anyhow!("Invalid bind value type: {} (expected string, number or bool)", val)),
    }
}

fn is_single_bind_value(val: &Value) -> bool {
    matches!(val, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn format_quoted_string_val(val: &Value) -> Result<String, anyhow::Error> {
    match val {
        Value::String(s) => Ok(format!("\"{}\"", s)),
        _ => Err(anyhow!("Invalid string bind value type: {} (expected string)", val)),
    }
}

/// One bind condition with values already formatted as bind-language literals.
#[derive(Clone, Debug, PartialEq)]
enum Cond {
    /// `key == value;`
    Eq { key: String, value: String },
    /// `accept key { v1, v2, ... }`. Emitted for any JSON array, even a 1-element one.
    Accept { key: String, values: Vec<String> },
}

impl Cond {
    fn key(&self) -> &str {
        match self {
            Cond::Eq { key, .. } | Cond::Accept { key, .. } => key,
        }
    }

    /// Values this condition admits.
    fn admitted(&self) -> Vec<&str> {
        match self {
            Cond::Eq { value, .. } => vec![value.as_str()],
            Cond::Accept { values, .. } => values.iter().map(String::as_str).collect(),
        }
    }

    fn emit(&self, out: &mut String) {
        match self {
            Cond::Eq { key, value } => out.push_str(&format!("{key} == {value};\n")),
            Cond::Accept { key, values } => {
                out.push_str(&format!("accept {key} {{\n"));
                for v in values {
                    out.push_str(&format!("  {v},\n"));
                }
                out.push_str("}\n");
            }
        }
    }
}

fn emit_conds(conds: &[Cond]) -> String {
    let mut s = String::new();
    for c in conds {
        c.emit(&mut s);
    }
    s
}

fn property_cond_with<F>(key: &str, val: &Value, format_val: F) -> Result<Cond, anyhow::Error>
where
    F: Fn(&Value) -> Result<String, anyhow::Error>,
{
    match val {
        Value::Array(arr) => {
            let mut values = Vec::with_capacity(arr.len());
            for v in arr {
                values.push(format_val(v)?);
            }
            Ok(Cond::Accept { key: key.to_string(), values })
        }
        _ => Ok(Cond::Eq { key: key.to_string(), value: format_val(val)? }),
    }
}

fn property_cond(key: &str, val: &Value) -> Result<Cond, anyhow::Error> {
    property_cond_with(key, val, format_bind_val)
}

fn string_property_cond(key: &str, val: &Value) -> Result<Cond, anyhow::Error> {
    property_cond_with(key, val, format_quoted_string_val)
}

fn collect_bind_conds(
    bind: &DmlBind,
    trigger: Option<&TriggerKind>,
) -> Result<Vec<Cond>, anyhow::Error> {
    let mut conds = Vec::new();
    if !matches!(trigger, Some(TriggerKind::Protocol(_))) {
        if let Some(proto) = &bind.protocol {
            conds.push(property_cond("fuchsia.BIND_PROTOCOL", proto)?);
        }
    }
    if !matches!(trigger, Some(TriggerKind::Service(_))) {
        if let Some(svc) = &bind.service {
            conds.push(Cond::Eq {
                key: "fuchsia.Service".to_string(),
                value: format!("\"{}\"", svc),
            });
        }
    }
    if !matches!(trigger, Some(TriggerKind::Compat(_))) {
        if let Some(compat) = &bind.compat {
            conds.push(string_property_cond("fuchsia.COMPATIBLE", compat)?);
        }
    }
    if let Some(pci) = &bind.pci {
        if !matches!(trigger, Some(TriggerKind::PciVid(_))) {
            if let Some(vid) = &pci.vid {
                conds.push(property_cond("fuchsia.pci.VID", vid)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::PciDid(_))) {
            if let Some(did) = &pci.did {
                conds.push(property_cond("fuchsia.pci.DID", did)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::PciClass(_))) {
            if let Some(class) = &pci.class {
                conds.push(property_cond("fuchsia.pci.CLASS", class)?);
            }
        }
        if let Some(subclass) = &pci.subclass {
            conds.push(property_cond("fuchsia.pci.SUBCLASS", subclass)?);
        }
        if let Some(interface) = &pci.interface {
            conds.push(property_cond("fuchsia.pci.INTERFACE", interface)?);
        }
    }
    if let Some(usb) = &bind.usb {
        if !matches!(trigger, Some(TriggerKind::UsbVid(_))) {
            if let Some(vid) = &usb.vid {
                conds.push(property_cond("fuchsia.usb.VID", vid)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::UsbPid(_))) {
            if let Some(pid) = &usb.pid {
                conds.push(property_cond("fuchsia.usb.PID", pid)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::UsbClass(_))) {
            if let Some(class) = &usb.class {
                conds.push(property_cond("fuchsia.usb.CLASS", class)?);
            }
        }
        if let Some(subclass) = &usb.subclass {
            conds.push(property_cond("fuchsia.usb.SUBCLASS", subclass)?);
        }
        if let Some(protocol) = &usb.protocol {
            conds.push(property_cond("fuchsia.usb.PROTOCOL", protocol)?);
        }
    }
    if let Some(node_name) = &bind.node_name {
        if !matches!(trigger, Some(TriggerKind::NodeName(_))) {
            conds.push(property_cond("fuchsia.NAME", node_name)?);
        }
    }
    if let Some(acpi) = &bind.acpi {
        if let Some(hid) = &acpi.hid {
            if !matches!(trigger, Some(TriggerKind::AcpiHid(_))) {
                conds.push(property_cond("fuchsia.acpi.HID", hid)?);
            }
        }
        if let Some(first_cid) = &acpi.first_cid {
            conds.push(property_cond("fuchsia.acpi.FIRST_CID", first_cid)?);
        }
        if let Some(bus) = &acpi.bus_type {
            if !matches!(trigger, Some(TriggerKind::AcpiBusType(_))) {
                conds.push(property_cond("fuchsia.acpi.BUS_TYPE", bus)?);
            }
        }
    }
    if let Some(rules) = &bind.rules {
        let mut sorted_rules: Vec<_> = rules.iter().collect();
        sorted_rules.sort_unstable_by_key(|&(key, _)| key);
        for (key, val) in sorted_rules {
            if let Some(TriggerKind::Rule(ex_key, ex_val, _)) = trigger {
                if key == ex_key && val == ex_val {
                    continue;
                }
            }
            conds.push(property_cond(key, val)?);
        }
    }
    Ok(conds)
}

fn generate_simple_bind_statements_excluding(
    bind: &DmlBind,
    trigger: Option<&TriggerKind>,
) -> Result<String, anyhow::Error> {
    Ok(emit_conds(&collect_bind_conds(bind, trigger)?))
}

/// Folds `one_of` alternatives into one conjunction when every alternative is a flat set of
/// `==`/`accept` conditions over the same keys, they differ in exactly one key K, and every
/// non-last alternative whose branch trigger is selected branches on K (so folding preserves
/// first-trigger-wins semantics). The result is the shared conditions with K replaced by
/// `accept K { union of K's values }`, in the canonical position of K. Returns `None` (keep the
/// if/else lowering) otherwise.
fn try_fold_one_of(alternatives: &[DmlBind]) -> Result<Option<Vec<Cond>>, anyhow::Error> {
    if alternatives.len() < 2 {
        return Ok(None);
    }
    let mut arms = Vec::with_capacity(alternatives.len());
    for alt in alternatives {
        let conds = collect_bind_conds(alt, None)?;
        if conds.is_empty() {
            return Ok(None);
        }
        // Each key at most once per arm, so "K's value set in this arm" is well defined.
        let mut seen = std::collections::HashSet::new();
        if !conds.iter().all(|c| seen.insert(c.key().to_string())) {
            return Ok(None);
        }
        arms.push(conds);
    }

    let first = &arms[0];
    let set_of = |arm: &[Cond], key: &str| -> std::collections::BTreeSet<String> {
        arm.iter()
            .find(|c| c.key() == key)
            .map(|c| c.admitted().into_iter().map(str::to_string).collect())
            .unwrap_or_default()
    };
    // Same key set in every arm: an arm that leaves K unconstrained is NOT foldable
    // (OR-absorption would make the rule wider than today's chain).
    for arm in &arms[1..] {
        if arm.len() != first.len() || !arm.iter().all(|c| first.iter().any(|f| f.key() == c.key()))
        {
            return Ok(None);
        }
    }
    let differing: Vec<&str> = first
        .iter()
        .map(Cond::key)
        .filter(|k| arms[1..].iter().any(|arm| set_of(arm, k) != set_of(first, k)))
        .collect();
    let [fold_key] = differing[..] else {
        return Ok(None);
    };

    // Preserve first-trigger-wins semantics: if a non-last arm branches on a shared key rather
    // than `fold_key`, later arms are unreachable under the if/else chain and folding would widen
    // matching.
    for alt in &alternatives[..alternatives.len() - 1] {
        if let Some(trigger) = get_trigger(alt)?
            && trigger.key() != fold_key
        {
            return Ok(None);
        }
    }

    // Union of K's values, in first-seen order, de-duplicated.
    let mut values: Vec<String> = Vec::new();
    for arm in &arms {
        for v in arm.iter().find(|c| c.key() == fold_key).unwrap().admitted() {
            if !values.iter().any(|x| x == v) {
                values.push(v.to_string());
            }
        }
    }
    Ok(Some(
        first
            .iter()
            .map(|c| {
                if c.key() == fold_key {
                    Cond::Accept { key: fold_key.to_string(), values: values.clone() }
                } else {
                    c.clone()
                }
            })
            .collect(),
    ))
}

enum TriggerKind {
    Protocol(String),
    Service(String),
    Compat(String),
    PciVid(String),
    PciDid(String),
    PciClass(String),
    UsbVid(String),
    UsbPid(String),
    UsbClass(String),
    NodeName(String),
    AcpiHid(String),
    AcpiBusType(String),
    Rule(String, Value, String),
}

impl TriggerKind {
    fn key(&self) -> &str {
        match self {
            TriggerKind::Protocol(_) => "fuchsia.BIND_PROTOCOL",
            TriggerKind::Service(_) => "fuchsia.Service",
            TriggerKind::Compat(_) => "fuchsia.COMPATIBLE",
            TriggerKind::PciVid(_) => "fuchsia.pci.VID",
            TriggerKind::PciDid(_) => "fuchsia.pci.DID",
            TriggerKind::PciClass(_) => "fuchsia.pci.CLASS",
            TriggerKind::UsbVid(_) => "fuchsia.usb.VID",
            TriggerKind::UsbPid(_) => "fuchsia.usb.PID",
            TriggerKind::UsbClass(_) => "fuchsia.usb.CLASS",
            TriggerKind::NodeName(_) => "fuchsia.NAME",
            TriggerKind::AcpiHid(_) => "fuchsia.acpi.HID",
            TriggerKind::AcpiBusType(_) => "fuchsia.acpi.BUS_TYPE",
            TriggerKind::Rule(k, _, _) => k.as_str(),
        }
    }

    fn condition_str(&self) -> &str {
        match self {
            TriggerKind::Protocol(s)
            | TriggerKind::Service(s)
            | TriggerKind::Compat(s)
            | TriggerKind::PciVid(s)
            | TriggerKind::PciDid(s)
            | TriggerKind::PciClass(s)
            | TriggerKind::UsbVid(s)
            | TriggerKind::UsbPid(s)
            | TriggerKind::UsbClass(s)
            | TriggerKind::NodeName(s)
            | TriggerKind::AcpiHid(s)
            | TriggerKind::AcpiBusType(s)
            | TriggerKind::Rule(_, _, s) => s,
        }
    }
}

fn get_trigger(alt: &DmlBind) -> Result<Option<TriggerKind>, anyhow::Error> {
    if let Some(node_name) = &alt.node_name
        && is_single_bind_value(node_name)
    {
        return Ok(Some(TriggerKind::NodeName(format!(
            "fuchsia.NAME == {}",
            format_bind_val(node_name)?
        ))));
    }
    if let Some(acpi) = &alt.acpi {
        if let Some(hid) = &acpi.hid
            && is_single_bind_value(hid)
        {
            return Ok(Some(TriggerKind::AcpiHid(format!(
                "fuchsia.acpi.HID == {}",
                format_bind_val(hid)?
            ))));
        }
        if let Some(bus) = &acpi.bus_type
            && is_single_bind_value(bus)
        {
            return Ok(Some(TriggerKind::AcpiBusType(format!(
                "fuchsia.acpi.BUS_TYPE == {}",
                format_bind_val(bus)?
            ))));
        }
    }
    if let Some(Value::String(s)) = &alt.compat {
        return Ok(Some(TriggerKind::Compat(format!("fuchsia.COMPATIBLE == \"{}\"", s))));
    }
    if let Some(proto) = &alt.protocol {
        if is_single_bind_value(proto) {
            return Ok(Some(TriggerKind::Protocol(format!(
                "fuchsia.BIND_PROTOCOL == {}",
                format_bind_val(proto)?
            ))));
        }
    }
    if let Some(svc) = &alt.service {
        return Ok(Some(TriggerKind::Service(format!("fuchsia.Service == \"{}\"", svc))));
    }
    if let Some(pci) = &alt.pci {
        if let Some(vid) = &pci.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::PciVid(format!(
                "fuchsia.pci.VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(did) = &pci.did
            && is_single_bind_value(did)
        {
            return Ok(Some(TriggerKind::PciDid(format!(
                "fuchsia.pci.DID == {}",
                format_bind_val(did)?
            ))));
        }
        if let Some(class) = &pci.class
            && is_single_bind_value(class)
        {
            return Ok(Some(TriggerKind::PciClass(format!(
                "fuchsia.pci.CLASS == {}",
                format_bind_val(class)?
            ))));
        }
    }
    if let Some(usb) = &alt.usb {
        if let Some(vid) = &usb.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::UsbVid(format!(
                "fuchsia.usb.VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(pid) = &usb.pid
            && is_single_bind_value(pid)
        {
            return Ok(Some(TriggerKind::UsbPid(format!(
                "fuchsia.usb.PID == {}",
                format_bind_val(pid)?
            ))));
        }
        if let Some(class) = &usb.class
            && is_single_bind_value(class)
        {
            return Ok(Some(TriggerKind::UsbClass(format!(
                "fuchsia.usb.CLASS == {}",
                format_bind_val(class)?
            ))));
        }
    }
    if let Some(rules) = &alt.rules {
        let mut sorted_rules: Vec<_> = rules.iter().collect();
        sorted_rules.sort_unstable_by_key(|&(k, _)| k);
        for (k, v) in sorted_rules {
            if is_single_bind_value(v) {
                return Ok(Some(TriggerKind::Rule(
                    k.clone(),
                    v.clone(),
                    format!("{} == {}", k, format_bind_val(v)?),
                )));
            }
        }
    }
    Ok(None)
}

/// Generates the statements for `bind`, followed by its `one_of` alternatives (if any):
/// either folded into a single conjunction with an `accept` list (via `try_fold_one_of`) or
/// lowered to an `if`/`else` chain. `one_of` requires at least two alternatives and does not
/// support nesting.
fn generate_simple_bind_rules(bind: &DmlBind) -> Result<String, anyhow::Error> {
    let mut content = generate_simple_bind_statements_excluding(bind, None)?;
    if let Some(alternatives) = &bind.one_of {
        let num_alts = alternatives.len();
        if num_alts < 2 {
            return Err(anyhow!("'one_of' must list at least two alternatives"));
        }
        if alternatives.iter().any(|alt| alt.one_of.is_some()) {
            return Err(anyhow!("Nested 'one_of' is not supported"));
        }
        if let Some(folded) = try_fold_one_of(alternatives)? {
            content.push_str(&emit_conds(&folded));
            return Ok(content);
        }

        for (i, alt) in alternatives.iter().enumerate() {
            let is_last = i == num_alts - 1;
            let trigger_opt = if is_last { None } else { get_trigger(alt)? };

            if let Some(trigger) = &trigger_opt {
                if i == 0 {
                    content.push_str(&format!("if {} {{\n", trigger.condition_str()));
                } else {
                    content.push_str(&format!("}} else if {} {{\n", trigger.condition_str()));
                }
            } else if is_last {
                content.push_str("} else {\n");
            } else {
                return Err(anyhow!(
                    "'one_of' alternative {} has no single-valued property to use as its branch condition (only the last alternative may omit one): {:?}",
                    i,
                    alt
                ));
            }

            let statements = generate_simple_bind_statements_excluding(alt, trigger_opt.as_ref())?;
            if statements.trim().is_empty() {
                content.push_str("    true;\n");
            } else {
                for line in statements.lines() {
                    if !line.trim().is_empty() {
                        content.push_str(&format!("    {}\n", line));
                    }
                }
            }
        }
        content.push_str("}\n");
    }
    Ok(content)
}

pub fn generate_bind_file(
    driver_name: &str,
    bind: &DmlBind,
    primary: Option<&PrimaryParent>,
    additional_parents: &[AdditionalParentInfo],
    year: &str,
) -> Result<String, anyhow::Error> {
    validate_no_shorthand_rules(bind)?;
    if let Some(primary) = primary {
        validate_no_shorthand_rules(&primary.bind)?;
        validate_composite_parent_node_name(&primary.node, false, &primary.bind)?;
    }
    for parent in additional_parents {
        if let Some(parent_bind) = &parent.bind {
            validate_no_shorthand_rules(parent_bind)?;
            validate_composite_parent_node_name(
                &parent.parent_name,
                parent.service_name.is_some(),
                parent_bind,
            )?;
        }
    }

    let mut content = String::new();

    let is_composite = primary.is_some() || !additional_parents.is_empty();

    if is_composite {
        let comp_name = driver_name.replace("-", "_");
        content.push_str(&format!("composite {};\n\n", comp_name));
        content.push_str("using fuchsia;\n\n");

        if let Some(primary) = primary {
            content.push_str(&format!("primary parent \"{}\" {{\n", primary.node));

            let rules_str = generate_simple_bind_rules(&primary.bind)?;
            if rules_str.trim().is_empty() {
                content.push_str(
                    "  fuchsia.Service == \"fuchsia.hardware.platform.device.Service\";\n",
                );
            } else {
                for line in rules_str.lines() {
                    if !line.trim().is_empty() {
                        content.push_str(&format!("  {}\n", line));
                    }
                }
            }
            content.push_str("}\n\n");
        }

        let primary_node_name = primary.map(|p| p.node.as_str());
        let mut non_primary_parents =
            std::collections::BTreeMap::<&str, &AdditionalParentInfo>::new();
        for parent in additional_parents {
            if Some(parent.parent_name.as_str()) == primary_node_name {
                continue;
            }
            if non_primary_parents.insert(parent.parent_name.as_str(), parent).is_some() {
                return Err(anyhow!(
                    "Duplicate non-primary parent name '{}' in 'use'",
                    parent.parent_name
                ));
            }
        }

        for (parent_name, parent) in non_primary_parents {
            let prefix = if parent.optional { "optional " } else { "" };
            content.push_str(&format!("{}parent \"{}\" {{\n", prefix, parent_name));
            if let Some(service_name) = &parent.service_name {
                content.push_str(&format!("  fuchsia.Service == \"{}\";\n", service_name));
            }
            if let Some(bind_rules) = &parent.bind {
                let rules_str = generate_simple_bind_rules(bind_rules)?;
                for line in rules_str.lines() {
                    if !line.trim().is_empty() {
                        content.push_str(&format!("  {}\n", line));
                    }
                }
            }
            content.push_str("}\n\n");
        }
    } else {
        let rules_str = generate_simple_bind_rules(bind)?;
        if rules_str.trim().is_empty() {
            content.push_str("true;\n");
        } else {
            content.push_str(&rules_str);
        }
    }
    let mut header = format!(
        r#"// Copyright {} The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.

"#,
        year
    );
    if !is_composite && content.contains("fuchsia.Service") {
        header.push_str("using fuchsia;\n\n");
    }
    content.insert_str(0, &header);
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_bind_file_composite_parents() {
        let primary = PrimaryParent {
            node: "pdev".to_string(),
            bind: DmlBind {
                compat: Some(Value::String("fuchsia,gpio-buttons".to_string())),
                ..Default::default()
            },
        };

        let additional_parents = vec![
            AdditionalParentInfo {
                parent_name: "pwm-init".to_string(),
                service_name: Some("fuchsia.pwm.Init".to_string()),
                optional: true,
                bind: None,
            },
            AdditionalParentInfo {
                parent_name: "gpio-init".to_string(),
                service_name: Some("fuchsia.gpio.Init".to_string()),
                optional: false,
                bind: None,
            },
        ];

        let content = generate_bind_file(
            "buttons",
            &DmlBind::default(),
            Some(&primary),
            &additional_parents,
            "2026",
        )
        .unwrap();

        assert!(content.contains("using fuchsia;"));

        let expected_gpio_init =
            "parent \"gpio-init\" {\n  fuchsia.Service == \"fuchsia.gpio.Init\";\n}";
        let expected_pwm_init =
            "optional parent \"pwm-init\" {\n  fuchsia.Service == \"fuchsia.pwm.Init\";\n}";

        assert!(
            content.contains(expected_gpio_init),
            "Expected:\n{}\n\nGot:\n{}",
            expected_gpio_init,
            content
        );
        assert!(
            content.contains(expected_pwm_init),
            "Expected:\n{}\n\nGot:\n{}",
            expected_pwm_init,
            content
        );
        // Non-primary parents are emitted in deterministic alphabetical order.
        assert!(
            content.find(expected_gpio_init).unwrap() < content.find(expected_pwm_init).unwrap()
        );

        // Duplicate non-primary parent names are rejected.
        let dup_parents = vec![
            AdditionalParentInfo {
                parent_name: "gpio-init".to_string(),
                service_name: Some("fuchsia.gpio.Init".to_string()),
                optional: false,
                bind: None,
            },
            AdditionalParentInfo {
                parent_name: "gpio-init".to_string(),
                service_name: Some("fuchsia.hardware.gpio.Service".to_string()),
                optional: true,
                bind: None,
            },
        ];
        let err = generate_bind_file(
            "buttons",
            &DmlBind::default(),
            Some(&primary),
            &dup_parents,
            "2026",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Duplicate non-primary parent name 'gpio-init'"), "{err}");
    }

    #[test]
    fn test_generate_bind_file_simple_one_of() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "rules": { "fuchsia.ID": 125 } },
                { "compat": "fuchsia,my-compat" },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("my_driver", &bind, None, &[], "2025").unwrap();

        assert!(content.contains("// Copyright 2025 The Fuchsia Authors. All rights reserved."));
        let expected = "if fuchsia.ID == 125 {\n    true;\n} else {\n    fuchsia.COMPATIBLE == \"fuchsia,my-compat\";\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_simple_one_of_array_compat() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "rules": { "fuchsia.ID": 125 } },
                { "compat": ["fuchsia,my-compat"] },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("my_driver", &bind, None, &[], "2026").unwrap();

        assert!(content.contains("// Copyright 2026 The Fuchsia Authors. All rights reserved."));
        let expected = "if fuchsia.ID == 125 {\n    true;\n} else {\n    accept fuchsia.COMPATIBLE {\n      \"fuchsia,my-compat\",\n    }\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_name_branching_and_fallback_else() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "node_name": "adc-0" },
                { "rules": { "fuchsia.ID": 0 } },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("aml_thermistor", &bind, None, &[], "2026").unwrap();
        assert!(content.contains(
            "if fuchsia.NAME == \"adc-0\" {\n    true;\n} else {\n    fuchsia.ID == 0;\n}"
        ));
    }

    #[test]
    fn test_generate_bind_file_autobind_flat_rule_and_trigger_priority() {
        // Flat `rules: { "fuchsia.BIND_AUTOBIND": 0 }` still emits a normal equality rule.
        let flat: DmlBind = serde_json::from_value(serde_json::json!({
            "rules": { "fuchsia.BIND_AUTOBIND": 0 },
        }))
        .unwrap();
        let flat_content = generate_bind_file("bind_fail_test", &flat, None, &[], "2026").unwrap();
        assert!(flat_content.ends_with("fuchsia.BIND_AUTOBIND == 0;\n"), "{flat_content}");

        // Inside `one_of`, `fuchsia.BIND_AUTOBIND` has no special priority over first-class
        // triggers like `compat`.
        let one_of: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "compat": "vendor,dev",
                    "rules": { "fuchsia.BIND_AUTOBIND": 1 },
                },
                {
                    "compat": "vendor,other",
                },
            ],
        }))
        .unwrap();
        let one_of_content =
            generate_bind_file("one_of_autobind", &one_of, None, &[], "2026").unwrap();
        let expected = concat!(
            "if fuchsia.COMPATIBLE == \"vendor,dev\" {\n",
            "    fuchsia.BIND_AUTOBIND == 1;\n",
            "} else {\n",
            "    fuchsia.COMPATIBLE == \"vendor,other\";\n",
            "}\n",
        );
        assert!(
            one_of_content.ends_with(expected),
            "Expected:\n{expected}\n\nGot:\n{one_of_content}"
        );
    }

    #[test]
    fn test_generate_bind_file_empty_bind() {
        let bind = DmlBind::default();
        let content = generate_bind_file("driver_serve_fidl", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("// Copyright 2026 The Fuchsia Authors. All rights reserved."));
        assert!(content.contains("true;\n"), "Expected true; in content:\n{}", content);
    }

    #[test]
    fn test_generate_bind_file_empty_primary_fallback() {
        let primary = PrimaryParent { node: "pdev".to_string(), bind: DmlBind::default() };

        let content =
            generate_bind_file("my_driver", &DmlBind::default(), Some(&primary), &[], "2026")
                .unwrap();
        assert!(content.contains("using fuchsia;\n"));
        assert!(content.contains(
            "primary parent \"pdev\" {\n  fuchsia.Service == \"fuchsia.hardware.platform.device.Service\";\n}"
        ));
    }

    #[test]
    fn test_generate_bind_file_pci_block() {
        let bind = DmlBind {
            pci: Some(crate::parser::PciBind {
                vid: Some(Value::String("fuchsia.pci.VID.INTEL".to_string())),
                did: Some(Value::String("0x1234".to_string())),
                class: Some(Value::String("0x01".to_string())),
                subclass: Some(Value::String("0x02".to_string())),
                interface: Some(Value::String("0x03".to_string())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.pci.VID == fuchsia.pci.VID.INTEL;\n"));
        assert!(content.contains("fuchsia.pci.DID == 0x1234;\n"));
        assert!(content.contains("fuchsia.pci.CLASS == 0x01;\n"));
        assert!(content.contains("fuchsia.pci.SUBCLASS == 0x02;\n"));
        assert!(content.contains("fuchsia.pci.INTERFACE == 0x03;\n"));
    }

    #[test]
    fn test_generate_bind_file_pci_accept_array() {
        let bind = DmlBind {
            pci: Some(crate::parser::PciBind {
                vid: Some(Value::String("fuchsia.pci.VID.INTEL".to_string())),
                did: Some(Value::Array(vec![
                    Value::String("0x1234".to_string()),
                    Value::String("0x5678".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.pci.VID == fuchsia.pci.VID.INTEL;\n"));
        assert!(content.contains("accept fuchsia.pci.DID {\n  0x1234,\n  0x5678,\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_usb_block() {
        let bind = DmlBind {
            usb: Some(crate::parser::UsbBind {
                vid: Some(Value::String("fuchsia.usb.VID.GOOGLE".to_string())),
                pid: Some(Value::String("0x1234".to_string())),
                class: Some(Value::String("0x01".to_string())),
                subclass: Some(Value::String("0x02".to_string())),
                protocol: Some(Value::Number(0.into())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.usb.VID == fuchsia.usb.VID.GOOGLE;\n"));
        assert!(content.contains("fuchsia.usb.PID == 0x1234;\n"));
        assert!(content.contains("fuchsia.usb.CLASS == 0x01;\n"));
        assert!(content.contains("fuchsia.usb.SUBCLASS == 0x02;\n"));
        assert!(content.contains("fuchsia.usb.PROTOCOL == 0;\n"));
    }

    #[test]
    fn test_generate_bind_file_usb_accept_array() {
        let bind = DmlBind {
            usb: Some(crate::parser::UsbBind {
                vid: Some(Value::String("fuchsia.usb.VID.GOOGLE".to_string())),
                pid: Some(Value::Array(vec![
                    Value::String("0x1234".to_string()),
                    Value::String("0x5678".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.usb.VID == fuchsia.usb.VID.GOOGLE;\n"));
        assert!(content.contains("accept fuchsia.usb.PID {\n  0x1234,\n  0x5678,\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_pci_triggers() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    pci: Some(crate::parser::PciBind {
                        vid: Some(Value::String("fuchsia.pci.VID.INTEL".to_string())),
                        did: Some(Value::String("0x1234".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                DmlBind {
                    pci: Some(crate::parser::PciBind {
                        class: Some(Value::String("0x02".to_string())),
                        subclass: Some(Value::String("0x00".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("if fuchsia.pci.VID == fuchsia.pci.VID.INTEL {\n    fuchsia.pci.DID == 0x1234;\n} else {\n    fuchsia.pci.CLASS == 0x02;\n    fuchsia.pci.SUBCLASS == 0x00;\n}"));
    }

    #[test]
    fn test_generate_bind_file_one_of_usb_triggers() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    usb: Some(crate::parser::UsbBind {
                        vid: Some(Value::String("fuchsia.usb.VID.GOOGLE".to_string())),
                        pid: Some(Value::String("0x1234".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                DmlBind {
                    usb: Some(crate::parser::UsbBind {
                        pid: Some(Value::String("0x5678".to_string())),
                        class: Some(Value::String("0x03".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("if fuchsia.usb.VID == fuchsia.usb.VID.GOOGLE {\n    fuchsia.usb.PID == 0x1234;\n} else {\n    fuchsia.usb.PID == 0x5678;\n    fuchsia.usb.CLASS == 0x03;\n}"));
    }

    #[test]
    fn test_generate_bind_file_node_name() {
        let bind = DmlBind {
            node_name: Some(Value::String("mic-mute".to_string())),
            ..Default::default()
        };
        let content = generate_bind_file("node_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.NAME == \"mic-mute\";\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_node_name() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "node_name": "node-a", "rules": { "fuchsia.ID": 1 } },
                { "node_name": "node-b", "rules": { "fuchsia.ID": 2 } },
            ],
        }))
        .unwrap();
        let content = generate_bind_file("node_driver", &bind, None, &[], "2026").unwrap();
        let expected = "if fuchsia.NAME == \"node-a\" {\n    fuchsia.ID == 1;\n} else {\n    fuchsia.NAME == \"node-b\";\n    fuchsia.ID == 2;\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_acpi_block() {
        let bind = DmlBind {
            acpi: Some(crate::parser::AcpiBind {
                hid: Some(Value::String("PNP0C0A".to_string())),
                first_cid: Some(Value::String("PNP0C0B".to_string())),
                bus_type: Some(Value::String("fuchsia.acpi.BUS_TYPE.PCI".to_string())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("acpi_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.acpi.HID == \"PNP0C0A\";\n"));
        assert!(content.contains("fuchsia.acpi.FIRST_CID == \"PNP0C0B\";\n"));
        assert!(content.contains("fuchsia.acpi.BUS_TYPE == fuchsia.acpi.BUS_TYPE.PCI;\n"));
    }

    #[test]
    fn test_generate_bind_file_acpi_accept_array_hid() {
        let bind = DmlBind {
            acpi: Some(crate::parser::AcpiBind {
                hid: Some(Value::Array(vec![
                    Value::String("PNP0C0A".to_string()),
                    Value::String("PNP0C0B".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("acpi_driver", &bind, None, &[], "2026").unwrap();
        assert!(content.contains("accept fuchsia.acpi.HID {\n  \"PNP0C0A\",\n  \"PNP0C0B\",\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_acpi_triggers() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "acpi": { "hid": "PNP0C0A" },
                    "rules": { "fuchsia.ID": 10 },
                },
                {
                    "acpi": { "bus_type": "fuchsia.acpi.BUS_TYPE.I2C" },
                    "rules": { "fuchsia.ID": 20 },
                },
            ],
        }))
        .unwrap();
        let content = generate_bind_file("acpi_driver", &bind, None, &[], "2026").unwrap();
        let expected = "if fuchsia.acpi.HID == \"PNP0C0A\" {\n    fuchsia.ID == 10;\n} else {\n    fuchsia.acpi.BUS_TYPE == fuchsia.acpi.BUS_TYPE.I2C;\n    fuchsia.ID == 20;\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_nested_and_single_arm_one_of_rejected() {
        let nested: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "service": "fuchsia.hardware.usb.dci.UsbDciService",
                    "one_of": [
                        { "rules": { "fuchsia.ID": 1 } },
                        { "rules": { "fuchsia.ID": 2 } },
                    ],
                },
                { "rules": { "fuchsia.ID": 3 } },
            ],
        }))
        .unwrap();
        let err = generate_bind_file("nested", &nested, None, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("Nested 'one_of' is not supported"), "Unexpected error: {err}");

        let single: DmlBind = serde_json::from_value(serde_json::json!({
            "compat": "vendor,single",
            "one_of": [ { "rules": { "fuchsia.ID": ["x.ID.A", "x.ID.B"] } } ],
        }))
        .unwrap();
        let err = generate_bind_file("single", &single, None, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("at least two alternatives"), "Unexpected error: {err}");

        let empty = DmlBind { one_of: Some(vec![]), ..Default::default() };
        let err = generate_bind_file("empty", &empty, None, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("at least two alternatives"), "Unexpected error: {err}");
    }

    #[test]
    fn test_generate_bind_file_one_of_alternative_without_condition_errors() {
        // A non-last alternative without a single-valued property cannot be a branch condition.
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "rules": { "fuchsia.ID": ["a", "b"] } },
                { "compat": "vendor,c" },
            ],
        }))
        .unwrap();
        let err = generate_bind_file("no_cond", &bind, None, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("has no single-valued property"), "Unexpected error: {err}");
    }

    #[test]
    fn test_generate_bind_file_numeric_and_array_protocol() {
        let num_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": 1,
        }))
        .unwrap();
        let num_content = generate_bind_file("num_proto", &num_bind, None, &[], "2026").unwrap();
        assert!(num_content.ends_with("fuchsia.BIND_PROTOCOL == 1;\n"), "{num_content}");

        let arr_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": [1, "fuchsia.usb.BIND_PROTOCOL.INTERFACE"],
        }))
        .unwrap();
        let arr_content = generate_bind_file("arr_proto", &arr_bind, None, &[], "2026").unwrap();
        let expected =
            "accept fuchsia.BIND_PROTOCOL {\n  1,\n  fuchsia.usb.BIND_PROTOCOL.INTERFACE,\n}\n";
        assert!(arr_content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{arr_content}");
    }

    #[test]
    fn test_generate_bind_file_rejects_rule_objects_including_neq() {
        for bad_json in [
            serde_json::json!({ "protocol": { "neq": "fuchsia.usb.BIND_PROTOCOL.INTERFACE" } }),
            serde_json::json!({ "compat": { "neq": "vendor,dev" } }),
            serde_json::json!({ "pci": { "did": { "neq": ["0x191b", "0x1912"] } } }),
            serde_json::json!({ "node_name": { "neq": "excluded-node" } }),
            serde_json::json!({ "rules": { "fuchsia.BIND_AUTOBIND": { "neq": 0 } } }),
            serde_json::json!({ "protocol": { "neq": 1, "extra": 2 } }),
        ] {
            let bind: DmlBind = serde_json::from_value(bad_json.clone()).unwrap();
            let err =
                generate_bind_file("bad_obj", &bind, None, &[], "2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid") && err.contains("bind value type"),
                "Expected invalid bind value error for {bad_json}, got: {err}"
            );
        }
    }

    #[test]
    fn test_deny_unknown_fields_on_bind_structs() {
        for bad_json in [
            serde_json::json!({ "bogus": 1 }),
            serde_json::json!({ "vid": 1 }),
            serde_json::json!({ "pid": 1 }),
            serde_json::json!({ "did": 1 }),
            serde_json::json!({ "instance_id": 1 }),
            serde_json::json!({ "name": "comp" }),
            serde_json::json!({ "composite_name": "comp" }),
            serde_json::json!({ "nand": "fuchsia.nand.CLASS.FTL" }),
            serde_json::json!({ "banjo": "fuchsia.acpi.BIND_PROTOCOL.DEVICE" }),
            serde_json::json!({ "transport": "Driver" }),
            serde_json::json!({ "match_name": true }),
            serde_json::json!({ "sdio": { "function": 1 } }),
            serde_json::json!({ "id": 1 }),
            serde_json::json!({ "primary": { "node": "pdev" } }),
            serde_json::json!({ "pci": { "bogus": 1 } }),
            serde_json::json!({ "pci": { "topo": "0x0000aa" } }),
            serde_json::json!({ "usb": { "bogus": 1 } }),
            serde_json::json!({ "usb": { "bind_protocol": "fuchsia.usb.BIND_PROTOCOL.FUNCTION" } }),
            serde_json::json!({ "acpi": { "bogus": 1 } }),
        ] {
            let res: Result<DmlBind, _> = serde_json::from_value(bad_json.clone());
            assert!(res.is_err(), "Expected unknown field rejection for {bad_json}");
        }
    }

    #[test]
    fn test_rejects_all_shorthand_keys_in_rules() {
        let cases = [
            ("fuchsia.BIND_PROTOCOL", "protocol: ..."),
            ("fuchsia.Service", "service: ..."),
            ("fuchsia.COMPATIBLE", "compat: ..."),
            ("fuchsia.pci.VID", "pci: { vid: ... }"),
            ("fuchsia.pci.DID", "pci: { did: ... }"),
            ("fuchsia.pci.CLASS", "pci: { class: ... }"),
            ("fuchsia.pci.SUBCLASS", "pci: { subclass: ... }"),
            ("fuchsia.pci.INTERFACE", "pci: { interface: ... }"),
            ("fuchsia.usb.VID", "usb: { vid: ... }"),
            ("fuchsia.usb.PID", "usb: { pid: ... }"),
            ("fuchsia.usb.CLASS", "usb: { class: ... }"),
            ("fuchsia.usb.SUBCLASS", "usb: { subclass: ... }"),
            ("fuchsia.usb.PROTOCOL", "usb: { protocol: ... }"),
            ("fuchsia.acpi.HID", "acpi: { hid: ... }"),
            ("fuchsia.acpi.FIRST_CID", "acpi: { first_cid: ... }"),
            ("fuchsia.acpi.BUS_TYPE", "acpi: { bus_type: ... }"),
            ("fuchsia.NAME", "node_name: ..."),
        ];

        for (key, expected_shorthand) in cases {
            let mut rules = HashMap::new();
            rules.insert(key.to_string(), Value::Number(1.into()));
            let bind = DmlBind { rules: Some(rules), ..Default::default() };
            let err = generate_bind_file("bad_shorthand", &bind, None, &[], "2026")
                .unwrap_err()
                .to_string();
            let expected = format!(
                "Bind rule key '{}' in 'rules' has a first-class shorthand; use '{}' instead.",
                key, expected_shorthand
            );
            assert_eq!(err, expected, "Mismatch for key {key}");
        }

        // Removed/relaxed keys are allowed in `rules`.
        for allowed_key in
            ["fuchsia.pci.TOPO", "fuchsia.sdio.FUNCTION", "fuchsia.ID", "fuchsia.nand.CLASS"]
        {
            let mut rules = HashMap::new();
            rules.insert(allowed_key.to_string(), Value::Number(1.into()));
            let bind = DmlBind { rules: Some(rules), ..Default::default() };
            let content = generate_bind_file("allowed_rule", &bind, None, &[], "2026").unwrap();
            assert!(
                content.contains(&format!("{allowed_key} == 1;\n")),
                "Expected {allowed_key} rule in:\n{content}"
            );
        }
    }

    #[test]
    fn test_rejects_shorthand_keys_in_primary_one_of_and_additional_parents() {
        // 1. Inside PrimaryParent.bind.rules
        let primary_rules = PrimaryParent {
            node: "pci".to_string(),
            bind: serde_json::from_value(serde_json::json!({
                "rules": { "fuchsia.pci.VID": "0x8086" },
            }))
            .unwrap(),
        };
        let err =
            generate_bind_file("test", &DmlBind::default(), Some(&primary_rules), &[], "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("pci: { vid: ... }"), "{err}");

        // 2. Inside PrimaryParent.bind.one_of
        let primary_one_of = PrimaryParent {
            node: "pdev".to_string(),
            bind: serde_json::from_value(serde_json::json!({
                "one_of": [
                    { "rules": { "fuchsia.usb.VID": "0x18d1" } },
                    { "compat": "vendor,dev" },
                ],
            }))
            .unwrap(),
        };
        let err =
            generate_bind_file("test", &DmlBind::default(), Some(&primary_one_of), &[], "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("usb: { vid: ... }"), "{err}");

        // 3. Inside top-level one_of
        let top_one_of: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "rules": { "fuchsia.acpi.HID": "PNP0501" } },
                { "compat": "vendor,dev" },
            ]
        }))
        .unwrap();
        let err =
            generate_bind_file("test", &top_one_of, None, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("acpi: { hid: ... }"), "{err}");

        // 4. Inside additional_parents
        let parent_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "rules": { "fuchsia.NAME": "gpio-reset" }
        }))
        .unwrap();
        let additional = vec![AdditionalParentInfo {
            parent_name: "gpio-reset".to_string(),
            service_name: Some("fuchsia.hardware.gpio.Service".to_string()),
            optional: false,
            bind: Some(parent_bind),
        }];
        let err = generate_bind_file("test", &DmlBind::default(), None, &additional, "2026")
            .unwrap_err()
            .to_string();
        assert!(err.contains("node_name: ..."), "{err}");
    }

    #[test]
    fn test_one_of_fold_single_key_compat() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "fuchsia,test-parent" },
                { "compat": "fuchsia,test-composite" },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("test", &bind, None, &[], "2026").unwrap();
        let expected = "accept fuchsia.COMPATIBLE {\n  \"fuchsia,test-parent\",\n  \"fuchsia,test-composite\",\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
        assert!(!content.contains("if "), "Expected no if/else in:\n{content}");
    }

    #[test]
    fn test_one_of_fold_shared_conditions_usb_cdc_ecm_shape() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                    "usb": { "class": 2, "subclass": 6, "protocol": 0 },
                },
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION",
                    "usb": { "class": 2, "subclass": 6, "protocol": 0 },
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("usb-cdc-ecm", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "accept fuchsia.BIND_PROTOCOL {\n",
            "  fuchsia.usb.BIND_PROTOCOL.INTERFACE,\n",
            "  fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION,\n",
            "}\n",
            "fuchsia.usb.CLASS == 2;\n",
            "fuchsia.usb.SUBCLASS == 6;\n",
            "fuchsia.usb.PROTOCOL == 0;\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
        assert!(!content.contains("if "), "Expected no if/else in:\n{content}");
    }

    #[test]
    fn test_one_of_fold_merges_existing_accept() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": ["a", "b"] },
                { "compat": "c" },
                { "compat": "b" },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("merge", &bind, None, &[], "2026").unwrap();
        let expected = "accept fuchsia.COMPATIBLE {\n  \"a\",\n  \"b\",\n  \"c\",\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_fold_shared_accept_order_insensitive() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                    "usb": { "subclass": [1, 2] },
                },
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION",
                    "usb": { "subclass": [2, 1] },
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("shared_accept", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "accept fuchsia.BIND_PROTOCOL {\n",
            "  fuchsia.usb.BIND_PROTOCOL.INTERFACE,\n",
            "  fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION,\n",
            "}\n",
            "accept fuchsia.usb.SUBCLASS {\n",
            "  1,\n",
            "  2,\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_no_fold_two_differing_keys() {
        // Matches usb-audio's shape: differs in both protocol and usb.subclass.
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                    "usb": { "class": 1, "subclass": 1, "protocol": 0 },
                },
                {
                    "protocol": "fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION",
                    "usb": { "class": 1, "subclass": [1, 2], "protocol": 0 },
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("usb-audio", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "if fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE {\n",
            "    fuchsia.usb.CLASS == 1;\n",
            "    fuchsia.usb.SUBCLASS == 1;\n",
            "    fuchsia.usb.PROTOCOL == 0;\n",
            "} else {\n",
            "    fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE_ASSOCIATION;\n",
            "    fuchsia.usb.CLASS == 1;\n",
            "    accept fuchsia.usb.SUBCLASS {\n",
            "      1,\n",
            "      2,\n",
            "    }\n",
            "    fuchsia.usb.PROTOCOL == 0;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_no_fold_different_key_sets() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "a", "rules": { "fuchsia.ID": 1 } },
                { "compat": "b" },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("diff_keys", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\n",
            "if fuchsia.COMPATIBLE == \"a\" {\n",
            "    fuchsia.ID == 1;\n",
            "} else {\n",
            "    fuchsia.COMPATIBLE == \"b\";\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_no_fold_shared_service_trigger() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "service": "fuchsia.hardware.test.Service", "rules": { "fuchsia.ID": 1 } },
                { "service": "fuchsia.hardware.test.Service", "rules": { "fuchsia.ID": 2 } },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("shared_svc", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "using fuchsia;\n\n",
            "if fuchsia.Service == \"fuchsia.hardware.test.Service\" {\n",
            "    fuchsia.ID == 1;\n",
            "} else {\n",
            "    fuchsia.Service == \"fuchsia.hardware.test.Service\";\n",
            "    fuchsia.ID == 2;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_no_fold_shared_compat_trigger() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "vendor,dev", "rules": { "fuchsia.ID": 1 } },
                { "compat": "vendor,dev", "rules": { "fuchsia.ID": 2 } },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("shared_compat", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\n",
            "if fuchsia.COMPATIBLE == \"vendor,dev\" {\n",
            "    fuchsia.ID == 1;\n",
            "} else {\n",
            "    fuchsia.COMPATIBLE == \"vendor,dev\";\n",
            "    fuchsia.ID == 2;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_fold_node_name() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "node_name": "a" },
                { "node_name": "b" },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("node_name", &bind, None, &[], "2026").unwrap();
        let expected = "accept fuchsia.NAME {\n  \"a\",\n  \"b\",\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_fold_keeps_parent_statements() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "service": "fuchsia.hardware.test.Service",
            "one_of": [
                { "rules": { "fuchsia.ID": 1 } },
                { "rules": { "fuchsia.ID": 2 } },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("parent_stmts", &bind, None, &[], "2026").unwrap();
        let expected = concat!(
            "using fuchsia;\n\n",
            "fuchsia.Service == \"fuchsia.hardware.test.Service\";\n",
            "accept fuchsia.ID {\n",
            "  1,\n",
            "  2,\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_fold_in_additional_parent_and_primary() {
        let primary = PrimaryParent {
            node: "pdev".to_string(),
            bind: serde_json::from_value(serde_json::json!({
                "one_of": [
                    { "rules": { "fuchsia.ID": 0 } },
                    { "rules": { "fuchsia.ID": 1 } },
                ],
            }))
            .unwrap(),
        };
        let parent_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "rules": { "fuchsia.ID": 0 } },
                { "rules": { "fuchsia.ID": 1 } },
            ]
        }))
        .unwrap();
        let additional = vec![AdditionalParentInfo {
            parent_name: "extra".to_string(),
            service_name: Some("fuchsia.hardware.gpio.Service".to_string()),
            optional: false,
            bind: Some(parent_bind),
        }];
        let content =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &additional, "2026")
                .unwrap();
        let expected_primary =
            "primary parent \"pdev\" {\n  accept fuchsia.ID {\n    0,\n    1,\n  }\n}\n";
        let expected_extra = "parent \"extra\" {\n  fuchsia.Service == \"fuchsia.hardware.gpio.Service\";\n  accept fuchsia.ID {\n    0,\n    1,\n  }\n}\n";
        assert!(content.contains(expected_primary), "Got:\n{content}");
        assert!(content.contains(expected_extra), "Got:\n{content}");
        assert!(!content.contains("if "), "Got:\n{content}");
    }

    #[test]
    fn test_composite_parent_node_name_validation() {
        let primary = PrimaryParent {
            node: "pdev".to_string(),
            bind: DmlBind {
                compat: Some(Value::String("vendor,dev".to_string())),
                ..Default::default()
            },
        };

        // 1. Non-composite `program.bind` `node_name` is always allowed (including with other rules
        //    or arrays).
        let non_composite: DmlBind = serde_json::from_value(serde_json::json!({
            "service": "fuchsia.hardware.i2c.Service",
            "node_name": ["a", "b"],
        }))
        .unwrap();
        assert!(generate_bind_file("non_comp", &non_composite, None, &[], "2026").is_ok());

        // 2. Sole-property composite parent (`node_name == parent_name`, no service/protocol or
        //    other bind fields) is allowed.
        let sole_parent = vec![AdditionalParentInfo {
            parent_name: "interrupt-controller-0".to_string(),
            service_name: None,
            optional: false,
            bind: Some(DmlBind {
                node_name: Some(Value::String("interrupt-controller-0".to_string())),
                ..Default::default()
            }),
        }];
        let content =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &sole_parent, "2026")
                .unwrap();
        assert!(content.contains(
            "parent \"interrupt-controller-0\" {\n  fuchsia.NAME == \"interrupt-controller-0\";\n}"
        ));

        // 3. Composite parent with `service` + `node_name: "<same>"` is rejected.
        let with_service = vec![AdditionalParentInfo {
            parent_name: "register-reset".to_string(),
            service_name: Some("fuchsia.hardware.registers.Service".to_string()),
            optional: false,
            bind: Some(DmlBind {
                node_name: Some(Value::String("register-reset".to_string())),
                ..Default::default()
            }),
        }];
        let err =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &with_service, "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Redundant 'node_name: \"register-reset\"'"), "{err}");

        // 4. Composite parent with `node_name: "<same>"` + another bind rule is rejected.
        let with_rules = vec![AdditionalParentInfo {
            parent_name: "adc-0".to_string(),
            service_name: None,
            optional: false,
            bind: Some(
                serde_json::from_value(serde_json::json!({
                    "node_name": "adc-0",
                    "rules": { "fuchsia.ID": 0 },
                }))
                .unwrap(),
            ),
        }];
        let err =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &with_rules, "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Redundant 'node_name: \"adc-0\"'"), "{err}");

        // 5. Composite parent with `node_name: "<different>"` is rejected.
        let mismatched = vec![AdditionalParentInfo {
            parent_name: "interrupt-controller-0".to_string(),
            service_name: None,
            optional: false,
            bind: Some(DmlBind {
                node_name: Some(Value::String("interrupt-controller-1".to_string())),
                ..Default::default()
            }),
        }];
        let err =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &mismatched, "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Unsatisfiable 'node_name:"), "{err}");

        // 6. Composite parent with array `node_name` is rejected.
        let array_name = vec![AdditionalParentInfo {
            parent_name: "interrupt-controller-0".to_string(),
            service_name: None,
            optional: false,
            bind: Some(
                serde_json::from_value(serde_json::json!({
                    "node_name": ["interrupt-controller-0", "interrupt-controller-1"],
                }))
                .unwrap(),
            ),
        }];
        let err =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &array_name, "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Invalid array 'node_name'"), "{err}");

        // 7. Composite parent with `one_of` branch containing redundant `node_name` is rejected.
        let one_of_redundant = vec![AdditionalParentInfo {
            parent_name: "adc-0".to_string(),
            service_name: None,
            optional: false,
            bind: Some(
                serde_json::from_value(serde_json::json!({
                    "one_of": [
                        { "node_name": "adc-0", "rules": { "fuchsia.ID": 0 } },
                        { "node_name": "adc-0", "rules": { "fuchsia.ID": 1 } },
                    ],
                }))
                .unwrap(),
            ),
        }];
        let err = generate_bind_file(
            "comp",
            &DmlBind::default(),
            Some(&primary),
            &one_of_redundant,
            "2026",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Redundant 'node_name: \"adc-0\"'"), "{err}");

        // 8. 1-element array `node_name: ["x"]` on composite parent is rejected.
        let single_elem_array = vec![AdditionalParentInfo {
            parent_name: "x".to_string(),
            service_name: None,
            optional: false,
            bind: Some(serde_json::from_value(serde_json::json!({ "node_name": ["x"] })).unwrap()),
        }];
        let err = generate_bind_file(
            "comp",
            &DmlBind::default(),
            Some(&primary),
            &single_elem_array,
            "2026",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Invalid array 'node_name'"), "{err}");

        // 9. Multi-branch `one_of: [{ node_name: "x" }, { compat: "vendor,a" }]` is rejected.
        let one_of_mixed = vec![AdditionalParentInfo {
            parent_name: "x".to_string(),
            service_name: None,
            optional: false,
            bind: Some(
                serde_json::from_value(serde_json::json!({
                    "one_of": [
                        { "node_name": "x" },
                        { "compat": "vendor,a" },
                    ],
                }))
                .unwrap(),
            ),
        }];
        let err =
            generate_bind_file("comp", &DmlBind::default(), Some(&primary), &one_of_mixed, "2026")
                .unwrap_err()
                .to_string();
        assert!(err.contains("Redundant 'node_name: \"x\"'"), "{err}");

        // 10. Sole-property primary parent `{ node: "foo", bind: { node_name: "foo" } }` is allowed.
        let sole_primary = PrimaryParent {
            node: "foo".to_string(),
            bind: DmlBind {
                node_name: Some(Value::String("foo".to_string())),
                ..Default::default()
            },
        };
        let content =
            generate_bind_file("comp", &DmlBind::default(), Some(&sole_primary), &[], "2026")
                .unwrap();
        assert!(content.contains("primary parent \"foo\" {\n  fuchsia.NAME == \"foo\";\n}"));
    }
}
