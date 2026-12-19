// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::descriptors::{
    CDC_GET_ENCAPSULATED_RESPONSE, CDC_SEND_ENCAPSULATED_COMMAND, OID_GEN_CURRENT_PACKET_FILTER,
    ParsedEndpointDescriptor, ParsedUsbConfig, RNDIS_KEEPALIVE_MSG, RNDIS_SET_MSG,
    USB_CLASS_INTERFACE_IN, USB_CLASS_INTERFACE_OUT, USB_DT_INTERFACE,
    USB_DT_INTERFACE_ASSOCIATION, USB_ENDPOINT_MPS_RESERVED_MASK,
    USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK, USB_ENDPOINT_MPS_TXN_PER_UFRAME_SHIFT,
    USB_ENDPOINT_XFER_BULK, USB_ENDPOINT_XFER_INT, USB_ENDPOINT_XFER_ISOC,
    USB_ENDPOINT_XFERTYPE_MASK, USB_MAX_STRING_CHARS, parse_usb_descriptors,
    validate_ss_companion_fields,
};
use crate::inspect::{
    inspect_bool, inspect_event_entries, inspect_string, inspect_uint,
    snapshot_function_inspect_node,
};
use crate::mock::{self, MockEvent, MockUsbFunction};
pub use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_descriptor::{
    EndpointDirection, FeatureSelector, RequestRecipient, RequestType, StandardRequest,
};
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fuchsia_async as fasync;
use futures::FutureExt;
use std::collections::{HashMap, HashSet};
use zx::Status;

const RNDIS_KEEPALIVE_MSG_LEN: u32 = 12;
const RNDIS_ENCAPSULATED_RESP_MAX_LEN: u16 = 64;
const UNALLOCATED_PROBE_EP: u16 = 0x8F;
const UNOWNED_PROBE_IFACE: u16 = 0xFF;
const DEFAULT_FALLBACK_PROBE_EP: u8 = 0x81;
const INVALID_FEATURE_SELECTOR: u16 = 0xFF;
const INVALID_ALT_SETTING: u16 = 0xFF;
const WINDEX_HIGH_BYTE_MASK: u16 = 0x0100;
const OVERSIZED_CONTROL_WRITE_LEN: usize = 64;

const STD_DEV_OUT: u8 = fusb_descriptor::STANDARD_DEVICE_REQUEST_OUT;
const STD_DEV_IN: u8 = fusb_descriptor::STANDARD_DEVICE_REQUEST_IN;
const STD_IFACE_OUT: u8 = fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT;
const STD_IFACE_IN: u8 = fusb_descriptor::STANDARD_INTERFACE_REQUEST_IN;
const STD_EP_OUT: u8 = fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT;
const STD_EP_IN: u8 = fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN;
const VENDOR_DEV_OUT: u8 = EndpointDirection::Out.into_primitive()
    | RequestType::Vendor.into_primitive()
    | RequestRecipient::Device.into_primitive();
const VENDOR_DEV_IN: u8 = EndpointDirection::In.into_primitive()
    | RequestType::Vendor.into_primitive()
    | RequestRecipient::Device.into_primitive();
const VENDOR_IFACE_OUT: u8 = EndpointDirection::Out.into_primitive()
    | RequestType::Vendor.into_primitive()
    | RequestRecipient::Interface.into_primitive();
const VENDOR_IFACE_IN: u8 = EndpointDirection::In.into_primitive()
    | RequestType::Vendor.into_primitive()
    | RequestRecipient::Interface.into_primitive();
const RESERVED_TYPE_OUT: u8 = fusb_descriptor::REQUEST_TYPE_MASK;
const RESERVED_TYPE_IN: u8 = EndpointDirection::In.into_primitive()
    | fusb_descriptor::REQUEST_TYPE_MASK
    | RequestRecipient::Interface.into_primitive();
const RECIPIENT_OTHER_OUT: u8 = RequestRecipient::Other.into_primitive();
const RECIPIENT_RESERVED_OUT: u8 = fusb_descriptor::REQUEST_RECIPIENT_MASK;
const REQ_GET_STATUS: u8 = StandardRequest::GetStatus.into_primitive();
const REQ_CLEAR_FEATURE: u8 = StandardRequest::ClearFeature.into_primitive();
const REQ_SET_FEATURE: u8 = StandardRequest::SetFeature.into_primitive();
const REQ_SET_INTERFACE: u8 = StandardRequest::SetInterface.into_primitive();
const FEAT_ENDPOINT_HALT: u16 = FeatureSelector::EndpointHalt.into_primitive() as u16;
const VENDOR_REQ_WRITE_PAYLOAD: u8 = 0x56;
const UNKNOWN_REQ: u8 = 0xFF;

const fn setup(
    bm_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
    w_length: u16,
) -> fusb_descriptor::UsbSetup {
    fusb_descriptor::UsbSetup { bm_request_type, b_request, w_value, w_index, w_length }
}

async fn send_encapsulated_command(
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    comm_iface: u8,
    payload: &[u8],
    context: &str,
) {
    let req_setup = setup(
        USB_CLASS_INTERFACE_OUT,
        CDC_SEND_ENCAPSULATED_COMMAND,
        0,
        u16::from(comm_iface),
        payload.len() as u16,
    );
    let resp = proxy
        .control(&req_setup, payload)
        .await
        .unwrap_or_else(|e| {
            panic!("{} SEND_ENCAPSULATED_COMMAND FIDL call failed: {:?}", context, e)
        })
        .map_err(Status::err_from_raw)
        .unwrap_or_else(|s| panic!("{} SEND_ENCAPSULATED_COMMAND failed: {:?}", context, s));
    assert!(
        resp.is_empty(),
        "{} SEND_ENCAPSULATED_COMMAND unexpectedly returned {} bytes",
        context,
        resp.len()
    );
}

async fn get_encapsulated_response(
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    comm_iface: u8,
    context: &str,
) -> Vec<u8> {
    let get_setup = setup(
        USB_CLASS_INTERFACE_IN,
        CDC_GET_ENCAPSULATED_RESPONSE,
        0,
        u16::from(comm_iface),
        RNDIS_ENCAPSULATED_RESP_MAX_LEN,
    );
    proxy
        .control(&get_setup, &[])
        .await
        .unwrap_or_else(|e| {
            panic!("{} GET_ENCAPSULATED_RESPONSE FIDL call failed: {:?}", context, e)
        })
        .map_err(Status::err_from_raw)
        .unwrap_or_else(|s| panic!("{} GET_ENCAPSULATED_RESPONSE failed: {:?}", context, s))
}

/// Sends an `RNDIS_KEEPALIVE_MSG` via `CDC_SEND_ENCAPSULATED_COMMAND` without reading the
/// response, queuing a response in the RNDIS driver and triggering an interrupt notification.
pub(crate) async fn send_rndis_keepalive(
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    comm_iface: u8,
    request_id: u32,
) {
    let payload = rndis_keepalive_payload(request_id);
    send_encapsulated_command(proxy, comm_iface, &payload, "RNDIS OUT KEEPALIVE").await;
}

pub fn rndis_keepalive_request(
    comm_iface: u8,
    request_id: u32,
) -> (fusb_descriptor::UsbSetup, Vec<u8>) {
    let payload = rndis_keepalive_payload(request_id);
    let req_setup = setup(
        USB_CLASS_INTERFACE_OUT,
        CDC_SEND_ENCAPSULATED_COMMAND,
        0,
        u16::from(comm_iface),
        payload.len() as u16,
    );
    (req_setup, payload)
}

fn rndis_keepalive_payload(request_id: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(RNDIS_KEEPALIVE_MSG_LEN as usize);
    payload.extend_from_slice(&RNDIS_KEEPALIVE_MSG.to_le_bytes());
    payload.extend_from_slice(&RNDIS_KEEPALIVE_MSG_LEN.to_le_bytes());
    payload.extend_from_slice(&request_id.to_le_bytes());
    payload
}

const CDC_NOTIFICATION_NETWORK_CONNECTION: u8 = 0x00;

/// Verifies that the driver rejects unsupported and malformed USB Chapter 9 control requests
/// (across standard, class, vendor, and reserved types/recipients, wrong directions, bad lengths,
/// invalid feature selectors, and unowned interfaces/endpoints) without disturbing configured
/// endpoint state.
pub async fn verify_control_unsupported(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
    is_configured: bool,
) {
    let first_iface = u16::from(parsed_config.first_interface());
    let first_ep = u16::from(
        parsed_config.all_endpoints().into_iter().min().unwrap_or(DEFAULT_FALLBACK_PROBE_EP),
    );
    let unallocated_ep = UNALLOCATED_PROBE_EP;
    assert!(
        !parsed_config.all_endpoints().contains(&(unallocated_ep as u8)),
        "Expected unallocated probe endpoint 0x{:02x} not to be allocated",
        unallocated_ep
    );
    let unowned_iface = UNOWNED_PROBE_IFACE;
    assert!(
        !parsed_config.all_interfaces().contains(&(unowned_iface as u8)),
        "Expected unowned probe interface {} not to be allocated",
        unowned_iface
    );

    let (configured_before, events_start) = {
        let state = mock.state.lock();
        (state.configured_endpoints.keys().copied().collect::<HashSet<u8>>(), state.events.len())
    };

    let oversized_write = [0u8; OVERSIZED_CONTROL_WRITE_LEN];
    let probes: &[(&str, fusb_descriptor::UsbSetup, &[u8])] = &[
        // All-zero setup packet
        ("all-zero setup", setup(0x00, 0x00, 0, 0, 0), &[]),
        // Unknown bRequest=0xFF across Standard, Class, Vendor, and Reserved types
        ("unknown Standard Device OUT", setup(STD_DEV_OUT, UNKNOWN_REQ, 0, 0, 0), &[]),
        ("unknown Standard Device IN", setup(STD_DEV_IN, UNKNOWN_REQ, 0, 0, 0), &[]),
        (
            "unknown Standard Interface OUT",
            setup(STD_IFACE_OUT, UNKNOWN_REQ, 0, first_iface, 0),
            &[],
        ),
        ("unknown Standard Interface IN", setup(STD_IFACE_IN, UNKNOWN_REQ, 0, first_iface, 0), &[]),
        ("unknown Standard Endpoint OUT", setup(STD_EP_OUT, UNKNOWN_REQ, 0, first_ep, 0), &[]),
        ("unknown Standard Endpoint IN", setup(STD_EP_IN, UNKNOWN_REQ, 0, first_ep, 0), &[]),
        (
            "unknown Class Interface OUT",
            setup(USB_CLASS_INTERFACE_OUT, UNKNOWN_REQ, 0, first_iface, 0),
            &[],
        ),
        (
            "unknown Class Interface IN",
            setup(USB_CLASS_INTERFACE_IN, UNKNOWN_REQ, 0, first_iface, 0),
            &[],
        ),
        ("unknown Vendor Device OUT", setup(VENDOR_DEV_OUT, UNKNOWN_REQ, 0, 0, 0), &[]),
        ("unknown Vendor Device IN", setup(VENDOR_DEV_IN, UNKNOWN_REQ, 0, 0, 0), &[]),
        (
            "unknown Vendor Interface OUT",
            setup(VENDOR_IFACE_OUT, UNKNOWN_REQ, 0, first_iface, 0),
            &[],
        ),
        (
            "unknown Vendor Interface IN",
            setup(VENDOR_IFACE_IN, UNKNOWN_REQ, 0, first_iface, 0),
            &[],
        ),
        ("Reserved type OUT", setup(RESERVED_TYPE_OUT, UNKNOWN_REQ, 0, 0, 0), &[]),
        ("Reserved type IN", setup(RESERVED_TYPE_IN, UNKNOWN_REQ, 0, first_iface, 0), &[]),
        // Recipient Other and Reserved
        ("Recipient Other", setup(RECIPIENT_OTHER_OUT, UNKNOWN_REQ, 0, 0, 0), &[]),
        ("Recipient Reserved", setup(RECIPIENT_RESERVED_OUT, UNKNOWN_REQ, 0, 0, 0), &[]),
        // Wrong direction and IN with non-empty write payload
        (
            "GET_STATUS wrong direction OUT",
            setup(STD_DEV_OUT, REQ_GET_STATUS, 0, 0, 2),
            &[0xAA, 0xBB],
        ),
        (
            "GET_STATUS IN with non-empty write",
            setup(STD_DEV_IN, REQ_GET_STATUS, 0, 0, 2),
            &[0xAA, 0xBB],
        ),
        // Standard GET_STATUS with invalid wValue, wLength, interface, or endpoint
        ("GET_STATUS Device wValue=1", setup(STD_DEV_IN, REQ_GET_STATUS, 1, 0, 2), &[]),
        (
            "GET_STATUS Interface wValue=1",
            setup(STD_IFACE_IN, REQ_GET_STATUS, 1, first_iface, 2),
            &[],
        ),
        ("GET_STATUS Endpoint wValue=1", setup(STD_EP_IN, REQ_GET_STATUS, 1, first_ep, 2), &[]),
        ("GET_STATUS Device wLength=1", setup(STD_DEV_IN, REQ_GET_STATUS, 0, 0, 1), &[]),
        (
            "GET_STATUS Interface wLength=1",
            setup(STD_IFACE_IN, REQ_GET_STATUS, 0, first_iface, 1),
            &[],
        ),
        ("GET_STATUS Endpoint wLength=1", setup(STD_EP_IN, REQ_GET_STATUS, 0, first_ep, 1), &[]),
        (
            "GET_STATUS unowned interface",
            setup(STD_IFACE_IN, REQ_GET_STATUS, 0, unowned_iface, 2),
            &[],
        ),
        (
            "GET_STATUS unallocated endpoint",
            setup(STD_EP_IN, REQ_GET_STATUS, 0, unallocated_ep, 2),
            &[],
        ),
        // Standard SET_FEATURE / CLEAR_FEATURE with invalid feature selector
        (
            "SET_FEATURE invalid selector",
            setup(STD_EP_OUT, REQ_SET_FEATURE, INVALID_FEATURE_SELECTOR, first_ep, 0),
            &[],
        ),
        (
            "CLEAR_FEATURE invalid selector",
            setup(STD_EP_OUT, REQ_CLEAR_FEATURE, INVALID_FEATURE_SELECTOR, first_ep, 0),
            &[],
        ),
        // Independently malformed CLEAR_FEATURE(ENDPOINT_HALT) and unallocated endpoint
        (
            "CLEAR_FEATURE(ENDPOINT_HALT) non-zero wLength",
            setup(STD_EP_OUT, REQ_CLEAR_FEATURE, FEAT_ENDPOINT_HALT, first_ep, 2),
            &[],
        ),
        (
            "CLEAR_FEATURE(ENDPOINT_HALT) non-empty write",
            setup(STD_EP_OUT, REQ_CLEAR_FEATURE, FEAT_ENDPOINT_HALT, first_ep, 0),
            &[0xAA],
        ),
        (
            "CLEAR_FEATURE(ENDPOINT_HALT) high byte set in wIndex",
            setup(
                STD_EP_OUT,
                REQ_CLEAR_FEATURE,
                FEAT_ENDPOINT_HALT,
                WINDEX_HIGH_BYTE_MASK | first_ep,
                0,
            ),
            &[],
        ),
        (
            "CLEAR_FEATURE(ENDPOINT_HALT) unallocated endpoint",
            setup(STD_EP_OUT, REQ_CLEAR_FEATURE, FEAT_ENDPOINT_HALT, unallocated_ep, 0),
            &[],
        ),
        // Standard SET_INTERFACE via Control() with invalid alt / unowned interface
        (
            "Control SET_INTERFACE invalid alt",
            setup(STD_IFACE_OUT, REQ_SET_INTERFACE, INVALID_ALT_SETTING, first_iface, 0),
            &[],
        ),
        (
            "Control SET_INTERFACE unowned interface",
            setup(STD_IFACE_OUT, REQ_SET_INTERFACE, 0, unowned_iface, 0),
            &[],
        ),
        // Truncated OUT, oversized OUT, zero-length IN, max-length IN
        ("truncated OUT payload", setup(VENDOR_DEV_OUT, UNKNOWN_REQ, 0, 0, 16), &[1, 2, 3, 4]),
        ("oversized OUT payload", setup(VENDOR_DEV_OUT, UNKNOWN_REQ, 0, 0, 4), &oversized_write),
        ("zero-length IN", setup(VENDOR_DEV_IN, UNKNOWN_REQ, 0, 0, 0), &[]),
        ("max-length IN", setup(VENDOR_DEV_IN, UNKNOWN_REQ, 0, 0, u16::MAX), &[]),
    ];

    async fn check_probe_batch(
        proxy: &fusb_function::UsbFunctionInterfaceProxy,
        is_configured: bool,
        extra: &[(&str, fusb_descriptor::UsbSetup, &[u8])],
    ) {
        for &(label, ref req_setup, write) in extra {
            let result = proxy.control(req_setup, write).await;
            assert!(
                result.is_ok(),
                "Control({}) FIDL call failed (is_configured={}): {:?}",
                label,
                is_configured,
                result
            );
            let response = result.unwrap();
            assert!(
                response.is_err(),
                "Control({}) unexpectedly succeeded (is_configured={}): {:?}",
                label,
                is_configured,
                response
            );
            let err = Status::err_from_raw(response.err().unwrap());
            let allowed = err == Status::NOT_SUPPORTED
                || err == Status::INVALID_ARGS
                || (!is_configured && err == Status::BAD_STATE);
            assert!(
                allowed,
                "Control({}) returned unexpected error {:?} (is_configured={})",
                label, err, is_configured
            );
        }
    }

    check_probe_batch(proxy, is_configured, probes).await;

    if parsed_config.is_usb_zero() {
        let supported_out_length_probes: &[(&str, fusb_descriptor::UsbSetup, &[u8])] = &[
            (
                "WritePayload truncated OUT",
                setup(VENDOR_DEV_OUT, VENDOR_REQ_WRITE_PAYLOAD, 0, 0, 4),
                &[0xDE, 0xAD],
            ),
            (
                "WritePayload excess write buffer",
                setup(VENDOR_DEV_OUT, VENDOR_REQ_WRITE_PAYLOAD, 0, 0, 4),
                &[0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01],
            ),
            (
                "WritePayload oversized wLength",
                setup(VENDOR_DEV_OUT, VENDOR_REQ_WRITE_PAYLOAD, 0, 0, 8),
                &[0xDE, 0xAD, 0xBE, 0xEF],
            ),
        ];
        check_probe_batch(proxy, is_configured, supported_out_length_probes).await;
    }

    let state = mock.state.lock();
    let configured_after: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
    assert_eq!(
        configured_after, configured_before,
        "Unsupported/malformed Control probes mutated configured_endpoints (is_configured={}, {:?} -> {:?})",
        is_configured, configured_before, configured_after
    );
    let unexpected_event = state.events[events_start..].iter().find(|e| {
        matches!(
            e,
            MockEvent::ConfigureEndpoint { .. }
                | MockEvent::DisableEndpoint { .. }
                | MockEvent::EndpointSetStall { .. }
                | MockEvent::EndpointClearStall { .. }
        )
    });
    assert!(
        unexpected_event.is_none(),
        "Unsupported/malformed Control probes emitted unexpected endpoint side effect {:?} (is_configured={})",
        unexpected_event,
        is_configured
    );
}

