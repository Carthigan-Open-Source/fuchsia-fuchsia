// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::inspect::{
    inspect_bool, inspect_event_entries, inspect_uint, snapshot_bulk_out_inspect_node,
    snapshot_endpoint_inspect_nodes,
};
use crate::mock::{MockEvent, MockUsbFunction};
use crate::{ParsedUsbConfig, configure_and_activate_endpoints, send_rndis_keepalive};
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fuchsia_async as fasync;
use futures::FutureExt;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use zx::Status;

/// Waits until all `EndpointInspect` nodes report zero `in_flight_requests` and
/// `rx_pending_requests`, ensuring asynchronous `OnCompletion` handlers have returned all
/// cancelled requests to their endpoint pools.
pub(crate) async fn wait_for_endpoint_inspect_drain(context: &str) {
    // Intentionally unbounded: relies on the test framework timeout on a stuck driver rather than
    // silently breaking on timeout and masking an incomplete drain.
    let mut polls: u64 = 0;
    loop {
        let ep_nodes = snapshot_endpoint_inspect_nodes().await;
        let pending: Vec<(&str, u64, u64)> = ep_nodes
            .iter()
            .filter_map(|n| {
                let in_flight = inspect_uint(n, "in_flight_requests").unwrap_or(0);
                let rx_pending = inspect_uint(n, "rx_pending_requests").unwrap_or(0);
                (in_flight != 0 || rx_pending != 0).then_some((
                    n.name.as_str(),
                    in_flight,
                    rx_pending,
                ))
            })
            .collect();
        if pending.is_empty() {
            break;
        }
        polls += 1;
        if polls.is_multiple_of(200) {
            log::warn!(
                "Still waiting for EndpointInspect drain after {}: \
                 (node, in_flight_requests, rx_pending_requests) = {:?}",
                context,
                pending
            );
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }
}

/// Deactivates the USB function driver via `SetConfigured(false)` and waits until all endpoints
/// have drained in-flight requests both in the mock and in `EndpointInspect` (when exposed).
pub async fn deactivate_endpoints(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
) {
    proxy
        .set_configured(false, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(false) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(false) failed");

    {
        let state = mock.state.lock();
        assert!(
            state.configured_endpoints.is_empty(),
            "Endpoints remained configured after SetConfigured(false)"
        );
        for (&addr, ep) in &state.endpoints {
            assert!(
                ep.state.lock().requests.is_empty(),
                "Endpoint 0x{:02x} still has pending requests in mock after SetConfigured(false)",
                addr
            );
        }
    }

    wait_for_endpoint_inspect_drain("SetConfigured(false)").await;
}

/// Verifies `Endpoint.RegisterVmos`, initial `Endpoint.QueueRequests` buffer sizing and bounds
/// against registered VMO capacities, `SetInterface(default_iface, 0)` `EndpointClearStall`
/// behavior, and `CancelAll` -> `DisableEndpoint` -> `UnregisterVmos` ordering on
/// `SetConfigured(false)`.
pub async fn verify_endpoint_vmo_registration_and_teardown_order(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    // 1. While unconfigured, SetInterface(default_iface, 0) must not issue EndpointClearStall on
    // disabled endpoints.
    let default_iface = parsed_config.first_interface();
    let uncfg_set_iface_start = mock.state.lock().events.len();
    let _ = proxy.set_interface(default_iface, 0).await;
    {
        let state = mock.state.lock();
        let clear_stall_while_unconfigured = state.events[uncfg_set_iface_start..]
            .iter()
            .any(|e| matches!(e, MockEvent::EndpointClearStall { .. }));
        assert!(
            !clear_stall_while_unconfigured,
            "SetInterface({}, 0) while unconfigured unexpectedly issued EndpointClearStall",
            default_iface
        );
    }

    // 2. Activate endpoints and verify RegisterVmos + queued request buffer bounds and sizing.
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;

    {
        let state = mock.state.lock();
        assert!(!state.allocated_endpoints.is_empty(), "No endpoints allocated by driver");
        let any_registered_vmos =
            state.events.iter().any(|e| matches!(e, MockEvent::RegisterVmos { .. }));
        for (&addr, ep) in &state.endpoints {
            let ep_state = ep.state.lock();
            if any_registered_vmos {
                let has_register_event = state.events.iter().any(
                    |e| matches!(e, MockEvent::RegisterVmos { ep_addr, .. } if *ep_addr == addr),
                );
                assert!(
                    has_register_event && !ep_state.vmo_sizes.is_empty(),
                    "Endpoint 0x{:02x} did not register any VMOs via Endpoint.RegisterVmos",
                    addr
                );
            }
            let is_bulk = parsed_config.is_bulk_endpoint(addr);
            if is_bulk && !ep_state.requests.is_empty() && !ep_state.vmo_sizes.is_empty() {
                let expected_depth = if parsed_config.is_usb_zero_loopback()
                    && (addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0
                {
                    (ep_state.vmo_sizes.len() / 2).max(1)
                } else {
                    ep_state.vmo_sizes.len()
                };
                assert_eq!(
                    ep_state.requests.len(),
                    expected_depth,
                    "Active bulk endpoint 0x{:02x} queued {} requests, expected pre-queued VMO pool depth {}",
                    addr,
                    ep_state.requests.len(),
                    expected_depth
                );
            }
            for req in &ep_state.requests {
                let regions = req.data.as_ref().expect("Queued Request missing data vector");
                assert!(
                    !regions.is_empty(),
                    "Endpoint 0x{:02x} queued Request with empty data vector",
                    addr
                );
                for region in regions {
                    let req_size = region.size.expect("BufferRegion missing size");
                    let req_offset = region.offset.unwrap_or(0);
                    let vmo_id = region.vmo_id.unwrap_or_else(|| {
                        panic!("Endpoint 0x{:02x} queued Request missing vmo_id", addr)
                    });
                    let registered_size =
                        ep_state.vmo_sizes.get(&vmo_id).copied().unwrap_or_else(|| {
                            panic!(
                                "Endpoint 0x{:02x} queued Request referencing unregistered vmo_id {}",
                                addr, vmo_id
                            )
                        });
                    assert!(
                        req_size > 0
                            && req_offset
                                .checked_add(req_size)
                                .is_some_and(|end| end <= registered_size),
                        "Endpoint 0x{:02x} queued Request range [{}..+{}) out of bounds for VMO size {}",
                        addr,
                        req_offset,
                        req_size,
                        registered_size
                    );
                    // Loopback bulk OUT pre-queues max_packet_bytes() transfers in shared
                    // DEFAULT_VMO_SIZE VMOs (covered by the offset + size <= registered_size check above).
                    if is_bulk && !parsed_config.is_usb_zero_loopback() {
                        if parsed_config.is_vsock() {
                            // vsock-usb registers full-MTU VMOs on configure and queues Bulk OUT
                            // requests at the 1024-byte default transfer MTU until protocol
                            // negotiation resizes them via `Usb.SetTransferMtu`.
                            assert_eq!(
                                req_size, 1024,
                                "vsock-usb bulk endpoint 0x{:02x} pre-queued Request size {} did not match 1024-byte default MTU (VMO size {})",
                                addr, req_size, registered_size
                            );
                        } else {
                            assert_eq!(
                                req_size, registered_size,
                                "Bulk endpoint 0x{:02x} pre-queued Request size {} did not use full registered VMO size {}",
                                addr, req_size, registered_size
                            );
                        }
                    }
                }
            }
        }
    }

    // 3. For drivers with a single default interface (no alternate settings with endpoints),
    // verify SetInterface(default_iface, 0) while configured either succeeds (clearing
    // `default_iface`'s configured endpoints if it clears endpoint halts) or returns
    // NOT_SUPPORTED per USB 2.0 §9.4.10.
    let has_alt_interfaces = !parsed_config.alt_interfaces().is_empty();
    if !has_alt_interfaces {
        let cfg_set_iface_start = mock.state.lock().events.len();
        match proxy.set_interface(default_iface, 0).await.unwrap_or_else(|e| {
            panic!("SetInterface({}, 0) FIDL call failed: {:?}", default_iface, e)
        }) {
            Ok(()) => {
                let state = mock.state.lock();
                let cleared_eps: HashSet<u8> = state.events[cfg_set_iface_start..]
                    .iter()
                    .filter_map(|e| match e {
                        MockEvent::EndpointClearStall { ep_addr } => Some(*ep_addr),
                        _ => None,
                    })
                    .collect();
                if !cleared_eps.is_empty() {
                    let expected_iface_eps: HashSet<u8> =
                        parsed_config.interface_endpoints(default_iface, 0).into_iter().collect();
                    assert_eq!(
                        cleared_eps, expected_iface_eps,
                        "SetInterface({}, 0) EndpointClearStall set {:?} did not match interface {} endpoints {:?}",
                        default_iface, cleared_eps, default_iface, expected_iface_eps
                    );
                }
            }
            Err(raw) => assert_eq!(
                Status::err_from_raw(raw),
                Status::NOT_SUPPORTED,
                "SetInterface({}, 0) while configured returned unexpected error",
                default_iface
            ),
        }
    }

    // 4. Deconfigure via SetConfigured(false) and verify CancelAll -> DisableEndpoint ->
    // UnregisterVmos ordering with no stray QueueRequests after CancelAll.
    let (deconfig_start, eps_with_reqs_before, eps_with_vmos_before, configured_eps_before) = {
        let state = mock.state.lock();
        let with_reqs: HashSet<u8> = state
            .endpoints
            .iter()
            .filter(|(_, ep)| !ep.state.lock().requests.is_empty())
            .map(|(&addr, _)| addr)
            .collect();
        let with_vmos: HashSet<u8> = state
            .endpoints
            .iter()
            .filter(|(_, ep)| !ep.state.lock().vmo_sizes.is_empty())
            .map(|(&addr, _)| addr)
            .collect();
        let cfg_eps: HashSet<u8> = state.configured_endpoints.keys().copied().collect();
        (state.events.len(), with_reqs, with_vmos, cfg_eps)
    };
    deactivate_endpoints(mock, proxy).await;

    {
        let state = mock.state.lock();
        let events = &state.events[deconfig_start..];
        let used_deconfigure = events.iter().any(|e| matches!(e, MockEvent::Deconfigure));
        for (&addr, ep) in &state.endpoints {
            let vmos_empty = ep.state.lock().vmo_sizes.is_empty();

            let cancel_idx = events
                .iter()
                .position(|e| matches!(e, MockEvent::CancelAll { ep_addr } if *ep_addr == addr));
            let disable_idx = events.iter().position(
                |e| matches!(e, MockEvent::DisableEndpoint { ep_addr } if *ep_addr == addr),
            );
            let unregister_idx = events.iter().position(
                |e| matches!(e, MockEvent::UnregisterVmos { ep_addr, .. } if *ep_addr == addr),
            );

            if eps_with_reqs_before.contains(&addr) && !used_deconfigure {
                assert!(
                    cancel_idx.is_some(),
                    "Endpoint 0x{:02x} with in-flight requests did not receive CancelAll on SetConfigured(false)",
                    addr
                );
            }
            if configured_eps_before.contains(&addr) && !used_deconfigure {
                assert!(
                    disable_idx.is_some(),
                    "Configured endpoint 0x{:02x} did not receive DisableEndpoint on SetConfigured(false)",
                    addr
                );
            }
            if eps_with_vmos_before.contains(&addr) && vmos_empty {
                assert!(
                    unregister_idx.is_some(),
                    "Endpoint 0x{:02x} cleared its VMO map without UnregisterVmos event",
                    addr
                );
            }

            if let Some(c_idx) = cancel_idx {
                if let Some(d_idx) = disable_idx {
                    assert!(
                        c_idx < d_idx,
                        "Endpoint 0x{:02x} DisableEndpoint occurred before CancelAll in {:?}",
                        addr,
                        events
                    );
                }
                let stray_queue_after_cancel = events[c_idx..].iter().any(
                    |e| matches!(e, MockEvent::QueueRequests { ep_addr, .. } if *ep_addr == addr),
                );
                assert!(
                    !stray_queue_after_cancel,
                    "Endpoint 0x{:02x} issued stray QueueRequests during or after CancelAll in {:?}",
                    addr, events
                );
            }
            if let Some(u_idx) = unregister_idx {
                if let Some(c_idx) = cancel_idx {
                    assert!(
                        c_idx < u_idx,
                        "Endpoint 0x{:02x} UnregisterVmos occurred before CancelAll in {:?}",
                        addr,
                        events
                    );
                }
                if let Some(d_idx) = disable_idx {
                    assert!(
                        d_idx < u_idx,
                        "Endpoint 0x{:02x} UnregisterVmos occurred before DisableEndpoint in {:?}",
                        addr,
                        events
                    );
                }
            }
        }
    }
}

/// Verifies `Endpoint.OnCompletion(ZX_OK)` handling on active bulk OUT and IN endpoints:
/// - Active bulk IN endpoints must re-queue immediately to maintain ring depth.
/// - Active bulk OUT endpoints must either immediately re-queue to maintain ring depth or buffer
///   the completion cleanly (incrementing `bulk_out` Inspect `rx_pending_processing`) until an
///   upper-layer consumer or `SetConfigured(false)` drains it.
pub async fn verify_endpoint_ok_completion(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;

    let active_bulk_eps: Vec<(u8, bool, usize, usize)> = {
        let state = mock.state.lock();
        state
            .endpoints
            .iter()
            .filter_map(|(&addr, ep)| {
                if !parsed_config.is_bulk_endpoint(addr) {
                    return None;
                }
                let ep_state = ep.state.lock();
                if ep_state.requests.is_empty() {
                    None
                } else {
                    Some((
                        addr,
                        (addr & 0x80) != 0,
                        ep_state.requests.len(),
                        ep_state.queue_requests_calls,
                    ))
                }
            })
            .collect()
    };

    for (addr, is_in, initial_depth, before_queue_calls) in active_bulk_eps {
        let before_pending_proc = if !is_in {
            snapshot_bulk_out_inspect_node()
                .await
                .and_then(|n| inspect_uint(&n, "rx_pending_processing"))
        } else {
            None
        };

        let sent_size = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&addr).expect("Endpoint disappeared");
            ep.complete_next(Ok(()), 64)
        };
        assert!(sent_size.is_some(), "Expected queued request on endpoint 0x{:02x}", addr);

        if is_in || before_pending_proc.is_none() {
            // Active bulk IN pumps and drivers without EndpointInspect rx_pending_processing
            // buffering must immediately re-queue the completed request.
            mock.wait_for_endpoint_queue_calls_above(addr, before_queue_calls).await;
            let after_depth = {
                let state = mock.state.lock();
                state.endpoints.get(&addr).unwrap().state.lock().requests.len()
            };
            assert_eq!(
                after_depth, initial_depth,
                "Bulk endpoint 0x{:02x} re-queued after ZX_OK completion but depth changed from {} to {}",
                addr, initial_depth, after_depth
            );
        } else {
            let before_pending = before_pending_proc.unwrap();
            let requeue_fut =
                mock.wait_for_endpoint_queue_calls_above(addr, before_queue_calls).fuse();
            let buffered_fut = async {
                let mut polls: u64 = 0;
                loop {
                    if let Some(out_node) = snapshot_bulk_out_inspect_node().await {
                        if let Some(pending) = inspect_uint(&out_node, "rx_pending_processing") {
                            if pending > before_pending {
                                return pending;
                            }
                        }
                    }
                    polls += 1;
                    if polls.is_multiple_of(200) {
                        log::warn!(
                            "Still waiting for bulk OUT endpoint 0x{:02x} to either re-queue or \
                             buffer ZX_OK completion (rx_pending_processing > {})",
                            addr,
                            before_pending
                        );
                    }
                    fasync::Timer::new(Duration::from_millis(5)).await;
                }
            }
            .fuse();
            futures::pin_mut!(requeue_fut, buffered_fut);

            futures::select! {
                () = requeue_fut => {
                    let after_depth = {
                        let state = mock.state.lock();
                        state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                    };
                    assert_eq!(
                        after_depth, initial_depth,
                        "Bulk OUT endpoint 0x{:02x} re-queued after ZX_OK completion but depth changed from {} to {}",
                        addr, initial_depth, after_depth
                    );
                }
                after_pending = buffered_fut => {
                    let after_depth = {
                        let state = mock.state.lock();
                        state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                    };
                    assert_eq!(
                        after_depth,
                        initial_depth - 1,
                        "Bulk OUT endpoint 0x{:02x} buffered ZX_OK completion but depth was {} (expected {})",
                        addr,
                        after_depth,
                        initial_depth - 1
                    );
                    assert_eq!(
                        after_pending,
                        before_pending + 1,
                        "Bulk OUT endpoint 0x{:02x} rx_pending_processing jumped from {} to {} for 1 completion",
                        addr,
                        before_pending,
                        after_pending
                    );
                }
            }
        }
    }

    deactivate_endpoints(mock, proxy).await;
}

struct OutMetrics {
    in_flight: u64,
    failed_bytes_rx: u64,
    pending_processing: u64,
}

async fn wait_for_out_metrics(
    addr: u8,
    is_in: bool,
    expects_bulk_out_inspect: bool,
) -> Option<OutMetrics> {
    if is_in || !expects_bulk_out_inspect {
        return None;
    }
    let mut polls: u64 = 0;
    loop {
        if let Some(out_node) = snapshot_bulk_out_inspect_node().await {
            if let Some(in_flight) = inspect_uint(&out_node, "in_flight_requests") {
                return Some(OutMetrics {
                    in_flight,
                    failed_bytes_rx: inspect_uint(&out_node, "failed_bytes_rx").unwrap_or(0),
                    pending_processing: inspect_uint(&out_node, "rx_pending_processing")
                        .unwrap_or(0),
                });
            }
        }
        polls += 1;
        if polls.is_multiple_of(200) {
            log::warn!(
                "Still waiting for bulk_out EndpointInspect node with in_flight_requests \
                 on endpoint 0x{:02x}",
                addr
            );
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }
}

async fn wait_for_failed_bytes_rx_at_least(
    addr: u8,
    is_in: bool,
    expects_bulk_out_inspect: bool,
    target_failed_bytes: u64,
    label: &str,
) -> OutMetrics {
    let mut polls: u64 = 0;
    loop {
        let metrics = wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect)
            .await
            .expect("Expected bulk_out EndpointInspect node");
        if metrics.failed_bytes_rx >= target_failed_bytes {
            return metrics;
        }
        polls += 1;
        if polls.is_multiple_of(200) {
            log::warn!(
                "Still waiting for bulk_out failed_bytes_rx >= {} on endpoint 0x{:02x} after {} \
                 (current {})",
                target_failed_bytes,
                addr,
                label,
                metrics.failed_bytes_rx
            );
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }
}

pub enum CompletionOutcome {
    Requeued,
    Buffered(u64),
}

pub async fn wait_for_requeue_or_buffered_inspect(
    mock: &MockUsbFunction,
    addr: u8,
    before_queue_calls: usize,
    before_pending_proc: Option<u64>,
    allows_buffered_error_replies: bool,
    expected_buffered_delta: u64,
    label: &str,
) -> CompletionOutcome {
    let Some(before_pp) = before_pending_proc.filter(|_| allows_buffered_error_replies) else {
        mock.wait_for_endpoint_queue_calls_above(addr, before_queue_calls).await;
        return CompletionOutcome::Requeued;
    };
    let target_pp =
        before_pp.checked_add(expected_buffered_delta).expect("rx_pending_processing overflow");
    let requeue_fut = mock.wait_for_endpoint_queue_calls_above(addr, before_queue_calls).fuse();
    let buffered_fut = async {
        let mut polls: u64 = 0;
        loop {
            if let Some(out_node) = snapshot_bulk_out_inspect_node().await {
                if let Some(pending) = inspect_uint(&out_node, "rx_pending_processing") {
                    if pending >= target_pp {
                        return pending;
                    }
                }
            }
            polls += 1;
            if polls.is_multiple_of(200) {
                log::warn!(
                    "Still waiting for bulk OUT endpoint 0x{:02x} to either re-queue or \
                     buffer {} (rx_pending_processing >= {})",
                    addr,
                    label,
                    target_pp
                );
            }
            fasync::Timer::new(Duration::from_millis(5)).await;
        }
    }
    .fuse();
    futures::pin_mut!(requeue_fut, buffered_fut);
    futures::select! {
        () = requeue_fut => CompletionOutcome::Requeued,
        after_pp = buffered_fut => CompletionOutcome::Buffered(after_pp),
    }
}

fn read_queue_snapshot(mock: &MockUsbFunction, ep_addr: u8) -> (usize, usize, usize) {
    let state = mock.state.lock();
    let ep_state = state
        .endpoints
        .get(&ep_addr)
        .unwrap_or_else(|| panic!("Endpoint 0x{:02x} not found in mock state", ep_addr))
        .state
        .lock();
    let depth = ep_state.requests.len();
    let calls = ep_state.queue_requests_calls;
    let events = state
        .events
        .iter()
        .filter(|e| matches!(e, MockEvent::QueueRequests { ep_addr: a, .. } if *a == ep_addr))
        .count();
    (depth, calls, events)
}

async fn verify_canceled_via_trailing_ok_probe(
    mock: &MockUsbFunction,
    addr: u8,
    actual: u64,
    before_depth: usize,
    before_calls: usize,
    before_events: usize,
    context: &str,
) -> (usize, usize) {
    {
        let state = mock.state.lock();
        let ep = state
            .endpoints
            .get(&addr)
            .unwrap_or_else(|| panic!("Endpoint 0x{:02x} not found in mock state", addr));
        let sent = ep.complete_batch(&[(Err(Status::CANCELED), 0), (Ok(()), actual)]);
        assert_eq!(
            sent.len(),
            2,
            "Expected at least 2 queued requests on endpoint 0x{:02x} for batched CANCELED + Ok probe ({})",
            addr,
            context
        );
    }
    mock.wait_for_endpoint_queue_calls_above(addr, before_calls).await;
    let (after_depth, after_calls, after_events) = read_queue_snapshot(mock, addr);
    assert_eq!(
        after_calls,
        before_calls + 1,
        "Endpoint 0x{:02x} unexpectedly re-queued on {} before trailing Ok probe",
        addr,
        context
    );
    assert_eq!(
        after_events,
        before_events + 1,
        "Endpoint 0x{:02x} emitted extra QueueRequests event before trailing Ok probe ({})",
        addr,
        context
    );
    assert_eq!(
        after_depth,
        before_depth - 1,
        "Endpoint 0x{:02x} queue depth {} != {} after {} + trailing Ok probe (unexpected CANCELED batch re-queue)",
        addr,
        after_depth,
        before_depth - 1,
        context
    );
    (after_calls, after_events)
}

async fn verify_non_requeuing_error_completion(
    mock: &MockUsbFunction,
    addr: u8,
    is_in: bool,
    expects_bulk_out_inspect: bool,
    allows_buffered_error_replies: bool,
    status: Status,
    status_label: &str,
) -> usize {
    let before_metrics = wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await;

    let (before_depth, before_queue_calls, before_queue_events) = read_queue_snapshot(mock, addr);
    if before_metrics.is_none() && status == Status::CANCELED {
        // Send CANCELED + Ok in one OnCompletion batch so its single QueueRequests reply proves
        // Status::CANCELED was polled and dropped without re-queuing before SetConfigured(false)
        // aborts usb-zero-function's pump task. (IO_NOT_PRESENT returns from the pump task
        // immediately, so post-deactivation event checks cover it.)
        let _ = verify_canceled_via_trailing_ok_probe(
            mock,
            addr,
            if is_in { 0 } else { 64 },
            before_depth,
            before_queue_calls,
            before_queue_events,
            status_label,
        )
        .await;
        return 1;
    }

    {
        let state = mock.state.lock();
        let ep = state
            .endpoints
            .get(&addr)
            .unwrap_or_else(|| panic!("Endpoint 0x{:02x} not found in mock state", addr));
        let sent = ep.complete_next(Err(status), 0);
        assert!(
            sent.is_some(),
            "Expected queued request on endpoint 0x{:02x} for {}",
            addr,
            status_label
        );
    }

    let Some(before) = before_metrics else {
        return 0;
    };

    assert!(
        before.in_flight > 0,
        "Expected at least one in-flight request on endpoint 0x{:02x} before {}",
        addr,
        status_label
    );
    let exp_in_flight = before.in_flight - 1;
    let exp_pending_proc = before.pending_processing + 1;
    let mut polls: u64 = 0;
    loop {
        let requeued = {
            let state = mock.state.lock();
            state.endpoints.get(&addr).unwrap().state.lock().queue_requests_calls
                > before_queue_calls
        };
        if requeued {
            break;
        }
        let cur = wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await.unwrap();
        if cur.in_flight == exp_in_flight || cur.pending_processing == exp_pending_proc {
            break;
        }
        polls += 1;
        if polls.is_multiple_of(200) {
            log::warn!(
                "Still waiting for EndpointInspect update on endpoint 0x{:02x} after {}",
                addr,
                status_label
            );
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }

    let (after_depth, after_queue_calls) = {
        let state = mock.state.lock();
        let ep = state.endpoints.get(&addr).unwrap();
        let ep_state = ep.state.lock();
        (ep_state.requests.len(), ep_state.queue_requests_calls)
    };
    assert_eq!(
        after_queue_calls, before_queue_calls,
        "Endpoint 0x{:02x} unexpectedly re-queued request completed with {}",
        addr, status_label
    );
    assert_eq!(
        after_depth,
        before_depth - 1,
        "Endpoint 0x{:02x} depth did not decrement by 1 after {}",
        addr,
        status_label
    );

    let after = wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await.unwrap();
    let returned_to_pool = after.in_flight == before.in_flight - 1
        && after.pending_processing == before.pending_processing;
    let buffered_for_reply = allows_buffered_error_replies
        && after.pending_processing == before.pending_processing + 1
        && after.in_flight == before.in_flight;
    assert!(
        returned_to_pool || buffered_for_reply,
        "Endpoint 0x{:02x} neither returned request to pool (in_flight {} -> {}) \
         nor{} buffered in pending_replies (rx_pending_processing {} -> {}) on {}",
        addr,
        before.in_flight,
        after.in_flight,
        if allows_buffered_error_replies { "" } else { " unexpectedly" },
        before.pending_processing,
        after.pending_processing,
        status_label
    );
    assert_eq!(
        after.failed_bytes_rx, before.failed_bytes_rx,
        "Endpoint 0x{:02x} failed_bytes_rx unexpectedly changed on {}",
        addr, status_label
    );
    0
}

/// Verifies `Endpoint.OnCompletion` error-status handling and batched vector completions across
/// active endpoints:
/// - Mixed batched `OnCompletion([ZX_ERR_CANCELED, ZX_ERR_IO_REFUSED])` drops the canceled
///   transfer without re-queuing while re-queuing or buffering the `ZX_ERR_IO_REFUSED` transfer.
/// - Transient I/O completion errors (`ZX_ERR_IO_REFUSED`) on active bulk endpoints either
///   re-queue the request to maintain ring depth (and record `failed_bytes_rx` in
///   `EndpointInspect`) or buffer the completion for upper-layer consumption.
/// - Standalone `ZX_ERR_CANCELED`, `ZX_ERR_BAD_STATE`, and `ZX_ERR_IO_NOT_PRESENT` completions on
///   active endpoints return the request to the pool / halt re-queuing without spinning in a tight
///   re-queue loop.
pub async fn verify_endpoint_completion_error_statuses(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let (active, _) = configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let expected_eps = parsed_config.expected_prequeued_endpoints(&active);
    let allows_buffered_error_replies = parsed_config.is_adb();
    let expects_bulk_out_inspect =
        !parsed_config.is_usb_zero() && !parsed_config.is_virtual_bus_tester();

    let (active_eps, has_active_in_pump): (Vec<(u8, bool, usize)>, bool) = {
        let state = mock.state.lock();
        let eps: Vec<(u8, bool, usize)> = expected_eps
            .iter()
            .map(|&addr| {
                let len = state
                    .endpoints
                    .get(&addr)
                    .unwrap_or_else(|| panic!("Expected active endpoint 0x{:02x}", addr))
                    .state
                    .lock()
                    .requests
                    .len();
                assert!(
                    len >= 6,
                    "Expected at least 6 queued requests on endpoint 0x{:02x}, got {}",
                    addr,
                    len
                );
                (addr, (addr & 0x80) != 0, len)
            })
            .collect();
        let has_in = eps.iter().any(|(_, is_in, _)| *is_in);
        (eps, has_in)
    };

    let mut expected_final_queue_counts = Vec::with_capacity(active_eps.len());

    for (addr, is_in, _initial_depth) in active_eps {
        // 1b. Mixed batched OnCompletion([ZX_ERR_CANCELED, ZX_ERR_IO_REFUSED]):
        // Verifies that CANCELED does not abort the batch and the second item in the vector is
        // either immediately re-queued (usb-cdc, rndis, vsock, usb-zero) or buffered into
        // pending_replies_ (usb-adb). Run before standalone CANCELED so endpoints without
        // EndpointInspect can still verify standalone CANCELED + IO_NOT_PRESENT without sleeps.
        let before_batch_metrics =
            wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await;
        let (before_depth, before_queue_calls) = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&addr).unwrap();
            let ep_state = ep.state.lock();
            (ep_state.requests.len(), ep_state.queue_requests_calls)
        };
        let sent_sizes = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&addr).unwrap();
            ep.complete_batch(&[(Err(Status::CANCELED), 0), (Err(Status::IO_REFUSED), 0)])
        };
        assert_eq!(sent_sizes.len(), 2, "Expected 2 requests available for batched completion");

        match wait_for_requeue_or_buffered_inspect(
            mock,
            addr,
            before_queue_calls,
            before_batch_metrics.as_ref().map(|m| m.pending_processing),
            allows_buffered_error_replies,
            2,
            "mixed batch [ZX_ERR_CANCELED, ZX_ERR_IO_REFUSED]",
        )
        .await
        {
            CompletionOutcome::Requeued => {
                if let Some(ref before) = before_batch_metrics {
                    let after = wait_for_failed_bytes_rx_at_least(
                        addr,
                        is_in,
                        expects_bulk_out_inspect,
                        before.failed_bytes_rx + sent_sizes[1],
                        "mixed batch [ZX_ERR_CANCELED, ZX_ERR_IO_REFUSED]",
                    )
                    .await;
                    assert_eq!(
                        after.in_flight,
                        before.in_flight - 1,
                        "Endpoint 0x{:02x} mixed batch [CANCELED, IO_REFUSED] did not drop CANCELED and re-queue IO_REFUSED (in_flight {} -> {})",
                        addr,
                        before.in_flight,
                        after.in_flight
                    );
                    assert_eq!(
                        after.failed_bytes_rx,
                        before.failed_bytes_rx + sent_sizes[1],
                        "EndpointInspect failed_bytes_rx did not increment by {} on mixed batch [CANCELED, IO_REFUSED]",
                        sent_sizes[1]
                    );
                }
                let after_batch_depth = {
                    let state = mock.state.lock();
                    state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                };
                assert_eq!(
                    after_batch_depth,
                    before_depth - 1,
                    "Endpoint 0x{:02x} mixed batch [CANCELED, IO_REFUSED] did not drop CANCELED and re-queue IO_REFUSED",
                    addr
                );
            }
            CompletionOutcome::Buffered(after_batch_pending_proc) => {
                let after_batch_depth = {
                    let state = mock.state.lock();
                    state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                };
                assert_eq!(
                    after_batch_depth,
                    before_depth - 2,
                    "Endpoint 0x{:02x} mixed batch [CANCELED, IO_REFUSED] unexpected depth",
                    addr
                );
                assert_eq!(
                    after_batch_pending_proc,
                    before_batch_metrics.unwrap().pending_processing + 2,
                    "Endpoint 0x{:02x} mixed batch [CANCELED, IO_REFUSED] unexpected rx_pending_processing",
                    addr
                );
            }
        }

        // 2. Transient error OnCompletion(ZX_ERR_IO_REFUSED).
        let before_refused_metrics =
            wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await;
        let (before_refused_depth, before_refused_queue_calls) = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&addr).unwrap();
            let ep_state = ep.state.lock();
            (ep_state.requests.len(), ep_state.queue_requests_calls)
        };
        let req_buf_size = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&addr).unwrap();
            ep.complete_next(Err(Status::IO_REFUSED), 0).expect("Expected request for IO_REFUSED")
        };

        match wait_for_requeue_or_buffered_inspect(
            mock,
            addr,
            before_refused_queue_calls,
            before_refused_metrics.as_ref().map(|m| m.pending_processing),
            allows_buffered_error_replies,
            1,
            "ZX_ERR_IO_REFUSED",
        )
        .await
        {
            CompletionOutcome::Requeued => {
                let after_refused_depth = {
                    let state = mock.state.lock();
                    state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                };
                assert_eq!(
                    after_refused_depth, before_refused_depth,
                    "Endpoint 0x{:02x} did not maintain ring depth after re-queuing ZX_ERR_IO_REFUSED",
                    addr
                );
                if let Some(ref before) = before_refused_metrics {
                    let after = wait_for_failed_bytes_rx_at_least(
                        addr,
                        is_in,
                        expects_bulk_out_inspect,
                        before.failed_bytes_rx + req_buf_size,
                        "ZX_ERR_IO_REFUSED",
                    )
                    .await;
                    assert_eq!(
                        after.failed_bytes_rx,
                        before.failed_bytes_rx + req_buf_size,
                        "EndpointInspect failed_bytes_rx did not increment by {} on ZX_ERR_IO_REFUSED",
                        req_buf_size
                    );
                }
            }
            CompletionOutcome::Buffered(after_refused_pending_proc) => {
                let after_refused_depth = {
                    let state = mock.state.lock();
                    state.endpoints.get(&addr).unwrap().state.lock().requests.len()
                };
                assert_eq!(
                    after_refused_depth,
                    before_refused_depth - 1,
                    "Endpoint 0x{:02x} unexpected depth after ZX_ERR_IO_REFUSED",
                    addr
                );
                assert_eq!(
                    after_refused_pending_proc,
                    before_refused_metrics.unwrap().pending_processing + 1,
                    "Endpoint 0x{:02x} unexpected rx_pending_processing after ZX_ERR_IO_REFUSED",
                    addr
                );
            }
        }

        // Record queue_requests_calls and MockEvent::QueueRequests count before the
        // non-requeuing checks (1a, 3, 4) so that post-deactivate_endpoints verification catches
        // any delayed or post-DisableEndpoint re-queues too.
        let (_, mut expected_calls, mut expected_events) = read_queue_snapshot(mock, addr);

        // 1a. Standalone OnCompletion(ZX_ERR_CANCELED) must never re-queue or record failed_bytes_rx.
        let probe_calls = verify_non_requeuing_error_completion(
            mock,
            addr,
            is_in,
            expects_bulk_out_inspect,
            allows_buffered_error_replies,
            Status::CANCELED,
            "ZX_ERR_CANCELED",
        )
        .await;
        expected_calls += probe_calls;
        expected_events += probe_calls;

        // 3. OnCompletion(ZX_ERR_BAD_STATE) on non-usb-zero endpoints must return to pool
        // without re-queuing in a tight loop or incrementing failed_bytes_rx.
        if !has_active_in_pump && !parsed_config.is_usb_zero() {
            let probe_calls = verify_non_requeuing_error_completion(
                mock,
                addr,
                is_in,
                expects_bulk_out_inspect,
                allows_buffered_error_replies,
                Status::BAD_STATE,
                "ZX_ERR_BAD_STATE",
            )
            .await;
            expected_calls += probe_calls;
            expected_events += probe_calls;
        }

        // 4. Disconnect OnCompletion(ZX_ERR_IO_NOT_PRESENT) must halt/return to pool without
        // re-queuing in a tight loop or incrementing failed_bytes_rx.
        let probe_calls = verify_non_requeuing_error_completion(
            mock,
            addr,
            is_in,
            expects_bulk_out_inspect,
            allows_buffered_error_replies,
            Status::IO_NOT_PRESENT,
            "ZX_ERR_IO_NOT_PRESENT",
        )
        .await;
        expected_calls += probe_calls;
        expected_events += probe_calls;
        expected_final_queue_counts.push((addr, expected_calls, expected_events));
    }

    deactivate_endpoints(mock, proxy).await;

    for (addr, expected_calls, expected_events) in expected_final_queue_counts {
        let (_, after_calls, after_events) = read_queue_snapshot(mock, addr);
        assert_eq!(
            after_calls, expected_calls,
            "Endpoint 0x{:02x} unexpectedly re-queued after non-requeuing error completions",
            addr
        );
        assert_eq!(
            after_events, expected_events,
            "Endpoint 0x{:02x} emitted unexpected QueueRequests event after non-requeuing error completions",
            addr
        );
    }
}

