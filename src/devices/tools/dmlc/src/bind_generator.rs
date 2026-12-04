// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::parser::DmlBind;
use anyhow::anyhow;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;

fn shorthand_for_rule_key(key: &str) -> Option<&'static str> {
    match key {
        "fuchsia.BIND_PROTOCOL" => Some("protocol: ..."),
        "fuchsia.Service" => Some("service: ..."),
        "fuchsia.BIND_PLATFORM_DEV_VID" => Some("vid: ..."),
        "fuchsia.BIND_PLATFORM_DEV_PID" => Some("pid: ..."),
        "fuchsia.BIND_PLATFORM_DEV_DID" => Some("did: ..."),
        "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID" => Some("instance_id: ..."),
        "fuchsia.COMPATIBLE" => Some("compat: ..."),
        "fuchsia.pci.VID" => Some("pci: { vid: ... }"),
        "fuchsia.pci.DID" => Some("pci: { did: ... }"),
        "fuchsia.pci.CLASS" => Some("pci: { class: ... }"),
        "fuchsia.pci.SUBCLASS" => Some("pci: { subclass: ... }"),
        "fuchsia.pci.INTERFACE" => Some("pci: { interface: ... }"),
        "fuchsia.pci.TOPO" => Some("pci: { topo: ... }"),
        "fuchsia.usb.VID" => Some("usb: { vid: ... }"),
        "fuchsia.usb.PID" => Some("usb: { pid: ... }"),
        "fuchsia.usb.CLASS" => Some("usb: { class: ... }"),
        "fuchsia.usb.SUBCLASS" => Some("usb: { subclass: ... }"),
        "fuchsia.usb.PROTOCOL" => Some("usb: { protocol: ... }"),
        "fuchsia.sdio.VID" => Some("sdio: { vid: ... }"),
        "fuchsia.sdio.PID" => Some("sdio: { pid: ... }"),
        "fuchsia.sdio.FUNCTION" => Some("sdio: { function: ... }"),
        "fuchsia.acpi.HID" => Some("acpi: { hid: ... }"),
        "fuchsia.acpi.FIRST_CID" => Some("acpi: { first_cid: ... }"),
        "fuchsia.acpi.BUS_TYPE" => Some("acpi: { bus_type: ... }"),
        "fuchsia.NAME" => Some("node_name: ... (or match_name: true)"),
        "fuchsia.ID" => Some("id: ..."),
        "fuchsia.nand.CLASS" => Some("nand: ..."),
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

/// Validates that no `rules` block (including inside `primary` and nested `one_of` alternatives)
/// uses a bind property key that has a first-class shorthand field.
pub fn validate_no_shorthand_rules(bind: &DmlBind) -> Result<(), anyhow::Error> {
    if let Some(rules) = &bind.rules {
        validate_rules_map(rules)?;
    }
    if let Some(primary) = &bind.primary {
        if let Some(rules) = &primary.rules {
            validate_rules_map(rules)?;
        }
        for alt in primary.one_of.iter().flatten() {
            validate_no_shorthand_rules(alt)?;
        }
    }
    for alt in bind.one_of.iter().flatten() {
        validate_no_shorthand_rules(alt)?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct AdditionalParentInfo {
    pub parent_name: String,
    pub service_name: Option<String>,
    pub banjo_name: Option<String>,
    pub transport: String,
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
    !val.is_array() && !val.is_object()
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
    /// `key != v;` once per value.
    Neq { key: String, values: Vec<String> },
}

impl Cond {
    fn key(&self) -> &str {
        match self {
            Cond::Eq { key, .. } | Cond::Accept { key, .. } | Cond::Neq { key, .. } => key,
        }
    }

    /// Values this condition admits, or `None` for `!=`.
    fn admitted(&self) -> Option<Vec<&str>> {
        match self {
            Cond::Eq { value, .. } => Some(vec![value.as_str()]),
            Cond::Accept { values, .. } => Some(values.iter().map(String::as_str).collect()),
            Cond::Neq { .. } => None,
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
            Cond::Neq { key, values } => {
                for v in values {
                    out.push_str(&format!("{key} != {v};\n"));
                }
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
        Value::Object(map) => {
            if map.len() != 1 || !map.contains_key("neq") {
                return Err(anyhow!(
                    "Unsupported rule object operator for '{}': {:?} (expected 'neq')",
                    key,
                    map
                ));
            }
            match map.get("neq") {
                // A list of values emits one inequality per value.
                Some(Value::Array(neq_vals)) => {
                    if neq_vals.is_empty() {
                        return Err(anyhow!("Empty 'neq' list for rule '{}'", key));
                    }
                    let mut values = Vec::with_capacity(neq_vals.len());
                    for neq_val in neq_vals {
                        values.push(format_val(neq_val)?);
                    }
                    Ok(Cond::Neq { key: key.to_string(), values })
                }
                Some(neq_val) => {
                    Ok(Cond::Neq { key: key.to_string(), values: vec![format_val(neq_val)?] })
                }
                None => unreachable!(),
            }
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

fn get_effective_protocol(bind: &DmlBind) -> Option<Cow<'_, Value>> {
    if let Some(proto) = &bind.protocol {
        Some(Cow::Borrowed(proto))
    } else {
        bind.usb
            .as_ref()
            .and_then(|u| u.bind_protocol.as_ref())
            .map(|bp| Cow::Owned(Value::String(bp.clone())))
    }
}

fn collect_bind_conds(
    bind: &DmlBind,
    trigger: Option<&TriggerKind>,
) -> Result<Vec<Cond>, anyhow::Error> {
    let mut conds = Vec::new();
    if !matches!(trigger, Some(TriggerKind::Protocol(_))) {
        if let Some(proto) = get_effective_protocol(bind) {
            conds.push(property_cond("fuchsia.BIND_PROTOCOL", &proto)?);
        } else if let Some(banjo) = &bind.banjo {
            conds.push(Cond::Eq { key: "fuchsia.BIND_PROTOCOL".to_string(), value: banjo.clone() });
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
        if let Some(topo) = &pci.topo {
            conds.push(property_cond("fuchsia.pci.TOPO", topo)?);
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
    if let Some(sdio) = &bind.sdio {
        if !matches!(trigger, Some(TriggerKind::SdioVid(_))) {
            if let Some(vid) = &sdio.vid {
                conds.push(property_cond("fuchsia.sdio.VID", vid)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::SdioPid(_))) {
            if let Some(pid) = &sdio.pid {
                conds.push(property_cond("fuchsia.sdio.PID", pid)?);
            }
        }
        if !matches!(trigger, Some(TriggerKind::SdioFunction(_))) {
            if let Some(function) = &sdio.function {
                conds.push(property_cond("fuchsia.sdio.FUNCTION", function)?);
            }
        }
    }
    if !matches!(trigger, Some(TriggerKind::Id(_))) {
        if let Some(id) = &bind.id {
            conds.push(property_cond("fuchsia.ID", id)?);
        }
    }
    if !matches!(trigger, Some(TriggerKind::Nand(_))) {
        if let Some(nand) = &bind.nand {
            conds.push(property_cond("fuchsia.nand.CLASS", nand)?);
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
        // Nested `one_of` keeps the chain (the inner one_of is still folded on its own when
        // the arm is lowered). An unfilled `match_name` (program.bind) is silently dropped by
        // the generator; keep today's lowering (and its "no single-valued property" error)
        // rather than turning that arm into "match anything".
        if alt.one_of.is_some() || (alt.match_name == Some(true) && alt.node_name.is_none()) {
            return Ok(None);
        }
        let conds = collect_bind_conds(alt, None)?;
        // `!=` is never folded: it is not trivial anyway, and leaving it out keeps the change
        // minimal.
        if conds.is_empty() || conds.iter().any(|c| matches!(c, Cond::Neq { .. })) {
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
            .and_then(Cond::admitted)
            .map(|v| v.into_iter().map(str::to_string).collect())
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
        for v in arm.iter().find(|c| c.key() == fold_key).and_then(Cond::admitted).unwrap() {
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
    SdioVid(String),
    SdioPid(String),
    SdioFunction(String),
    NodeName(String),
    AcpiHid(String),
    AcpiBusType(String),
    Id(String),
    Nand(String),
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
            TriggerKind::SdioVid(_) => "fuchsia.sdio.VID",
            TriggerKind::SdioPid(_) => "fuchsia.sdio.PID",
            TriggerKind::SdioFunction(_) => "fuchsia.sdio.FUNCTION",
            TriggerKind::NodeName(_) => "fuchsia.NAME",
            TriggerKind::AcpiHid(_) => "fuchsia.acpi.HID",
            TriggerKind::AcpiBusType(_) => "fuchsia.acpi.BUS_TYPE",
            TriggerKind::Id(_) => "fuchsia.ID",
            TriggerKind::Nand(_) => "fuchsia.nand.CLASS",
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
            | TriggerKind::SdioVid(s)
            | TriggerKind::SdioPid(s)
            | TriggerKind::SdioFunction(s)
            | TriggerKind::NodeName(s)
            | TriggerKind::AcpiHid(s)
            | TriggerKind::AcpiBusType(s)
            | TriggerKind::Id(s)
            | TriggerKind::Nand(s)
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
    if let Some(rules) = &alt.rules {
        if let Some(autobind_val) = rules.get("fuchsia.BIND_AUTOBIND")
            && is_single_bind_value(autobind_val)
        {
            return Ok(Some(TriggerKind::Rule(
                "fuchsia.BIND_AUTOBIND".to_string(),
                autobind_val.clone(),
                format!("fuchsia.BIND_AUTOBIND == {}", format_bind_val(autobind_val)?),
            )));
        }
    }
    if let Some(Value::String(s)) = &alt.compat {
        return Ok(Some(TriggerKind::Compat(format!("fuchsia.COMPATIBLE == \"{}\"", s))));
    }
    if let Some(proto) = get_effective_protocol(alt) {
        if is_single_bind_value(&proto) {
            return Ok(Some(TriggerKind::Protocol(format!(
                "fuchsia.BIND_PROTOCOL == {}",
                format_bind_val(&proto)?
            ))));
        }
    } else if let Some(banjo) = &alt.banjo {
        return Ok(Some(TriggerKind::Protocol(format!("fuchsia.BIND_PROTOCOL == {}", banjo))));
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
    if let Some(sdio) = &alt.sdio {
        if let Some(vid) = &sdio.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::SdioVid(format!(
                "fuchsia.sdio.VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(pid) = &sdio.pid
            && is_single_bind_value(pid)
        {
            return Ok(Some(TriggerKind::SdioPid(format!(
                "fuchsia.sdio.PID == {}",
                format_bind_val(pid)?
            ))));
        }
        if let Some(function) = &sdio.function
            && is_single_bind_value(function)
        {
            return Ok(Some(TriggerKind::SdioFunction(format!(
                "fuchsia.sdio.FUNCTION == {}",
                format_bind_val(function)?
            ))));
        }
    }
    if let Some(id) = &alt.id
        && is_single_bind_value(id)
    {
        return Ok(Some(TriggerKind::Id(format!("fuchsia.ID == {}", format_bind_val(id)?))));
    }
    if let Some(nand) = &alt.nand
        && is_single_bind_value(nand)
    {
        return Ok(Some(TriggerKind::Nand(format!(
            "fuchsia.nand.CLASS == {}",
            format_bind_val(nand)?
        ))));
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

fn generate_simple_bind_rules(bind: &DmlBind) -> Result<String, anyhow::Error> {
    generate_simple_bind_rules_excluding(bind, None)
}

/// Generates the statements for `bind` (except `trigger`), followed by its `one_of` alternatives:
/// either folded into a single conjunction with an `accept` list (via `try_fold_one_of`) or
/// lowered to an `if`/`else` chain. An alternative may itself contain `one_of`, which lowers
/// recursively inside that alternative's branch.
fn generate_simple_bind_rules_excluding(
    bind: &DmlBind,
    trigger: Option<&TriggerKind>,
) -> Result<String, anyhow::Error> {
    let mut content = String::new();
    if let Some(alternatives) = &bind.one_of {
        if alternatives.is_empty() {
            return Err(anyhow!("'one_of' must list at least one alternative"));
        }
        content.push_str(&generate_simple_bind_statements_excluding(bind, trigger)?);
        if let Some(folded) = try_fold_one_of(alternatives)? {
            content.push_str(&emit_conds(&folded));
            return Ok(content);
        }

        let mut last_had_trigger = false;
        let num_alts = alternatives.len();
        for (i, alt) in alternatives.iter().enumerate() {
            let is_last = i == num_alts - 1 && num_alts > 1;
            let trigger_opt = if is_last { None } else { get_trigger(alt)? };
            let has_trigger = trigger_opt.is_some();

            // Only the last alternative becomes an unconditional `else`; any other alternative
            // needs a condition, or the alternatives after it would be dropped.
            if !has_trigger && num_alts > 1 && !is_last {
                return Err(anyhow!(
                    "'one_of' alternative {} has no single-valued property to use as its branch condition (only the last alternative may omit one): {:?}",
                    i,
                    alt
                ));
            }

            if i == 0 {
                if let Some(trigger) = &trigger_opt {
                    content.push_str(&format!("if {} {{\n", trigger.condition_str()));
                    last_had_trigger = true;
                } else {
                    // A single alternative without a condition is unconditional.
                    content.push_str(&generate_simple_bind_rules(alt)?);
                    return Ok(content);
                }
            } else {
                if let Some(trigger) = &trigger_opt {
                    content.push_str(&format!("}} else if {} {{\n", trigger.condition_str()));
                    last_had_trigger = true;
                } else {
                    content.push_str("} else {\n");
                    last_had_trigger = false;
                }
            }

            let statements = generate_simple_bind_rules_excluding(alt, trigger_opt.as_ref())?;

            if statements.trim().is_empty() {
                content.push_str("    true;\n");
            } else {
                for line in statements.lines() {
                    if !line.trim().is_empty() {
                        content.push_str(&format!("    {}\n", line));
                    }
                }
            }

            if !has_trigger {
                break;
            }
        }
        if last_had_trigger {
            content.push_str("} else {\n    false;\n}\n");
        } else {
            content.push_str("}\n");
        }
    } else {
        content.push_str(&generate_simple_bind_statements_excluding(bind, trigger)?);
    }
    Ok(content)
}

pub fn generate_bind_file(
    driver_name: &str,
    bind: &DmlBind,
    additional_parents: &[AdditionalParentInfo],
    year: &str,
) -> Result<String, anyhow::Error> {
    validate_no_shorthand_rules(bind)?;
    for parent in additional_parents {
        if let Some(parent_bind) = &parent.bind {
            validate_no_shorthand_rules(parent_bind)?;
        }
    }

    let mut content = String::new();

    let is_composite = bind.primary.is_some() || !additional_parents.is_empty();

    if is_composite {
        let comp_name = bind.composite_name.as_deref().unwrap_or(driver_name).replace("-", "_");
        content.push_str(&format!("composite {};\n\n", comp_name));
        content.push_str("using fuchsia;\n\n");

        if let Some(primary) = &bind.primary {
            content.push_str(&format!("primary parent \"{}\" {{\n", primary.node));

            let dml_bind = DmlBind {
                protocol: primary.protocol.clone(),
                service: primary.service.clone(),
                banjo: primary.banjo.clone(),
                transport: primary.transport.clone(),
                compat: primary.compat.clone(),
                pci: primary.pci.clone(),
                usb: primary.usb.clone(),
                acpi: primary.acpi.clone(),
                sdio: primary.sdio.clone(),
                id: primary.id.clone(),
                nand: primary.nand.clone(),
                node_name: primary.node_name.clone(),
                match_name: primary.match_name,
                primary: None,
                one_of: primary.one_of.clone(),
                rules: primary.rules.clone(),
                composite_name: None,
            };
            let rules_str = generate_simple_bind_rules(&dml_bind)?;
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

        let primary_node_name = bind.primary.as_ref().map(|p| p.node.as_str());
        let mut grouped_parents = std::collections::BTreeMap::<
            String,
            (Vec<(Option<String>, Option<String>, String)>, bool, Option<DmlBind>),
        >::new();
        for parent in additional_parents {
            if Some(parent.parent_name.as_str()) == primary_node_name {
                continue;
            }
            let entry = grouped_parents
                .entry(parent.parent_name.clone())
                .or_insert_with(|| (Vec::new(), true, None));
            entry.0.push((
                parent.service_name.clone(),
                parent.banjo_name.clone(),
                parent.transport.clone(),
            ));
            entry.1 = entry.1 && parent.optional;
            if parent.bind.is_some() && entry.2.is_none() {
                entry.2 = parent.bind.clone();
            }
        }

        for (parent_name, (capabilities, optional, parent_bind)) in grouped_parents {
            let prefix = if optional { "optional " } else { "" };
            content.push_str(&format!("{}parent \"{}\" {{\n", prefix, parent_name));
            let mut sorted_capabilities: Vec<_> = capabilities.iter().collect();
            sorted_capabilities.sort_unstable();
            for (service_name, banjo_name, _transport) in sorted_capabilities {
                if let Some(banjo_name) = banjo_name {
                    content.push_str(&format!("  fuchsia.BIND_PROTOCOL == {};\n", banjo_name));
                }
                if let Some(service_name) = service_name {
                    content.push_str(&format!("  fuchsia.Service == \"{}\";\n", service_name));
                }
            }
            if let Some(bind_rules) = parent_bind {
                let rules_str = generate_simple_bind_rules(&bind_rules)?;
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
    fn test_generate_bind_file_composite_grouping() {
        let bind = DmlBind {
            primary: Some(crate::parser::BindPrimary {
                node: "pdev".to_string(),
                compat: Some(Value::String("fuchsia,gpio-buttons".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        };

        let additional_parents = vec![
            AdditionalParentInfo {
                parent_name: "gpio-init".to_string(),
                service_name: Some("fuchsia.gpio.Init".to_string()),
                banjo_name: None,
                transport: "Driver".to_string(),
                optional: false,
                bind: None,
            },
            AdditionalParentInfo {
                parent_name: "gpio-init".to_string(),
                service_name: Some("fuchsia.hardware.gpio.Service".to_string()),
                banjo_name: None,
                transport: "Driver".to_string(),
                optional: true,
                bind: None,
            },
            AdditionalParentInfo {
                parent_name: "pwm-init".to_string(),
                service_name: Some("fuchsia.pwm.Init".to_string()),
                banjo_name: None,
                transport: "Driver".to_string(),
                optional: true,
                bind: None,
            },
        ];

        let content = generate_bind_file("buttons", &bind, &additional_parents, "2026").unwrap();

        assert!(content.contains("using fuchsia;"));

        let expected_gpio_init = "parent \"gpio-init\" {\n  fuchsia.Service == \"fuchsia.gpio.Init\";\n  fuchsia.Service == \"fuchsia.hardware.gpio.Service\";\n}";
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
    }

    #[test]
    fn test_generate_bind_file_simple_one_of() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind { id: Some(Value::Number(125.into())), ..Default::default() },
                DmlBind {
                    compat: Some(Value::String("fuchsia,my-compat".to_string())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let content = generate_bind_file("my_driver", &bind, &[], "2025").unwrap();

        assert!(content.contains("// Copyright 2025 The Fuchsia Authors. All rights reserved."));
        let expected = "if fuchsia.ID == 125 {\n    true;\n} else {\n    fuchsia.COMPATIBLE == \"fuchsia,my-compat\";\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_simple_one_of_array_compat() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind { id: Some(Value::Number(125.into())), ..Default::default() },
                DmlBind {
                    compat: Some(Value::Array(vec![Value::String(
                        "fuchsia,my-compat".to_string(),
                    )])),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let content = generate_bind_file("my_driver", &bind, &[], "2026").unwrap();

        assert!(content.contains("// Copyright 2026 The Fuchsia Authors. All rights reserved."));
        let expected = "if fuchsia.ID == 125 {\n    true;\n} else {\n    accept fuchsia.COMPATIBLE {\n      \"fuchsia,my-compat\",\n    }\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_name_branching_and_fallback_else() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    node_name: Some(Value::String("adc-0".to_string())),
                    ..Default::default()
                },
                DmlBind { id: Some(Value::Number(0.into())), ..Default::default() },
            ]),
            ..Default::default()
        };

        let content = generate_bind_file("aml_thermistor", &bind, &[], "2026").unwrap();
        assert!(content.contains(
            "if fuchsia.NAME == \"adc-0\" {\n    true;\n} else {\n    fuchsia.ID == 0;\n}"
        ));
    }

    #[test]
    fn test_generate_bind_file_composite_name_override() {
        let bind = DmlBind {
            composite_name: Some("custom_composite_name".to_string()),
            primary: Some(crate::parser::BindPrimary {
                node: "pdev".to_string(),
                compat: Some(Value::String("fuchsia,custom".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        };

        let content = generate_bind_file("original_driver_name", &bind, &[], "2026").unwrap();
        assert!(content.contains("composite custom_composite_name;\n"));
    }

    #[test]
    fn test_generate_bind_file_non_equality_rule() {
        let mut rules = std::collections::HashMap::new();
        let mut neq_map = serde_json::Map::new();
        neq_map.insert("neq".to_string(), Value::Number(1.into()));
        rules.insert("fuchsia.BIND_AUTOBIND".to_string(), Value::Object(neq_map));

        let bind = DmlBind { rules: Some(rules), ..Default::default() };

        let content = generate_bind_file("serial", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_AUTOBIND != 1;\n"));
    }

    #[test]
    fn test_generate_bind_file_empty_bind() {
        let bind = DmlBind::default();
        let content = generate_bind_file("driver_serve_fidl", &bind, &[], "2026").unwrap();
        assert!(content.contains("// Copyright 2026 The Fuchsia Authors. All rights reserved."));
        assert!(content.contains("true;\n"), "Expected true; in content:\n{}", content);
    }

    #[test]
    fn test_generate_bind_file_empty_primary_fallback() {
        let bind = DmlBind {
            primary: Some(crate::parser::BindPrimary {
                node: "pdev".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };

        let content = generate_bind_file("my_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("using fuchsia;\n"));
        assert!(content.contains(
            "primary parent \"pdev\" {\n  fuchsia.Service == \"fuchsia.hardware.platform.device.Service\";\n}"
        ));
    }

    #[test]
    fn test_generate_bind_file_banjo_capability() {
        let bind = DmlBind {
            primary: Some(crate::parser::BindPrimary {
                node: "acpi".to_string(),
                banjo: Some("fuchsia.acpi.BIND_PROTOCOL.DEVICE".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let additional = vec![AdditionalParentInfo {
            parent_name: "test".to_string(),
            service_name: None,
            banjo_name: Some("fuchsia.test.BIND_PROTOCOL.DEVICE".to_string()),
            transport: "Banjo".to_string(),
            optional: false,
            bind: None,
        }];

        let content = generate_bind_file("my_driver", &bind, &additional, "2026").unwrap();
        assert!(content.contains(
            "primary parent \"acpi\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.acpi.BIND_PROTOCOL.DEVICE;\n}"
        ));
        assert!(content.contains(
            "parent \"test\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.test.BIND_PROTOCOL.DEVICE;\n}"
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
                topo: Some(Value::String("0x05".to_string())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.pci.VID == fuchsia.pci.VID.INTEL;\n"));
        assert!(content.contains("fuchsia.pci.DID == 0x1234;\n"));
        assert!(content.contains("fuchsia.pci.CLASS == 0x01;\n"));
        assert!(content.contains("fuchsia.pci.SUBCLASS == 0x02;\n"));
        assert!(content.contains("fuchsia.pci.INTERFACE == 0x03;\n"));
        assert!(content.contains("fuchsia.pci.TOPO == 0x05;\n"));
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
        let content = generate_bind_file("pci_driver", &bind, &[], "2026").unwrap();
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
                bind_protocol: None,
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("pci_driver", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("if fuchsia.usb.VID == fuchsia.usb.VID.GOOGLE {\n    fuchsia.usb.PID == 0x1234;\n} else {\n    fuchsia.usb.PID == 0x5678;\n    fuchsia.usb.CLASS == 0x03;\n}"));
    }

    #[test]
    fn test_generate_bind_file_usb_bind_protocol() {
        let bind = DmlBind {
            usb: Some(crate::parser::UsbBind {
                bind_protocol: Some("fuchsia.usb.BIND_PROTOCOL.INTERFACE".to_string()),
                class: Some(Value::String("0x01".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
        assert!(
            content.contains("fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n")
        );
        assert!(content.contains("fuchsia.usb.CLASS == 0x01;\n"));
    }

    #[test]
    fn test_generate_bind_file_node_name() {
        let bind = DmlBind {
            node_name: Some(Value::String("mic-mute".to_string())),
            ..Default::default()
        };
        let content = generate_bind_file("node_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.NAME == \"mic-mute\";\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_node_name() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    node_name: Some(Value::String("node-a".to_string())),
                    id: Some(Value::Number(1.into())),
                    ..Default::default()
                },
                DmlBind {
                    node_name: Some(Value::String("node-b".to_string())),
                    id: Some(Value::Number(2.into())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("node_driver", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("acpi_driver", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("acpi_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("accept fuchsia.acpi.HID {\n  \"PNP0C0A\",\n  \"PNP0C0B\",\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_acpi_triggers() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    acpi: Some(crate::parser::AcpiBind {
                        hid: Some(Value::String("PNP0C0A".to_string())),
                        ..Default::default()
                    }),
                    id: Some(Value::Number(10.into())),
                    ..Default::default()
                },
                DmlBind {
                    acpi: Some(crate::parser::AcpiBind {
                        bus_type: Some(Value::String("fuchsia.acpi.BUS_TYPE.I2C".to_string())),
                        ..Default::default()
                    }),
                    id: Some(Value::Number(20.into())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("acpi_driver", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.acpi.HID == \"PNP0C0A\" {\n    fuchsia.ID == 10;\n} else {\n    fuchsia.acpi.BUS_TYPE == fuchsia.acpi.BUS_TYPE.I2C;\n    fuchsia.ID == 20;\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_non_equality_rule_list() {
        let mut rules = std::collections::HashMap::new();
        rules.insert(
            "fuchsia.test.CUSTOM_PROP".to_string(),
            serde_json::json!({ "neq": ["0x191b", "0x1912", 7] }),
        );
        let bind = DmlBind {
            pci: Some(crate::parser::PciBind {
                vid: Some(Value::String("fuchsia.pci.VID.INTEL".to_string())),
                ..Default::default()
            }),
            rules: Some(rules),
            ..Default::default()
        };

        let content = generate_bind_file("display", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.pci.VID == fuchsia.pci.VID.INTEL;\nfuchsia.test.CUSTOM_PROP != 0x191b;\nfuchsia.test.CUSTOM_PROP != 0x1912;\nfuchsia.test.CUSTOM_PROP != 7;\n";
        assert!(content.ends_with(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_non_equality_rule_empty_list_errors() {
        let mut rules = std::collections::HashMap::new();
        rules.insert("fuchsia.test.CUSTOM_PROP".to_string(), serde_json::json!({ "neq": [] }));
        let bind = DmlBind { rules: Some(rules), ..Default::default() };

        let err = generate_bind_file("display", &bind, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("Empty 'neq' list for rule 'fuchsia.test.CUSTOM_PROP'"), "{err}");
    }

    #[test]
    fn test_generate_bind_file_nested_one_of() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "service": "fuchsia.hardware.usb.dci.UsbDciService",
                    "one_of": [
                        {
                            "node_name": "usb-dwc",
                            "compat": ["vendor,dwc2", "vendor,dwc3"],
                        },
                        {
                            "node_name": "usb-virt",
                            "id": "vendor.ID.VIRTUAL",
                            "compat": "vendor,virtual",
                        },
                    ],
                },
                { "protocol": "fuchsia.usb.BIND_PROTOCOL.HCI" },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("usb_peripheral", &bind, &[], "2026").unwrap();
        let expected = r#"using fuchsia;

if fuchsia.Service == "fuchsia.hardware.usb.dci.UsbDciService" {
    if fuchsia.NAME == "usb-dwc" {
        accept fuchsia.COMPATIBLE {
          "vendor,dwc2",
          "vendor,dwc3",
        }
    } else {
        fuchsia.COMPATIBLE == "vendor,virtual";
        fuchsia.NAME == "usb-virt";
        fuchsia.ID == vendor.ID.VIRTUAL;
    }
} else {
    fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.HCI;
}
"#;
        assert!(content.ends_with(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_nested_one_of_keeps_parent_statements() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "compat": "vendor,device",
                    "rules": { "fuchsia.BIND_AUTOBIND": { "neq": 1 } },
                    "one_of": [
                        { "id": 1 },
                        { "id": 2 },
                    ],
                },
                { "id": 3 },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("nested", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.COMPATIBLE == \"vendor,device\" {\n    fuchsia.BIND_AUTOBIND != 1;\n    accept fuchsia.ID {\n      1,\n      2,\n    }\n} else {\n    fuchsia.ID == 3;\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_one_of_alternative_without_condition_errors() {
        // A non-last alternative without a single-valued property cannot be a branch condition.
        for bind_json in [
            serde_json::json!({
                "one_of": [ { "id": ["a", "b"] }, { "nand": "c" } ],
            }),
            serde_json::json!({
                "one_of": [ { "id": 1 }, { "one_of": [ { "id": 2 }, { "id": 4 } ] }, { "id": 3 } ],
            }),
            serde_json::json!({
                "one_of": [
                    {
                        "service": "fuchsia.sample.Service",
                        "one_of": [ { "id": ["a", "b"] }, { "nand": "c" } ],
                    },
                    { "id": 3 },
                ],
            }),
        ] {
            let bind: DmlBind = serde_json::from_value(bind_json).unwrap();
            let err = generate_bind_file("nested", &bind, &[], "2026").unwrap_err().to_string();
            assert!(err.contains("has no single-valued property"), "Unexpected error: {err}");
        }
    }

    #[test]
    fn test_generate_bind_file_single_alternative_without_condition() {
        // A single alternative without a condition keeps the enclosing statements.
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "compat": "vendor,single",
            "one_of": [ { "id": ["x.ID.A", "x.ID.B"] } ],
        }))
        .unwrap();
        let content = generate_bind_file("single", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.COMPATIBLE == \"vendor,single\";\naccept fuchsia.ID {\n  x.ID.A,\n  x.ID.B,\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_empty_one_of_errors() {
        let bind = DmlBind { one_of: Some(vec![]), ..Default::default() };
        let err = generate_bind_file("empty", &bind, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("at least one alternative"), "Unexpected error: {err}");
    }

    #[test]
    fn test_generate_bind_file_sdio_block_and_composite() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "sdio": {
                "vid": "0x02d0",
                "pid": "0x4345",
                "function": 1,
            }
        }))
        .unwrap();
        let content = generate_bind_file("sdio_driver", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.sdio.VID == 0x02d0;\nfuchsia.sdio.PID == 0x4345;\nfuchsia.sdio.FUNCTION == 1;\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");

        let composite_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "primary": {
                "node": "sdio-function-1",
                "sdio": {
                    "vid": "0x02d0",
                    "pid": ["0x4345", "0x4359"],
                    "function": 1,
                }
            }
        }))
        .unwrap();
        let comp_content =
            generate_bind_file("sdio_composite", &composite_bind, &[], "2026").unwrap();
        let expected_comp = "primary parent \"sdio-function-1\" {\n  fuchsia.sdio.VID == 0x02d0;\n  accept fuchsia.sdio.PID {\n    0x4345,\n    0x4359,\n  }\n  fuchsia.sdio.FUNCTION == 1;\n}\n\n";
        assert!(
            comp_content.contains(expected_comp),
            "Expected:\n{expected_comp}\n\nGot:\n{comp_content}"
        );
    }

    #[test]
    fn test_generate_bind_file_one_of_sdio_triggers() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "sdio": { "vid": "0x02d0", "function": 1 },
                },
                {
                    "sdio": { "pid": "0x4345", "function": 2 },
                },
                {
                    "sdio": { "function": 3 },
                },
                {
                    "sdio": { "vid": ["0x01", "0x02"] },
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("sdio_one_of", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.sdio.VID == 0x02d0 {\n    fuchsia.sdio.FUNCTION == 1;\n} else if fuchsia.sdio.PID == 0x4345 {\n    fuchsia.sdio.FUNCTION == 2;\n} else if fuchsia.sdio.FUNCTION == 3 {\n    true;\n} else {\n    accept fuchsia.sdio.VID {\n      0x01,\n      0x02,\n    }\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_generate_bind_file_id_nand_and_one_of() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "id": "fuchsia.test.ID.PRIMARY",
            "nand": "fuchsia.nand.CLASS.PARTMAP",
        }))
        .unwrap();
        let content = generate_bind_file("shorthand_driver", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.ID == fuchsia.test.ID.PRIMARY;\nfuchsia.nand.CLASS == fuchsia.nand.CLASS.PARTMAP;\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");

        let one_of_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "vendor,sensor", "id": [1, 2] },
                { "id": "fuchsia.test.ID.PRIMARY" },
                { "nand": "fuchsia.nand.CLASS.BBS" },
                { "nand": ["fuchsia.nand.CLASS.FTL", "fuchsia.nand.CLASS.TEST"] },
            ]
        }))
        .unwrap();
        let one_of_content =
            generate_bind_file("shorthand_one_of", &one_of_bind, &[], "2026").unwrap();
        let expected_one_of = "if fuchsia.COMPATIBLE == \"vendor,sensor\" {\n    accept fuchsia.ID {\n      1,\n      2,\n    }\n} else if fuchsia.ID == fuchsia.test.ID.PRIMARY {\n    true;\n} else if fuchsia.nand.CLASS == fuchsia.nand.CLASS.BBS {\n    true;\n} else {\n    accept fuchsia.nand.CLASS {\n      fuchsia.nand.CLASS.FTL,\n      fuchsia.nand.CLASS.TEST,\n    }\n}\n";
        assert!(
            one_of_content.ends_with(expected_one_of),
            "Expected:\n{expected_one_of}\n\nGot:\n{one_of_content}"
        );
    }

    #[test]
    fn test_generate_bind_file_numeric_and_array_protocol() {
        let num_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": 1,
        }))
        .unwrap();
        let num_content = generate_bind_file("num_proto", &num_bind, &[], "2026").unwrap();
        assert!(num_content.ends_with("fuchsia.BIND_PROTOCOL == 1;\n"), "{num_content}");

        let arr_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": [1, "fuchsia.usb.BIND_PROTOCOL.INTERFACE"],
        }))
        .unwrap();
        let arr_content = generate_bind_file("arr_proto", &arr_bind, &[], "2026").unwrap();
        let expected =
            "accept fuchsia.BIND_PROTOCOL {\n  1,\n  fuchsia.usb.BIND_PROTOCOL.INTERFACE,\n}\n";
        assert!(arr_content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{arr_content}");
    }

    #[test]
    fn test_generate_bind_file_neq_on_first_class_fields() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": { "neq": "fuchsia.usb.BIND_PROTOCOL.INTERFACE" },
            "compat": { "neq": ["vendor.a,dev", "vendor.b,dev"] },
            "pci": {
                "vid": "fuchsia.pci.VID.INTEL",
                "did": { "neq": ["0x191b", "0x1912"] },
            },
            "node_name": { "neq": "excluded-node" },
            "id": { "neq": [0, 1] },
        }))
        .unwrap();
        let content = generate_bind_file("neq_fields", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "fuchsia.BIND_PROTOCOL != fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n",
            "fuchsia.COMPATIBLE != \"vendor.a,dev\";\n",
            "fuchsia.COMPATIBLE != \"vendor.b,dev\";\n",
            "fuchsia.pci.VID == fuchsia.pci.VID.INTEL;\n",
            "fuchsia.pci.DID != 0x191b;\n",
            "fuchsia.pci.DID != 0x1912;\n",
            "fuchsia.NAME != \"excluded-node\";\n",
            "fuchsia.ID != 0;\n",
            "fuchsia.ID != 1;\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");

        // Single neq on compat with dot stays quoted.
        let compat_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "compat": { "neq": "vendor.foo,bar" },
        }))
        .unwrap();
        let compat_content = generate_bind_file("neq_compat", &compat_bind, &[], "2026").unwrap();
        assert!(
            compat_content.ends_with("fuchsia.COMPATIBLE != \"vendor.foo,bar\";\n"),
            "{compat_content}"
        );
    }

    #[test]
    fn test_generate_bind_file_neq_inside_one_of_not_used_as_trigger() {
        // `{ neq: ... }` on a higher-priority field (protocol, node_name, compat, pci.vid)
        // must NOT be used as a `==` trigger; get_trigger must fall through to a scalar field.
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "node_name": { "neq": "skip" },
                    "protocol": { "neq": "fuchsia.usb.BIND_PROTOCOL.INTERFACE" },
                    "compat": { "neq": "vendor.skip,dev" },
                    "pci": { "vid": { "neq": "0x1234" } },
                    "id": 42,
                },
                {
                    "protocol": 1,
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("neq_one_of", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "if fuchsia.ID == 42 {\n",
            "    fuchsia.BIND_PROTOCOL != fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n",
            "    fuchsia.COMPATIBLE != \"vendor.skip,dev\";\n",
            "    fuchsia.pci.VID != 0x1234;\n",
            "    fuchsia.NAME != \"skip\";\n",
            "} else {\n",
            "    fuchsia.BIND_PROTOCOL == 1;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");

        // A non-last alternative with ONLY `{ neq: ... }` has no single-valued trigger and errors.
        let no_trigger: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "protocol": { "neq": 1 } },
                { "protocol": 2 },
            ]
        }))
        .unwrap();
        let err = generate_bind_file("neq_only_one_of", &no_trigger, &[], "2026")
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no single-valued property"), "Unexpected error: {err}");
    }

    #[test]
    fn test_generate_bind_file_invalid_rule_object_errors() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "protocol": { "neq": 1, "extra": 2 },
        }))
        .unwrap();
        let err = generate_bind_file("bad_obj", &bind, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("Unsupported rule object operator"), "Unexpected error: {err}");
    }

    #[test]
    fn test_deny_unknown_fields_on_bind_structs() {
        for bad_json in [
            serde_json::json!({ "bogus": 1 }),
            serde_json::json!({ "vid": 1 }),
            serde_json::json!({ "pid": 1 }),
            serde_json::json!({ "did": 1 }),
            serde_json::json!({ "instance_id": 1 }),
            serde_json::json!({ "pci": { "bogus": 1 } }),
            serde_json::json!({ "usb": { "bogus": 1 } }),
            serde_json::json!({ "acpi": { "bogus": 1 } }),
            serde_json::json!({ "sdio": { "bogus": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "bogus": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "vid": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "pid": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "did": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "instance_id": 1 } }),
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
            ("fuchsia.BIND_PLATFORM_DEV_VID", "vid: ..."),
            ("fuchsia.BIND_PLATFORM_DEV_PID", "pid: ..."),
            ("fuchsia.BIND_PLATFORM_DEV_DID", "did: ..."),
            ("fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID", "instance_id: ..."),
            ("fuchsia.COMPATIBLE", "compat: ..."),
            ("fuchsia.pci.VID", "pci: { vid: ... }"),
            ("fuchsia.pci.DID", "pci: { did: ... }"),
            ("fuchsia.pci.CLASS", "pci: { class: ... }"),
            ("fuchsia.pci.SUBCLASS", "pci: { subclass: ... }"),
            ("fuchsia.pci.INTERFACE", "pci: { interface: ... }"),
            ("fuchsia.pci.TOPO", "pci: { topo: ... }"),
            ("fuchsia.usb.VID", "usb: { vid: ... }"),
            ("fuchsia.usb.PID", "usb: { pid: ... }"),
            ("fuchsia.usb.CLASS", "usb: { class: ... }"),
            ("fuchsia.usb.SUBCLASS", "usb: { subclass: ... }"),
            ("fuchsia.usb.PROTOCOL", "usb: { protocol: ... }"),
            ("fuchsia.sdio.VID", "sdio: { vid: ... }"),
            ("fuchsia.sdio.PID", "sdio: { pid: ... }"),
            ("fuchsia.sdio.FUNCTION", "sdio: { function: ... }"),
            ("fuchsia.acpi.HID", "acpi: { hid: ... }"),
            ("fuchsia.acpi.FIRST_CID", "acpi: { first_cid: ... }"),
            ("fuchsia.acpi.BUS_TYPE", "acpi: { bus_type: ... }"),
            ("fuchsia.NAME", "node_name: ... (or match_name: true)"),
            ("fuchsia.ID", "id: ..."),
            ("fuchsia.nand.CLASS", "nand: ..."),
        ];

        for (key, expected_shorthand) in cases {
            let mut rules = HashMap::new();
            rules.insert(key.to_string(), Value::Number(1.into()));
            let bind = DmlBind { rules: Some(rules), ..Default::default() };
            let err =
                generate_bind_file("bad_shorthand", &bind, &[], "2026").unwrap_err().to_string();
            let expected = format!(
                "Bind rule key '{}' in 'rules' has a first-class shorthand; use '{}' instead.",
                key, expected_shorthand
            );
            assert_eq!(err, expected, "Mismatch for key {key}");
        }
    }

    #[test]
    fn test_rejects_shorthand_keys_in_primary_nested_one_of_and_additional_parents() {
        // 1. Inside BindPrimary.rules
        let primary_rules: DmlBind = serde_json::from_value(serde_json::json!({
            "primary": {
                "node": "pci",
                "rules": { "fuchsia.pci.VID": "0x8086" },
            }
        }))
        .unwrap();
        let err = generate_bind_file("test", &primary_rules, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("pci: { vid: ... }"), "{err}");

        // 2. Inside BindPrimary.one_of (nested)
        let primary_one_of: DmlBind = serde_json::from_value(serde_json::json!({
            "primary": {
                "node": "pdev",
                "one_of": [
                    {
                        "compat": "vendor,dev",
                        "one_of": [
                            { "rules": { "fuchsia.ID": 2 } },
                        ],
                    },
                ],
            }
        }))
        .unwrap();
        let err = generate_bind_file("test", &primary_one_of, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("id: ..."), "{err}");

        // 3. Inside top-level nested one_of
        let nested_one_of: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "compat": "vendor,dev",
                    "one_of": [
                        { "rules": { "fuchsia.nand.CLASS": "fuchsia.nand.CLASS.FTL" } },
                    ],
                },
            ]
        }))
        .unwrap();
        let err = generate_bind_file("test", &nested_one_of, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("nand: ..."), "{err}");

        // 4. Inside additional_parents
        let parent_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "rules": { "fuchsia.sdio.FUNCTION": 1 }
        }))
        .unwrap();
        let additional = vec![AdditionalParentInfo {
            parent_name: "sdio-function-1".to_string(),
            service_name: Some("fuchsia.hardware.sdio.Service".to_string()),
            banjo_name: None,
            transport: "Zircon".to_string(),
            optional: false,
            bind: Some(parent_bind),
        }];
        let err = generate_bind_file("test", &DmlBind::default(), &additional, "2026")
            .unwrap_err()
            .to_string();
        assert!(err.contains("sdio: { function: ... }"), "{err}");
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
        let content = generate_bind_file("test", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("usb-cdc-ecm", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("merge", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("shared_accept", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("usb-audio", &bind, &[], "2026").unwrap();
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
    fn test_one_of_no_fold_with_neq() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "a", "id": { "neq": 1 } },
                { "compat": "b", "id": { "neq": 1 } },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("neq", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\n",
            "if fuchsia.COMPATIBLE == \"a\" {\n",
            "    fuchsia.ID != 1;\n",
            "} else {\n",
            "    fuchsia.COMPATIBLE == \"b\";\n",
            "    fuchsia.ID != 1;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_no_fold_different_key_sets() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "compat": "a", "id": 1 },
                { "compat": "b" },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("diff_keys", &bind, &[], "2026").unwrap();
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
                { "service": "fuchsia.hardware.test.Service", "id": 1 },
                { "service": "fuchsia.hardware.test.Service", "id": 2 },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("shared_svc", &bind, &[], "2026").unwrap();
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
                { "compat": "vendor,dev", "id": 1 },
                { "compat": "vendor,dev", "id": 2 },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("shared_compat", &bind, &[], "2026").unwrap();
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
        let content = generate_bind_file("node_name", &bind, &[], "2026").unwrap();
        let expected = "accept fuchsia.NAME {\n  \"a\",\n  \"b\",\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_one_of_fold_keeps_parent_statements() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "service": "fuchsia.hardware.test.Service",
            "one_of": [
                { "id": 1 },
                { "id": 2 },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("parent_stmts", &bind, &[], "2026").unwrap();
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
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "primary": {
                "node": "pdev",
                "one_of": [ { "id": 0 }, { "id": 1 } ],
            }
        }))
        .unwrap();
        let parent_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [ { "id": 0 }, { "id": 1 } ]
        }))
        .unwrap();
        let additional = vec![AdditionalParentInfo {
            parent_name: "extra".to_string(),
            service_name: Some("fuchsia.hardware.gpio.Service".to_string()),
            banjo_name: None,
            transport: "Driver".to_string(),
            optional: false,
            bind: Some(parent_bind),
        }];
        let content = generate_bind_file("comp", &bind, &additional, "2026").unwrap();
        let expected_primary =
            "primary parent \"pdev\" {\n  accept fuchsia.ID {\n    0,\n    1,\n  }\n}\n";
        let expected_extra = "parent \"extra\" {\n  fuchsia.Service == \"fuchsia.hardware.gpio.Service\";\n  accept fuchsia.ID {\n    0,\n    1,\n  }\n}\n";
        assert!(content.contains(expected_primary), "Got:\n{content}");
        assert!(content.contains(expected_extra), "Got:\n{content}");
        assert!(!content.contains("if "), "Got:\n{content}");
    }

    #[test]
    fn test_one_of_fold_nested_inside_branch() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                {
                    "compat": "vendor,x",
                    "one_of": [ { "id": 1 }, { "id": 2 } ],
                },
                { "id": 3 },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("nested_fold", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "if fuchsia.COMPATIBLE == \"vendor,x\" {\n",
            "    accept fuchsia.ID {\n",
            "      1,\n",
            "      2,\n",
            "    }\n",
            "} else {\n",
            "    fuchsia.ID == 3;\n",
            "}\n",
        );
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }
}
