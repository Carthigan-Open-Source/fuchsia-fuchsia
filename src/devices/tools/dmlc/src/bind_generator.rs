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
        "fuchsia.BIND_PCI_VID" => Some("pci: { vid: ... }"),
        "fuchsia.BIND_PCI_DID" => Some("pci: { did: ... }"),
        "fuchsia.BIND_PCI_CLASS" => Some("pci: { class: ... }"),
        "fuchsia.BIND_PCI_SUBCLASS" => Some("pci: { subclass: ... }"),
        "fuchsia.BIND_PCI_INTERFACE" => Some("pci: { interface: ... }"),
        "fuchsia.BIND_PCI_REVISION" => Some("pci: { revision: ... }"),
        "fuchsia.BIND_PCI_TOPO" => Some("pci: { topo: ... }"),
        "fuchsia.BIND_USB_VID" => Some("usb: { vid: ... }"),
        "fuchsia.BIND_USB_PID" => Some("usb: { pid: ... }"),
        "fuchsia.BIND_USB_CLASS" => Some("usb: { class: ... }"),
        "fuchsia.BIND_USB_SUBCLASS" => Some("usb: { subclass: ... }"),
        "fuchsia.BIND_USB_PROTOCOL" => Some("usb: { protocol: ... }"),
        "fuchsia.BIND_USB_INTERFACE_NUMBER" => Some("usb: { interface_number: ... }"),
        "fuchsia.BIND_SDIO_VID" => Some("sdio: { vid: ... }"),
        "fuchsia.BIND_SDIO_PID" => Some("sdio: { pid: ... }"),
        "fuchsia.BIND_SDIO_FUNCTION" => Some("sdio: { function: ... }"),
        "fuchsia.acpi.HID" => Some("acpi: { hid: ... }"),
        "fuchsia.acpi.FIRST_CID" => Some("acpi: { first_cid: ... }"),
        "fuchsia.BIND_ACPI_BUS_TYPE" => Some("acpi: { bus_type: ... }"),
        "fuchsia.NAME" => Some("node_name: ... (or match_name: true)"),
        "fuchsia.ID" => Some("id: ..."),
        "fuchsia.BIND_NAND_CLASS" => Some("nand: ..."),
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

fn emit_property_rule_with<F>(
    content: &mut String,
    key: &str,
    val: &Value,
    format_val: F,
) -> Result<(), anyhow::Error>
where
    F: Fn(&Value) -> Result<String, anyhow::Error>,
{
    match val {
        Value::Array(arr) => {
            content.push_str(&format!("accept {} {{\n", key));
            for v in arr {
                content.push_str(&format!("  {},\n", format_val(v)?));
            }
            content.push_str("}\n");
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
                    for neq_val in neq_vals {
                        content.push_str(&format!("{} != {};\n", key, format_val(neq_val)?));
                    }
                }
                Some(neq_val) => {
                    content.push_str(&format!("{} != {};\n", key, format_val(neq_val)?));
                }
                None => unreachable!(),
            }
        }
        _ => {
            content.push_str(&format!("{} == {};\n", key, format_val(val)?));
        }
    }
    Ok(())
}

fn emit_property_rule(content: &mut String, key: &str, val: &Value) -> Result<(), anyhow::Error> {
    emit_property_rule_with(content, key, val, format_bind_val)
}

