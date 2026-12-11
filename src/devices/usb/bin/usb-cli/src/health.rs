// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_connector as fconnector;
use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fidl_fuchsia_usb_policy as usb_policy;
use std::fmt;

struct DisplayableDeviceState(fpolicy::DeviceState);

impl fmt::Display for DisplayableDeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            fpolicy::DeviceState::NotAttached => write!(f, "Not Attached"),
            fpolicy::DeviceState::Attached => write!(f, "Attached"),
            fpolicy::DeviceState::Powered => write!(f, "Powered"),
            fpolicy::DeviceState::Default => write!(f, "Default"),
            fpolicy::DeviceState::Address => write!(f, "Address"),
            fpolicy::DeviceState::Configured => write!(f, "Configured"),
            fpolicy::DeviceState::Suspended => write!(f, "Suspended"),
            _ => write!(f, "Unknown"),
        }
    }
}

fn format_function_status(status: Option<usb_policy::FunctionStatus>) -> &'static str {
    match status {
        Some(usb_policy::FunctionStatus::Connected) => "Connected",
        Some(usb_policy::FunctionStatus::Disconnected) => "Disconnected",
        Some(usb_policy::FunctionStatus::Disabled) => "Disabled",
        Some(usb_policy::FunctionStatus::Error) => "Error",
        Some(_) | None => "Unknown",
    }
}

fn format_function_details(
    status: Option<usb_policy::FunctionStatus>,
    details: Option<&str>,
) -> String {
    let desc = details.unwrap_or("Unknown");
    if status == Some(usb_policy::FunctionStatus::Error)
        && !desc.to_ascii_lowercase().starts_with("error")
    {
        format!("Error: {desc}")
    } else {
        desc.to_string()
    }
}

fn format_data_role(role: fconnector::DataRole) -> &'static str {
    match role {
        fconnector::DataRole::Host => "Host",
        fconnector::DataRole::Device => "Device",
        fconnector::DataRole::None => "None",
        _ => "Unknown",
    }
}

fn format_port_cable_status(port: &usb_policy::PortHealth) -> Option<&'static str> {
    match port.cable_status {
        Some(usb_policy::CableStatus::Connected)
            if port.data_role == Some(fconnector::DataRole::Host) =>
        {
            Some("Connected (Host mode)")
        }
        Some(usb_policy::CableStatus::Connected) => Some("Connected (VBUS present)"),
        Some(usb_policy::CableStatus::Disconnected) => Some("Disconnected"),
        None if port.data_role == Some(fconnector::DataRole::Host) => None,
        Some(_) | None => Some("Unknown"),
    }
}

fn is_valid_bcd_u16(version: u16) -> bool {
    (0..4).all(|i| ((version >> (i * 4)) & 0xF) <= 9)
}

pub(crate) fn format_hci_version_short(version: u16) -> String {
    if is_valid_bcd_u16(version) {
        format!("xHCI {:x}.{:02x}", (version >> 8) & 0xFF, version & 0xFF)
    } else {
        format!("xHCI 0x{version:04x} (invalid BCD)")
    }
}

pub(crate) fn format_hci_version_full(version: u16) -> String {
    if is_valid_bcd_u16(version) {
        format!("0x{version:04x} ({})", format_hci_version_short(version))
    } else {
        format!("0x{version:04x} (invalid BCD)")
    }
}

fn format_slot_device_line(prefix: &str, dev: &usb_policy::HostDeviceInfo) -> String {
    let slot = dev.slot_id.map(|s| s.to_string()).unwrap_or_else(|| "?".to_string());
    let vid = dev.vendor_id.map(|v| format!("{v:04x}")).unwrap_or_else(|| "????".to_string());
    let pid = dev.product_id.map(|p| format!("{p:04x}")).unwrap_or_else(|| "????".to_string());
    format!("{prefix}Slot {slot}: {vid}:{pid}\n")
}

fn format_xhci_summary(xhci: &usb_policy::XhciHealth) -> String {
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
        if xhci.status == Some(usb_policy::FunctionStatus::Connected) {
            "Active".to_string()
        } else {
            format_function_status(xhci.status).to_string()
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
        summary.push_str(&format!(" ({})", counters.join(", ")));
    }
    summary
}

fn format_id_suffix(id: Option<&str>) -> String {
    id.map(|id| format!(" [{id}]")).unwrap_or_default()
}

fn find_matching_controller_index(
    active_controller_id: Option<&str>,
    controllers: &[usb_policy::ControllerHealth],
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
    port: &usb_policy::PortHealth,
    show_active_ctrl: bool,
) {
    if let Some(cable_desc) = format_port_cable_status(port) {
        out.push_str(&format!("{indent}{:<18}{cable_desc}\n", "Cable:"));
    }
    if let Some(role) = port.data_role {
        out.push_str(&format!("{indent}{:<18}{}\n", "Data Role:", format_data_role(role)));
    }
    if show_active_ctrl && let Some(ctrl_id) = port.active_controller_id.as_deref() {
        out.push_str(&format!("{indent}{:<18}{ctrl_id}\n", "Active Ctrl:"));
    }
}

