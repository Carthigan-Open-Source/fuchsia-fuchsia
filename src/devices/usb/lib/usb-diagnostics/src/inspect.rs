// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::health::format_hci_version_full;
use chrono::{DateTime, Duration, Utc};
use diagnostics_hierarchy::{DiagnosticsHierarchy, Property};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write as _;

const MAX_JSON_SEARCH_DEPTH: usize = 32;

/// Pairs a target boot timestamp (in nanoseconds) with a wall-clock UTC instant so
/// historical Inspect `@time` values can be rendered as UTC timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampAnchor {
    pub boot_now_ns: i64,
    pub utc_now: DateTime<Utc>,
}

impl TimestampAnchor {
    /// Creates an anchor pairing `boot_now_ns` with the current host/target UTC clock.
    pub fn from_boot_now(boot_now_ns: i64) -> Self {
        Self { boot_now_ns, utc_now: Utc::now() }
    }
}

fn split_indexed_name(name: &str) -> Option<(&'static str, u32)> {
    if let Some(hex_part) = name.strip_prefix("endpoint-0x") {
        (!hex_part.is_empty() && hex_part.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(hex_part, 16).ok())
            .flatten()
            .map(|n| ("endpoint-0x", n))
    } else {
        for prefix in ["interface-", "function-", "Device ", "Interrupter "] {
            if let Some(dec_part) = name.strip_prefix(prefix) {
                return (!dec_part.is_empty() && dec_part.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| dec_part.parse::<u32>().ok())
                    .flatten()
                    .map(|n| (prefix, n));
            }
        }
        None
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum HierarchyNameKey<'a> {
    Numeric(u64, &'a str),
    Text(&'a str, u8, u32, &'a str),
}

fn hierarchy_name_key(name: &str) -> HierarchyNameKey<'_> {
    if !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = name.parse::<u64>()
    {
        return HierarchyNameKey::Numeric(num, name);
    }
    if let Some((prefix, num)) = split_indexed_name(name) {
        return HierarchyNameKey::Text(prefix, 0, num, name);
    }
    HierarchyNameKey::Text(name, 1, 0, name)
}

/// Strict total order for Inspect hierarchy child names, sorting pure decimal indices
/// and recognized indexed prefixes (`endpoint-0x`, `interface-`, `function-`,
/// `Device `, `Interrupter `) numerically.
pub fn compare_hierarchy_names(a: &str, b: &str) -> Ordering {
    hierarchy_name_key(a).cmp(&hierarchy_name_key(b))
}

pub fn format_endpoint_address(addr: u64) -> String {
    let is_in = (addr & 0x80) != 0;
    let ep_num = addr & 0x0F;
    let dir_str = if is_in { "IN" } else { "OUT" };
    format!("0x{addr:02x} (EP {ep_num} {dir_str})")
}

pub fn format_interface_class(class: u64) -> String {
    let name = match class {
        1 => "Audio",
        2 => "CDC-Control",
        3 => "HID",
        7 => "Printer",
        8 => "Mass Storage",
        9 => "Hub",
        10 => "CDC-Data",
        224 => "Wireless",
        239 => "Miscellaneous",
        255 => "Vendor Specific",
        _ => "unknown",
    };
    format!("{class} ({name})")
}

pub fn format_interface_subclass(class: u64, subclass: u64) -> String {
    if class == 255 {
        let name = match subclass {
            66 => "ADB/Fastboot",
            67 => "Overnet",
            _ => "unknown",
        };
        format!("{subclass} ({name})")
    } else {
        format!("{subclass}")
    }
}

pub fn format_interface_protocol(class: u64, subclass: u64, protocol: u64) -> String {
    if class == 255 && subclass == 66 {
        let name = match protocol {
            1 => "ADB",
            3 => "Fastboot",
            _ => "unknown",
        };
        format!("{protocol} ({name})")
    } else {
        format!("{protocol}")
    }
}

pub fn format_endpoint_attributes(attrs: u64) -> String {
    let transfer_type = attrs & 0x03;
    let type_str = match transfer_type {
        0 => "Control",
        1 => "Isochronous",
        2 => "Bulk",
        3 => "Interrupt",
        _ => "Unknown",
    };
    format!("{attrs} ({type_str})")
}

pub fn decode_bm_request_type(req_type: u64) -> String {
    let dir = if (req_type & 0x80) != 0 { "IN" } else { "OUT" };
    let type_str = match (req_type & 0x60) >> 5 {
        0 => "Standard",
        1 => "Class",
        2 => "Vendor",
        _ => "Reserved",
    };
    let recip = match req_type & 0x1F {
        0 => "Device",
        1 => "Interface",
        2 => "Endpoint",
        3 => "Other",
        _ => "Reserved",
    };
    format!("dir: {dir}, type: {type_str}, recip: {recip}")
}

pub fn decode_b_request(req_type: u64, req: u64) -> String {
    let is_standard = (req_type & 0x60) == 0;
    if is_standard {
        let name = match req {
            0 => "GET_STATUS",
            1 => "CLEAR_FEATURE",
            3 => "SET_FEATURE",
            5 => "SET_ADDRESS",
            6 => "GET_DESCRIPTOR",
            7 => "SET_DESCRIPTOR",
            8 => "GET_CONFIGURATION",
            9 => "SET_CONFIGURATION",
            10 => "GET_INTERFACE",
            11 => "SET_INTERFACE",
            12 => "SYNCH_FRAME",
            _ => "unknown",
        };
        format!("{name} ({req})")
    } else {
        format!("{req}")
    }
}

pub fn decode_zx_status(status: i64) -> String {
    match i32::try_from(status) {
        Ok(raw) => format!("{:?}", zx_status::Status::ok(raw)),
        Err(_) => format!("Err(INVALID_STATUS({status}))"),
    }
}

fn format_relative_timestamp(event_ns: i64) -> String {
    let sign = if event_ns < 0 { "-" } else { "+" };
    let abs_ns = event_ns.unsigned_abs();
    let secs = abs_ns / 1_000_000_000;
    let millis = (abs_ns % 1_000_000_000) / 1_000_000;
    format!("{sign}{secs}.{millis:03}s")
}

/// Formats an Inspect `@time` nanosecond value using `anchor` (UTC) when available, or
/// as a signed relative seconds string (`+12.345s`) when no wall-clock anchor is present.
pub fn format_timestamp(event_ns: i64, anchor: Option<TimestampAnchor>) -> String {
    match anchor {
        Some(anchor) => {
            let delta_ns = anchor.boot_now_ns.saturating_sub(event_ns);
            match anchor.utc_now.checked_sub_signed(Duration::nanoseconds(delta_ns)) {
                Some(u_event) => u_event.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
                None => format_relative_timestamp(event_ns),
            }
        }
        None => format_relative_timestamp(event_ns),
    }
}

/// Returns `true` if `moniker` is a direct member of a Fuchsia driver collection
/// (`bootstrap/{boot,base,full}-drivers:<instance>` without nested child paths).
pub fn is_driver_collection_moniker(moniker: &str) -> bool {
    ["bootstrap/boot-drivers:", "bootstrap/base-drivers:", "bootstrap/full-drivers:"]
        .iter()
        .find_map(|prefix| moniker.strip_prefix(prefix))
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

/// Returns `true` if `moniker` identifies a USB-related component or driver by name.
pub fn is_usb_moniker(moniker: &str) -> bool {
    let lower = moniker.to_ascii_lowercase();
    lower.contains("usb")
        || lower.contains("dwc")
        || lower.contains("xhci")
        || lower.contains("ehci")
        || lower.contains("ohci")
        || lower.contains("cdc")
        || lower.contains("rndis")
        || lower.contains("functionfs")
}

fn is_functionfs_candidate_moniker(moniker: &str) -> bool {
    let lower = moniker.to_ascii_lowercase();
    lower.contains("starnix")
        || lower.contains("kernel")
        || lower.contains("container")
        || lower.contains("functionfs")
}

fn json_has_named_object(value: &serde_json::Value, key: &str, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == key && v.is_object() {
                    return true;
                }
                if json_has_named_object(v, key, depth - 1) {
                    return true;
                }
            }
            false
        }
        serde_json::Value::Array(arr) => {
            arr.iter().any(|v| json_has_named_object(v, key, depth - 1))
        }
        _ => false,
    }
}

