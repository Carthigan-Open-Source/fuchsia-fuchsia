// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::HashMap;
use std::num::{NonZeroU16, NonZeroU32};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

use fdf_component::ServiceOffer;
use fdf_component::testing::harness::TestHarness;
use fidl::endpoints::{Proxy as _, RequestStream, create_proxy_and_stream};
use fidl_fuchsia_boot_metadata as fboot_metadata;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fidl_fuchsia_net as fnet;
use fidl_next::{Responder, ServerEnd};
use fidl_next_fuchsia_driver_metadata as fdf_metadata;
use fuchsia_async::{CancelableJoinHandle, JoinHandle, MonotonicInstant, Scope, TestExecutor};
use fuchsia_component::server::ServiceFs;
use fuchsia_sync::Mutex;
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::{StreamExt as _, TryStreamExt as _};
use test_case::test_case;
use usb::{AlternateSetting, EndpointNumber, VmoId};
use zerocopy::{FromBytes, IntoBytes};

use super::*;
use crate::cdc::{
    CdcRequest, DEFAULT_NTB_MAX_SIZE, MIN_NTB_INPUT_SIZE, NCM_SPEED, NTB_FORMAT_16,
    NcmNtbInputSize, NcmParameters, NetworkConnectionState, USB_TYPE_CLASS_INTERFACE_IN,
    USB_TYPE_CLASS_INTERFACE_OUT, UsbCdcNotification, UsbCdcSpeedChangeNotification,
};
use crate::endpoint::CANCEL_IDLE_WAIT_TIMEOUT;

const TEST_MAC: Mac = net_declare::net_mac!("02:1a:11:22:33:44");
const DEFAULT_COMM_INTF: InterfaceNumber = InterfaceNumber::new(0);
const DEFAULT_DATA_INTF: InterfaceNumber = InterfaceNumber::new(1);
const UNKNOWN_INTF: InterfaceNumber = InterfaceNumber::new(9);

const DATA_ALT_OFFLINE: AlternateSetting = AlternateSetting::DEFAULT;
const DATA_ALT_ONLINE: AlternateSetting = AlternateSetting::new(1);
const UNSUPPORTED_COMM_ALT: AlternateSetting = AlternateSetting::new(1);

const MOCK_INT_IN_EP: EndpointAddress = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());
const MOCK_BULK_OUT_EP: EndpointAddress = EndpointAddress::new_out(EndpointNumber::new(2).unwrap());
const MOCK_BULK_IN_EP: EndpointAddress = EndpointAddress::new_in(EndpointNumber::new(3).unwrap());
const MOCK_MAC_STR_IDX: StringDescriptorIndex = StringDescriptorIndex::new(4);

const NCM_PARAMS_LEN: u16 = size_of::<NcmParameters>() as u16;
const NTB_FORMAT_LEN: u16 = size_of::<u16>() as u16;
const NTB_INPUT_SIZE_4_LEN: u16 = size_of::<u32>() as u16;
const NTB_INPUT_SIZE_8_LEN: u16 = size_of::<NcmNtbInputSize>() as u16;

/// CDC NCM 1.0 §6.2.4 format selector for 32-bit NTBs (unadvertised by this driver).
const NTB_FORMAT_32: u16 = 0x0001;
/// CDC NCM 1.0 Table 6-2 `SET_CRC_MODE` opcode (representative unadvertised optional request).
const CDC_REQ_SET_CRC_MODE: u8 = 0x8A;
/// CDC ECM 1.2 Table 8 Ethernet packet filter bitmask (promiscuous | all-multicast | directed |
/// broadcast).
const PACKET_FILTER_ALL: u16 = 0x000F;

#[derive(Debug, PartialEq, Eq)]
struct QueuedTransfer {
    vmo_id: VmoId,
    data: Vec<u8>,
}

struct MockEndpointState {
    vmos: HashMap<VmoId, zx::Vmo>,
    in_flight: Vec<VmoId>,
    supports_scatter_gather: bool,
    suppress_cancel_completions: bool,
    fail_cancel_all: Option<zx::Status>,
    pause_cancel_all: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    queued_tx: UnboundedSender<QueuedTransfer>,
    queued_rx_ids: UnboundedSender<VmoId>,
    control_handle: Option<fusb_endpoint::EndpointControlHandle>,
    close_tx: Option<oneshot::Sender<oneshot::Sender<()>>>,
}

#[derive(Default)]
struct MockFunctionFaults {
    fail_configure_endpoint: Option<(EndpointAddress, zx::Status)>,
    fail_disable_endpoint: Option<(EndpointAddress, zx::Status)>,
    pause_configure_endpoint: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    pause_disable_endpoint: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    configured_endpoints: Vec<EndpointAddress>,
    disabled_endpoints: Vec<EndpointAddress>,
    deconfigure_count: usize,
    deconfigure_entered: Option<oneshot::Sender<()>>,
    deconfigure_gate: Option<oneshot::Receiver<()>>,
}

struct MockUsbOptions {
    base_mac: Mac,
    comm_intf: InterfaceNumber,
    data_intf: InterfaceNumber,
    supports_scatter_gather: bool,
}

impl Default for MockUsbOptions {
    fn default() -> Self {
        Self {
            base_mac: TEST_MAC,
            comm_intf: DEFAULT_COMM_INTF,
            data_intf: DEFAULT_DATA_INTF,
            supports_scatter_gather: true,
        }
    }
}

struct MockUsbHarness {
    _mock_scope: Scope,
    driver_scope: Scope,
    iface_proxy: fusb_function::UsbFunctionInterfaceProxy,
    int_rx: UnboundedReceiver<QueuedTransfer>,
    int_ep_state: Arc<Mutex<MockEndpointState>>,
    faults: Arc<Mutex<MockFunctionFaults>>,
    allocated_mac_str: String,
}

async fn set_configured(iface_proxy: &fusb_function::UsbFunctionInterfaceProxy, configured: bool) {
    assert_eq!(
        iface_proxy
            .set_configured(configured, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
}

async fn set_data_alt(
    iface_proxy: &fusb_function::UsbFunctionInterfaceProxy,
    alt: AlternateSetting,
) {
    assert_eq!(
        iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), alt.get()).await.expect("set_interface"),
        Ok(())
    );
}

async fn configure_and_bring_online(iface_proxy: &fusb_function::UsbFunctionInterfaceProxy) {
    set_configured(iface_proxy, true).await;
    set_data_alt(iface_proxy, DATA_ALT_ONLINE).await;
}

async fn close_endpoint(ep_state: &Arc<Mutex<MockEndpointState>>) {
    let close_tx = ep_state.lock().close_tx.take().expect("close_tx");
    let (ack_tx, ack_rx) = oneshot::channel();
    close_tx.send(ack_tx).expect("close endpoint stream");
    ack_rx.await.expect("endpoint stream closed");
}

fn make_mock_ep_state(
    supports_scatter_gather: bool,
) -> (Arc<Mutex<MockEndpointState>>, UnboundedReceiver<QueuedTransfer>, UnboundedReceiver<VmoId>) {
    let (queued_tx, tx_rx) = mpsc::unbounded();
    let (queued_rx_ids, rx_ids_rx) = mpsc::unbounded();
    let state = Arc::new(Mutex::new(MockEndpointState {
        vmos: HashMap::new(),
        in_flight: Vec::new(),
        supports_scatter_gather,
        suppress_cancel_completions: false,
        fail_cancel_all: None,
        pause_cancel_all: None,
        queued_tx,
        queued_rx_ids,
        control_handle: None,
        close_tx: None,
    }));
    (state, tx_rx, rx_ids_rx)
}

#[derive(Clone)]
struct MockUsbFunctionBackend {
    comm_intf: InterfaceNumber,
    data_intf: InterfaceNumber,
    int_ep_state: Arc<Mutex<MockEndpointState>>,
    bulk_out_ep_state: Arc<Mutex<MockEndpointState>>,
    bulk_in_ep_state: Arc<Mutex<MockEndpointState>>,
    faults: Arc<Mutex<MockFunctionFaults>>,
    cfg_tx: UnboundedSender<(fusb_function::UsbFunctionInterfaceProxy, String)>,
    ep_scope: ScopeHandle,
}