fn emit_string_property_rule(
    content: &mut String,
    key: &str,
    val: &Value,
) -> Result<(), anyhow::Error> {
    emit_property_rule_with(content, key, val, format_quoted_string_val)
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

fn generate_simple_bind_statements_excluding(
    bind: &DmlBind,
    trigger: Option<&TriggerKind>,
) -> Result<String, anyhow::Error> {
    let mut content = String::new();
    if !matches!(trigger, Some(TriggerKind::Protocol(_))) {
        if let Some(proto) = get_effective_protocol(bind) {
            emit_property_rule(&mut content, "fuchsia.BIND_PROTOCOL", &proto)?;
        } else if let Some(banjo) = &bind.banjo {
            content.push_str(&format!("fuchsia.BIND_PROTOCOL == {};\n", banjo));
        }
    }
    if !matches!(trigger, Some(TriggerKind::Service(_))) {
        if let Some(svc) = &bind.service {
            content.push_str(&format!("fuchsia.Service == \"{}\";\n", svc));
        }
    }
    if !matches!(trigger, Some(TriggerKind::Vid(_))) {
        if let Some(vid) = &bind.vid {
            emit_property_rule(&mut content, "fuchsia.BIND_PLATFORM_DEV_VID", vid)?;
        }
    }
    if !matches!(trigger, Some(TriggerKind::Pid(_))) {
        if let Some(pid) = &bind.pid {
            emit_property_rule(&mut content, "fuchsia.BIND_PLATFORM_DEV_PID", pid)?;
        }
    }
    if !matches!(trigger, Some(TriggerKind::Did(_))) {
        if let Some(did) = &bind.did {
            emit_property_rule(&mut content, "fuchsia.BIND_PLATFORM_DEV_DID", did)?;
        }
    }
    if !matches!(trigger, Some(TriggerKind::InstanceId(_))) {
        if let Some(instance_id) = &bind.instance_id {
            emit_property_rule(&mut content, "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID", instance_id)?;
        }
    }
    if !matches!(trigger, Some(TriggerKind::Compat(_))) {
        if let Some(compat) = &bind.compat {
            emit_string_property_rule(&mut content, "fuchsia.COMPATIBLE", compat)?;
        }
    }
    if let Some(pci) = &bind.pci {
        if !matches!(trigger, Some(TriggerKind::PciVid(_))) {
            if let Some(vid) = &pci.vid {
                emit_property_rule(&mut content, "fuchsia.BIND_PCI_VID", vid)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::PciDid(_))) {
            if let Some(did) = &pci.did {
                emit_property_rule(&mut content, "fuchsia.BIND_PCI_DID", did)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::PciClass(_))) {
            if let Some(class) = &pci.class {
                emit_property_rule(&mut content, "fuchsia.BIND_PCI_CLASS", class)?;
            }
        }
        if let Some(subclass) = &pci.subclass {
            emit_property_rule(&mut content, "fuchsia.BIND_PCI_SUBCLASS", subclass)?;
        }
        if let Some(interface) = &pci.interface {
            emit_property_rule(&mut content, "fuchsia.BIND_PCI_INTERFACE", interface)?;
        }
        if let Some(topo) = &pci.topo {
            emit_property_rule(&mut content, "fuchsia.BIND_PCI_TOPO", topo)?;
        }
    }
    if let Some(usb) = &bind.usb {
        if !matches!(trigger, Some(TriggerKind::UsbVid(_))) {
            if let Some(vid) = &usb.vid {
                emit_property_rule(&mut content, "fuchsia.BIND_USB_VID", vid)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::UsbPid(_))) {
            if let Some(pid) = &usb.pid {
                emit_property_rule(&mut content, "fuchsia.BIND_USB_PID", pid)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::UsbClass(_))) {
            if let Some(class) = &usb.class {
                emit_property_rule(&mut content, "fuchsia.BIND_USB_CLASS", class)?;
            }
        }
        if let Some(subclass) = &usb.subclass {
            emit_property_rule(&mut content, "fuchsia.BIND_USB_SUBCLASS", subclass)?;
        }
        if let Some(protocol) = &usb.protocol {
            emit_property_rule(&mut content, "fuchsia.BIND_USB_PROTOCOL", protocol)?;
        }
    }
    if let Some(node_name) = &bind.node_name {
        if !matches!(trigger, Some(TriggerKind::NodeName(_))) {
            emit_property_rule(&mut content, "fuchsia.NAME", node_name)?;
        }
    }
    if let Some(acpi) = &bind.acpi {
        if let Some(hid) = &acpi.hid {
            if !matches!(trigger, Some(TriggerKind::AcpiHid(_))) {
                emit_property_rule(&mut content, "fuchsia.acpi.HID", hid)?;
            }
        }
        if let Some(first_cid) = &acpi.first_cid {
            emit_property_rule(&mut content, "fuchsia.acpi.FIRST_CID", first_cid)?;
        }
        if let Some(bus) = &acpi.bus_type {
            if !matches!(trigger, Some(TriggerKind::AcpiBusType(_))) {
                emit_property_rule(&mut content, "fuchsia.BIND_ACPI_BUS_TYPE", bus)?;
            }
        }
    }
    if let Some(sdio) = &bind.sdio {
        if !matches!(trigger, Some(TriggerKind::SdioVid(_))) {
            if let Some(vid) = &sdio.vid {
                emit_property_rule(&mut content, "fuchsia.BIND_SDIO_VID", vid)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::SdioPid(_))) {
            if let Some(pid) = &sdio.pid {
                emit_property_rule(&mut content, "fuchsia.BIND_SDIO_PID", pid)?;
            }
        }
        if !matches!(trigger, Some(TriggerKind::SdioFunction(_))) {
            if let Some(function) = &sdio.function {
                emit_property_rule(&mut content, "fuchsia.BIND_SDIO_FUNCTION", function)?;
            }
        }
    }
    if !matches!(trigger, Some(TriggerKind::Id(_))) {
        if let Some(id) = &bind.id {
            emit_property_rule(&mut content, "fuchsia.ID", id)?;
        }
    }
    if !matches!(trigger, Some(TriggerKind::Nand(_))) {
        if let Some(nand) = &bind.nand {
            emit_property_rule(&mut content, "fuchsia.BIND_NAND_CLASS", nand)?;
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
            emit_property_rule(&mut content, key, val)?;
        }
    }
    Ok(content)
}

enum TriggerKind {
    Protocol(String),
    Service(String),
    Compat(String),
    Vid(String),
    Pid(String),
    Did(String),
    InstanceId(String),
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
    fn condition_str(&self) -> &str {
        match self {
            TriggerKind::Protocol(s)
            | TriggerKind::Service(s)
            | TriggerKind::Compat(s)
            | TriggerKind::Vid(s)
            | TriggerKind::Pid(s)
            | TriggerKind::Did(s)
            | TriggerKind::InstanceId(s)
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
                "fuchsia.BIND_ACPI_BUS_TYPE == {}",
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
    if let Some(vid) = &alt.vid
        && is_single_bind_value(vid)
    {
        return Ok(Some(TriggerKind::Vid(format!(
            "fuchsia.BIND_PLATFORM_DEV_VID == {}",
            format_bind_val(vid)?
        ))));
    }
    if let Some(pid) = &alt.pid
        && is_single_bind_value(pid)
    {
        return Ok(Some(TriggerKind::Pid(format!(
            "fuchsia.BIND_PLATFORM_DEV_PID == {}",
            format_bind_val(pid)?
        ))));
    }
    if let Some(did) = &alt.did
        && is_single_bind_value(did)
    {
        return Ok(Some(TriggerKind::Did(format!(
            "fuchsia.BIND_PLATFORM_DEV_DID == {}",
            format_bind_val(did)?
        ))));
    }
    if let Some(instance_id) = &alt.instance_id
        && is_single_bind_value(instance_id)
    {
        return Ok(Some(TriggerKind::InstanceId(format!(
            "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID == {}",
            format_bind_val(instance_id)?
        ))));
    }
    if let Some(pci) = &alt.pci {
        if let Some(vid) = &pci.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::PciVid(format!(
                "fuchsia.BIND_PCI_VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(did) = &pci.did
            && is_single_bind_value(did)
        {
            return Ok(Some(TriggerKind::PciDid(format!(
                "fuchsia.BIND_PCI_DID == {}",
                format_bind_val(did)?
            ))));
        }
        if let Some(class) = &pci.class
            && is_single_bind_value(class)
        {
            return Ok(Some(TriggerKind::PciClass(format!(
                "fuchsia.BIND_PCI_CLASS == {}",
                format_bind_val(class)?
            ))));
        }
    }
    if let Some(usb) = &alt.usb {
        if let Some(vid) = &usb.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::UsbVid(format!(
                "fuchsia.BIND_USB_VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(pid) = &usb.pid
            && is_single_bind_value(pid)
        {
            return Ok(Some(TriggerKind::UsbPid(format!(
                "fuchsia.BIND_USB_PID == {}",
                format_bind_val(pid)?
            ))));
        }
        if let Some(class) = &usb.class
            && is_single_bind_value(class)
        {
            return Ok(Some(TriggerKind::UsbClass(format!(
                "fuchsia.BIND_USB_CLASS == {}",
                format_bind_val(class)?
            ))));
        }
    }
    if let Some(sdio) = &alt.sdio {
        if let Some(vid) = &sdio.vid
            && is_single_bind_value(vid)
        {
            return Ok(Some(TriggerKind::SdioVid(format!(
                "fuchsia.BIND_SDIO_VID == {}",
                format_bind_val(vid)?
            ))));
        }
        if let Some(pid) = &sdio.pid
            && is_single_bind_value(pid)
        {
            return Ok(Some(TriggerKind::SdioPid(format!(
                "fuchsia.BIND_SDIO_PID == {}",
                format_bind_val(pid)?
            ))));
        }
        if let Some(function) = &sdio.function
            && is_single_bind_value(function)
        {
            return Ok(Some(TriggerKind::SdioFunction(format!(
                "fuchsia.BIND_SDIO_FUNCTION == {}",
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
            "fuchsia.BIND_NAND_CLASS == {}",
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

/// Generates the statements for `bind` (except `trigger`), followed by an `if`/`else` chain for
/// its `one_of` alternatives. An alternative may itself contain `one_of`, which emits a nested
/// chain inside that alternative's branch.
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
                vid: primary.vid.clone(),
                pid: primary.pid.clone(),
                did: primary.did.clone(),
                instance_id: primary.instance_id.clone(),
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
                    "  fuchsia.BIND_PROTOCOL == fuchsia.platform.BIND_PROTOCOL.DEVICE;\n",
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
                    if let Some(rule) =
                        crate::workarounds::try_generate_init_step_bind_rule(&service_name)
                    {
                        content.push_str(&rule);
                    } else {
                        content.push_str(&format!("  fuchsia.Service == \"{}\";\n", service_name));
                    }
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

        let expected_gpio_init = "parent \"gpio-init\" {\n  fuchsia.BIND_INIT_STEP == fuchsia.gpio.BIND_INIT_STEP.GPIO;\n  fuchsia.Service == \"fuchsia.hardware.gpio.Service\";\n}";
        let expected_pwm_init = "optional parent \"pwm-init\" {\n  fuchsia.BIND_INIT_STEP == fuchsia.pwm.BIND_INIT_STEP.PWM;\n}";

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
                DmlBind { vid: Some(Value::Number(125.into())), ..Default::default() },
                DmlBind {
                    compat: Some(Value::String("fuchsia,my-compat".to_string())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let content = generate_bind_file("my_driver", &bind, &[], "2025").unwrap();

        assert!(content.contains("// Copyright 2025 The Fuchsia Authors. All rights reserved."));
        let expected = "if fuchsia.BIND_PLATFORM_DEV_VID == 125 {\n    true;\n} else {\n    fuchsia.COMPATIBLE == \"fuchsia,my-compat\";\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_simple_one_of_array_compat() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind { vid: Some(Value::Number(125.into())), ..Default::default() },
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
        let expected = "if fuchsia.BIND_PLATFORM_DEV_VID == 125 {\n    true;\n} else {\n    accept fuchsia.COMPATIBLE {\n      \"fuchsia,my-compat\",\n    }\n}";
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
        rules.insert("fuchsia.BIND_COMPOSITE".to_string(), Value::Object(neq_map));

        let bind = DmlBind { rules: Some(rules), ..Default::default() };

        let content = generate_bind_file("serial", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_COMPOSITE != 1;\n"));
    }

    #[test]
    fn test_generate_bind_file_empty_bind() {
        let bind = DmlBind::default();
        let content = generate_bind_file("driver_serve_fidl", &bind, &[], "2026").unwrap();
        assert!(content.contains("// Copyright 2026 The Fuchsia Authors. All rights reserved."));
        assert!(content.contains("true;\n"), "Expected true; in content:\n{}", content);
    }

    #[test]
    fn test_generate_bind_file_banjo_capability() {
        let bind = DmlBind {
            primary: Some(crate::parser::BindPrimary {
                node: "pdev".to_string(),
                banjo: Some("fuchsia.platform.BIND_PROTOCOL.DEVICE".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let additional = vec![AdditionalParentInfo {
            parent_name: "gpio".to_string(),
            service_name: None,
            banjo_name: Some("fuchsia.gpio.BIND_PROTOCOL.DEVICE".to_string()),
            transport: "Banjo".to_string(),
            optional: false,
            bind: None,
        }];

        let content = generate_bind_file("my_driver", &bind, &additional, "2026").unwrap();
        assert!(content.contains("primary parent \"pdev\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.platform.BIND_PROTOCOL.DEVICE;\n}"));
        assert!(content.contains(
            "parent \"gpio\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.gpio.BIND_PROTOCOL.DEVICE;\n}"
        ));
    }

    #[test]
    fn test_generate_bind_file_pci_block() {
        let bind = DmlBind {
            pci: Some(crate::parser::PciBind {
                vid: Some(Value::String("fuchsia.pci.BIND_PCI_VID.INTEL".to_string())),
                did: Some(Value::String("0x1234".to_string())),
                class: Some(Value::String("0x01".to_string())),
                subclass: Some(Value::String("0x02".to_string())),
                interface: Some(Value::String("0x03".to_string())),
                topo: Some(Value::String("0x05".to_string())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_PCI_VID == fuchsia.pci.BIND_PCI_VID.INTEL;\n"));
        assert!(content.contains("fuchsia.BIND_PCI_DID == 0x1234;\n"));
        assert!(content.contains("fuchsia.BIND_PCI_CLASS == 0x01;\n"));
        assert!(content.contains("fuchsia.BIND_PCI_SUBCLASS == 0x02;\n"));
        assert!(content.contains("fuchsia.BIND_PCI_INTERFACE == 0x03;\n"));
        assert!(content.contains("fuchsia.BIND_PCI_TOPO == 0x05;\n"));
    }

    #[test]
    fn test_generate_bind_file_pci_accept_array() {
        let bind = DmlBind {
            pci: Some(crate::parser::PciBind {
                vid: Some(Value::String("fuchsia.pci.BIND_PCI_VID.INTEL".to_string())),
                did: Some(Value::Array(vec![
                    Value::String("0x1234".to_string()),
                    Value::String("0x5678".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("pci_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_PCI_VID == fuchsia.pci.BIND_PCI_VID.INTEL;\n"));
        assert!(content.contains("accept fuchsia.BIND_PCI_DID {\n  0x1234,\n  0x5678,\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_usb_block() {
        let bind = DmlBind {
            usb: Some(crate::parser::UsbBind {
                vid: Some(Value::String("fuchsia.usb.BIND_USB_VID.GOOGLE".to_string())),
                pid: Some(Value::String("0x1234".to_string())),
                class: Some(Value::String("0x01".to_string())),
                subclass: Some(Value::String("0x02".to_string())),
                protocol: Some(Value::Number(0.into())),
                bind_protocol: None,
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_USB_VID == fuchsia.usb.BIND_USB_VID.GOOGLE;\n"));
        assert!(content.contains("fuchsia.BIND_USB_PID == 0x1234;\n"));
        assert!(content.contains("fuchsia.BIND_USB_CLASS == 0x01;\n"));
        assert!(content.contains("fuchsia.BIND_USB_SUBCLASS == 0x02;\n"));
        assert!(content.contains("fuchsia.BIND_USB_PROTOCOL == 0;\n"));
    }

    #[test]
    fn test_generate_bind_file_usb_accept_array() {
        let bind = DmlBind {
            usb: Some(crate::parser::UsbBind {
                vid: Some(Value::String("fuchsia.usb.BIND_USB_VID.GOOGLE".to_string())),
                pid: Some(Value::Array(vec![
                    Value::String("0x1234".to_string()),
                    Value::String("0x5678".to_string()),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let content = generate_bind_file("usb_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.BIND_USB_VID == fuchsia.usb.BIND_USB_VID.GOOGLE;\n"));
        assert!(content.contains("accept fuchsia.BIND_USB_PID {\n  0x1234,\n  0x5678,\n}\n"));
    }

    #[test]
    fn test_generate_bind_file_one_of_pci_triggers() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    pci: Some(crate::parser::PciBind {
                        vid: Some(Value::String("fuchsia.pci.BIND_PCI_VID.INTEL".to_string())),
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
        assert!(content.contains("if fuchsia.BIND_PCI_VID == fuchsia.pci.BIND_PCI_VID.INTEL {\n    fuchsia.BIND_PCI_DID == 0x1234;\n} else {\n    fuchsia.BIND_PCI_CLASS == 0x02;\n    fuchsia.BIND_PCI_SUBCLASS == 0x00;\n}"));
    }

    #[test]
    fn test_generate_bind_file_one_of_usb_triggers() {
        let bind = DmlBind {
            one_of: Some(vec![
                DmlBind {
                    usb: Some(crate::parser::UsbBind {
                        vid: Some(Value::String("fuchsia.usb.BIND_USB_VID.GOOGLE".to_string())),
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
        assert!(content.contains("if fuchsia.BIND_USB_VID == fuchsia.usb.BIND_USB_VID.GOOGLE {\n    fuchsia.BIND_USB_PID == 0x1234;\n} else {\n    fuchsia.BIND_USB_PID == 0x5678;\n    fuchsia.BIND_USB_CLASS == 0x03;\n}"));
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
        assert!(content.contains("fuchsia.BIND_USB_CLASS == 0x01;\n"));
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
                    vid: Some(Value::Number(1.into())),
                    ..Default::default()
                },
                DmlBind {
                    node_name: Some(Value::String("node-b".to_string())),
                    vid: Some(Value::Number(2.into())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("node_driver", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.NAME == \"node-a\" {\n    fuchsia.BIND_PLATFORM_DEV_VID == 1;\n} else {\n    fuchsia.BIND_PLATFORM_DEV_VID == 2;\n    fuchsia.NAME == \"node-b\";\n}";
        assert!(content.contains(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_acpi_block() {
        let bind = DmlBind {
            acpi: Some(crate::parser::AcpiBind {
                hid: Some(Value::String("PNP0C0A".to_string())),
                first_cid: Some(Value::String("PNP0C0B".to_string())),
                bus_type: Some(Value::String("fuchsia.acpi.BIND_ACPI_BUS_TYPE.PCI".to_string())),
            }),
            ..Default::default()
        };
        let content = generate_bind_file("acpi_driver", &bind, &[], "2026").unwrap();
        assert!(content.contains("fuchsia.acpi.HID == \"PNP0C0A\";\n"));
        assert!(content.contains("fuchsia.acpi.FIRST_CID == \"PNP0C0B\";\n"));
        assert!(
            content
                .contains("fuchsia.BIND_ACPI_BUS_TYPE == fuchsia.acpi.BIND_ACPI_BUS_TYPE.PCI;\n")
        );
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
                    vid: Some(Value::Number(10.into())),
                    ..Default::default()
                },
                DmlBind {
                    acpi: Some(crate::parser::AcpiBind {
                        bus_type: Some(Value::String(
                            "fuchsia.acpi.BIND_ACPI_BUS_TYPE.I2C".to_string(),
                        )),
                        ..Default::default()
                    }),
                    vid: Some(Value::Number(20.into())),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let content = generate_bind_file("acpi_driver", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.acpi.HID == \"PNP0C0A\" {\n    fuchsia.BIND_PLATFORM_DEV_VID == 10;\n} else {\n    fuchsia.BIND_PLATFORM_DEV_VID == 20;\n    fuchsia.BIND_ACPI_BUS_TYPE == fuchsia.acpi.BIND_ACPI_BUS_TYPE.I2C;\n}";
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
                vid: Some(Value::String("fuchsia.pci.BIND_PCI_VID.INTEL".to_string())),
                ..Default::default()
            }),
            rules: Some(rules),
            ..Default::default()
        };

        let content = generate_bind_file("display", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.BIND_PCI_VID == fuchsia.pci.BIND_PCI_VID.INTEL;\nfuchsia.test.CUSTOM_PROP != 0x191b;\nfuchsia.test.CUSTOM_PROP != 0x1912;\nfuchsia.test.CUSTOM_PROP != 7;\n";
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
                            "vid": "vendor.VID.DESIGNWARE",
                            "did": ["vendor.DID.DWC2", "vendor.DID.DWC3"],
                        },
                        {
                            "vid": "vendor.VID.TEST",
                            "pid": "vendor.PID.USB",
                            "did": "vendor.DID.VIRTUAL",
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
    if fuchsia.BIND_PLATFORM_DEV_VID == vendor.VID.DESIGNWARE {
        accept fuchsia.BIND_PLATFORM_DEV_DID {
          vendor.DID.DWC2,
          vendor.DID.DWC3,
        }
    } else {
        fuchsia.BIND_PLATFORM_DEV_VID == vendor.VID.TEST;
        fuchsia.BIND_PLATFORM_DEV_PID == vendor.PID.USB;
        fuchsia.BIND_PLATFORM_DEV_DID == vendor.DID.VIRTUAL;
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
                    "rules": { "fuchsia.BIND_COMPOSITE": { "neq": 1 } },
                    "one_of": [
                        { "vid": 1 },
                        { "vid": 2 },
                    ],
                },
                { "vid": 3 },
            ],
        }))
        .unwrap();

        let content = generate_bind_file("nested", &bind, &[], "2026").unwrap();
        let expected = "if fuchsia.COMPATIBLE == \"vendor,device\" {\n    fuchsia.BIND_COMPOSITE != 1;\n    if fuchsia.BIND_PLATFORM_DEV_VID == 1 {\n        true;\n    } else {\n        fuchsia.BIND_PLATFORM_DEV_VID == 2;\n    }\n} else {\n    fuchsia.BIND_PLATFORM_DEV_VID == 3;\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{}\n\nGot:\n{}", expected, content);
    }

    #[test]
    fn test_generate_bind_file_one_of_alternative_without_condition_errors() {
        // A non-last alternative without a single-valued property cannot be a branch condition.
        for bind_json in [
            serde_json::json!({
                "one_of": [ { "did": ["a", "b"] }, { "did": "c" } ],
            }),
            serde_json::json!({
                "one_of": [ { "vid": 1 }, { "one_of": [ { "vid": 2 }, { "vid": 4 } ] }, { "vid": 3 } ],
            }),
            serde_json::json!({
                "one_of": [
                    {
                        "service": "fuchsia.sample.Service",
                        "one_of": [ { "did": ["a", "b"] }, { "did": "c" } ],
                    },
                    { "vid": 3 },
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
            "vid": 1,
            "one_of": [ { "did": ["x.DID.A", "x.DID.B"] } ],
        }))
        .unwrap();
        let content = generate_bind_file("single", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.BIND_PLATFORM_DEV_VID == 1;\naccept fuchsia.BIND_PLATFORM_DEV_DID {\n  x.DID.A,\n  x.DID.B,\n}\n";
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
                "vid": "fuchsia.broadcom.platform.sdio.BIND_SDIO_VID.BROADCOM",
                "pid": "fuchsia.broadcom.platform.sdio.BIND_SDIO_PID.BCM43458",
                "function": 1,
            }
        }))
        .unwrap();
        let content = generate_bind_file("sdio_driver", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.BIND_SDIO_VID == fuchsia.broadcom.platform.sdio.BIND_SDIO_VID.BROADCOM;\nfuchsia.BIND_SDIO_PID == fuchsia.broadcom.platform.sdio.BIND_SDIO_PID.BCM43458;\nfuchsia.BIND_SDIO_FUNCTION == 1;\n";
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
        let expected_comp = "primary parent \"sdio-function-1\" {\n  fuchsia.BIND_SDIO_VID == 0x02d0;\n  accept fuchsia.BIND_SDIO_PID {\n    0x4345,\n    0x4359,\n  }\n  fuchsia.BIND_SDIO_FUNCTION == 1;\n}\n\n";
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
        let expected = "if fuchsia.BIND_SDIO_VID == 0x02d0 {\n    fuchsia.BIND_SDIO_FUNCTION == 1;\n} else if fuchsia.BIND_SDIO_PID == 0x4345 {\n    fuchsia.BIND_SDIO_FUNCTION == 2;\n} else if fuchsia.BIND_SDIO_FUNCTION == 3 {\n    true;\n} else {\n    accept fuchsia.BIND_SDIO_VID {\n      0x01,\n      0x02,\n    }\n}\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");
    }

    #[test]
    fn test_generate_bind_file_id_nand_instance_id_and_one_of() {
        let bind: DmlBind = serde_json::from_value(serde_json::json!({
            "instance_id": 0,
            "id": "fuchsia.test.ID.PRIMARY",
            "nand": "fuchsia.nand.BIND_NAND_CLASS.PARTMAP",
        }))
        .unwrap();
        let content = generate_bind_file("shorthand_driver", &bind, &[], "2026").unwrap();
        let expected = "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID == 0;\nfuchsia.ID == fuchsia.test.ID.PRIMARY;\nfuchsia.BIND_NAND_CLASS == fuchsia.nand.BIND_NAND_CLASS.PARTMAP;\n";
        assert!(content.ends_with(expected), "Expected:\n{expected}\n\nGot:\n{content}");

        let one_of_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "one_of": [
                { "instance_id": 0, "vid": [1, 2] },
                { "id": "fuchsia.test.ID.PRIMARY" },
                { "nand": "fuchsia.nand.BIND_NAND_CLASS.BBS" },
                { "nand": ["fuchsia.nand.BIND_NAND_CLASS.FTL", "fuchsia.nand.BIND_NAND_CLASS.TEST"] },
            ]
        }))
        .unwrap();
        let one_of_content =
            generate_bind_file("shorthand_one_of", &one_of_bind, &[], "2026").unwrap();
        let expected_one_of = "if fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID == 0 {\n    accept fuchsia.BIND_PLATFORM_DEV_VID {\n      1,\n      2,\n    }\n} else if fuchsia.ID == fuchsia.test.ID.PRIMARY {\n    true;\n} else if fuchsia.BIND_NAND_CLASS == fuchsia.nand.BIND_NAND_CLASS.BBS {\n    true;\n} else {\n    accept fuchsia.BIND_NAND_CLASS {\n      fuchsia.nand.BIND_NAND_CLASS.FTL,\n      fuchsia.nand.BIND_NAND_CLASS.TEST,\n    }\n}\n";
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
            "instance_id": { "neq": [0, 1] },
            "compat": { "neq": ["vendor.a,dev", "vendor.b,dev"] },
            "pci": {
                "vid": "fuchsia.pci.BIND_PCI_VID.INTEL",
                "did": { "neq": ["0x191b", "0x1912"] },
            },
            "node_name": { "neq": "excluded-node" },
        }))
        .unwrap();
        let content = generate_bind_file("neq_fields", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "fuchsia.BIND_PROTOCOL != fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n",
            "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID != 0;\n",
            "fuchsia.BIND_PLATFORM_DEV_INSTANCE_ID != 1;\n",
            "fuchsia.COMPATIBLE != \"vendor.a,dev\";\n",
            "fuchsia.COMPATIBLE != \"vendor.b,dev\";\n",
            "fuchsia.BIND_PCI_VID == fuchsia.pci.BIND_PCI_VID.INTEL;\n",
            "fuchsia.BIND_PCI_DID != 0x191b;\n",
            "fuchsia.BIND_PCI_DID != 0x1912;\n",
            "fuchsia.NAME != \"excluded-node\";\n",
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
                    "vid": 42,
                },
                {
                    "protocol": 1,
                },
            ]
        }))
        .unwrap();
        let content = generate_bind_file("neq_one_of", &bind, &[], "2026").unwrap();
        let expected = concat!(
            "if fuchsia.BIND_PLATFORM_DEV_VID == 42 {\n",
            "    fuchsia.BIND_PROTOCOL != fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n",
            "    fuchsia.COMPATIBLE != \"vendor.skip,dev\";\n",
            "    fuchsia.BIND_PCI_VID != 0x1234;\n",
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
            serde_json::json!({ "pci": { "bogus": 1 } }),
            serde_json::json!({ "usb": { "bogus": 1 } }),
            serde_json::json!({ "acpi": { "bogus": 1 } }),
            serde_json::json!({ "sdio": { "bogus": 1 } }),
            serde_json::json!({ "primary": { "node": "pdev", "bogus": 1 } }),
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
            ("fuchsia.BIND_PCI_VID", "pci: { vid: ... }"),
            ("fuchsia.BIND_PCI_DID", "pci: { did: ... }"),
            ("fuchsia.BIND_PCI_CLASS", "pci: { class: ... }"),
            ("fuchsia.BIND_PCI_SUBCLASS", "pci: { subclass: ... }"),
            ("fuchsia.BIND_PCI_INTERFACE", "pci: { interface: ... }"),
            ("fuchsia.BIND_PCI_REVISION", "pci: { revision: ... }"),
            ("fuchsia.BIND_PCI_TOPO", "pci: { topo: ... }"),
            ("fuchsia.BIND_USB_VID", "usb: { vid: ... }"),
            ("fuchsia.BIND_USB_PID", "usb: { pid: ... }"),
            ("fuchsia.BIND_USB_CLASS", "usb: { class: ... }"),
            ("fuchsia.BIND_USB_SUBCLASS", "usb: { subclass: ... }"),
            ("fuchsia.BIND_USB_PROTOCOL", "usb: { protocol: ... }"),
            ("fuchsia.BIND_USB_INTERFACE_NUMBER", "usb: { interface_number: ... }"),
            ("fuchsia.BIND_SDIO_VID", "sdio: { vid: ... }"),
            ("fuchsia.BIND_SDIO_PID", "sdio: { pid: ... }"),
            ("fuchsia.BIND_SDIO_FUNCTION", "sdio: { function: ... }"),
            ("fuchsia.acpi.HID", "acpi: { hid: ... }"),
            ("fuchsia.acpi.FIRST_CID", "acpi: { first_cid: ... }"),
            ("fuchsia.BIND_ACPI_BUS_TYPE", "acpi: { bus_type: ... }"),
            ("fuchsia.NAME", "node_name: ... (or match_name: true)"),
            ("fuchsia.ID", "id: ..."),
            ("fuchsia.BIND_NAND_CLASS", "nand: ..."),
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
                "rules": { "fuchsia.BIND_PCI_VID": "0x8086" },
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
                        "vid": 1,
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
                    "vid": 1,
                    "one_of": [
                        { "rules": { "fuchsia.BIND_NAND_CLASS": "fuchsia.nand.BIND_NAND_CLASS.FTL" } },
                    ],
                },
            ]
        }))
        .unwrap();
        let err = generate_bind_file("test", &nested_one_of, &[], "2026").unwrap_err().to_string();
        assert!(err.contains("nand: ..."), "{err}");

        // 4. Inside additional_parents
        let parent_bind: DmlBind = serde_json::from_value(serde_json::json!({
            "rules": { "fuchsia.BIND_SDIO_FUNCTION": 1 }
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
}