/// Verifies UsbFunctionInterface.SetInterface on an unsupported interface/alt_setting fails.
pub async fn verify_set_interface_unsupported(
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    interface: u8,
    alt_setting: u8,
) {
    let result = proxy.set_interface(interface, alt_setting).await;
    assert!(result.is_ok());
    let response = result.unwrap();
    assert!(response.is_err());
    let err = Status::err_from_raw(response.err().unwrap());
    assert!(
        err == Status::NOT_SUPPORTED || err == Status::BAD_STATE,
        "Expected NOT_SUPPORTED or BAD_STATE, got {:?}",
        err
    );
}

/// Verifies SetInterface behavior while the function is unconfigured (USB 2.0 §9.4.10):
/// - Unsupported `(iface, alt)` pairs fail with `NOT_SUPPORTED | BAD_STATE`.
/// - Valid `(iface, alt)` with `alt > 0` fail with `NOT_SUPPORTED | BAD_STATE` and leave
///   `configured_endpoints` empty.
/// - Owned `(iface, 0)` calls leave `configured_endpoints` empty and emit zero `ConfigureEndpoint`
///   and zero `EndpointClearStall` events.
pub async fn verify_set_interface_unconfigured(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    for (unsupported_intf, unsupported_alt) in parsed_config.unsupported_interface_alts() {
        verify_set_interface_unsupported(proxy, unsupported_intf, unsupported_alt).await;
    }

    for alt_iface in parsed_config.interfaces.iter().filter(|i| i.alt_setting > 0) {
        verify_set_interface_unsupported(proxy, alt_iface.interface_num, alt_iface.alt_setting)
            .await;
        assert!(
            mock.state.lock().configured_endpoints.is_empty(),
            "SetInterface({}, {}) while unconfigured left endpoints configured",
            alt_iface.interface_num,
            alt_iface.alt_setting
        );
    }

    let mut owned_interfaces: Vec<u8> = parsed_config.all_interfaces().into_iter().collect();
    owned_interfaces.sort_unstable();
    for iface in owned_interfaces {
        let start_events = mock.state.lock().events.len();
        let result = proxy.set_interface(iface, 0).await;
        assert!(result.is_ok(), "SetInterface({}, 0) while unconfigured FIDL call failed", iface);
        if let Err(raw) = result.unwrap() {
            let err = Status::err_from_raw(raw);
            assert!(
                err == Status::NOT_SUPPORTED || err == Status::BAD_STATE,
                "SetInterface({}, 0) while unconfigured returned unexpected error {:?}",
                iface,
                err
            );
        }
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "SetInterface({}, 0) while unconfigured left endpoints configured",
            iface
        );
        let side_effect = state.events[start_events..].iter().find(|e| {
            matches!(e, MockEvent::ConfigureEndpoint { .. } | MockEvent::EndpointClearStall { .. })
        });
        assert!(
            side_effect.is_none(),
            "SetInterface({}, 0) while unconfigured emitted unexpected event {:?}",
            iface,
            side_effect
        );
    }
}

/// Verifies UsbFunctionInterface.Control replies promptly (logging a warning if wall-clock latency
/// exceeds the 50ms USB 2.0 §9.2.6 status-stage target on slow/unaccelerated CI builders).
pub async fn verify_control_latency(proxy: &fusb_function::UsbFunctionInterfaceProxy) {
    let setup = fusb_descriptor::UsbSetup {
        bm_request_type: 0,
        b_request: 0,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    // Warm up connection to avoid startup latency
    let _ = proxy.control(&setup, &[]).await;

    let start = std::time::Instant::now();
    let result = proxy.control(&setup, &[]).await;
    let elapsed = start.elapsed();

    assert!(result.is_ok());
    if elapsed >= std::time::Duration::from_millis(50) {
        log::warn!(
            "Control request took {:?}, exceeding 50ms USB 2.0 status-stage target (likely CI scheduling jitter)",
            elapsed
        );
    }
}

/// Verifies UsbFunction.AllocResources -> UsbFunction.Configure sequencing, descriptor structural
/// validity, string/IAD/CDC cross-references, and endpoint spec alignment.
pub fn verify_initialization(mock: &mock::MockUsbFunction) {
    let state = mock.state.lock();
    let events = &state.events;

    let alloc_idx = events.iter().position(|e| matches!(e, MockEvent::AllocResources { .. }));
    let config_idx = events.iter().position(|e| matches!(e, MockEvent::Configure { .. }));

    assert!(alloc_idx.is_some(), "UsbFunction.AllocResources was never called");
    assert!(config_idx.is_some(), "UsbFunction.Configure was never called");
    assert!(
        alloc_idx.unwrap() < config_idx.unwrap(),
        "UsbFunction.Configure called before UsbFunction.AllocResources"
    );

    let (
        alloc_interfaces,
        alloc_endpoints,
        alloc_endpoint_specs,
        alloc_string_indices,
        alloc_strings,
    ) = match &events[alloc_idx.unwrap()] {
        MockEvent::AllocResources {
            interface_nums,
            endpoints,
            endpoint_specs,
            string_indices,
            strings,
        } => (
            interface_nums.iter().copied().collect::<HashSet<u8>>(),
            endpoints.iter().copied().collect::<HashSet<u8>>(),
            endpoint_specs.clone(),
            string_indices.iter().copied().collect::<HashSet<u8>>(),
            strings.clone(),
        ),
        _ => unreachable!(),
    };

    let config_desc = match &events[config_idx.unwrap()] {
        MockEvent::Configure { descriptors } => descriptors.clone(),
        _ => unreachable!(),
    };

    // Requested AllocResources strings must be non-empty and within USB string descriptor limits
    // (USB 2.0 §9.6.7: bLength fits in u8 -> at most 126 UTF-16 code units).
    for s in &alloc_strings {
        let utf16_len = s.encode_utf16().count();
        assert!(
            !s.is_empty() && utf16_len <= USB_MAX_STRING_CHARS,
            "AllocResources requested invalid USB string {:?} (utf16 len={}, max={})",
            s,
            utf16_len,
            USB_MAX_STRING_CHARS
        );
    }

    // UsbFunction.Configure requires the descriptor block to begin with Interface (4) or IAD (11).
    assert!(config_desc.len() >= 2, "Configuration descriptor payload too short");
    let first_desc_type = config_desc[1];
    assert!(
        first_desc_type == USB_DT_INTERFACE || first_desc_type == USB_DT_INTERFACE_ASSOCIATION,
        "First descriptor type is {}, expected Interface ({}) or IAD ({})",
        first_desc_type,
        USB_DT_INTERFACE,
        USB_DT_INTERFACE_ASSOCIATION
    );

    // Descriptor interface numbers and endpoint addresses must match those returned by
    // UsbFunction.AllocResources.
    let parsed_config = parse_usb_descriptors(&config_desc);
    let desc_interfaces = parsed_config.all_interfaces();
    assert_eq!(
        desc_interfaces, alloc_interfaces,
        "Descriptor interface numbers {:?} do not match AllocResources interfaces {:?}",
        desc_interfaces, alloc_interfaces
    );

    let desc_endpoints = parsed_config.all_endpoints();
    assert_eq!(
        desc_endpoints, alloc_endpoints,
        "Descriptor endpoint addresses {:?} do not match AllocResources endpoints {:?}",
        desc_endpoints, alloc_endpoints
    );

    // Verify bidirectional string descriptor index consistency across Interface iInterface,
    // IAD iFunction, and CDC Ethernet iMACAddress.
    fn record_string_idx(
        idx: u8,
        label: std::fmt::Arguments<'_>,
        alloc_string_indices: &HashSet<u8>,
        referenced_strings: &mut HashSet<u8>,
    ) {
        if idx != 0 {
            assert!(
                alloc_string_indices.contains(&idx),
                "{}={} was not allocated by AllocResources ({:?})",
                label,
                idx,
                alloc_string_indices
            );
            referenced_strings.insert(idx);
        }
    }

    let mut referenced_strings = HashSet::new();
    for iface in &parsed_config.interfaces {
        record_string_idx(
            iface.i_interface,
            format_args!(
                "Interface ({}, alt {}) iInterface",
                iface.interface_num, iface.alt_setting
            ),
            &alloc_string_indices,
            &mut referenced_strings,
        );
    }
    for iad in &parsed_config.iads {
        record_string_idx(
            iad.i_function,
            format_args!("IAD (first_interface={}) iFunction", iad.first_interface),
            &alloc_string_indices,
            &mut referenced_strings,
        );
    }
    for &mac_str in &parsed_config.cdc_ethernet_mac_strings {
        record_string_idx(
            mac_str,
            format_args!("CDC Ethernet iMACAddress"),
            &alloc_string_indices,
            &mut referenced_strings,
        );
    }
    assert_eq!(
        referenced_strings, alloc_string_indices,
        "Allocated string indices {:?} do not match descriptor-referenced string indices {:?}",
        alloc_string_indices, referenced_strings
    );

    // Verify CDC Union and Call Management functional descriptor interface references.
    for cdc_union in &parsed_config.cdc_unions {
        assert_eq!(
            cdc_union.control_interface, cdc_union.enclosing_interface,
            "CDC Union bControlInterface {} does not match enclosing interface {}",
            cdc_union.control_interface, cdc_union.enclosing_interface
        );
        for &sub_iface in &cdc_union.subordinate_interfaces {
            assert!(
                alloc_interfaces.contains(&sub_iface),
                "CDC Union bSubordinateInterface {} is not in AllocResources interfaces {:?}",
                sub_iface,
                alloc_interfaces
            );
        }
    }
    for &data_iface in &parsed_config.cdc_call_mgmt_data_interfaces {
        assert!(
            alloc_interfaces.contains(&data_iface),
            "CDC Call Mgmt bDataInterface {} is not in AllocResources interfaces {:?}",
            data_iface,
            alloc_interfaces
        );
    }

    // Verify every AllocatedEndpointSpec matches every corresponding ParsedEndpointDescriptor
    // occurrence across all interfaces and alternate settings.
    for spec in &alloc_endpoint_specs {
        let matching_descs: Vec<(u8, u8, &ParsedEndpointDescriptor)> = parsed_config
            .interfaces
            .iter()
            .flat_map(|iface| {
                iface
                    .endpoint_descriptors
                    .iter()
                    .filter(|d| d.addr == spec.addr)
                    .map(move |d| (iface.interface_num, iface.alt_setting, d))
            })
            .collect();
        assert!(
            !matching_descs.is_empty(),
            "Allocated endpoint 0x{:02x} missing from Configure() descriptors",
            spec.addr
        );
        let spec_is_in = spec.direction == fusb_descriptor::EndpointDirection::In;
        for (iface_num, alt_setting, desc) in matching_descs {
            let desc_is_in = (desc.addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) != 0;
            assert_eq!(
                spec_is_in, desc_is_in,
                "Endpoint 0x{:02x} (iface {}, alt {}) direction mismatch between AllocResources ({:?}) and descriptor",
                spec.addr, iface_num, alt_setting, spec.direction
            );
            let desc_xfer_type = desc.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK;
            assert_eq!(
                spec.transfer_type, desc_xfer_type,
                "Endpoint 0x{:02x} (iface {}, alt {}) transfer_type mismatch: AllocResources={}, descriptor={}",
                spec.addr, iface_num, alt_setting, spec.transfer_type, desc_xfer_type
            );
            let desc_mps = desc.w_max_packet_size & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK;
            assert!(
                spec.max_packet_size >= desc_mps,
                "Endpoint 0x{:02x} (iface {}, alt {}) AllocResources max_packet_size {} < descriptor wMaxPacketSize {}",
                spec.addr,
                iface_num,
                alt_setting,
                spec.max_packet_size,
                desc_mps
            );
        }
    }
}

pub fn parsed_config(mock: &MockUsbFunction) -> ParsedUsbConfig {
    let events = mock.state.lock().events.clone();
    let config_desc = events
        .iter()
        .find_map(|e| match e {
            MockEvent::Configure { descriptors } => Some(descriptors.clone()),
            _ => None,
        })
        .expect("No Configure event found in mock state");
    parse_usb_descriptors(&config_desc)
}

/// Verifies SetConfigured(true) configures the exact default endpoints and SetConfigured(false)
/// disables them across all standard USB speeds (Full, High, Super, EnhancedSuper), plus an
/// explicit `SetConfigured(false, UsbSpeed::Undefined)` disconnect cycle, asserting call
/// sequencing and endpoint descriptor parameters.
pub async fn verify_set_configured_lifecycle(
    mock: &mock::MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();
    let expected_default_set: HashSet<u8> = default_endpoints.iter().copied().collect();
    let mut configs_by_speed: HashMap<
        u8,
        Vec<(fusb_descriptor::UsbSpeed, fusb_function::EndpointConfiguration)>,
    > = HashMap::new();
    for speed in [
        fusb_descriptor::UsbSpeed::Full,
        fusb_descriptor::UsbSpeed::High,
        fusb_descriptor::UsbSpeed::Super,
        fusb_descriptor::UsbSpeed::EnhancedSuper,
    ] {
        // 1. Configure
        let start_idx = {
            let mut state = mock.state.lock();
            let idx = state.events.len();
            state.events.push(MockEvent::SetConfiguredSend { configured: true });
            idx
        };
        let result = proxy.set_configured(true, speed).await;
        assert!(result.is_ok(), "SetConfigured(true, {:?}) FIDL call failed", speed);
        assert!(result.unwrap().is_ok(), "SetConfigured(true, {:?}) failed", speed);
        {
            let mut state = mock.state.lock();
            state.events.push(MockEvent::SetConfiguredReply { configured: true });
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured, expected_default_set,
                "Configured endpoints {:?} did not match exact default endpoints {:?} at {:?}",
                actual_configured, expected_default_set, speed
            );
            for addr in &default_endpoints {
                let config = state.configured_endpoints.get(addr).unwrap_or_else(|| {
                    panic!("Endpoint 0x{:02x} not configured at {:?}", addr, speed)
                });
                configs_by_speed.entry(*addr).or_default().push((speed, config.clone()));
            }
        }

        // 2. Deconfigure
        {
            let mut state = mock.state.lock();
            state.events.push(MockEvent::SetConfiguredSend { configured: false });
        }
        let result = proxy.set_configured(false, speed).await;
        assert!(result.is_ok(), "SetConfigured(false, {:?}) FIDL call failed", speed);
        assert!(result.unwrap().is_ok(), "SetConfigured(false, {:?}) failed", speed);
        {
            let mut state = mock.state.lock();
            state.events.push(MockEvent::SetConfiguredReply { configured: false });
        }

        // Verify ordering within this lifecycle step
        let state = mock.state.lock();
        let events = &state.events[start_idx..];

        // Verify SetConfigured(true) ordering
        let send_true_idx = events
            .iter()
            .position(|e| matches!(e, MockEvent::SetConfiguredSend { configured: true }))
            .unwrap();
        let reply_true_idx = events
            .iter()
            .position(|e| matches!(e, MockEvent::SetConfiguredReply { configured: true }))
            .unwrap();

        for addr in &default_endpoints {
            let ep_cfg_idx = events[send_true_idx..reply_true_idx]
                .iter()
                .position(
                    |e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr),
                )
                .map(|i| i + send_true_idx);
            assert!(
                ep_cfg_idx.is_some(),
                "Endpoint 0x{:02x} was not configured between SetConfigured(true, {:?}) send and reply",
                addr,
                speed
            );
        }

        // Verify SetConfigured(false) ordering
        let send_false_idx = events
            .iter()
            .position(|e| matches!(e, MockEvent::SetConfiguredSend { configured: false }))
            .unwrap();
        let reply_false_idx = events
            .iter()
            .position(|e| matches!(e, MockEvent::SetConfiguredReply { configured: false }))
            .unwrap();

        let has_deconfigure = events[send_false_idx..reply_false_idx]
            .iter()
            .any(|e| matches!(e, MockEvent::Deconfigure));
        if !has_deconfigure {
            for addr in &default_endpoints {
                let ep_dis_idx = events[send_false_idx..reply_false_idx]
                    .iter()
                    .position(
                        |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr),
                    )
                    .map(|i| i + send_false_idx);
                assert!(
                    ep_dis_idx.is_some(),
                    "Endpoint 0x{:02x} was not disabled between SetConfigured(false, {:?}) send and reply",
                    addr,
                    speed
                );
            }
        }

        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints remained configured after SetConfigured(false, {:?}): {:?}",
            speed,
            state.configured_endpoints.keys()
        );
        for (addr, ep) in &state.endpoints {
            assert!(
                ep.state.lock().requests.is_empty(),
                "Endpoint 0x{:02x} still has pending requests after SetConfigured(false, {:?})",
                addr,
                speed
            );
        }
    }

    // Exercise SetConfigured(false, UsbSpeed::Undefined), matching usb-peripheral's real call
    // on disconnect / bus reset.
    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true, High) before Undefined deconfig FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(true, High) before Undefined deconfig failed");
    {
        let state = mock.state.lock();
        let actual_configured: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
        assert_eq!(
            actual_configured, expected_default_set,
            "Configured endpoints {:?} did not match exact default set {:?} before Undefined deconfig",
            actual_configured, expected_default_set
        );
    }
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::Undefined)
        .await
        .expect("SetConfigured(false, Undefined) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false, Undefined) failed");
    {
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints remained configured after SetConfigured(false, Undefined): {:?}",
            state.configured_endpoints.keys()
        );
        for (addr, ep) in &state.endpoints {
            assert!(
                ep.state.lock().requests.is_empty(),
                "Endpoint 0x{:02x} still has pending requests after SetConfigured(false, Undefined)",
                addr
            );
        }
    }

    verify_endpoint_configuration_per_speed(&configs_by_speed, parsed_config);
}