fn spawn_mock_usb_function(
    mut func_stream: fusb_function::UsbFunctionRequestStream,
    backend: MockUsbFunctionBackend,
) {
    let ep_scope = backend.ep_scope.clone();
    let _: JoinHandle<()> = backend.ep_scope.spawn(async move {
        let mut mac_str = String::new();
        while let Some(req) = func_stream.try_next().await.expect("UsbFunction request stream") {
            match req {
                fusb_function::UsbFunctionRequest::AllocResources {
                    interface_count,
                    endpoints,
                    strings,
                    responder,
                } => {
                    assert_eq!(interface_count, DescriptorBuilder::INTERFACE_COUNT);
                    let [int_res, out_res, in_res]: [_; 3] =
                        endpoints.try_into().expect("expected int, bulk out, bulk in EPs");
                    let [mac_str_arg] = strings.as_slice() else {
                        panic!("expected 1 MAC string descriptor, got {}", strings.len());
                    };
                    mac_str = mac_str_arg.clone();

                    spawn_mock_endpoint(
                        int_res.endpoint.expect("int ep server").into_stream(),
                        Arc::clone(&backend.int_ep_state),
                        true,
                        &ep_scope,
                    );
                    spawn_mock_endpoint(
                        out_res.endpoint.expect("out ep server").into_stream(),
                        Arc::clone(&backend.bulk_out_ep_state),
                        false,
                        &ep_scope,
                    );
                    spawn_mock_endpoint(
                        in_res.endpoint.expect("in ep server").into_stream(),
                        Arc::clone(&backend.bulk_in_ep_state),
                        true,
                        &ep_scope,
                    );

                    responder
                        .send(Ok((
                            &[backend.comm_intf.get(), backend.data_intf.get()],
                            &[MOCK_INT_IN_EP.get(), MOCK_BULK_OUT_EP.get(), MOCK_BULK_IN_EP.get()],
                            &[MOCK_MAC_STR_IDX.get()],
                        )))
                        .expect("send AllocResources response");
                }
                fusb_function::UsbFunctionRequest::Configure { iface, responder, .. } => {
                    backend
                        .cfg_tx
                        .unbounded_send((iface.into_proxy(), mac_str.clone()))
                        .expect("send Configure observation");
                    responder.send(Ok(())).expect("send Configure response");
                }
                fusb_function::UsbFunctionRequest::ConfigureEndpoint {
                    endpoint_address,
                    responder,
                    ..
                } => {
                    let pause = backend.faults.lock().pause_configure_endpoint.take();
                    if let Some((entered_tx, resume_rx)) = pause {
                        entered_tx.send(()).expect("signal ConfigureEndpoint entered");
                        resume_rx.await.expect("resume ConfigureEndpoint");
                    }
                    let ep_addr = EndpointAddress::try_from(endpoint_address)
                        .expect("valid endpoint address");
                    let reply = {
                        let mut f = backend.faults.lock();
                        f.configured_endpoints.push(ep_addr);
                        match f.fail_configure_endpoint {
                            Some((target, status)) if target == ep_addr => {
                                f.fail_configure_endpoint = None;
                                Err(status.into_raw())
                            }
                            _ => Ok(()),
                        }
                    };
                    responder.send(reply).expect("send ConfigureEndpoint response");
                }
                fusb_function::UsbFunctionRequest::DisableEndpoint {
                    endpoint_address,
                    responder,
                } => {
                    let pause = backend.faults.lock().pause_disable_endpoint.take();
                    if let Some((entered_tx, resume_rx)) = pause {
                        entered_tx.send(()).expect("signal DisableEndpoint entered");
                        resume_rx.await.expect("resume DisableEndpoint");
                    }
                    let ep_addr = EndpointAddress::try_from(endpoint_address)
                        .expect("valid endpoint address");
                    let reply = {
                        let mut f = backend.faults.lock();
                        f.disabled_endpoints.push(ep_addr);
                        match f.fail_disable_endpoint {
                            Some((target, status)) if target == ep_addr => {
                                f.fail_disable_endpoint = None;
                                Err(status.into_raw())
                            }
                            _ => Ok(()),
                        }
                    };
                    responder.send(reply).expect("send DisableEndpoint response");
                }
                fusb_function::UsbFunctionRequest::Deconfigure { responder } => {
                    let (entered, gate) = {
                        let mut f = backend.faults.lock();
                        f.deconfigure_count += 1;
                        (f.deconfigure_entered.take(), f.deconfigure_gate.take())
                    };
                    if let Some(tx) = entered {
                        tx.send(()).expect("signal Deconfigure entered");
                    }
                    if let Some(rx) = gate {
                        rx.await.expect("resume Deconfigure");
                    }
                    responder.send(Ok(())).expect("send Deconfigure response");
                }
                other => panic!("unexpected UsbFunction request: {other:?}"),
            }
        }
    });
}

impl MockUsbHarness {
    async fn new() -> Self {
        Self::with_options(MockUsbOptions::default()).await
    }

    async fn with_options(options: MockUsbOptions) -> Self {
        let MockUsbOptions { base_mac, comm_intf, data_intf, supports_scatter_gather } = options;
        let base_mac = UnicastAddr::new(base_mac).expect("test MAC must be unicast");

        let mock_scope = Scope::new_with_name("mock-usb-ncm-function");
        let driver_scope = Scope::new_with_name("driver-usb-ncm-function");

        let (func_proxy, func_stream) =
            create_proxy_and_stream::<fusb_function::UsbFunctionMarker>();
        let (int_ep_state, int_rx, _int_ids_rx) = make_mock_ep_state(supports_scatter_gather);
        let (bulk_out_ep_state, _bulk_out_rx, _bulk_out_ids_rx) =
            make_mock_ep_state(supports_scatter_gather);
        let (bulk_in_ep_state, _bulk_in_rx, _bulk_in_ids_rx) =
            make_mock_ep_state(supports_scatter_gather);
        let faults = Arc::new(Mutex::new(MockFunctionFaults::default()));
        let (cfg_tx, mut cfg_rx) = mpsc::unbounded();
        spawn_mock_usb_function(
            func_stream,
            MockUsbFunctionBackend {
                comm_intf,
                data_intf,
                int_ep_state: Arc::clone(&int_ep_state),
                bulk_out_ep_state,
                bulk_in_ep_state,
                faults: Arc::clone(&faults),
                cfg_tx,
                ep_scope: mock_scope.to_handle(),
            },
        );

        let _: InitializedFunction =
            init_with_function(func_proxy, base_mac, driver_scope.to_handle())
                .await
                .expect("init_with_function");
        let (iface_proxy, allocated_mac_str) = cfg_rx.next().await.expect("Configure called");

        Self {
            _mock_scope: mock_scope,
            driver_scope,
            iface_proxy,
            int_rx,
            int_ep_state,
            faults,
            allocated_mac_str,
        }
    }
}

fn make_completion(
    vmo_id: VmoId,
    status: Result<(), zx::Status>,
    transfer_size: u64,
) -> fusb_endpoint::Completion {
    fusb_endpoint::Completion {
        request: Some(fusb_request::Request {
            information: None,
            data: Some(vec![fusb_request::BufferRegion {
                vmo_id: Some(vmo_id.get()),
                offset: Some(0),
                size: Some(transfer_size),
                __source_breaking: fidl::marker::SourceBreaking,
            }]),
            defer_completion: None,
            short: None,
            __source_breaking: fidl::marker::SourceBreaking,
        }),
        status: Some(zx::Status::result_into_raw(status)),
        transfer_size: Some(transfer_size),
        wake_lease: None,
        __source_breaking: fidl::marker::SourceBreaking,
    }
}