/// Verifies `EndpointInspect` lazy node properties (`tx_pending_requests`, `rx_pending_requests`,
/// `rx_pending_processing`, `total_bytes_tx`, `total_bytes_rx`, `failed_bytes_rx`,
/// `max_bytes_per_second`, `cancelled`, `in_flight_requests`, `total_requests`, `event_history`,
/// and `transfer_snapshots`) across active transfer and `CancelAll` teardown.
pub async fn verify_endpoint_inspect_telemetry(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let (_, endpoints_with_queued_requests) =
        configure_and_activate_endpoints(mock, proxy, parsed_config).await;

    let ep_nodes = snapshot_endpoint_inspect_nodes().await;
    if ep_nodes.is_empty() {
        deactivate_endpoints(mock, proxy).await;
        return;
    }

    assert!(
        ep_nodes.len() >= 2,
        "Expected at least 2 EndpointInspect nodes (IN and OUT), found {}",
        ep_nodes.len()
    );
    for ep_node in &ep_nodes {
        for prop in [
            "tx_pending_requests",
            "rx_pending_requests",
            "rx_pending_processing",
            "total_bytes_tx",
            "total_bytes_rx",
            "max_bytes_per_second",
        ] {
            assert!(
                inspect_uint(ep_node, prop).is_some(),
                "EndpointInspect node '{}' missing uint property '{}'",
                ep_node.name,
                prop
            );
        }
        assert_eq!(
            inspect_bool(ep_node, "cancelled"),
            Some(false),
            "EndpointInspect node '{}' expected cancelled == false while active",
            ep_node.name
        );
        if let Some(total_reqs) = inspect_uint(ep_node, "total_requests") {
            assert!(
                total_reqs > 0,
                "EndpointInspect node '{}' expected total_requests > 0",
                ep_node.name
            );
            assert!(
                inspect_uint(ep_node, "in_flight_requests").is_some(),
                "EndpointInspect node '{}' reported total_requests without in_flight_requests",
                ep_node.name
            );
        }
    }

    // If an OUT endpoint has queued requests, verify completion telemetry sequentially so
    // buffered vs. re-queued completions cannot race across Inspect snapshots.
    let active_out_addr =
        endpoints_with_queued_requests.into_iter().filter(|addr| (addr & 0x80) == 0).min();

    if let Some(out_addr) = active_out_addr {
        let out_node_before = ep_nodes
            .iter()
            .find(|n| n.name == "bulk_out")
            .expect("Missing bulk_out EndpointInspect node");
        let before_rx_bytes = inspect_uint(out_node_before, "total_bytes_rx").unwrap_or(0);
        let before_pending_proc =
            inspect_uint(out_node_before, "rx_pending_processing").unwrap_or(0);
        if let Some(in_flight) = inspect_uint(out_node_before, "in_flight_requests") {
            assert!(
                in_flight > 0,
                "Expected active OUT EndpointInspect in_flight_requests > 0, got {}",
                in_flight
            );
        }

        // 1. Complete Ok(128) and wait for either QueueRequests (re-queuing) or
        // rx_pending_processing (buffering) before reading total_bytes_rx.
        let before_queue_calls = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&out_addr).unwrap();
            let calls = ep.state.lock().queue_requests_calls;
            assert!(
                ep.complete_next(Ok(()), 128).is_some(),
                "Expected queued request on OUT endpoint 0x{:02x} for Ok(128)",
                out_addr
            );
            calls
        };
        match wait_for_requeue_or_buffered_inspect(
            mock,
            out_addr,
            before_queue_calls,
            Some(before_pending_proc),
            true,
            1,
            "Ok(128)",
        )
        .await
        {
            CompletionOutcome::Requeued => {
                let out_node = snapshot_bulk_out_inspect_node()
                    .await
                    .expect("bulk_out EndpointInspect disappeared after Ok(128)");
                let updated_rx_bytes = inspect_uint(&out_node, "total_bytes_rx").unwrap_or(0);
                let expected_rx_bytes =
                    before_rx_bytes.checked_add(128).expect("total_bytes_rx overflow");
                assert!(
                    updated_rx_bytes >= expected_rx_bytes,
                    "OUT EndpointInspect total_bytes_rx did not advance by 128 (before={}, after={})",
                    before_rx_bytes,
                    updated_rx_bytes
                );
            }
            CompletionOutcome::Buffered(after_pp) => {
                let expected_pp =
                    before_pending_proc.checked_add(1).expect("rx_pending_processing overflow");
                assert_eq!(
                    after_pp, expected_pp,
                    "OUT EndpointInspect rx_pending_processing unexpected after Ok(128) (before={}, after={})",
                    before_pending_proc, after_pp
                );
            }
        }

        // 2. Complete Err(IO) and verify failed_bytes_rx (re-queuing) or rx_pending_processing
        // (buffering on ADB).
        let out_node_mid = snapshot_bulk_out_inspect_node()
            .await
            .expect("bulk_out EndpointInspect disappeared before Err(IO)");
        let before_failed_rx_bytes = inspect_uint(&out_node_mid, "failed_bytes_rx").unwrap_or(0);
        let mid_pending_proc = inspect_uint(&out_node_mid, "rx_pending_processing").unwrap_or(0);
        let (before_queue_calls_2, req_buf_size) = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&out_addr).unwrap();
            let calls = ep.state.lock().queue_requests_calls;
            let sz = ep.complete_next(Err(Status::IO), 0).unwrap_or_else(|| {
                panic!("Expected queued request on OUT endpoint 0x{:02x} for Status::IO", out_addr)
            });
            assert!(sz > 0, "Expected non-zero request buffer size for Status::IO");
            (calls, sz)
        };
        match wait_for_requeue_or_buffered_inspect(
            mock,
            out_addr,
            before_queue_calls_2,
            Some(mid_pending_proc),
            parsed_config.is_adb(),
            1,
            "Err(IO)",
        )
        .await
        {
            CompletionOutcome::Requeued => {
                let out_node = snapshot_bulk_out_inspect_node()
                    .await
                    .expect("bulk_out EndpointInspect disappeared after Err(IO)");
                let updated_failed_rx = inspect_uint(&out_node, "failed_bytes_rx").unwrap_or(0);
                let expected_failed_rx = before_failed_rx_bytes
                    .checked_add(req_buf_size)
                    .expect("failed_bytes_rx overflow");
                assert!(
                    updated_failed_rx >= expected_failed_rx,
                    "OUT EndpointInspect failed_bytes_rx did not advance by {} (before={}, after={})",
                    req_buf_size,
                    before_failed_rx_bytes,
                    updated_failed_rx
                );
            }
            CompletionOutcome::Buffered(after_pp) => {
                let expected_pp =
                    mid_pending_proc.checked_add(1).expect("rx_pending_processing overflow");
                assert_eq!(
                    after_pp, expected_pp,
                    "OUT EndpointInspect rx_pending_processing unexpected after Err(IO) (before={}, after={})",
                    mid_pending_proc, after_pp
                );
            }
        }
    }

    let ep_nodes_before_teardown = snapshot_endpoint_inspect_nodes().await;
    let prev_event_max_idx: HashMap<String, Option<u32>> = ep_nodes_before_teardown
        .iter()
        .map(|n| (n.name.clone(), inspect_event_entries(n).into_iter().map(|(idx, _)| idx).max()))
        .collect();
    let prev_snapshot_max_idx: HashMap<String, Option<u32>> = ep_nodes_before_teardown
        .iter()
        .map(|n| {
            let max_idx = n
                .get_child("transfer_snapshots")
                .and_then(|s| s.children.iter().filter_map(|c| c.name.parse::<u32>().ok()).max());
            (n.name.clone(), max_idx)
        })
        .collect();

    deactivate_endpoints(mock, proxy).await;

    let ep_nodes_after = snapshot_endpoint_inspect_nodes().await;
    for ep_node in &ep_nodes_after {
        assert_eq!(
            inspect_uint(ep_node, "in_flight_requests").unwrap_or(0),
            0,
            "EndpointInspect node '{}' still reports non-zero in_flight_requests after teardown",
            ep_node.name
        );
        if let Some(snapshots) = ep_node.get_child("transfer_snapshots") {
            for entry in &snapshots.children {
                for prop in ["@time", "total_bytes_tx", "total_bytes_rx", "max_bytes_per_second"] {
                    assert!(
                        inspect_uint(entry, prop).is_some(),
                        "EndpointInspect '{}' transfer_snapshots '{}' missing '{}'",
                        ep_node.name,
                        entry.name,
                        prop
                    );
                }
            }
        }
    }
    if ep_nodes_after.iter().any(|n| inspect_bool(n, "cancelled") == Some(true)) {
        assert!(
            ep_nodes_after.iter().any(|n| {
                let prev_max = prev_event_max_idx.get(&n.name).copied().flatten();
                inspect_event_entries(n)
                    .into_iter()
                    .filter(|(idx, _)| prev_max.is_none_or(|prev| *idx > prev))
                    .any(|(_, ev)| ev.contains("CancelAll"))
            }),
            "Expected at least one EndpointInspect node event_history to record a new CancelAll event"
        );
        assert!(
            ep_nodes_after.iter().any(|n| {
                let prev_max = prev_snapshot_max_idx.get(&n.name).copied().flatten();
                n.get_child("transfer_snapshots").is_some_and(|s| {
                    s.children.iter().any(|c| {
                        c.name
                            .parse::<u32>()
                            .ok()
                            .is_some_and(|idx| prev_max.is_none_or(|prev| idx > prev))
                    })
                })
            }),
            "Expected at least one EndpointInspect node to record a new transfer_snapshots entry on CancelAll"
        );
    }
}