fn append_dashboard_peripheral(
    out: &mut String,
    indent: &str,
    id: Option<&str>,
    peripheral: &usb_policy::PeripheralHealth,
) {
    let ctrl_state_str = peripheral
        .state
        .map(|s| DisplayableDeviceState(s).to_string())
        .unwrap_or_else(|| "Unknown".to_string());
    let addr_str = peripheral.address.map(|a| a.to_string()).unwrap_or_else(|| "None".to_string());
    out.push_str(&format!(
        "{indent}{:<18}{} (Address: {}){}\n",
        "USB Peripheral:",
        ctrl_state_str,
        addr_str,
        format_id_suffix(id)
    ));

    let child_indent = format!("{indent}  ");

    let mut adb_desc = format_function_details(
        peripheral.adb.as_ref().and_then(|a| a.status),
        peripheral.adb.as_ref().and_then(|a| a.details.as_deref()),
    );
    if let Some(state) = peripheral.adb.as_ref().and_then(|a| a.driver_state.as_deref()) {
        adb_desc = format!("{adb_desc} (State: {state})");
    }
    out.push_str(&format!("{child_indent}{:<16}{adb_desc}\n", "ADB:"));

    let cdc_desc = format_function_details(
        peripheral.cdc_ethernet.as_ref().and_then(|c| c.status),
        peripheral.cdc_ethernet.as_ref().and_then(|c| c.details.as_deref()),
    );
    out.push_str(&format!("{child_indent}{:<16}{cdc_desc}\n", "CDC Ethernet:"));

    let mut vsock_desc = format_function_details(
        peripheral.vsock.as_ref().and_then(|v| v.status),
        peripheral.vsock.as_ref().and_then(|v| v.details.as_deref()),
    );
    if let Some(channels) = peripheral.vsock.as_ref().and_then(|v| v.active_channels) {
        vsock_desc = format!("{vsock_desc} (Channels: {channels})");
    } else if let Some(state) = peripheral.vsock.as_ref().and_then(|v| v.driver_state.as_deref()) {
        vsock_desc = format!("{vsock_desc} (State: {state})");
    }
    out.push_str(&format!("{child_indent}{:<16}{vsock_desc}\n", "VSOCK:"));
}

fn append_dashboard_xhci(
    out: &mut String,
    indent: &str,
    id: Option<&str>,
    xhci: &usb_policy::XhciHealth,
) {
    out.push_str(&format!(
        "{indent}{:<18}{}{}\n",
        "xHCI Host:",
        format_xhci_summary(xhci),
        format_id_suffix(id)
    ));
    if let Some(devices) = xhci.devices.as_deref()
        && !devices.is_empty()
    {
        out.push_str(&format!("{indent}  Attached USB Devices:\n"));
        let slot_prefix = format!("{indent}    ");
        for dev in devices {
            out.push_str(&format_slot_device_line(&slot_prefix, dev));
        }
    }
}

fn append_dashboard_controller(
    out: &mut String,
    indent: &str,
    controller: &usb_policy::ControllerHealth,
) {
    let id = controller.id.as_deref();
    match controller.details.as_ref() {
        Some(usb_policy::ControllerDetails::Peripheral(peripheral)) => {
            append_dashboard_peripheral(out, indent, id, peripheral);
        }
        Some(usb_policy::ControllerDetails::Xhci(xhci)) => {
            append_dashboard_xhci(out, indent, id, xhci);
        }
        Some(_) | None => {
            out.push_str(&format!(
                "{indent}{:<18}Unknown controller type{}\n",
                "USB Controller:",
                format_id_suffix(id)
            ));
        }
    }
}

fn append_verbose_peripheral(
    out: &mut String,
    id: Option<&str>,
    peripheral: &usb_policy::PeripheralHealth,
) {
    out.push_str("► USB Peripheral Controller Subsystem\n");
    if let Some(id) = id {
        out.push_str(&format!("  • Controller ID:     {}\n", id));
    }
    let state_str = peripheral
        .state
        .map(|s| DisplayableDeviceState(s).to_string())
        .unwrap_or_else(|| "Unknown".to_string());
    out.push_str(&format!("  • Device State:      {}\n", state_str));
    let addr_str = peripheral.address.map(|a| a.to_string()).unwrap_or_else(|| "None".to_string());
    out.push_str(&format!("  • Device Address:    {}\n\n", addr_str));

    out.push_str("► ADB Subsystem\n");
    let adb_status_str = format_function_status(peripheral.adb.as_ref().and_then(|a| a.status));
    out.push_str(&format!("  • Status:            {}\n", adb_status_str));
    if let Some(state) = peripheral.adb.as_ref().and_then(|a| a.driver_state.as_deref()) {
        out.push_str(&format!("  • Driver State:      {}\n", state));
    }
    if let Some(online) = peripheral.adb.as_ref().and_then(|a| a.online) {
        out.push_str(&format!("  • Online:            {}\n", online));
    }
    if let Some(details) = peripheral.adb.as_ref().and_then(|a| a.details.as_deref()) {
        out.push_str(&format!("  • Details:           {}\n", details));
    }
    out.push('\n');

    out.push_str("► CDC Ethernet Subsystem\n");
    let cdc_status_str =
        format_function_status(peripheral.cdc_ethernet.as_ref().and_then(|c| c.status));
    out.push_str(&format!("  • Status:            {}\n", cdc_status_str));
    if let Some(online) = peripheral.cdc_ethernet.as_ref().and_then(|c| c.online) {
        out.push_str(&format!("  • Online:            {}\n", online));
    }
    if let Some(details) = peripheral.cdc_ethernet.as_ref().and_then(|c| c.details.as_deref()) {
        out.push_str(&format!("  • Details:           {}\n", details));
    }
    out.push('\n');

    out.push_str("► VSOCK Subsystem\n");
    let vsock_status_str = format_function_status(peripheral.vsock.as_ref().and_then(|v| v.status));
    out.push_str(&format!("  • Status:            {}\n", vsock_status_str));
    if let Some(state) = peripheral.vsock.as_ref().and_then(|v| v.driver_state.as_deref()) {
        out.push_str(&format!("  • Driver State:      {}\n", state));
    }
    if let Some(online) = peripheral.vsock.as_ref().and_then(|v| v.online) {
        out.push_str(&format!("  • Online:            {}\n", online));
    }
    if let Some(channels) = peripheral.vsock.as_ref().and_then(|v| v.active_channels) {
        out.push_str(&format!("  • Active Channels:   {}\n", channels));
    }
    if let Some(details) = peripheral.vsock.as_ref().and_then(|v| v.details.as_deref()) {
        out.push_str(&format!("  • Details:           {}\n", details));
    }
}

