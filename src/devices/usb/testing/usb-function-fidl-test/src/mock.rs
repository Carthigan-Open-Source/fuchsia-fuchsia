// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::descriptors::{
    USB_ENDPOINT_XFER_BULK, USB_ENDPOINT_XFER_CONTROL, USB_ENDPOINT_XFER_INT,
    USB_ENDPOINT_XFER_ISOC,
};
use fidl::endpoints::{ControlHandle, RequestStream, ServerEnd};
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, TryStreamExt};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use zx::{Status, Vmo};

#[derive(Debug, Clone, PartialEq)]
pub struct AllocatedEndpointSpec {
    pub addr: u8,
    pub direction: fusb_descriptor::EndpointDirection,
    pub transfer_type: u8,
    pub max_packet_size: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MockEvent {
    AllocResources {
        interface_nums: Vec<u8>,
        endpoints: Vec<u8>,
        endpoint_specs: Vec<AllocatedEndpointSpec>,
        string_indices: Vec<u8>,
        strings: Vec<String>,
    },
    Configure {
        descriptors: Vec<u8>,
    },
    Deconfigure,
    ConfigureEndpoint {
        ep_addr: u8,
    },
    DisableEndpoint {
        ep_addr: u8,
    },
    EndpointSetStall {
        ep_addr: u8,
    },
    EndpointClearStall {
        ep_addr: u8,
    },
    DisconnectEndpoint {
        ep_addr: u8,
    },
    SetConfiguredSend {
        configured: bool,
    },
    SetConfiguredReply {
        configured: bool,
    },
    SetInterfaceSend {
        interface: u8,
        alt_setting: u8,
    },
    SetInterfaceReply {
        interface: u8,
        alt_setting: u8,
    },
    RegisterVmos {
        ep_addr: u8,
        count: usize,
    },
    UnregisterVmos {
        ep_addr: u8,
        count: usize,
    },
    QueueRequests {
        ep_addr: u8,
        count: usize,
    },
    CancelAll {
        ep_addr: u8,
    },
}

#[derive(Debug)]
pub struct MockEndpointState {
    pub requests: Vec<fusb_request::Request>,
    pub halted_requests: Vec<fusb_request::Request>,
    pub stalled: bool,
    pub vmos: HashMap<u64, Vmo>,
    pub vmo_sizes: HashMap<u64, u64>,
    pub queue_requests_calls: usize,
    queue_requests_notifiers: Vec<oneshot::Sender<()>>,
}

const MAX_REGISTERED_VMO_SIZE: u64 = 4 * 1024 * 1024;
const INITIAL_COMPOSITE_INTERFACE_NUM: u8 = 2;
const INITIAL_COMPOSITE_IN_EP_NUM: u8 = 3;
const INITIAL_COMPOSITE_OUT_EP_NUM: u8 = 2;
const INITIAL_COMPOSITE_STRING_INDEX: u8 = 4;

fn register_vmo_entry(
    ep_addr: u8,
    state: &mut MockEndpointState,
    info: fusb_endpoint::VmoInfo,
) -> Option<fusb_endpoint::VmoHandle> {
    let Some(id) = info.id else {
        log::warn!("ep {ep_addr:#x}: VmoInfo missing required id");
        return None;
    };
    if state.vmos.contains_key(&id) {
        log::warn!("ep {ep_addr:#x}: VMO ID {id} already registered");
        return None;
    }

    let required_rights = zx::Rights::TRANSFER
        | zx::Rights::DUPLICATE
        | zx::Rights::MAP
        | zx::Rights::READ
        | zx::Rights::WRITE;
    let disallowed_flags = zx::VmoInfoFlags::RESIZABLE
        | zx::VmoInfoFlags::PAGER_BACKED
        | zx::VmoInfoFlags::DISCARDABLE;

    let (vmo, size) = match (info.size, info.vmo) {
        (None, Some(supplied)) => match supplied.info() {
            Ok(vmo_info)
                if vmo_info.size_bytes > 0
                    && vmo_info.size_bytes <= MAX_REGISTERED_VMO_SIZE
                    && vmo_info.flags.contains(zx::VmoInfoFlags::PAGED)
                    && !vmo_info.flags.intersects(disallowed_flags)
                    && vmo_info.cache_policy() == zx::CachePolicy::Cached
                    && vmo_info.handle_rights.contains(required_rights) =>
            {
                (supplied, vmo_info.size_bytes)
            }
            Ok(vmo_info) => {
                log::warn!(
                    "ep {ep_addr:#x}: invalid supplied VMO ID {id} (size={}, flags={:?}, \
                     cache_policy={:?}, rights={:?})",
                    vmo_info.size_bytes,
                    vmo_info.flags,
                    vmo_info.cache_policy(),
                    vmo_info.handle_rights
                );
                return None;
            }
            Err(status) => {
                log::warn!("ep {ep_addr:#x}: VMO ID {id} info() failed: {status:?}");
                return None;
            }
        },
        (Some(size), None) if size > 0 && size <= MAX_REGISTERED_VMO_SIZE => {
            match zx::Vmo::create(size) {
                Ok(vmo) => (vmo, size),
                Err(status) => {
                    log::warn!(
                        "ep {ep_addr:#x}: Vmo::create({size}) failed for ID {id}: {status:?}"
                    );
                    return None;
                }
            }
        }
        (Some(size), None) => {
            log::warn!(
                "ep {ep_addr:#x}: invalid VMO size {size} (max={MAX_REGISTERED_VMO_SIZE}) \
                 for ID {id}"
            );
            return None;
        }
        _ => {
            log::warn!("ep {ep_addr:#x}: VmoInfo ID {id} must specify exactly one of size or vmo");
            return None;
        }
    };

    let dup = match vmo.duplicate_handle(zx::Rights::SAME_RIGHTS) {
        Ok(dup) => dup,
        Err(status) => {
            log::warn!("ep {ep_addr:#x}: duplicate_handle failed for ID {id}: {status:?}");
            return None;
        }
    };

    state.vmos.insert(id, vmo);
    state.vmo_sizes.insert(id, size);
    Some(fusb_endpoint::VmoHandle { id: Some(id), vmo: Some(dup), ..Default::default() })
}

#[derive(Debug)]
pub struct MockEndpoint {
    pub addr: u8,
    pub direction: fusb_descriptor::EndpointDirection,
    pub state: Arc<Mutex<MockEndpointState>>,
    completion_tx: mpsc::UnboundedSender<Vec<fusb_endpoint::Completion>>,
    completion_rx: Option<mpsc::UnboundedReceiver<Vec<fusb_endpoint::Completion>>>,
    control_handle: Option<fusb_endpoint::EndpointControlHandle>,
    scope: fasync::Scope,
}

impl MockEndpoint {
    pub fn new(addr: u8, direction: fusb_descriptor::EndpointDirection) -> Self {
        let (completion_tx, completion_rx) = mpsc::unbounded();
        Self {
            addr,
            direction,
            state: Arc::new(Mutex::new(MockEndpointState {
                requests: Vec::new(),
                halted_requests: Vec::new(),
                stalled: false,
                vmos: HashMap::new(),
                vmo_sizes: HashMap::new(),
                queue_requests_calls: 0,
                queue_requests_notifiers: Vec::new(),
            })),
            completion_tx,
            completion_rx: Some(completion_rx),
            control_handle: None,
            scope: fasync::Scope::new_with_name("mock_endpoint"),
        }
    }