async fn verify_cancel_all_barrier<F>(
    mock: &MockUsbFunction,
    out_addr: u8,
    initial_depth: usize,
    label: &str,
    completions: &[(Result<(), Status>, u64)],
    expect_rearm: bool,
    can_inspect_during_hold: bool,
    make_fidl_fut: impl FnOnce() -> F,
) where
    F: Future<Output = Result<Result<(), i32>, fidl::Error>>,
{
    let expected_in_flight =
        u64::try_from(initial_depth.checked_sub(completions.len()).unwrap_or_else(|| {
            panic!(
                "Endpoint 0x{:02x} initial_depth ({}) < {} completions for {}",
                out_addr,
                initial_depth,
                completions.len(),
                label
            )
        }))
        .unwrap();

    // Query EndpointInspect capability before holding CancelAll so drivers that issue
    // wire_sync()->CancelAll() on their dispatcher do not block Inspect snapshotting.
    let has_in_flight_inspect = snapshot_bulk_out_inspect_node()
        .await
        .and_then(|n| inspect_uint(&n, "in_flight_requests"))
        .is_some();

    let hold_start_idx = {
        let mut state = mock.state.lock();
        state.hold_cancel_all = true;
        state.events.len()
    };
    let fidl_fut = make_fidl_fut();
    futures::pin_mut!(fidl_fut);

    {
        let wait_cancel_fut = mock.wait_for_held_cancel_all_on(out_addr, hold_start_idx).fuse();
        futures::pin_mut!(wait_cancel_fut);
        let mut fidl_fused = (&mut fidl_fut).fuse();
        futures::select! {
            res = fidl_fused => {
                panic!(
                    "{} completed early while CancelAll on 0x{:02x} was held: {:?}",
                    label, out_addr, res
                );
            }
            () = wait_cancel_fut => {}
        }
    }

    let before_queue_calls = {
        let state = mock.state.lock();
        let ep = state.endpoints.get(&out_addr).unwrap();
        let calls = ep.state.lock().queue_requests_calls;
        for &(status, size) in completions {
            assert!(
                ep.complete_next(status, size).is_some(),
                "Expected queued request on 0x{:02x} during {} barrier ({:?})",
                out_addr,
                label,
                status
            );
        }
        calls
    };

    if has_in_flight_inspect && can_inspect_during_hold {
        let mut polls: u64 = 0;
        let (observed_in_flight, observed_pending_proc) = loop {
            assert!(
                futures::poll!(&mut fidl_fut).is_pending(),
                "{} completed while CancelAll was still held",
                label
            );
            let out_node = snapshot_bulk_out_inspect_node()
                .await
                .unwrap_or_else(|| panic!("bulk_out EndpointInspect disappeared during {}", label));
            let pending_proc = inspect_uint(&out_node, "rx_pending_processing");
            assert_eq!(
                pending_proc,
                Some(0),
                "{}: completion was buffered (rx_pending_processing={:?}) instead of returned to pool",
                label,
                pending_proc
            );
            let in_flight = inspect_uint(&out_node, "in_flight_requests");
            if in_flight == Some(expected_in_flight) {
                break (in_flight, pending_proc);
            }
            polls += 1;
            if polls.is_multiple_of(200) {
                log::warn!(
                    "Still waiting for bulk_out in_flight_requests == {} during {} (current={:?})",
                    expected_in_flight,
                    label,
                    in_flight
                );
            }
            fasync::Timer::new(Duration::from_millis(5)).await;
        };
        assert_eq!(
            observed_in_flight,
            Some(expected_in_flight),
            "{}: expected in_flight_requests == {}",
            label,
            expected_in_flight
        );
        assert_eq!(
            observed_pending_proc,
            Some(0),
            "{}: expected rx_pending_processing == 0",
            label
        );
    } else {
        // Driver does not expose EndpointInspect (e.g. usb-zero-function).
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(
            futures::poll!(&mut fidl_fut).is_pending(),
            "{} completed while CancelAll was still held",
            label
        );
    }

    let during_hold_queue_calls = {
        let state = mock.state.lock();
        state.endpoints.get(&out_addr).unwrap().state.lock().queue_requests_calls
    };
    assert_eq!(
        during_hold_queue_calls, before_queue_calls,
        "Endpoint 0x{:02x} re-queued requests while CancelAll barrier was held during {}",
        out_addr, label
    );

    mock.release_held_cancel_all();
    fidl_fut
        .await
        .unwrap_or_else(|e| panic!("{} FIDL call failed: {:?}", label, e))
        .map_err(Status::err_from_raw)
        .unwrap_or_else(|s| panic!("{} failed after releasing CancelAll: {:?}", label, s));

    if expect_rearm {
        mock.wait_for_endpoint_full_queue(out_addr).await;
        let rearmed_depth = {
            let state = mock.state.lock();
            state.endpoints.get(&out_addr).unwrap().state.lock().requests.len()
        };
        assert_eq!(
            rearmed_depth, initial_depth,
            "Endpoint 0x{:02x} did not re-arm full RX pool after {}",
            out_addr, label
        );
    } else if has_in_flight_inspect {
        let post_release_queue_calls = {
            let state = mock.state.lock();
            state.endpoints.get(&out_addr).unwrap().state.lock().queue_requests_calls
        };
        assert_eq!(
            post_release_queue_calls, before_queue_calls,
            "Endpoint 0x{:02x} re-queued requests after {} CancelAll barrier released",
            out_addr, label
        );
        let mut polls: u64 = 0;
        loop {
            if let Some(out_node) = snapshot_bulk_out_inspect_node().await {
                let in_flight = inspect_uint(&out_node, "in_flight_requests");
                let pending_proc = inspect_uint(&out_node, "rx_pending_processing");
                if in_flight == Some(0) && pending_proc == Some(0) {
                    break;
                }
            }
            polls += 1;
            if polls.is_multiple_of(200) {
                log::warn!(
                    "Still waiting for bulk_out EndpointInspect to drain after {} release",
                    label
                );
            }
            fasync::Timer::new(Duration::from_millis(5)).await;
        }
    }
}