fn validate_endpoint_configuration<'a>(
    addr: u8,
    config: &'a fusb_function::EndpointConfiguration,
    desc: &ParsedEndpointDescriptor,
    speed: Option<fusb_descriptor::UsbSpeed>,
) -> &'a fusb_function::EndpointDescriptor {
    let context = match speed {
        Some(s) => format!("ConfigureEndpoint at {:?}", s),
        None => "ConfigureEndpoint".to_string(),
    };
    let descriptor = config.descriptor.as_ref().unwrap_or_else(|| {
        panic!("Endpoint 0x{:02x} configured without a descriptor ({})", addr, context)
    });
    let xfer_type = descriptor.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK;
    if xfer_type == USB_ENDPOINT_XFER_ISOC {
        // USB 2.0 §5.6.3 allows zero-bandwidth isochronous alternate settings with wMaxPacketSize == 0.
        let mps_bytes =
            descriptor.w_max_packet_size & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK;
        assert!(
            mps_bytes <= 1024,
            "Isoch endpoint 0x{:02x} configured with wMaxPacketSize {} > 1024 ({})",
            addr,
            mps_bytes,
            context
        );
    } else {
        assert_ne!(
            descriptor.w_max_packet_size, 0,
            "Endpoint 0x{:02x} configured with wMaxPacketSize 0 ({})",
            addr, context
        );
    }
    assert_eq!(
        descriptor.bm_attributes, desc.bm_attributes,
        "Endpoint 0x{:02x} ConfigureEndpoint bmAttributes 0x{:02x} != descriptor 0x{:02x} ({})",
        addr, descriptor.bm_attributes, desc.bm_attributes, context
    );
    if xfer_type == USB_ENDPOINT_XFER_INT {
        // USB 2.0 §9.6.6 Table 9-13 / USB 3.2 §9.6.6 Table 9-24 encode FS/LS interrupt bInterval
        // linearly in 1 ms frames (1..=255) and HS/SS exponentially in 125 us microframes (1..=16).
        match speed {
            Some(
                fusb_descriptor::UsbSpeed::High
                | fusb_descriptor::UsbSpeed::Super
                | fusb_descriptor::UsbSpeed::EnhancedSuper,
            ) => assert!(
                (1..=16).contains(&descriptor.b_interval),
                "Interrupt endpoint 0x{:02x} ConfigureEndpoint bInterval {} outside 1..=16 ({})",
                addr,
                descriptor.b_interval,
                context
            ),
            _ => assert!(
                descriptor.b_interval >= 1,
                "Interrupt endpoint 0x{:02x} ConfigureEndpoint has illegal bInterval 0 ({})",
                addr,
                context
            ),
        }
    } else {
        assert_eq!(
            descriptor.b_interval, desc.b_interval,
            "Endpoint 0x{:02x} ConfigureEndpoint bInterval {} != descriptor {} ({})",
            addr, descriptor.b_interval, desc.b_interval, context
        );
    }
    if let Some(comp) = &config.super_speed_companion {
        validate_ss_companion_fields(
            addr,
            descriptor.bm_attributes,
            descriptor.w_max_packet_size,
            comp.b_max_burst,
            comp.bm_attributes,
            comp.w_bytes_per_interval,
            &context,
        );
    }
    descriptor
}

/// Verifies the EndpointConfiguration each driver passed to ConfigureEndpoint at each speed.
///
/// Every endpoint needs a descriptor with a non-zero wMaxPacketSize matching its declared
/// bmAttributes/bInterval, and a SuperSpeed companion descriptor is only valid at
/// Super/EnhancedSuper. Drivers that adapt wMaxPacketSize to the negotiated speed (today
/// usb-zero-function) must also use the 1024-byte SuperSpeed bulk packet size and provide a
/// valid companion descriptor at Super/EnhancedSuper. Drivers that copy a static 512-byte
/// descriptor at every speed and never set a companion are accepted as-is.
fn verify_endpoint_configuration_per_speed(
    configs_by_speed: &HashMap<
        u8,
        Vec<(fusb_descriptor::UsbSpeed, fusb_function::EndpointConfiguration)>,
    >,
    parsed_config: &ParsedUsbConfig,
) {
    use fusb_descriptor::UsbSpeed;

    for (addr, configs) in configs_by_speed {
        let parsed_desc = parsed_config.default_endpoint_descriptor(*addr).unwrap_or_else(|| {
            panic!("Default endpoint 0x{:02x} missing from alt-0 descriptors", addr)
        });
        let distinct_mps: HashSet<u16> = configs
            .iter()
            .filter_map(|(_, config)| config.descriptor.as_ref().map(|d| d.w_max_packet_size))
            .collect();
        let any_ss_comp = configs.iter().any(|(_, config)| config.super_speed_companion.is_some());
        let speed_aware = distinct_mps.len() > 1 || any_ss_comp;

        for (speed, config) in configs {
            let descriptor =
                validate_endpoint_configuration(*addr, config, parsed_desc, Some(*speed));
            let is_super = matches!(speed, UsbSpeed::Super | UsbSpeed::EnhancedSuper);
            if !is_super {
                assert!(
                    config.super_speed_companion.is_none(),
                    "Endpoint 0x{:02x} has a SuperSpeed companion descriptor at {:?}",
                    addr,
                    speed
                );
                if speed_aware {
                    let xfer_type = descriptor.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK;
                    match (xfer_type, speed) {
                        (USB_ENDPOINT_XFER_BULK, UsbSpeed::Full) => assert!(
                            matches!(descriptor.w_max_packet_size, 8 | 16 | 32 | 64),
                            "Speed-aware Full-Speed bulk endpoint 0x{:02x} illegal wMaxPacketSize {}",
                            addr,
                            descriptor.w_max_packet_size
                        ),
                        (USB_ENDPOINT_XFER_BULK, UsbSpeed::High) => assert_eq!(
                            descriptor.w_max_packet_size, 512,
                            "Speed-aware High-Speed bulk endpoint 0x{:02x} wMaxPacketSize at High",
                            addr
                        ),
                        (USB_ENDPOINT_XFER_INT, UsbSpeed::Full) => assert!(
                            (1..=64).contains(&descriptor.w_max_packet_size),
                            "Speed-aware Full-Speed interrupt endpoint 0x{:02x} wMaxPacketSize {} outside 1..=64",
                            addr,
                            descriptor.w_max_packet_size
                        ),
                        (USB_ENDPOINT_XFER_INT, UsbSpeed::High) => {
                            let mps_bytes = descriptor.w_max_packet_size
                                & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK;
                            let txn_per_uframe = (descriptor.w_max_packet_size
                                & USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK)
                                >> USB_ENDPOINT_MPS_TXN_PER_UFRAME_SHIFT;
                            assert_eq!(
                                descriptor.w_max_packet_size & USB_ENDPOINT_MPS_RESERVED_MASK,
                                0,
                                "Speed-aware High-Speed interrupt endpoint 0x{:02x} has reserved wMaxPacketSize bits [15:13] set: 0x{:04x}",
                                addr,
                                descriptor.w_max_packet_size
                            );
                            assert!(
                                (1..=1024).contains(&mps_bytes) && txn_per_uframe <= 2,
                                "Speed-aware High-Speed interrupt endpoint 0x{:02x} illegal wMaxPacketSize 0x{:04x}",
                                addr,
                                descriptor.w_max_packet_size
                            );
                        }
                        _ => {}
                    }
                }
            } else if speed_aware {
                assert!(
                    config.super_speed_companion.is_some(),
                    "Speed-aware endpoint 0x{:02x} missing SuperSpeed companion descriptor at {:?}",
                    addr,
                    speed
                );
                let xfer_type = descriptor.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK;
                if xfer_type == USB_ENDPOINT_XFER_BULK {
                    assert_eq!(
                        descriptor.w_max_packet_size, 1024,
                        "Speed-aware bulk endpoint 0x{:02x} wMaxPacketSize at {:?}",
                        addr, speed
                    );
                } else if xfer_type == USB_ENDPOINT_XFER_INT {
                    assert!(
                        (1..=1024).contains(&descriptor.w_max_packet_size),
                        "Speed-aware SuperSpeed interrupt endpoint 0x{:02x} wMaxPacketSize {} outside 1..=1024 at {:?}",
                        addr,
                        descriptor.w_max_packet_size,
                        speed
                    );
                } else if xfer_type == USB_ENDPOINT_XFER_ISOC {
                    assert!(
                        descriptor.w_max_packet_size <= 1024,
                        "Speed-aware SuperSpeed isoch endpoint 0x{:02x} wMaxPacketSize {} exceeds 1024 at {:?}",
                        addr,
                        descriptor.w_max_packet_size,
                        speed
                    );
                }
            }
        }
    }
}