fn append_verbose_xhci(out: &mut String, id: Option<&str>, xhci: Option<&usb_policy::XhciHealth>) {
    out.push_str("► xHCI Host Controller Subsystem\n");
    if let Some(id) = id {
        out.push_str(&format!("  • Controller ID:     {}\n", id));
    }
    let Some(xhci) = xhci else {
        out.push_str("  • Status:            Not bound (or Inspect unavailable)\n");
        return;
    };

    let status_str = format_function_status(xhci.status);
    out.push_str(&format!("  • Status:            {}\n", status_str));
    if let Some(version) = xhci.hci_version {
        out.push_str(&format!("  • HCI Version:       {}\n", format_hci_version_full(version)));
    }
    if let Some(ports) = xhci.max_ports {
        out.push_str(&format!("  • Max Ports:         {}\n", ports));
    }
    if let Some(slots) = xhci.max_device_slots {
        out.push_str(&format!("  • Max Device Slots:  {}\n", slots));
    }
    if let Some(intrs) = xhci.max_interrupters {
        out.push_str(&format!("  • Max Interrupters:  {}\n", intrs));
    }
    if let Some(addr64) = xhci.has_64_bit_addressing {
        out.push_str(&format!("  • 64-bit Addressing: {}\n", addr64));
    }
    if let Some(ctx_bytes) = xhci.context_size_bytes {
        out.push_str(&format!("  • Context Size:      {} bytes\n", ctx_bytes));
    }
    if let Some(irqs) = xhci.total_irqs {
        out.push_str(&format!("  • Total IRQs:        {}\n", irqs));
    }
    if let Some(trbs) = xhci.total_event_trbs {
        out.push_str(&format!("  • Total Event TRBs:  {}\n", trbs));
    }
    if let Some(psc) = xhci.port_status_change_events {
        out.push_str(&format!("  • Port Status Chg:   {}\n", psc));
    }
    if let Some(hc) = xhci.host_controller_events {
        out.push_str(&format!("  • Host Ctrl Events:  {}\n", hc));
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

fn append_verbose_controller(out: &mut String, controller: &usb_policy::ControllerHealth) {
    let id = controller.id.as_deref();
    match controller.details.as_ref() {
        Some(usb_policy::ControllerDetails::Peripheral(peripheral)) => {
            append_verbose_peripheral(out, id, peripheral);
        }
        Some(usb_policy::ControllerDetails::Xhci(xhci)) => {
            append_verbose_xhci(out, id, Some(xhci));
        }
        Some(_) | None => {
            out.push_str("► USB Controller Subsystem\n");
            if let Some(id) = id {
                out.push_str(&format!("  • Controller ID:     {}\n", id));
            }
            out.push_str("  • Status:            Unknown controller type\n");
        }
    }
}

pub fn format_dashboard(report: &usb_policy::HealthReport) -> String {
    let mut out = String::new();
    out.push_str("=========================== USB HEALTH DASHBOARD ===========================\n");

    let ports = report.ports.as_deref().unwrap_or(&[]);
    let controllers = report.controllers.as_deref().unwrap_or(&[]);
    let has_peripheral = controllers
        .iter()
        .any(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Peripheral(_))));
    let has_xhci = controllers
        .iter()
        .any(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Xhci(_))));
    let any_host_port = ports.iter().any(|p| p.data_role == Some(fconnector::DataRole::Host));
    let mut claimed = vec![false; controllers.len()];

    match ports {
        [] => {
            if controllers.len() <= 1 {
                if has_xhci && !has_peripheral {
                    out.push_str(&format!("  {:<18}N/A (no role provider)\n", "Cable:"));
                } else {
                    out.push_str(&format!("  {:<18}Unknown\n", "Cable:"));
                }
            }
            if controllers.is_empty() {
                out.push_str(&format!("  {:<18}No active controller\n", "USB Controller:"));
            } else {
                for (idx, controller) in controllers.iter().enumerate() {
                    if idx > 0 {
                        out.push('\n');
                    }
                    append_dashboard_controller(&mut out, "  ", controller);
                }
            }
        }
        [port] if port.id.is_none() => {
            let matched = find_matching_controller_index(
                port.active_controller_id.as_deref(),
                controllers,
                &claimed,
            );
            append_dashboard_port(&mut out, "  ", port, matched.is_none());
            if let Some(idx) = matched {
                claimed[idx] = true;
                append_dashboard_controller(&mut out, "  ", &controllers[idx]);
            }
            for (idx, controller) in controllers.iter().enumerate() {
                if !claimed[idx] {
                    append_dashboard_controller(&mut out, "  ", controller);
                }
            }
            if controllers.is_empty() {
                if any_host_port {
                    out.push_str(&format!(
                        "  {:<18}Not bound (or Inspect unavailable)\n",
                        "xHCI Host:"
                    ));
                } else {
                    out.push_str(&format!("  {:<18}No active controller\n", "USB Controller:"));
                }
            } else if any_host_port && !has_xhci {
                out.push_str(&format!(
                    "  {:<18}Not bound (or Inspect unavailable)\n",
                    "xHCI Host:"
                ));
            }
        }
        _ => {
            let mut rendered_missing_xhci = false;
            for (port_idx, port) in ports.iter().enumerate() {
                if port_idx > 0 {
                    out.push('\n');
                }
                let label = port
                    .id
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("#{port_idx}"));
                out.push_str(&format!("Port {label}:\n"));
                let matched = find_matching_controller_index(
                    port.active_controller_id.as_deref(),
                    controllers,
                    &claimed,
                );
                append_dashboard_port(&mut out, "  ", port, matched.is_none());
                if let Some(idx) = matched {
                    claimed[idx] = true;
                    append_dashboard_controller(&mut out, "  ", &controllers[idx]);
                } else if port.data_role == Some(fconnector::DataRole::Host) && !has_xhci {
                    out.push_str(&format!(
                        "  {:<18}Not bound (or Inspect unavailable)\n",
                        "xHCI Host:"
                    ));
                    rendered_missing_xhci = true;
                }
            }

            let unclaimed: Vec<&usb_policy::ControllerHealth> = controllers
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
                    append_dashboard_controller(&mut out, "  ", controller);
                }
            } else if controllers.is_empty() && !rendered_missing_xhci {
                out.push_str(&format!("\n  {:<18}No active controller\n", "USB Controller:"));
            }
        }
    }

    out.push_str("============================================================================");
    out
}