/// Verifies that:
/// 1. Buffered RX completions (`Status::OK` arriving with no upper-layer consumer attached) are
///    cleanly drained and returned to the endpoint pool on `SetInterface(alt 0)` and
///    `SetConfigured(false)`.
/// 2. In-flight `Status::OK` and `Status::IO` completions arriving while `CancelAll` is held at a
///    teardown or reconfiguration barrier (`SetInterface(alt 1)`, `SetInterface(alt 0)`, or
///    `SetConfigured(false)`) are returned to the pool without re-queuing while the barrier is
///    held, and the barrier resolves cleanly once `CancelAll` is released.
pub async fn verify_endpoint_offline_and_barrier_completions(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let alt_iface =
        parsed_config.alt_interfaces().into_iter().next().map(|i| (i.interface_num, i.alt_setting));

    // Part 1: Buffered RX completion drained on SetInterface(alt 0) and SetConfigured(false).
    let (_, endpoints_with_queued_requests) =
        configure_and_activate_endpoints(mock, proxy, parsed_config).await;

    let Some(out_addr) =
        endpoints_with_queued_requests.into_iter().filter(|addr| (addr & 0x80) == 0).min()
    else {
        deactivate_endpoints(mock, proxy).await;
        return;
    };

    let initial_depth = {
        let state = mock.state.lock();
        state.endpoints.get(&out_addr).unwrap().state.lock().requests.len()
    };

    let before_pp = snapshot_bulk_out_inspect_node()
        .await
        .and_then(|n| inspect_uint(&n, "rx_pending_processing"));
    let before_q = {
        let state = mock.state.lock();
        let ep = state.endpoints.get(&out_addr).unwrap();
        let q = ep.state.lock().queue_requests_calls;
        assert!(
            ep.complete_next(Ok(()), 64).is_some(),
            "Expected queued request on OUT endpoint 0x{:02x} for Part 1 Ok(64)",
            out_addr
        );
        q
    };
    let _ = wait_for_requeue_or_buffered_inspect(
        mock,
        out_addr,
        before_q,
        before_pp,
        true,
        1,
        "Part 1 Ok(64)",
    )
    .await;

    if let Some((iface_num, alt_setting)) = alt_iface {
        proxy
            .set_interface(iface_num, 0)
            .await
            .expect("SetInterface(alt 0) FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface(alt 0) failed");

        {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&out_addr).unwrap();
            assert!(
                ep.state.lock().requests.is_empty(),
                "OUT endpoint 0x{:02x} still has pending requests after SetInterface(alt 0)",
                out_addr
            );
        }
        if let Some(out_node) = snapshot_bulk_out_inspect_node().await {
            assert_eq!(
                inspect_uint(&out_node, "in_flight_requests").unwrap_or(0),
                0,
                "Buffered RX completion was not returned to pool on SetInterface(alt 0)"
            );
            assert_eq!(
                inspect_uint(&out_node, "rx_pending_processing"),
                Some(0),
                "rx_pending_processing was not cleared on SetInterface(alt 0)"
            );
        }

        // Re-enable alt_setting, wait for full RX pool to be queued, and buffer another RX
        // completion before SetConfigured(false).
        proxy
            .set_interface(iface_num, alt_setting)
            .await
            .expect("SetInterface(alt) FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface(alt) failed");
        mock.wait_for_endpoint_full_queue(out_addr).await;
        assert_eq!(
            mock.state.lock().endpoints.get(&out_addr).unwrap().state.lock().requests.len(),
            initial_depth,
            "OUT endpoint 0x{:02x} did not re-arm full RX pool after SetInterface({}, {})",
            out_addr,
            iface_num,
            alt_setting
        );

        let before_pp2 = snapshot_bulk_out_inspect_node()
            .await
            .and_then(|n| inspect_uint(&n, "rx_pending_processing"));
        let before_q2 = {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&out_addr).unwrap();
            let q = ep.state.lock().queue_requests_calls;
            assert!(
                ep.complete_next(Ok(()), 64).is_some(),
                "Expected queued request on OUT endpoint 0x{:02x} for Part 1 SetConfigured(false) Ok(64)",
                out_addr
            );
            q
        };
        let _ = wait_for_requeue_or_buffered_inspect(
            mock,
            out_addr,
            before_q2,
            before_pp2,
            true,
            1,
            "Part 1 SetConfigured(false) Ok(64)",
        )
        .await;
    }

    deactivate_endpoints(mock, proxy).await;
    for ep_node in &snapshot_endpoint_inspect_nodes().await {
        assert_eq!(
            inspect_uint(ep_node, "in_flight_requests").unwrap_or(0),
            0,
            "EndpointInspect '{}' in_flight_requests != 0 after SetConfigured(false) with buffered completion",
            ep_node.name
        );
        assert_eq!(
            inspect_uint(ep_node, "rx_pending_processing"),
            Some(0),
            "EndpointInspect '{}' rx_pending_processing != 0 after SetConfigured(false)",
            ep_node.name
        );
    }

    // Part 2: Completions arriving while CancelAll barrier is held during reconfiguration/teardown.
    let (_, endpoints_with_queued_requests) =
        configure_and_activate_endpoints(mock, proxy, parsed_config).await;
    let out_addr = endpoints_with_queued_requests
        .into_iter()
        .filter(|addr| (addr & 0x80) == 0)
        .min()
        .expect("Expected active OUT endpoint in Part 2");
    let initial_depth = {
        let state = mock.state.lock();
        state.endpoints.get(&out_addr).unwrap().state.lock().requests.len()
    };

    // Drivers that call wire_sync()->CancelAll() on their main dispatcher (e.g. rndis-function)
    // block both RX completion handling and Inspect lazy-node snapshotting until CancelAll returns.
    let can_inspect_during_hold = !parsed_config.is_rndis();

    if let Some((iface_num, alt_setting)) = alt_iface {
        // 2a. Barrier during SetInterface(iface_num, alt_setting) reconfiguration.
        verify_cancel_all_barrier(
            mock,
            out_addr,
            initial_depth,
            &format!("SetInterface({}, {})", iface_num, alt_setting),
            &[(Err(Status::IO), 0), (Ok(()), 64)],
            true,
            can_inspect_during_hold,
            || proxy.set_interface(iface_num, alt_setting),
        )
        .await;

        // 2b. Barrier during SetInterface(iface_num, 0) offline transition.
        verify_cancel_all_barrier(
            mock,
            out_addr,
            initial_depth,
            &format!("SetInterface({}, 0)", iface_num),
            &[(Ok(()), 123)],
            false,
            can_inspect_during_hold,
            || proxy.set_interface(iface_num, 0),
        )
        .await;

        // Re-enable alt_setting so Part 2c (SetConfigured(false) barrier) also runs with
        // active data endpoints on alternate-interface drivers.
        proxy
            .set_interface(iface_num, alt_setting)
            .await
            .expect("SetInterface(alt) FIDL call failed")
            .map_err(Status::err_from_raw)
            .expect("SetInterface(alt) failed");
        mock.wait_for_endpoint_full_queue(out_addr).await;
        assert_eq!(
            mock.state.lock().endpoints.get(&out_addr).unwrap().state.lock().requests.len(),
            initial_depth,
            "OUT endpoint 0x{:02x} did not re-arm full RX pool before SetConfigured(false) barrier",
            out_addr
        );
    }

    // 2c. Barrier during SetConfigured(false) across all drivers with an active OUT endpoint.
    verify_cancel_all_barrier(
        mock,
        out_addr,
        initial_depth,
        "SetConfigured(false)",
        &[(Ok(()), 64), (Err(Status::IO), 0)],
        false,
        can_inspect_during_hold,
        || proxy.set_configured(false, fusb_descriptor::UsbSpeed::High),
    )
    .await;

    deactivate_endpoints(mock, proxy).await;
}