    pub fn start(
        &mut self,
        server_end: ServerEnd<fusb_endpoint::EndpointMarker>,
        global_state: Option<Arc<Mutex<MockUsbFunctionState>>>,
    ) {
        let state = self.state.clone();
        let mut completion_rx = self.completion_rx.take().expect("Already started");
        let mut stream = server_end.into_stream();
        let control_handle = stream.control_handle();
        self.control_handle = Some(control_handle.clone());
        let ep_addr = self.addr;

        // Spawn completion forwarder on the endpoint's Scope so dropping MockEndpoint cancels it
        // and drops its ControlHandle clone.
        let ch = control_handle.clone();
        let _ = self.scope.spawn(async move {
            let max = fusb_endpoint::MAX_COMPLETIONS_PER_EVENT as usize;
            while let Some(mut completion) = completion_rx.next().await {
                while !completion.is_empty() {
                    let rest =
                        if completion.len() > max { completion.split_off(max) } else { Vec::new() };
                    if let Err(e) = ch.send_on_completion(completion) {
                        log::error!("Failed to send completion: {:?}", e);
                        return;
                    }
                    completion = rest;
                }
            }
        });

        let completion_tx_clone = self.completion_tx.clone();
        // Spawn request handler on the endpoint's Scope so dropping MockEndpoint cancels it and
        // closes the underlying Zircon channel ServerEnd.
        let _ = self.scope.spawn(async move {
            while let Ok(Some(request)) = stream.try_next().await {
                match request {
                    fusb_endpoint::EndpointRequest::GetInfo { responder } => {
                        let _ = responder.send(Err(Status::NOT_SUPPORTED.into_raw()));
                    }
                    fusb_endpoint::EndpointRequest::GetAlignmentInfo { responder } => {
                        let _ = responder.send(Err(Status::NOT_SUPPORTED.into_raw()));
                    }
                    fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                        let count = vmo_ids.len();
                        let vmos = {
                            let mut state_lock = state.lock();
                            vmo_ids
                                .into_iter()
                                .filter_map(|info| {
                                    register_vmo_entry(ep_addr, &mut state_lock, info)
                                })
                                .collect()
                        };
                        if let Some(ref gs) = global_state {
                            gs.lock().events.push(MockEvent::RegisterVmos { ep_addr, count });
                        }
                        let _ = responder.send(vmos);
                    }
                    fusb_endpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                        let count = vmo_ids.len();
                        {
                            let mut state_lock = state.lock();
                            for id in vmo_ids {
                                state_lock.vmos.remove(&id);
                                state_lock.vmo_sizes.remove(&id);
                            }
                        }
                        if let Some(ref gs) = global_state {
                            gs.lock().events.push(MockEvent::UnregisterVmos { ep_addr, count });
                        }
                        let _ = responder.send(&[], &[]);
                    }
                    fusb_endpoint::EndpointRequest::QueueRequests { req, control_handle: _ } => {
                        let count = req.len();
                        let is_configured = if let Some(ref gs) = global_state {
                            let mut gs_lock = gs.lock();
                            gs_lock.events.push(MockEvent::QueueRequests { ep_addr, count });
                            gs_lock.configured_endpoints.contains_key(&ep_addr)
                        } else {
                            true
                        };

                        if !is_configured {
                            // Endpoint is disabled! Return with IO_NOT_PRESENT to prevent re-queuing
                            send_status_completions(
                                &completion_tx_clone,
                                req,
                                Status::IO_NOT_PRESENT,
                            );
                        } else {
                            // Store in-flight requests for manual completion or cancellation
                            let mut state_lock = state.lock();
                            state_lock.queue_requests_calls += 1;
                            state_lock.requests.extend(req);
                            for tx in state_lock.queue_requests_notifiers.drain(..) {
                                let _ = tx.send(());
                            }
                        }
                    }
                    fusb_endpoint::EndpointRequest::CancelAll { responder } => {
                        let mut maybe_responder = Some(responder);
                        let (fail_status, hold_completions) = if let Some(ref gs) = global_state {
                            let mut gs_lock = gs.lock();
                            gs_lock.events.push(MockEvent::CancelAll { ep_addr });
                            if gs_lock.hold_cancel_all {
                                if let Some(ref sender) = gs_lock.held_cancel_notifier {
                                    let _ = sender.unbounded_send(ep_addr);
                                }
                                gs_lock
                                    .held_cancel_responders
                                    .push((ep_addr, maybe_responder.take().unwrap()));
                                (None, false)
                            } else {
                                if gs_lock.hold_cancel_all_completions {
                                    if let Some(ref sender) = gs_lock.held_cancel_notifier {
                                        let _ = sender.unbounded_send(ep_addr);
                                    }
                                }
                                (
                                    gs_lock.fail_cancel_all_status,
                                    gs_lock.hold_cancel_all_completions,
                                )
                            }
                        } else {
                            (None, false)
                        };
                        let Some(responder) = maybe_responder else {
                            continue;
                        };

                        if !hold_completions {
                            let requests = {
                                let mut state_lock = state.lock();
                                let mut requests = std::mem::take(&mut state_lock.halted_requests);
                                requests.extend(std::mem::take(&mut state_lock.requests));
                                requests
                            };
                            send_status_completions(
                                &completion_tx_clone,
                                requests,
                                Status::CANCELED,
                            );
                        }
                        if let Some(status) = fail_status {
                            let _ = responder.send(Err(status.into_raw()));
                        } else {
                            let _ = responder.send(Ok(()));
                        }
                    }
                }
            }
            state.lock().queue_requests_notifiers.clear();
        });
    }

    pub fn complete_next(&self, status: Result<(), Status>, transfer_size: u64) -> Option<u64> {
        let req = {
            let mut state_lock = self.state.lock();
            if state_lock.stalled || state_lock.requests.is_empty() {
                return None;
            }
            state_lock.requests.remove(0)
        };
        let buf_size = req
            .data
            .as_ref()
            .map(|regions| regions.iter().map(|r| r.size.unwrap_or(0)).sum())
            .unwrap_or(0);
        let _ = self.completion_tx.unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(req),
            status: Some(Status::result_into_raw(status)),
            transfer_size: Some(transfer_size),
            ..Default::default()
        }]);
        Some(buf_size)
    }

    pub fn complete_batch(&self, items: &[(Result<(), Status>, u64)]) -> Vec<u64> {
        let mut completions = Vec::with_capacity(items.len());
        let mut buf_sizes = Vec::with_capacity(items.len());
        {
            let mut state_lock = self.state.lock();
            if state_lock.stalled {
                return Vec::new();
            }
            for &(status, transfer_size) in items {
                if state_lock.requests.is_empty() {
                    break;
                }
                let req = state_lock.requests.remove(0);
                let buf_size = req
                    .data
                    .as_ref()
                    .map(|regions| regions.iter().map(|r| r.size.unwrap_or(0)).sum())
                    .unwrap_or(0);
                buf_sizes.push(buf_size);
                completions.push(fusb_endpoint::Completion {
                    request: Some(req),
                    status: Some(Status::result_into_raw(status)),
                    transfer_size: Some(transfer_size),
                    ..Default::default()
                });
            }
        }
        if !completions.is_empty() {
            let _ = self.completion_tx.unbounded_send(completions);
        }
        buf_sizes
    }

    pub fn read_request_bytes(&self, index: usize) -> Option<Vec<u8>> {
        let state_lock = self.state.lock();
        let req = state_lock.requests.get(index)?;
        let regions = req.data.as_ref()?;
        let mut out = Vec::new();
        for region in regions {
            let vmo_id = region.vmo_id?;
            let offset = region.offset.unwrap_or(0);
            let size = usize::try_from(region.size?).ok()?;
            let vmo = state_lock.vmos.get(&vmo_id)?;
            let start = out.len();
            out.resize(start + size, 0);
            vmo.read(&mut out[start..], offset).ok()?;
        }
        Some(out)
    }

    fn close(&self) {
        {
            let mut state_lock = self.state.lock();
            state_lock.halted_requests.clear();
            state_lock.requests.clear();
            state_lock.stalled = false;
            state_lock.queue_requests_notifiers.clear();
        }
        if let Some(ch) = &self.control_handle {
            ch.shutdown();
        }
    }

    pub fn cancel_all(&self) {
        self.complete_all_with_status(Status::CANCELED);
    }

    pub fn fail_all(&self, status: Status) {
        self.complete_all_with_status(status);
    }

    fn set_stall(&self) {
        let mut state_lock = self.state.lock();
        if !state_lock.stalled {
            state_lock.stalled = true;
            let pre_halt = std::mem::take(&mut state_lock.requests);
            state_lock.halted_requests.extend(pre_halt);
        }
    }

    fn reset_stall(&self) {
        self.state.lock().stalled = false;
    }

    fn clear_stall(&self) {
        let halted_requests = {
            let mut state_lock = self.state.lock();
            if !state_lock.stalled {
                return;
            }
            state_lock.stalled = false;
            std::mem::take(&mut state_lock.halted_requests)
        };
        send_status_completions(&self.completion_tx, halted_requests, Status::IO_REFUSED);
    }

    fn disconnect(&self) {
        {
            let mut state_lock = self.state.lock();
            state_lock.halted_requests.clear();
            state_lock.requests.clear();
            state_lock.stalled = false;
            state_lock.vmos.clear();
            state_lock.vmo_sizes.clear();
            state_lock.queue_requests_notifiers.clear();
        }
        if let Some(ch) = &self.control_handle {
            ch.shutdown_with_epitaph(Status::CANCELED);
        }
    }

    fn complete_all_with_status(&self, status: Status) {
        let requests = {
            let mut state_lock = self.state.lock();
            let mut requests = std::mem::take(&mut state_lock.halted_requests);
            requests.extend(std::mem::take(&mut state_lock.requests));
            requests
        };
        send_status_completions(&self.completion_tx, requests, status);
    }
}

fn send_status_completions(
    completion_tx: &mpsc::UnboundedSender<Vec<fusb_endpoint::Completion>>,
    requests: Vec<fusb_request::Request>,
    status: Status,
) {
    let completions: Vec<fusb_endpoint::Completion> = requests
        .into_iter()
        .map(|req| fusb_endpoint::Completion {
            request: Some(req),
            status: Some(status.into_raw()),
            transfer_size: Some(0),
            ..Default::default()
        })
        .collect();
    if !completions.is_empty() {
        let _ = completion_tx.unbounded_send(completions);
    }
}

