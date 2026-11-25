// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::inspect::{
    inspect_uint, snapshot_bulk_out_inspect_node, snapshot_endpoint_inspect_nodes,
};
use crate::mock::{MockEvent, MockUsbFunction};
use crate::{ParsedUsbConfig, configure_and_activate_endpoints};
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fuchsia_async as fasync;
use futures::FutureExt;
use std::collections::HashSet;
use std::time::Duration;
use zx::Status;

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

    // Intentionally unbounded: relies on the test framework timeout on a stuck driver rather than
    // silently breaking on timeout and masking an incomplete SetConfigured(false) drain.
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
                "Still waiting for EndpointInspect drain after SetConfigured(false): \
                 (node, in_flight_requests, rx_pending_requests) = {:?}",
                pending
            );
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }
}

/// Verifies `Endpoint.RegisterVmos`, initial `Endpoint.QueueRequests` buffer sizing and bounds
/// against registered VMO capacities, `SetInterface(0, 0)` `EndpointClearStall` behavior, and
/// `CancelAll` -> `DisableEndpoint` -> `UnregisterVmos` ordering on `SetConfigured(false)`.
pub async fn verify_endpoint_vmo_registration_and_teardown_order(
    mock: &MockUsbFunction,
    proxy: &fusb_function::UsbFunctionInterfaceProxy,
    parsed_config: &ParsedUsbConfig,
) {
    // 1. While unconfigured, SetInterface(0, 0) must not issue EndpointClearStall on disabled
    // endpoints.
    let uncfg_set_iface_start = mock.state.lock().events.len();
    let _ = proxy.set_interface(0, 0).await;
    {
        let state = mock.state.lock();
        let clear_stall_while_unconfigured = state.events[uncfg_set_iface_start..]
            .iter()
            .any(|e| matches!(e, MockEvent::EndpointClearStall { .. }));
        assert!(
            !clear_stall_while_unconfigured,
            "SetInterface(0, 0) while unconfigured unexpectedly issued EndpointClearStall"
        );
    }

    // 2. Activate endpoints and verify RegisterVmos + queued request buffer bounds and sizing.
    let _ = configure_and_activate_endpoints(mock, proxy, parsed_config).await;

    {
        let state = mock.state.lock();
        assert!(!state.endpoints.is_empty(), "No endpoints allocated by driver");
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
                assert_eq!(
                    ep_state.requests.len(),
                    ep_state.vmo_sizes.len(),
                    "Active bulk endpoint 0x{:02x} queued {} requests, expected full registered VMO pool depth {}",
                    addr,
                    ep_state.requests.len(),
                    ep_state.vmo_sizes.len()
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
                    match &region.buffer {
                        Some(fusb_request::Buffer::VmoId(vmo_id)) => {
                            let registered_size =
                                ep_state.vmo_sizes.get(vmo_id).copied().unwrap_or_else(|| {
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
                            if is_bulk {
                                assert_eq!(
                                    req_size, registered_size,
                                    "Bulk endpoint 0x{:02x} pre-queued Request size {} did not use full registered VMO size {}",
                                    addr, req_size, registered_size
                                );
                            }
                        }
                        Some(fusb_request::Buffer::Data(data)) => {
                            assert!(
                                req_size > 0
                                    && req_offset
                                        .checked_add(req_size)
                                        .is_some_and(|end| end <= data.len() as u64),
                                "Endpoint 0x{:02x} queued inline Data Request range [{}..+{}) out of bounds for buffer len {}",
                                addr,
                                req_offset,
                                req_size,
                                data.len()
                            );
                        }
                        other => panic!(
                            "Endpoint 0x{:02x} queued Request with missing/unknown buffer: {:?}",
                            addr, other
                        ),
                    }
                }
            }
        }
    }

    // 3. For drivers with a single default interface (no alternate settings with endpoints),
    // verify SetInterface(0, 0) while configured either succeeds (clearing all configured endpoints
    // if it clears endpoint halts) or returns NOT_SUPPORTED per USB 2.0 §9.4.10.
    let has_alt_interfaces =
        parsed_config.interfaces.iter().any(|i| i.alt_setting > 0 && !i.endpoints.is_empty());
    if !has_alt_interfaces {
        let cfg_set_iface_start = mock.state.lock().events.len();
        match proxy.set_interface(0, 0).await.expect("SetInterface(0, 0) FIDL call failed") {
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
                    let expected_configured: HashSet<u8> =
                        state.configured_endpoints.keys().copied().collect();
                    assert_eq!(
                        cleared_eps, expected_configured,
                        "SetInterface(0, 0) EndpointClearStall set {:?} did not match configured endpoints {:?}",
                        cleared_eps, expected_configured
                    );
                }
            }
            Err(raw) => assert_eq!(
                Status::err_from_raw(raw),
                Status::NOT_SUPPORTED,
                "SetInterface(0, 0) while configured returned unexpected error"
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

enum CompletionOutcome {
    Requeued,
    Buffered(u64),
}

async fn wait_for_requeue_or_buffered_inspect(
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
    let target_pp = before_pp + expected_buffered_delta;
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

async fn verify_non_requeuing_error_completion(
    mock: &MockUsbFunction,
    addr: u8,
    is_in: bool,
    expects_bulk_out_inspect: bool,
    allows_buffered_error_replies: bool,
    status: Status,
    status_label: &str,
) {
    let before_metrics = wait_for_out_metrics(addr, is_in, expects_bulk_out_inspect).await;

    let (before_depth, before_queue_calls) = {
        let state = mock.state.lock();
        let ep = state.endpoints.get(&addr).unwrap();
        let ep_state = ep.state.lock();
        (ep_state.requests.len(), ep_state.queue_requests_calls)
    };
    {
        let state = mock.state.lock();
        let ep = state.endpoints.get(&addr).unwrap();
        let sent = ep.complete_next(Err(status), 0);
        assert!(
            sent.is_some(),
            "Expected queued request on endpoint 0x{:02x} for {}",
            addr,
            status_label
        );
    }

    let Some(before) = before_metrics else {
        // Endpoints without bulk_out EndpointInspect (e.g. usb-zero-function) have their
        // cumulative queue_requests_calls verified after deactivate_endpoints synchronizes with
        // the driver over SetConfigured(false).
        return;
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
        !parsed_config.is_usb_zero_source_sink() && !parsed_config.is_virtual_bus_tester();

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

    let mut expected_final_queue_calls = Vec::with_capacity(active_eps.len());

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

        // Record queue_requests_calls before the non-requeuing checks (1a, 3, 4) so that
        // post-deactivate_endpoints verification catches any delayed/async-task re-queues too.
        let non_requeue_baseline_calls = {
            let state = mock.state.lock();
            state.endpoints.get(&addr).unwrap().state.lock().queue_requests_calls
        };
        expected_final_queue_calls.push((addr, non_requeue_baseline_calls));

        // 1a. Standalone OnCompletion(ZX_ERR_CANCELED) must never re-queue or record failed_bytes_rx.
        verify_non_requeuing_error_completion(
            mock,
            addr,
            is_in,
            expects_bulk_out_inspect,
            allows_buffered_error_replies,
            Status::CANCELED,
            "ZX_ERR_CANCELED",
        )
        .await;

        // 3. OnCompletion(ZX_ERR_BAD_STATE) on non-SourceSink endpoints must return to pool
        // without re-queuing in a tight loop or incrementing failed_bytes_rx.
        if !has_active_in_pump {
            verify_non_requeuing_error_completion(
                mock,
                addr,
                is_in,
                expects_bulk_out_inspect,
                allows_buffered_error_replies,
                Status::BAD_STATE,
                "ZX_ERR_BAD_STATE",
            )
            .await;
        }

        // 4. Disconnect OnCompletion(ZX_ERR_IO_NOT_PRESENT) must halt/return to pool without
        // re-queuing in a tight loop or incrementing failed_bytes_rx.
        verify_non_requeuing_error_completion(
            mock,
            addr,
            is_in,
            expects_bulk_out_inspect,
            allows_buffered_error_replies,
            Status::IO_NOT_PRESENT,
            "ZX_ERR_IO_NOT_PRESENT",
        )
        .await;
    }

    deactivate_endpoints(mock, proxy).await;

    for (addr, expected_calls) in expected_final_queue_calls {
        let after_calls = {
            let state = mock.state.lock();
            state.endpoints.get(&addr).unwrap().state.lock().queue_requests_calls
        };
        assert_eq!(
            after_calls, expected_calls,
            "Endpoint 0x{:02x} unexpectedly re-queued after non-requeuing error completions",
            addr
        );
    }
}