/// Returns `true` if a raw Inspect JSON entry (from `ArchiveAccessor`) belongs to a USB
/// component, a driver-collection USB controller (`usb-xhci`, `usb-peripheral`, `dwc3`),
/// or a Starnix/container component publishing `usb-functionfs`.
pub fn is_usb_inspect_json(item: &serde_json::Value) -> bool {
    let Some(moniker) = item.pointer("/moniker").and_then(|m| m.as_str()) else {
        return false;
    };
    if is_usb_moniker(moniker) {
        return true;
    }
    if is_driver_collection_moniker(moniker)
        && ["/payload/root/usb-xhci", "/payload/root/usb-peripheral", "/payload/root/dwc3"]
            .iter()
            .any(|ptr| item.pointer(ptr).is_some_and(serde_json::Value::is_object))
    {
        return true;
    }
    is_functionfs_candidate_moniker(moniker)
        && item
            .get("payload")
            .is_some_and(|p| json_has_named_object(p, "usb-functionfs", MAX_JSON_SEARCH_DEPTH))
}

fn find_child_by_name<'a>(
    hierarchy: &'a DiagnosticsHierarchy,
    name: &str,
) -> Option<&'a DiagnosticsHierarchy> {
    if hierarchy.name == name {
        return Some(hierarchy);
    }
    hierarchy.children.iter().find_map(|child| find_child_by_name(child, name))
}

/// Classifies a [`DiagnosticsHierarchy`] Inspect snapshot into a USB diagnostics banner
/// and root node to display, or returns `None` if the snapshot is not USB-related.
pub fn classify_inspect_section<'a>(
    moniker: &str,
    payload: &'a DiagnosticsHierarchy,
) -> Option<(Cow<'static, str>, &'a DiagnosticsHierarchy)> {
    let usb_moniker = is_usb_moniker(moniker);
    let is_driver = is_driver_collection_moniker(moniker);

    let has_usb_xhci = is_driver && payload.children.iter().any(|c| c.name == "usb-xhci");
    let has_usb_peripheral =
        is_driver && payload.children.iter().any(|c| c.name == "usb-peripheral");
    let has_dwc3 = is_driver && payload.children.iter().any(|c| c.name == "dwc3");
    let has_driver_usb_node = has_usb_xhci || has_usb_peripheral || has_dwc3;

    let ffs_node_opt = if is_functionfs_candidate_moniker(moniker) {
        find_child_by_name(payload, "usb-functionfs")
    } else {
        None
    };

    if !(usb_moniker || has_driver_usb_node || ffs_node_opt.is_some()) {
        return None;
    }

    let lower = moniker.to_ascii_lowercase();
    if lower.contains("usb-policy") {
        Some((Cow::Borrowed("=== USB Policy State History ==="), payload))
    } else if has_usb_peripheral {
        Some((Cow::Borrowed("=== USB-Peripheral Driver Diagnostics ==="), payload))
    } else if has_dwc3 {
        Some((Cow::Borrowed("=== Synopsys DWC3 Controller Diagnostics ==="), payload))
    } else if has_usb_xhci {
        Some((
            Cow::Owned(format!("=== USB xHCI Host Controller Diagnostics ({moniker}) ===")),
            payload,
        ))
    } else if let Some(ffs_node) = ffs_node_opt {
        Some((Cow::Borrowed("=== Starnix FunctionFS Diagnostics ==="), ffs_node))
    } else if lower.contains("functionfs") {
        Some((Cow::Borrowed("=== Starnix FunctionFS Diagnostics ==="), payload))
    } else {
        Some((Cow::Owned(format!("=== Inspect: {moniker} ===")), payload))
    }
}