#[derive(Debug)]
pub struct MockUsbFunctionState {
    pub interface_client: Option<fusb_function::UsbFunctionInterfaceProxy>,
    interface_ready_notifiers: Vec<oneshot::Sender<fusb_function::UsbFunctionInterfaceProxy>>,
    pub allocated_endpoints: HashSet<u8>,
    pub endpoints: HashMap<u8, MockEndpoint>,
    pub configured_endpoints: HashMap<u8, fusb_function::EndpointConfiguration>,
    endpoints_configured_notifiers: Vec<oneshot::Sender<()>>,
    pub events: Vec<MockEvent>,
    pub fail_configure_status: Option<Status>,
    configure_attempt_notifiers: Vec<oneshot::Sender<()>>,
    active_function_channels: usize,
    pub function_channel_closed: bool,
    function_closed_notifiers: Vec<oneshot::Sender<()>>,
    pub fail_configure_endpoint_nth: Option<(usize, Status)>,
    pub fail_disable_endpoint_status: Option<Status>,
    close_function_txs: Vec<oneshot::Sender<oneshot::Sender<()>>>,
    pub fail_cancel_all_status: Option<Status>,
    pub hold_cancel_all: bool,
    pub hold_cancel_all_completions: bool,
    pub held_cancel_responders: Vec<(u8, fusb_endpoint::EndpointCancelAllResponder)>,
    pub held_cancel_notifier: Option<mpsc::UnboundedSender<u8>>,
    pub hold_disable_endpoint: bool,
    pub held_disable_responders: Vec<(u8, fusb_function::UsbFunctionDisableEndpointResponder)>,
    pub held_disable_notifier: Option<mpsc::UnboundedSender<u8>>,

    next_interface_num: u8,
    next_in_ep_num: u8,
    next_out_ep_num: u8,
    next_string_index: u8,
}