fn spawn_mock_endpoint(
    mut stream: fusb_endpoint::EndpointRequestStream,
    state: Arc<Mutex<MockEndpointState>>,
    is_in_ep: bool,
    scope: &ScopeHandle,
) {
    let (close_tx, mut close_rx) = oneshot::channel::<oneshot::Sender<()>>();
    {
        let mut guard = state.lock();
        guard.control_handle = Some(stream.control_handle());
        guard.close_tx = Some(close_tx);
    }
    let _: JoinHandle<()> = scope.spawn(async move {
        let mut close_ack = None;
        loop {
            let next_req = futures::select! {
                res = close_rx => {
                    state.lock().control_handle = None;
                    close_ack = res.ok();
                    break;
                }
                res = stream.try_next() => res,
            };
            let Some(req) = next_req.expect("Endpoint request stream") else {
                break;
            };
            match req {
                fusb_endpoint::EndpointRequest::GetInfo { responder } => {
                    let sg = state.lock().supports_scatter_gather;
                    if sg {
                        let info =
                            fusb_endpoint::EndpointInfo::Bulk(fusb_endpoint::BulkEndpointInfo {
                                supports_scatter_gather: Some(true),
                                __source_breaking: fidl::marker::SourceBreaking,
                            });
                        responder.send(Ok(&info)).expect("send GetInfo ok");
                    } else {
                        responder
                            .send(Err(zx::Status::NOT_SUPPORTED.into_raw()))
                            .expect("send GetInfo err");
                    }
                }
                fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                    let mut handles = Vec::with_capacity(vmo_ids.len());
                    let mut guard = state.lock();
                    for info in vmo_ids {
                        let id = VmoId::new(info.id.expect("vmo id"));
                        let size = info.size.expect("vmo size");
                        let vmo = zx::Vmo::create(size).expect("create mock usb vmo");
                        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo");
                        assert!(guard.vmos.insert(id, vmo).is_none(), "duplicate mock VMO id {id}");
                        handles.push(fusb_endpoint::VmoHandle {
                            id: Some(id.get()),
                            vmo: Some(dup),
                            __source_breaking: fidl::marker::SourceBreaking,
                        });
                    }
                    responder.send(handles).expect("send RegisterVmos response");
                }
                fusb_endpoint::EndpointRequest::QueueRequests { req, .. } => {
                    let mut guard = state.lock();
                    for r in req {
                        let region = &r.data.as_ref().expect("data")[0];
                        let vmo_id = VmoId::new(region.vmo_id.expect("vmo_id"));
                        let size = usize::try_from(region.size.expect("size")).unwrap();
                        guard.in_flight.push(vmo_id);
                        if is_in_ep {
                            let vmo = guard.vmos.get(&vmo_id).expect("vmo");
                            let mut data = vec![0u8; size];
                            vmo.read(&mut data, 0).expect("read vmo");
                            // Observation receiver may be dropped by tests that do not read it.
                            let _: Result<(), mpsc::TrySendError<_>> =
                                guard.queued_tx.unbounded_send(QueuedTransfer { vmo_id, data });
                        } else {
                            // Observation receiver may be dropped by tests that do not read it.
                            let _: Result<(), mpsc::TrySendError<_>> =
                                guard.queued_rx_ids.unbounded_send(vmo_id);
                        }
                    }
                }
                fusb_endpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                    {
                        let mut guard = state.lock();
                        for id in vmo_ids {
                            let id = VmoId::new(id);
                            assert!(
                                guard.vmos.remove(&id).is_some(),
                                "unregistering unknown mock VMO id {id}"
                            );
                        }
                    }
                    responder.send(&[], &[]).expect("send UnregisterVmos response");
                }
                fusb_endpoint::EndpointRequest::CancelAll { responder } => {
                    let pause = state.lock().pause_cancel_all.take();
                    if let Some((entered_tx, resume_rx)) = pause {
                        entered_tx.send(()).expect("signal CancelAll entered");
                        resume_rx.await.expect("resume CancelAll");
                    }
                    let (fail_status, ctrl, canceled_ids) = {
                        let mut guard = state.lock();
                        if let Some(status) = guard.fail_cancel_all.take() {
                            (Some(status), None, Vec::new())
                        } else if guard.suppress_cancel_completions {
                            (None, None, Vec::new())
                        } else {
                            (
                                None,
                                guard.control_handle.clone(),
                                std::mem::take(&mut guard.in_flight),
                            )
                        }
                    };
                    if let Some(ctrl) = ctrl
                        && !canceled_ids.is_empty()
                    {
                        let completions = canceled_ids
                            .into_iter()
                            .map(|vmo_id| make_completion(vmo_id, Err(zx::Status::CANCELED), 0))
                            .collect();
                        ctrl.send_on_completion(completions).expect("send cancel completions");
                    }
                    let reply = match fail_status {
                        Some(status) => Err(status.into_raw()),
                        None => Ok(()),
                    };
                    responder.send(reply).expect("send CancelAll response");
                }
                other => panic!("unexpected Endpoint request: {other:?}"),
            }
        }
        drop(stream);
        if let Some(ack_tx) = close_ack {
            ack_tx.send(()).expect("send endpoint close ack");
        }
    });
}

fn complete_endpoint_request(
    state: &Arc<Mutex<MockEndpointState>>,
    vmo_id: VmoId,
    status: Result<(), zx::Status>,
    transfer_size: usize,
) {
    let ctrl = {
        let mut guard = state.lock();
        let pos =
            guard.in_flight.iter().position(|&id| id == vmo_id).expect("vmo_id must be in flight");
        assert_eq!(guard.in_flight.remove(pos), vmo_id);
        guard.control_handle.clone().expect("control_handle")
    };
    let completion = make_completion(vmo_id, status, u64::try_from(transfer_size).unwrap());
    ctrl.send_on_completion(vec![completion]).expect("send OnCompletion");
}

