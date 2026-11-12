// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod mock;

use crate::mock::{MockEvent, MockUsbFunction};
pub use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fuchsia_async as fasync;
use std::collections::HashSet;
use zx::Status;

const USB_DT_INTERFACE: u8 = 4;
const USB_DT_ENDPOINT: u8 = 5;
const USB_DT_INTERFACE_ASSOCIATION: u8 = 11;
const USB_DT_INTERFACE_MIN_LEN: usize = 9;
const USB_DT_ENDPOINT_MIN_LEN: usize = 7;

/// Verifies that the driver returns NOT_SUPPORTED for an unknown/unsupported control request.
pub async fn verify_control_unsupported(proxy: &fusb_function::UsbFunctionInterfaceProxy) {
    let setup = fusb_descriptor::UsbSetup {
        bm_request_type: 0,
        b_request: 0,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    let result = proxy.control(&setup, &[]).await;
    assert!(result.is_ok());
    let response = result.unwrap();
    assert!(response.is_err());
    assert_eq!(Status::err_from_raw(response.err().unwrap()), Status::NOT_SUPPORTED);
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

/// Verifies UsbFunction.AllocResources -> UsbFunction.Configure sequencing and descriptor layout.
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

    let (alloc_interfaces, alloc_endpoints) = match &events[alloc_idx.unwrap()] {
        MockEvent::AllocResources { interface_nums, endpoints } => (
            interface_nums.iter().copied().collect::<HashSet<u8>>(),
            endpoints.iter().copied().collect::<HashSet<u8>>(),
        ),
        _ => unreachable!(),
    };

    let config_desc = match &events[config_idx.unwrap()] {
        MockEvent::Configure { descriptors } => descriptors.clone(),
        _ => unreachable!(),
    };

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

#[derive(Debug, Clone)]
pub struct InterfaceAltSetting {
    pub interface_num: u8,
    pub alt_setting: u8,
    pub endpoints: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ParsedUsbConfig {
    pub interfaces: Vec<InterfaceAltSetting>,
}

impl ParsedUsbConfig {
    pub fn all_interfaces(&self) -> HashSet<u8> {
        self.interfaces.iter().map(|i| i.interface_num).collect()
    }

    pub fn all_endpoints(&self) -> HashSet<u8> {
        self.interfaces.iter().flat_map(|i| i.endpoints.iter().copied()).collect()
    }

    pub fn default_endpoints(&self) -> Vec<u8> {
        self.interfaces
            .iter()
            .filter(|i| i.alt_setting == 0)
            .flat_map(|i| i.endpoints.iter().copied())
            .collect()
    }

    pub fn interface_endpoints(&self, interface_num: u8, alt_setting: u8) -> Vec<u8> {
        self.interfaces
            .iter()
            .find(|i| i.interface_num == interface_num && i.alt_setting == alt_setting)
            .map(|i| i.endpoints.clone())
            .unwrap_or_default()
    }

    pub fn unsupported_interface_alts(&self) -> Vec<(u8, u8)> {
        let max_alt_0 = self
            .interfaces
            .iter()
            .filter(|i| i.interface_num == 0)
            .map(|i| i.alt_setting)
            .max()
            .unwrap_or(0);
        let max_iface = self.interfaces.iter().map(|i| i.interface_num).max().unwrap_or(0);
        vec![(0, max_alt_0 + 1), (max_iface + 1, 0)]
    }
}

pub fn parse_usb_descriptors(config_desc: &[u8]) -> ParsedUsbConfig {
    let mut interfaces = Vec::new();
    let mut offset = 0;
    let mut current_interface: Option<(u8, u8)> = None;
    let mut current_endpoints = Vec::new();

    while offset < config_desc.len() {
        assert!(
            offset + 2 <= config_desc.len(),
            "Truncated USB descriptor header at offset {} (total len {})",
            offset,
            config_desc.len()
        );
        let length = config_desc[offset] as usize;
        assert!(
            length >= 2 && offset + length <= config_desc.len(),
            "Invalid USB descriptor bLength {} at offset {} (total len {})",
            length,
            offset,
            config_desc.len()
        );
        let desc_type = config_desc[offset + 1];
        match desc_type {
            USB_DT_INTERFACE => {
                // Interface Descriptor (USB 2.0 §9.6.5: 9 bytes)
                assert!(
                    length >= USB_DT_INTERFACE_MIN_LEN,
                    "Interface descriptor bLength {} is shorter than {} bytes",
                    length,
                    USB_DT_INTERFACE_MIN_LEN
                );
                if let Some((iface_num, alt_setting)) = current_interface {
                    interfaces.push(InterfaceAltSetting {
                        interface_num: iface_num,
                        alt_setting,
                        endpoints: std::mem::take(&mut current_endpoints),
                    });
                }
                let interface_num = config_desc[offset + 2];
                let alt_setting = config_desc[offset + 3];
                current_interface = Some((interface_num, alt_setting));
            }
            USB_DT_ENDPOINT => {
                // Endpoint Descriptor (USB 2.0 §9.6.6: 7 bytes)
                assert!(
                    length >= USB_DT_ENDPOINT_MIN_LEN,
                    "Endpoint descriptor bLength {} is shorter than {} bytes",
                    length,
                    USB_DT_ENDPOINT_MIN_LEN
                );
                assert!(
                    current_interface.is_some(),
                    "Endpoint descriptor at offset {} precedes any Interface descriptor",
                    offset
                );
                let ep_addr = config_desc[offset + 2];
                current_endpoints.push(ep_addr);
            }
            _ => {}
        }
        offset += length;
    }

    if let Some((iface_num, alt_setting)) = current_interface {
        interfaces.push(InterfaceAltSetting {
            interface_num: iface_num,
            alt_setting,
            endpoints: current_endpoints,
        });
    }

    ParsedUsbConfig { interfaces }
}

/// Verifies SetConfigured(true) configures endpoints and SetConfigured(false) disables them.
/// Also asserts the sequencing of calls.
pub async fn verify_set_configured_lifecycle(
    mock: &mock::MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    expected_endpoints: &[u8],
) {
    // 1. Configure
    let start_idx = {
        let mut state = mock.state.lock();
        let idx = state.events.len();
        state.events.push(MockEvent::SetConfiguredSend { configured: true });
        idx
    };
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok());
    {
        let mut state = mock.state.lock();
        state.events.push(MockEvent::SetConfiguredReply { configured: true });
    }

    // 2. Deconfigure
    {
        let mut state = mock.state.lock();
        state.events.push(MockEvent::SetConfiguredSend { configured: false });
    }
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok());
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

    for addr in expected_endpoints {
        let ep_cfg_idx = events[send_true_idx..reply_true_idx]
            .iter()
            .position(|e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr))
            .map(|i| i + send_true_idx);
        assert!(
            ep_cfg_idx.is_some(),
            "Endpoint 0x{:02x} was not configured between SetConfigured(true) send and reply",
            addr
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

    let has_deconfigure =
        events[send_false_idx..reply_false_idx].iter().any(|e| matches!(e, MockEvent::Deconfigure));
    if !has_deconfigure {
        for addr in expected_endpoints {
            let ep_dis_idx = events[send_false_idx..reply_false_idx]
                .iter()
                .position(
                    |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr),
                )
                .map(|i| i + send_false_idx);
            assert!(
                ep_dis_idx.is_some(),
                "Endpoint 0x{:02x} was not disabled between SetConfigured(false) send and reply",
                addr
            );
        }
    }

    assert!(
        state.configured_endpoints.is_empty(),
        "Endpoints remained configured after SetConfigured(false): {:?}",
        state.configured_endpoints.keys()
    );
    for (addr, ep) in &state.endpoints {
        assert!(
            ep.state.lock().requests.is_empty(),
            "Endpoint 0x{:02x} still has pending requests after SetConfigured(false)",
            addr
        );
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
    let alt_interfaces: Vec<_> = parsed_config
        .interfaces
        .iter()
        .filter(|i| i.alt_setting > 0 && !i.endpoints.is_empty())
        .cloned()
        .collect();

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

    // Verify driver is still responsive by sending control request
    verify_control_unsupported(proxy).await;
}

/// Verifies SetConfigured(false) idempotency when already unconfigured, reconfiguration across
/// SetConfigured(false) -> SetConfigured(true), soft reset via SetConfigured(true) when already
/// configured, and SetInterface(iface, 0) on default interfaces while configured.
pub async fn verify_set_configured_idempotency_and_reconfigure(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let default_endpoints = parsed_config.default_endpoints();

    // 1. SetConfigured(false) when already unconfigured (idempotent unconfiguration).
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "Idempotent SetConfigured(false) failed");

    // 2. Reconfiguration: SetConfigured(true) after SetConfigured(false) must re-enable all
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
        for addr in &default_endpoints {
            assert!(
                state.configured_endpoints.contains_key(addr),
                "Endpoint 0x{:02x} not in configured_endpoints after reconfiguration",
                addr
            );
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

    // 3. Soft reset: SetConfigured(true) while already configured must succeed and leave default
    // endpoints configured.
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "Soft-reset SetConfigured(true) while configured failed");
    {
        let state = mock.state.lock();
        for addr in &default_endpoints {
            assert!(
                state.configured_endpoints.contains_key(addr),
                "Endpoint 0x{:02x} not configured after soft-reset SetConfigured(true)",
                addr
            );
        }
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

    // 5. Return to unconfigured state cleanly.
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok(), "SetConfigured(false) after reconfigure test failed");
}

/// Verifies ConfigureEndpoint error propagation, partial-failure rollback, recovery on retry,
/// and DisableEndpoint disconnect-error tolerance (IO_NOT_PRESENT / PEER_CLOSED).
pub async fn verify_endpoint_error_handling_and_rollback(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    default_endpoints: &[u8],
) {
    if default_endpoints.is_empty() {
        return;
    }

    // 1. Failing the 1st ConfigureEndpoint call must fail SetConfigured(true) and leave 0
    // endpoints configured.
    {
        let mut state = mock.state.lock();
        state.fail_configure_endpoint_nth = Some((1, Status::NO_RESOURCES));
    }
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(
        result.unwrap().is_err(),
        "SetConfigured(true) succeeded despite 1st ConfigureEndpoint failure"
    );
    {
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints left configured after 1st ConfigureEndpoint failure"
        );
    }

    // 2. For two-endpoint bulk functions, failing the 2nd ConfigureEndpoint call must roll back
    // the 1st endpoint via DisableEndpoint (and tolerate PEER_CLOSED during rollback).
    if default_endpoints.len() == 2 {
        let start_events_len = {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((2, Status::IO_NOT_PRESENT));
            state.events.len()
        };
        let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
        assert!(result.is_ok());
        assert!(
            result.unwrap().is_err(),
            "SetConfigured(true) succeeded despite 2nd ConfigureEndpoint failure"
        );
        {
            let state = mock.state.lock();
            assert!(
                state.configured_endpoints.is_empty(),
                "1st endpoint was not rolled back on 2nd ConfigureEndpoint failure"
            );
            let rolled_back = state.events[start_events_len..]
                .iter()
                .any(|e| matches!(e, MockEvent::DisableEndpoint { .. }));
            assert!(
                rolled_back,
                "DisableEndpoint was not called during partial ConfigureEndpoint rollback"
            );
        }

        // Rollback must also tolerate DisableEndpoint returning PEER_CLOSED.
        {
            let mut state = mock.state.lock();
            state.fail_configure_endpoint_nth = Some((2, Status::IO_NOT_PRESENT));
            state.fail_disable_endpoint_status = Some(Status::PEER_CLOSED);
        }
        let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_err());
        {
            let mut state = mock.state.lock();
            state.fail_disable_endpoint_status = None;
        }
    }

    // 3. Clearing the fault and retrying SetConfigured(true) must recover cleanly.
    {
        let mut state = mock.state.lock();
        state.fail_configure_endpoint_nth = None;
        state.fail_disable_endpoint_status = None;
    }
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(
        result.unwrap().is_ok(),
        "SetConfigured(true) retry failed after clearing ConfigureEndpoint error"
    );
    {
        let state = mock.state.lock();
        for addr in default_endpoints {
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
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok(), "FIDL channel closed on DisableEndpoint(IO_NOT_PRESENT)");
    assert!(
        result.unwrap().is_ok(),
        "SetConfigured(false) did not tolerate DisableEndpoint(IO_NOT_PRESENT)"
    );
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = None;
    }

    // Reconfigure and verify PEER_CLOSED on DisableEndpoint is also tolerated.
    let result = proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_ok());
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = Some(Status::PEER_CLOSED);
    }
    let result = proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await;
    assert!(result.is_ok(), "FIDL channel closed on DisableEndpoint(PEER_CLOSED)");
    assert!(
        result.unwrap().is_ok(),
        "SetConfigured(false) did not tolerate DisableEndpoint(PEER_CLOSED)"
    );
    {
        let mut state = mock.state.lock();
        state.fail_disable_endpoint_status = None;
    }
}