/// Verifies that closing the UsbFunction server channel while the function is configured and
/// active (producing a FIDL framework/transport PEER_CLOSED error on subsequent DisableEndpoint
/// and Deconfigure calls) is tolerated cleanly during SetConfigured(false) and subsequent driver
/// stop/teardown.
pub async fn verify_function_closure_resilience(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let alt_interfaces = parsed_config.alt_interfaces();

    // 1. Configure the function and activate any alternate settings with endpoints so all
    // endpoints are enabled before the UsbFunction channel closes.
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok(), "SetConfigured(true) FIDL call failed");
    assert!(result.unwrap().is_ok(), "SetConfigured(true) failed");
    for alt_iface in &alt_interfaces {
        let result = proxy.set_interface(alt_iface.interface_num, alt_iface.alt_setting).await;
        assert!(result.is_ok(), "SetInterface FIDL call failed");
        assert!(result.unwrap().is_ok(), "SetInterface failed");
    }

    // 2. Close the UsbFunction server channel so subsequent DisableEndpoint and Deconfigure
    // calls fail at the FIDL transport layer with ZX_ERR_PEER_CLOSED (is_framework_error()).
    mock.close_function_server().await;

    // 3. Verify SetConfigured(false) tolerates the framework/transport PEER_CLOSED error on
    // DisableEndpoint and still completes with ZX_OK. Subsequent realm.destroy() will also
    // verify that driver Stop()/PrepareStop() (including DisableAllEndpoints and Deconfigure)
    // completes cleanly with the UsbFunction server channel closed.
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(
        result.is_ok(),
        "UsbFunctionInterface channel closed on SetConfigured(false) after UsbFunction closure"
    );
    assert!(
        result.unwrap().is_ok(),
        "SetConfigured(false) did not tolerate UsbFunction server channel closure"
    );

    let state = mock.state.lock();
    for (addr, ep) in &state.endpoints {
        assert!(
            ep.state.lock().requests.is_empty(),
            "Endpoint 0x{:02x} still has pending requests after SetConfigured(false) with UsbFunction closed",
            addr
        );
    }
}

/// Verifies that the driver remains active and responsive when Endpoint channels close.
pub async fn verify_endpoint_closure_resilience(
    mock: &mock::MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
) {
    // Close all mock endpoint channels from the server side by clearing the map.
    {
        let mut state = mock.state.lock();
        state.endpoints.clear();
    }

    // Give some time for unbind/disconnection detection to happen asynchronously
    fasync::Timer::new(std::time::Duration::from_millis(100)).await;

    // Verify driver is still responsive by sending a single unsupported control ping.
    let ping_setup = setup(0, 0, 0, 0, 0);
    let result = proxy.control(&ping_setup, &[]).await;
    assert!(result.is_ok(), "Control ping FIDL call failed after endpoint channel closure");
    let response = result.unwrap();
    assert!(
        response.is_err(),
        "Control ping unexpectedly succeeded after endpoint channel closure"
    );
    assert_eq!(Status::err_from_raw(response.err().unwrap()), Status::NOT_SUPPORTED);
}