#[fuchsia::test]
async fn test_control_ntb_negotiation_and_reconfig_reset() {
    let comm_intf = InterfaceNumber::new(2);
    let data_intf = InterfaceNumber::new(3);
    let harness = MockUsbHarness::with_options(MockUsbOptions {
        base_mac: net_declare::net_mac!("02:1a:11:22:33:44"),
        comm_intf,
        data_intf,
        ..Default::default()
    })
    .await;
    assert_eq!(harness.allocated_mac_str, "021A11223344");
    let comm_w_index = u16::from(comm_intf.get());

    // GET_NTB_PARAMETERS returns default 16-bit NTB parameters on the non-zero comm interface.
    let get_params = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NCM_PARAMS_LEN,
    };
    let resp = harness
        .iface_proxy
        .control(&get_params, &[])
        .await
        .expect("fidl control")
        .expect("GET_NTB_PARAMETERS ok");
    assert_eq!(resp.len(), usize::from(NCM_PARAMS_LEN));
    let (params, _) = NcmParameters::read_from_prefix(&resp).expect("parse NcmParameters");
    assert_eq!(params, NcmParameters::default());

    // GET_NTB_FORMAT / SET_NTB_FORMAT (16-bit).
    let get_format = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbFormat as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NTB_FORMAT_LEN,
    };
    assert_eq!(
        harness.iface_proxy.control(&get_format, &[]).await.expect("fidl"),
        Ok(NTB_FORMAT_16.to_le_bytes().to_vec())
    );
    let set_format_16 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbFormat as u8,
        w_value: NTB_FORMAT_16,
        w_index: comm_w_index,
        w_length: 0,
    };
    assert_eq!(harness.iface_proxy.control(&set_format_16, &[]).await.expect("fidl"), Ok(vec![]));

    // 8-byte SET_NTB_INPUT_SIZE sets both ntb_in_max_size and ntb_in_max_datagrams.
    let negotiated_size = NonZeroU32::new(DEFAULT_NTB_MAX_SIZE.get() / 2).unwrap();
    let negotiated_max_datagrams = NonZeroU16::new(12);
    let negotiated = NcmNtbInputSize::new(negotiated_size, negotiated_max_datagrams);
    let set_size_8 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NTB_INPUT_SIZE_8_LEN,
    };
    assert_eq!(
        harness.iface_proxy.control(&set_size_8, negotiated.as_bytes()).await.expect("fidl"),
        Ok(vec![])
    );

    let get_size_8 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbInputSize as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NTB_INPUT_SIZE_8_LEN,
    };
    let resp_8 =
        harness.iface_proxy.control(&get_size_8, &[]).await.expect("fidl").expect("get size 8");
    let (parsed_8, _) = NcmNtbInputSize::read_from_prefix(&resp_8).expect("parse NcmNtbInputSize");
    assert_eq!(parsed_8, negotiated);

    // Subsequent 4-byte SET_NTB_INPUT_SIZE must reset ntb_in_max_datagrams to None (0 on wire).
    let reduced_size = NonZeroU32::new(MIN_NTB_INPUT_SIZE.get() * 2).unwrap();
    let set_size_4 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NTB_INPUT_SIZE_4_LEN,
    };
    assert_eq!(
        harness
            .iface_proxy
            .control(&set_size_4, &reduced_size.get().to_le_bytes())
            .await
            .expect("fidl"),
        Ok(vec![])
    );
    let resp_after_4 =
        harness.iface_proxy.control(&get_size_8, &[]).await.expect("fidl").expect("get size 4");
    let (parsed_4, _) =
        NcmNtbInputSize::read_from_prefix(&resp_after_4).expect("parse NcmNtbInputSize");
    assert_eq!(parsed_4, NcmNtbInputSize::new(reduced_size, None));

    // 4-byte GET_NTB_INPUT_SIZE returns only the 32-bit dwNtbInMaxSize field.
    let get_size_4 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbInputSize as u8,
        w_value: 0,
        w_index: comm_w_index,
        w_length: NTB_INPUT_SIZE_4_LEN,
    };
    assert_eq!(
        harness.iface_proxy.control(&get_size_4, &[]).await.expect("fidl"),
        Ok(reduced_size.get().to_le_bytes().to_vec())
    );

    // SET_ETHERNET_PACKET_FILTER acknowledges valid zero-length requests.
    let set_filter = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetEthernetPacketFilter as u8,
        w_value: PACKET_FILTER_ALL,
        w_index: comm_w_index,
        w_length: 0,
    };
    assert_eq!(harness.iface_proxy.control(&set_filter, &[]).await.expect("fidl"), Ok(vec![]));

    // SetConfigured(true) resets NTB input size back to defaults.
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    let resp_reset =
        harness.iface_proxy.control(&get_size_8, &[]).await.expect("fidl").expect("reset size");
    let (parsed_reset, _) =
        NcmNtbInputSize::read_from_prefix(&resp_reset).expect("parse NcmNtbInputSize");
    assert_eq!(parsed_reset, NcmNtbInputSize::new(DEFAULT_NTB_MAX_SIZE, None));

    // CDC NCM 1.0 §6.2.5 / §6.2.7: reject SET_NTB_FORMAT and SET_NTB_INPUT_SIZE while Alt 1 is
    // active.
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(data_intf.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness.iface_proxy.control(&set_format_16, &[]).await.expect("fidl"),
        Err(zx::Status::BAD_STATE.into_raw())
    );
    assert_eq!(
        harness
            .iface_proxy
            .control(&set_size_4, &reduced_size.get().to_le_bytes())
            .await
            .expect("fidl"),
        Err(zx::Status::BAD_STATE.into_raw())
    );
}

#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_DATA_INTF.get()),
        w_length: NCM_PARAMS_LEN,
    },
    &[],
    zx::Status::NOT_SUPPORTED;
    "wrong_w_index"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CDC_REQ_SET_CRC_MODE,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    },
    &[],
    zx::Status::NOT_SUPPORTED;
    "unknown_b_request"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NCM_PARAMS_LEN - 1,
    },
    &[],
    zx::Status::INVALID_ARGS;
    "get_ntb_parameters_short_w_length"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 1,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NCM_PARAMS_LEN,
    },
    &[],
    zx::Status::INVALID_ARGS;
    "get_ntb_parameters_nonzero_w_value"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbFormat as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_FORMAT_LEN - 1,
    },
    &[],
    zx::Status::INVALID_ARGS;
    "get_ntb_format_short_w_length"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbFormat as u8,
        w_value: NTB_FORMAT_32,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    },
    &[],
    zx::Status::NOT_SUPPORTED;
    "set_ntb_format_32bit_unsupported"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_INPUT_SIZE_8_LEN,
    },
    &MIN_NTB_INPUT_SIZE.get().to_le_bytes(),
    zx::Status::INVALID_ARGS;
    "set_ntb_input_size_length_mismatch"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_INPUT_SIZE_4_LEN,
    },
    &(MIN_NTB_INPUT_SIZE.get() - 1).to_le_bytes(),
    zx::Status::INVALID_ARGS;
    "set_ntb_input_size_below_min"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_INPUT_SIZE_4_LEN,
    },
    &(DEFAULT_NTB_MAX_SIZE.get() + 1).to_le_bytes(),
    zx::Status::INVALID_ARGS;
    "set_ntb_input_size_above_max"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetEthernetPacketFilter as u8,
        w_value: PACKET_FILTER_ALL,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 1,
    },
    &[],
    zx::Status::INVALID_ARGS;
    "set_ethernet_packet_filter_nonzero_w_length"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetEthernetPacketFilter as u8,
        w_value: PACKET_FILTER_ALL,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    },
    &[0u8],
    zx::Status::INVALID_ARGS;
    "set_ethernet_packet_filter_nonempty_payload"
)]
#[test_case(
    fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NCM_PARAMS_LEN,
    },
    &[0u8],
    zx::Status::INVALID_ARGS;
    "get_ntb_parameters_nonempty_write_payload"
)]
#[fuchsia::test]
async fn test_control_rejects_invalid_request(
    setup: fusb_descriptor::UsbSetup,
    write: &[u8],
    expected: zx::Status,
) {
    let harness = MockUsbHarness::new().await;
    assert_eq!(
        harness.iface_proxy.control(&setup, write).await.expect("fidl"),
        Err(expected.into_raw())
    );
}

#[fuchsia::test]
async fn test_non_scatter_gather_clamps_ntb_max_size() {
    let harness = MockUsbHarness::with_options(MockUsbOptions {
        supports_scatter_gather: false,
        ..Default::default()
    })
    .await;

    let expected_page = zx::system_get_page_size();
    let expected_page_nz = NonZeroU32::new(expected_page).expect("page size must be non-zero");
    let get_params = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbParameters as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NCM_PARAMS_LEN,
    };
    let resp =
        harness.iface_proxy.control(&get_params, &[]).await.expect("fidl").expect("params ok");
    let (params, _) = NcmParameters::read_from_prefix(&resp).expect("parse params");
    assert_eq!(params, NcmParameters::new(expected_page_nz, expected_page_nz));

    let set_input = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbInputSize as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_INPUT_SIZE_4_LEN,
    };
    assert_eq!(
        harness
            .iface_proxy
            .control(&set_input, &(expected_page + 1).to_le_bytes())
            .await
            .expect("fidl"),
        Err(zx::Status::INVALID_ARGS.into_raw())
    );
    assert_eq!(
        harness
            .iface_proxy
            .control(&set_input, &MIN_NTB_INPUT_SIZE.get().to_le_bytes())
            .await
            .expect("fidl"),
        Ok(vec![])
    );
}

#[fuchsia::test]
async fn test_probe_bulk_ntb_max_size_accepts_interrupt_info() {
    let scope = Scope::new();
    let (ep, mut stream) = create_proxy_and_stream::<fusb_endpoint::EndpointMarker>();
    let _: JoinHandle<()> = scope.spawn(async move {
        match stream.try_next().await.expect("Endpoint request stream") {
            Some(fusb_endpoint::EndpointRequest::GetInfo { responder }) => {
                let info =
                    fusb_endpoint::EndpointInfo::Interrupt(fusb_endpoint::InterruptEndpointInfo {
                        supports_scatter_gather: Some(true),
                        __source_breaking: fidl::marker::SourceBreaking,
                    });
                responder.send(Ok(&info)).expect("send GetInfo ok");
            }
            other => panic!("expected GetInfo request, got {other:?}"),
        }
    });
    assert_eq!(probe_bulk_ntb_max_size(&ep).await, DEFAULT_NTB_MAX_SIZE);
}