pub fn format_verbose(report: &usb_policy::HealthReport) -> String {
    let mut out = String::new();
    out.push_str("======================= USB HEALTH REPORT (VERBOSE) ========================\n");

    let ports = report.ports.as_deref().unwrap_or(&[]);
    let controllers = report.controllers.as_deref().unwrap_or(&[]);
    let has_peripheral = controllers
        .iter()
        .any(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Peripheral(_))));
    let has_xhci = controllers
        .iter()
        .any(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Xhci(_))));
    let any_host_port = ports.iter().any(|p| p.data_role == Some(fconnector::DataRole::Host));
    let mut claimed = vec![false; controllers.len()];
    let mut need_section_gap = false;

    match ports {
        [] => {
            if controllers.len() <= 1 {
                out.push_str("► Cable & Physical Layer\n");
                let cable_desc =
                    if has_xhci && !has_peripheral { "N/A (no role provider)" } else { "Unknown" };
                out.push_str(&format!("  • Connection:        {}\n", cable_desc));
                need_section_gap = true;
            }
        }
        [port] if port.id.is_none() => {
            out.push_str("► Cable & Physical Layer\n");
            if let Some(cable_desc) = format_port_cable_status(port) {
                out.push_str(&format!("  • Connection:        {}\n", cable_desc));
            }
            if let Some(role) = port.data_role {
                out.push_str(&format!("  • Data Role:         {}\n", format_data_role(role)));
            }
            if let Some(ctrl_id) = port.active_controller_id.as_deref() {
                out.push_str(&format!("  • Active Controller: {}\n", ctrl_id));
            }
            need_section_gap = true;
        }
        _ => {
            for (idx, port) in ports.iter().enumerate() {
                if need_section_gap {
                    out.push('\n');
                }
                let label =
                    port.id.as_deref().map(str::to_string).unwrap_or_else(|| format!("#{idx}"));
                out.push_str(&format!("► Port {label}\n"));
                if let Some(cable_desc) = format_port_cable_status(port) {
                    out.push_str(&format!("  • Connection:        {}\n", cable_desc));
                }
                if let Some(role) = port.data_role {
                    out.push_str(&format!("  • Data Role:         {}\n", format_data_role(role)));
                }
                if let Some(ctrl_id) = port.active_controller_id.as_deref() {
                    out.push_str(&format!("  • Active Controller: {}\n", ctrl_id));
                }
                if let Some(ctrl_idx) = find_matching_controller_index(
                    port.active_controller_id.as_deref(),
                    controllers,
                    &claimed,
                ) {
                    claimed[ctrl_idx] = true;
                    out.push('\n');
                    append_verbose_controller(&mut out, &controllers[ctrl_idx]);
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
            append_verbose_xhci(&mut out, None, None);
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
            append_verbose_controller(&mut out, controller);
            need_section_gap = true;
        }
        if any_host_port && !has_xhci {
            if need_section_gap {
                out.push('\n');
            }
            append_verbose_xhci(&mut out, None, None);
        }
    }

    out.push_str("\n============================================================================");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_port(
        cable_status: Option<usb_policy::CableStatus>,
        data_role: Option<fconnector::DataRole>,
    ) -> Option<Vec<usb_policy::PortHealth>> {
        if cable_status.is_none() && data_role.is_none() {
            return None;
        }
        Some(vec![usb_policy::PortHealth { cable_status, data_role, ..Default::default() }])
    }

    fn peripheral_ctrl(
        id: Option<&str>,
        peripheral: usb_policy::PeripheralHealth,
    ) -> usb_policy::ControllerHealth {
        usb_policy::ControllerHealth {
            id: id.map(str::to_string),
            details: Some(usb_policy::ControllerDetails::Peripheral(peripheral)),
            ..Default::default()
        }
    }

    fn xhci_ctrl(id: Option<&str>, xhci: usb_policy::XhciHealth) -> usb_policy::ControllerHealth {
        usb_policy::ControllerHealth {
            id: id.map(str::to_string),
            details: Some(usb_policy::ControllerDetails::Xhci(xhci)),
            ..Default::default()
        }
    }

    fn make_peripheral_report(
        cable_status: Option<usb_policy::CableStatus>,
        data_role: Option<fconnector::DataRole>,
        peripheral: usb_policy::PeripheralHealth,
    ) -> usb_policy::HealthReport {
        usb_policy::HealthReport {
            ports: single_port(cable_status, data_role),
            controllers: Some(vec![peripheral_ctrl(None, peripheral)]),
            ..Default::default()
        }
    }

    #[test]
    fn test_format_dashboard_configured() {
        let report = make_peripheral_report(
            Some(usb_policy::CableStatus::Connected),
            None,
            usb_policy::PeripheralHealth {
                state: Some(fpolicy::DeviceState::Configured),
                address: Some(22),
                adb: Some(usb_policy::AdbHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    details: Some("Active and connected".to_string()),
                    driver_state: Some("Online".to_string()),
                    online: Some(true),
                    ..Default::default()
                }),
                cdc_ethernet: Some(usb_policy::CdcEthernetHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    details: Some("Active and connected".to_string()),
                    online: Some(true),
                    ..Default::default()
                }),
                vsock: Some(usb_policy::VsockHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    details: Some("Active and connected".to_string()),
                    active_channels: Some(1),
                    online: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("  Cable:            Connected (VBUS present)\n"));
        assert!(dashboard.contains("  USB Peripheral:   Configured (Address: 22)\n"));
        assert!(dashboard.contains("    ADB:            Active and connected (State: Online)\n"));
        assert!(dashboard.contains("    CDC Ethernet:   Active and connected\n"));
        assert!(dashboard.contains("    VSOCK:          Active and connected (Channels: 1)\n"));
        assert!(!dashboard.contains("[CONNECTED]"));
    }

    #[test]
    fn test_format_dashboard_disconnected() {
        let report = make_peripheral_report(
            Some(usb_policy::CableStatus::Disconnected),
            None,
            usb_policy::PeripheralHealth {
                state: Some(fpolicy::DeviceState::NotAttached),
                address: Some(0),
                adb: Some(usb_policy::AdbHealth {
                    status: Some(usb_policy::FunctionStatus::Disconnected),
                    details: Some("Cable disconnected".to_string()),
                    ..Default::default()
                }),
                cdc_ethernet: Some(usb_policy::CdcEthernetHealth {
                    status: Some(usb_policy::FunctionStatus::Disconnected),
                    details: Some("Cable disconnected".to_string()),
                    ..Default::default()
                }),
                vsock: Some(usb_policy::VsockHealth {
                    status: Some(usb_policy::FunctionStatus::Disconnected),
                    details: Some("Cable disconnected".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("  Cable:            Disconnected\n"));
        assert!(dashboard.contains("  USB Peripheral:   Not Attached (Address: 0)\n"));
        assert!(dashboard.contains("    ADB:            Cable disconnected\n"));
    }

    #[test]
    fn test_format_dashboard_enumerating() {
        let report = make_peripheral_report(
            Some(usb_policy::CableStatus::Connected),
            None,
            usb_policy::PeripheralHealth {
                state: Some(fpolicy::DeviceState::Default),
                address: Some(0),
                adb: Some(usb_policy::AdbHealth {
                    status: Some(usb_policy::FunctionStatus::Disconnected),
                    details: Some("Enumerating / Waiting for host configuration".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("  Cable:            Connected (VBUS present)\n"));
        assert!(dashboard.contains("  USB Peripheral:   Default (Address: 0)\n"));
        assert!(
            dashboard
                .contains("    ADB:            Enumerating / Waiting for host configuration\n")
        );
    }

    #[test]
    fn test_format_dashboard_disabled_and_error() {
        let report = make_peripheral_report(
            Some(usb_policy::CableStatus::Connected),
            None,
            usb_policy::PeripheralHealth {
                state: Some(fpolicy::DeviceState::Configured),
                address: Some(5),
                adb: Some(usb_policy::AdbHealth {
                    status: Some(usb_policy::FunctionStatus::Disabled),
                    details: Some("Not configured".to_string()),
                    ..Default::default()
                }),
                cdc_ethernet: Some(usb_policy::CdcEthernetHealth {
                    status: Some(usb_policy::FunctionStatus::Error),
                    details: Some("Error reading link".to_string()),
                    ..Default::default()
                }),
                vsock: Some(usb_policy::VsockHealth {
                    status: Some(usb_policy::FunctionStatus::Error),
                    details: Some("Endpoint error".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("    ADB:            Not configured\n"));
        assert!(dashboard.contains("    CDC Ethernet:   Error reading link\n"));
        assert!(dashboard.contains("    VSOCK:          Error: Endpoint error\n"));
    }

    #[test]
    fn test_format_dashboard_empty_report() {
        let empty = usb_policy::HealthReport::default();
        let empty_dash = format_dashboard(&empty);
        assert!(empty_dash.contains("  Cable:            Unknown\n"));
        assert!(empty_dash.contains("  USB Controller:   No active controller\n"));
        assert!(!empty_dash.contains("ADB:"));

        let empty_peripheral =
            make_peripheral_report(None, None, usb_policy::PeripheralHealth::default());
        let dash = format_dashboard(&empty_peripheral);
        assert!(dash.contains("  Cable:            Unknown\n"));
        assert!(dash.contains("  USB Peripheral:   Unknown (Address: None)\n"));
    }

    #[test]
    fn test_format_verbose_complete() {
        let report = make_peripheral_report(
            Some(usb_policy::CableStatus::Connected),
            Some(fconnector::DataRole::Device),
            usb_policy::PeripheralHealth {
                state: Some(fpolicy::DeviceState::Configured),
                address: Some(22),
                adb: Some(usb_policy::AdbHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    details: Some("Active and connected".to_string()),
                    driver_state: Some("Online".to_string()),
                    online: Some(true),
                    ..Default::default()
                }),
                cdc_ethernet: Some(usb_policy::CdcEthernetHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    details: Some("Link Up".to_string()),
                    online: Some(true),
                    ..Default::default()
                }),
                vsock: Some(usb_policy::VsockHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    active_channels: Some(2),
                    details: Some("Active and connected".to_string()),
                    driver_state: Some("Configured".to_string()),
                    online: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let verbose = format_verbose(&report);
        assert!(verbose.contains("► Cable & Physical Layer"));
        assert!(verbose.contains("• Connection:        Connected (VBUS present)"));
        assert!(verbose.contains("• Data Role:         Device"));
        assert!(verbose.contains("► USB Peripheral Controller Subsystem"));
        assert!(verbose.contains("• Device State:      Configured"));
        assert!(verbose.contains("• Device Address:    22"));
        assert!(verbose.contains("► ADB Subsystem"));
        assert!(verbose.contains("• Driver State:      Online"));
        assert!(verbose.contains("• Online:            true"));
        assert!(verbose.contains("► CDC Ethernet Subsystem"));
        assert!(verbose.contains("• Online:            true"));
        assert!(verbose.contains("• Details:           Link Up"));
        assert!(verbose.contains("► VSOCK Subsystem"));
        assert!(verbose.contains("• Driver State:      Configured"));
        assert!(verbose.contains("• Online:            true"));
        assert!(verbose.contains("• Active Channels:   2"));
    }

    #[test]
    fn test_format_verbose_empty_report() {
        let empty = usb_policy::HealthReport::default();
        let empty_verb = format_verbose(&empty);
        assert!(empty_verb.contains("• Connection:        Unknown"));
        assert!(
            empty_verb.contains(
                "► USB Controller Subsystem\n  • Status:            No active controller"
            )
        );
        assert!(!empty_verb.contains("► ADB Subsystem"));

        let empty_peripheral =
            make_peripheral_report(None, None, usb_policy::PeripheralHealth::default());
        let verbose = format_verbose(&empty_peripheral);
        assert!(verbose.contains("• Connection:        Unknown"));
        assert!(verbose.contains("► USB Peripheral Controller Subsystem"));
        assert!(verbose.contains("• Device State:      Unknown"));
        assert!(verbose.contains("• Device Address:    None"));
        assert!(verbose.contains("► ADB Subsystem\n  • Status:            Unknown"));
        assert!(verbose.contains("► CDC Ethernet Subsystem\n  • Status:            Unknown"));
        assert!(verbose.contains("► VSOCK Subsystem\n  • Status:            Unknown"));
    }

    #[test]
    fn test_format_dashboard_host_mode_omits_peripheral_and_shows_xhci() {
        let report = usb_policy::HealthReport {
            ports: single_port(
                Some(usb_policy::CableStatus::Connected),
                Some(fconnector::DataRole::Host),
            ),
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    hci_version: Some(0x0110),
                    max_ports: Some(2),
                    max_device_slots: Some(32),
                    total_irqs: Some(125),
                    total_event_trbs: Some(300),
                    host_controller_events: Some(1),
                    devices: Some(vec![
                        usb_policy::HostDeviceInfo {
                            slot_id: Some(1),
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x4ee7),
                            ..Default::default()
                        },
                        usb_policy::HostDeviceInfo::default(),
                    ]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("  Cable:            Connected (Host mode)\n"));
        assert!(dashboard.contains("  Data Role:        Host\n"));
        assert!(dashboard.contains(
            "  xHCI Host:        xHCI 1.10, 2 ports, 32 slots, 2 device(s) (IRQs: 125, TRBs: 300, HC events: 1)\n"
        ));
        assert!(dashboard.contains(
            "    Attached USB Devices:\n      Slot 1: 18d1:4ee7\n      Slot ?: ????:????\n"
        ));
        assert!(!dashboard.contains("USB Peripheral:"));
        assert!(!dashboard.contains("USB Controller:"));
        assert!(!dashboard.contains("ADB:"));
        assert!(!dashboard.contains("CDC Ethernet:"));
        assert!(!dashboard.contains("VSOCK:"));
    }

    #[test]
    fn test_format_dashboard_and_verbose_host_mode_without_xhci() {
        let report = usb_policy::HealthReport {
            ports: single_port(
                Some(usb_policy::CableStatus::Connected),
                Some(fconnector::DataRole::Host),
            ),
            ..Default::default()
        };
        let dashboard = format_dashboard(&report);
        assert!(dashboard.contains("  Data Role:        Host\n"));
        assert!(dashboard.contains("  xHCI Host:        Not bound (or Inspect unavailable)\n"));
        assert!(!dashboard.contains("ADB:"));

        let verbose = format_verbose(&report);
        assert!(verbose.contains("• Status:            Not bound (or Inspect unavailable)"));
        assert!(!verbose.contains("► Attached USB Devices"));
    }

    #[test]
    fn test_format_dashboard_none_role_with_and_without_xhci() {
        let idle = usb_policy::HealthReport {
            ports: single_port(
                Some(usb_policy::CableStatus::Disconnected),
                Some(fconnector::DataRole::None),
            ),
            ..Default::default()
        };
        let idle_dash = format_dashboard(&idle);
        assert!(idle_dash.contains("  Cable:            Disconnected\n"));
        assert!(idle_dash.contains("  Data Role:        None\n"));
        assert!(idle_dash.contains("  USB Controller:   No active controller\n"));
        assert!(!idle_dash.contains("ADB:"));

        let idle_verb = format_verbose(&idle);
        assert!(
            idle_verb.contains(
                "► USB Controller Subsystem\n  • Status:            No active controller"
            )
        );
        assert!(!idle_verb.contains("► ADB Subsystem"));

        // When xHCI is still present during teardown (or on a board with a secondary fixed xHCI),
        // rendering xHCI omits the contradictory "No active controller" line.
        let with_xhci = usb_policy::HealthReport {
            ports: single_port(
                Some(usb_policy::CableStatus::Disconnected),
                Some(fconnector::DataRole::None),
            ),
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let with_xhci_dash = format_dashboard(&with_xhci);
        assert!(with_xhci_dash.contains("  xHCI Host:        Active\n"));
        assert!(!with_xhci_dash.contains("No active controller"));

        let with_xhci_verb = format_verbose(&with_xhci);
        assert!(with_xhci_verb.contains("\n\n► xHCI Host Controller Subsystem\n"));
        assert!(!with_xhci_verb.contains("No active controller"));
    }

    #[test]
    fn test_format_dashboard_and_verbose_dual_controller_board() {
        let dual = usb_policy::HealthReport {
            controllers: Some(vec![
                peripheral_ctrl(
                    None,
                    usb_policy::PeripheralHealth {
                        adb: Some(usb_policy::AdbHealth {
                            status: Some(usb_policy::FunctionStatus::Disconnected),
                            details: Some("Cable disconnected".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ),
                xhci_ctrl(
                    Some("bootstrap/boot-drivers:xhci"),
                    usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
                        hci_version: Some(0x0100),
                        max_ports: Some(4),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };

        // Multi-controller boards without port telemetry omit the synthetic top-level Cable row.
        let dash = format_dashboard(&dual);
        assert!(!dash.contains("Cable:"));
        assert!(dash.contains("  USB Peripheral:   Unknown (Address: None)\n"));
        assert!(dash.contains("    ADB:            Cable disconnected\n"));
        assert!(
            dash.contains(
                "\n  xHCI Host:        xHCI 1.00, 4 ports [bootstrap/boot-drivers:xhci]\n"
            )
        );

        let verb = format_verbose(&dual);
        assert!(!verb.contains("► Cable & Physical Layer"));
        assert!(verb.contains("► USB Peripheral Controller Subsystem\n"));
        assert!(verb.contains("► ADB Subsystem"));
        assert!(verb.contains("\n\n► xHCI Host Controller Subsystem\n"));
        assert!(verb.contains("• Controller ID:     bootstrap/boot-drivers:xhci"));
    }

    #[test]
    fn test_format_dashboard_host_only_board_and_unknown_role() {
        let host_only = usb_policy::HealthReport {
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    hci_version: Some(0x0100),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let host_only_dash = format_dashboard(&host_only);
        assert!(host_only_dash.contains("  Cable:            N/A (no role provider)\n"));
        assert!(!host_only_dash.contains("Data Role:"));
        assert!(host_only_dash.contains("  xHCI Host:        xHCI 1.00\n"));

        let err_xhci = usb_policy::HealthReport {
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Error),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        assert!(format_dashboard(&err_xhci).contains("  xHCI Host:        Error\n"));

        let unknown_role = usb_policy::HealthReport {
            ports: single_port(None, Some(fconnector::DataRole::unknown())),
            ..Default::default()
        };
        assert!(format_dashboard(&unknown_role).contains("  Data Role:        Unknown\n"));
    }

    #[test]
    fn test_format_multi_port_and_multi_controller_reports() {
        let report = usb_policy::HealthReport {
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
                    cable_status: Some(usb_policy::CableStatus::Connected),
                    data_role: Some(fconnector::DataRole::Host),
                    active_controller_id: Some("xhci-1".to_string()),
                    ..Default::default()
                },
            ]),
            controllers: Some(vec![
                peripheral_ctrl(
                    Some("dwc3-0"),
                    usb_policy::PeripheralHealth {
                        state: Some(fpolicy::DeviceState::Configured),
                        address: Some(7),
                        ..Default::default()
                    },
                ),
                xhci_ctrl(
                    Some("xhci-0"),
                    usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
                        hci_version: Some(0x0110),
                        max_ports: Some(2),
                        ..Default::default()
                    },
                ),
                xhci_ctrl(
                    Some("xhci-1"),
                    usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
                        hci_version: Some(0x0120),
                        max_ports: Some(4),
                        ..Default::default()
                    },
                ),
                usb_policy::ControllerHealth {
                    id: Some("future-ctrl".to_string()),
                    details: None,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let dash = format_dashboard(&report);
        // Matched controllers nest under their owning port; redundant Active Ctrl is omitted.
        assert!(dash.contains(
            "Port typec-0:\n  Cable:            Connected (VBUS present)\n  Data Role:        Device\n  USB Peripheral:   Configured (Address: 7) [dwc3-0]\n"
        ));
        assert!(dash.contains(
            "\nPort typec-1:\n  Cable:            Connected (Host mode)\n  Data Role:        Host\n  xHCI Host:        xHCI 1.20, 4 ports [xhci-1]\n"
        ));
        assert!(!dash.contains("Active Ctrl:"));
        assert!(dash.contains(
            "\nUnlinked Controllers:\n  xHCI Host:        xHCI 1.10, 2 ports [xhci-0]\n\n  USB Controller:   Unknown controller type [future-ctrl]\n"
        ));

        let verb = format_verbose(&report);
        let p0_pos = verb.find("► Port typec-0\n").unwrap();
        let dwc3_pos = verb.find("► USB Peripheral Controller Subsystem\n").unwrap();
        let p1_pos = verb.find("► Port typec-1\n").unwrap();
        let xhci1_pos = verb.find("• Controller ID:     xhci-1\n").unwrap();
        let xhci0_pos = verb.find("• Controller ID:     xhci-0\n").unwrap();
        assert!(
            p0_pos < dwc3_pos && dwc3_pos < p1_pos && p1_pos < xhci1_pos && xhci1_pos < xhci0_pos
        );
        assert!(verb.contains("  • Active Controller: dwc3-0\n"));
        assert!(verb.contains("  • Active Controller: xhci-1\n"));
        assert!(verb.contains("  • Controller ID:     dwc3-0\n"));
        assert!(verb.contains(
            "► USB Controller Subsystem\n  • Controller ID:     future-ctrl\n  • Status:            Unknown controller type\n"
        ));
    }

    #[test]
    fn test_format_verbose_host_mode() {
        let report = usb_policy::HealthReport {
            ports: single_port(
                Some(usb_policy::CableStatus::Connected),
                Some(fconnector::DataRole::Host),
            ),
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    hci_version: Some(0x0110),
                    max_ports: Some(4),
                    max_device_slots: Some(32),
                    max_interrupters: Some(2),
                    has_64_bit_addressing: Some(true),
                    context_size_bytes: Some(64),
                    total_irqs: Some(80),
                    total_event_trbs: Some(160),
                    port_status_change_events: Some(2),
                    host_controller_events: Some(0),
                    devices: Some(vec![
                        usb_policy::HostDeviceInfo {
                            slot_id: Some(1),
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x4ee7),
                            ..Default::default()
                        },
                        usb_policy::HostDeviceInfo::default(),
                    ]),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let verbose = format_verbose(&report);
        assert!(verbose.contains("• Connection:        Connected (Host mode)"));
        assert!(verbose.contains("• Data Role:         Host"));
        assert!(verbose.contains("► xHCI Host Controller Subsystem"));
        assert!(verbose.contains("• HCI Version:       0x0110 (xHCI 1.10)"));
        assert!(verbose.contains("• Max Ports:         4"));
        assert!(verbose.contains("• Context Size:      64 bytes"));
        assert!(
            verbose
                .contains("► Attached USB Devices\n  • Slot 1: 18d1:4ee7\n  • Slot ?: ????:????")
        );
        assert!(!verbose.contains("► ADB Subsystem"));

        let empty_devices = usb_policy::HealthReport {
            controllers: Some(vec![xhci_ctrl(
                None,
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    devices: Some(vec![]),
                    ..Default::default()
                },
            )]),
            ..report
        };
        assert!(
            format_verbose(&empty_devices).contains("► Attached USB Devices\n  • None detected")
        );
    }

    #[test]
    fn test_format_fixed_host_port_omits_cable_line() {
        let report = usb_policy::HealthReport {
            ports: Some(vec![
                usb_policy::PortHealth {
                    id: Some("usb-a".to_string()),
                    cable_status: None,
                    data_role: Some(fconnector::DataRole::Host),
                    active_controller_id: Some("xhci-0".to_string()),
                    ..Default::default()
                },
                usb_policy::PortHealth {
                    id: Some("usb-c".to_string()),
                    cable_status: Some(usb_policy::CableStatus::Connected),
                    data_role: Some(fconnector::DataRole::Device),
                    active_controller_id: Some("peripheral".to_string()),
                    ..Default::default()
                },
            ]),
            controllers: Some(vec![
                xhci_ctrl(
                    Some("xhci-0"),
                    usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
                        hci_version: Some(0x0110),
                        max_ports: Some(3),
                        ..Default::default()
                    },
                ),
                peripheral_ctrl(
                    Some("peripheral"),
                    usb_policy::PeripheralHealth {
                        state: Some(fpolicy::DeviceState::Configured),
                        address: Some(12),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };

        let dash = format_dashboard(&report);
        assert!(dash.contains(
            "Port usb-a:\n  Data Role:        Host\n  xHCI Host:        xHCI 1.10, 3 ports [xhci-0]\n"
        ));
        assert!(dash.contains(
            "\nPort usb-c:\n  Cable:            Connected (VBUS present)\n  Data Role:        Device\n"
        ));

        let verb = format_verbose(&report);
        assert!(verb.contains(
            "► Port usb-a\n  • Data Role:         Host\n  • Active Controller: xhci-0\n"
        ));
        assert!(verb.contains(
            "► Port usb-c\n  • Connection:        Connected (VBUS present)\n  • Data Role:         Device\n"
        ));

        // Non-host ports with missing cable_status must still report Unknown.
        let unknown_device_cable = usb_policy::HealthReport {
            ports: Some(vec![usb_policy::PortHealth {
                id: Some("usb-c".to_string()),
                cable_status: None,
                data_role: Some(fconnector::DataRole::Device),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(format_dashboard(&unknown_device_cable).contains("  Cable:            Unknown\n"));
        assert!(format_verbose(&unknown_device_cable).contains("  • Connection:        Unknown\n"));
    }
}
