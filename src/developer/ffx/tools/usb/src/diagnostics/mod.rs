// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use fdomain_client::fidl::{DiscoverableProtocolMarker, Proxy as _};
use fdomain_fuchsia_diagnostics::{
    ClientSelectorConfiguration, DataType, Format, StreamMode, StreamParameters,
};
use fdomain_fuchsia_diagnostics_host::ArchiveAccessorMarker;
use fdomain_fuchsia_usb_policy as usb_policy;
use ffx_writer::{MachineWriter, ToolIO as _};
use fho::Result;
use futures::AsyncReadExt as _;
use safe_string::{EscapedMultiline, TermSafe};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Duration;
use target_holders::RemoteControlProxyHolder;
use usb_diagnostics::UsbHealthReport;

use crate::DiagnosticsCommand;

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(fho::FfxTool)]
pub struct DiagnosticsTool {
    #[command]
    pub cmd: DiagnosticsCommand,
    pub rcs_holder: fho::Result<RemoteControlProxyHolder>,
}

impl fho::FfxMain for DiagnosticsTool {
    type Writer = MachineWriter<DiagnosticsOutput>;
    type Error = fho::Error;

    async fn main(self, mut writer: Self::Writer) -> Result<()> {
        let out = self.run(&mut writer).await?;
        writer.machine(&out)?;
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct DiagnosticsOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<UsbHealthReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inspect: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn record_diagnostics_error(
    writer: &mut MachineWriter<DiagnosticsOutput>,
    out: &mut DiagnosticsOutput,
    err_str: String,
) -> Result<()> {
    if !writer.is_machine() {
        writer.line(EscapedMultiline::new(&err_str))?;
    }
    out.errors.push(err_str);
    Ok(())
}

fn print_dashboard_report(
    report: &UsbHealthReport,
    writer: &mut MachineWriter<DiagnosticsOutput>,
) -> Result<()> {
    writer.line("")?;
    for line in usb_diagnostics::format_dashboard_with(report, TermSafe::escape_cow).lines() {
        writer.line(line)?;
    }
    Ok(())
}

fn print_verbose_report(
    report: &UsbHealthReport,
    writer: &mut MachineWriter<DiagnosticsOutput>,
) -> Result<()> {
    writer.line("")?;
    for line in usb_diagnostics::format_verbose_with(report, TermSafe::escape_cow).lines() {
        writer.line(line)?;
    }
    Ok(())
}

fn print_inspect_items(
    inspect_items: &[serde_json::Value],
    snapshot_utc: DateTime<Utc>,
    writer: &mut MachineWriter<DiagnosticsOutput>,
) -> Result<()> {
    let mut sorted_items: Vec<&serde_json::Value> = inspect_items.iter().collect();
    sorted_items
        .sort_by_key(|item| item.pointer("/moniker").and_then(|m| m.as_str()).unwrap_or_default());

    let mut printed_monikers = HashSet::new();
    let mut found = false;
    for item in sorted_items {
        let Some(moniker) = item.pointer("/moniker").and_then(|m| m.as_str()) else {
            continue;
        };
        if printed_monikers.contains(moniker) {
            continue;
        }
        if let Some(section) =
            usb_diagnostics::format_inspect_json_item_with(item, snapshot_utc, TermSafe::escape_cow)
        {
            writer.line("")?;
            for line in section.lines() {
                writer.line(line)?;
            }
            printed_monikers.insert(moniker);
            found = true;
        }
    }

    if !found {
        writer.line("  No USB-related Inspect monikers found.")?;
    }
    writer.line("=== End of Device-Side USB Inspect Diagnostics ===")?;
    Ok(())
}

impl DiagnosticsTool {
    pub async fn run(
        &self,
        writer: &mut MachineWriter<DiagnosticsOutput>,
    ) -> Result<DiagnosticsOutput> {
        let mut out = DiagnosticsOutput::default();

        let default_mode = !self.cmd.health && !self.cmd.inspect && !self.cmd.all;
        let run_health = self.cmd.health || self.cmd.all || default_mode;
        let run_inspect = self.cmd.inspect || self.cmd.all;

        let rcs = self.rcs_holder.as_ref().map_err(|e| {
            let safe_err = TermSafe::from_str_escaped(e.to_string());
            fho::user_error!(
                "Could not connect to target for USB diagnostics: {safe_err}\n\n\
                 Tip: If the target is unreachable over the network, you can run `usb-cli health` directly in a serial console."
            )
        })?;

        let (inspect_res, health_res) = if run_health {
            let health = query_usb_health(rcs).await;
            let needs_inspect = run_inspect
                || health.as_ref().is_ok_and(usb_diagnostics::report_needs_inspect_enrichment);
            let inspect = if needs_inspect { Some(query_usb_inspect(rcs).await) } else { None };
            (inspect, Some(health))
        } else {
            debug_assert!(run_inspect);
            (Some(query_usb_inspect(rcs).await), None)
        };
        let snapshot_utc = Utc::now();

        if let Some(health_res) = health_res {
            match health_res {
                Ok(mut report) => {
                    if let Some(Ok((inspect_items, _))) = inspect_res.as_ref() {
                        usb_diagnostics::enrich_report_with_inspect(&mut report, inspect_items);
                    }
                    if !writer.is_machine() {
                        if self.cmd.verbose {
                            print_verbose_report(&report, writer)?;
                        } else {
                            print_dashboard_report(&report, writer)?;
                        }
                    }
                    out.health = Some(report);
                }
                Err(e) => {
                    let err_str = format!("Could not retrieve USB Health Report: {e}");
                    record_diagnostics_error(writer, &mut out, err_str)?;
                }
            }
        }

        if run_inspect {
            if !writer.is_machine() {
                writer.line("\n=== Device-Side USB Inspect Diagnostics ===")?;
            }
            let (inspect_items, parse_errors) = match inspect_res {
                Some(Ok(res)) => res,
                Some(Err(e)) => {
                    let err_str = format!("Could not retrieve USB Inspect Diagnostics: {e:#}");
                    record_diagnostics_error(writer, &mut out, err_str)?;
                    (Vec::new(), Vec::new())
                }
                None => unreachable!("inspect_res is always populated when run_inspect is true"),
            };
            out.errors.extend(parse_errors);
            if !writer.is_machine() {
                print_inspect_items(&inspect_items, snapshot_utc, writer)?;
            }
            out.inspect = Some(inspect_items);
        }

        Ok(out)
    }
}

pub(crate) fn parse_json_diagnostics_stream(
    raw_bytes: &[u8],
    stream_label: &str,
) -> anyhow::Result<(Vec<serde_json::Value>, Vec<String>)> {
    if raw_bytes.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut items = Vec::new();
    let mut errors = Vec::new();

    let stream = serde_json::Deserializer::from_slice(raw_bytes).into_iter::<serde_json::Value>();
    for res in stream {
        match res {
            Ok(serde_json::Value::Array(arr)) => items.extend(arr),
            Ok(val) => items.push(val),
            Err(e) => errors.push(format!("JSON parsing error in {stream_label} stream: {e}")),
        }
    }

    if items.is_empty() && !errors.is_empty() {
        let preview_len = std::cmp::min(raw_bytes.len(), 500);
        let preview = String::from_utf8_lossy(&raw_bytes[..preview_len]);
        anyhow::bail!(
            "Parsing JSON {} snapshot failed ({} bytes received, {} items parsed, errors: {:?}). Payload preview: {:?}",
            stream_label,
            raw_bytes.len(),
            items.len(),
            errors,
            preview
        );
    }

    Ok((items, errors))
}

pub(crate) async fn connect_target_protocol<P: DiscoverableProtocolMarker>(
    rcs: &RemoteControlProxyHolder,
    primary_moniker: &str,
) -> anyhow::Result<P::Proxy> {
    match rcs::connect_to_protocol::<P>(TIMEOUT, primary_moniker, rcs).await {
        Ok(proxy) => Ok(proxy),
        Err(_) => rcs::toolbox::connect_with_timeout::<P>(rcs, TIMEOUT).await.with_context(|| {
            format!("Connecting to {} at {primary_moniker} or /toolbox", P::PROTOCOL_NAME)
        }),
    }
}

pub(crate) async fn query_usb_health(
    rcs: &RemoteControlProxyHolder,
) -> anyhow::Result<UsbHealthReport> {
    let health_proxy =
        connect_target_protocol::<usb_policy::HealthMarker>(rcs, "core/usb-policy").await?;

    let report_res = health_proxy
        .get_report()
        .await
        .context("Calling get_report on HealthProxy")?
        .map_err(|status| anyhow::anyhow!("get_report returned ZX_STATUS {status}"))?;

    Ok(usb_diagnostics::health_report_from_fidl(&report_res))
}

pub(crate) async fn connect_archive_accessor(
    rcs: &RemoteControlProxyHolder,
) -> anyhow::Result<fdomain_fuchsia_diagnostics_host::ArchiveAccessorProxy> {
    connect_target_protocol::<ArchiveAccessorMarker>(
        rcs,
        "core/diagnostics-accessors/archive-accessor",
    )
    .await
}

pub(crate) async fn query_usb_inspect(
    rcs: &RemoteControlProxyHolder,
) -> anyhow::Result<(Vec<serde_json::Value>, Vec<String>)> {
    let accessor = connect_archive_accessor(rcs).await?;

    let params = StreamParameters {
        stream_mode: Some(StreamMode::Snapshot),
        data_type: Some(DataType::Inspect),
        format: Some(Format::Json),
        client_selector_configuration: Some(ClientSelectorConfiguration::SelectAll(true)),
        ..Default::default()
    };

    let (mut client, server) = rcs.domain().create_stream_socket();
    accessor
        .stream_diagnostics(&params, server)
        .await
        .context("Invoking stream_diagnostics on ArchiveAccessor")?;

    let mut raw_bytes = Vec::new();
    client.read_to_end(&mut raw_bytes).await.context("Reading diagnostics stream from socket")?;

    let (items, errors) = parse_json_diagnostics_stream(&raw_bytes, "Inspect")?;

    let filtered: Vec<_> = items.into_iter().filter(usb_diagnostics::is_usb_inspect_json).collect();

    Ok((filtered, errors))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::TestBuffers;
    use usb_diagnostics::{
        ControllerDetailsReport, ControllerHealthReport, PeripheralHealthReport, PortHealthReport,
        SubsystemHealthReport, XhciDeviceReport, XhciHealthReport,
    };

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

    #[fuchsia::test]
    fn test_print_dashboard_and_verbose_multi_port_fixed_host() {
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
                        devices: Some(vec![XhciDeviceReport {
                            slot_id: Some(1),
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x4ee7),
                        }]),
                    },
                ),
                peripheral_ctrl(
                    Some("peripheral"),
                    PeripheralHealthReport {
                        controller_state: "Configured".to_string(),
                        address: Some(12),
                        adb: Some(SubsystemHealthReport {
                            status: "Connected".to_string(),
                            details: Some("Active and connected".to_string()),
                            mac_address: None,
                            online: Some(true),
                            driver_state: Some("Online".to_string()),
                            active_channels: None,
                        }),
                        cdc_ethernet: Some(SubsystemHealthReport {
                            status: "Connected".to_string(),
                            details: Some("Active and connected".to_string()),
                            mac_address: Some("02:00:00:00:00:01".to_string()),
                            online: Some(true),
                            driver_state: None,
                            active_channels: None,
                        }),
                        vsock: Some(SubsystemHealthReport {
                            status: "Connected".to_string(),
                            details: Some("Active and connected".to_string()),
                            mac_address: None,
                            online: Some(true),
                            driver_state: Some("Configured".to_string()),
                            active_channels: Some(2),
                        }),
                    },
                ),
            ],
        };

        let dash_buffers = TestBuffers::default();
        let mut dash_writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &dash_buffers);
        print_dashboard_report(&report, &mut dash_writer).unwrap();
        let dash = dash_buffers.into_stdout_str();
        assert!(dash.contains(
            "Port usb-a:\n  Data Role:        Host\n  xHCI Host:        xHCI 1.10, 3 ports, 1 device(s) [xhci-0]\n    Attached USB Devices:\n      Slot 1: 18d1:4ee7\n"
        ));
        assert!(dash.contains(
            "\nPort usb-c:\n  Cable:            Connected (VBUS present)\n  Data Role:        Device\n  USB Peripheral:   Configured (Address: 12) [peripheral]\n"
        ));
        assert!(
            dash.contains("    CDC Ethernet:   Active and connected (MAC: 02:00:00:00:00:01)\n")
        );
        assert!(dash.contains("    VSOCK:          Active and connected (Channels: 2)\n"));

        let verb_buffers = TestBuffers::default();
        let mut verb_writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &verb_buffers);
        print_verbose_report(&report, &mut verb_writer).unwrap();
        let verb = verb_buffers.into_stdout_str();
        assert!(verb.contains(
            "► Port usb-a\n  • Data Role:         Host\n  • Active Controller: xhci-0\n"
        ));
        assert!(verb.contains("  • HCI Version:       0x0110 (xHCI 1.10)\n"));
        assert!(verb.contains(
            "► Port usb-c\n  • Connection:        Connected (VBUS present)\n  • Data Role:         Device\n"
        ));
        assert!(verb.contains("  • MAC Address:       02:00:00:00:00:01\n"));
    }

    #[fuchsia::test]
    fn test_print_inspect_items_decodes_sorts_and_deduplicates() {
        let snapshot_utc = DateTime::from_timestamp(1_700_000_005, 0).unwrap();
        let items = vec![
            // Null payload before a valid entry for the same moniker must be skipped without
            // shadowing the subsequent valid tree.
            serde_json::json!({
                "moniker": "core/usb-policy",
                "payload": null
            }),
            serde_json::json!({
                "moniker": "core/usb-policy",
                "metadata": { "timestamp": 5_000_000_000i64 },
                "payload": { "root": { "policy_state": { "current_role": "Host" } } }
            }),
            serde_json::json!({
                "moniker": "bootstrap/boot-drivers:dev.sys.platform.00_00",
                "metadata": { "timestamp": 5_000_000_000i64 },
                "payload": {
                    "root": {
                        "usb-xhci": {
                            "hci_version": 0x0110u64,
                            "Device 10": { "endpoint_address": "0x81" },
                            "Device 2": { "interface_class": 255u64 }
                        }
                    }
                }
            }),
            // Duplicate valid moniker should be printed once.
            serde_json::json!({
                "moniker": "core/usb-policy",
                "payload": { "root": { "policy_state": { "current_role": "Device" } } }
            }),
        ];

        let buffers = TestBuffers::default();
        let mut writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &buffers);
        print_inspect_items(&items, snapshot_utc, &mut writer).unwrap();
        let out = buffers.into_stdout_str();

        let xhci_pos = out
            .find("=== USB xHCI Host Controller Diagnostics (bootstrap/boot-drivers:dev.sys.platform.00_00) ===")
            .unwrap();
        let policy_pos = out.find("=== USB Policy State History ===").unwrap();
        assert!(xhci_pos < policy_pos);
        assert!(out.contains("hci_version: 0x0110 (xHCI 1.10)\n"));
        assert!(out.contains("endpoint_address: 0x81 (EP 1 IN)\n"));
        assert!(out.contains("interface_class: 255 (Vendor Specific)\n"));
        assert!(out.find("Device 2:").unwrap() < out.find("Device 10:").unwrap());
        assert_eq!(out.matches("=== USB Policy State History ===").count(), 1);
        assert!(out.contains("current_role: \"Host\""));
        assert!(out.contains("=== End of Device-Side USB Inspect Diagnostics ===\n"));
    }

    #[fuchsia::test]
    async fn test_terminal_escaping_and_lossless_machine_json() {
        let untrusted = "usb-\x1b[31mred\r\n\x7f\u{009b}\u{202e}é";
        let expected_escaped = r"usb-\u{1b}[31mred\r\n\u{7f}\u{9b}\u{202e}é";
        let bidi_only = "usb-\u{202e}spoof";
        let expected_bidi_only = r"usb-\u{202e}spoof";
        let report = UsbHealthReport {
            ports: vec![PortHealthReport {
                id: Some(untrusted.to_string()),
                cable_status: Some("Connected".to_string()),
                data_role: Some(bidi_only.to_string()),
                active_controller_id: Some(untrusted.to_string()),
            }],
            controllers: vec![peripheral_ctrl(
                Some(untrusted),
                PeripheralHealthReport {
                    controller_state: untrusted.to_string(),
                    address: Some(7),
                    adb: Some(SubsystemHealthReport {
                        status: "Error".to_string(),
                        details: Some(untrusted.to_string()),
                        mac_address: None,
                        online: None,
                        driver_state: Some(untrusted.to_string()),
                        active_channels: None,
                    }),
                    cdc_ethernet: None,
                    vsock: None,
                },
            )],
        };

        let dash_buffers = TestBuffers::default();
        let mut dash_writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &dash_buffers);
        print_dashboard_report(&report, &mut dash_writer).unwrap();
        let dash = dash_buffers.into_stdout_str();
        assert!(!dash.chars().any(|c| c != '\n' && safe_string::is_term_unsafe_character(c)));
        assert!(dash.contains(expected_escaped));
        assert!(dash.contains(expected_bidi_only));

        let verb_buffers = TestBuffers::default();
        let mut verb_writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &verb_buffers);
        print_verbose_report(&report, &mut verb_writer).unwrap();
        let verb = verb_buffers.into_stdout_str();
        assert!(!verb.chars().any(|c| c != '\n' && safe_string::is_term_unsafe_character(c)));
        assert!(verb.contains(expected_escaped));
        assert!(verb.contains(expected_bidi_only));

        // Exercise generic moniker banner, xHCI moniker banner, node/property-key escaping,
        // and malformed-payload RFC 8259 fallback JSON (DEL + C1).
        let inspect_items = vec![
            serde_json::json!({
                "moniker": format!("core/usb-device-{untrusted}"),
                "payload": {
                    "root": {
                        format!("node-{untrusted}"): {
                            format!("prop-{untrusted}"): untrusted
                        }
                    }
                }
            }),
            serde_json::json!({
                "moniker": format!("bootstrap/boot-drivers:dev.xhci-{untrusted}"),
                "payload": { "root": { "usb-xhci": { "status": untrusted } } }
            }),
            serde_json::json!({
                "moniker": format!("core/usb-raw-{untrusted}"),
                "payload": format!("fallback-\x7f\u{009b}é")
            }),
        ];
        let inspect_buffers = TestBuffers::default();
        let mut inspect_writer =
            MachineWriter::<DiagnosticsOutput>::new_test(None, &inspect_buffers);
        print_inspect_items(
            &inspect_items,
            DateTime::from_timestamp(1_700_000_005, 0).unwrap(),
            &mut inspect_writer,
        )
        .unwrap();
        let inspect_out = inspect_buffers.into_stdout_str();
        assert!(
            !inspect_out.chars().any(|c| c != '\n' && safe_string::is_term_unsafe_character(c))
        );
        assert!(
            inspect_out.contains(&format!("=== Inspect: core/usb-device-{expected_escaped} ==="))
        );
        assert!(inspect_out.contains(&format!(
            "=== USB xHCI Host Controller Diagnostics (bootstrap/boot-drivers:dev.xhci-{expected_escaped}) ==="
        )));
        assert!(inspect_out.contains(&format!("node-{expected_escaped}:")));
        assert!(inspect_out.contains(&format!("prop-{expected_escaped}: \"{expected_escaped}\"")));
        assert!(inspect_out.contains("fallback-\\u007f\\u009bé"));

        // DiagnosticsTool::run escapes untrusted target connection errors.
        let tool = DiagnosticsTool {
            cmd: DiagnosticsCommand { health: true, inspect: false, all: false, verbose: false },
            rcs_holder: Err(fho::user_error!("connect failed: {untrusted}")),
        };
        let err_buffers = TestBuffers::default();
        let mut err_writer = MachineWriter::<DiagnosticsOutput>::new_test(None, &err_buffers);
        let err = tool.run(&mut err_writer).await.unwrap_err().to_string();
        assert!(!err.chars().any(|c| c != '\n' && safe_string::is_term_unsafe_character(c)));
        assert!(err.contains(expected_escaped));

        // Multiline health/inspect query errors preserve intentional '\n' while escaping other
        // control and BiDi characters in human mode, and stay raw in machine mode.
        let multiline_err = "query failed: \x1b[31mboom\r\u{202e}\nTip: run `usb-cli`".to_string();
        let mut human_out = DiagnosticsOutput::default();
        let human_err_buf = TestBuffers::default();
        let mut human_err_writer =
            MachineWriter::<DiagnosticsOutput>::new_test(None, &human_err_buf);
        record_diagnostics_error(&mut human_err_writer, &mut human_out, multiline_err.clone())
            .unwrap();
        let human_err_str = human_err_buf.into_stdout_str();
        assert!(
            !human_err_str.chars().any(|c| c != '\n' && safe_string::is_term_unsafe_character(c))
        );
        assert_eq!(
            human_err_str,
            "query failed: \\u{1b}[31mboom\\r\\u{202e}\nTip: run `usb-cli`\n"
        );
        assert_eq!(human_out.errors, vec![multiline_err.clone()]);

        let mut machine_out = DiagnosticsOutput::default();
        let machine_err_buf = TestBuffers::default();
        let mut machine_err_writer = MachineWriter::<DiagnosticsOutput>::new_test(
            Some(ffx_writer::Format::Json),
            &machine_err_buf,
        );
        record_diagnostics_error(&mut machine_err_writer, &mut machine_out, multiline_err.clone())
            .unwrap();
        assert!(machine_err_buf.into_stdout_str().is_empty());
        assert_eq!(machine_out.errors, vec![multiline_err]);

        // Machine JSON output stays raw and lossless.
        let out = DiagnosticsOutput {
            health: Some(report.clone()),
            inspect: Some(inspect_items.clone()),
            errors: vec![untrusted.to_string()],
        };
        let json_buffers = TestBuffers::default();
        let mut json_writer = MachineWriter::<DiagnosticsOutput>::new_test(
            Some(ffx_writer::Format::Json),
            &json_buffers,
        );
        json_writer.machine(&out).unwrap();
        let parsed: DiagnosticsOutput =
            serde_json::from_str(&json_buffers.into_stdout_str()).unwrap();
        assert_eq!(parsed, out);
    }

    #[fuchsia::test]
    fn test_fdomain_health_report_from_fidl() {
        use fdomain_fuchsia_hardware_usb_connector as fconnector;

        let fidl_report = usb_policy::HealthReport {
            ports: Some(vec![usb_policy::PortHealth {
                id: Some("typec-0".to_string()),
                cable_status: Some(usb_policy::CableStatus::Connected),
                data_role: Some(fconnector::DataRole::Host),
                active_controller_id: Some("bootstrap/boot-drivers:xhci".to_string()),
                ..Default::default()
            }]),
            controllers: Some(vec![
                usb_policy::ControllerHealth {
                    id: Some("bootstrap/boot-drivers:xhci".to_string()),
                    details: Some(usb_policy::ControllerDetails::Xhci(usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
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
                    id: Some("future".to_string()),
                    details: None,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert_eq!(
            usb_diagnostics::health_report_from_fidl(&fidl_report),
            UsbHealthReport {
                ports: vec![PortHealthReport {
                    id: Some("typec-0".to_string()),
                    cable_status: Some("Connected".to_string()),
                    data_role: Some("Host".to_string()),
                    active_controller_id: Some("bootstrap/boot-drivers:xhci".to_string()),
                }],
                controllers: vec![
                    xhci_ctrl(
                        Some("bootstrap/boot-drivers:xhci"),
                        XhciHealthReport {
                            status: "Connected".to_string(),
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
                    ControllerHealthReport {
                        id: Some("future".to_string()),
                        details: ControllerDetailsReport::Unknown,
                    },
                ],
            }
        );
    }

    #[fuchsia::test]
    fn test_parse_json_diagnostics_stream() {
        let (items, errors) = parse_json_diagnostics_stream(b"", "Inspect").unwrap();
        assert!(items.is_empty());
        assert!(errors.is_empty());

        let valid = br#"[{"moniker":"core/usb-policy","payload":{"root":{}}}]"#;
        let (items, errors) = parse_json_diagnostics_stream(valid, "Inspect").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["moniker"], "core/usb-policy");
        assert!(errors.is_empty());

        let partial = br#"{"moniker":"core/usb-policy"}
{invalid_json}"#;
        let (items, errors) = parse_json_diagnostics_stream(partial, "Inspect").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(errors.len(), 1);

        assert!(parse_json_diagnostics_stream(b"{invalid_json}", "Inspect").is_err());
    }
}