#[test_case(DEFAULT_COMM_INTF, UNSUPPORTED_COMM_ALT, zx::Status::NOT_SUPPORTED; "unsupported_comm_alt")]
#[test_case(UNKNOWN_INTF, AlternateSetting::DEFAULT, zx::Status::NOT_SUPPORTED; "unknown_interface")]
#[test_case(DEFAULT_DATA_INTF, DATA_ALT_ONLINE, zx::Status::BAD_STATE; "unconfigured_data_alt1")]
#[fuchsia::test]
async fn test_set_interface_rejects_invalid_or_unconfigured(
    interface: InterfaceNumber,
    alt_setting: AlternateSetting,
    expected: zx::Status,
) {
    let harness = MockUsbHarness::new().await;
    assert_eq!(
        harness.iface_proxy.set_interface(interface.get(), alt_setting.get()).await.expect("fidl"),
        Err(expected.into_raw())
    );
}

#[fuchsia::test]
async fn test_set_interface_alt1_configure_failure_rolls_back_bulk_out() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Fail Bulk IN endpoint configuration during SetInterface(data_intf, Alt 1) and verify Bulk OUT
    // is rolled back via DisableEndpoint.
    {
        let mut faults = harness.faults.lock();
        faults.disabled_endpoints.clear();
        faults.fail_configure_endpoint = Some((MOCK_BULK_IN_EP, zx::Status::NO_RESOURCES));
    }
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Err(zx::Status::NO_RESOURCES.into_raw())
    );
    // Link remained offline (Alt 0), so SET_NTB_FORMAT is still permitted and no notifications
    // were queued.
    let set_format_16 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbFormat as u8,
        w_value: NTB_FORMAT_16,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    };
    assert_eq!(harness.iface_proxy.control(&set_format_16, &[]).await.expect("fidl"), Ok(vec![]));
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(harness.faults.lock().disabled_endpoints, vec![MOCK_BULK_OUT_EP]);

    // Bring the link online, then fail a repeated SetInterface(Alt 1): because the link dropped
    // from OnlineAlt1 to ConfiguredAlt0, a NETWORK_CONNECTION(Disconnected) notification is queued.
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let _speed = harness.int_rx.next().await.expect("speed");
    let _conn = harness.int_rx.next().await.expect("conn");
    harness.faults.lock().fail_configure_endpoint =
        Some((MOCK_BULK_OUT_EP, zx::Status::NO_RESOURCES));
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Err(zx::Status::NO_RESOURCES.into_raw())
    );
    let disc = harness.int_rx.next().await.expect("disconnect notification after alt1 failure");
    let (disc_notif, _) = UsbCdcNotification::read_from_prefix(&disc.data).expect("parse disc");
    assert_eq!(
        disc_notif,
        UsbCdcNotification::network_connection(
            DEFAULT_COMM_INTF,
            NetworkConnectionState::Disconnected,
        )
    );
}