fn extract_time_prop(hierarchy: &DiagnosticsHierarchy) -> i64 {
    match hierarchy.properties.iter().find(|p| p.name() == "@time") {
        Some(Property::Uint(_, val)) => i64::try_from(*val).unwrap_or(0),
        Some(Property::Int(_, val)) => *val,
        _ => 0,
    }
}

fn sorted_history_entries(hierarchy: &DiagnosticsHierarchy) -> Vec<(i64, &DiagnosticsHierarchy)> {
    let mut children: Vec<&DiagnosticsHierarchy> = hierarchy.children.iter().collect();
    children.sort_by(|a, b| compare_hierarchy_names(&a.name, &b.name));
    let mut entries: Vec<(i64, &DiagnosticsHierarchy)> =
        children.into_iter().map(|child| (extract_time_prop(child), child)).collect();
    entries.sort_by_key(|(ts, _)| *ts);
    entries
}

fn append_control_history(
    out: &mut String,
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let spaces = "  ".repeat(indent);
    let prop_spaces = "  ".repeat(indent + 1);
    let _ = writeln!(out, "{spaces}{}:", escape(&hierarchy.name));

    for (timestamp, child) in sorted_history_entries(hierarchy) {
        let mut req_type = 0u64;
        let mut request = 0u64;
        let mut value = 0u64;
        let mut index = 0u64;
        let mut length = 0u64;
        let mut status_str = decode_zx_status(0);
        let mut resp_len = 0u64;

        for prop in &child.properties {
            match prop.name() {
                "bm_request_type" => {
                    if let Some(v) = prop_as_u64(prop) {
                        req_type = v;
                    }
                }
                "b_request" => {
                    if let Some(v) = prop_as_u64(prop) {
                        request = v;
                    }
                }
                "w_value" => {
                    if let Some(v) = prop_as_u64(prop) {
                        value = v;
                    }
                }
                "w_index" => {
                    if let Some(v) = prop_as_u64(prop) {
                        index = v;
                    }
                }
                "w_length" => {
                    if let Some(v) = prop_as_u64(prop) {
                        length = v;
                    }
                }
                "response_length" => {
                    if let Some(v) = prop_as_u64(prop) {
                        resp_len = v;
                    }
                }
                "status" => match prop {
                    Property::Int(_, v) => status_str = decode_zx_status(*v),
                    Property::Uint(_, v) => {
                        status_str = match i32::try_from(*v) {
                            Ok(raw) => format!("{:?}", zx_status::Status::ok(raw)),
                            Err(_) => format!("Err(INVALID_STATUS({v}))"),
                        };
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        let time_str = format_timestamp(timestamp, anchor);
        let decoded_type = decode_bm_request_type(req_type);
        let decoded_req = decode_b_request(req_type, request);
        let _ = writeln!(
            out,
            "{prop_spaces}[{time_str}] Control: [{decoded_type}] Req: {decoded_req}, Val: 0x{value:04x}, Idx: 0x{index:04x}, Len: {length} -> {status_str}, Transferred: {resp_len} bytes"
        );
    }
}

fn append_connection_history(
    out: &mut String,
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let spaces = "  ".repeat(indent);
    let prop_spaces = "  ".repeat(indent + 1);
    let _ = writeln!(out, "{spaces}{}:", escape(&hierarchy.name));

    for (timestamp, child) in sorted_history_entries(hierarchy) {
        let mut event_type = "";
        let mut val_str = "";

        for prop in &child.properties {
            if let Property::String(n, v) = prop {
                match n.as_str() {
                    "event_type" => event_type = v.as_str(),
                    "value" => val_str = v.as_str(),
                    _ => {}
                }
            }
        }

        let time_str = format_timestamp(timestamp, anchor);
        let _ = writeln!(
            out,
            "{prop_spaces}[{time_str}] Connection: {} changed to {}",
            escape(event_type),
            escape(val_str)
        );
    }
}

fn append_event_history(
    out: &mut String,
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let spaces = "  ".repeat(indent);
    let prop_spaces = "  ".repeat(indent + 1);
    let _ = writeln!(out, "{spaces}{}:", escape(&hierarchy.name));

    for (timestamp, child) in sorted_history_entries(hierarchy) {
        let mut event_str = "";
        for prop in &child.properties {
            if let Property::String(n, v) = prop
                && n == "event"
            {
                event_str = v.as_str();
            }
        }

        let time_str = format_timestamp(timestamp, anchor);
        let _ = writeln!(out, "{prop_spaces}[{time_str}] Event: {}", escape(event_str));
    }
}

fn prop_as_u64(prop: &Property) -> Option<u64> {
    match prop {
        Property::Int(_, v) => u64::try_from(*v).ok(),
        Property::Uint(_, v) => Some(*v),
        _ => None,
    }
}

fn find_u64_prop(hierarchy: &DiagnosticsHierarchy, name: &str) -> Option<u64> {
    hierarchy.properties.iter().find(|p| p.name() == name).and_then(prop_as_u64)
}

fn append_properties_with_decoders(
    out: &mut String,
    hierarchy: &DiagnosticsHierarchy,
    child_indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let mut sorted_props: Vec<&Property> = hierarchy.properties.iter().collect();
    sorted_props.sort_by(|a, b| a.name().cmp(b.name()));

    let prop_spaces = "  ".repeat(child_indent);
    for prop in sorted_props {
        let name = prop.name();

        if name == "@time" {
            let m_event = match prop {
                Property::Int(_, val) => Some(*val),
                Property::Uint(_, val) => i64::try_from(*val).ok(),
                _ => None,
            };
            if let Some(me) = m_event {
                let _ = writeln!(out, "{prop_spaces}{name}: {me}");
                if anchor.is_some() {
                    let time_utc_str = format_timestamp(me, anchor);
                    let _ = writeln!(out, "{prop_spaces}time_utc: \"{time_utc_str}\"");
                }
                continue;
            }
        }

        if name == "usb_endpoint_address" || name == "endpoint_address" {
            let val_u64 = match prop {
                Property::Int(_, v) => u64::try_from(*v).ok(),
                Property::Uint(_, v) => Some(*v),
                Property::String(_, s) => {
                    if let Some(hex) = s.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16).ok()
                    } else {
                        s.parse::<u64>().ok()
                    }
                }
                _ => None,
            };
            if let Some(addr) = val_u64 {
                let _ = writeln!(out, "{prop_spaces}{name}: {}", format_endpoint_address(addr));
                continue;
            }
        }

        if name == "interface_class"
            && let Some(class) = prop_as_u64(prop)
        {
            let _ = writeln!(out, "{prop_spaces}{name}: {}", format_interface_class(class));
            continue;
        }

        if name == "interface_subclass"
            && let (Some(class), Some(subclass)) =
                (find_u64_prop(hierarchy, "interface_class"), prop_as_u64(prop))
        {
            let _ = writeln!(
                out,
                "{prop_spaces}{name}: {}",
                format_interface_subclass(class, subclass)
            );
            continue;
        }

        if name == "interface_protocol"
            && let (Some(class), Some(subclass), Some(protocol)) = (
                find_u64_prop(hierarchy, "interface_class"),
                find_u64_prop(hierarchy, "interface_subclass"),
                prop_as_u64(prop),
            )
        {
            let _ = writeln!(
                out,
                "{prop_spaces}{name}: {}",
                format_interface_protocol(class, subclass, protocol)
            );
            continue;
        }

        if (name == "attributes" || name == "bm_attributes" || name == "type")
            && let Some(attrs) = prop_as_u64(prop)
        {
            let _ = writeln!(out, "{prop_spaces}{name}: {}", format_endpoint_attributes(attrs));
            continue;
        }

        if name == "hci_version" {
            let val_u16 = match prop {
                Property::Int(_, v) => u16::try_from(*v).ok(),
                Property::Uint(_, v) => u16::try_from(*v).ok(),
                _ => None,
            };
            if let Some(version) = val_u16 {
                let _ = writeln!(out, "{prop_spaces}{name}: {}", format_hci_version_full(version));
                continue;
            }
        }

        let safe_name = escape(name);
        match prop {
            Property::String(_, val) => {
                let _ = writeln!(out, "{prop_spaces}{safe_name}: \"{}\"", escape(val));
            }
            Property::Int(_, val) => {
                let _ = writeln!(out, "{prop_spaces}{safe_name}: {val}");
            }
            Property::Uint(_, val) => {
                let _ = writeln!(out, "{prop_spaces}{safe_name}: {val}");
            }
            Property::Double(_, val) => {
                let _ = writeln!(out, "{prop_spaces}{safe_name}: {val}");
            }
            Property::Bool(_, val) => {
                let _ = writeln!(out, "{prop_spaces}{safe_name}: {val}");
            }
            _ => {}
        }
    }
}

fn append_custom_hierarchy(
    out: &mut String,
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    if hierarchy.name == "control_history" {
        append_control_history(out, hierarchy, indent, anchor, escape);
        return;
    }

    if hierarchy.name == "connection_history" {
        append_connection_history(out, hierarchy, indent, anchor, escape);
        return;
    }

    if hierarchy.name == "event_history" {
        append_event_history(out, hierarchy, indent, anchor, escape);
        return;
    }

    if hierarchy.name != "root" {
        let spaces = "  ".repeat(indent);
        let _ = writeln!(out, "{spaces}{}:", escape(&hierarchy.name));
    }

    let child_indent = if hierarchy.name == "root" { indent } else { indent + 1 };
    append_properties_with_decoders(out, hierarchy, child_indent, anchor, escape);

    let mut sorted_children: Vec<&DiagnosticsHierarchy> = hierarchy.children.iter().collect();
    sorted_children.sort_by(|a, b| compare_hierarchy_names(&a.name, &b.name));

    for child in sorted_children {
        append_custom_hierarchy(out, child, child_indent, anchor, escape);
    }
}

fn no_escape(s: &str) -> Cow<'_, str> {
    Cow::Borrowed(s)
}

/// Formats a [`DiagnosticsHierarchy`] using the USB Inspect decoders without escaping.
pub fn format_inspect_hierarchy(
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
) -> String {
    format_inspect_hierarchy_with(hierarchy, indent, anchor, no_escape)
}

/// Formats a [`DiagnosticsHierarchy`] using the USB Inspect decoders, escaping all
/// target-sourced strings through `escape`.
pub fn format_inspect_hierarchy_with(
    hierarchy: &DiagnosticsHierarchy,
    indent: usize,
    anchor: Option<TimestampAnchor>,
    escape: impl Fn(&str) -> Cow<'_, str>,
) -> String {
    let mut out = String::new();
    append_custom_hierarchy(&mut out, hierarchy, indent, anchor, &escape);
    out
}

/// Classifies and formats a [`DiagnosticsHierarchy`] section (banner + decoded tree)
/// without escaping. Returns `None` if the snapshot is not USB-related.
pub fn format_inspect_section(
    moniker: &str,
    payload: &DiagnosticsHierarchy,
    anchor: Option<TimestampAnchor>,
) -> Option<String> {
    format_inspect_section_with(moniker, payload, anchor, no_escape)
}

/// Classifies and formats a [`DiagnosticsHierarchy`] section (banner + decoded tree),
/// escaping target-sourced strings through `escape`. Returns `None` if the snapshot
/// is not USB-related.
pub fn format_inspect_section_with(
    moniker: &str,
    payload: &DiagnosticsHierarchy,
    anchor: Option<TimestampAnchor>,
    escape: impl Fn(&str) -> Cow<'_, str>,
) -> Option<String> {
    let (banner, node) = classify_inspect_section(moniker, payload)?;
    let mut out = String::new();
    let _ = writeln!(out, "{}", escape(&banner));
    append_custom_hierarchy(&mut out, node, 1, anchor, &escape);
    Some(out)
}

/// Encodes DEL (`U+007F`) and C1 (`U+0080..=U+009F`) control characters in already-serialized
/// JSON text as valid RFC 8259 `\uXXXX` escape sequences so pretty-printed JSON written to
/// a terminal remains valid JSON while preventing terminal escape injection.
pub fn escape_json_control_chars(json: &str) -> Cow<'_, str> {
    if !json.chars().any(|c| c == '\x7f' || ('\u{0080}'..='\u{009f}').contains(&c)) {
        return Cow::Borrowed(json);
    }
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c == '\x7f' || ('\u{0080}'..='\u{009f}').contains(&c) {
            let _ = write!(out, "\\u{:04x}", c as u32);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Formats a raw Inspect JSON entry (from `ArchiveAccessor`) using the shared USB Inspect
/// classifier and decoders. Returns `None` when `payload` is missing or `null` (so empty
/// or errored snapshots do not shadow valid trees under the same moniker), and falls back
/// to control-character-safe pretty JSON if a non-null USB payload cannot deserialize as a
/// [`DiagnosticsHierarchy`].
pub fn format_inspect_json_item_with(
    item: &serde_json::Value,
    utc_now: DateTime<Utc>,
    escape: impl Fn(&str) -> Cow<'_, str>,
) -> Option<String> {
    let moniker = item.pointer("/moniker").and_then(|m| m.as_str())?;
    let payload_val = item.get("payload").filter(|v| !v.is_null())?;
    let anchor = item
        .pointer("/metadata/timestamp")
        .and_then(|t| t.as_i64().or_else(|| t.as_u64().and_then(|u| i64::try_from(u).ok())))
        .map(|boot_now_ns| TimestampAnchor { boot_now_ns, utc_now });

    if let Ok(hierarchy) = serde_json::from_value::<DiagnosticsHierarchy>(payload_val.clone()) {
        return format_inspect_section_with(moniker, &hierarchy, anchor, escape);
    }

    if !is_usb_inspect_json(item) {
        return None;
    }

    let mut out = String::new();
    let _ = writeln!(out, "=== Inspect: {} ===", escape(moniker));
    let pretty = serde_json::to_string_pretty(payload_val).unwrap_or_else(|_| "[]".to_string());
    let safe_pretty = escape_json_control_chars(&pretty);
    for line in safe_pretty.lines() {
        let _ = writeln!(out, "  {line}");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escape_ctrl(s: &str) -> Cow<'_, str> {
        if !s.chars().any(char::is_control) {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if c.is_control() {
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
        }
        Cow::Owned(out)
    }

    #[test]
    fn test_compare_hierarchy_names_and_strict_total_order() {
        assert_eq!(compare_hierarchy_names("10", "2"), Ordering::Greater);
        assert_eq!(compare_hierarchy_names("endpoint-0x01", "endpoint-0x81"), Ordering::Less);
        assert_eq!(compare_hierarchy_names("interface-1", "interface-10"), Ordering::Less);
        assert_eq!(compare_hierarchy_names("Device 2", "Device 10"), Ordering::Less);
        assert_eq!(compare_hierarchy_names("Interrupter 2", "Interrupter 10"), Ordering::Less);
        assert_eq!(compare_hierarchy_names("apple", "banana"), Ordering::Less);

        let mut names = vec![
            "Device 1a",
            "Device 10",
            "Device 2",
            "Device +1",
            "Device 01",
            "Device 1",
            "Device",
            "Interrupter 1a",
            "Interrupter 10",
            "Interrupter 2",
            "10",
            "2",
            "1a",
            "Device 9",
            "Device 3",
            "Device 4",
            "Device 5",
            "Device 6",
            "Device 7",
            "Device 8",
            "Device 11",
            "Device 12",
        ];
        names.sort_by(|a, b| compare_hierarchy_names(a, b));
        assert_eq!(names[0], "2");
        assert_eq!(names[1], "10");
        assert!(
            names.iter().position(|n| *n == "Device 2")
                < names.iter().position(|n| *n == "Device 10")
        );
        assert!(
            names.iter().position(|n| *n == "Device 10")
                < names.iter().position(|n| *n == "Device 1a")
        );
    }

    #[test]
    fn test_usb_descriptor_and_request_decoders() {
        assert_eq!(format_endpoint_address(0x81), "0x81 (EP 1 IN)");
        assert_eq!(format_endpoint_address(0x02), "0x02 (EP 2 OUT)");

        assert_eq!(format_interface_class(1), "1 (Audio)");
        assert_eq!(format_interface_class(2), "2 (CDC-Control)");
        assert_eq!(format_interface_class(3), "3 (HID)");
        assert_eq!(format_interface_class(7), "7 (Printer)");
        assert_eq!(format_interface_class(8), "8 (Mass Storage)");
        assert_eq!(format_interface_class(9), "9 (Hub)");
        assert_eq!(format_interface_class(10), "10 (CDC-Data)");
        assert_eq!(format_interface_class(224), "224 (Wireless)");
        assert_eq!(format_interface_class(239), "239 (Miscellaneous)");
        assert_eq!(format_interface_class(255), "255 (Vendor Specific)");
        assert_eq!(format_interface_class(99), "99 (unknown)");

        assert_eq!(format_interface_subclass(255, 66), "66 (ADB/Fastboot)");
        assert_eq!(format_interface_subclass(255, 67), "67 (Overnet)");
        assert_eq!(format_interface_subclass(255, 99), "99 (unknown)");
        assert_eq!(format_interface_subclass(3, 1), "1");

        assert_eq!(format_interface_protocol(255, 66, 1), "1 (ADB)");
        assert_eq!(format_interface_protocol(255, 66, 3), "3 (Fastboot)");
        assert_eq!(format_interface_protocol(255, 66, 99), "99 (unknown)");
        assert_eq!(format_interface_protocol(3, 1, 2), "2");

        assert_eq!(format_endpoint_attributes(0), "0 (Control)");
        assert_eq!(format_endpoint_attributes(1), "1 (Isochronous)");
        assert_eq!(format_endpoint_attributes(2), "2 (Bulk)");
        assert_eq!(format_endpoint_attributes(3), "3 (Interrupt)");

        assert_eq!(decode_bm_request_type(0x80), "dir: IN, type: Standard, recip: Device");
        assert_eq!(decode_bm_request_type(0x21), "dir: OUT, type: Class, recip: Interface");
        assert_eq!(decode_bm_request_type(0x42), "dir: OUT, type: Vendor, recip: Endpoint");
        assert_eq!(decode_bm_request_type(0xE3), "dir: IN, type: Reserved, recip: Other");
        assert_eq!(decode_bm_request_type(0x04), "dir: OUT, type: Standard, recip: Reserved");

        assert_eq!(decode_b_request(0x80, 0), "GET_STATUS (0)");
        assert_eq!(decode_b_request(0x00, 1), "CLEAR_FEATURE (1)");
        assert_eq!(decode_b_request(0x00, 3), "SET_FEATURE (3)");
        assert_eq!(decode_b_request(0x00, 5), "SET_ADDRESS (5)");
        assert_eq!(decode_b_request(0x80, 6), "GET_DESCRIPTOR (6)");
        assert_eq!(decode_b_request(0x00, 7), "SET_DESCRIPTOR (7)");
        assert_eq!(decode_b_request(0x80, 8), "GET_CONFIGURATION (8)");
        assert_eq!(decode_b_request(0x00, 9), "SET_CONFIGURATION (9)");
        assert_eq!(decode_b_request(0x80, 10), "GET_INTERFACE (10)");
        assert_eq!(decode_b_request(0x00, 11), "SET_INTERFACE (11)");
        assert_eq!(decode_b_request(0x00, 12), "SYNCH_FRAME (12)");
        assert_eq!(decode_b_request(0x80, 99), "unknown (99)");
        assert_eq!(decode_b_request(0x21, 6), "6");

        assert_eq!(decode_zx_status(0), "Ok(())");
        assert_eq!(decode_zx_status(-1), "Err(Status(INTERNAL))");
        assert_eq!(decode_zx_status(i64::MAX), format!("Err(INVALID_STATUS({}))", i64::MAX));
    }

    #[test]
    fn test_classify_inspect_section_and_json_gate() {
        let xhci_root = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new("usb-xhci", vec![], vec![])],
        );
        let (banner, node) =
            classify_inspect_section("bootstrap/boot-drivers:dev.sys.platform.00_00", &xhci_root)
                .expect("usb-xhci child under driver collection should match");
        assert_eq!(
            banner,
            "=== USB xHCI Host Controller Diagnostics (bootstrap/boot-drivers:dev.sys.platform.00_00) ==="
        );
        assert_eq!(node, &xhci_root);

        assert_eq!(classify_inspect_section("core/untrusted-app", &xhci_root), None);
        assert_eq!(
            classify_inspect_section("bootstrap/boot-drivers:dev/untrusted-child", &xhci_root),
            None
        );
        assert_eq!(classify_inspect_section("bootstrap/boot-drivers:", &xhci_root), None);

        let empty_root = DiagnosticsHierarchy::new_root();
        let (upper_xhci_banner, _) =
            classify_inspect_section("bootstrap/boot-drivers:dev.XHCI", &empty_root)
                .expect("uppercase xhci moniker should match case-insensitively");
        assert_eq!(upper_xhci_banner, "=== Inspect: bootstrap/boot-drivers:dev.XHCI ===");

        assert_eq!(
            classify_inspect_section("bootstrap/boot-drivers:dev.sys.platform.audio", &empty_root),
            None
        );

        let ffs_node = DiagnosticsHierarchy::new("usb-functionfs", vec![], vec![]);
        let starnix_root = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new("kernel", vec![], vec![ffs_node.clone()])],
        );
        let (ffs_banner, matched_node) =
            classify_inspect_section("core/starnix_runner/kernels:abc", &starnix_root)
                .expect("starnix usb-functionfs should match");
        assert_eq!(ffs_banner, "=== Starnix FunctionFS Diagnostics ===");
        assert_eq!(matched_node, &ffs_node);

        // JSON gate parity.
        let driver_xhci = serde_json::json!({
            "moniker": "bootstrap/boot-drivers:dev.sys.platform.00_00",
            "payload": { "root": { "usb-xhci": {} } }
        });
        assert!(is_usb_inspect_json(&driver_xhci));

        let spoofed_xhci = serde_json::json!({
            "moniker": "core/untrusted-app",
            "payload": { "root": { "usb-xhci": {} } }
        });
        assert!(!is_usb_inspect_json(&spoofed_xhci));

        let nested_driver_child = serde_json::json!({
            "moniker": "bootstrap/boot-drivers:dev/untrusted-child",
            "payload": { "root": { "usb-xhci": {} } }
        });
        assert!(!is_usb_inspect_json(&nested_driver_child));

        let non_object_xhci = serde_json::json!({
            "moniker": "bootstrap/boot-drivers:dev.sys.platform.00_00",
            "payload": { "root": { "usb-xhci": null } }
        });
        assert!(!is_usb_inspect_json(&non_object_xhci));

        let starnix_ffs_json = serde_json::json!({
            "moniker": "core/starnix_runner/kernels:abc",
            "payload": { "root": { "kernel": { "usb-functionfs": { "state": "ready" } } } }
        });
        assert!(is_usb_inspect_json(&starnix_ffs_json));
    }

    #[test]
    fn test_format_histories_and_json_decoding_with_escaping() {
        let anchor = TimestampAnchor {
            boot_now_ns: 5_000_000_000,
            utc_now: DateTime::from_timestamp(1_700_000_005, 0).unwrap(),
        };
        assert_eq!(format_timestamp(2_000_000_000, Some(anchor)), "2023-11-14 22:13:22.000");
        assert_eq!(format_timestamp(1_250_000_000, None), "+1.250s");
        assert_eq!(format_timestamp(-500_000_000, None), "-0.500s");

        let item = serde_json::json!({
            "moniker": "bootstrap/boot-drivers:dev.sys.platform.00_00",
            "metadata": { "timestamp": 5_000_000_000i64 },
            "payload": {
                "root": {
                    "usb-xhci": {
                        "hci_version": 0x0110u64,
                        "Device 10": { "endpoint_address": "0x81", "attributes": 2u64 },
                        "Device 2": { "interface_class": 255u64, "interface_subclass": 66u64, "interface_protocol": 1u64 },
                        "event_history": {
                            "0": { "@time": 1_000_000_000i64, "event": "CONTROL_OPENED" },
                            "1": { "@time": 3_000_000_000i64, "event": "ENABLE\x1b[31m" },
                            "2": { "@time": 2_000_000_000i64, "event": "BIND" }
                        }
                    }
                }
            }
        });
        let rendered = format_inspect_json_item_with(&item, anchor.utc_now, escape_ctrl)
            .expect("xhci JSON should render");
        assert!(rendered.starts_with(
            "=== USB xHCI Host Controller Diagnostics (bootstrap/boot-drivers:dev.sys.platform.00_00) ===\n"
        ));
        assert!(rendered.contains("hci_version: 0x0110 (xHCI 1.10)\n"));
        assert!(rendered.contains("endpoint_address: 0x81 (EP 1 IN)\n"));
        assert!(rendered.contains("attributes: 2 (Bulk)\n"));
        assert!(rendered.contains("interface_class: 255 (Vendor Specific)\n"));
        assert!(rendered.contains("interface_subclass: 66 (ADB/Fastboot)\n"));
        assert!(rendered.contains("interface_protocol: 1 (ADB)\n"));
        let dev2_pos = rendered.find("Device 2:").unwrap();
        let dev10_pos = rendered.find("Device 10:").unwrap();
        assert!(dev2_pos < dev10_pos);
        let opened_pos = rendered.find("] Event: CONTROL_OPENED").unwrap();
        let bind_pos = rendered.find("] Event: BIND").unwrap();
        let enable_pos = rendered.find(r"] Event: ENABLE\u{1b}[31m").unwrap();
        assert!(opened_pos < bind_pos && bind_pos < enable_pos);
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn test_control_and_connection_history_and_edge_cases() {
        let anchor = TimestampAnchor {
            boot_now_ns: 10_000_000_000,
            utc_now: DateTime::from_timestamp(1_700_000_010, 0).unwrap(),
        };

        // Positive JSON status (`Uint(1)`), overflow `Uint(u64::MAX)`, negative `Int(-1)`,
        // and non-negative `Property::Int` on unsigned fields must all decode accurately.
        let control_history = DiagnosticsHierarchy::new(
            "control_history",
            vec![],
            vec![
                DiagnosticsHierarchy::new(
                    "0",
                    vec![
                        Property::Uint("@time".to_string(), 1_000_000_000),
                        Property::Int("bm_request_type".to_string(), 0x80),
                        Property::Int("b_request".to_string(), 6),
                        Property::Int("w_value".to_string(), 0x0100),
                        Property::Int("w_index".to_string(), 0),
                        Property::Int("w_length".to_string(), 18),
                        Property::Uint("status".to_string(), 1),
                        Property::Int("response_length".to_string(), 18),
                    ],
                    vec![],
                ),
                DiagnosticsHierarchy::new(
                    "1",
                    vec![
                        Property::Int("@time".to_string(), 2_000_000_000),
                        Property::Uint("status".to_string(), u64::MAX),
                    ],
                    vec![],
                ),
                DiagnosticsHierarchy::new(
                    "2",
                    vec![
                        Property::Int("@time".to_string(), 3_000_000_000),
                        Property::Int("status".to_string(), -1),
                    ],
                    vec![],
                ),
            ],
        );
        let ctrl_out =
            format_inspect_hierarchy_with(&control_history, 1, Some(anchor), escape_ctrl);
        assert!(ctrl_out.contains(
            "Req: GET_DESCRIPTOR (6), Val: 0x0100, Idx: 0x0000, Len: 18 -> Err(Status(1)), Transferred: 18 bytes"
        ));
        assert!(ctrl_out.contains(&format!("-> Err(INVALID_STATUS({}))", u64::MAX)));
        assert!(ctrl_out.contains("-> Err(Status(INTERNAL))"));

        let conn_history = DiagnosticsHierarchy::new(
            "connection_history",
            vec![],
            vec![DiagnosticsHierarchy::new(
                "0",
                vec![
                    Property::Int("@time".to_string(), 4_000_000_000),
                    Property::String("event_type".to_string(), "vbus\x1b[31m".to_string()),
                    Property::String("value".to_string(), "high\r\nfake".to_string()),
                ],
                vec![],
            )],
        );
        let conn_out = format_inspect_hierarchy_with(&conn_history, 1, Some(anchor), escape_ctrl);
        assert!(conn_out.contains(r"Connection: vbus\u{1b}[31m changed to high\r\nfake"));
        assert!(!conn_out.contains('\x1b'));

        // Standalone @time: anchored prints time_utc, unanchored omits time_utc, and
        // out-of-range Uint @time (> i64::MAX) falls back to raw Uint without wrapping.
        let time_node = DiagnosticsHierarchy::new(
            "state",
            vec![
                Property::Int("@time".to_string(), 5_000_000_000),
                Property::Int("endpoint_address".to_string(), -5),
                Property::Int("attributes".to_string(), -1),
            ],
            vec![],
        );
        let anchored = format_inspect_hierarchy(&time_node, 0, Some(anchor));
        assert!(anchored.contains("@time: 5000000000\n"));
        assert!(anchored.contains("time_utc: \"2023-11-14 22:13:25.000\"\n"));
        assert!(anchored.contains("endpoint_address: -5\n"));
        assert!(anchored.contains("attributes: -1\n"));

        let unanchored = format_inspect_hierarchy(&time_node, 0, None);
        assert!(unanchored.contains("@time: 5000000000\n"));
        assert!(!unanchored.contains("time_utc:"));

        let overflow_time_node = DiagnosticsHierarchy::new(
            "overflow",
            vec![Property::Uint("@time".to_string(), u64::MAX)],
            vec![],
        );
        let overflow_out = format_inspect_hierarchy(&overflow_time_node, 0, Some(anchor));
        assert!(overflow_out.contains(&format!("@time: {}\n", u64::MAX)));
        assert!(!overflow_out.contains("time_utc:"));
    }

    #[test]
    fn test_null_payload_malformed_json_and_non_driver_banner_gating() {
        let now = DateTime::from_timestamp(1_700_000_005, 0).unwrap();

        // `payload: null` or missing payload must return None so it does not shadow valid trees.
        let null_item = serde_json::json!({
            "moniker": "core/usb-policy",
            "payload": null
        });
        assert_eq!(format_inspect_json_item_with(&null_item, now, escape_ctrl), None);

        let missing_payload = serde_json::json!({ "moniker": "core/usb-policy" });
        assert_eq!(format_inspect_json_item_with(&missing_payload, now, escape_ctrl), None);

        // Non-null malformed USB payload falls back to RFC 8259 control-char-escaped pretty JSON.
        let malformed_item = serde_json::json!({
            "moniker": "core/usb-device-\x1b[31m",
            "payload": "raw-string-\x7f\u{009b}"
        });
        let fallback = format_inspect_json_item_with(&malformed_item, now, escape_ctrl)
            .expect("malformed non-null USB payload should render fallback");
        assert!(fallback.starts_with(r"=== Inspect: core/usb-device-\u{1b}[31m ==="));
        assert!(fallback.contains("\\u007f\\u009b"));
        assert!(!fallback.contains('\x1b'));
        assert!(!fallback.contains('\x7f'));
        assert!(!fallback.contains('\u{009b}'));

        // Non-driver component with "usb" in its moniker and a `dwc3` child must NOT emit
        // the driver-only DWC3 banner (which would reset `usb_cli_diag.py`'s DWC3 parser).
        let dwc3_root = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new("dwc3", vec![], vec![])],
        );
        let (non_driver_banner, _) =
            classify_inspect_section("core/usb-untrusted", &dwc3_root).expect("usb moniker");
        assert_eq!(non_driver_banner, "=== Inspect: core/usb-untrusted ===");

        let (driver_banner, _) =
            classify_inspect_section("bootstrap/boot-drivers:dev.dwc3", &dwc3_root)
                .expect("driver dwc3");
        assert_eq!(driver_banner, "=== Synopsys DWC3 Controller Diagnostics ===");
    }

    #[test]
    fn test_escape_json_control_chars_preserves_valid_json() {
        let raw = "{\"name\":\"ok\\u001b\x7f\u{009b}é\"}";
        let escaped = escape_json_control_chars(raw);
        assert!(!escaped.contains('\x7f'));
        assert!(!escaped.contains('\u{009b}'));
        assert!(escaped.contains("\\u007f\\u009bé"));
        let parsed: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(parsed["name"], "ok\u{001b}\x7f\u{009b}é");
    }
}
