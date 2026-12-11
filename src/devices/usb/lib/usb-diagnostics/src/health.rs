// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_connector_common as fconnector;
use fidl_fuchsia_hardware_usb_policy_common as fpolicy;
use fidl_fuchsia_usb_policy_common as usb_policy;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt::Write as _;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubsystemHealthReport {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_channels: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PortHealthReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cable_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_controller_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeripheralHealthReport {
    pub controller_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adb: Option<SubsystemHealthReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdc_ethernet: Option<SubsystemHealthReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock: Option<SubsystemHealthReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct XhciDeviceReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_id: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct XhciHealthReport {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hci_version: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ports: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_device_slots: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_interrupters: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_64_bit_addressing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_size_bytes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_irqs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_event_trbs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_status_change_events: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_controller_events: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<XhciDeviceReport>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControllerDetailsReport {
    Peripheral(Box<PeripheralHealthReport>),
    Xhci(Box<XhciHealthReport>),
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControllerHealthReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub details: ControllerDetailsReport,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsbHealthReport {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortHealthReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controllers: Vec<ControllerHealthReport>,
}

pub fn device_state_to_str(state: Option<fpolicy::DeviceState>) -> &'static str {
    match state {
        Some(fpolicy::DeviceState::NotAttached) => "Not Attached",
        Some(fpolicy::DeviceState::Attached) => "Attached",
        Some(fpolicy::DeviceState::Powered) => "Powered",
        Some(fpolicy::DeviceState::Default) => "Default",
        Some(fpolicy::DeviceState::Address) => "Address",
        Some(fpolicy::DeviceState::Configured) => "Configured",
        Some(fpolicy::DeviceState::Suspended) => "Suspended",
        Some(_) | None => "Unknown",
    }
}

fn map_function_status(status: Option<usb_policy::FunctionStatus>) -> String {
    match status {
        Some(usb_policy::FunctionStatus::Connected) => "Connected",
        Some(usb_policy::FunctionStatus::Disconnected) => "Disconnected",
        Some(usb_policy::FunctionStatus::Disabled) => "Disabled",
        Some(usb_policy::FunctionStatus::Error) => "Error",
        Some(_) | None => "Unknown",
    }
    .to_string()
}

fn map_data_role(role: Option<fconnector::DataRole>) -> Option<String> {
    Some(
        match role? {
            fconnector::DataRole::Host => "Host",
            fconnector::DataRole::Device => "Device",
            fconnector::DataRole::None => "None",
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn map_cable_status(status: Option<usb_policy::CableStatus>) -> Option<String> {
    Some(
        match status? {
            usb_policy::CableStatus::Connected => "Connected",
            usb_policy::CableStatus::Disconnected => "Disconnected",
            _ => "Unknown",
        }
        .to_string(),
    )
}

/// Converts a domain-neutral FIDL `fuchsia.usb.policy/HealthReport` (shared by both native
/// `fidl_fuchsia_usb_policy` and host `fdomain_fuchsia_usb_policy` via `*_rust_common`) into
/// a serializable [`UsbHealthReport`].
pub fn health_report_from_fidl(report: &usb_policy::HealthReport) -> UsbHealthReport {
    let ports = report
        .ports
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|port| PortHealthReport {
            id: port.id.clone(),
            cable_status: map_cable_status(port.cable_status),
            data_role: map_data_role(port.data_role),
            active_controller_id: port.active_controller_id.clone(),
        })
        .collect();

    let controllers = report
        .controllers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|ctrl| {
            let details = match ctrl.details.as_ref() {
                Some(usb_policy::ControllerDetails::Peripheral(p)) => {
                    let adb = p.adb.as_ref().map(|a| SubsystemHealthReport {
                        status: map_function_status(a.status),
                        details: a.details.clone(),
                        mac_address: None,
                        online: a.online,
                        driver_state: a.driver_state.clone(),
                        active_channels: None,
                    });
                    let cdc_ethernet = p.cdc_ethernet.as_ref().map(|c| SubsystemHealthReport {
                        status: map_function_status(c.status),
                        details: c.details.clone(),
                        mac_address: None,
                        online: c.online,
                        driver_state: None,
                        active_channels: None,
                    });
                    let vsock = p.vsock.as_ref().map(|v| SubsystemHealthReport {
                        status: map_function_status(v.status),
                        details: v.details.clone(),
                        mac_address: None,
                        online: v.online,
                        driver_state: v.driver_state.clone(),
                        active_channels: v.active_channels,
                    });
                    ControllerDetailsReport::Peripheral(Box::new(PeripheralHealthReport {
                        controller_state: device_state_to_str(p.state).to_string(),
                        address: p.address,
                        adb,
                        cdc_ethernet,
                        vsock,
                    }))
                }
                Some(usb_policy::ControllerDetails::Xhci(x)) => {
                    ControllerDetailsReport::Xhci(Box::new(XhciHealthReport {
                        status: map_function_status(x.status),
                        hci_version: x.hci_version,
                        max_ports: x.max_ports,
                        max_device_slots: x.max_device_slots,
                        max_interrupters: x.max_interrupters,
                        has_64_bit_addressing: x.has_64_bit_addressing,
                        context_size_bytes: x.context_size_bytes,
                        total_irqs: x.total_irqs,
                        total_event_trbs: x.total_event_trbs,
                        port_status_change_events: x.port_status_change_events,
                        host_controller_events: x.host_controller_events,
                        devices: x.devices.as_ref().map(|devs| {
                            devs.iter()
                                .map(|d| XhciDeviceReport {
                                    slot_id: d.slot_id,
                                    vendor_id: d.vendor_id,
                                    product_id: d.product_id,
                                })
                                .collect()
                        }),
                    }))
                }
                Some(_) | None => ControllerDetailsReport::Unknown,
            };
            ControllerHealthReport { id: ctrl.id.clone(), details }
        })
        .collect();

    UsbHealthReport { ports, controllers }
}

impl From<&usb_policy::HealthReport> for UsbHealthReport {
    fn from(report: &usb_policy::HealthReport) -> Self {
        health_report_from_fidl(report)
    }
}

fn is_valid_bcd_u16(version: u16) -> bool {
    (0..4).all(|i| ((version >> (i * 4)) & 0xF) <= 9)
}

pub fn format_hci_version_short(version: u16) -> String {
    if is_valid_bcd_u16(version) {
        format!("xHCI {:x}.{:02x}", (version >> 8) & 0xFF, version & 0xFF)
    } else {
        format!("xHCI 0x{version:04x} (invalid BCD)")
    }
}

pub fn format_hci_version_full(version: u16) -> String {
    if is_valid_bcd_u16(version) {
        format!("0x{version:04x} ({})", format_hci_version_short(version))
    } else {
        format!("0x{version:04x} (invalid BCD)")
    }
}

fn format_slot_device_line(prefix: &str, dev: &XhciDeviceReport) -> String {
    let slot = dev.slot_id.map(|s| s.to_string()).unwrap_or_else(|| "?".to_string());
    let vid = dev.vendor_id.map(|v| format!("{v:04x}")).unwrap_or_else(|| "????".to_string());
    let pid = dev.product_id.map(|p| format!("{p:04x}")).unwrap_or_else(|| "????".to_string());
    format!("{prefix}Slot {slot}: {vid}:{pid}\n")
}

fn format_subsystem_details(
    status: Option<&str>,
    details: Option<&str>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) -> String {
    let raw = details.unwrap_or("Unknown");
    let safe = escape(raw);
    if status == Some("Error") && !raw.to_ascii_lowercase().starts_with("error") {
        format!("Error: {safe}")
    } else {
        safe.into_owned()
    }
}

fn format_port_cable_status(port: &PortHealthReport) -> Option<&'static str> {
    match port.cable_status.as_deref() {
        Some("Connected") if port.data_role.as_deref() == Some("Host") => {
            Some("Connected (Host mode)")
        }
        Some("Connected") => Some("Connected (VBUS present)"),
        Some("Disconnected") => Some("Disconnected"),
        None if port.data_role.as_deref() == Some("Host") => None,
        _ => Some("Unknown"),
    }
}

fn format_xhci_summary(xhci: &XhciHealthReport, escape: &impl Fn(&str) -> Cow<'_, str>) -> String {
    let mut parts = Vec::new();
    if let Some(version) = xhci.hci_version {
        parts.push(format_hci_version_short(version));
    }
    if let Some(ports) = xhci.max_ports {
        parts.push(format!("{ports} ports"));
    }
    if let Some(slots) = xhci.max_device_slots {
        parts.push(format!("{slots} slots"));
    }
    if let Some(count) = xhci.devices.as_ref().map(Vec::len) {
        parts.push(format!("{count} device(s)"));
    }
    let mut summary = if parts.is_empty() {
        if xhci.status == "Connected" {
            "Active".to_string()
        } else {
            escape(&xhci.status).into_owned()
        }
    } else {
        parts.join(", ")
    };

    let mut counters = Vec::new();
    if let Some(irqs) = xhci.total_irqs {
        counters.push(format!("IRQs: {irqs}"));
    }
    if let Some(trbs) = xhci.total_event_trbs {
        counters.push(format!("TRBs: {trbs}"));
    }
    if let Some(hc_events) = xhci.host_controller_events
        && hc_events > 0
    {
        counters.push(format!("HC events: {hc_events}"));
    }
    if !counters.is_empty() {
        let _ = write!(summary, " ({})", counters.join(", "));
    }
    summary
}

fn format_id_suffix(id: Option<&str>, escape: &impl Fn(&str) -> Cow<'_, str>) -> String {
    id.map(|id| format!(" [{}]", escape(id))).unwrap_or_default()
}

fn find_matching_controller_index(
    active_controller_id: Option<&str>,
    controllers: &[ControllerHealthReport],
    claimed: &[bool],
) -> Option<usize> {
    let target_id = active_controller_id?;
    controllers
        .iter()
        .enumerate()
        .find(|(idx, ctrl)| !claimed[*idx] && ctrl.id.as_deref() == Some(target_id))
        .map(|(idx, _)| idx)
}

fn append_dashboard_port(
    out: &mut String,
    indent: &str,
    port: &PortHealthReport,
    show_active_ctrl: bool,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    if let Some(cable_desc) = format_port_cable_status(port) {
        let _ = writeln!(out, "{indent}{:<18}{cable_desc}", "Cable:");
    }
    if let Some(role) = port.data_role.as_deref() {
        let _ = writeln!(out, "{indent}{:<18}{}", "Data Role:", escape(role));
    }
    if show_active_ctrl && let Some(ctrl_id) = port.active_controller_id.as_deref() {
        let _ = writeln!(out, "{indent}{:<18}{}", "Active Ctrl:", escape(ctrl_id));
    }
}

fn append_dashboard_peripheral(
    out: &mut String,
    indent: &str,
    id: Option<&str>,
    peripheral: &PeripheralHealthReport,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let addr_str = peripheral.address.map(|a| a.to_string()).unwrap_or_else(|| "None".to_string());
    let _ = writeln!(
        out,
        "{indent}{:<18}{} (Address: {}){}",
        "USB Peripheral:",
        escape(&peripheral.controller_state),
        addr_str,
        format_id_suffix(id, escape)
    );

    let child_indent = format!("{indent}  ");
    let append_subsystem = |out: &mut String, name: &str, sub: Option<&SubsystemHealthReport>| {
        let mut desc = format_subsystem_details(
            sub.map(|s| s.status.as_str()),
            sub.and_then(|s| s.details.as_deref()),
            escape,
        );
        if let Some(sub) = sub {
            if let Some(mac) = sub.mac_address.as_deref() {
                let _ = write!(desc, " (MAC: {})", escape(mac));
            } else if let Some(channels) = sub.active_channels {
                let _ = write!(desc, " (Channels: {channels})");
            } else if let Some(driver_state) = sub.driver_state.as_deref() {
                let _ = write!(desc, " (State: {})", escape(driver_state));
            }
        }
        let _ = writeln!(out, "{child_indent}{name:<16}{desc}");
    };

    append_subsystem(out, "ADB:", peripheral.adb.as_ref());
    append_subsystem(out, "CDC Ethernet:", peripheral.cdc_ethernet.as_ref());
    append_subsystem(out, "VSOCK:", peripheral.vsock.as_ref());
}

fn append_dashboard_xhci(
    out: &mut String,
    indent: &str,
    id: Option<&str>,
    xhci: &XhciHealthReport,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let _ = writeln!(
        out,
        "{indent}{:<18}{}{}",
        "xHCI Host:",
        format_xhci_summary(xhci, escape),
        format_id_suffix(id, escape)
    );
    if let Some(devices) = xhci.devices.as_deref()
        && !devices.is_empty()
    {
        let _ = writeln!(out, "{indent}  Attached USB Devices:");
        let slot_prefix = format!("{indent}    ");
        for dev in devices {
            out.push_str(&format_slot_device_line(&slot_prefix, dev));
        }
    }
}

fn append_dashboard_controller(
    out: &mut String,
    indent: &str,
    controller: &ControllerHealthReport,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let id = controller.id.as_deref();
    match &controller.details {
        ControllerDetailsReport::Peripheral(peripheral) => {
            append_dashboard_peripheral(out, indent, id, peripheral, escape);
        }
        ControllerDetailsReport::Xhci(xhci) => {
            append_dashboard_xhci(out, indent, id, xhci, escape);
        }
        ControllerDetailsReport::Unknown => {
            let _ = writeln!(
                out,
                "{indent}{:<18}Unknown controller type{}",
                "USB Controller:",
                format_id_suffix(id, escape)
            );
        }
    }
}

fn no_escape(s: &str) -> Cow<'_, str> {
    Cow::Borrowed(s)
}

/// Formats a [`UsbHealthReport`] as a compact human-readable dashboard without escaping.
pub fn format_dashboard(report: &UsbHealthReport) -> String {
    format_dashboard_with(report, no_escape)
}

/// Formats a [`UsbHealthReport`] as a compact human-readable dashboard, escaping all
/// target-sourced strings through `escape`.
pub fn format_dashboard_with(
    report: &UsbHealthReport,
    escape: impl Fn(&str) -> Cow<'_, str>,
) -> String {
    let mut out = String::new();
    out.push_str("=========================== USB HEALTH DASHBOARD ===========================\n");

    let ports = report.ports.as_slice();
    let controllers = report.controllers.as_slice();
    let has_peripheral =
        controllers.iter().any(|c| matches!(c.details, ControllerDetailsReport::Peripheral(_)));
    let has_xhci =
        controllers.iter().any(|c| matches!(c.details, ControllerDetailsReport::Xhci(_)));
    let any_host_port = ports.iter().any(|p| p.data_role.as_deref() == Some("Host"));
    let mut claimed = vec![false; controllers.len()];

    match ports {
        [] => {
            if controllers.len() <= 1 {
                if has_xhci && !has_peripheral {
                    let _ = writeln!(out, "  {:<18}N/A (no role provider)", "Cable:");
                } else {
                    let _ = writeln!(out, "  {:<18}Unknown", "Cable:");
                }
            }
            if controllers.is_empty() {
                let _ = writeln!(out, "  {:<18}No active controller", "USB Controller:");
            } else {
                for (idx, controller) in controllers.iter().enumerate() {
                    if idx > 0 {
                        out.push('\n');
                    }
                    append_dashboard_controller(&mut out, "  ", controller, &escape);
                }
            }
        }
        [port] if port.id.is_none() => {
            let matched = find_matching_controller_index(
                port.active_controller_id.as_deref(),
                controllers,
                &claimed,
            );
            append_dashboard_port(&mut out, "  ", port, matched.is_none(), &escape);
            if let Some(idx) = matched {
                claimed[idx] = true;
                append_dashboard_controller(&mut out, "  ", &controllers[idx], &escape);
            }
            for (idx, controller) in controllers.iter().enumerate() {
                if !claimed[idx] {
                    append_dashboard_controller(&mut out, "  ", controller, &escape);
                }
            }
            if controllers.is_empty() {
                if any_host_port {
                    let _ =
                        writeln!(out, "  {:<18}Not bound (or Inspect unavailable)", "xHCI Host:");
                } else {
                    let _ = writeln!(out, "  {:<18}No active controller", "USB Controller:");
                }
            } else if any_host_port && !has_xhci {
                let _ = writeln!(out, "  {:<18}Not bound (or Inspect unavailable)", "xHCI Host:");
            }
        }
        _ => {
            let mut rendered_missing_xhci = false;
            for (port_idx, port) in ports.iter().enumerate() {
                if port_idx > 0 {
                    out.push('\n');
                }
                let label = match port.id.as_deref() {
                    Some(id) => escape(id),
                    None => Cow::Owned(format!("#{port_idx}")),
                };
                let _ = writeln!(out, "Port {label}:");
                let matched = find_matching_controller_index(
                    port.active_controller_id.as_deref(),
                    controllers,
                    &claimed,
                );
                append_dashboard_port(&mut out, "  ", port, matched.is_none(), &escape);
                if let Some(idx) = matched {
                    claimed[idx] = true;
                    append_dashboard_controller(&mut out, "  ", &controllers[idx], &escape);
                } else if port.data_role.as_deref() == Some("Host") && !has_xhci {
                    let _ =
                        writeln!(out, "  {:<18}Not bound (or Inspect unavailable)", "xHCI Host:");
                    rendered_missing_xhci = true;
                }
            }

            let unclaimed: Vec<&ControllerHealthReport> = controllers
                .iter()
                .enumerate()
                .filter_map(|(idx, ctrl)| (!claimed[idx]).then_some(ctrl))
                .collect();
            if !unclaimed.is_empty() {
                out.push_str("\nUnlinked Controllers:\n");
                for (u_idx, controller) in unclaimed.iter().enumerate() {
                    if u_idx > 0 {
                        out.push('\n');
                    }
                    append_dashboard_controller(&mut out, "  ", controller, &escape);
                }
            } else if controllers.is_empty() && !rendered_missing_xhci {
                let _ = writeln!(out, "\n  {:<18}No active controller", "USB Controller:");
            }
        }
    }

    out.push_str("============================================================================");
    out
}

fn append_verbose_peripheral(
    out: &mut String,
    id: Option<&str>,
    peripheral: &PeripheralHealthReport,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    out.push_str("► USB Peripheral Controller Subsystem\n");
    if let Some(id) = id {
        let _ = writeln!(out, "  • Controller ID:     {}", escape(id));
    }
    let _ = writeln!(out, "  • Device State:      {}", escape(&peripheral.controller_state));
    let addr_str = peripheral.address.map(|a| a.to_string()).unwrap_or_else(|| "None".to_string());
    let _ = writeln!(out, "  • Device Address:    {addr_str}\n");

    out.push_str("► ADB Subsystem\n");
    let adb_status =
        peripheral.adb.as_ref().map(|a| escape(&a.status)).unwrap_or(Cow::Borrowed("Unknown"));
    let _ = writeln!(out, "  • Status:            {adb_status}");
    if let Some(state) = peripheral.adb.as_ref().and_then(|a| a.driver_state.as_deref()) {
        let _ = writeln!(out, "  • Driver State:      {}", escape(state));
    }
    if let Some(online) = peripheral.adb.as_ref().and_then(|a| a.online) {
        let _ = writeln!(out, "  • Online:            {online}");
    }
    if let Some(details) = peripheral.adb.as_ref().and_then(|a| a.details.as_deref()) {
        let _ = writeln!(out, "  • Details:           {}", escape(details));
    }
    out.push('\n');

    out.push_str("► CDC Ethernet Subsystem\n");
    let cdc_status = peripheral
        .cdc_ethernet
        .as_ref()
        .map(|c| escape(&c.status))
        .unwrap_or(Cow::Borrowed("Unknown"));
    let _ = writeln!(out, "  • Status:            {cdc_status}");
    if let Some(mac) = peripheral.cdc_ethernet.as_ref().and_then(|c| c.mac_address.as_deref()) {
        let _ = writeln!(out, "  • MAC Address:       {}", escape(mac));
    }
    if let Some(online) = peripheral.cdc_ethernet.as_ref().and_then(|c| c.online) {
        let _ = writeln!(out, "  • Online:            {online}");
    }
    if let Some(details) = peripheral.cdc_ethernet.as_ref().and_then(|c| c.details.as_deref()) {
        let _ = writeln!(out, "  • Details:           {}", escape(details));
    }
    out.push('\n');

    out.push_str("► VSOCK Subsystem\n");
    let vsock_status =
        peripheral.vsock.as_ref().map(|v| escape(&v.status)).unwrap_or(Cow::Borrowed("Unknown"));
    let _ = writeln!(out, "  • Status:            {vsock_status}");
    if let Some(state) = peripheral.vsock.as_ref().and_then(|v| v.driver_state.as_deref()) {
        let _ = writeln!(out, "  • Driver State:      {}", escape(state));
    }
    if let Some(online) = peripheral.vsock.as_ref().and_then(|v| v.online) {
        let _ = writeln!(out, "  • Online:            {online}");
    }
    if let Some(channels) = peripheral.vsock.as_ref().and_then(|v| v.active_channels) {
        let _ = writeln!(out, "  • Active Channels:   {channels}");
    }
    if let Some(details) = peripheral.vsock.as_ref().and_then(|v| v.details.as_deref()) {
        let _ = writeln!(out, "  • Details:           {}", escape(details));
    }
}

fn append_verbose_xhci(
    out: &mut String,
    id: Option<&str>,
    xhci: Option<&XhciHealthReport>,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    out.push_str("► xHCI Host Controller Subsystem\n");
    if let Some(id) = id {
        let _ = writeln!(out, "  • Controller ID:     {}", escape(id));
    }
    let Some(xhci) = xhci else {
        out.push_str("  • Status:            Not bound (or Inspect unavailable)\n");
        return;
    };

    let _ = writeln!(out, "  • Status:            {}", escape(&xhci.status));
    if let Some(version) = xhci.hci_version {
        let _ = writeln!(out, "  • HCI Version:       {}", format_hci_version_full(version));
    }
    if let Some(ports) = xhci.max_ports {
        let _ = writeln!(out, "  • Max Ports:         {ports}");
    }
    if let Some(slots) = xhci.max_device_slots {
        let _ = writeln!(out, "  • Max Device Slots:  {slots}");
    }
    if let Some(intrs) = xhci.max_interrupters {
        let _ = writeln!(out, "  • Max Interrupters:  {intrs}");
    }
    if let Some(addr64) = xhci.has_64_bit_addressing {
        let _ = writeln!(out, "  • 64-bit Addressing: {addr64}");
    }
    if let Some(ctx_bytes) = xhci.context_size_bytes {
        let _ = writeln!(out, "  • Context Size:      {ctx_bytes} bytes");
    }
    if let Some(irqs) = xhci.total_irqs {
        let _ = writeln!(out, "  • Total IRQs:        {irqs}");
    }
    if let Some(trbs) = xhci.total_event_trbs {
        let _ = writeln!(out, "  • Total Event TRBs:  {trbs}");
    }
    if let Some(psc) = xhci.port_status_change_events {
        let _ = writeln!(out, "  • Port Status Chg:   {psc}");
    }
    if let Some(hc) = xhci.host_controller_events {
        let _ = writeln!(out, "  • Host Ctrl Events:  {hc}");
    }

    if let Some(devices) = xhci.devices.as_deref() {
        out.push_str("\n► Attached USB Devices\n");
        if devices.is_empty() {
            out.push_str("  • None detected\n");
        } else {
            for dev in devices {
                out.push_str(&format_slot_device_line("  • ", dev));
            }
        }
    }
}

fn append_verbose_controller(
    out: &mut String,
    controller: &ControllerHealthReport,
    escape: &impl Fn(&str) -> Cow<'_, str>,
) {
    let id = controller.id.as_deref();
    match &controller.details {
        ControllerDetailsReport::Peripheral(peripheral) => {
            append_verbose_peripheral(out, id, peripheral, escape);
        }
        ControllerDetailsReport::Xhci(xhci) => {
            append_verbose_xhci(out, id, Some(xhci), escape);
        }
        ControllerDetailsReport::Unknown => {
            out.push_str("► USB Controller Subsystem\n");
            if let Some(id) = id {
                let _ = writeln!(out, "  • Controller ID:     {}", escape(id));
            }
            out.push_str("  • Status:            Unknown controller type\n");
        }
    }
}

/// Formats a [`UsbHealthReport`] as a verbose human-readable report without escaping.
pub fn format_verbose(report: &UsbHealthReport) -> String {
    format_verbose_with(report, no_escape)
}

/// Formats a [`UsbHealthReport`] as a verbose human-readable report, escaping all
/// target-sourced strings through `escape`.
pub fn format_verbose_with(
    report: &UsbHealthReport,
    escape: impl Fn(&str) -> Cow<'_, str>,
) -> String {
    let mut out = String::new();
    out.push_str("======================= USB HEALTH REPORT (VERBOSE) ========================\n");

    let ports = report.ports.as_slice();
    let controllers = report.controllers.as_slice();
    let has_peripheral =
        controllers.iter().any(|c| matches!(c.details, ControllerDetailsReport::Peripheral(_)));
    let has_xhci =
        controllers.iter().any(|c| matches!(c.details, ControllerDetailsReport::Xhci(_)));
    let any_host_port = ports.iter().any(|p| p.data_role.as_deref() == Some("Host"));
    let mut claimed = vec![false; controllers.len()];
    let mut need_section_gap = false;

    match ports {
        [] => {
            if controllers.len() <= 1 {
                out.push_str("► Cable & Physical Layer\n");
                let cable_desc =
                    if has_xhci && !has_peripheral { "N/A (no role provider)" } else { "Unknown" };
                let _ = writeln!(out, "  • Connection:        {cable_desc}");
                need_section_gap = true;
            }
        }
        [port] if port.id.is_none() => {
            out.push_str("► Cable & Physical Layer\n");
            if let Some(cable_desc) = format_port_cable_status(port) {
                let _ = writeln!(out, "  • Connection:        {cable_desc}");
            }
            if let Some(role) = port.data_role.as_deref() {
                let _ = writeln!(out, "  • Data Role:         {}", escape(role));
            }
            if let Some(ctrl_id) = port.active_controller_id.as_deref() {
                let _ = writeln!(out, "  • Active Controller: {}", escape(ctrl_id));
            }
            need_section_gap = true;
        }
        _ => {
            for (idx, port) in ports.iter().enumerate() {
                if need_section_gap {
                    out.push('\n');
                }
                let label = match port.id.as_deref() {
                    Some(id) => escape(id),
                    None => Cow::Owned(format!("#{idx}")),
                };
                let _ = writeln!(out, "► Port {label}");
                if let Some(cable_desc) = format_port_cable_status(port) {
                    let _ = writeln!(out, "  • Connection:        {cable_desc}");
                }
                if let Some(role) = port.data_role.as_deref() {
                    let _ = writeln!(out, "  • Data Role:         {}", escape(role));
                }
                if let Some(ctrl_id) = port.active_controller_id.as_deref() {
                    let _ = writeln!(out, "  • Active Controller: {}", escape(ctrl_id));
                }
                if let Some(ctrl_idx) = find_matching_controller_index(
                    port.active_controller_id.as_deref(),
                    controllers,
                    &claimed,
                ) {
                    claimed[ctrl_idx] = true;
                    out.push('\n');
                    append_verbose_controller(&mut out, &controllers[ctrl_idx], &escape);
                }
                need_section_gap = true;
            }
        }
    }

    if controllers.is_empty() {
        if need_section_gap {
            out.push('\n');
        }
        if any_host_port {
            append_verbose_xhci(&mut out, None, None, &escape);
        } else {
            out.push_str("► USB Controller Subsystem\n");
            out.push_str("  • Status:            No active controller\n");
        }
    } else {
        for (idx, controller) in controllers.iter().enumerate() {
            if claimed[idx] {
                continue;
            }
            if need_section_gap {
                out.push('\n');
            }
            append_verbose_controller(&mut out, controller, &escape);
            need_section_gap = true;
        }
        if any_host_port && !has_xhci {
            if need_section_gap {
                out.push('\n');
            }
            append_verbose_xhci(&mut out, None, None, &escape);
        }
    }

    out.push_str("\n============================================================================");
    out
}

/// Returns `true` if `report` can benefit from Inspect enrichment (missing single-port
/// `data_role` fallback or unpopulated peripheral function telemetry).
pub fn report_needs_inspect_enrichment(report: &UsbHealthReport) -> bool {
    let peripheral_count = report
        .controllers
        .iter()
        .filter(|c| matches!(c.details, ControllerDetailsReport::Peripheral(_)))
        .count();
    (report.ports.len() <= 1 && report.ports.first().and_then(|p| p.data_role.as_deref()).is_none())
        || (peripheral_count == 1
            && report.controllers.iter().any(|c| match &c.details {
                ControllerDetailsReport::Peripheral(p) => {
                    p.adb.is_some() || p.cdc_ethernet.is_some() || p.vsock.is_some()
                }
                _ => false,
            }))
}

fn find_inspect_property_recursive<T, F>(node: &serde_json::Value, predicate: &F) -> Option<T>
where
    F: Fn(&str, &serde_json::Value) -> Option<T>,
{
    match node {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if let Some(res) = predicate(k, v) {
                    return Some(res);
                }
                if let Some(res) = find_inspect_property_recursive(v, predicate) {
                    return Some(res);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(res) = find_inspect_property_recursive(item, predicate) {
                    return Some(res);
                }
            }
            None
        }
        _ => None,
    }
}

/// Enriches a [`UsbHealthReport`] in-place with secondary telemetry from Inspect JSON
/// snapshots (single-port `core/usb-policy` `current_role` fallback and per-function
/// CDC Ethernet MAC/online, ADB state/online, and VSOCK state/online/channels).
pub fn enrich_report_with_inspect(
    report: &mut UsbHealthReport,
    inspect_items: &[serde_json::Value],
) {
    let has_live_peripheral_controller = report.controllers.iter().any(|c| match &c.details {
        ControllerDetailsReport::Peripheral(p) => {
            p.controller_state != "Unknown" || p.address.is_some()
        }
        _ => false,
    });
    let peripheral_count = report
        .controllers
        .iter()
        .filter(|c| matches!(c.details, ControllerDetailsReport::Peripheral(_)))
        .count();

    for item in inspect_items {
        let moniker = item.pointer("/moniker").and_then(|m| m.as_str()).unwrap_or("");
        let payload = item.pointer("/payload").unwrap_or(item);

        if report.ports.len() <= 1
            && report.ports.first().and_then(|p| p.data_role.as_deref()).is_none()
            && moniker == "core/usb-policy"
            && let Some(role) =
                payload.pointer("/root/policy_state/current_role").and_then(|r| r.as_str())
            && matches!(role, "Host" | "Device" | "None" | "Unknown")
            && (role == "Device" || !has_live_peripheral_controller)
        {
            if let Some(port) = report.ports.first_mut() {
                port.data_role = Some(role.to_string());
            } else {
                report.ports.push(PortHealthReport {
                    data_role: Some(role.to_string()),
                    ..Default::default()
                });
            }
        }

        if peripheral_count != 1 {
            continue;
        }
        let Some(peripheral) = report.controllers.iter_mut().find_map(|c| match &mut c.details {
            ControllerDetailsReport::Peripheral(p) => Some(p),
            _ => None,
        }) else {
            continue;
        };

        if (moniker.contains("cdc") || moniker.contains("ethernet"))
            && let Some(cdc) = peripheral.cdc_ethernet.as_mut()
        {
            if cdc.mac_address.is_none()
                && let Some(mac) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "mac_address").then(|| v.as_str().map(str::to_string)).flatten()
                })
            {
                cdc.mac_address = Some(mac);
            }
            if cdc.online.is_none()
                && let Some(online) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "online").then(|| v.as_bool()).flatten()
                })
            {
                cdc.online = Some(online);
            }
        }

        if moniker.contains("adb")
            && let Some(adb) = peripheral.adb.as_mut()
        {
            if adb.online.is_none()
                && let Some(online) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "online").then(|| v.as_bool()).flatten()
                })
            {
                adb.online = Some(online);
            }
            if adb.driver_state.is_none()
                && let Some(state) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "state" || k == "driver_state")
                        .then(|| v.as_str().map(str::to_string))
                        .flatten()
                })
            {
                adb.driver_state = Some(state);
            }
        }

        if moniker.contains("vsock")
            && let Some(vsock) = peripheral.vsock.as_mut()
        {
            if vsock.online.is_none()
                && let Some(online) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "online").then(|| v.as_bool()).flatten()
                })
            {
                vsock.online = Some(online);
            }
            if vsock.driver_state.is_none()
                && let Some(state) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "state" || k == "driver_state")
                        .then(|| v.as_str().map(str::to_string))
                        .flatten()
                })
            {
                vsock.driver_state = Some(state);
            }
            if vsock.active_channels.is_none()
                && let Some(channels) = find_inspect_property_recursive(payload, &|k, v| {
                    (k == "active_channels" || k == "channels")
                        .then(|| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                        .flatten()
                })
            {
                vsock.active_channels = Some(channels);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_port(cable_status: Option<&str>, data_role: Option<&str>) -> Vec<PortHealthReport> {
        if cable_status.is_none() && data_role.is_none() {
            return Vec::new();
        }
        vec![PortHealthReport {
            id: None,
            cable_status: cable_status.map(str::to_string),
            data_role: data_role.map(str::to_string),
            active_controller_id: None,
        }]
    }

    fn peripheral_ctrl(
        id: Option<&str>,
        peripheral: PeripheralHealthReport,
    ) -> ControllerHealthReport {
        ControllerHealthReport {
            id: id.map(str::to_string),
            details: ControllerDetailsReport::Peripheral(Box::new(peripheral)),
        }
    }

    fn xhci_ctrl(id: Option<&str>, xhci: XhciHealthReport) -> ControllerHealthReport {
        ControllerHealthReport {
            id: id.map(str::to_string),
            details: ControllerDetailsReport::Xhci(Box::new(xhci)),
        }
    }

    fn make_sub(status: &str, details: Option<&str>) -> SubsystemHealthReport {
        SubsystemHealthReport {
            status: status.to_string(),
            details: details.map(str::to_string),
            mac_address: None,
            online: None,
            driver_state: None,
            active_channels: None,
        }
    }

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
    fn test_format_dashboard_and_verbose_configured_peripheral() {
        let report = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Device")),
            controllers: vec![peripheral_ctrl(
                None,
                PeripheralHealthReport {
                    controller_state: "Configured".to_string(),
                    address: Some(22),
                    adb: Some(SubsystemHealthReport {
                        driver_state: Some("Online".to_string()),
                        online: Some(true),
                        ..make_sub("Connected", Some("Active and connected"))
                    }),
                    cdc_ethernet: Some(SubsystemHealthReport {
                        mac_address: Some("02:00:00:00:00:01".to_string()),
                        online: Some(true),
                        ..make_sub("Connected", Some("Active and connected"))
                    }),
                    vsock: Some(SubsystemHealthReport {
                        driver_state: Some("Configured".to_string()),
                        online: Some(true),
                        active_channels: Some(2),
                        ..make_sub("Connected", Some("Active and connected"))
                    }),
                },
            )],
        };

        let dash = format_dashboard(&report);
        assert!(dash.contains("  Cable:            Connected (VBUS present)\n"));
        assert!(dash.contains("  Data Role:        Device\n"));
        assert!(dash.contains("  USB Peripheral:   Configured (Address: 22)\n"));
        assert!(dash.contains("    ADB:            Active and connected (State: Online)\n"));
        assert!(
            dash.contains("    CDC Ethernet:   Active and connected (MAC: 02:00:00:00:00:01)\n")
        );
        assert!(dash.contains("    VSOCK:          Active and connected (Channels: 2)\n"));
        assert!(!dash.contains("[CONNECTED]"));

        let verb = format_verbose(&report);
        assert!(verb.contains("► Cable & Physical Layer\n"));
        assert!(verb.contains("  • Connection:        Connected (VBUS present)\n"));
        assert!(verb.contains("  • Data Role:         Device\n"));
        assert!(verb.contains("► USB Peripheral Controller Subsystem\n"));
        assert!(verb.contains("  • Device State:      Configured\n"));
        assert!(verb.contains("  • Device Address:    22\n"));
        assert!(verb.contains("► CDC Ethernet Subsystem\n"));
        assert!(verb.contains("  • MAC Address:       02:00:00:00:00:01\n"));
        assert!(verb.contains("  • Active Channels:   2\n"));
    }

    #[test]
    fn test_format_dashboard_and_verbose_empty_and_error() {
        let empty = UsbHealthReport::default();
        let dash = format_dashboard(&empty);
        assert!(dash.contains("  Cable:            Unknown\n"));
        assert!(dash.contains("  USB Controller:   No active controller\n"));
        assert!(!dash.contains("ADB:"));

        let verb = format_verbose(&empty);
        assert!(verb.contains("  • Connection:        Unknown\n"));
        assert!(
            verb.contains(
                "► USB Controller Subsystem\n  • Status:            No active controller\n"
            )
        );

        let err_report = UsbHealthReport {
            ports: single_port(Some("Connected"), None),
            controllers: vec![peripheral_ctrl(
                None,
                PeripheralHealthReport {
                    controller_state: "Unknown".to_string(),
                    address: None,
                    adb: Some(make_sub("Disabled", Some("Not configured"))),
                    cdc_ethernet: Some(make_sub("Error", Some("Error reading link"))),
                    vsock: Some(make_sub("Error", Some("Endpoint error"))),
                },
            )],
        };
        let err_dash = format_dashboard(&err_report);
        assert!(err_dash.contains("    ADB:            Not configured\n"));
        assert!(err_dash.contains("    CDC Ethernet:   Error reading link\n"));
        assert!(err_dash.contains("    VSOCK:          Error: Endpoint error\n"));

        let err_verb = format_verbose(&err_report);
        assert!(err_verb.contains("  • Device Address:    None\n"));
    }

    #[test]
    fn test_format_host_mode_none_role_and_dual_controller() {
        let host_report = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Host")),
            controllers: vec![xhci_ctrl(
                None,
                XhciHealthReport {
                    status: "Connected".to_string(),
                    hci_version: Some(0x0110),
                    max_ports: Some(2),
                    max_device_slots: Some(32),
                    max_interrupters: Some(1),
                    has_64_bit_addressing: Some(true),
                    context_size_bytes: Some(64),
                    total_irqs: Some(42),
                    total_event_trbs: Some(100),
                    port_status_change_events: Some(2),
                    host_controller_events: Some(1),
                    devices: Some(vec![
                        XhciDeviceReport {
                            slot_id: Some(1),
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x4ee7),
                        },
                        XhciDeviceReport { slot_id: None, vendor_id: None, product_id: None },
                    ]),
                },
            )],
        };
        let dash = format_dashboard(&host_report);
        assert!(dash.contains("  Cable:            Connected (Host mode)\n"));
        assert!(dash.contains(
            "  xHCI Host:        xHCI 1.10, 2 ports, 32 slots, 2 device(s) (IRQs: 42, TRBs: 100, HC events: 1)\n"
        ));
        assert!(dash.contains(
            "    Attached USB Devices:\n      Slot 1: 18d1:4ee7\n      Slot ?: ????:????\n"
        ));
        assert!(!dash.contains("USB Peripheral:"));

        let verb = format_verbose(&host_report);
        assert!(verb.contains("  • HCI Version:       0x0110 (xHCI 1.10)\n"));
        assert!(verb.contains("► Attached USB Devices\n  • Slot 1: 18d1:4ee7\n"));

        // Verbose xHCI with an explicitly empty devices list prints "None detected".
        let empty_devices = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Host")),
            controllers: vec![xhci_ctrl(
                None,
                XhciHealthReport {
                    status: "Connected".to_string(),
                    hci_version: None,
                    max_ports: None,
                    max_device_slots: None,
                    max_interrupters: None,
                    has_64_bit_addressing: None,
                    context_size_bytes: None,
                    total_irqs: None,
                    total_event_trbs: None,
                    port_status_change_events: None,
                    host_controller_events: None,
                    devices: Some(vec![]),
                },
            )],
        };
        assert!(
            format_verbose(&empty_devices).contains("► Attached USB Devices\n  • None detected\n")
        );

        let unbound_host = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Host")),
            controllers: Vec::new(),
        };
        assert!(
            format_dashboard(&unbound_host)
                .contains("  xHCI Host:        Not bound (or Inspect unavailable)\n")
        );
        assert!(
            format_verbose(&unbound_host)
                .contains("  • Status:            Not bound (or Inspect unavailable)\n")
        );

        let idle = UsbHealthReport {
            ports: single_port(Some("Disconnected"), Some("None")),
            controllers: Vec::new(),
        };
        assert!(format_dashboard(&idle).contains("  USB Controller:   No active controller\n"));

        // DataRole::None with an active xHCI controller omits the contradictory
        // "No active controller" line in both dashboard and verbose reports.
        let none_with_xhci = UsbHealthReport {
            ports: single_port(Some("Disconnected"), Some("None")),
            controllers: vec![xhci_ctrl(
                None,
                XhciHealthReport {
                    status: "Connected".to_string(),
                    hci_version: None,
                    max_ports: None,
                    max_device_slots: None,
                    max_interrupters: None,
                    has_64_bit_addressing: None,
                    context_size_bytes: None,
                    total_irqs: None,
                    total_event_trbs: None,
                    port_status_change_events: None,
                    host_controller_events: None,
                    devices: None,
                },
            )],
        };
        let none_with_xhci_dash = format_dashboard(&none_with_xhci);
        assert!(none_with_xhci_dash.contains("  xHCI Host:        Active\n"));
        assert!(!none_with_xhci_dash.contains("No active controller"));
        let none_with_xhci_verb = format_verbose(&none_with_xhci);
        assert!(none_with_xhci_verb.contains("\n\n► xHCI Host Controller Subsystem\n"));
        assert!(!none_with_xhci_verb.contains("No active controller"));

        // Multi-controller boards without port telemetry omit the synthetic top-level Cable row.
        let dual = UsbHealthReport {
            ports: Vec::new(),
            controllers: vec![
                peripheral_ctrl(
                    None,
                    PeripheralHealthReport {
                        controller_state: "Unknown".to_string(),
                        address: None,
                        adb: Some(make_sub("Disconnected", Some("Cable disconnected"))),
                        cdc_ethernet: None,
                        vsock: None,
                    },
                ),
                xhci_ctrl(
                    Some("bootstrap/boot-drivers:xhci"),
                    XhciHealthReport {
                        status: "Connected".to_string(),
                        hci_version: Some(0x0100),
                        max_ports: Some(4),
                        max_device_slots: None,
                        max_interrupters: None,
                        has_64_bit_addressing: None,
                        context_size_bytes: None,
                        total_irqs: None,
                        total_event_trbs: None,
                        port_status_change_events: None,
                        host_controller_events: None,
                        devices: None,
                    },
                ),
            ],
        };
        let dual_dash = format_dashboard(&dual);
        assert!(!dual_dash.contains("Cable:"));
        assert!(dual_dash.contains("  USB Peripheral:   Unknown (Address: None)\n"));
        assert!(dual_dash.contains("    ADB:            Cable disconnected\n"));
        assert!(
            dual_dash.contains(
                "\n  xHCI Host:        xHCI 1.00, 4 ports [bootstrap/boot-drivers:xhci]\n"
            )
        );
        let dual_verb = format_verbose(&dual);
        assert!(!dual_verb.contains("► Cable & Physical Layer"));
        assert!(dual_verb.contains("► USB Peripheral Controller Subsystem\n"));
        assert!(dual_verb.contains("\n\n► xHCI Host Controller Subsystem\n"));
        assert!(dual_verb.contains("  • Controller ID:     bootstrap/boot-drivers:xhci\n"));

        let host_only = UsbHealthReport {
            ports: Vec::new(),
            controllers: vec![xhci_ctrl(
                None,
                XhciHealthReport {
                    status: "Connected".to_string(),
                    hci_version: None,
                    max_ports: None,
                    max_device_slots: None,
                    max_interrupters: None,
                    has_64_bit_addressing: None,
                    context_size_bytes: None,
                    total_irqs: None,
                    total_event_trbs: None,
                    port_status_change_events: None,
                    host_controller_events: None,
                    devices: None,
                },
            )],
        };
        let host_only_dash = format_dashboard(&host_only);
        assert!(host_only_dash.contains("  Cable:            N/A (no role provider)\n"));
        assert!(host_only_dash.contains("  xHCI Host:        Active\n"));
        assert_eq!(format_hci_version_full(0xffff), "0xffff (invalid BCD)");
    }

    #[test]
    fn test_format_multi_port_and_fixed_host_port() {
        let report = UsbHealthReport {
            ports: vec![
                PortHealthReport {
                    id: Some("usb-a".to_string()),
                    cable_status: None,
                    data_role: Some("Host".to_string()),
                    active_controller_id: Some("xhci-0".to_string()),
                },
                PortHealthReport {
                    id: Some("usb-c".to_string()),
                    cable_status: Some("Connected".to_string()),
                    data_role: Some("Device".to_string()),
                    active_controller_id: Some("peripheral".to_string()),
                },
            ],
            controllers: vec![
                xhci_ctrl(
                    Some("xhci-0"),
                    XhciHealthReport {
                        status: "Connected".to_string(),
                        hci_version: Some(0x0110),
                        max_ports: Some(3),
                        max_device_slots: None,
                        max_interrupters: None,
                        has_64_bit_addressing: None,
                        context_size_bytes: None,
                        total_irqs: None,
                        total_event_trbs: None,
                        port_status_change_events: None,
                        host_controller_events: None,
                        devices: None,
                    },
                ),
                peripheral_ctrl(
                    Some("peripheral"),
                    PeripheralHealthReport {
                        controller_state: "Configured".to_string(),
                        address: Some(12),
                        adb: None,
                        cdc_ethernet: None,
                        vsock: None,
                    },
                ),
                ControllerHealthReport {
                    id: Some("future-ctrl".to_string()),
                    details: ControllerDetailsReport::Unknown,
                },
            ],
        };

        let dash = format_dashboard(&report);
        assert!(dash.contains(
            "Port usb-a:\n  Data Role:        Host\n  xHCI Host:        xHCI 1.10, 3 ports [xhci-0]\n"
        ));
        assert!(dash.contains(
            "\nPort usb-c:\n  Cable:            Connected (VBUS present)\n  Data Role:        Device\n  USB Peripheral:   Configured (Address: 12) [peripheral]\n"
        ));
        assert!(dash.contains(
            "\nUnlinked Controllers:\n  USB Controller:   Unknown controller type [future-ctrl]\n"
        ));

        let verb = format_verbose(&report);
        assert!(verb.contains(
            "► Port usb-a\n  • Data Role:         Host\n  • Active Controller: xhci-0\n"
        ));
        assert!(verb.contains(
            "► Port usb-c\n  • Connection:        Connected (VBUS present)\n  • Data Role:         Device\n"
        ));

        // Non-host ports with missing cable_status must still report Unknown.
        let unknown_device_cable = UsbHealthReport {
            ports: vec![PortHealthReport {
                id: Some("usb-c".to_string()),
                cable_status: None,
                data_role: Some("Device".to_string()),
                active_controller_id: None,
            }],
            controllers: Vec::new(),
        };
        assert!(format_dashboard(&unknown_device_cable).contains("  Cable:            Unknown\n"));
        assert!(format_verbose(&unknown_device_cable).contains("  • Connection:        Unknown\n"));
    }

    #[test]
    fn test_format_with_escaper_blocks_control_chars_and_keeps_utf8() {
        let report = UsbHealthReport {
            ports: vec![
                PortHealthReport {
                    id: Some("usb-\x1b[31mred\r\n\x7f\u{009b}é".to_string()),
                    cable_status: Some("Connected".to_string()),
                    data_role: Some("Device\x1b[1m".to_string()),
                    // Unmatched controller ID so dashboard `Active Ctrl:` row is rendered.
                    active_controller_id: Some("unlinked\x1b]0;title\x07".to_string()),
                },
                PortHealthReport {
                    id: Some("usb-host".to_string()),
                    cable_status: None,
                    data_role: Some("Host".to_string()),
                    active_controller_id: Some("xhci-bad".to_string()),
                },
            ],
            controllers: vec![
                peripheral_ctrl(
                    Some("ctrl\x1b]0;title\x07"),
                    PeripheralHealthReport {
                        controller_state: "Configured\x1b[2J".to_string(),
                        address: Some(5),
                        adb: Some(SubsystemHealthReport {
                            driver_state: Some("Online\r\nFAKE".to_string()),
                            ..make_sub("Error", Some("Bad\x1b[31mdetail"))
                        }),
                        cdc_ethernet: Some(SubsystemHealthReport {
                            mac_address: Some("02:00\x7f".to_string()),
                            ..make_sub("Connected", Some("Link\u{009b}Up"))
                        }),
                        vsock: None,
                    },
                ),
                xhci_ctrl(
                    Some("xhci-bad"),
                    XhciHealthReport {
                        status: "Error\x1b[31m\nspoof".to_string(),
                        hci_version: None,
                        max_ports: None,
                        max_device_slots: None,
                        max_interrupters: None,
                        has_64_bit_addressing: None,
                        context_size_bytes: None,
                        total_irqs: None,
                        total_event_trbs: None,
                        port_status_change_events: None,
                        host_controller_events: None,
                        devices: None,
                    },
                ),
            ],
        };

        let dash = format_dashboard_with(&report, escape_ctrl);
        assert!(!dash.contains('\x1b'));
        assert!(!dash.contains('\r'));
        assert!(!dash.contains('\x7f'));
        assert!(!dash.contains('\u{009b}'));
        assert!(!dash.contains('\x07'));
        assert!(dash.contains("é"));
        assert!(dash.contains(r"Data Role:        Device\u{1b}[1m"));
        assert!(dash.contains(r"Active Ctrl:      unlinked\u{1b}]0;title\u{7}"));
        assert!(dash.contains(r"xHCI Host:        Error\u{1b}[31m\nspoof [xhci-bad]"));
        assert!(dash.contains(r"Error: Bad\u{1b}[31mdetail"));
        assert!(dash.contains(r"Online\r\nFAKE"));

        let verb = format_verbose_with(&report, escape_ctrl);
        assert!(!verb.contains('\x1b'));
        assert!(!verb.contains('\r'));
        assert!(!verb.contains('\x7f'));
        assert!(!verb.contains('\u{009b}'));
        assert!(!verb.contains('\x07'));
        assert!(verb.contains("é"));
        assert!(verb.contains(r"Data Role:         Device\u{1b}[1m"));
        assert!(verb.contains(r"Status:            Error\u{1b}[31m\nspoof"));
    }

    #[test]
    fn test_enrich_report_with_inspect_and_role_allowlist() {
        // Non-allowlisted values ("Unavailable", arbitrary/escaped strings) and spoofed monikers
        // must be rejected before valid `core/usb-policy` values are accepted.
        let rejected_role_items = vec![
            serde_json::json!({
                "moniker": "core/fake-usb-policy",
                "payload": { "root": { "policy_state": { "current_role": "Host" } } }
            }),
            serde_json::json!({
                "moniker": "core/usb-policy",
                "payload": { "root": { "policy_state": { "current_role": "Unavailable" } } }
            }),
            serde_json::json!({
                "moniker": "core/usb-policy",
                "payload": { "root": { "policy_state": { "current_role": "\x1b[31mEvil" } } }
            }),
        ];
        let mut rejected_report = UsbHealthReport::default();
        enrich_report_with_inspect(&mut rejected_report, &rejected_role_items);
        assert!(rejected_report.ports.is_empty());

        let inspect_items = vec![
            serde_json::json!({
                "moniker": "core/usb-policy",
                "payload": { "root": { "policy_state": { "current_role": "Host" } } }
            }),
            serde_json::json!({
                "moniker": "bootstrap/boot-drivers:usb-cdc-function",
                "payload": { "root": { "mac_address": "02:00:00:00:00:01", "online": true } }
            }),
            serde_json::json!({
                "moniker": "bootstrap/boot-drivers:usb-adb-function",
                "payload": { "root": { "driver_state": "Online", "online": true } }
            }),
            serde_json::json!({
                "moniker": "bootstrap/boot-drivers:vsock-usb",
                "payload": {
                    "root": {
                        "state": "Configured",
                        "online": true,
                        "active_channels": 3u64
                    }
                }
            }),
        ];

        let mut host_fallback = UsbHealthReport::default();
        assert!(report_needs_inspect_enrichment(&host_fallback));
        enrich_report_with_inspect(&mut host_fallback, &inspect_items);
        assert_eq!(host_fallback.ports.len(), 1);
        assert_eq!(host_fallback.ports[0].data_role.as_deref(), Some("Host"));

        let mut peripheral_report = UsbHealthReport {
            ports: single_port(Some("Connected"), None),
            controllers: vec![peripheral_ctrl(
                None,
                PeripheralHealthReport {
                    controller_state: "Configured".to_string(),
                    address: Some(22),
                    adb: Some(make_sub("Connected", Some("Active"))),
                    cdc_ethernet: Some(make_sub("Connected", Some("Active"))),
                    vsock: Some(make_sub("Connected", Some("Active"))),
                },
            )],
        };
        assert!(report_needs_inspect_enrichment(&peripheral_report));
        enrich_report_with_inspect(&mut peripheral_report, &inspect_items);
        // Live peripheral controller prevents stale Host Inspect fallback.
        assert_eq!(peripheral_report.ports[0].data_role, None);
        let ControllerDetailsReport::Peripheral(p) = &peripheral_report.controllers[0].details
        else {
            panic!("expected peripheral");
        };
        let cdc = p.cdc_ethernet.as_ref().unwrap();
        assert_eq!(cdc.mac_address.as_deref(), Some("02:00:00:00:00:01"));
        assert_eq!(cdc.online, Some(true));
        let adb = p.adb.as_ref().unwrap();
        assert_eq!(adb.driver_state.as_deref(), Some("Online"));
        assert_eq!(adb.online, Some(true));
        let vsock = p.vsock.as_ref().unwrap();
        assert_eq!(vsock.driver_state.as_deref(), Some("Configured"));
        assert_eq!(vsock.online, Some(true));
        assert_eq!(vsock.active_channels, Some(3));

        // active_channels overflowing u32::MAX must be ignored cleanly.
        let overflow_vsock_items = vec![serde_json::json!({
            "moniker": "bootstrap/boot-drivers:vsock-usb",
            "payload": { "root": { "active_channels": (u32::MAX as u64) + 1 } }
        })];
        let mut overflow_report = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Device")),
            controllers: vec![peripheral_ctrl(
                None,
                PeripheralHealthReport {
                    controller_state: "Configured".to_string(),
                    address: Some(1),
                    adb: None,
                    cdc_ethernet: None,
                    vsock: Some(make_sub("Connected", Some("Active"))),
                },
            )],
        };
        enrich_report_with_inspect(&mut overflow_report, &overflow_vsock_items);
        let ControllerDetailsReport::Peripheral(op) = &overflow_report.controllers[0].details
        else {
            panic!("expected peripheral");
        };
        assert_eq!(op.vsock.as_ref().unwrap().active_channels, None);

        let multi_port = UsbHealthReport {
            ports: vec![
                PortHealthReport {
                    id: Some("usb-a".to_string()),
                    cable_status: None,
                    data_role: Some("Host".to_string()),
                    active_controller_id: None,
                },
                PortHealthReport {
                    id: Some("usb-c".to_string()),
                    cable_status: Some("Disconnected".to_string()),
                    data_role: Some("None".to_string()),
                    active_controller_id: None,
                },
            ],
            controllers: Vec::new(),
        };
        assert!(!report_needs_inspect_enrichment(&multi_port));
    }

    #[test]
    fn test_usb_health_report_json_round_trip() {
        let report = UsbHealthReport {
            ports: single_port(Some("Connected"), Some("Host")),
            controllers: vec![
                peripheral_ctrl(
                    Some("peripheral"),
                    PeripheralHealthReport {
                        controller_state: "Configured".to_string(),
                        address: Some(12),
                        adb: Some(make_sub("Connected", Some("Active"))),
                        cdc_ethernet: None,
                        vsock: None,
                    },
                ),
                xhci_ctrl(
                    Some("xhci-0"),
                    XhciHealthReport {
                        status: "Connected".to_string(),
                        hci_version: Some(0x0110),
                        max_ports: Some(2),
                        max_device_slots: None,
                        max_interrupters: None,
                        has_64_bit_addressing: None,
                        context_size_bytes: None,
                        total_irqs: None,
                        total_event_trbs: None,
                        port_status_change_events: None,
                        host_controller_events: None,
                        devices: Some(vec![]),
                    },
                ),
                ControllerHealthReport {
                    id: Some("future-ctrl".to_string()),
                    details: ControllerDetailsReport::Unknown,
                },
            ],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            json.contains(r#""type":"peripheral","controller_state":"Configured","address":12"#)
        );
        assert!(json.contains(r#""devices":[]"#));
        assert!(json.contains(r#""id":"future-ctrl","type":"unknown""#));
        let round_trip: UsbHealthReport = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip, report);

        assert_eq!(serde_json::to_string(&UsbHealthReport::default()).unwrap(), "{}");
    }

    #[test]
    fn test_device_state_to_str_all_variants() {
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::NotAttached)), "Not Attached");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Attached)), "Attached");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Powered)), "Powered");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Default)), "Default");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Address)), "Address");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Configured)), "Configured");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Suspended)), "Suspended");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::unknown())), "Unknown");
        assert_eq!(device_state_to_str(None), "Unknown");
    }

    #[test]
    fn test_health_report_from_fidl_maps_ports_controllers_and_unknowns() {
        assert_eq!(
            health_report_from_fidl(&usb_policy::HealthReport::default()),
            UsbHealthReport::default()
        );

        let fidl_report = usb_policy::HealthReport {
            ports: Some(vec![
                usb_policy::PortHealth {
                    id: Some("typec-0".to_string()),
                    cable_status: Some(usb_policy::CableStatus::Connected),
                    data_role: Some(fconnector::DataRole::Device),
                    active_controller_id: Some("dwc3-0".to_string()),
                    ..Default::default()
                },
                usb_policy::PortHealth {
                    id: Some("typec-1".to_string()),
                    cable_status: Some(usb_policy::CableStatus::Disconnected),
                    data_role: Some(fconnector::DataRole::Host),
                    active_controller_id: Some("xhci-0".to_string()),
                    ..Default::default()
                },
                usb_policy::PortHealth {
                    id: Some("typec-2".to_string()),
                    cable_status: Some(usb_policy::CableStatus::unknown()),
                    data_role: Some(fconnector::DataRole::None),
                    active_controller_id: None,
                    ..Default::default()
                },
                usb_policy::PortHealth {
                    id: Some("typec-3".to_string()),
                    cable_status: None,
                    data_role: Some(fconnector::DataRole::unknown()),
                    active_controller_id: None,
                    ..Default::default()
                },
            ]),
            controllers: Some(vec![
                usb_policy::ControllerHealth {
                    id: Some("dwc3-0".to_string()),
                    details: Some(usb_policy::ControllerDetails::Peripheral(
                        usb_policy::PeripheralHealth {
                            state: Some(fpolicy::DeviceState::Configured),
                            address: Some(12),
                            adb: Some(usb_policy::AdbHealth {
                                status: Some(usb_policy::FunctionStatus::Connected),
                                details: Some("Active".to_string()),
                                driver_state: Some("Online".to_string()),
                                online: Some(true),
                                ..Default::default()
                            }),
                            cdc_ethernet: Some(usb_policy::CdcEthernetHealth {
                                status: Some(usb_policy::FunctionStatus::Disabled),
                                details: Some("Not configured".to_string()),
                                online: Some(false),
                                ..Default::default()
                            }),
                            vsock: Some(usb_policy::VsockHealth {
                                status: Some(usb_policy::FunctionStatus::Error),
                                details: Some("Endpoint error".to_string()),
                                driver_state: Some("Stopped".to_string()),
                                online: Some(false),
                                active_channels: Some(3),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                },
                usb_policy::ControllerHealth {
                    id: Some("xhci-0".to_string()),
                    details: Some(usb_policy::ControllerDetails::Xhci(usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Disconnected),
                        hci_version: Some(0x0110),
                        max_ports: Some(4),
                        max_device_slots: Some(32),
                        max_interrupters: Some(2),
                        has_64_bit_addressing: Some(true),
                        context_size_bytes: Some(64),
                        total_irqs: Some(12),
                        total_event_trbs: Some(34),
                        port_status_change_events: Some(1),
                        host_controller_events: Some(0),
                        devices: Some(vec![usb_policy::HostDeviceInfo {
                            slot_id: Some(1),
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x4ee7),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                usb_policy::ControllerHealth {
                    id: Some("xhci-unknown-status".to_string()),
                    details: Some(usb_policy::ControllerDetails::Xhci(usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::unknown()),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                usb_policy::ControllerHealth {
                    id: Some("future-ctrl".to_string()),
                    details: None,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let converted = UsbHealthReport::from(&fidl_report);
        assert_eq!(converted, health_report_from_fidl(&fidl_report));
        assert_eq!(
            converted,
            UsbHealthReport {
                ports: vec![
                    PortHealthReport {
                        id: Some("typec-0".to_string()),
                        cable_status: Some("Connected".to_string()),
                        data_role: Some("Device".to_string()),
                        active_controller_id: Some("dwc3-0".to_string()),
                    },
                    PortHealthReport {
                        id: Some("typec-1".to_string()),
                        cable_status: Some("Disconnected".to_string()),
                        data_role: Some("Host".to_string()),
                        active_controller_id: Some("xhci-0".to_string()),
                    },
                    PortHealthReport {
                        id: Some("typec-2".to_string()),
                        cable_status: Some("Unknown".to_string()),
                        data_role: Some("None".to_string()),
                        active_controller_id: None,
                    },
                    PortHealthReport {
                        id: Some("typec-3".to_string()),
                        cable_status: None,
                        data_role: Some("Unknown".to_string()),
                        active_controller_id: None,
                    },
                ],
                controllers: vec![
                    peripheral_ctrl(
                        Some("dwc3-0"),
                        PeripheralHealthReport {
                            controller_state: "Configured".to_string(),
                            address: Some(12),
                            adb: Some(SubsystemHealthReport {
                                status: "Connected".to_string(),
                                details: Some("Active".to_string()),
                                mac_address: None,
                                online: Some(true),
                                driver_state: Some("Online".to_string()),
                                active_channels: None,
                            }),
                            cdc_ethernet: Some(SubsystemHealthReport {
                                status: "Disabled".to_string(),
                                details: Some("Not configured".to_string()),
                                mac_address: None,
                                online: Some(false),
                                driver_state: None,
                                active_channels: None,
                            }),
                            vsock: Some(SubsystemHealthReport {
                                status: "Error".to_string(),
                                details: Some("Endpoint error".to_string()),
                                mac_address: None,
                                online: Some(false),
                                driver_state: Some("Stopped".to_string()),
                                active_channels: Some(3),
                            }),
                        },
                    ),
                    xhci_ctrl(
                        Some("xhci-0"),
                        XhciHealthReport {
                            status: "Disconnected".to_string(),
                            hci_version: Some(0x0110),
                            max_ports: Some(4),
                            max_device_slots: Some(32),
                            max_interrupters: Some(2),
                            has_64_bit_addressing: Some(true),
                            context_size_bytes: Some(64),
                            total_irqs: Some(12),
                            total_event_trbs: Some(34),
                            port_status_change_events: Some(1),
                            host_controller_events: Some(0),
                            devices: Some(vec![XhciDeviceReport {
                                slot_id: Some(1),
                                vendor_id: Some(0x18d1),
                                product_id: Some(0x4ee7),
                            }]),
                        },
                    ),
                    xhci_ctrl(
                        Some("xhci-unknown-status"),
                        XhciHealthReport {
                            status: "Unknown".to_string(),
                            hci_version: None,
                            max_ports: None,
                            max_device_slots: None,
                            max_interrupters: None,
                            has_64_bit_addressing: None,
                            context_size_bytes: None,
                            total_irqs: None,
                            total_event_trbs: None,
                            port_status_change_events: None,
                            host_controller_events: None,
                            devices: None,
                        },
                    ),
                    ControllerHealthReport {
                        id: Some("future-ctrl".to_string()),
                        details: ControllerDetailsReport::Unknown,
                    },
                ],
            }
        );
    }
}