#[fuchsia::test]
async fn test_interrupt_notification_ordering_and_deferral() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Exhaust the Interrupt IN VMO pool across Alt 1 (2 notifications) + Alt 0 (1 notification)
    // cycles, checking the initial notifications' CDC-NCM 1.0 §7.1 wire payloads.
    const NOTIFS_PER_CYCLE: usize = 3;
    let mut in_flight_ids = Vec::with_capacity(USB_INTR_POOL_SIZE);
    for i in 0..(USB_INTR_POOL_SIZE / NOTIFS_PER_CYCLE) {
        assert_eq!(
            harness
                .iface_proxy
                .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
                .await
                .expect("fidl"),
            Ok(())
        );
        let speed = harness.int_rx.next().await.expect("speed");
        let conn = harness.int_rx.next().await.expect("conn");
        assert_eq!(
            harness
                .iface_proxy
                .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get())
                .await
                .expect("fidl"),
            Ok(())
        );
        let disc = harness.int_rx.next().await.expect("disc");
        if i == 0 {
            let (speed_notif, _) =
                UsbCdcSpeedChangeNotification::read_from_prefix(&speed.data).expect("parse speed");
            assert_eq!(
                speed_notif,
                UsbCdcSpeedChangeNotification::new(DEFAULT_COMM_INTF, NCM_SPEED, NCM_SPEED)
            );
            let (conn_notif, _) =
                UsbCdcNotification::read_from_prefix(&conn.data).expect("parse conn");
            assert_eq!(
                conn_notif,
                UsbCdcNotification::network_connection(
                    DEFAULT_COMM_INTF,
                    NetworkConnectionState::Connected,
                )
            );
            let (disc_notif, _) =
                UsbCdcNotification::read_from_prefix(&disc.data).expect("parse disc");
            assert_eq!(
                disc_notif,
                UsbCdcNotification::network_connection(
                    DEFAULT_COMM_INTF,
                    NetworkConnectionState::Disconnected,
                )
            );
        }
        in_flight_ids.extend([speed.vmo_id, conn.vmo_id, disc.vmo_id]);
    }
    while in_flight_ids.len() < USB_INTR_POOL_SIZE {
        assert_eq!(
            harness
                .iface_proxy
                .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get())
                .await
                .expect("fidl"),
            Ok(())
        );
        in_flight_ids.push(harness.int_rx.next().await.expect("remainder disc").vmo_id);
    }
    assert_eq!(harness.int_ep_state.lock().in_flight.len(), USB_INTR_POOL_SIZE);

    // Enter Alt 1 with 0 free VMOs -> both speed and connection notifications are deferred.
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    // Complete 1 VMO with Ok: CDC NCM 1.0 §7.1 must drain CONNECTION_SPEED_CHANGE first while
    // keeping NETWORK_CONNECTION(Connected) deferred.
    complete_endpoint_request(
        &harness.int_ep_state,
        in_flight_ids.remove(0),
        Ok(()),
        size_of::<UsbCdcNotification>(),
    );
    let drained_speed = harness.int_rx.next().await.expect("deferred speed notif");
    let (speed_notif, _) =
        UsbCdcSpeedChangeNotification::read_from_prefix(&drained_speed.data).expect("parse speed");
    assert_eq!(
        speed_notif,
        UsbCdcSpeedChangeNotification::new(DEFAULT_COMM_INTF, NCM_SPEED, NCM_SPEED)
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    // Complete 1 VMO with IO_NOT_PRESENT and 1 with BAD_STATE: both free their VMO without
    // re-queuing the deferred notification.
    complete_endpoint_request(
        &harness.int_ep_state,
        in_flight_ids.remove(0),
        Err(zx::Status::IO_NOT_PRESENT),
        0,
    );
    complete_endpoint_request(
        &harness.int_ep_state,
        in_flight_ids.remove(0),
        Err(zx::Status::BAD_STATE),
        0,
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_COMM_INTF.get(), AlternateSetting::DEFAULT.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    // Next Ok completion drains the deferred NETWORK_CONNECTION(Connected).
    complete_endpoint_request(
        &harness.int_ep_state,
        in_flight_ids.remove(0),
        Ok(()),
        size_of::<UsbCdcNotification>(),
    );
    let drained_conn = harness.int_rx.next().await.expect("deferred conn notif");
    let (conn_notif, _) =
        UsbCdcNotification::read_from_prefix(&drained_conn.data).expect("parse conn");
    assert_eq!(
        conn_notif,
        UsbCdcNotification::network_connection(
            DEFAULT_COMM_INTF,
            NetworkConnectionState::Connected,
        )
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[fuchsia::test]
async fn test_late_completions_of_quarantined_transfers_drain_deferred_notifications() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Fill the Interrupt IN pool (each Alt 0 selection queues one notification), then quarantine
    // every slot by failing the `CancelAll` that `SetConfigured(false)` issues.
    let mut quarantined_ids = Vec::with_capacity(USB_INTR_POOL_SIZE);
    while quarantined_ids.len() < USB_INTR_POOL_SIZE {
        assert_eq!(
            harness
                .iface_proxy
                .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get())
                .await
                .expect("fidl"),
            Ok(())
        );
        quarantined_ids.push(harness.int_rx.next().await.expect("disconnect notification").vmo_id);
    }
    harness.int_ep_state.lock().fail_cancel_all = Some(zx::Status::IO);
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(false, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // With no free slot, the next session's Alt 1 notifications are deferred.
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    // The late completions carry the earlier teardown's `CANCELED` status, yet the slots they
    // free must still drain the deferred notifications in CDC NCM 1.0 §7.1 order.
    for vmo_id in quarantined_ids {
        complete_endpoint_request(&harness.int_ep_state, vmo_id, Err(zx::Status::CANCELED), 0);
    }
    let speed = harness.int_rx.next().await.expect("deferred speed notification");
    let (speed_notif, _) =
        UsbCdcSpeedChangeNotification::read_from_prefix(&speed.data).expect("parse speed");
    assert_eq!(
        speed_notif,
        UsbCdcSpeedChangeNotification::new(DEFAULT_COMM_INTF, NCM_SPEED, NCM_SPEED)
    );
    let conn = harness.int_rx.next().await.expect("deferred connection notification");
    let (conn_notif, _) = UsbCdcNotification::read_from_prefix(&conn.data).expect("parse conn");
    assert_eq!(
        conn_notif,
        UsbCdcNotification::network_connection(
            DEFAULT_COMM_INTF,
            NetworkConnectionState::Connected,
        )
    );
}

#[fuchsia::test]
async fn test_stop_interrupts_inflight_set_interface() {
    let harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Pause `ConfigureEndpoint` during `SetInterface(data_intf, Alt 1)` so scope cancellation
    // interrupts the control actor mid-await. Teardown then queues behind the paused call.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    harness.faults.lock().pause_configure_endpoint = Some((entered_tx, resume_rx));
    harness.faults.lock().disabled_endpoints.clear();

    let set_iface_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("ConfigureEndpoint reached");
    let driver_scope_handle = harness.driver_scope.to_handle();
    let mut stop_task = pin!(harness.driver_scope.cancel());
    // Stop cancels the in-flight `SetInterface` without waiting for `ConfigureEndpoint`, while
    // teardown waits behind the paused call before releasing the scope guard.
    assert!(futures::poll!(&mut stop_task).is_pending());
    assert!(driver_scope_handle.is_cancelled());
    assert_eq!(set_iface_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    assert!(futures::poll!(&mut stop_task).is_pending());
    resume_tx.send(()).expect("resume ConfigureEndpoint");
    stop_task.await;
    {
        let int_ep = harness.int_ep_state.lock();
        assert!(int_ep.in_flight.is_empty());
        assert!(int_ep.vmos.is_empty());
    }
    let faults = harness.faults.lock();
    assert_eq!(faults.deconfigure_count, 1);
    assert_eq!(faults.disabled_endpoints, vec![MOCK_INT_IN_EP, MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]);
}

#[fuchsia::test]
async fn test_set_interface_supersedes_inflight_set_interface() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Fail Bulk IN configuration and hold the Bulk OUT rollback so `SetInterface(Alt 1)` is still
    // in flight when `SetInterface(Alt 0)` arrives.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    {
        let mut faults = harness.faults.lock();
        faults.disabled_endpoints.clear();
        faults.fail_configure_endpoint = Some((MOCK_BULK_IN_EP, zx::Status::NO_RESOURCES));
        faults.pause_disable_endpoint = Some((entered_tx, resume_rx));
    }
    let online_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("rollback DisableEndpoint reached");
    let offline_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get());

    // The superseded request reports the cancellation, not the failure it was rolling back, and
    // it does so without waiting for the held rollback.
    assert_eq!(online_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    resume_tx.send(()).expect("resume DisableEndpoint");
    assert_eq!(offline_fut.await.expect("fidl"), Ok(()));
    assert_eq!(
        harness.faults.lock().disabled_endpoints,
        vec![MOCK_BULK_OUT_EP, MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]
    );
    let disc = harness.int_rx.next().await.expect("disconnect notification");
    let (disc_notif, _) = UsbCdcNotification::read_from_prefix(&disc.data).expect("parse disc");
    assert_eq!(
        disc_notif,
        UsbCdcNotification::network_connection(
            DEFAULT_COMM_INTF,
            NetworkConnectionState::Disconnected,
        )
    );

    // Superseding `SetInterface(Alt 1)` with another `SetInterface(Alt 1)` while
    // `ConfigureEndpoint` is held replies `CANCELED` immediately and disables both bulk endpoints
    // before reconfiguring, because the abandoned call may still take effect.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    {
        let mut faults = harness.faults.lock();
        faults.disabled_endpoints.clear();
        faults.pause_configure_endpoint = Some((entered_tx, resume_rx));
    }
    let first_online_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("ConfigureEndpoint reached");
    let second_online_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    assert_eq!(first_online_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    resume_tx.send(()).expect("resume ConfigureEndpoint");
    assert_eq!(second_online_fut.await.expect("fidl"), Ok(()));
    assert_eq!(harness.faults.lock().disabled_endpoints, vec![MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]);
}

#[fuchsia::test]
async fn test_superseded_online_alt1_failure_notifies_disconnect() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    let expect_disconnect = |data: &[u8]| {
        let (disc_notif, _) = UsbCdcNotification::read_from_prefix(data).expect("parse disc");
        assert_eq!(
            disc_notif,
            UsbCdcNotification::network_connection(
                DEFAULT_COMM_INTF,
                NetworkConnectionState::Disconnected,
            )
        );
    };

    // Case 1: OnlineAlt1 -> Alt 1 paused in ConfigureEndpoint(bulk_out) -> superseded by Alt 1
    // that fails ConfigureEndpoint(bulk_in).
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let _speed = harness.int_rx.next().await.expect("speed");
    let _conn = harness.int_rx.next().await.expect("conn");

    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    harness.faults.lock().pause_configure_endpoint = Some((entered_tx, resume_rx));
    let first_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("ConfigureEndpoint reached");

    let second_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    assert_eq!(first_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    harness.faults.lock().fail_configure_endpoint =
        Some((MOCK_BULK_IN_EP, zx::Status::NO_RESOURCES));
    resume_tx.send(()).expect("resume ConfigureEndpoint");
    assert_eq!(second_fut.await.expect("fidl"), Err(zx::Status::NO_RESOURCES.into_raw()));
    let disc = harness.int_rx.next().await.expect("disconnect notification after alt1 failure");
    expect_disconnect(&disc.data);
    complete_endpoint_request(&harness.int_ep_state, disc.vmo_id, Ok(()), disc.data.len());

    // Case 2: OnlineAlt1 -> Alt 1 paused in ConfigureEndpoint(bulk_out) -> superseded by Alt 0
    // that fails DisableEndpoint(bulk_in).
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let speed = harness.int_rx.next().await.expect("speed");
    let conn = harness.int_rx.next().await.expect("conn");
    complete_endpoint_request(&harness.int_ep_state, speed.vmo_id, Ok(()), speed.data.len());
    complete_endpoint_request(&harness.int_ep_state, conn.vmo_id, Ok(()), conn.data.len());

    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    harness.faults.lock().pause_configure_endpoint = Some((entered_tx, resume_rx));
    let first_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("ConfigureEndpoint reached");

    let alt0_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get());
    assert_eq!(first_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    harness.faults.lock().fail_disable_endpoint = Some((MOCK_BULK_IN_EP, zx::Status::IO));
    resume_tx.send(()).expect("resume ConfigureEndpoint");
    assert_eq!(alt0_fut.await.expect("fidl"), Err(zx::Status::IO.into_raw()));
    let disc = harness.int_rx.next().await.expect("disconnect notification after alt0 failure");
    expect_disconnect(&disc.data);
}

#[fuchsia::test]
async fn test_iface_stream_error_closes_channel_during_transition() {
    let harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    harness.faults.lock().pause_configure_endpoint = Some((entered_tx, resume_rx));
    let set_iface_fut =
        harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get());
    entered_rx.await.expect("ConfigureEndpoint reached");

    // A malformed FIDL message triggers a stream error; the actor must drop both the stream and
    // the in-flight responder so the peer sees CHANNEL_PEER_CLOSED without waiting for the paused
    // RPC or driver stop.
    harness.iface_proxy.as_channel().write(&[0u8], &mut []).expect("write malformed FIDL");
    let signals = harness.iface_proxy.on_closed().await.expect("on_closed");
    assert!(signals.contains(zx::Signals::CHANNEL_PEER_CLOSED));
    assert!(matches!(set_iface_fut.await, Err(err) if err.is_closed()));

    resume_tx.send(()).expect("resume ConfigureEndpoint");
    harness.driver_scope.cancel().await;
    assert_eq!(harness.faults.lock().deconfigure_count, 1);
}