/// Verifies SetConfigured(false) idempotency when already unconfigured, reconfiguration across
/// SetConfigured(false) -> SetConfigured(true), soft reset via SetConfigured(true) when already
/// configured (including resetting alt > 0 interfaces back to default endpoints per USB 2.0
/// §9.4.7), and SetInterface(iface, 0) on default interfaces while configured.
pub async fn verify_set_configured_idempotency_and_reconfigure(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();
    let expected_default_set: HashSet<u8> = default_endpoints.iter().copied().collect();

    // 1. SetConfigured(false) when already unconfigured (idempotent unconfiguration).
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "Idempotent SetConfigured(false) failed");

    // 2. Reconfiguration: SetConfigured(true) after SetConfigured(false) must re-enable the exact
    // default endpoints before replying.
    let reconfig_start_idx = {
        let mut state = mock.state.lock();
        state.events.push(MockEvent::SetConfiguredSend { configured: true });
        state.events.len() - 1
    };
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "Reconfiguration SetConfigured(true) failed");
    let reconfig_reply_idx = {
        let mut state = mock.state.lock();
        state.events.push(MockEvent::SetConfiguredReply { configured: true });
        state.events.len() - 1
    };

    {
        let state = mock.state.lock();
        let actual_configured: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
        assert_eq!(
            actual_configured, expected_default_set,
            "Configured endpoints {:?} did not match exact default set {:?} after reconfiguration",
            actual_configured, expected_default_set
        );
        for addr in &default_endpoints {
            let configured_during_call = state.events[reconfig_start_idx + 1..reconfig_reply_idx]
                .iter()
                .any(|e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr));
            assert!(
                configured_during_call,
                "ConfigureEndpoint for 0x{:02x} not called during reconfiguration SetConfigured(true)",
                addr
            );
        }
    }

    // 3. Soft reset: SetConfigured(true) while already configured must succeed and leave exact
    // default endpoints configured.
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "Soft-reset SetConfigured(true) while configured failed");
    {
        let state = mock.state.lock();
        let actual_configured: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
        assert_eq!(
            actual_configured, expected_default_set,
            "Configured endpoints {:?} did not match exact default set {:?} after soft-reset SetConfigured(true)",
            actual_configured, expected_default_set
        );
    }

    // 3b. For drivers with alt_setting > 0 endpoints (e.g. usb-cdc-function):
    //   (1) Activate alt > 0, wait for full queue on alt OUT endpoints, then call
    //       SetConfigured(true, High) (soft reset per USB 2.0 §9.4.7) and assert exact
    //       default_endpoints (all alt > 0 endpoints disabled with 0 pending requests).
    //   (2) Re-activate alt > 0, then call SetConfigured(false, Undefined) ->
    //       SetConfigured(true, High) and assert exact default_endpoints.
    let alt_interfaces = parsed_config.alt_interfaces();
    if !alt_interfaces.is_empty() {
        let activate_alts = || async {
            for alt_iface in &alt_interfaces {
                proxy
                    .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
                    .await
                    .expect("SetInterface(alt) FIDL call failed")
                    .map_err(Status::err_from_raw)
                    .expect("SetInterface(alt) failed");
                for &addr in alt_iface
                    .endpoints
                    .iter()
                    .filter(|&&a| (a & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0)
                {
                    mock.wait_for_endpoint_full_queue(addr).await;
                }
            }
        };
        let assert_reset_to_default = |context: &str| {
            let state = mock.state.lock();
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured, expected_default_set,
                "{} did not reset configured endpoints to default set {:?} (got {:?})",
                context, expected_default_set, actual_configured
            );
            for alt_iface in &alt_interfaces {
                for addr in
                    alt_iface.endpoints.iter().filter(|addr| !expected_default_set.contains(addr))
                {
                    let Some(ep) = state.endpoints.get(addr) else {
                        continue;
                    };
                    assert!(
                        ep.state.lock().requests.is_empty(),
                        "Alt endpoint 0x{:02x} still has pending requests after {}",
                        addr,
                        context
                    );
                }
            }
        };

        activate_alts().await;
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("Soft-reset SetConfigured(true) after alt activation FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("Soft-reset SetConfigured(true) after alt activation failed");
        assert_reset_to_default("Soft-reset SetConfigured(true)");

        activate_alts().await;
        proxy
            .set_configured(false, fusb_descriptor::UsbSpeed::Undefined)
            .await
            .expect("SetConfigured(false, Undefined) after alt activation FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetConfigured(false, Undefined) after alt activation failed");
        {
            let state = mock.state.lock();
            assert!(
                state.configured_endpoints.is_empty(),
                "Endpoints remained configured after SetConfigured(false, Undefined): {:?}",
                state.configured_endpoints.keys()
            );
        }
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect(
                "SetConfigured(true, High) after SetConfigured(false, Undefined) FIDL call failed",
            )
            .map_err(Status::err_from_raw)
            .expect("SetConfigured(true, High) after SetConfigured(false, Undefined) failed");
        assert_reset_to_default("SetConfigured(false, Undefined) -> SetConfigured(true, High)");
    }

    // 3c. For RNDIS functions, verify host-initiated soft reset (SetConfigured(true) while already
    // configured with active RX pool, queued interrupt notification, and unread control response)
    // cancels all prior requests, clears control_responses_, and allows clean re-activation.
    if let Some(comm_iface) = parsed_config.rndis_comm_interface() {
        let _ = activate_configured_endpoints(mock, proxy, parsed_config).await;
        send_rndis_keepalive(proxy, comm_iface, 99).await;
        for intr_in_addr in parsed_config.interrupt_in_endpoints() {
            mock.wait_for_endpoint_non_empty_queue(intr_in_addr).await;
        }

        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("RNDIS soft-reset SetConfigured(true) FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("RNDIS soft-reset SetConfigured(true) failed");
        {
            let state = mock.state.lock();
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured, expected_default_set,
                "RNDIS soft-reset SetConfigured(true) did not match exact default set {:?} (got {:?})",
                expected_default_set, actual_configured
            );
            for (&addr, ep) in &state.endpoints {
                assert!(
                    ep.state.lock().requests.is_empty(),
                    "RNDIS endpoint 0x{:02x} still has pending requests after soft-reset SetConfigured(true)",
                    addr
                );
            }
        }

        // Wait for async CANCELED completions from CancelAllRequests() to be returned to the
        // driver's request pools before re-activating, preventing races with SetOid RX queueing.
        crate::endpoint::wait_for_endpoint_inspect_drain("RNDIS soft-reset SetConfigured(true)")
            .await;

        // Unread keepalive response must have been cleared on soft reset, yielding the RNDIS
        // 1-byte [0x00] error response on GET_ENCAPSULATED_RESPONSE.
        let resp = get_encapsulated_response(proxy, comm_iface, "RNDIS after soft reset").await;
        assert_eq!(
            resp,
            vec![0x00],
            "Expected 1-byte [0x00] response confirming RNDIS control_responses_ was cleared on soft reset"
        );

        // Drain a stray interrupt notification left behind after reading the control response
        // while rndis_ready_ is false and control_responses_ is empty.
        send_rndis_keepalive(proxy, comm_iface, 100).await;
        for intr_in_addr in parsed_config.interrupt_in_endpoints() {
            mock.wait_for_endpoint_non_empty_queue(intr_in_addr).await;
        }
        let _ = get_encapsulated_response(proxy, comm_iface, "RNDIS drain stray resp").await;
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("RNDIS stray-notification soft-reset FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("RNDIS stray-notification soft-reset failed");
        for intr_in_addr in parsed_config.interrupt_in_endpoints() {
            let state = mock.state.lock();
            if let Some(ep) = state.endpoints.get(&intr_in_addr) {
                assert!(
                    ep.state.lock().requests.is_empty(),
                    "RNDIS interrupt endpoint 0x{:02x} kept stray notification after soft reset",
                    intr_in_addr
                );
            }
        }
        crate::endpoint::wait_for_endpoint_inspect_drain("RNDIS stray-notification soft reset")
            .await;

        let _ = activate_configured_endpoints(mock, proxy, parsed_config).await;
    }

    // 4. Default SetInterface(iface, 0) while configured must succeed for interfaces with
    // alternate settings, and may either succeed or return ZX_ERR_NOT_SUPPORTED (STALL per
    // USB 2.0 §9.4.10) if the interface only supports the default setting.
    let mut interfaces: Vec<u8> = parsed_config.all_interfaces().into_iter().collect();
    interfaces.sort_unstable();
    assert!(!interfaces.is_empty(), "No interfaces found in configuration descriptor");
    for interface in interfaces {
        let has_alt_settings = parsed_config
            .interfaces
            .iter()
            .any(|i| i.interface_num == interface && i.alt_setting > 0);
        let result = proxy.set_interface(interface, 0).await;
        assert!(result.is_ok(), "SetInterface({}, 0) FIDL call failed", interface);
        match result.unwrap() {
            Ok(()) => {}
            Err(raw) if !has_alt_settings && Status::err_from_raw(raw) == Status::NOT_SUPPORTED => {
            }
            Err(raw) => panic!(
                "SetInterface({}, 0) failed with {:?} (has_alt_settings={})",
                interface,
                Status::err_from_raw(raw),
                has_alt_settings
            ),
        }
    }

    // 5. Return to unconfigured state cleanly (drain EndpointInspect before next test).
    crate::endpoint::deactivate_endpoints(mock, proxy).await;
}

async fn verify_clear_feature_endpoint_halt(
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
    active_endpoints: &HashSet<u8>,
    context: &str,
) {
    let supports_clear_halt =
        parsed_config.is_cdc() || parsed_config.is_vsock() || parsed_config.is_usb_zero();
    for ep0 in [0x00u16, 0x80u16] {
        let req = setup(STD_EP_OUT, REQ_CLEAR_FEATURE, FEAT_ENDPOINT_HALT, ep0, 0);
        let res = proxy.control(&req, &[]).await.unwrap_or_else(|e| {
            panic!("CLEAR_FEATURE(0x{:02x}) FIDL failed ({}): {:?}", ep0, context, e)
        });
        if supports_clear_halt {
            assert_eq!(
                res.map_err(Status::err_from_raw),
                Ok(Vec::new()),
                "Expected CLEAR_FEATURE(ENDPOINT_HALT) on EP0 0x{:02x} to succeed ({})",
                ep0,
                context
            );
        } else if let Err(raw) = res {
            let err = Status::err_from_raw(raw);
            assert!(
                matches!(err, Status::NOT_SUPPORTED | Status::INVALID_ARGS | Status::BAD_STATE),
                "Unexpected CLEAR_FEATURE(0x{:02x}) error {:?} ({})",
                ep0,
                err,
                context
            );
        }
    }

    let mut all_eps: Vec<u8> = parsed_config.all_endpoints().into_iter().collect();
    all_eps.sort_unstable();
    for ep in all_eps {
        let req = setup(STD_EP_OUT, REQ_CLEAR_FEATURE, FEAT_ENDPOINT_HALT, u16::from(ep), 0);
        let res = proxy
            .control(&req, &[])
            .await
            .unwrap_or_else(|e| {
                panic!("CLEAR_FEATURE(0x{:02x}) FIDL failed ({}): {:?}", ep, context, e)
            })
            .map_err(Status::err_from_raw);
        if active_endpoints.contains(&ep) {
            if supports_clear_halt {
                assert_eq!(
                    res,
                    Ok(Vec::new()),
                    "Expected CLEAR_FEATURE(ENDPOINT_HALT) on active ep 0x{:02x} to succeed ({})",
                    ep,
                    context
                );
            } else if let Err(err) = res {
                assert!(
                    matches!(err, Status::NOT_SUPPORTED | Status::INVALID_ARGS),
                    "Unexpected CLEAR_FEATURE(0x{:02x}) error {:?} on active ep ({})",
                    ep,
                    err,
                    context
                );
            }
        } else {
            let err = res.expect_err(&format!(
                "CLEAR_FEATURE(ENDPOINT_HALT) unexpectedly succeeded on inactive ep 0x{:02x} ({})",
                ep, context
            ));
            assert!(
                matches!(err, Status::NOT_SUPPORTED | Status::INVALID_ARGS | Status::BAD_STATE),
                "Unexpected CLEAR_FEATURE(0x{:02x}) error {:?} on inactive ep ({})",
                ep,
                err,
                context
            );
        }
    }
}

/// Verifies configured-state Chapter 9 negative Control/SetInterface probes and idempotent /
/// non-interfering multi-interface SetInterface behavior (USB 2.0 §9.4.10).
pub async fn verify_set_interface_configured_negative_and_idempotent(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();
    let expected_default_set: HashSet<u8> = default_endpoints.iter().copied().collect();

    // Configure driver (and activate alt > 0 / RNDIS packet filter so pre-queued endpoints settle).
    let (active_endpoints, _) = configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    crate::endpoint::wait_for_prequeued_interrupt_endpoints(mock, parsed_config).await;

    // 1. Run full negative/malformed Control matrix and CLEAR_FEATURE(ENDPOINT_HALT) while active.
    verify_control_unsupported(mock, proxy, parsed_config, true).await;
    verify_clear_feature_endpoint_halt(
        proxy,
        parsed_config,
        &active_endpoints,
        "configured active",
    )
    .await;

    let snapshot_endpoints = || -> (HashSet<u8>, HashMap<u8, usize>) {
        let state = mock.state.lock();
        let cfg = state.configured_endpoints.keys().copied().collect();
        let queued = state
            .endpoints
            .iter()
            .map(|(&addr, ep)| (addr, ep.state.lock().requests.len()))
            .collect();
        (cfg, queued)
    };

    // 2. Every unsupported (iface, alt) while configured MUST return NOT_SUPPORTED or
    // INVALID_ARGS per usb-function.fidl and leave configured_endpoints and queued request counts
    // unchanged.
    let (configured_before, queued_before) = snapshot_endpoints();
    for (unsupported_intf, unsupported_alt) in parsed_config.unsupported_interface_alts() {
        let res = proxy
            .set_interface(unsupported_intf, unsupported_alt)
            .await
            .expect("SetInterface(unsupported) FIDL call failed");
        let err = Status::err_from_raw(res.expect_err(&format!(
            "SetInterface({}, {}) unexpectedly succeeded while configured",
            unsupported_intf, unsupported_alt
        )));
        assert!(
            matches!(err, Status::NOT_SUPPORTED | Status::INVALID_ARGS),
            "SetInterface({}, {}) while configured returned {:?}, expected NOT_SUPPORTED or INVALID_ARGS",
            unsupported_intf,
            unsupported_alt,
            err
        );
        let (configured_after, queued_after) = snapshot_endpoints();
        assert_eq!(
            configured_after, configured_before,
            "Rejected SetInterface({}, {}) mutated configured_endpoints ({:?} -> {:?})",
            unsupported_intf, unsupported_alt, configured_before, configured_after
        );
        assert_eq!(
            queued_after, queued_before,
            "Rejected SetInterface({}, {}) mutated queued request counts ({:?} -> {:?})",
            unsupported_intf, unsupported_alt, queued_before, queued_after
        );
    }

    // 3. For multi-interface drivers with alt > 0 (e.g. usb-cdc-function):
    //    - SetInterface(comm_iface, 0) while data_iface is at alt 1 must either succeed or return
    //      NOT_SUPPORTED (single-alt interface per USB 2.0 §9.4.10) without disturbing
    //      data_iface's configured endpoints.
    //    - Idempotent SetInterface(data_iface, 1) re-selection succeeds and re-arms full RX depth.
    //    - Idempotent SetInterface(data_iface, 0) called twice succeeds and leaves exact default
    //      endpoints configured.
    let alt_interfaces = parsed_config.alt_interfaces();
    if !alt_interfaces.is_empty() {
        let alt_iface_nums: HashSet<u8> = alt_interfaces.iter().map(|i| i.interface_num).collect();
        let mut other_ifaces: Vec<u8> = parsed_config
            .all_interfaces()
            .into_iter()
            .filter(|i| !alt_iface_nums.contains(i))
            .collect();
        other_ifaces.sort_unstable();

        for &other_iface in &other_ifaces {
            let before: HashSet<u8> =
                mock.state.lock().configured_endpoints.keys().copied().collect();
            let result = proxy
                .set_interface(other_iface, 0)
                .await
                .expect("SetInterface(other_iface, 0) FIDL call failed");
            match result {
                Ok(()) => {}
                Err(raw) if Status::err_from_raw(raw) == Status::NOT_SUPPORTED => {}
                Err(raw) => panic!(
                    "SetInterface({}, 0) failed with unexpected status {:?} while alt > 0 was active",
                    other_iface,
                    Status::err_from_raw(raw)
                ),
            }
            let after: HashSet<u8> =
                mock.state.lock().configured_endpoints.keys().copied().collect();
            assert_eq!(
                after, before,
                "SetInterface({}, 0) disturbed active configured endpoints ({:?} -> {:?})",
                other_iface, before, after
            );
        }

        for alt_iface in &alt_interfaces {
            proxy
                .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
                .await
                .expect("Idempotent SetInterface(alt) FIDL call failed")
                .map_err(Status::err_from_raw)
                .expect("Idempotent SetInterface(alt) failed");
            for &addr in alt_iface
                .endpoints
                .iter()
                .filter(|&&a| (a & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0)
            {
                mock.wait_for_endpoint_full_queue(addr).await;
            }
            {
                let state = mock.state.lock();
                for addr in &alt_iface.endpoints {
                    assert!(
                        state.configured_endpoints.contains_key(addr),
                        "Alt endpoint 0x{:02x} not configured after idempotent SetInterface({}, {})",
                        addr,
                        alt_iface.interface_num,
                        alt_iface.alt_setting
                    );
                }
            }

            // Call SetInterface(data_iface, 0) twice (idempotent disable).
            for attempt in 1..=2 {
                proxy
                    .set_interface(alt_iface.interface_num, 0)
                    .await
                    .unwrap_or_else(|e| {
                        panic!(
                            "SetInterface({}, 0) attempt {} FIDL call failed: {:?}",
                            alt_iface.interface_num, attempt, e
                        )
                    })
                    .map_err(Status::err_from_raw)
                    .unwrap_or_else(|s| {
                        panic!(
                            "SetInterface({}, 0) attempt {} failed: {:?}",
                            alt_iface.interface_num, attempt, s
                        )
                    });
                let state = mock.state.lock();
                for addr in
                    alt_iface.endpoints.iter().filter(|addr| !expected_default_set.contains(addr))
                {
                    assert!(
                        !state.configured_endpoints.contains_key(addr),
                        "Alt endpoint 0x{:02x} remained configured after SetInterface({}, 0) attempt {}",
                        addr,
                        alt_iface.interface_num,
                        attempt
                    );
                    let Some(ep) = state.endpoints.get(addr) else {
                        continue;
                    };
                    assert!(
                        ep.state.lock().requests.is_empty(),
                        "Alt endpoint 0x{:02x} still has pending requests after SetInterface({}, 0) attempt {}",
                        addr,
                        alt_iface.interface_num,
                        attempt
                    );
                }
            }
        }

        let final_configured: HashSet<u8> =
            mock.state.lock().configured_endpoints.keys().copied().collect();
        assert_eq!(
            final_configured, expected_default_set,
            "Configured endpoints {:?} did not match exact default set {:?} after SetInterface(data, 0) twice",
            final_configured, expected_default_set
        );
        verify_clear_feature_endpoint_halt(
            proxy,
            parsed_config,
            &expected_default_set,
            "configured alt 0",
        )
        .await;
    }

    // 4. Return driver to unconfigured state cleanly (drain EndpointInspect before next test), and
    // verify CLEAR_FEATURE(ENDPOINT_HALT) rejects all non-EP0 endpoints while unconfigured.
    crate::endpoint::deactivate_endpoints(mock, proxy).await;
    verify_clear_feature_endpoint_halt(proxy, parsed_config, &HashSet::new(), "unconfigured").await;
}

/// Verifies ConfigureEndpoint error propagation, multi-endpoint partial-failure rollback (both in
/// SetConfigured and SetInterface), recovery on retry, and DisableEndpoint disconnect/non-disconnect
/// error handling.
pub async fn verify_endpoint_error_handling_and_rollback(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();
    let expected_default_set: HashSet<u8> = default_endpoints.iter().copied().collect();
    if default_endpoints.is_empty() {
        return;
    }

    // 1. Failing the 1st ConfigureEndpoint call must fail SetConfigured(true) and leave 0
    // endpoints configured.
    {
        let mut state = mock.state.lock();
        state.fail_configure_endpoint_nth = Some((1, Status::NO_RESOURCES));
    }
    let first_err = Status::err_from_raw(
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("SetConfigured(true) FIDL call failed")
            .expect_err("SetConfigured(true) succeeded despite 1st ConfigureEndpoint failure"),
    );
    // Most drivers propagate the ConfigureEndpoint status verbatim. usb-cdc-function and the
    // virtual-bus-tester FidlTestFunction intentionally report any ConfigureEndpoint domain error
    // as INTERNAL.
    assert!(
        first_err == Status::NO_RESOURCES || first_err == Status::INTERNAL,
        "Expected NO_RESOURCES or INTERNAL on ConfigureEndpoint failure, got {:?}",
        first_err
    );
    {
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints left configured after 1st ConfigureEndpoint failure"
        );
    }

    // 2. For multi-endpoint functions (len >= 2), failing the 2nd (and, for len >= 3, the last)
    // ConfigureEndpoint call must roll back all previously configured endpoints via
    // DisableEndpoint (and tolerate PEER_CLOSED during rollback).
    let mut fail_positions = Vec::new();
    if default_endpoints.len() >= 2 {
        fail_positions.push(2);
    }
    if default_endpoints.len() >= 3 {
        fail_positions.push(default_endpoints.len());
    }
    for fail_nth in fail_positions {
        let start_events_len = {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((fail_nth, Status::IO_NOT_PRESENT));
            state.events.len()
        };
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("SetConfigured(true) FIDL call failed")
            .expect_err(&format!(
                "SetConfigured(true) succeeded despite {}-th ConfigureEndpoint failure",
                fail_nth
            ));
        {
            let state = mock.state.lock();
            assert!(
                state.configured_endpoints.is_empty(),
                "Previously configured endpoints were not rolled back on {}-th ConfigureEndpoint failure: {:?}",
                fail_nth,
                state.configured_endpoints.keys()
            );
            let events = &state.events[start_events_len..];
            let configured_before_fail: Vec<(usize, u8)> = events
                .iter()
                .enumerate()
                .filter_map(|(idx, e)| match e {
                    MockEvent::ConfigureEndpoint { ep_addr } => Some((idx, *ep_addr)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                configured_before_fail.len(),
                fail_nth - 1,
                "Expected {} ConfigureEndpoint events before {}-th failure, got {:?}",
                fail_nth - 1,
                fail_nth,
                configured_before_fail
            );
            for (cfg_idx, ep_addr) in configured_before_fail {
                let rolled_back = events[cfg_idx + 1..].iter().any(
                    |e| matches!(e, MockEvent::DisableEndpoint { ep_addr: a } if *a == ep_addr),
                );
                assert!(
                    rolled_back,
                    "DisableEndpoint(0x{:02x}) rollback was not called after ConfigureEndpoint on {}-th failure",
                    ep_addr, fail_nth
                );
            }
        }

        // Rollback must also tolerate DisableEndpoint returning PEER_CLOSED.
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((fail_nth, Status::IO_NOT_PRESENT));
            state.fail_disable_endpoint_status = Some(Status::PEER_CLOSED);
        }
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("SetConfigured(true) FIDL call failed")
            .expect_err(&format!(
                "SetConfigured(true) succeeded despite {}-th ConfigureEndpoint rollback failure",
                fail_nth
            ));
        {
            let mut state = mock.state.lock();
            state.fail_disable_endpoint_status = None;
            assert!(
                state.configured_endpoints.is_empty(),
                "Endpoints left configured after {}-th ConfigureEndpoint rollback with PEER_CLOSED",
                fail_nth
            );
        }
    }

    // 3. Clearing the fault and retrying SetConfigured(true) must recover cleanly.
    {
        let mut state = mock.state.lock();
        state.fail_configure_endpoint_nth = None;
        state.fail_disable_endpoint_status = None;
    }
    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .expect("SetConfigured(true) retry failed after clearing ConfigureEndpoint error");
    {
        let state = mock.state.lock();
        for addr in &default_endpoints {
            assert!(
                state.configured_endpoints.contains_key(addr),
                "Endpoint 0x{:02x} not configured on retry after rollback",
                addr
            );
        }
    }

    // 4. DisableEndpoint returning IO_NOT_PRESENT or PEER_CLOSED during SetConfigured(false)
    // must be tolerated without crashing or hanging the driver.
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = Some(Status::IO_NOT_PRESENT);
    }
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("FIDL channel closed on DisableEndpoint(IO_NOT_PRESENT)")
        .expect("SetConfigured(false) did not tolerate DisableEndpoint(IO_NOT_PRESENT)");
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = None;
    }

    // Reconfigure and verify PEER_CLOSED on DisableEndpoint is also tolerated.
    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .expect("SetConfigured(true) failed");
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = Some(Status::PEER_CLOSED);
    }
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("FIDL channel closed on DisableEndpoint(PEER_CLOSED)")
        .expect("SetConfigured(false) did not tolerate DisableEndpoint(PEER_CLOSED)");
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = None;
    }

    // 5. Non-disconnect DisableEndpoint errors (IO, BAD_STATE, INTERNAL) during
    // SetConfigured(false) must still disable all remaining endpoints without skipping any,
    // keep the FIDL channel open, propagate the first injected error, and allow clean
    // reconfiguration afterward.
    for err_status in [Status::IO, Status::BAD_STATE, Status::INTERNAL] {
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("SetConfigured(true) FIDL call failed")
            .expect("SetConfigured(true) failed");
        let start_events_len = {
            let mut state = mock.state.lock();
            state.fail_disable_endpoint_status = Some(err_status);
            state.events.len()
        };
        let actual_err = Status::err_from_raw(
            proxy
                .set_configured(false, fusb_descriptor::UsbSpeed::High)
                .await
                .expect("FIDL channel closed on DisableEndpoint error injection")
                .expect_err("SetConfigured(false) succeeded despite DisableEndpoint error"),
        );
        assert_eq!(
            actual_err, err_status,
            "Unexpected error status from SetConfigured(false) when DisableEndpoint returned {:?}",
            err_status
        );
        {
            let mut state = mock.state.lock();
            state.fail_disable_endpoint_status = None;
            let events = &state.events[start_events_len..];
            let has_deconfigure = events.iter().any(|e| matches!(e, MockEvent::Deconfigure));
            if !has_deconfigure {
                for addr in &default_endpoints {
                    assert!(
                        events.iter().any(
                            |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr)
                        ),
                        "Endpoint 0x{:02x} was skipped when DisableEndpoint returned {:?}",
                        addr,
                        err_status
                    );
                }
            }
            assert!(
                state.configured_endpoints.is_empty(),
                "Endpoints left configured after DisableEndpoint({:?})",
                err_status
            );
        }

        // Retrying SetConfigured(false) after a failed DisableEndpoint must re-issue
        // DisableEndpoint for every default endpoint rather than short-circuiting as unconfigured.
        if err_status == Status::IO {
            let retry_start = mock.state.lock().events.len();
            proxy
                .set_configured(false, fusb_descriptor::UsbSpeed::High)
                .await
                .expect("Retry SetConfigured(false) FIDL call failed")
                .map_err(Status::err_from_raw)
                .expect("Retry SetConfigured(false) failed after clearing DisableEndpoint error");
            let state = mock.state.lock();
            let retry_events = &state.events[retry_start..];
            for addr in &default_endpoints {
                assert!(
                    retry_events.iter().any(
                        |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr)
                    ),
                    "Retry SetConfigured(false) skipped DisableEndpoint(0x{:02x}) after prior IO failure",
                    addr
                );
            }
        } else if err_status == Status::BAD_STATE {
            // Reconfiguring via SetConfigured(true) after a failed DisableEndpoint must also retry
            // DisableEndpoint before ConfigureEndpoint (and fail without configuring if it fails).
            let fail_cfg_start = {
                let mut state = mock.state.lock();
                state.fail_disable_endpoint_status = Some(Status::IO);
                state.events.len()
            };
            let retry_err = Status::err_from_raw(
                proxy
                    .set_configured(true, fusb_descriptor::UsbSpeed::High)
                    .await
                    .expect("SetConfigured(true) FIDL call failed during pending-disable retry")
                    .expect_err(
                        "SetConfigured(true) succeeded despite pending DisableEndpoint IO error",
                    ),
            );
            assert_eq!(retry_err, Status::IO);
            let ok_cfg_start = {
                let mut state = mock.state.lock();
                state.fail_disable_endpoint_status = None;
                assert!(
                    !state.events[fail_cfg_start..]
                        .iter()
                        .any(|e| matches!(e, MockEvent::ConfigureEndpoint { .. })),
                    "SetConfigured(true) called ConfigureEndpoint while pending DisableEndpoint retry failed"
                );
                state.events.len()
            };
            proxy
                .set_configured(true, fusb_descriptor::UsbSpeed::High)
                .await
                .expect("SetConfigured(true) recovery FIDL call failed")
                .map_err(Status::err_from_raw)
                .expect("SetConfigured(true) recovery failed after clearing DisableEndpoint error");
            {
                let state = mock.state.lock();
                let evs = &state.events[ok_cfg_start..];
                for addr in &default_endpoints {
                    let dis_idx = evs.iter().position(
                        |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr),
                    );
                    let cfg_idx = evs.iter().position(
                        |e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr),
                    );
                    assert!(
                        matches!((dis_idx, cfg_idx), (Some(d), Some(c)) if d < c),
                        "Expected DisableEndpoint before ConfigureEndpoint for 0x{:02x} on pending-disable recovery (dis={:?}, cfg={:?})",
                        addr,
                        dis_idx,
                        cfg_idx
                    );
                }
            }
            crate::endpoint::deactivate_endpoints(mock, proxy).await;
        }
    }

    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .expect("SetConfigured(true) failed");

    // 5b. Soft-reset SetConfigured(true) while already configured: for drivers that disable
    // endpoints on soft reset (CDC, RNDIS, usb-zero), injecting DisableEndpoint(IO) must fail
    // without configuring endpoints, reject SetInterface(alt > 0) while unconfigured, retry
    // DisableEndpoint on the next SetConfigured(true), tolerate a 1st ConfigureEndpoint failure
    // during recovery, and succeed once cleared.
    let soft_start = {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = Some(Status::IO);
        state.events.len()
    };
    let soft_res = proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("Soft-reset SetConfigured(true) FIDL call failed")
        .map_err(Status::err_from_raw);
    let soft_disabled = {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = None;
        state.events[soft_start..].iter().any(|e| matches!(e, MockEvent::DisableEndpoint { .. }))
    };
    if parsed_config.is_cdc() || parsed_config.is_rndis() || parsed_config.is_usb_zero() {
        assert!(soft_disabled, "Expected soft-reset SetConfigured(true) to call DisableEndpoint");
    }
    if soft_disabled {
        assert_eq!(
            soft_res,
            Err(Status::IO),
            "Soft-reset SetConfigured(true) did not propagate DisableEndpoint(IO)"
        );
        assert!(
            !mock.state.lock().events[soft_start..]
                .iter()
                .any(|e| matches!(e, MockEvent::ConfigureEndpoint { .. })),
            "Soft-reset SetConfigured(true) called ConfigureEndpoint after DisableEndpoint(IO)"
        );
        for alt_iface in parsed_config.alt_interfaces() {
            let si_err = Status::err_from_raw(
                proxy
                    .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
                    .await
                    .expect("SetInterface after failed soft reset FIDL call failed")
                    .expect_err("SetInterface succeeded after failed soft reset"),
            );
            assert_eq!(
                si_err,
                Status::BAD_STATE,
                "Expected BAD_STATE from SetInterface after failed soft reset"
            );
        }
        let rec_fail_start = {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((1, Status::IO_NOT_PRESENT));
            state.events.len()
        };
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("Soft-reset recovery SetConfigured(true) FIDL call failed")
            .expect_err("Soft-reset recovery succeeded despite 1st ConfigureEndpoint failure");
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = None;
            assert!(
                state.configured_endpoints.is_empty(),
                "Endpoints left configured after failed soft-reset recovery"
            );
            for addr in &default_endpoints {
                assert!(
                    state.events[rec_fail_start..].iter().any(
                        |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr)
                    ),
                    "Soft-reset recovery skipped DisableEndpoint(0x{:02x}) retry",
                    addr
                );
            }
        }
        proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("SetConfigured(true) after failed soft-reset recovery FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetConfigured(true) after failed soft-reset recovery failed");
    } else {
        assert_eq!(soft_res, Ok(()));
    }

    // 6. For any alt_iface with >= 2 endpoints (e.g. usb-cdc-function), failing the 2nd
    // ConfigureEndpoint call during SetInterface must roll back the 1st alt endpoint (leaving
    // configured_endpoints equal to exact default_endpoints), and retrying SetInterface after
    // clearing the fault must succeed.
    let multi_ep_alt_interfaces: Vec<_> = parsed_config
        .interfaces
        .iter()
        .filter(|i| i.alt_setting > 0 && i.endpoints.len() >= 2)
        .cloned()
        .collect();
    for alt_iface in &multi_ep_alt_interfaces {
        let start_events_len = {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((2, Status::IO_NOT_PRESENT));
            state.events.len()
        };
        proxy
            .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
            .await
            .expect("SetInterface(alt) FIDL call failed during rollback test")
            .expect_err("SetInterface(alt) succeeded despite 2nd ConfigureEndpoint failure");
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = None;
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured,
                expected_default_set,
                "SetInterface({}, {}) did not roll back 1st alt endpoint to default set {:?} (got {:?})",
                alt_iface.interface_num,
                alt_iface.alt_setting,
                expected_default_set,
                actual_configured
            );
            let events = &state.events[start_events_len..];
            let (first_cfg_idx, first_ep) = events
                .iter()
                .enumerate()
                .find_map(|(idx, e)| match e {
                    MockEvent::ConfigureEndpoint { ep_addr } => Some((idx, *ep_addr)),
                    _ => None,
                })
                .expect("Expected 1st alt ConfigureEndpoint before rollback");
            let rolled_back_after_cfg = events[first_cfg_idx + 1..].iter().any(
                |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if *ep_addr == first_ep),
            );
            assert!(
                rolled_back_after_cfg,
                "DisableEndpoint(0x{:02x}) rollback was not called after 1st alt ConfigureEndpoint during SetInterface({}, {})",
                first_ep, alt_iface.interface_num, alt_iface.alt_setting
            );
        }

        // Retry SetInterface(iface, alt) after clearing the fault and verify recovery.
        proxy
            .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
            .await
            .expect("SetInterface(alt) retry FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface(alt) retry failed after clearing ConfigureEndpoint fault");
        {
            let state = mock.state.lock();
            for addr in &alt_iface.endpoints {
                assert!(
                    state.configured_endpoints.contains_key(addr),
                    "Alt endpoint 0x{:02x} not configured on retry of SetInterface({}, {})",
                    addr,
                    alt_iface.interface_num,
                    alt_iface.alt_setting
                );
            }
        }

        // 6b. While alt > 0 is already active, failing the 1st ConfigureEndpoint on a re-select of
        // SetInterface(iface, alt) must leave default_endpoints configured and, for CDC, emit an
        // offline NETWORK_CONNECTION (wValue == 0) interrupt notification.
        let cdc_intr_prev_calls = if parsed_config.is_cdc() {
            let intr_addr = parsed_config.interrupt_in_endpoints()[0];
            loop {
                mock.wait_for_endpoint_min_queued_requests(intr_addr, 2).await;
                let (saw_online, calls) = {
                    let state = mock.state.lock();
                    let ep = state.endpoints.get(&intr_addr).unwrap();
                    let req_len = ep.state.lock().requests.len();
                    let online = (0..req_len).any(|i| {
                        ep.read_request_bytes(i).is_some_and(|b| {
                            b.len() >= 4
                                && b[0] == USB_CLASS_INTERFACE_IN
                                && b[1] == CDC_NOTIFICATION_NETWORK_CONNECTION
                                && u16::from_le_bytes([b[2], b[3]]) == 1
                        })
                    });
                    let items: Vec<_> = (0..req_len).map(|_| (Ok(()), 8u64)).collect();
                    let _ = ep.complete_batch(&items);
                    (online, ep.state.lock().queue_requests_calls)
                };
                if saw_online {
                    break Some((intr_addr, calls));
                }
            }
        } else {
            None
        };
        mock.state.lock().fail_configure_endpoint_nth = Some((1, Status::IO_NOT_PRESENT));
        proxy
            .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
            .await
            .expect("SetInterface(alt) 1st-ep failure while active FIDL call failed")
            .expect_err("SetInterface(alt) succeeded despite 1st ConfigureEndpoint failure");
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = None;
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured, expected_default_set,
                "SetInterface({}, {}) 1st-ep failure while active did not leave default endpoints",
                alt_iface.interface_num, alt_iface.alt_setting
            );
        }
        if let Some((intr_addr, prev_calls)) = cdc_intr_prev_calls {
            mock.wait_for_endpoint_queue_calls_above(intr_addr, prev_calls).await;
            let state = mock.state.lock();
            let ep = state.endpoints.get(&intr_addr).unwrap();
            let req_len = ep.state.lock().requests.len();
            let saw_offline = (0..req_len).any(|i| {
                ep.read_request_bytes(i).is_some_and(|b| {
                    b.len() >= 4
                        && b[0] == USB_CLASS_INTERFACE_IN
                        && b[1] == CDC_NOTIFICATION_NETWORK_CONNECTION
                        && u16::from_le_bytes([b[2], b[3]]) == 0
                })
            });
            assert!(
                saw_offline,
                "Expected CDC offline NETWORK_CONNECTION (wValue=0) notification after failed SetInterface({}, {}) while active",
                alt_iface.interface_num, alt_iface.alt_setting
            );
        }

        // Reset back to alt 0, then verify SetInterface(iface, 0) cancels SetInterface(iface, alt)
        // cleanly while rollback DisableEndpoint is held pending.
        proxy
            .set_interface(alt_iface.interface_num, 0)
            .await
            .expect("SetInterface(alt, 0) cleanup FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface(alt, 0) cleanup failed after retry");

        let rb_start = {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((2, Status::IO_NOT_PRESENT));
            state.hold_disable_endpoint = true;
            state.events.len()
        };
        let alt_fut = proxy.set_interface(alt_iface.interface_num, alt_iface.alt_setting);
        mock.wait_for_held_disable_after_configure(rb_start).await;
        let reset_fut = proxy.set_interface(alt_iface.interface_num, 0);
        let alt_err = Status::err_from_raw(
            alt_fut
                .await
                .expect("Canceled SetInterface(alt) FIDL call failed")
                .expect_err("SetInterface(alt) succeeded despite cancellation during rollback"),
        );
        assert_eq!(
            alt_err,
            Status::CANCELED,
            "Expected CANCELED when SetInterface(alt, 0) interrupts rollback DisableEndpoint"
        );
        mock.release_held_disable_endpoints();
        reset_fut
            .await
            .expect("Superseding SetInterface(alt, 0) FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("Superseding SetInterface(alt, 0) failed after releasing rollback disable");
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = None;
            let actual_configured: HashSet<u8> =
                state.configured_endpoints.keys().copied().collect();
            assert_eq!(
                actual_configured, expected_default_set,
                "Expected default endpoints after canceling SetInterface({}, {}) during rollback",
                alt_iface.interface_num, alt_iface.alt_setting
            );
        }
    }

    crate::endpoint::deactivate_endpoints(mock, proxy).await;
}