pub(crate) async fn wait_for_prequeued_interrupt_endpoints(
    mock: &MockUsbFunction,
    parsed_config: &ParsedUsbConfig,
) {
    let intr_eps = parsed_config.interrupt_endpoints();
    if parsed_config.is_usb_zero_source_sink() {
        for addr in intr_eps {
            mock.wait_for_endpoint_full_queue(addr).await;
        }
    } else if parsed_config.is_usb_zero_loopback() {
        for addr in intr_eps
            .into_iter()
            .filter(|addr| (*addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0)
        {
            mock.wait_for_endpoint_half_queue(addr).await;
        }
    } else if parsed_config.is_cdc() {
        // CDC queues a 2-request notification batch (NETWORK_CONNECTION + CONNECTION_SPEED_CHANGE)
        // on SetConfigured(true), exercising Ok(8) and Err(CANCELED) below.
        for addr in intr_eps {
            mock.wait_for_endpoint_min_queued_requests(addr, 2).await;
        }
    }
}

/// Verifies `Endpoint.OnCompletion` handling on interrupt endpoints (both `ZX_OK` and
/// non-requeuing error statuses `ZX_ERR_CANCELED` / `ZX_ERR_IO_NOT_PRESENT`) using purely
/// event-driven mock waiters.
pub async fn verify_interrupt_endpoint_completions(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    let intr_eps = parsed_config.interrupt_endpoints();
    if intr_eps.is_empty() {
        return;
    }

    proxy
        .set_configured(true, fusb_descriptor::UsbSpeed::High)
        .await
        .expect("SetConfigured(true) FIDL call failed")
        .map_err(Status::err_from_raw)
        .expect("SetConfigured(true) failed");

    if parsed_config.is_usb_zero() || parsed_config.is_cdc() {
        wait_for_prequeued_interrupt_endpoints(mock, parsed_config).await;
    } else if let Some(comm_iface) = parsed_config.rndis_comm_interface() {
        // Queue 3 RNDIS notifications via RNDIS_KEEPALIVE_MSG so the interrupt IN endpoint
        // exercises all 3 completion paths: Ok(8), Err(CANCELED), and Err(IO_NOT_PRESENT).
        let intr_in_eps = parsed_config.interrupt_in_endpoints();
        for req_id in 1..=3u32 {
            let before_calls: Vec<(u8, usize)> = {
                let state = mock.state.lock();
                intr_in_eps
                    .iter()
                    .filter_map(|&addr| {
                        state
                            .endpoints
                            .get(&addr)
                            .map(|ep| (addr, ep.state.lock().queue_requests_calls))
                    })
                    .collect()
            };
            send_rndis_keepalive(proxy, comm_iface, req_id).await;
            for (addr, prev_calls) in before_calls {
                mock.wait_for_endpoint_queue_calls_above(addr, prev_calls).await;
            }
        }
    }

    let complete_intr_next = |ep_addr: u8, status: Result<(), Status>, actual: u64, label: &str| {
        let state = mock.state.lock();
        let ep = state
            .endpoints
            .get(&ep_addr)
            .unwrap_or_else(|| panic!("Endpoint 0x{:02x} not found in mock state", ep_addr));
        assert!(
            ep.complete_next(status, actual).is_some(),
            "Expected queued request on interrupt endpoint 0x{:02x} for {}",
            ep_addr,
            label
        );
    };

    let mut expected_final_queue_counts = Vec::new();
    let mut deferred_io_not_present = Vec::new();
    for &addr in &intr_eps {
        if parsed_config.is_usb_zero_loopback()
            && (addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) != 0
        {
            // Loopback forwards completed OUT buffers asynchronously to interrupt IN; wait until
            // all 3 transfers triggered on OUT arrive so IN exercises Ok(8), CANCELED, and IO_NOT_PRESENT.
            mock.wait_for_endpoint_min_queued_requests(addr, 3).await;
        }
        let (initial_depth, before_ok_calls) = {
            let state = mock.state.lock();
            let Some(ep) = state.endpoints.get(&addr) else {
                continue;
            };
            let ep_state = ep.state.lock();
            if ep_state.requests.is_empty() {
                continue;
            }
            (ep_state.requests.len(), ep_state.queue_requests_calls)
        };

        complete_intr_next(addr, Ok(()), 8, "Ok(8)");

        // Loopback only re-queues interrupt OUT; write_task does not re-queue interrupt IN.
        let re_queues_on_completion = parsed_config.is_usb_zero_source_sink()
            || (parsed_config.is_usb_zero_loopback()
                && (addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0);

        if re_queues_on_completion {
            mock.wait_for_endpoint_queue_calls_above(addr, before_ok_calls).await;
            let (after_depth, _, _) = read_queue_snapshot(mock, addr);
            assert_eq!(
                after_depth, initial_depth,
                "Interrupt endpoint 0x{:02x} did not restore full depth after Ok(8) completion (expected {}, got {})",
                addr, initial_depth, after_depth
            );
            if parsed_config.is_usb_zero_loopback() {
                // Seed a second forwarded IN transfer (alongside the initial Ok(8) and trailing
                // CANCELED Ok(8) probe below) so interrupt IN accumulates 3 requests.
                let (_, seed_before_calls, _) = read_queue_snapshot(mock, addr);
                complete_intr_next(addr, Ok(()), 8, "Loopback IN seed Ok(8)");
                mock.wait_for_endpoint_queue_calls_above(addr, seed_before_calls).await;
            }
        }

        let (remaining, canceled_before_calls, canceled_before_events) =
            read_queue_snapshot(mock, addr);
        if remaining > 0 {
            if re_queues_on_completion && remaining > 2 {
                // Send CANCELED + Ok(8) in one OnCompletion batch so its single QueueRequests
                // reply proves Status::CANCELED was polled and dropped without re-queuing before
                // SetConfigured(false) aborts the pump task.
                let (after_probe_calls, after_probe_events) =
                    verify_canceled_via_trailing_ok_probe(
                        mock,
                        addr,
                        8,
                        remaining,
                        canceled_before_calls,
                        canceled_before_events,
                        "Status::CANCELED",
                    )
                    .await;
                expected_final_queue_counts.push((addr, after_probe_calls, after_probe_events));
            } else {
                complete_intr_next(addr, Err(Status::CANCELED), 0, "Status::CANCELED");
                expected_final_queue_counts.push((
                    addr,
                    canceled_before_calls,
                    canceled_before_events,
                ));
            }
            if remaining > 1 {
                if parsed_config.is_usb_zero_loopback() {
                    // Loopback shares one task across OUT and IN streams; defer IO_NOT_PRESENT
                    // until all interrupt endpoints finish their Ok(8) / CANCELED checks.
                    deferred_io_not_present.push(addr);
                } else {
                    complete_intr_next(
                        addr,
                        Err(Status::IO_NOT_PRESENT),
                        0,
                        "Status::IO_NOT_PRESENT",
                    );
                }
            }
        }
    }

    for addr in deferred_io_not_present {
        complete_intr_next(addr, Err(Status::IO_NOT_PRESENT), 0, "Status::IO_NOT_PRESENT");
    }

    deactivate_endpoints(mock, proxy).await;

    for (addr, expected_calls, expected_events) in expected_final_queue_counts {
        let (_, after_calls, after_events) = read_queue_snapshot(mock, addr);
        assert_eq!(
            after_calls, expected_calls,
            "Interrupt endpoint 0x{:02x} unexpectedly re-queued after CANCELED/IO_NOT_PRESENT completions",
            addr
        );
        assert_eq!(
            after_events, expected_events,
            "Interrupt endpoint 0x{:02x} emitted unexpected QueueRequests event after CANCELED/IO_NOT_PRESENT/deactivation",
            addr
        );
    }
}