#[fuchsia::test]
async fn test_requests_during_inflight_set_configured() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let _speed = harness.int_rx.next().await.expect("speed");
    let _conn = harness.int_rx.next().await.expect("conn");

    // Hold `CancelAll` so `SetConfigured(false)` stays in flight.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    harness.int_ep_state.lock().pause_cancel_all = Some((entered_tx, resume_rx));
    harness.faults.lock().configured_endpoints.clear();
    let unconfigure_fut =
        harness.iface_proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    entered_rx.await.expect("CancelAll reached");

    // `Control` is answered and `SetInterface` is rejected while the transition waits.
    let get_format = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbFormat as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_FORMAT_LEN,
    };
    assert_eq!(
        harness.iface_proxy.control(&get_format, &[]).await.expect("fidl"),
        Ok(NTB_FORMAT_16.to_le_bytes().to_vec())
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Err(zx::Status::BAD_STATE.into_raw())
    );

    // Each newer `SetConfigured` supersedes the one in flight, which replies before `CancelAll`
    // is released.
    let configure_fut = harness.iface_proxy.set_configured(true, fusb_descriptor::UsbSpeed::High);
    assert_eq!(unconfigure_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));
    let unconfigure_again_fut =
        harness.iface_proxy.set_configured(false, fusb_descriptor::UsbSpeed::High);
    assert_eq!(configure_fut.await.expect("fidl"), Err(zx::Status::CANCELED.into_raw()));

    resume_tx.send(()).expect("resume CancelAll");
    assert_eq!(unconfigure_again_fut.await.expect("fidl"), Ok(()));
    // The superseded `SetConfigured(true)` never got as far as configuring an endpoint.
    assert_eq!(harness.faults.lock().configured_endpoints, Vec::<EndpointAddress>::new());
    assert!(harness.int_ep_state.lock().in_flight.is_empty());
}

#[fuchsia::test]
async fn test_set_interface_alt0_disable_failure_preserves_online_state() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let _speed = harness.int_rx.next().await.expect("speed");
    let _conn = harness.int_rx.next().await.expect("conn");

    {
        let mut faults = harness.faults.lock();
        faults.disabled_endpoints.clear();
        faults.fail_disable_endpoint = Some((MOCK_BULK_IN_EP, zx::Status::IO));
    }
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_OFFLINE.get())
            .await
            .expect("fidl"),
        Err(zx::Status::IO.into_raw())
    );

    // Driver remained OnlineAlt1 to stay synchronized with `usb-peripheral`: SET_NTB_FORMAT is
    // still rejected with BAD_STATE, no disconnect notification was queued, and a subsequent
    // SetInterface(Alt 1) still disables active bulk endpoints before reconfiguring them.
    let set_format_16 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbFormat as u8,
        w_value: NTB_FORMAT_16,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    };
    assert_eq!(
        harness.iface_proxy.control(&set_format_16, &[]).await.expect("fidl"),
        Err(zx::Status::BAD_STATE.into_raw())
    );
    assert_eq!(harness.int_rx.try_recv(), Err(mpsc::TryRecvError::Empty));

    harness.faults.lock().disabled_endpoints.clear();
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(harness.faults.lock().disabled_endpoints, vec![MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]);
}

#[fuchsia::test]
fn test_cancel_timeout_quarantines_without_stalling_later_transitions() {
    let mut exec = TestExecutor::new_with_fake_time();
    exec.set_fake_time(MonotonicInstant::from_nanos(0));

    let Poll::Ready(mut harness) = exec.run_until_stalled(&mut pin!(MockUsbHarness::new())) else {
        panic!("MockUsbHarness::new stalled");
    };

    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_configured(true, fusb_descriptor::UsbSpeed::High)
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    let Poll::Ready(Some(speed)) = exec.run_until_stalled(&mut pin!(harness.int_rx.next())) else {
        panic!("expected speed notification");
    };
    let Poll::Ready(Some(conn)) = exec.run_until_stalled(&mut pin!(harness.int_rx.next())) else {
        panic!("expected conn notification");
    };

    // Simulate a controller such as `dwc2` that acknowledges `CancelAll` without completing
    // quarantined active transfers.
    harness.int_ep_state.lock().suppress_cancel_completions = true;
    harness.faults.lock().disabled_endpoints.clear();

    let mut unconfig_fut =
        pin!(harness.iface_proxy.set_configured(false, fusb_descriptor::UsbSpeed::High));
    assert!(exec.run_until_stalled(&mut unconfig_fut).is_pending());

    exec.set_fake_time(exec.now() + CANCEL_IDLE_WAIT_TIMEOUT);
    assert!(exec.wake_expired_timers());
    assert_eq!(
        exec.run_until_stalled(&mut unconfig_fut).map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    assert_eq!(
        harness.faults.lock().disabled_endpoints,
        vec![MOCK_INT_IN_EP, MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]
    );

    // Later transitions with no newly queued transfers must complete immediately without hitting
    // `CANCEL_IDLE_WAIT_TIMEOUT` again.
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_configured(true, fusb_descriptor::UsbSpeed::High)
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_configured(false, fusb_descriptor::UsbSpeed::High)
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );

    // A late completion reclaims `speed.vmo_id` so teardown unregisters it along with the other
    // free VMOs, while `conn.vmo_id` stays quarantined and pinned for DMA safety.
    complete_endpoint_request(&harness.int_ep_state, speed.vmo_id, Err(zx::Status::CANCELED), 0);
    assert_eq!(exec.run_until_stalled(&mut pin!(futures::future::pending::<()>())), Poll::Pending);

    assert_eq!(exec.run_until_stalled(&mut pin!(harness.driver_scope.cancel())), Poll::Ready(()));
    let remaining_vmos: Vec<VmoId> = harness.int_ep_state.lock().vmos.keys().copied().collect();
    assert_eq!(remaining_vmos, vec![conn.vmo_id]);
}

#[fuchsia::test]
async fn test_set_configured_true_while_online_tears_down_all_endpoints() {
    let mut harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness
            .iface_proxy
            .set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
            .await
            .expect("fidl"),
        Ok(())
    );
    let _speed = harness.int_rx.next().await.expect("speed");
    let _conn = harness.int_rx.next().await.expect("conn");

    harness.faults.lock().disabled_endpoints.clear();
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness.faults.lock().disabled_endpoints,
        vec![MOCK_INT_IN_EP, MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]
    );
    assert!(harness.int_ep_state.lock().in_flight.is_empty());

    // Link returned to ConfiguredAlt0, so SET_NTB_FORMAT is accepted again.
    let set_format_16 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_OUT.get(),
        b_request: CdcRequest::SetNtbFormat as u8,
        w_value: NTB_FORMAT_16,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: 0,
    };
    assert_eq!(harness.iface_proxy.control(&set_format_16, &[]).await.expect("fidl"), Ok(vec![]));
}