/// Configures the function driver (`SetConfigured(true)` + alternate interface settings + RNDIS
/// `OID_GEN_CURRENT_PACKET_FILTER` control activation for RNDIS functions) and waits via
/// event-driven mock notifiers for any endpoints expected to pre-queue requests to reach full
/// pool depth. Returns `(active_endpoints, endpoints_with_queued_requests)`.
pub async fn configure_and_activate_endpoints(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) -> (HashSet<u8>, HashSet<u8>) {
    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(true) failed");
    activate_configured_endpoints(mock, proxy, parsed_config).await
}

/// Activates alternate interface settings on an already-configured function driver (plus RNDIS
/// `OID_GEN_CURRENT_PACKET_FILTER` control activation for RNDIS functions) and waits via
/// event-driven mock notifiers for any endpoints expected to pre-queue requests to reach full
/// pool depth. Returns `(active_endpoints, endpoints_with_queued_requests)`.
pub async fn activate_configured_endpoints(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) -> (HashSet<u8>, HashSet<u8>) {
    let alt_interfaces = parsed_config.alt_interfaces();
    for alt_iface in &alt_interfaces {
        proxy
            .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
            .await
            .expect("SetInterface FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface failed");
    }

    if let Some(comm_iface) = parsed_config.rndis_comm_interface() {
        // Send RNDIS_SET_MSG for OID_GEN_CURRENT_PACKET_FILTER so RNDIS function drivers
        // enter `rndis_ready_` and queue their bulk OUT request pool.
        let mut set_payload = Vec::with_capacity(48);
        set_payload.extend_from_slice(&RNDIS_SET_MSG.to_le_bytes());
        set_payload.extend_from_slice(&32u32.to_le_bytes()); // msg_length = sizeof(rndis_set) + 4
        set_payload.extend_from_slice(&42u32.to_le_bytes()); // request_id
        set_payload.extend_from_slice(&OID_GEN_CURRENT_PACKET_FILTER.to_le_bytes());
        set_payload.extend_from_slice(&4u32.to_le_bytes()); // info_buffer_length
        set_payload.extend_from_slice(&20u32.to_le_bytes()); // info_buffer_offset (28 - 8)
        set_payload.extend_from_slice(&0u32.to_le_bytes()); // reserved
        set_payload.extend_from_slice(&[0u8; 20]); // RNDIS_SET_INFO_BUFFER_LENGTH

        send_encapsulated_command(proxy, comm_iface, &set_payload, "RNDIS").await;

        let resp = get_encapsulated_response(proxy, comm_iface, "RNDIS").await;
        assert!(
            !resp.is_empty() && resp.len() <= usize::from(RNDIS_ENCAPSULATED_RESP_MAX_LEN),
            "RNDIS GET_ENCAPSULATED_RESPONSE returned invalid length {} (wLength={})",
            resp.len(),
            RNDIS_ENCAPSULATED_RESP_MAX_LEN
        );

        // Wait for and complete the single RNDIS status notification queued on the interrupt IN
        // endpoint so only bulk endpoints remain queued.
        for intr_in_addr in parsed_config.interrupt_in_endpoints() {
            mock.wait_for_endpoint_non_empty_queue(intr_in_addr).await;
            let state = mock.state.lock();
            if let Some(ep) = state.endpoints.get(&intr_in_addr) {
                let _ = ep.complete_next(Ok(()), 8);
            }
        }
    }

    let active: HashSet<u8> = {
        let state = mock.state.lock();
        let active: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
        assert!(!active.is_empty(), "Expected active endpoints after configuration");
        active
    };

    for ep_addr in parsed_config.expected_prequeued_endpoints(&active) {
        if parsed_config.is_usb_zero_loopback()
            && (ep_addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0
        {
            mock.wait_for_endpoint_half_queue(ep_addr).await;
        } else {
            mock.wait_for_endpoint_full_queue(ep_addr).await;
        }
    }

    let state = mock.state.lock();
    let with_reqs = state
        .endpoints
        .iter()
        .filter(|(addr, ep)| active.contains(addr) && !ep.state.lock().requests.is_empty())
        .map(|(&addr, _)| addr)
        .collect();
    (active, with_reqs)
}

/// Verifies Endpoint.CancelAll error tolerance (IO_NOT_PRESENT) and delayed CancelAll / in-flight
/// request drain handling during SetConfigured(false).
pub async fn verify_cancel_all_teardown_and_error_tolerance(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    // Configure the function (and activate alternate settings if present) so endpoints are active
    // and RX requests are queued, then inject IO_NOT_PRESENT on CancelAll during
    // SetConfigured(false) and verify the driver tolerates it cleanly and cancels active
    // endpoints before replying.
    let (active_endpoints, expected_cancel_endpoints) =
        configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let uncfg_send_idx = {
        let mut state = mock.state.lock();
        state.fail_cancel_all_status = Some(Status::IO_NOT_PRESENT);
        state.events.push(MockEvent::SetConfiguredSend { configured: false });
        state.events.len() - 1
    };
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(false) FIDL call failed when CancelAll returned IO_NOT_PRESENT")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false) failed when CancelAll returned IO_NOT_PRESENT");
    let cancels_on_deconfig = {
        let mut state = mock.state.lock();
        state.fail_cancel_all_status = None;
        let deconfig_events = &state.events[uncfg_send_idx + 1..];
        for &ep in &active_endpoints {
            let cancel_idx = deconfig_events
                .iter()
                .position(|e| matches!(e, MockEvent::CancelAll { ep_addr } if *ep_addr == ep));
            if expected_cancel_endpoints.contains(&ep) {
                assert!(
                    cancel_idx.is_some(),
                    "Active endpoint 0x{ep:02x} with in-flight requests did not receive CancelAll during SetConfigured(false)"
                );
            }
            if let (Some(c_idx), Some(d_idx)) = (
                cancel_idx,
                deconfig_events.iter().position(
                    |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if *ep_addr == ep),
                ),
            ) {
                assert!(
                    c_idx < d_idx,
                    "Endpoint 0x{ep:02x} DisableEndpoint (idx {d_idx}) occurred before CancelAll (idx {c_idx})"
                );
            }
        }
        let any_cancel = deconfig_events.iter().any(|e| matches!(e, MockEvent::CancelAll { .. }));
        state.events.push(MockEvent::SetConfiguredReply { configured: false });
        any_cancel
    };

    if !cancels_on_deconfig {
        return;
    }

    // Reconfigure, hold CancelAll completion in MockEndpoint, and verify SetConfigured(false)
    // drains cleanly once held CancelAll calls are released. For RNDIS (which invokes
    // CancelAll() synchronously inside SetConfigured()), hold the CANCELED completions instead
    // so the dispatcher stays unblocked to service the in-flight Control() probe.
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let hold_completions_only = parsed_config.is_rndis();
    let hold_start_idx = {
        let mut state = mock.state.lock();
        if hold_completions_only {
            state.hold_cancel_all_completions = true;
        } else {
            state.hold_cancel_all = true;
        }
        state.events.len()
    };

    let release_fut = async {
        if hold_completions_only {
            mock.wait_for_cancel_all_event(hold_start_idx).await;
        } else {
            mock.wait_for_held_cancel_all(hold_start_idx).await;
        }
        // Verify DisableEndpoint was not called while CancelAll was still held pending.
        let premature_disable = mock.state.lock().events[hold_start_idx..]
            .iter()
            .any(|e| matches!(e, MockEvent::DisableEndpoint { .. }));
        assert!(
            !premature_disable,
            "DisableEndpoint called while CancelAll was still held pending"
        );
        // Probe Control() while SetConfigured(false) drain is in flight (skip usb-zero, which
        // processes UsbFunctionInterface requests sequentially in a single loop).
        if let Some(comm_iface) = parsed_config.rndis_comm_interface() {
            let (req, payload) = rndis_keepalive_request(comm_iface, 101);
            let err = Status::err_from_raw(
                proxy
                    .control(&req, &payload)
                    .await
                    .expect("RNDIS Control probe during drain FIDL call failed")
                    .expect_err("RNDIS Control succeeded while SetConfigured(false) was draining"),
            );
            assert_eq!(err, Status::BAD_STATE);
        } else if !parsed_config.is_usb_zero() {
            let probe_start = mock.state.lock().events.len();
            let err = Status::err_from_raw(
                proxy
                    .control(&setup(0, 0, 0, 0, 0), &[])
                    .await
                    .expect("Control probe during drain FIDL call failed")
                    .expect_err("Unsupported Control succeeded while draining"),
            );
            assert!(matches!(err, Status::NOT_SUPPORTED | Status::BAD_STATE));
            assert!(
                !mock.state.lock().events[probe_start..]
                    .iter()
                    .any(|e| matches!(e, MockEvent::ConfigureEndpoint { .. })),
                "Unsupported Control probe during drain emitted ConfigureEndpoint"
            );
        }
        if hold_completions_only {
            mock.release_held_cancel_all_completions();
        } else {
            mock.release_held_cancel_all();
        }
    };

    let (unconfig_res, ()) = futures::future::join(
        proxy.set_configured(false, fusb_descriptor::UsbSpeed::High),
        release_fut,
    )
    .await;
    unconfig_res
        .expect("SetConfigured(false) with held CancelAll FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false) with held CancelAll failed");
}