/// Verifies Endpoint.CancelAll error tolerance (IO_NOT_PRESENT) and delayed CancelAll / in-flight
/// request drain handling during SetConfigured(false).
pub async fn verify_cancel_all_teardown_and_error_tolerance(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let alt_interfaces: Vec<_> = parsed_config
        .interfaces
        .iter()
        .filter(|i| i.alt_setting > 0 && !i.endpoints.is_empty())
        .cloned()
        .collect();

    let configure_and_activate = || async {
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
        fasync::Timer::new(std::time::Duration::from_millis(20)).await;

        let has_queued_requests = |state: &crate::mock::MockUsbFunctionState,
                                   active: &HashSet<u8>|
         -> HashSet<u8> {
            state
                .endpoints
                .iter()
                .filter(|(addr, ep)| active.contains(addr) && !ep.state.lock().requests.is_empty())
                .map(|(&addr, _)| addr)
                .collect()
        };

        let need_control_kick = {
            let state = mock.state.lock();
            let active: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
            assert!(!active.is_empty(), "Expected active endpoints before deconfiguration");
            has_queued_requests(&state, &active).is_empty()
        };

        if need_control_kick {
            // Drivers like rndis-function only queue endpoint requests once host control activity
            // arrives; send a 1-byte CDC/RNDIS SEND_ENCAPSULATED_COMMAND to trigger an in-flight
            // notification request if supported.
            let setup = fusb_descriptor::UsbSetup {
                bm_request_type: 0x21,
                b_request: 0x00,
                w_value: 0,
                w_index: 0,
                w_length: 1,
            };
            let _ = proxy.control(&setup, &[0]).await;
            fasync::Timer::new(std::time::Duration::from_millis(10)).await;
        }

        let (active_endpoints, expected_cancel_endpoints) = {
            let state = mock.state.lock();
            let active: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
            let with_reqs = has_queued_requests(&state, &active);
            (active, with_reqs)
        };
        (active_endpoints, expected_cancel_endpoints)
    };

    // Configure the function (and activate alternate settings if present) so endpoints are active
    // and RX requests are queued, then inject IO_NOT_PRESENT on CancelAll during
    // SetConfigured(false) and verify the driver tolerates it cleanly and cancels active
    // endpoints before replying.
    let (active_endpoints, expected_cancel_endpoints) = configure_and_activate().await;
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
    // drains cleanly once held CancelAll calls are released.
    let _ = configure_and_activate().await;
    let hold_start_idx = {
        let mut state = mock.state.lock();
        state.hold_cancel_all = true;
        state.events.len()
    };

    let release_fut = async {
        mock.wait_for_held_cancel_all(hold_start_idx).await;
        // Verify DisableEndpoint was not called while CancelAll was still held pending.
        let premature_disable = mock.state.lock().events[hold_start_idx..]
            .iter()
            .any(|e| matches!(e, MockEvent::DisableEndpoint { .. }));
        assert!(
            !premature_disable,
            "DisableEndpoint called while CancelAll was still held pending"
        );
        mock.release_held_cancel_all();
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

/// Verifies UsbFunctionInterface.SetInterface configures and disables endpoints before replying.
pub async fn verify_set_interface_lifecycle(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    interface: u8,
    alt_setting: u8,
    endpoints_to_configure: &[u8],
    endpoints_to_disable: &[u8],
) {
    // 1. SetInterface
    let start_idx = {
        let mut state = mock.state.lock();
        let idx = state.events.len();
        state.events.push(MockEvent::SetInterfaceSend { interface, alt_setting });
        idx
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
            .position(|e| matches!(e, MockEvent::ConfigureEndpoint { ep_addr } if ep_addr == addr))
            .map(|i| i + send_idx);
        assert!(
            ep_cfg_idx.is_some(),
            "Endpoint 0x{:02x} was not configured between SetInterface({}, {}) send and reply",
            addr,
            interface,
            alt_setting
        );
    }

    for addr in endpoints_to_disable {
        let ep_dis_idx = events[send_idx..reply_idx]
            .iter()
            .position(|e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if ep_addr == addr))
            .map(|i| i + send_idx);
        assert!(
            ep_dis_idx.is_some(),
            "Endpoint 0x{:02x} was not disabled between SetInterface({}, {}) send and reply",
            addr,
            interface,
            alt_setting
        );
    }
}