#[fuchsia::test]
async fn test_set_configured_retries_pending_disable_and_rejects_closed_int_ep() {
    let harness = MockUsbHarness::new().await;
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );

    // Fail DisableEndpoint during SetConfigured(false) -> error propagated, pending disable set.
    harness.faults.lock().fail_disable_endpoint = Some((MOCK_BULK_IN_EP, zx::Status::IO));
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(false, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Err(zx::Status::IO.into_raw())
    );

    // Next SetConfigured(true) retries disabling all endpoints before configuring int_ep.
    harness.faults.lock().disabled_endpoints.clear();
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Ok(())
    );
    assert_eq!(
        harness.faults.lock().disabled_endpoints,
        vec![MOCK_INT_IN_EP, MOCK_BULK_OUT_EP, MOCK_BULK_IN_EP]
    );

    // Closing the Interrupt IN endpoint causes a subsequent SetConfigured(true) to fail with
    // PEER_CLOSED. Wait for the mock task to drop `stream` so the channel is closed before
    // issuing the control barrier (Rust FIDL `shutdown` only wakes the stream task).
    close_endpoint(&harness.int_ep_state).await;
    // Synchronize past the endpoint stream close via a control request, which waits for the
    // actor loop to process pending biased int_events first.
    let get_format = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_CLASS_INTERFACE_IN.get(),
        b_request: CdcRequest::GetNtbFormat as u8,
        w_value: 0,
        w_index: u16::from(DEFAULT_COMM_INTF.get()),
        w_length: NTB_FORMAT_LEN,
    };
    assert!(harness.iface_proxy.control(&get_format, &[]).await.expect("fidl").is_ok());
    assert_eq!(
        harness
            .iface_proxy
            .set_configured(true, fusb_descriptor::UsbSpeed::High)
            .await
            .expect("fidl"),
        Err(zx::Status::PEER_CLOSED.into_raw())
    );
}

#[fuchsia::test]
fn test_cancel_all_failure_quarantines_in_flight() {
    let mut exec = TestExecutor::new_with_fake_time();
    exec.set_fake_time(MonotonicInstant::from_nanos(0));

    let Poll::Ready(mut harness) = exec.run_until_stalled(&mut pin!(MockUsbHarness::new())) else {
        panic!("MockUsbHarness::new stalled");
    };
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_configured(true, fusb_descriptor::UsbSpeed::High)
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_interface(DEFAULT_DATA_INTF.get(), DATA_ALT_ONLINE.get())
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    let Poll::Ready(Some(speed)) = exec.run_until_stalled(&mut pin!(harness.int_rx.next())) else {
        panic!("expected speed notification");
    };
    let Poll::Ready(Some(conn)) = exec.run_until_stalled(&mut pin!(harness.int_rx.next())) else {
        panic!("expected conn notification");
    };

    harness.int_ep_state.lock().fail_cancel_all = Some(zx::Status::IO);
    assert_eq!(
        exec.run_until_stalled(&mut pin!(
            harness.iface_proxy.set_configured(false, fusb_descriptor::UsbSpeed::High)
        ))
        .map(|res| res.expect("fidl")),
        Poll::Ready(Ok(()))
    );
    assert_eq!(exec.run_until_stalled(&mut pin!(harness.driver_scope.cancel())), Poll::Ready(()));
    let mut remaining_vmos: Vec<VmoId> = harness.int_ep_state.lock().vmos.keys().copied().collect();
    remaining_vmos.sort_by_key(|id| id.get());
    assert_eq!(remaining_vmos, vec![speed.vmo_id, conn.vmo_id]);
}

struct StaticMacMetadataHandler {
    persisted: Vec<u8>,
    scope: ScopeHandle,
}

impl fdf_metadata::ServiceHandler for StaticMacMetadataHandler {
    fn metadata(&self, server_end: ServerEnd<fdf_metadata::Metadata>) {
        let persisted = self.persisted.clone();
        let _: CancelableJoinHandle<_> =
            server_end.spawn_on(StaticMacMetadataServer { persisted }, &self.scope);
    }
}

struct StaticMacMetadataServer {
    persisted: Vec<u8>,
}

impl fdf_metadata::MetadataServerHandler for StaticMacMetadataServer {
    async fn get_persisted_metadata(
        &mut self,
        responder: Responder<fdf_metadata::metadata::GetPersistedMetadata>,
    ) {
        responder
            .respond(self.persisted.as_slice())
            .send_immediately()
            .expect("send persisted MAC metadata");
    }
}

struct FakeUsbEnv {
    _mock_scope: Scope,
    base_mac: UnicastAddr<Mac>,
    backend: MockUsbFunctionBackend,
    cfg_rx: UnboundedReceiver<(fusb_function::UsbFunctionInterfaceProxy, String)>,
}

impl FakeUsbEnv {
    fn new(base_mac: Mac) -> Self {
        let base_mac = UnicastAddr::new(base_mac).expect("test MAC must be unicast");
        let mock_scope = Scope::new_with_name("mock-usb-ncm-env");
        let (int_ep_state, _int_rx, _int_ids_rx) = make_mock_ep_state(true);
        let (bulk_out_ep_state, _bulk_out_rx, _bulk_out_ids_rx) = make_mock_ep_state(true);
        let (bulk_in_ep_state, _bulk_in_rx, _bulk_in_ids_rx) = make_mock_ep_state(true);
        let faults = Arc::new(Mutex::new(MockFunctionFaults::default()));
        let (cfg_tx, cfg_rx) = mpsc::unbounded();
        let backend = MockUsbFunctionBackend {
            comm_intf: DEFAULT_COMM_INTF,
            data_intf: DEFAULT_DATA_INTF,
            int_ep_state,
            bulk_out_ep_state,
            bulk_in_ep_state,
            faults,
            cfg_tx,
            ep_scope: mock_scope.to_handle(),
        };
        Self { _mock_scope: mock_scope, base_mac, backend, cfg_rx }
    }

    fn make_harness(&self) -> TestHarness<UsbNcmDriver> {
        let mut service_fs = ServiceFs::new();
        let backend = self.backend.clone();
        let usb_offer = ServiceOffer::<fusb_function::UsbFunctionServiceMarker>::new()
            .add_default_named(
                &mut service_fs,
                "default",
                move |req: fusb_function::UsbFunctionServiceRequest| {
                    let fusb_function::UsbFunctionServiceRequest::Device(stream) = req;
                    spawn_mock_usb_function(stream, backend.clone());
                },
            )
            .build_zircon_offer();

        let persisted = fidl::persist(&fboot_metadata::MacAddressMetadata {
            mac_address: Some(fnet::MacAddress { octets: self.base_mac.bytes() }),
            __source_breaking: fidl::marker::SourceBreaking,
        })
        .expect("persist test MacAddressMetadata");
        let mac_offer = ServiceOffer::<fdf_metadata::Service>::new_with_name(
            <fboot_metadata::MacAddressMetadata as fidl::Serializable>::SERIALIZABLE_NAME,
        )
        .add_default_named_next(
            &mut service_fs,
            "default",
            StaticMacMetadataHandler { persisted, scope: self._mock_scope.to_handle() },
        )
        .build_zircon_offer_next();

        TestHarness::<UsbNcmDriver>::new()
            .set_driver_incoming(service_fs)
            .add_offer(usb_offer)
            .add_offer(mac_offer)
    }

    async fn take_iface_proxy(&mut self) -> fusb_function::UsbFunctionInterfaceProxy {
        let (iface_proxy, _) = self.cfg_rx.next().await.expect("Configure called");
        iface_proxy
    }
}

#[fuchsia::test]
async fn driver_starts_and_stops_cleanly() {
    let mut env = FakeUsbEnv::new(TEST_MAC);
    let mut harness = env.make_harness();
    let started = harness.start_driver().await.expect("start_driver");
    let iface_proxy = env.take_iface_proxy().await;
    configure_and_bring_online(&iface_proxy).await;
    set_data_alt(&iface_proxy, DATA_ALT_OFFLINE).await;
    started.stop_driver().await;
}