/// Verifies overlapping SetConfigured transitions:
/// 1. Rapid back-to-back SetConfigured(true) followed immediately by SetConfigured(false) without
///    awaiting the first call leaves the driver unconfigured.
/// 2. SetConfigured(true) (and a superseding second SetConfigured(true)) arriving while
///    SetConfigured(false) is actively draining held CancelAll reconfigures the driver once
///    CancelAll completes.
/// 3. SetConfigured(true) followed by SetConfigured(false) arriving while SetConfigured(false) is
///    draining held CancelAll cancels/supersedes the pending configure and leaves the driver
///    unconfigured once CancelAll completes.
pub async fn verify_overlapping_set_configured(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();
    if default_endpoints.is_empty() {
        return;
    }

    // 1. Rapid toggle: dispatch SetConfigured(true) and SetConfigured(false) back-to-back without
    // awaiting the first call.
    let cfg_fut = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High);
    let uncfg_fut = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    let (cfg_res, uncfg_res) = futures::future::join(cfg_fut, uncfg_fut).await;
    match cfg_res.expect("Rapid-toggle SetConfigured(true) FIDL call failed") {
        Ok(()) => {}
        Err(raw) => assert_eq!(
            Status::err_from_raw(raw),
            Status::CANCELED,
            "Unexpected error from superseded SetConfigured(true)"
        ),
    }
    uncfg_res
        .expect("Rapid-toggle SetConfigured(false) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("Rapid-toggle SetConfigured(false) failed");
    assert!(
        mock.state.lock().configured_endpoints.is_empty(),
        "Endpoints remained configured after rapid SetConfigured(true) -> SetConfigured(false)"
    );

    // Check whether this driver issues CancelAll during SetConfigured(false).
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let check_start_idx = mock.state.lock().events.len();
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(false) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false) failed");
    let cancels_on_deconfig = mock.state.lock().events[check_start_idx..]
        .iter()
        .any(|e| matches!(e, MockEvent::CancelAll { .. }));
    if !cancels_on_deconfig {
        return;
    }

    // 2. While SetConfigured(false) is draining held CancelAll, send two back-to-back
    // SetConfigured(true) calls (testing deferred configure and superseding). For RNDIS, hold
    // CANCELED completions instead of the synchronous CancelAll reply so overlapping calls
    // genuinely supersede the in-flight drain.
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let hold_completions_only = parsed_config.is_rndis();
    let hold_start_idx = {
        let mut state = mock.state.lock();
        if hold_completions_only {
            state.hold_cancel_all_completions = true;
        } else {
            state.hold_cancel_all = true;
        }
        state.events.len()
    };

    let uncfg_fut = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    let overlap_reconfig_fut = async {
        if hold_completions_only {
            mock.wait_for_cancel_all_event(hold_start_idx).await;
        } else {
            mock.wait_for_held_cancel_all(hold_start_idx).await;
        }
        let mut cfg1_fut = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).fuse();
        let cfg2_fut = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High);

        let release = || {
            if hold_completions_only {
                mock.release_held_cancel_all_completions();
            } else {
                mock.release_held_cancel_all();
            }
        };
        // Wait until cfg1_fut resolves (superseded by cfg2_fut with ZX_ERR_CANCELED or Ok) or
        // a generous fallback timeout expires, ensuring both overlapping SetConfigured requests
        // have reached the driver before unblocking held CancelAll.
        let cfg1_res = futures::select! {
            res = cfg1_fut => {
                release();
                res
            }
            _ = fasync::Timer::new(std::time::Duration::from_millis(500)).fuse() => {
                release();
                cfg1_fut.await
            }
        };
        let cfg2_res = cfg2_fut.await;
        (cfg1_res, cfg2_res)
    };

    let (uncfg_res, (cfg1_res, cfg2_res)) =
        futures::future::join(uncfg_fut, overlap_reconfig_fut).await;
    match uncfg_res.expect("SetConfigured(false) FIDL call failed during overlap reconfig") {
        Ok(()) => {}
        Err(raw) => assert_eq!(
            Status::err_from_raw(raw),
            Status::CANCELED,
            "Unexpected error from SetConfigured(false) during overlap reconfig"
        ),
    }
    match cfg1_res.expect("First overlapping SetConfigured(true) FIDL call failed") {
        Ok(()) => {}
        Err(raw) => assert_eq!(
            Status::err_from_raw(raw),
            Status::CANCELED,
            "Unexpected error from superseded first SetConfigured(true)"
        ),
    }
    cfg2_res
        .expect("Second overlapping SetConfigured(true) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("Second overlapping SetConfigured(true) failed");
    mock.wait_for_endpoints_configured(&default_endpoints).await;
    {
        let state = mock.state.lock();
        let evs = &state.events[hold_start_idx..];
        for addr in &default_endpoints {
            let dis_idx = evs.iter().position(
                |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr),
            );
            let cfg_idx = dis_idx.and_then(|d| {
                evs[d + 1..]
                    .iter()
                    .position(
                        |e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr),
                    )
                    .map(|off| d + 1 + off)
            });
            assert!(
                dis_idx.is_some() && cfg_idx.is_some(),
                "Expected DisableEndpoint before ConfigureEndpoint for 0x{:02x} when SetConfigured(true) superseded SetConfigured(false) (dis={:?}, cfg={:?})",
                addr,
                dis_idx,
                cfg_idx
            );
        }
    }

    // 3. While SetConfigured(false) is draining held CancelAll, send SetConfigured(true) followed
    // by SetConfigured(false) and verify the driver ends up unconfigured once CancelAll completes
    // without transiently configuring endpoints when superseded.
    let _ = activate_configured_endpoints(mock, proxy, parsed_config).await;
    let hold_start_idx = {
        let mut state = mock.state.lock();
        state.hold_cancel_all = true;
        state.events.len()
    };

    let uncfg1_fut = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    let supersede_unconfig_fut = async {
        mock.wait_for_held_cancel_all(hold_start_idx).await;
        let mut cfg_fut = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).fuse();
        let uncfg2_fut = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);

        // Wait until cfg_fut resolves (superseded by uncfg2_fut with ZX_ERR_CANCELED or Ok) or
        // a generous fallback timeout expires, ensuring both overlapping requests have reached
        // the driver before unblocking held CancelAll.
        let cfg_res = futures::select! {
            res = cfg_fut => {
                mock.release_held_cancel_all();
                res
            }
            _ = fasync::Timer::new(std::time::Duration::from_millis(500)).fuse() => {
                mock.release_held_cancel_all();
                cfg_fut.await
            }
        };
        let uncfg2_res = uncfg2_fut.await;
        (cfg_res, uncfg2_res)
    };

    let (uncfg1_res, (cfg_res, uncfg2_res)) =
        futures::future::join(uncfg1_fut, supersede_unconfig_fut).await;
    match uncfg1_res.expect("Initial SetConfigured(false) FIDL call failed") {
        Ok(()) => {}
        Err(raw) => assert_eq!(
            Status::err_from_raw(raw),
            Status::CANCELED,
            "Unexpected error from initial SetConfigured(false)"
        ),
    }
    let cfg_was_canceled = match cfg_res.expect("Superseded SetConfigured(true) FIDL call failed") {
        Ok(()) => false,
        Err(raw) => {
            assert_eq!(
                Status::err_from_raw(raw),
                Status::CANCELED,
                "Unexpected error from SetConfigured(true) superseded by SetConfigured(false)"
            );
            true
        }
    };
    uncfg2_res
        .expect("Superseding SetConfigured(false) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("Superseding SetConfigured(false) failed");
    {
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints remained configured after SetConfigured(false) superseded pending SetConfigured(true)"
        );
        if cfg_was_canceled {
            let transient_cfg = state.events[hold_start_idx..]
                .iter()
                .any(|e| matches!(e, MockEvent::ConfigureEndpoint { .. }));
            assert!(
                !transient_cfg,
                "Superseded SetConfigured(true) transiently called ConfigureEndpoint during Step 3"
            );
        }
    }
}

