// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared USB diagnostics data models, health report formatters, and Inspect decoders
//! compiled for both host (`ffx usb`) and target (`usb-cli`).

pub mod health;
pub mod inspect;

pub use health::{
    ControllerDetailsReport, ControllerHealthReport, PeripheralHealthReport, PortHealthReport,
    SubsystemHealthReport, UsbHealthReport, XhciDeviceReport, XhciHealthReport,
    device_state_to_str, enrich_report_with_inspect, format_dashboard, format_dashboard_with,
    format_hci_version_full, format_hci_version_short, format_verbose, format_verbose_with,
    health_report_from_fidl, report_needs_inspect_enrichment,
};
pub use inspect::{
    TimestampAnchor, classify_inspect_section, compare_hierarchy_names, decode_b_request,
    decode_bm_request_type, decode_zx_status, escape_json_control_chars, format_endpoint_address,
    format_endpoint_attributes, format_inspect_hierarchy, format_inspect_hierarchy_with,
    format_inspect_json_item_with, format_inspect_section, format_inspect_section_with,
    format_interface_class, format_interface_protocol, format_interface_subclass, format_timestamp,
    is_driver_collection_moniker, is_usb_inspect_json, is_usb_moniker,
};