impl MockUsbFunctionState {
    fn check_configured_endpoint(&self, endpoint_address: u8) -> Result<(), Status> {
        if self.interface_client.is_none() {
            return Err(Status::BAD_STATE);
        }
        if !self.allocated_endpoints.contains(&endpoint_address) {
            return Err(Status::NOT_FOUND);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct MockUsbFunction {
    pub state: Arc<Mutex<MockUsbFunctionState>>,
    scope: fasync::Scope,
}

impl MockUsbFunction {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockUsbFunctionState {
                interface_client: None,
                interface_ready_notifiers: Vec::new(),
                allocated_endpoints: HashSet::new(),
                endpoints: HashMap::new(),
                configured_endpoints: HashMap::new(),
                endpoints_configured_notifiers: Vec::new(),
                events: Vec::new(),
                fail_configure_status: None,
                configure_attempt_notifiers: Vec::new(),
                active_function_channels: 0,
                function_channel_closed: false,
                function_closed_notifiers: Vec::new(),
                fail_configure_endpoint_nth: None,
                fail_disable_endpoint_status: None,
                close_function_txs: Vec::new(),
                fail_cancel_all_status: None,
                hold_cancel_all: false,
                hold_cancel_all_completions: false,
                held_cancel_responders: Vec::new(),
                held_cancel_notifier: None,
                hold_disable_endpoint: false,
                held_disable_responders: Vec::new(),
                held_disable_notifier: None,
                next_interface_num: INITIAL_COMPOSITE_INTERFACE_NUM,
                next_in_ep_num: INITIAL_COMPOSITE_IN_EP_NUM,
                next_out_ep_num: INITIAL_COMPOSITE_OUT_EP_NUM,
                next_string_index: INITIAL_COMPOSITE_STRING_INDEX,
            })),
            scope: fasync::Scope::new_with_name("mock_usb_function"),
        }
    }

    pub async fn close_function_server(&self) {
        let txs: Vec<_> = self.state.lock().close_function_txs.drain(..).collect();
        for tx in txs {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(done_tx).is_ok() {
                let _ = done_rx.await;
            }
        }
    }

    pub fn release_held_cancel_all(&self) {
        let mut state_lock = self.state.lock();
        state_lock.hold_cancel_all = false;
        state_lock.held_cancel_notifier = None;
        for ep in state_lock.endpoints.values() {
            ep.cancel_all();
        }
        let responders = std::mem::take(&mut state_lock.held_cancel_responders);
        for (_, responder) in responders {
            let _ = responder.send(Ok(()));
        }
    }

    pub fn release_held_cancel_all_completions(&self) {
        let mut state_lock = self.state.lock();
        state_lock.hold_cancel_all_completions = false;
        state_lock.held_cancel_notifier = None;
        for ep in state_lock.endpoints.values() {
            ep.cancel_all();
        }
    }

    pub async fn wait_for_cancel_all_event(&self, start_idx: usize) {
        let (tx, mut rx) = mpsc::unbounded();
        let already_seen = {
            let mut state = self.state.lock();
            state.held_cancel_notifier = Some(tx);
            state.events[start_idx..].iter().any(|e| matches!(e, MockEvent::CancelAll { .. }))
        };
        if !already_seen {
            let _ = rx.next().await;
        }
        self.state.lock().held_cancel_notifier = None;
    }

    pub fn release_one_held_cancel_all(&self) -> Option<u8> {
        let mut state_lock = self.state.lock();
        let (ep_addr, responder) = state_lock.held_cancel_responders.pop()?;
        if let Some(ep) = state_lock.endpoints.get(&ep_addr) {
            ep.cancel_all();
        }
        let _ = responder.send(Ok(()));
        Some(ep_addr)
    }

    pub fn release_held_cancel_all_except(&self, keep_ep_addr: u8) {
        let mut state_lock = self.state.lock();
        let responders = std::mem::take(&mut state_lock.held_cancel_responders);
        let mut kept = Vec::new();
        for (ep_addr, responder) in responders {
            if ep_addr == keep_ep_addr {
                kept.push((ep_addr, responder));
            } else {
                if let Some(ep) = state_lock.endpoints.get(&ep_addr) {
                    ep.cancel_all();
                }
                let _ = responder.send(Ok(()));
            }
        }
        state_lock.held_cancel_responders = kept;
    }

    pub async fn wait_for_held_cancel_all(&self, hold_start_idx: usize) {
        let (tx, mut rx) = mpsc::unbounded();
        let already_held = {
            let mut state = self.state.lock();
            state.held_cancel_notifier = Some(tx);
            state.events[hold_start_idx..]
                .iter()
                .any(|e| matches!(e, MockEvent::CancelAll { .. }) && state.hold_cancel_all)
        };

        if !already_held {
            let _ = rx.next().await;
        }

        let mut state = self.state.lock();
        state.held_cancel_notifier = None;
    }

    pub async fn wait_for_held_cancel_all_on(&self, target_ep_addr: u8, hold_start_idx: usize) {
        let (tx, mut rx) = mpsc::unbounded();
        loop {
            let seen = {
                let mut state = self.state.lock();
                state.held_cancel_notifier = Some(tx.clone());
                state.events[hold_start_idx..].iter().any(
                    |e| matches!(e, MockEvent::CancelAll { ep_addr } if *ep_addr == target_ep_addr),
                )
            };
            self.release_held_cancel_all_except(target_ep_addr);
            if seen {
                break;
            }
            let _ = rx.next().await;
        }
        self.state.lock().held_cancel_notifier = None;
    }

    pub fn close_endpoint(&self, ep_addr: u8) -> bool {
        let ep = self.state.lock().endpoints.remove(&ep_addr);
        if let Some(ep) = ep {
            ep.close();
            true
        } else {
            false
        }
    }

    pub fn release_held_disable_endpoints(&self) {
        let mut state_lock = self.state.lock();
        state_lock.hold_disable_endpoint = false;
        state_lock.held_disable_notifier = None;
        let fail_status = state_lock.fail_disable_endpoint_status;
        let responders = std::mem::take(&mut state_lock.held_disable_responders);
        for (_, responder) in responders {
            if let Some(status) = fail_status {
                let _ = responder.send(Err(status.into_raw()));
            } else {
                let _ = responder.send(Ok(()));
            }
        }
    }

    pub async fn wait_for_held_disable_endpoint(&self, hold_start_idx: usize) {
        let (tx, mut rx) = mpsc::unbounded();
        let already_held = {
            let mut state = self.state.lock();
            state.held_disable_notifier = Some(tx);
            state.hold_disable_endpoint
                && state.events[hold_start_idx..]
                    .iter()
                    .any(|e| matches!(e, MockEvent::DisableEndpoint { .. }))
        };

        if !already_held {
            let _ = rx.next().await;
        }

        let mut state = self.state.lock();
        state.held_disable_notifier = None;
    }

    /// Waits until a `DisableEndpoint` responder is held *after* at least one `ConfigureEndpoint`
    /// event has occurred since `start_idx`, replying `Ok(())` to any earlier pre-configure reset
    /// `DisableEndpoint` calls while keeping `hold_disable_endpoint` enabled.
    pub async fn wait_for_held_disable_after_configure(&self, start_idx: usize) {
        let (tx, mut rx) = mpsc::unbounded();
        loop {
            let done = {
                let mut state = self.state.lock();
                state.held_disable_notifier = Some(tx.clone());
                let saw_configure = state.events[start_idx..]
                    .iter()
                    .any(|e| matches!(e, MockEvent::ConfigureEndpoint { .. }));
                if saw_configure && !state.held_disable_responders.is_empty() {
                    true
                } else if !saw_configure && !state.held_disable_responders.is_empty() {
                    let responders = std::mem::take(&mut state.held_disable_responders);
                    for (_, responder) in responders {
                        let _ = responder.send(Ok(()));
                    }
                    false
                } else {
                    false
                }
            };
            if done {
                break;
            }
            let _ = rx.next().await;
        }
        self.state.lock().held_disable_notifier = None;
    }
    pub async fn wait_for_endpoints_configured(&self, expected_endpoints: &[u8]) {
        loop {
            let rx = {
                let mut state = self.state.lock();
                if expected_endpoints
                    .iter()
                    .all(|addr| state.configured_endpoints.contains_key(addr))
                {
                    return;
                }
                let (tx, rx) = oneshot::channel();
                state.endpoints_configured_notifiers.push(tx);
                rx
            };
            let _ = rx.await;
        }
    }

    async fn wait_for_endpoint_queue_state(
        &self,
        ep_addr: u8,
        wait_desc: &str,
        ready: impl Fn(&MockEndpointState) -> bool,
    ) {
        let ep_state = {
            let state = self.state.lock();
            state
                .endpoints
                .get(&ep_addr)
                .unwrap_or_else(|| panic!("Endpoint 0x{:02x} not found", ep_addr))
                .state
                .clone()
        };
        loop {
            let rx = {
                let mut state = ep_state.lock();
                if ready(&state) {
                    return;
                }
                let (tx, rx) = oneshot::channel();
                state.queue_requests_notifiers.push(tx);
                rx
            };
            rx.await.unwrap_or_else(|_| {
                panic!("Endpoint 0x{:02x} channel closed while waiting for {}", ep_addr, wait_desc)
            });
        }
    }

    pub async fn wait_for_endpoint_queue_calls_above(&self, ep_addr: u8, prev_calls: usize) {
        self.wait_for_endpoint_queue_state(ep_addr, "QueueRequests", |state| {
            state.queue_requests_calls > prev_calls
        })
        .await;
    }

    pub async fn wait_for_endpoint_non_empty_queue(&self, ep_addr: u8) {
        self.wait_for_endpoint_queue_state(ep_addr, "queued request", |state| {
            !state.requests.is_empty()
        })
        .await;
    }

    async fn wait_for_endpoint_pool_divisor(&self, ep_addr: u8, divisor: usize, wait_desc: &str) {
        self.wait_for_endpoint_queue_state(ep_addr, wait_desc, |state| {
            !state.requests.is_empty()
                && (state.vmos.is_empty()
                    || state.requests.len() == (state.vmos.len() / divisor).max(1))
        })
        .await;
    }

    pub async fn wait_for_endpoint_full_queue(&self, ep_addr: u8) {
        self.wait_for_endpoint_pool_divisor(ep_addr, 1, "full endpoint request pool").await;
    }

    pub async fn wait_for_endpoint_half_queue(&self, ep_addr: u8) {
        self.wait_for_endpoint_pool_divisor(ep_addr, 2, "half endpoint request pool").await;
    }

    pub async fn wait_for_endpoint_min_queued_requests(&self, ep_addr: u8, min_requests: usize) {
        self.wait_for_endpoint_queue_state(ep_addr, "minimum queued requests", |state| {
            state.requests.len() >= min_requests
        })
        .await;
    }

    pub async fn wait_for_configure_attempt(&self) {
        let rx = {
            let mut state = self.state.lock();
            if state.events.iter().any(|e| matches!(e, MockEvent::Configure { .. })) {
                return;
            }
            let (tx, rx) = oneshot::channel();
            state.configure_attempt_notifiers.push(tx);
            rx
        };
        rx.await.expect("UsbFunction channel closed before Configure was attempted");
    }

    pub async fn wait_for_function_closed(&self) {
        let rx = {
            let mut state = self.state.lock();
            if state.function_channel_closed {
                return;
            }
            let (tx, rx) = oneshot::channel();
            state.function_closed_notifiers.push(tx);
            rx
        };
        let _ = rx.await;
    }
    pub async fn wait_for_interface(&self) -> fusb_function::UsbFunctionInterfaceProxy {
        let rx = {
            let mut state = self.state.lock();
            if let Some(proxy) = &state.interface_client {
                return proxy.clone();
            }
            let (tx, rx) = oneshot::channel();
            state.interface_ready_notifiers.push(tx);
            rx
        };
        rx.await.expect("UsbFunction channel closed before Configure provided UsbFunctionInterface")
    }

    pub fn start(&self, server_end: ServerEnd<fusb_function::UsbFunctionMarker>) {
        let state = self.state.clone();
        let mut stream = server_end.into_stream();
        let (close_tx, mut close_rx) = oneshot::channel::<oneshot::Sender<()>>();
        {
            let mut state_lock = state.lock();
            state_lock.close_function_txs.push(close_tx);
            state_lock.active_function_channels += 1;
            state_lock.function_channel_closed = false;
        }

        let _ = self.scope.spawn(async move {
            loop {
                let request = futures::select! {
                    req = stream.try_next().fuse() => req,
                    done_tx = close_rx => {
                        if let Ok(done_tx) = done_tx {
                            drop(stream);
                            let _ = done_tx.send(());
                            break;
                        }
                        continue;
                    }
                };
                let Ok(Some(request)) = request else {
                    break;
                };
                match request {
                    fusb_function::UsbFunctionRequest::AllocResources {
                        interface_count,
                        endpoints,
                        strings,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        let mut interface_nums = Vec::new();
                        for _ in 0..interface_count {
                            interface_nums.push(state_lock.next_interface_num);
                            state_lock.next_interface_num += 1;
                        }

                        let mut string_indices = Vec::new();
                        for _ in &strings {
                            string_indices.push(state_lock.next_string_index);
                            state_lock.next_string_index += 1;
                        }

                        let mut endpoint_addrs = Vec::new();
                        let mut endpoint_specs = Vec::new();
                        for ep_res in endpoints {
                            let dir = ep_res.direction;
                            let transfer_type = match ep_res.ep_info {
                                fusb_endpoint::EndpointInfo::Control(_) => {
                                    USB_ENDPOINT_XFER_CONTROL
                                }
                                fusb_endpoint::EndpointInfo::Isochronous(_) => {
                                    USB_ENDPOINT_XFER_ISOC
                                }
                                fusb_endpoint::EndpointInfo::Bulk(_) => USB_ENDPOINT_XFER_BULK,
                                fusb_endpoint::EndpointInfo::Interrupt(_) => USB_ENDPOINT_XFER_INT,
                                other => panic!(
                                    "Unsupported EndpointInfo variant in AllocResources: {:?}",
                                    other
                                ),
                            };
                            let max_packet_size = u16::try_from(ep_res.max_packet_size)
                                .unwrap_or_else(|_| {
                                    panic!(
                                        "AllocResources max_packet_size {} exceeds u16::MAX",
                                        ep_res.max_packet_size
                                    )
                                });
                            let addr = match dir {
                                fusb_descriptor::EndpointDirection::In => {
                                    let a = state_lock.next_in_ep_num | 0x80;
                                    state_lock.next_in_ep_num += 1;
                                    a
                                }
                                fusb_descriptor::EndpointDirection::Out => {
                                    let a = state_lock.next_out_ep_num;
                                    state_lock.next_out_ep_num += 1;
                                    a
                                }
                            };
                            endpoint_addrs.push(addr);
                            endpoint_specs.push(AllocatedEndpointSpec {
                                addr,
                                direction: dir,
                                transfer_type,
                                max_packet_size,
                            });
                            state_lock.allocated_endpoints.insert(addr);

                            if let Some(endpoint) = ep_res.endpoint {
                                let mut ep = MockEndpoint::new(addr, dir);
                                ep.start(endpoint, Some(state.clone()));
                                state_lock.endpoints.insert(addr, ep);
                            }
                        }

                        state_lock.events.push(MockEvent::AllocResources {
                            interface_nums: interface_nums.clone(),
                            endpoints: endpoint_addrs.clone(),
                            endpoint_specs,
                            string_indices: string_indices.clone(),
                            strings,
                        });
                        let _ =
                            responder.send(Ok((&interface_nums, &endpoint_addrs, &string_indices)));
                    }
                    fusb_function::UsbFunctionRequest::ConnectToEndpoint {
                        ep_addr,
                        ep,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if !state_lock.allocated_endpoints.contains(&ep_addr) {
                            let _ = responder.send(Err(Status::NOT_FOUND.into_raw()));
                        } else if state_lock.endpoints.contains_key(&ep_addr) {
                            let _ = responder.send(Err(Status::ALREADY_BOUND.into_raw()));
                        } else {
                            // Determine direction from address (MSB is IN)
                            let dir = if (ep_addr & 0x80) != 0 {
                                fusb_descriptor::EndpointDirection::In
                            } else {
                                fusb_descriptor::EndpointDirection::Out
                            };
                            let mut mock_ep = MockEndpoint::new(ep_addr, dir);
                            mock_ep.start(ep, Some(state.clone()));
                            state_lock.endpoints.insert(ep_addr, mock_ep);
                            let _ = responder.send(Ok(()));
                        }
                    }
                    fusb_function::UsbFunctionRequest::Configure {
                        configuration,
                        iface,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        state_lock.events.push(MockEvent::Configure { descriptors: configuration });
                        for tx in state_lock.configure_attempt_notifiers.drain(..) {
                            let _ = tx.send(());
                        }
                        if let Some(status) = state_lock.fail_configure_status {
                            drop(iface);
                            let _ = responder.send(Err(status.into_raw()));
                            continue;
                        }
                        let proxy = iface.into_proxy();
                        state_lock.interface_client = Some(proxy.clone());
                        for tx in state_lock.interface_ready_notifiers.drain(..) {
                            let _ = tx.send(proxy.clone());
                        }
                        let _ = responder.send(Ok(()));
                    }
                    fusb_function::UsbFunctionRequest::Deconfigure { responder } => {
                        let mut state_lock = state.lock();
                        state_lock.interface_client = None;
                        state_lock.configured_endpoints.clear();
                        for ep in state_lock.endpoints.values() {
                            ep.reset_stall();
                            ep.fail_all(Status::IO_NOT_PRESENT);
                        }
                        state_lock.events.push(MockEvent::Deconfigure);
                        let _ = responder.send(Ok(()));
                    }
                    fusb_function::UsbFunctionRequest::ConfigureEndpoint {
                        endpoint_address,
                        endpoint_configuration,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if let Err(status) = state_lock.check_configured_endpoint(endpoint_address)
                        {
                            let _ = responder.send(Err(status.into_raw()));
                            continue;
                        }
                        if let Some((nth, status)) = state_lock.fail_configure_endpoint_nth {
                            if nth <= 1 {
                                state_lock.fail_configure_endpoint_nth = None;
                                let _ = responder.send(Err(status.into_raw()));
                                continue;
                            } else {
                                state_lock.fail_configure_endpoint_nth = Some((nth - 1, status));
                            }
                        }
                        state_lock
                            .configured_endpoints
                            .insert(endpoint_address, endpoint_configuration);
                        if let Some(ep) = state_lock.endpoints.get(&endpoint_address) {
                            ep.clear_stall();
                        }
                        state_lock
                            .events
                            .push(MockEvent::ConfigureEndpoint { ep_addr: endpoint_address });
                        for tx in state_lock.endpoints_configured_notifiers.drain(..) {
                            let _ = tx.send(());
                        }
                        let _ = responder.send(Ok(()));
                    }
                    fusb_function::UsbFunctionRequest::DisableEndpoint {
                        endpoint_address,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if !state_lock.allocated_endpoints.contains(&endpoint_address) {
                            let _ = responder.send(Err(Status::NOT_FOUND.into_raw()));
                            continue;
                        }
                        state_lock.configured_endpoints.remove(&endpoint_address);
                        if let Some(ep) = state_lock.endpoints.get(&endpoint_address) {
                            ep.reset_stall();
                            if !state_lock.hold_cancel_all {
                                ep.fail_all(Status::IO_NOT_PRESENT);
                            }
                        }
                        state_lock
                            .events
                            .push(MockEvent::DisableEndpoint { ep_addr: endpoint_address });
                        if state_lock.hold_disable_endpoint {
                            if let Some(ref sender) = state_lock.held_disable_notifier {
                                let _ = sender.unbounded_send(endpoint_address);
                            }
                            state_lock.held_disable_responders.push((endpoint_address, responder));
                            continue;
                        }
                        if let Some(status) = state_lock.fail_disable_endpoint_status {
                            let _ = responder.send(Err(status.into_raw()));
                        } else {
                            let _ = responder.send(Ok(()));
                        }
                    }
                    fusb_function::UsbFunctionRequest::EndpointSetStall {
                        endpoint_address,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if let Err(status) = state_lock.check_configured_endpoint(endpoint_address)
                        {
                            let _ = responder.send(Err(status.into_raw()));
                            continue;
                        }
                        if let Some(ep) = state_lock.endpoints.get(&endpoint_address) {
                            ep.set_stall();
                        }
                        state_lock
                            .events
                            .push(MockEvent::EndpointSetStall { ep_addr: endpoint_address });
                        let _ = responder.send(Ok(()));
                    }
                    fusb_function::UsbFunctionRequest::EndpointClearStall {
                        endpoint_address,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if let Err(status) = state_lock.check_configured_endpoint(endpoint_address)
                        {
                            let _ = responder.send(Err(status.into_raw()));
                            continue;
                        }
                        if let Some(ep) = state_lock.endpoints.get(&endpoint_address) {
                            ep.clear_stall();
                        }
                        state_lock
                            .events
                            .push(MockEvent::EndpointClearStall { ep_addr: endpoint_address });
                        let _ = responder.send(Ok(()));
                    }
                    fusb_function::UsbFunctionRequest::DisconnectEndpoint {
                        endpoint_address,
                        responder,
                    } => {
                        let mut state_lock = state.lock();
                        if !state_lock.allocated_endpoints.contains(&endpoint_address) {
                            let _ = responder.send(Err(Status::NOT_FOUND.into_raw()));
                            continue;
                        }
                        if let Some(ep) = state_lock.endpoints.remove(&endpoint_address) {
                            ep.disconnect();
                        }
                        state_lock
                            .events
                            .push(MockEvent::DisconnectEndpoint { ep_addr: endpoint_address });
                        let _ = responder.send(Ok(()));
                    }
                }
            }
            let mut state_lock = state.lock();
            state_lock.active_function_channels =
                state_lock.active_function_channels.saturating_sub(1);
            if state_lock.active_function_channels == 0 {
                state_lock.interface_ready_notifiers.clear();
                state_lock.configure_attempt_notifiers.clear();
                state_lock.function_channel_closed = true;
                for tx in state_lock.function_closed_notifiers.drain(..) {
                    let _ = tx.send(());
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy;

    #[fuchsia::test]
    async fn register_vmos_validates_client_supplied_and_sized_entries() {
        let page_size = u64::from(zx::system_get_page_size());
        let mut ep = MockEndpoint::new(0x01, fusb_descriptor::EndpointDirection::Out);
        let (proxy, server_end) = create_proxy::<fusb_endpoint::EndpointMarker>();
        ep.start(server_end, None);

        let shared_vmo = zx::Vmo::create(page_size).expect("create shared_vmo");
        let orig_info = shared_vmo.info().expect("shared_vmo info");
        let orig_koid = shared_vmo.koid().expect("shared_vmo koid");
        let pattern = [0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE];
        shared_vmo.write(&pattern, 0).expect("write shared_vmo");

        let dup_valid = shared_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup_valid");
        let dup_duplicate_id = zx::Vmo::create(page_size).expect("create dup_duplicate_id");
        let dup_both = shared_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup_both");

        let resizable_vmo =
            zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, page_size).expect("resizable");
        let pager = zx::Pager::create(zx::PagerOptions::empty()).expect("pager");
        let pager_port = zx::Port::create();
        let pager_vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &pager_port, 0, page_size)
            .expect("pager_vmo");
        let discardable_vmo = zx::Vmo::create_with_opts(
            zx::VmoOptions::from_bits_retain(zx::sys::ZX_VMO_DISCARDABLE),
            page_size,
        )
        .expect("discardable");
        let uncached_vmo = zx::Vmo::create(page_size).expect("uncached");
        uncached_vmo.set_cache_policy(zx::CachePolicy::UnCached).expect("set uncached");
        let zero_vmo = zx::Vmo::create(0).expect("zero_vmo");
        let unbounded_vmo =
            zx::Vmo::create_with_opts(zx::VmoOptions::UNBOUNDED, 0).expect("unbounded");

        let no_dup_vmo = shared_vmo
            .duplicate_handle(orig_info.handle_rights - zx::Rights::DUPLICATE)
            .expect("no_dup");
        let no_map_vmo =
            shared_vmo.duplicate_handle(orig_info.handle_rights - zx::Rights::MAP).expect("no_map");
        let no_read_vmo = shared_vmo
            .duplicate_handle(orig_info.handle_rights - zx::Rights::READ)
            .expect("no_read");
        let no_write_vmo = shared_vmo
            .duplicate_handle(orig_info.handle_rights - zx::Rights::WRITE)
            .expect("no_write");

        let exact_max_vmo = zx::Vmo::create(MAX_REGISTERED_VMO_SIZE).expect("create exact_max_vmo");
        let exact_max_koid = exact_max_vmo.koid().expect("exact_max_koid");
        let over_max_vmo =
            zx::Vmo::create(MAX_REGISTERED_VMO_SIZE + page_size).expect("create over_max_vmo");

        let vmo_infos = vec![
            // Valid client-supplied VMO (`size` omitted).
            fusb_endpoint::VmoInfo { id: Some(42), vmo: Some(dup_valid), ..Default::default() },
            // Invalid: missing `id`.
            fusb_endpoint::VmoInfo { size: Some(page_size), ..Default::default() },
            // Invalid: duplicate `id` must be rejected without overwriting ID 42.
            fusb_endpoint::VmoInfo {
                id: Some(42),
                vmo: Some(dup_duplicate_id),
                ..Default::default()
            },
            // Invalid: `size == 0`.
            fusb_endpoint::VmoInfo { id: Some(43), size: Some(0), ..Default::default() },
            // Invalid: both `size` and `vmo` provided.
            fusb_endpoint::VmoInfo {
                id: Some(44),
                size: Some(page_size),
                vmo: Some(dup_both),
                ..Default::default()
            },
            // Invalid: neither `size` nor `vmo` provided.
            fusb_endpoint::VmoInfo { id: Some(45), ..Default::default() },
            // Invalid: disallowed backing flags & cache policy.
            fusb_endpoint::VmoInfo { id: Some(46), vmo: Some(resizable_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(47), vmo: Some(pager_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo {
                id: Some(48),
                vmo: Some(discardable_vmo),
                ..Default::default()
            },
            fusb_endpoint::VmoInfo { id: Some(49), vmo: Some(uncached_vmo), ..Default::default() },
            // Invalid: 0-byte and oversized client VMOs.
            fusb_endpoint::VmoInfo { id: Some(50), vmo: Some(zero_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(51), vmo: Some(unbounded_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(52), vmo: Some(over_max_vmo), ..Default::default() },
            // Invalid: oversized `size` (4 MiB + 1 and u64::MAX).
            fusb_endpoint::VmoInfo {
                id: Some(53),
                size: Some(MAX_REGISTERED_VMO_SIZE + 1),
                ..Default::default()
            },
            fusb_endpoint::VmoInfo { id: Some(54), size: Some(u64::MAX), ..Default::default() },
            // Invalid: missing required handle rights.
            fusb_endpoint::VmoInfo { id: Some(55), vmo: Some(no_dup_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(56), vmo: Some(no_map_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(57), vmo: Some(no_read_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo { id: Some(58), vmo: Some(no_write_vmo), ..Default::default() },
            // Valid boundary: exact 4 MiB client VMO and server-allocated `size`.
            fusb_endpoint::VmoInfo { id: Some(59), vmo: Some(exact_max_vmo), ..Default::default() },
            fusb_endpoint::VmoInfo {
                id: Some(60),
                size: Some(MAX_REGISTERED_VMO_SIZE),
                ..Default::default()
            },
        ];

        let returned = proxy.register_vmos(vmo_infos).await.expect("register_vmos FIDL");
        assert_eq!(returned.len(), 3);

        assert_eq!(returned[0].id, Some(42));
        let ret_vmo = returned[0].vmo.as_ref().expect("returned vmo 42");
        assert_eq!(ret_vmo.koid().expect("ret_vmo koid"), orig_koid);

        assert_eq!(returned[1].id, Some(59));
        let ret_max_vmo = returned[1].vmo.as_ref().expect("returned vmo 59");
        assert_eq!(ret_max_vmo.koid().expect("ret_max_vmo koid"), exact_max_koid);

        assert_eq!(returned[2].id, Some(60));
        let ret_alloc_max = returned[2].vmo.as_ref().expect("returned vmo 60");
        assert_eq!(ret_alloc_max.get_size().expect("ret_alloc_max size"), MAX_REGISTERED_VMO_SIZE);

        // Verify stored state reflects only the 3 valid entries, ID 42 was not overwritten by the
        // duplicate-ID entry, and subsequent writes to `shared_vmo` are visible in the mock.
        let updated = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        shared_vmo.write(&updated, 0).expect("write updated");
        {
            let state = ep.state.lock();
            assert_eq!(state.vmos.len(), 3);
            assert_eq!(state.vmo_sizes.get(&42), Some(&page_size));
            assert_eq!(state.vmo_sizes.get(&59), Some(&MAX_REGISTERED_VMO_SIZE));
            assert_eq!(state.vmo_sizes.get(&60), Some(&MAX_REGISTERED_VMO_SIZE));
            let stored_42 = state.vmos.get(&42).expect("stored vmo 42");
            assert_eq!(stored_42.koid().expect("stored 42 koid"), orig_koid);
            let mut buf = [0u8; 6];
            stored_42.read(&mut buf, 0).expect("read stored 42");
            assert_eq!(buf, updated);
        }

        // Duplicate ID in a subsequent RegisterVmos call is also rejected.
        let dup_later = shared_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup_later");
        let second = proxy
            .register_vmos(vec![fusb_endpoint::VmoInfo {
                id: Some(42),
                vmo: Some(dup_later),
                ..Default::default()
            }])
            .await
            .expect("second register_vmos");
        assert!(second.is_empty());
    }

    #[fuchsia::test]
    async fn alloc_resources_tracks_deferred_endpoints_and_rejects_unallocated() {
        let mock = MockUsbFunction::new();
        let (proxy, server_end) = create_proxy::<fusb_function::UsbFunctionMarker>();
        mock.start(server_end);

        let unallocated_ep = 0x85;
        let (_client, unallocated_server) = create_proxy::<fusb_endpoint::EndpointMarker>();
        assert_eq!(
            proxy
                .connect_to_endpoint(unallocated_ep, unallocated_server)
                .await
                .expect("connect unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            proxy.disconnect_endpoint(unallocated_ep).await.expect("disconnect unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );

        let (_ifaces, ep_addrs, _strings) = proxy
            .alloc_resources(
                1,
                vec![fusb_function::EndpointResource {
                    direction: fusb_descriptor::EndpointDirection::In,
                    endpoint: None,
                    ep_info: fusb_endpoint::EndpointInfo::Bulk(fusb_endpoint::BulkEndpointInfo {
                        ..Default::default()
                    }),
                    max_packet_size: 512,
                }],
                &[],
            )
            .await
            .expect("alloc_resources FIDL")
            .expect("alloc_resources ok");
        assert_eq!(ep_addrs.len(), 1);
        let ep_addr = ep_addrs[0];

        // Disconnecting an allocated but unbound endpoint is idempotent.
        proxy
            .disconnect_endpoint(ep_addr)
            .await
            .expect("disconnect unbound FIDL")
            .expect("disconnect unbound ok");

        // Binding a deferred endpoint succeeds, and a duplicate bind returns ALREADY_BOUND.
        let (_ep_client1, ep_server1) = create_proxy::<fusb_endpoint::EndpointMarker>();
        proxy
            .connect_to_endpoint(ep_addr, ep_server1)
            .await
            .expect("connect1 FIDL")
            .expect("connect1 ok");
        let (_ep_client2, ep_server2) = create_proxy::<fusb_endpoint::EndpointMarker>();
        assert_eq!(
            proxy.connect_to_endpoint(ep_addr, ep_server2).await.expect("connect2 FIDL"),
            Err(Status::ALREADY_BOUND.into_raw())
        );

        // Disconnecting unbinds the channel and allows rebinding.
        proxy
            .disconnect_endpoint(ep_addr)
            .await
            .expect("disconnect bound FIDL")
            .expect("disconnect bound ok");
        let (_ep_client3, ep_server3) = create_proxy::<fusb_endpoint::EndpointMarker>();
        proxy
            .connect_to_endpoint(ep_addr, ep_server3)
            .await
            .expect("connect3 FIDL")
            .expect("connect3 ok");
    }

    #[fuchsia::test]
    async fn test_mock_stall_holds_pre_halt_and_aborts_on_clear_stall() {
        const BULK_MAX_PACKET_SIZE: u16 = 512;

        let mock = MockUsbFunction::new();
        let (proxy, server_end) = create_proxy::<fusb_function::UsbFunctionMarker>();
        mock.start(server_end);

        let (ep_proxy, ep_server) = create_proxy::<fusb_endpoint::EndpointMarker>();
        let (_intfs, ep_addrs, _strs) = proxy
            .alloc_resources(
                1,
                vec![fusb_function::EndpointResource {
                    direction: fusb_descriptor::EndpointDirection::Out,
                    endpoint: Some(ep_server),
                    ep_info: fusb_endpoint::EndpointInfo::Bulk(fusb_endpoint::BulkEndpointInfo {
                        ..Default::default()
                    }),
                    max_packet_size: u32::from(BULK_MAX_PACKET_SIZE),
                }],
                &[],
            )
            .await
            .expect("alloc_resources FIDL")
            .expect("alloc_resources ok");
        let ep_addr = ep_addrs[0];

        let (iface_client, _iface_server) =
            fidl::endpoints::create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
        proxy
            .configure(&[9, 4, 2, 0, 0, 0xff, 0, 0, 0], iface_client)
            .await
            .expect("configure FIDL")
            .expect("configure ok");

        let ep_config = fusb_function::EndpointConfiguration {
            descriptor: Some(fusb_function::EndpointDescriptor {
                bm_attributes: USB_ENDPOINT_XFER_BULK,
                w_max_packet_size: BULK_MAX_PACKET_SIZE,
                b_interval: 0,
            }),
            ..Default::default()
        };
        proxy
            .configure_endpoint(ep_addr, &ep_config)
            .await
            .expect("configure_endpoint FIDL")
            .expect("configure_endpoint ok");

        let mut events = ep_proxy.take_event_stream();
        let make_req = |vmo_id: u64| fusb_request::Request {
            information: Some(fusb_request::RequestInfo::Bulk(
                fusb_request::BulkRequestInfo::default(),
            )),
            data: Some(vec![fusb_request::BufferRegion {
                vmo_id: Some(vmo_id),
                offset: Some(0),
                size: Some(u64::from(BULK_MAX_PACKET_SIZE)),
                ..Default::default()
            }]),
            ..Default::default()
        };
        fn completion_vmo_id(c: &fusb_endpoint::Completion) -> Option<u64> {
            c.request.as_ref().expect("completion request").data.as_ref().expect("completion data")
                [0]
            .vmo_id
        }

        // Queue pre-halt request 1 and fence until it lands in MockEndpoint.
        ep_proxy.queue_requests(&[make_req(1)]).expect("queue pre-halt");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        let ep_state =
            mock.state.lock().endpoints.get(&ep_addr).expect("allocated endpoint").state.clone();

        // EndpointClearStall when not stalled is a no-op and preserves queued request 1.
        proxy.endpoint_clear_stall(ep_addr).await.expect("clear1 FIDL").expect("clear1 ok");
        assert_eq!(ep_state.lock().requests.len(), 1);

        // EndpointSetStall holds pre-halt request 1 without sending completion.
        proxy.endpoint_set_stall(ep_addr).await.expect("stall1 FIDL").expect("stall1 ok");
        assert!(ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 1);
        assert_eq!(ep_state.lock().requests.len(), 0);

        // Queue request 2 while stalled (parked); verify complete_next/complete_batch refuse to
        // complete parked requests while stalled, and duplicate EndpointSetStall preserves them.
        ep_proxy.queue_requests(&[make_req(2)]).expect("queue parked");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&ep_addr).expect("allocated endpoint");
            assert_eq!(ep.complete_next(Ok(()), 0), None);
            assert!(ep.complete_batch(&[(Ok(()), 0)]).is_empty());
        }
        proxy.endpoint_set_stall(ep_addr).await.expect("stall2 FIDL").expect("stall2 ok");
        assert_eq!(ep_state.lock().halted_requests.len(), 1);
        assert_eq!(ep_state.lock().requests.len(), 1);

        // EndpointClearStall aborts ONLY pre-halt request 1 with IO_REFUSED, preserving request 2.
        proxy.endpoint_clear_stall(ep_addr).await.expect("clear2 FIDL").expect("clear2 ok");
        assert!(!ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 0);
        assert_eq!(ep_state.lock().requests.len(), 1);
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("event").expect("event ok");
        assert_eq!(completion.len(), 1);
        assert_eq!(completion[0].status, Some(Status::IO_REFUSED.into_raw()));
        assert_eq!(completion_vmo_id(&completion[0]), Some(1));

        // Re-stall with request 2 held, queue parked request 3, and verify Endpoint.CancelAll
        // drains both in FIFO order with CANCELED.
        proxy.endpoint_set_stall(ep_addr).await.expect("stall3 FIDL").expect("stall3 ok");
        ep_proxy.queue_requests(&[make_req(3)]).expect("queue parked 3");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        ep_proxy.cancel_all().await.expect("cancel_all FIDL").expect("cancel_all ok");
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("cancel event").expect("cancel event ok");
        assert_eq!(completion.len(), 2);
        assert_eq!(completion[0].status, Some(Status::CANCELED.into_raw()));
        assert_eq!(completion_vmo_id(&completion[0]), Some(2));
        assert_eq!(completion[1].status, Some(Status::CANCELED.into_raw()));
        assert_eq!(completion_vmo_id(&completion[1]), Some(3));

        // Endpoint.CancelAll leaves the endpoint stalled with no held requests; clear the stall
        // before queueing request 4 as a pre-halt request.
        proxy.endpoint_clear_stall(ep_addr).await.expect("clear3 FIDL").expect("clear3 ok");
        assert!(!ep_state.lock().stalled);

        // Reconfiguring a stalled endpoint clears stall, aborts pre-halt request 4 with
        // IO_REFUSED, and preserves parked request 5 so it can complete normally afterward.
        ep_proxy.queue_requests(&[make_req(4)]).expect("queue pre-reconfig");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.endpoint_set_stall(ep_addr).await.expect("stall4 FIDL").expect("stall4 ok");
        ep_proxy.queue_requests(&[make_req(5)]).expect("queue parked across reconfig");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy
            .configure_endpoint(ep_addr, &ep_config)
            .await
            .expect("reconfigure_endpoint FIDL")
            .expect("reconfigure_endpoint ok");
        assert!(!ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 0);
        assert_eq!(ep_state.lock().requests.len(), 1);
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("reconfig event").expect("reconfig event ok");
        assert_eq!(completion.len(), 1);
        assert_eq!(completion[0].status, Some(Status::IO_REFUSED.into_raw()));
        assert_eq!(completion_vmo_id(&completion[0]), Some(4));
        {
            let state = mock.state.lock();
            let ep = state.endpoints.get(&ep_addr).expect("allocated endpoint");
            assert_eq!(ep.complete_next(Ok(()), 64), Some(u64::from(BULK_MAX_PACKET_SIZE)));
        }
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("post-reconfig ok event").expect("post-reconfig ok");
        assert_eq!(completion.len(), 1);
        assert_eq!(completion[0].status, Some(zx::sys::ZX_OK));
        assert_eq!(completion_vmo_id(&completion[0]), Some(5));

        // DisableEndpoint while stalled drains both pre-halt and parked requests in FIFO order
        // with IO_NOT_PRESENT and clears stalled.
        ep_proxy.queue_requests(&[make_req(6)]).expect("queue pre-disable");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.endpoint_set_stall(ep_addr).await.expect("stall5 FIDL").expect("stall5 ok");
        ep_proxy.queue_requests(&[make_req(7)]).expect("queue parked pre-disable");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.disable_endpoint(ep_addr).await.expect("disable FIDL").expect("disable ok");
        assert!(!ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 0);
        assert_eq!(ep_state.lock().requests.len(), 0);
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("disable event").expect("disable event ok");
        assert_eq!(completion.len(), 2);
        assert_eq!(completion[0].status, Some(Status::IO_NOT_PRESENT.into_raw()));
        assert_eq!(completion_vmo_id(&completion[0]), Some(6));
        assert_eq!(completion[1].status, Some(Status::IO_NOT_PRESENT.into_raw()));
        assert_eq!(completion_vmo_id(&completion[1]), Some(7));

        // Deconfigure while stalled drains both pre-halt and parked requests in FIFO order with
        // IO_NOT_PRESENT and clears stalled.
        proxy
            .configure_endpoint(ep_addr, &ep_config)
            .await
            .expect("re-enable for deconfigure FIDL")
            .expect("re-enable for deconfigure ok");
        ep_proxy.queue_requests(&[make_req(8)]).expect("queue pre-deconfigure");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.endpoint_set_stall(ep_addr).await.expect("stall6 FIDL").expect("stall6 ok");
        ep_proxy.queue_requests(&[make_req(9)]).expect("queue parked pre-deconfigure");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.deconfigure().await.expect("deconfigure FIDL").expect("deconfigure ok");
        assert!(!ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 0);
        assert_eq!(ep_state.lock().requests.len(), 0);
        let fusb_endpoint::EndpointEvent::OnCompletion { completion } =
            events.next().await.expect("deconfigure event").expect("deconfigure event ok");
        assert_eq!(completion.len(), 2);
        assert_eq!(completion[0].status, Some(Status::IO_NOT_PRESENT.into_raw()));
        assert_eq!(completion_vmo_id(&completion[0]), Some(8));
        assert_eq!(completion[1].status, Some(Status::IO_NOT_PRESENT.into_raw()));
        assert_eq!(completion_vmo_id(&completion[1]), Some(9));

        // DisconnectEndpoint while stalled clears held/parked queues and stalled state and closes
        // the endpoint channel with ZX_ERR_CANCELED.
        let (iface_client2, _iface_server2) =
            fidl::endpoints::create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
        proxy
            .configure(&[9, 4, 2, 0, 0, 0xff, 0, 0, 0], iface_client2)
            .await
            .expect("reconfigure for disconnect FIDL")
            .expect("reconfigure for disconnect ok");
        proxy
            .configure_endpoint(ep_addr, &ep_config)
            .await
            .expect("re-enable for disconnect FIDL")
            .expect("re-enable for disconnect ok");
        ep_proxy.queue_requests(&[make_req(10)]).expect("queue pre-disconnect");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy.endpoint_set_stall(ep_addr).await.expect("stall7 FIDL").expect("stall7 ok");
        ep_proxy.queue_requests(&[make_req(11)]).expect("queue parked pre-disconnect");
        mock.wait_for_endpoint_non_empty_queue(ep_addr).await;
        proxy
            .disconnect_endpoint(ep_addr)
            .await
            .expect("disconnect_endpoint FIDL")
            .expect("disconnect_endpoint ok");
        assert!(!ep_state.lock().stalled);
        assert_eq!(ep_state.lock().halted_requests.len(), 0);
        assert_eq!(ep_state.lock().requests.len(), 0);
        match events.next().await {
            Some(Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(Status::CANCELED)),
                ..
            })) => {}
            other => panic!("expected ClientChannelClosed(CANCELED), got {:?}", other),
        }
    }

    #[fuchsia::test]
    async fn non_zero_alloc_offsets_and_endpoint_ownership_guards() {
        let mock = MockUsbFunction::new();
        let (proxy, server_end) = create_proxy::<fusb_function::UsbFunctionMarker>();
        mock.start(server_end);

        let (ifaces, ep_addrs, string_indices) = proxy
            .alloc_resources(
                2,
                vec![
                    fusb_function::EndpointResource {
                        direction: fusb_descriptor::EndpointDirection::In,
                        endpoint: None,
                        ep_info: fusb_endpoint::EndpointInfo::Interrupt(
                            fusb_endpoint::InterruptEndpointInfo::default(),
                        ),
                        max_packet_size: 16,
                    },
                    fusb_function::EndpointResource {
                        direction: fusb_descriptor::EndpointDirection::Out,
                        endpoint: None,
                        ep_info: fusb_endpoint::EndpointInfo::Bulk(
                            fusb_endpoint::BulkEndpointInfo::default(),
                        ),
                        max_packet_size: 512,
                    },
                    fusb_function::EndpointResource {
                        direction: fusb_descriptor::EndpointDirection::In,
                        endpoint: None,
                        ep_info: fusb_endpoint::EndpointInfo::Isochronous(
                            fusb_endpoint::IsochronousEndpointInfo::default(),
                        ),
                        max_packet_size: 1024,
                    },
                    fusb_function::EndpointResource {
                        direction: fusb_descriptor::EndpointDirection::Out,
                        endpoint: None,
                        ep_info: fusb_endpoint::EndpointInfo::Control(
                            fusb_endpoint::ControlEndpointInfo::default(),
                        ),
                        max_packet_size: 64,
                    },
                ],
                &["First".to_string(), "Second".to_string()],
            )
            .await
            .expect("alloc_resources FIDL")
            .expect("alloc_resources ok");

        assert_eq!(ifaces, vec![2, 3]);
        assert_eq!(ep_addrs, vec![0x83, 0x02, 0x84, 0x03]);
        assert_eq!(string_indices, vec![4, 5]);

        {
            let state = mock.state.lock();
            assert_eq!(
                state.events.last(),
                Some(&MockEvent::AllocResources {
                    interface_nums: vec![2, 3],
                    endpoints: vec![0x83, 0x02, 0x84, 0x03],
                    endpoint_specs: vec![
                        AllocatedEndpointSpec {
                            addr: 0x83,
                            direction: fusb_descriptor::EndpointDirection::In,
                            transfer_type: USB_ENDPOINT_XFER_INT,
                            max_packet_size: 16,
                        },
                        AllocatedEndpointSpec {
                            addr: 0x02,
                            direction: fusb_descriptor::EndpointDirection::Out,
                            transfer_type: USB_ENDPOINT_XFER_BULK,
                            max_packet_size: 512,
                        },
                        AllocatedEndpointSpec {
                            addr: 0x84,
                            direction: fusb_descriptor::EndpointDirection::In,
                            transfer_type: USB_ENDPOINT_XFER_ISOC,
                            max_packet_size: 1024,
                        },
                        AllocatedEndpointSpec {
                            addr: 0x03,
                            direction: fusb_descriptor::EndpointDirection::Out,
                            transfer_type: USB_ENDPOINT_XFER_CONTROL,
                            max_packet_size: 64,
                        },
                    ],
                    string_indices: vec![4, 5],
                    strings: vec!["First".to_string(), "Second".to_string()],
                })
            );
        }

        let allocated_ep = ep_addrs[1];
        let unallocated_ep = 0x8f;
        let ep_cfg = fusb_function::EndpointConfiguration {
            descriptor: Some(fusb_function::EndpointDescriptor {
                bm_attributes: USB_ENDPOINT_XFER_BULK,
                w_max_packet_size: 512,
                b_interval: 0,
            }),
            ..Default::default()
        };

        // Pre-Configure guards: ConfigureEndpoint, EndpointSetStall, EndpointClearStall must
        // return BAD_STATE; DisableEndpoint succeeds for allocated endpoints and returns NOT_FOUND
        // for unallocated endpoints.
        assert_eq!(
            proxy
                .configure_endpoint(allocated_ep, &ep_cfg)
                .await
                .expect("pre-config configure_endpoint FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            proxy
                .endpoint_set_stall(allocated_ep)
                .await
                .expect("pre-config endpoint_set_stall FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            proxy
                .endpoint_clear_stall(allocated_ep)
                .await
                .expect("pre-config endpoint_clear_stall FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            proxy
                .disable_endpoint(unallocated_ep)
                .await
                .expect("pre-config disable unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );
        proxy
            .disable_endpoint(allocated_ep)
            .await
            .expect("pre-config disable allocated FIDL")
            .expect("pre-config disable allocated ok");

        // Configure the function so ownership guards on allocated vs. unallocated endpoints run.
        let (iface_client, _iface_server) =
            fidl::endpoints::create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
        proxy
            .configure(&[9, 4, 2, 0, 0, 0xff, 0, 0, 0], iface_client)
            .await
            .expect("configure FIDL")
            .expect("configure ok");

        assert_eq!(
            proxy
                .configure_endpoint(unallocated_ep, &ep_cfg)
                .await
                .expect("configure unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            proxy.disable_endpoint(unallocated_ep).await.expect("disable unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            proxy.endpoint_set_stall(unallocated_ep).await.expect("set_stall unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            proxy.endpoint_clear_stall(unallocated_ep).await.expect("clear_stall unallocated FIDL"),
            Err(Status::NOT_FOUND.into_raw())
        );

        proxy
            .configure_endpoint(allocated_ep, &ep_cfg)
            .await
            .expect("configure allocated FIDL")
            .expect("configure allocated ok");
        proxy
            .endpoint_set_stall(allocated_ep)
            .await
            .expect("set_stall allocated FIDL")
            .expect("set_stall allocated ok");
        proxy
            .endpoint_clear_stall(allocated_ep)
            .await
            .expect("clear_stall allocated FIDL")
            .expect("clear_stall allocated ok");
        proxy
            .disable_endpoint(allocated_ep)
            .await
            .expect("disable allocated FIDL")
            .expect("disable allocated ok");

        {
            let state = mock.state.lock();
            assert!(
                state.events.contains(&MockEvent::EndpointSetStall { ep_addr: allocated_ep }),
                "Expected EndpointSetStall event for allocated endpoint"
            );
            assert!(
                state.events.contains(&MockEvent::EndpointClearStall { ep_addr: allocated_ep }),
                "Expected EndpointClearStall event for allocated endpoint"
            );
        }

        // After Deconfigure, ConfigureEndpoint/SetStall/ClearStall return BAD_STATE again, while
        // DisableEndpoint still succeeds for allocated endpoints during teardown.
        proxy.deconfigure().await.expect("deconfigure FIDL").expect("deconfigure ok");
        assert_eq!(
            proxy
                .configure_endpoint(allocated_ep, &ep_cfg)
                .await
                .expect("post-deconfig configure FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            proxy.endpoint_set_stall(allocated_ep).await.expect("post-deconfig set_stall FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            proxy.endpoint_clear_stall(allocated_ep).await.expect("post-deconfig clear_stall FIDL"),
            Err(Status::BAD_STATE.into_raw())
        );
        proxy
            .disable_endpoint(allocated_ep)
            .await
            .expect("post-deconfig disable allocated FIDL")
            .expect("post-deconfig disable allocated ok");
    }
}