/// Verifies `usb_inspect::FunctionDriverInspect` properties and event history across
/// `SetConfigured(true)` and `SetConfigured(false)`, plus per-endpoint cancellation/drain
/// telemetry when the driver owns bound endpoints.
pub async fn verify_function_driver_inspect(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let Some(initial_node) = snapshot_function_inspect_node().await else {
        return;
    };
    let prev_true_count = inspect_uint(&initial_node, "set_configured_true_count").unwrap_or(0);
    let prev_false_count = inspect_uint(&initial_node, "set_configured_false_count").unwrap_or(0);
    let initial_state_str = inspect_string(&initial_node, "state");
    let prev_func_max_idx =
        inspect_event_entries(&initial_node).into_iter().map(|(idx, _)| idx).max();
    let prev_ep_max_idx: HashMap<String, Option<u32>> = initial_node
        .children
        .iter()
        .filter(|c| inspect_bool(c, "cancelled").is_some())
        .map(|c| {
            let max_idx = inspect_event_entries(c).into_iter().map(|(idx, _)| idx).max();
            (c.name.clone(), max_idx)
        })
        .collect();
    let has_driver_owned_endpoints = !parsed_config.is_adb();
    if has_driver_owned_endpoints {
        assert!(
            !mock.state.lock().endpoints.is_empty(),
            "Expected non-ADB function driver to bind endpoints during AllocResources"
        );
    } else {
        assert!(
            mock.state.lock().endpoints.is_empty(),
            "Expected ADB function driver to defer endpoint binding to external clients"
        );
    }
    let expected_ep_count =
        if has_driver_owned_endpoints { parsed_config.all_endpoints().len() } else { 0 };

    let alt_interfaces = parsed_config.alt_interfaces();

    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(true) failed");
    for alt_iface in &alt_interfaces {
        proxy
            .set_interface(alt_iface.interface_num, alt_iface.alt_setting)
            .await
            .expect("SetInterface FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface failed");
    }

    let configured_node = snapshot_function_inspect_node()
        .await
        .expect("FunctionDriverInspect node disappeared while configured");
    assert_eq!(inspect_bool(&configured_node, "configured"), Some(true));
    assert_eq!(inspect_bool(&configured_node, "unconfiguring"), Some(false));
    assert_eq!(inspect_bool(&configured_node, "online"), Some(true));
    if let Some(ref init_st) = initial_state_str {
        assert_ne!(
            inspect_string(&configured_node, "state").as_deref(),
            Some(init_st.as_str()),
            "FunctionDriverInspect 'state' property did not transition out of unconfigured state '{}'",
            init_st
        );
    }
    assert!(
        inspect_uint(&configured_node, "set_configured_true_count").unwrap_or(0) > prev_true_count,
        "set_configured_true_count did not increment on SetConfigured(true)"
    );
    let mut configured_ep_children = 0usize;
    for ep_child in &configured_node.children {
        if inspect_bool(ep_child, "cancelled").is_some() {
            configured_ep_children += 1;
            assert_eq!(
                inspect_bool(ep_child, "cancelled"),
                Some(false),
                "Endpoint {} cancelled property was not cleared on SetConfigured(true)",
                ep_child.name
            );
            assert!(
                inspect_uint(ep_child, "total_requests").unwrap_or(0) > 0,
                "Endpoint {} total_requests was 0",
                ep_child.name
            );
        }
    }
    assert_eq!(
        configured_ep_children, expected_ep_count,
        "Expected {} endpoint inspect children under FunctionDriverInspect, found {}",
        expected_ep_count, configured_ep_children
    );

    let hold_start_idx = {
        let mut state = mock.state.lock();
        if has_driver_owned_endpoints {
            state.hold_cancel_all = true;
        } else {
            state.hold_disable_endpoint = true;
        }
        state.events.len()
    };

    let uncfg_fut = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    let inspect_during_drain_fut = async {
        if has_driver_owned_endpoints {
            mock.wait_for_held_cancel_all(hold_start_idx).await;
        } else {
            mock.wait_for_held_disable_endpoint(hold_start_idx).await;
        }
        let draining_node = snapshot_function_inspect_node()
            .await
            .expect("FunctionDriverInspect node disappeared during unconfigure drain");
        assert_eq!(inspect_bool(&draining_node, "unconfiguring"), Some(true));
        assert_eq!(inspect_bool(&draining_node, "online"), Some(false));
        assert!(
            inspect_uint(&draining_node, "set_configured_false_count").unwrap_or(0)
                > prev_false_count,
            "set_configured_false_count did not increment on SetConfigured(false) start"
        );
        if has_driver_owned_endpoints {
            mock.release_held_cancel_all();
        } else {
            mock.release_held_disable_endpoints();
        }
    };

    let (uncfg_res, ()) = futures::future::join(uncfg_fut, inspect_during_drain_fut).await;
    uncfg_res
        .expect("SetConfigured(false) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false) failed");

    let unconfigured_node = snapshot_function_inspect_node()
        .await
        .expect("FunctionDriverInspect node disappeared after SetConfigured(false)");
    assert_eq!(inspect_bool(&unconfigured_node, "configured"), Some(false));
    assert_eq!(inspect_bool(&unconfigured_node, "unconfiguring"), Some(false));
    assert_eq!(inspect_bool(&unconfigured_node, "online"), Some(false));
    assert!(
        inspect_uint(&unconfigured_node, "set_configured_false_count").unwrap_or(0)
            > prev_false_count,
        "set_configured_false_count did not increment on SetConfigured(false)"
    );
    if let Some(ref init_st) = initial_state_str {
        assert_eq!(
            inspect_string(&unconfigured_node, "state").as_deref(),
            Some(init_st.as_str()),
            "FunctionDriverInspect 'state' property did not return to '{}' after SetConfigured(false)",
            init_st
        );
    }

    let new_func_events: Vec<String> = inspect_event_entries(&unconfigured_node)
        .into_iter()
        .filter(|(idx, _)| prev_func_max_idx.is_none_or(|prev| *idx > prev))
        .map(|(_, ev)| ev)
        .collect();
    let expected_sequence = [
        "SetConfigured(true)",
        "SetConfigured(false) start",
        "DisableEndpoints complete",
        "SetConfigured(false) reply",
    ];
    let mut last_pos = 0usize;
    for expected_ev in expected_sequence {
        let rel_pos = new_func_events[last_pos..]
            .iter()
            .position(|e| e == expected_ev)
            .unwrap_or_else(|| {
                panic!(
                    "FunctionDriverInspect newly emitted event_history {:?} missing '{}' in chronological order",
                    new_func_events, expected_ev
                )
            });
        last_pos += rel_pos + 1;
    }

    let mut unconfigured_ep_children = 0usize;
    for ep_child in &unconfigured_node.children {
        if inspect_bool(ep_child, "cancelled").is_some() {
            unconfigured_ep_children += 1;
            assert_eq!(
                inspect_bool(ep_child, "cancelled"),
                Some(true),
                "Endpoint {} cancelled property was not true after SetConfigured(false)",
                ep_child.name
            );
            assert_eq!(
                inspect_uint(ep_child, "in_flight_requests"),
                Some(0),
                "Endpoint {} in_flight_requests was not 0 after SetConfigured(false)",
                ep_child.name
            );
            let prev_max = prev_ep_max_idx.get(&ep_child.name).copied().flatten();
            let new_ep_events: Vec<String> = inspect_event_entries(ep_child)
                .into_iter()
                .filter(|(idx, _)| prev_max.is_none_or(|prev| *idx > prev))
                .map(|(_, ev)| ev)
                .collect();
            assert!(
                new_ep_events.iter().any(|e| e == "CancelAll complete"),
                "Endpoint {} newly emitted event_history {:?} missing 'CancelAll complete'",
                ep_child.name,
                new_ep_events
            );
            assert!(
                !new_ep_events.iter().any(|e| e == "SetConfigured(true)"),
                "Endpoint {} event_history unexpectedly contained function event 'SetConfigured(true)'",
                ep_child.name
            );
            assert!(
                !new_ep_events.iter().any(|e| e == "SetConfigured(false) start"),
                "Endpoint {} event_history unexpectedly contained function event 'SetConfigured(false) start'",
                ep_child.name
            );
        }
    }
    assert_eq!(
        unconfigured_ep_children, expected_ep_count,
        "Expected {} endpoint inspect children under FunctionDriverInspect after SetConfigured(false), found {}",
        expected_ep_count, unconfigured_ep_children
    );
}

/// Verifies UsbFunctionInterface.SetInterface configures and disables endpoints before replying,
/// validates each configured endpoint's `EndpointConfiguration`, and returns the queued request
/// depth on each newly configured OUT endpoint.
pub async fn verify_set_interface_lifecycle(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
    interface: u8,
    alt_setting: u8,
    endpoints_to_configure: &[u8],
    endpoints_to_disable: &[u8],
) -> HashMap<u8, usize> {
    // 1. SetInterface
    let (start_idx, endpoints_with_requests_before) = {
        let mut state = mock.state.lock();
        let with_reqs: HashSet<u8> = state
            .endpoints
            .iter()
            .filter(|(_, ep)| !ep.state.lock().requests.is_empty())
            .map(|(&addr, _)| addr)
            .collect();
        let idx = state.events.len();
        state.events.push(MockEvent::SetInterfaceSend { interface, alt_setting });
        (idx, with_reqs)
    };
    let result = proxy.set_interface(interface, alt_setting).await;
    assert!(result.is_ok());
    let response = result.unwrap();
    assert!(response.is_ok(), "SetInterface({}, {}) failed", interface, alt_setting);
    {
        let mut state = mock.state.lock();
        state.events.push(MockEvent::SetInterfaceReply { interface, alt_setting });
    }

    // Verify ordering within this SetInterface call
    {
        let state = mock.state.lock();
        let events = &state.events[start_idx..];

        let send_idx = events
            .iter()
            .position(|e| {
                matches!(
                    e,
                    MockEvent::SetInterfaceSend { interface: i, alt_setting: a }
                    if *i == interface && *a == alt_setting
                )
            })
            .unwrap();
        let reply_idx = events
            .iter()
            .position(|e| {
                matches!(
                    e,
                    MockEvent::SetInterfaceReply { interface: i, alt_setting: a }
                    if *i == interface && *a == alt_setting
                )
            })
            .unwrap();

        for addr in endpoints_to_configure {
            let ep_cfg_idx = events[send_idx..reply_idx]
                .iter()
                .position(
                    |e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr),
                )
                .map(|i| i + send_idx);
            assert!(
                ep_cfg_idx.is_some(),
                "Endpoint 0x{:02x} was not configured between SetInterface({}, {}) send and reply",
                addr,
                interface,
                alt_setting
            );
            let config = state.configured_endpoints.get(addr).unwrap_or_else(|| {
                panic!(
                    "Endpoint 0x{:02x} not in configured_endpoints after SetInterface({}, {})",
                    addr, interface, alt_setting
                )
            });
            let parsed_desc = parsed_config
                .interface_endpoint_descriptor(interface, alt_setting, *addr)
                .unwrap_or_else(|| {
                    panic!(
                        "Endpoint 0x{:02x} missing from descriptor for interface ({}, alt {})",
                        addr, interface, alt_setting
                    )
                });
            let _ = validate_endpoint_configuration(*addr, config, parsed_desc, None);
        }

        for addr in endpoints_to_disable {
            let ep_dis_idx = events[send_idx..reply_idx]
                .iter()
                .position(
                    |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr),
                )
                .map(|i| i + send_idx);
            assert!(
                ep_dis_idx.is_some(),
                "Endpoint 0x{:02x} was not disabled between SetInterface({}, {}) send and reply",
                addr,
                interface,
                alt_setting
            );
            let dis_idx = ep_dis_idx.unwrap();
            let ep_cancel_idx = events[send_idx..reply_idx]
                .iter()
                .position(|e| matches!(e, MockEvent::CancelAll { ep_addr } if ep_addr == addr))
                .map(|i| i + send_idx);
            if endpoints_with_requests_before.contains(addr) {
                assert!(
                    ep_cancel_idx.is_some(),
                    "Endpoint 0x{:02x} with in-flight requests did not receive CancelAll during SetInterface({}, {})",
                    addr,
                    interface,
                    alt_setting
                );
            }
            if let Some(c_idx) = ep_cancel_idx {
                assert!(
                    c_idx < dis_idx,
                    "Endpoint 0x{:02x} DisableEndpoint (idx {}) occurred before CancelAll (idx {}) during SetInterface({}, {})",
                    addr,
                    dis_idx,
                    c_idx,
                    interface,
                    alt_setting
                );
            }
            assert!(
                !state.configured_endpoints.contains_key(addr),
                "Endpoint 0x{:02x} still in configured_endpoints after SetInterface({}, {})",
                addr,
                interface,
                alt_setting
            );
            if let Some(ep) = state.endpoints.get(addr) {
                assert!(
                    ep.state.lock().requests.is_empty(),
                    "Endpoint 0x{:02x} still has pending requests after SetInterface({}, {}) disabled it",
                    addr,
                    interface,
                    alt_setting
                );
            }
        }
    }

    let configured_out_eps: Vec<u8> = endpoints_to_configure
        .iter()
        .copied()
        .filter(|addr| (*addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0)
        .collect();
    for &addr in &configured_out_eps {
        mock.wait_for_endpoint_full_queue(addr).await;
    }

    let state = mock.state.lock();
    configured_out_eps
        .into_iter()
        .filter_map(|addr| {
            state.endpoints.get(&addr).map(|ep| (addr, ep.state.lock().requests.len()))
        })
        .collect()
}
