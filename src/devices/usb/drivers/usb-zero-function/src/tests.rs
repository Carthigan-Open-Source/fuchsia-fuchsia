// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use fdf_component::PropertyValue;
use fidl::endpoints::{RequestStream, create_endpoints};
use usb::EndpointNumber;
use usb::descriptors::InterfaceDescriptor;

const TEST_INTERFACE_NUM: InterfaceNumber = InterfaceNumber::new(0);

const TEST_EP_IN_ADDR: EndpointAddress = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());
const TEST_EP_OUT_ADDR: EndpointAddress = EndpointAddress::new_out(EndpointNumber::new(1).unwrap());
const TEST_EP_INTR_IN_ADDR: EndpointAddress =
    EndpointAddress::new_in(EndpointNumber::new(2).unwrap());
const TEST_EP_INTR_OUT_ADDR: EndpointAddress =
    EndpointAddress::new_out(EndpointNumber::new(2).unwrap());

const USB_TYPE_VENDOR_OUT: SetupRequestType = SetupRequestType::new(
    fusb_descriptor::EndpointDirection::Out,
    fusb_descriptor::RequestType::Vendor,
    fusb_descriptor::RequestRecipient::Device,
);
const USB_TYPE_VENDOR_IN: SetupRequestType = SetupRequestType::new(
    fusb_descriptor::EndpointDirection::In,
    fusb_descriptor::RequestType::Vendor,
    fusb_descriptor::RequestRecipient::Device,
);

use futures::channel::mpsc;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, PartialEq)]
enum MockEvent {
    VmoRegistered,
    RequestQueued,
}

#[derive(Default)]
struct MockEndpointState {
    requests: Vec<fusb_request::Request>,
    vmos: HashMap<u64, zx::Vmo>,
}

fn resolve_mock_vmo(info: fusb_endpoint::VmoInfo) -> (u64, zx::Vmo) {
    let id = info.id.expect("VmoInfo missing id");
    let vmo = match (info.vmo, info.size) {
        (Some(supplied), None) => supplied,
        (None, Some(size)) => zx::Vmo::create(size).expect("create vmo"),
        other => {
            panic!("VmoInfo for id {id} must set exactly one of vmo or size: {other:?}")
        }
    };
    (id, vmo)
}

async fn run_mock_endpoint(
    mut stream: fusb_endpoint::EndpointRequestStream,
    state: Arc<Mutex<MockEndpointState>>,
    mut completion_rx: mpsc::UnboundedReceiver<Vec<fusb_endpoint::Completion>>,
    event_tx: mpsc::UnboundedSender<MockEvent>,
    scope: Arc<fasync::Scope>,
) {
    let control_handle = stream.control_handle();

    // Spawn task to handle completions
    let ch = control_handle.clone();
    scope.spawn_local(async move {
        while let Some(completion) = completion_rx.next().await {
            let _ = ch.send_on_completion(completion);
        }
    });

    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                let mut vmos = vec![];
                let mut state_lock = state.lock().unwrap();
                for info in vmo_ids {
                    let (id, vmo) = resolve_mock_vmo(info);
                    let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                    state_lock.vmos.insert(id, vmo);
                    vmos.push(fusb_endpoint::VmoHandle {
                        id: Some(id),
                        vmo: Some(dup),
                        ..Default::default()
                    });
                }
                let _ = responder.send(vmos);
                let _ = event_tx.unbounded_send(MockEvent::VmoRegistered);
            }
            fusb_endpoint::EndpointRequest::QueueRequests { req, control_handle: _ } => {
                let mut state_lock = state.lock().unwrap();
                state_lock.requests.extend(req);
                let _ = event_tx.unbounded_send(MockEvent::RequestQueued);
            }
            fusb_endpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                let mut state_lock = state.lock().unwrap();
                for id in vmo_ids {
                    state_lock.vmos.remove(&id);
                }
                let _ = responder.send(&[], &[]);
            }
            fusb_endpoint::EndpointRequest::CancelAll { responder } => {
                let mut completions: Vec<fusb_endpoint::Completion> = {
                    let mut state_lock = state.lock().unwrap();
                    state_lock
                        .requests
                        .drain(..)
                        .map(|req| fusb_endpoint::Completion {
                            request: Some(req),
                            status: Some(zx::sys::ZX_ERR_CANCELED),
                            transfer_size: Some(0),
                            ..Default::default()
                        })
                        .collect()
                };
                if completions.len() > 1 {
                    // Simulate Dwc3::EpServer::CancelAll completing the active request
                    // and remaining pending requests in two separate OnCompletion batches.
                    let rest = completions.split_off(1);
                    let _ = control_handle.send_on_completion(completions);
                    let _ = control_handle.send_on_completion(rest);
                } else if !completions.is_empty() {
                    let _ = control_handle.send_on_completion(completions);
                }
                let _ = responder.send(Ok(()));
            }
            _ => {}
        }
    }
}

async fn run_mock_function(mut stream: fusb_function::UsbFunctionRequestStream) {
    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            fusb_function::UsbFunctionRequest::ConfigureEndpoint { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::DisableEndpoint { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::EndpointSetStall { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::EndpointClearStall { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::ConnectToEndpoint { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::DisconnectEndpoint { responder, .. } => {
                let _ = responder.send(Ok(()));
            }
            fusb_function::UsbFunctionRequest::Deconfigure { responder } => {
                let _ = responder.send(Ok(()));
            }
            _ => {}
        }
    }
}

fn bulk_eps(
    ep_in: fusb_endpoint::EndpointProxy,
    ep_out: fusb_endpoint::EndpointProxy,
) -> EndpointPair {
    EndpointPair { ep_in, ep_in_addr: TEST_EP_IN_ADDR, ep_out, ep_out_addr: TEST_EP_OUT_ADDR }
}

fn spawn_dummy_intr_eps(scope: &Arc<fasync::Scope>) -> EndpointPair {
    let (ep_intr_in_c, ep_intr_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_intr_out_c, ep_intr_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    scope.spawn_local(run_mock_endpoint(
        ep_intr_in_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_intr_out_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    EndpointPair {
        ep_in: ep_intr_in_c.into_proxy(),
        ep_in_addr: TEST_EP_INTR_IN_ADDR,
        ep_out: ep_intr_out_c.into_proxy(),
        ep_out_addr: TEST_EP_INTR_OUT_ADDR,
    }
}

#[fuchsia::test]
async fn test_loopback() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test"));

    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let ep_in_proxy = ep_in_client.into_proxy();
    let ep_out_proxy = ep_out_client.into_proxy();

    let mut registered_vmo_count = 0;
    let _tasks = run_loopback(
        ep_in_proxy,
        ep_out_proxy,
        &mut registered_vmo_count,
        u64::from(MaxPacketSize::HIGH_SPEED_BULK.max_packet_bytes()),
        Rc::new(RefCell::new(ScatterGatherConfig::default())),
        PipeType::Bulk,
    )
    .await
    .unwrap();
    assert_eq!(registered_vmo_count, LOOPBACK_POOL_DEPTH);

    // Await setup events: ep_out registered (1), ep_in registered (1),
    // and ep_out queued read request (1).
    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));

    // Verify OUT VMO was registered
    let vmo_out = {
        let state = state_out.lock().unwrap();
        state
            .vmos
            .get(&USB_ZERO_OUT_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap()
    };

    // Verify IN VMO was registered and shares the exact same physical VMO (koid)
    let vmo_in = {
        let state = state_in.lock().unwrap();
        state
            .vmos
            .get(&USB_ZERO_IN_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap()
    };
    assert_eq!(vmo_out.koid().unwrap(), vmo_in.koid().unwrap());

    // Verify read request was queued (request 0 maps to USB_ZERO_OUT_VMO_ID)
    let read_req = {
        let mut state = state_out.lock().unwrap();
        state.requests.remove(0)
    };

    // Fill VMO with some data
    let test_data = vec![1, 2, 3, 4, 5];
    vmo_out.write(&test_data, 0).unwrap();

    // Complete read
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(test_data.len() as u64),
            ..Default::default()
        }])
        .unwrap();

    // Wait for loopback to process and queue write request on ep_in
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));

    // Verify write request was queued on ep_in
    let write_req = {
        let mut state = state_in.lock().unwrap();
        state.requests.pop().unwrap()
    };

    // Complete write
    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(write_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(test_data.len() as u64),
            ..Default::default()
        }])
        .unwrap();

    // Verify data in VMO IN
    let mut read_back = vec![0; test_data.len()];
    vmo_in.read(&mut read_back, 0).unwrap();
    assert_eq!(read_back, test_data);

    // Verify Zero-Length Packet (ZLP) through loopback
    let zlp_read_req = {
        let mut state = state_out.lock().unwrap();
        state.requests.remove(0)
    };
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(zlp_read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    let zlp_write_req = {
        let mut state = state_in.lock().unwrap();
        let req = state.requests.pop().unwrap();
        assert_eq!(req.data.as_deref(), Some(&[][..]));
        req
    };
    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(zlp_write_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
}

#[fuchsia::test]
async fn test_vendor_requests() {
    let (iface_client, iface_server) =
        create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_client, func_server) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_client, _ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, _ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let scope = Arc::new(fasync::Scope::new_with_name("test_vendor"));
    scope.spawn_local(run_mock_function(func_server.into_stream()));
    let func_client_proxy = func_client.into_proxy();
    let ep_in_proxy = ep_in_client.into_proxy();
    let ep_out_proxy = ep_out_client.into_proxy();
    let intr_eps = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        let mut zero_function = UsbZeroFunctionDevice::new(
            func_client_proxy,
            bulk_eps(ep_in_proxy, ep_out_proxy),
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::SourceSink,
        );
        zero_function.handle_requests(iface_server.into_stream()).await;
    });

    let proxy = iface_client.into_proxy();

    // Test VendorRequest::SetStall (0x50)
    let setup_set_stall = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_set_stall, &[]).await.unwrap();
    assert_eq!(res, Ok(vec![]));

    // Test VendorRequest::SetStall with invalid w_value (> 0xFF)
    let setup_invalid_w_value = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 0x100,
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_invalid_w_value, &[]).await.unwrap();
    assert_eq!(res, Err(Status::INVALID_ARGS.into_raw()));

    // Test VendorRequest::SetStall with invalid direction bit (0xC0)
    let setup_invalid_dir = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_invalid_dir, &[]).await.unwrap();
    assert_eq!(res, Err(Status::INVALID_ARGS.into_raw()));

    // Test VendorRequest::ClearStall (0x51)
    let setup_clear_stall = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ClearStall as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_clear_stall, &[]).await.unwrap();
    assert_eq!(res, Ok(vec![]));

    // Test VendorRequest::ConfigureEndpoint (0x52)
    let setup_config_ep = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureEndpoint as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_config_ep, &[]).await.unwrap();
    assert_eq!(res, Ok(vec![]));

    // Test VendorRequest::DisableEndpoint (0x53)
    let setup_disable_ep = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::DisableEndpoint as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_disable_ep, &[]).await.unwrap();
    assert_eq!(res, Ok(vec![]));

    // Test VendorRequest::ConnectEndpoint (0x54)
    let setup_connect_ep = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConnectEndpoint as u8,
        w_value: u16::from(TEST_EP_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    let res = proxy.control(&setup_connect_ep, &[]).await.unwrap();
    assert_eq!(res, Ok(vec![]));

    // Test VendorRequest::Deconfigure (0x55)
    let setup_deconfig = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::Deconfigure as u8,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    let res_deconfig = proxy.control(&setup_deconfig, &[]).await.unwrap();
    assert_eq!(res_deconfig, Ok(vec![]));

    // Test VendorRequest::WritePayload (0x56 - valid data)
    let setup_write = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::WritePayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: USB_ZERO_WRITE_PAYLOAD.len() as u16,
    };
    let res_out = proxy.control(&setup_write, USB_ZERO_WRITE_PAYLOAD).await.unwrap();
    assert_eq!(res_out, Ok(vec![]));

    // Test VendorRequest::WritePayload (0x56 - invalid payload content)
    let res_err =
        proxy.control(&setup_write, &vec![0; USB_ZERO_WRITE_PAYLOAD.len()]).await.unwrap();
    assert_eq!(res_err, Err(Status::INVALID_ARGS.into_raw()));

    // Test VendorRequest::WritePayload (0x56 - w_length mismatch)
    let setup_write_mismatch = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::WritePayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: (USB_ZERO_WRITE_PAYLOAD.len() + 1) as u16,
    };
    let res_mismatch = proxy.control(&setup_write_mismatch, USB_ZERO_WRITE_PAYLOAD).await.unwrap();
    assert_eq!(res_mismatch, Err(Status::INVALID_ARGS.into_raw()));

    // Test VendorRequest::ReadPayload (0x57 - valid)
    let setup_read = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::ReadPayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: USB_ZERO_READ_PAYLOAD.len() as u16,
    };
    let res = proxy.control(&setup_read, &[]).await.unwrap();
    assert_eq!(res, Ok(USB_ZERO_READ_PAYLOAD.to_vec()));

    // Test VendorRequest::ReadPayload (0x57 - invalid non-empty write payload)
    let res_read_nonempty = proxy.control(&setup_read, &[0x01]).await.unwrap();
    assert_eq!(res_read_nonempty, Err(Status::INVALID_ARGS.into_raw()));

    // Test VendorRequest::SetTestMode (0x58 - rejected for now, mode is fixed per configuration)
    let setup_set_mode_loopback = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetTestMode as u8,
        w_value: TestMode::Loopback as u16,
        w_index: 0,
        w_length: 0,
    };
    let res_set_mode = proxy.control(&setup_set_mode_loopback, &[]).await.unwrap();
    assert_eq!(res_set_mode, Err(Status::NOT_SUPPORTED.into_raw()));

    // Test VendorRequest::ControlLoopbackOut (0x5b) and ControlLoopbackIn (0x5c)
    let payload = vec![1, 2, 3, 4, 5];
    let setup_control_loopback_out = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ControlLoopbackOut as u8,
        w_value: 0,
        w_index: 0,
        w_length: payload.len() as u16,
    };
    let res_cl_out = proxy.control(&setup_control_loopback_out, &payload).await.unwrap();
    assert_eq!(res_cl_out, Ok(vec![]));

    let setup_control_loopback_in = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::ControlLoopbackIn as u8,
        w_value: 0,
        w_index: 0,
        w_length: payload.len() as u16,
    };
    let res_cl_in = proxy.control(&setup_control_loopback_in, &[]).await.unwrap();
    assert_eq!(res_cl_in, Ok(payload));

    // Test VendorRequest::GetTestMode (0x59)
    let setup_get_test_mode = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::GetTestMode as u8,
        w_value: 0,
        w_index: 0,
        w_length: 1,
    };
    let res_get_mode = proxy.control(&setup_get_test_mode, &[]).await.unwrap();
    assert_eq!(res_get_mode, Ok(vec![TestMode::default() as u8]));

    // Test invalid vendor request (opcode 0x00 with bm_request_type = 0x40)
    let setup_invalid_vendor = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: 0x00,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    let res_invalid_vendor = proxy.control(&setup_invalid_vendor, &[]).await.unwrap();
    assert_eq!(res_invalid_vendor, Err(Status::NOT_SUPPORTED.into_raw()));

    // Test unsupported request
    let setup_unsupported = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: 0xff,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    let res_unsupported = proxy.control(&setup_unsupported, &[]).await.unwrap();
    assert_eq!(res_unsupported, Err(Status::NOT_SUPPORTED.into_raw()));
}

#[fuchsia::test]
async fn test_source_sink() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_tx, mut event_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_ss"));

    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_tx.clone(),
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_tx,
        scope.clone(),
    ));

    let ep_in_proxy = ep_in_client.into_proxy();
    let ep_out_proxy = ep_out_client.into_proxy();

    let mut registered_vmo_count = 0;
    let _tasks =
        run_source_sink(ep_in_proxy, ep_out_proxy, &mut registered_vmo_count, PipeType::Bulk)
            .await
            .unwrap();

    // Await setup events: ep_out registered (1), ep_in registered (1),
    // ep_out queued initial request (1), ep_in queued initial request (1)
    for _ in 0..4 {
        let _ = event_rx.next().await;
    }

    // Verify OUT VMO was registered
    let read_req = {
        let mut state = state_out.lock().unwrap();
        assert!(state.vmos.contains_key(&USB_ZERO_OUT_VMO_ID.get()));
        state.requests.pop().unwrap()
    };

    // Verify IN VMO was registered
    let write_req = {
        let mut state = state_in.lock().unwrap();
        assert!(state.vmos.contains_key(&USB_ZERO_IN_VMO_ID.get()));
        state.requests.pop().unwrap()
    };

    // Send mock completion on OUT to assert read loop re-queues
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();

    let event = event_rx.next().await;
    assert_eq!(event, Some(MockEvent::RequestQueued));
    {
        let state = state_out.lock().unwrap();
        assert_eq!(state.requests.len(), QUEUE_DEPTH);
    }

    // Send mock completion on IN to assert write loop re-queues
    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(write_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(512),
            ..Default::default()
        }])
        .unwrap();

    let event = event_rx.next().await;
    assert_eq!(event, Some(MockEvent::RequestQueued));
    {
        let state = state_in.lock().unwrap();
        assert_eq!(state.requests.len(), QUEUE_DEPTH);
    }
}

#[fuchsia::test]
async fn test_set_configured_source_sink_queues_full_vmo_requests() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in = Arc::new(Mutex::new(MockEndpointState::default()));
    let state_out = Arc::new(Mutex::new(MockEndpointState::default()));
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_ss_request_size"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        ep_in_s.into_stream(),
        state_in.clone(),
        mpsc::unbounded().1,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_s.into_stream(),
        state_out.clone(),
        mpsc::unbounded().1,
        event_out_tx,
        scope.clone(),
    ));

    let f_p = func_c.into_proxy();
    let ep_i = ep_in_c.into_proxy();
    let ep_o = ep_out_c.into_proxy();
    let intr_eps = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_eps(ep_i, ep_o),
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::SourceSink,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(), Ok(()));

    // Each endpoint registers its VMOs, then queues its initial batch of requests.
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    // Both directions queue whole-VMO requests rather than one max-size
    // packet (512 bytes at high speed) per request.
    for state in [&state_in, &state_out] {
        let state = state.lock().unwrap();
        assert_eq!(state.requests.len(), QUEUE_DEPTH);
        for req in &state.requests {
            assert_eq!(req.data.as_ref().unwrap()[0].size, Some(DEFAULT_VMO_SIZE));
        }
    }
}

#[fuchsia::test]
async fn test_endpoint_stall_state() {
    let (func_client, func_server) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_client, _ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, _ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_stall"));
    scope.spawn_local(run_mock_function(func_server.into_stream()));

    let mut device = UsbZeroFunctionDevice::new(
        func_client.into_proxy(),
        bulk_eps(ep_in_client.into_proxy(), ep_out_client.into_proxy()),
        Some(spawn_dummy_intr_eps(&scope)),
        TEST_INTERFACE_NUM,
        TestMode::SourceSink,
    );

    // Initial state: no stalled endpoints
    assert!(device.stalled_endpoints.is_empty());

    let ep0_out = EndpointAddress::new_out(EndpointNumber::CONTROL);
    let ep0_in = EndpointAddress::new_in(EndpointNumber::CONTROL);

    // Stall IN endpoint
    device.set_endpoint_stall(TEST_EP_IN_ADDR).await.unwrap();
    assert!(device.stalled_endpoints.contains(&TEST_EP_IN_ADDR));
    assert_eq!(device.stalled_endpoints.len(), 1);

    // Stall OUT endpoint
    device.set_endpoint_stall(TEST_EP_OUT_ADDR).await.unwrap();
    assert!(device.stalled_endpoints.contains(&TEST_EP_IN_ADDR));
    assert!(device.stalled_endpoints.contains(&TEST_EP_OUT_ADDR));
    assert_eq!(device.stalled_endpoints.len(), 2);

    // Stall EP0 (invalid)
    assert_eq!(device.set_endpoint_stall(ep0_out).await, Err(Status::INVALID_ARGS));
    assert_eq!(device.set_endpoint_stall(ep0_in).await, Err(Status::INVALID_ARGS));

    // Clear IN endpoint stall
    device.clear_endpoint_stall(TEST_EP_IN_ADDR).await.unwrap();
    assert!(!device.stalled_endpoints.contains(&TEST_EP_IN_ADDR));
    assert!(device.stalled_endpoints.contains(&TEST_EP_OUT_ADDR));
    assert_eq!(device.stalled_endpoints.len(), 1);

    // Clear EP0 stall (should be no-op and succeed)
    device.clear_endpoint_stall(ep0_out).await.unwrap();
    device.clear_endpoint_stall(ep0_in).await.unwrap();
    assert!(device.stalled_endpoints.contains(&TEST_EP_OUT_ADDR));
    assert_eq!(device.stalled_endpoints.len(), 1);

    // Clear OUT endpoint stall
    device.clear_endpoint_stall(TEST_EP_OUT_ADDR).await.unwrap();
    assert!(device.stalled_endpoints.is_empty());
}

#[fuchsia::test]
async fn test_standard_endpoint_halt() {
    let in_ep = u16::from(TEST_EP_IN_ADDR.get());
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, _) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, _) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_halt"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    let mut dev = UsbZeroFunctionDevice::new(
        func_c.into_proxy(),
        bulk_eps(ep_in_c.into_proxy(), ep_out_c.into_proxy()),
        Some(spawn_dummy_intr_eps(&scope)),
        TEST_INTERFACE_NUM, // interface_num
        TestMode::SourceSink,
    );

    // EP0 (Control Endpoint) stall management is handled by hardware / driver stack
    // and cannot be stalled via this vendor request. Return INVALID_ARGS for EP0.
    let ep0 = EndpointAddress::new_out(EndpointNumber::CONTROL);
    assert_eq!(dev.set_endpoint_stall(ep0).await, Err(Status::INVALID_ARGS));
    // Clearing stall on EP0 is a no-op because EP0 stall status automatically resets upon the next setup packet.
    assert_eq!(dev.clear_endpoint_stall(ep0).await, Ok(()));

    scope.spawn_local(async move {
        dev.handle_requests(iface_s.into_stream()).await;
    });

    let proxy = iface_c.into_proxy();
    macro_rules! control {
        ($setup:expr) => {
            proxy.control(&$setup, &[]).await.unwrap()
        };
    }

    let get_status = |bm, idx| fusb_descriptor::UsbSetup {
        bm_request_type: bm,
        b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
        w_value: 0,
        w_index: idx,
        w_length: 2,
    };
    let set_halt = |bm, val, idx| fusb_descriptor::UsbSetup {
        bm_request_type: bm,
        b_request: fusb_descriptor::StandardRequest::SetFeature.into_primitive(),
        w_value: val,
        w_index: idx,
        w_length: 0,
    };
    let clear_halt = |bm, val, idx| fusb_descriptor::UsbSetup {
        bm_request_type: bm,
        b_request: fusb_descriptor::StandardRequest::ClearFeature.into_primitive(),
        w_value: val,
        w_index: idx,
        w_length: 0,
    };

    // GET_STATUS on device (0), interface (0), and unhalted endpoint (0)
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_DEVICE_REQUEST_IN, 0)),
        Ok(vec![0, 0])
    );
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_INTERFACE_REQUEST_IN, 0)),
        Ok(vec![0, 0])
    );
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_INTERFACE_REQUEST_IN, 1)),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN, in_ep)),
        Ok(vec![0, 0])
    );

    // SET_FEATURE(ENDPOINT_HALT) -> GET_STATUS (1)
    assert_eq!(
        control!(set_halt(
            fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
            fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            in_ep
        )),
        Ok(vec![])
    );
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN, in_ep)),
        Ok(vec![1, 0])
    );

    // CLEAR_FEATURE(ENDPOINT_HALT) -> GET_STATUS (0)
    assert_eq!(
        control!(clear_halt(
            fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
            fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            in_ep
        )),
        Ok(vec![])
    );
    assert_eq!(
        control!(get_status(fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN, in_ep)),
        Ok(vec![0, 0])
    );

    // Negative validations: invalid feature, recipient, endpoint address, direction
    assert_eq!(
        control!(set_halt(fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT, 1, in_ep)),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
    assert_eq!(
        control!(set_halt(
            fusb_descriptor::STANDARD_DEVICE_REQUEST_OUT,
            fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            in_ep
        )),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
    assert_eq!(
        control!(set_halt(
            fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
            fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            99
        )),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
    assert_eq!(
        control!(set_halt(
            fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN,
            fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            in_ep
        )),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
}

fn parent_property<'a>(key: &'a str, value: impl Into<PropertyValue>) -> ParentProperty<'a> {
    ParentProperty { parent: "default", key, value: value.into() }
}

#[fuchsia::test]
fn test_get_usb_protocol_parsing() {
    assert_eq!(get_usb_protocol([parent_property(bind_fuchsia_usb::PROTOCOL, 1u32)]), Some(1));
    assert_eq!(get_usb_protocol([parent_property(bind_fuchsia_usb::PROTOCOL, 2u32)]), Some(2));
    assert_eq!(get_usb_protocol([]), None);
}

#[fuchsia::test]
async fn test_loopback_mode_and_set_interface() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let scope = Arc::new(fasync::Scope::new_with_name("test_loopback_mode"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        ep_in_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));

    let (f_p, ep_i, ep_o) = (func_c.into_proxy(), ep_in_c.into_proxy(), ep_out_c.into_proxy());
    let intr_eps = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_eps(ep_i, ep_o),
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::Loopback,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();
    let setup = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_IN,
        b_request: fusb_descriptor::StandardRequest::GetInterface.into_primitive(),
        w_value: 0,
        w_index: 0,
        w_length: 1,
    };

    // GetInterface returns alt 0
    assert_eq!(proxy.control(&setup, &[]).await.unwrap(), Ok(vec![0x00]));

    // FIDL SetInterface(0, 0) succeeds
    assert_eq!(proxy.set_interface(0, 0).await.unwrap(), Ok(()));
    assert_eq!(proxy.control(&setup, &[]).await.unwrap(), Ok(vec![0x00]));

    // FIDL SetInterface(0, 1) fails (only alt 0 is supported)
    assert_eq!(proxy.set_interface(0, 1).await.unwrap(), Err(Status::NOT_SUPPORTED.into_raw()));

    // Configure device
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(), Ok(()));
    assert_eq!(proxy.control(&setup, &[]).await.unwrap(), Ok(vec![0x00]));

    // SetInterface(0, 0) while configured succeeds and resets endpoints
    assert_eq!(proxy.set_interface(0, 0).await.unwrap(), Ok(()));
    assert_eq!(proxy.control(&setup, &[]).await.unwrap(), Ok(vec![0x00]));

    // SetInterface(0, 1) while configured fails
    assert_eq!(proxy.set_interface(0, 1).await.unwrap(), Err(Status::NOT_SUPPORTED.into_raw()));

    // Test Chapter 9 SET_INTERFACE control request (alt 0 succeeds)
    let setup_set_interface_0 = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetInterface.into_primitive(),
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(proxy.control(&setup_set_interface_0, &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(proxy.control(&setup, &[]).await.unwrap(), Ok(vec![0x00]));

    // USB 2.0 §9.4.10: SET_INTERFACE resets halt state on all interface endpoints
    let set_halt = |ep_addr: EndpointAddress| fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetFeature.into_primitive(),
        w_value: fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
        w_index: u16::from(ep_addr.get()),
        w_length: 0,
    };
    let get_ep_status = |ep_addr: EndpointAddress| fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN,
        b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
        w_value: 0,
        w_index: u16::from(ep_addr.get()),
        w_length: 2,
    };

    // Stall endpoints and verify stalled
    assert_eq!(proxy.control(&set_halt(TEST_EP_IN_ADDR), &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(proxy.control(&set_halt(TEST_EP_OUT_ADDR), &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_IN_ADDR), &[]).await.unwrap(),
        Ok(vec![0x01, 0x00])
    );
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_OUT_ADDR), &[]).await.unwrap(),
        Ok(vec![0x01, 0x00])
    );

    // Chapter 9 SET_INTERFACE(0, 0) resets halt state on all interface endpoints
    assert_eq!(proxy.control(&setup_set_interface_0, &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_IN_ADDR), &[]).await.unwrap(),
        Ok(vec![0x00, 0x00])
    );
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_OUT_ADDR), &[]).await.unwrap(),
        Ok(vec![0x00, 0x00])
    );

    // Re-stall and verify FIDL SetInterface(0, 0) also resets halt state
    assert_eq!(proxy.control(&set_halt(TEST_EP_IN_ADDR), &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(proxy.control(&set_halt(TEST_EP_OUT_ADDR), &[]).await.unwrap(), Ok(vec![]));
    assert_eq!(proxy.set_interface(0, 0).await.unwrap(), Ok(()));
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_IN_ADDR), &[]).await.unwrap(),
        Ok(vec![0x00, 0x00])
    );
    assert_eq!(
        proxy.control(&get_ep_status(TEST_EP_OUT_ADDR), &[]).await.unwrap(),
        Ok(vec![0x00, 0x00])
    );

    // Test Chapter 9 SET_INTERFACE control request (alt 1 fails)
    let setup_set_interface_1 = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetInterface.into_primitive(),
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_set_interface_1, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // Verify integer truncation protection (> 255 does not truncate to 0)
    let setup_trunc_val = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetInterface.into_primitive(),
        w_value: 0x0100, // 256
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_trunc_val, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    let setup_trunc_idx = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetInterface.into_primitive(),
        w_value: 0,
        w_index: 0x0100, // 256
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_trunc_idx, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // Test VendorRequest::SetTestMode is rejected
    let setup_set_mode = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetTestMode as u8,
        w_value: TestMode::SourceSink as u16,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_set_mode, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // Test VendorRequest::GetTestMode returns Loopback
    let setup_get_mode = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::GetTestMode as u8,
        w_value: 0,
        w_index: 0,
        w_length: 1,
    };
    assert_eq!(
        proxy.control(&setup_get_mode, &[]).await.unwrap(),
        Ok(vec![TestMode::Loopback as u8])
    );
}

#[fuchsia::test]
async fn test_source_sink_disconnect_terminates_pumps() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_ss_disconnect"));

    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let ep_in_proxy = ep_in_client.into_proxy();
    let ep_out_proxy = ep_out_client.into_proxy();

    let mut registered_vmo_count = 0;
    let (sink_task, source_task) =
        run_source_sink(ep_in_proxy, ep_out_proxy, &mut registered_vmo_count, PipeType::Bulk)
            .await
            .unwrap();

    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));

    let out_req = state_out.lock().unwrap().requests.pop().unwrap();
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(out_req),
            status: Some(zx::sys::ZX_ERR_IO_NOT_PRESENT),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    sink_task.await;
    assert_eq!(state_out.lock().unwrap().requests.len(), QUEUE_DEPTH - 1);

    let in_req = state_in.lock().unwrap().requests.pop().unwrap();
    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(in_req),
            status: Some(zx::sys::ZX_ERR_IO_NOT_PRESENT),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    source_task.await;
    assert_eq!(state_in.lock().unwrap().requests.len(), QUEUE_DEPTH - 1);
}

#[fuchsia::test]
async fn test_loopback_cancellation() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_loopback_cancellation"));

    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let ep_in_proxy = ep_in_client.into_proxy();
    let ep_out_proxy = ep_out_client.into_proxy();

    let mut registered_vmo_count = 0;
    let (loopback_task, _requeue_rx, _replenish_tx) = run_loopback(
        ep_in_proxy,
        ep_out_proxy,
        &mut registered_vmo_count,
        u64::from(MaxPacketSize::HIGH_SPEED_BULK.max_packet_bytes()),
        Rc::new(RefCell::new(ScatterGatherConfig::default())),
        PipeType::Bulk,
    )
    .await
    .unwrap();

    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));

    // Verify cancellation in a mixed batch on OUT endpoint
    let (canceled_out_req, valid_out_req) = {
        let mut state = state_out.lock().unwrap();
        let c_req = state.requests.pop().unwrap();
        let v_req = state.requests.pop().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 2);
        (c_req, v_req)
    };

    comp_out_tx
        .unbounded_send(vec![
            fusb_endpoint::Completion {
                request: Some(canceled_out_req),
                status: Some(zx::sys::ZX_ERR_CANCELED),
                transfer_size: Some(0),
                ..Default::default()
            },
            fusb_endpoint::Completion {
                request: Some(valid_out_req),
                status: Some(zx::sys::ZX_OK),
                transfer_size: Some(0),
                ..Default::default()
            },
        ])
        .unwrap();

    let event = event_out_rx.next().await;
    assert_eq!(event, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let state = state_out.lock().unwrap();
        // Canceled transfer dropped; only valid transfer re-queued.
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 1);
    }

    // Verify IO_REFUSED re-queues buffer to maintain ring depth (endpoint halt / abort)
    let io_refused_out_req = {
        let mut state = state_out.lock().unwrap();
        let req = state.requests.pop().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 2);
        req
    };
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(io_refused_out_req),
            status: Some(zx::sys::ZX_ERR_IO_REFUSED),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();

    let event = event_out_rx.next().await;
    assert_eq!(event, Some(MockEvent::RequestQueued));
    {
        let state = state_out.lock().unwrap();
        // IO_REFUSED transfer re-queued to maintain ring depth.
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 1);
    }

    // Drain free_slots to empty and starve ep_out by 1 slot, then verify ep_in IO_REFUSED
    // recycles the slot back onto ep_out.
    // Current state: target_out_depth = LOOPBACK_OUT_DEPTH - 1 (15), in_flight_out = 15,
    // in_flight_in = 1 (ZLP from mixed batch above), free_slots = LOOPBACK_OUT_DEPTH (16).
    let first_batch: Vec<_> = {
        let mut state = state_out.lock().unwrap();
        state.requests.drain(..).collect()
    };
    assert_eq!(first_batch.len(), LOOPBACK_OUT_DEPTH - 1);
    comp_out_tx
        .unbounded_send(
            first_batch
                .into_iter()
                .map(|req| fusb_endpoint::Completion {
                    request: Some(req),
                    status: Some(zx::sys::ZX_OK),
                    transfer_size: Some(16),
                    ..Default::default()
                })
                .collect(),
        )
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    // 1 free slot remains; completing 2 more OUT requests consumes it and drops ep_out depth by 1.
    let second_batch: Vec<_> = {
        let mut state = state_out.lock().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 1);
        vec![state.requests.pop().unwrap(), state.requests.pop().unwrap()]
    };
    comp_out_tx
        .unbounded_send(
            second_batch
                .into_iter()
                .map(|req| fusb_endpoint::Completion {
                    request: Some(req),
                    status: Some(zx::sys::ZX_OK),
                    transfer_size: Some(16),
                    ..Default::default()
                })
                .collect(),
        )
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(state_out.lock().unwrap().requests.len(), LOOPBACK_OUT_DEPTH - 2);

    // Complete one in-flight ep_in request with IO_REFUSED; the slot should be recycled onto ep_out.
    let io_refused_in_req = state_in.lock().unwrap().requests.pop().unwrap();
    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(io_refused_in_req),
            status: Some(zx::sys::ZX_ERR_IO_REFUSED),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(state_out.lock().unwrap().requests.len(), LOOPBACK_OUT_DEPTH - 1);

    // Verify ep_out IO_NOT_PRESENT terminates loopback_task without re-queuing (disconnect)
    let io_not_present_out_req = {
        let mut state = state_out.lock().unwrap();
        let req = state.requests.pop().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 2);
        req
    };
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(io_not_present_out_req),
            status: Some(zx::sys::ZX_ERR_IO_NOT_PRESENT),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();

    loopback_task.await;
    {
        let state = state_out.lock().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH - 2);
    }

    // Verify ep_in IO_NOT_PRESENT also terminates loopback_task when polling ep_in completions.
    let (ep_in_client2, ep_in_server2) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client2, ep_out_server2) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let state_in2 =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out2 =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let (comp_in_tx2, comp_in_rx2) = mpsc::unbounded();
    let (comp_out_tx2, comp_out_rx2) = mpsc::unbounded();
    let (event_in_tx2, mut event_in_rx2) = mpsc::unbounded();
    let (event_out_tx2, mut event_out_rx2) = mpsc::unbounded();

    scope.spawn_local(run_mock_endpoint(
        ep_in_server2.into_stream(),
        state_in2.clone(),
        comp_in_rx2,
        event_in_tx2,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server2.into_stream(),
        state_out2.clone(),
        comp_out_rx2,
        event_out_tx2,
        scope.clone(),
    ));

    let mut registered_vmo_count2 = 0;
    let (loopback_task2, _requeue_rx2, _replenish_tx2) = run_loopback(
        ep_in_client2.into_proxy(),
        ep_out_client2.into_proxy(),
        &mut registered_vmo_count2,
        u64::from(MaxPacketSize::HIGH_SPEED_BULK.max_packet_bytes()),
        Rc::new(RefCell::new(ScatterGatherConfig::default())),
        PipeType::Bulk,
    )
    .await
    .unwrap();
    assert_eq!(event_out_rx2.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx2.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx2.next().await, Some(MockEvent::VmoRegistered));

    // Drain all spare free_slots so loopback_task2 actively polls ep_in completions.
    let out_reqs2: Vec<_> = state_out2.lock().unwrap().requests.drain(..).collect();
    assert_eq!(out_reqs2.len(), LOOPBACK_OUT_DEPTH);
    comp_out_tx2
        .unbounded_send(
            out_reqs2
                .into_iter()
                .map(|req| fusb_endpoint::Completion {
                    request: Some(req),
                    status: Some(zx::sys::ZX_OK),
                    transfer_size: Some(16),
                    ..Default::default()
                })
                .collect(),
        )
        .unwrap();
    assert_eq!(event_in_rx2.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx2.next().await, Some(MockEvent::RequestQueued));

    let io_not_present_in_req = state_in2.lock().unwrap().requests.pop().unwrap();
    comp_in_tx2
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(io_not_present_in_req),
            status: Some(zx::sys::ZX_ERR_IO_NOT_PRESENT),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    loopback_task2.await;
}

#[fuchsia::test]
async fn test_transfer_size_exceeds_vmo_size() {
    let (ep_in_client, _ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, _ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let mut registered_vmo_count = 0;
    let res = run_loopback(
        ep_in_client.into_proxy(),
        ep_out_client.into_proxy(),
        &mut registered_vmo_count,
        DEFAULT_VMO_SIZE + 1,
        Rc::new(RefCell::new(ScatterGatherConfig::default())),
        PipeType::Bulk,
    )
    .await;
    assert_eq!(res.err(), Some(Status::INVALID_ARGS));
}

#[fuchsia::test]
async fn test_register_vmos_out_of_order_and_mismatch() {
    let (ep_client, ep_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let mut ep_stream = ep_server.into_stream();
    let scope = Arc::new(fasync::Scope::new());
    let s = scope.clone();
    s.spawn_local(async move {
        while let Ok(Some(req)) = ep_stream.try_next().await {
            match req {
                fusb_endpoint::EndpointRequest::UnregisterVmos { responder, .. } => {
                    let _ = responder.send(&[], &[]);
                }
                fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                    // Return VMOs in reverse order to test sorting
                    let mut vmos = vec![];
                    for info in vmo_ids.into_iter().rev() {
                        let id = info.id.unwrap();
                        let size = info.size.unwrap();
                        let vmo = zx::Vmo::create(size).unwrap();
                        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                        vmos.push(fusb_endpoint::VmoHandle {
                            id: Some(id),
                            vmo: Some(dup),
                            ..Default::default()
                        });
                    }
                    let _ = responder.send(vmos);
                }
                _ => {}
            }
        }
    });

    let ep_proxy = ep_client.into_proxy();
    let vmos = register_vmos(&ep_proxy, VmoId::new(100), 4, 4096)
        .await
        .expect("register_vmos should sort");
    assert_eq!(vmos.len(), 4);

    // Test mismatched ID
    let (ep_client2, ep_server2) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let mut ep_stream2 = ep_server2.into_stream();
    let s2 = scope.clone();
    s2.spawn_local(async move {
        while let Ok(Some(req)) = ep_stream2.try_next().await {
            match req {
                fusb_endpoint::EndpointRequest::UnregisterVmos { responder, .. } => {
                    let _ = responder.send(&[], &[]);
                }
                fusb_endpoint::EndpointRequest::RegisterVmos { responder, .. } => {
                    let vmo = zx::Vmo::create(4096).unwrap();
                    let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                    let vmos = vec![fusb_endpoint::VmoHandle {
                        id: Some(999), // Mismatched! Expected 100
                        vmo: Some(dup),
                        ..Default::default()
                    }];
                    let _ = responder.send(vmos);
                }
                _ => {}
            }
        }
    });

    let ep_proxy2 = ep_client2.into_proxy();
    let res = register_vmos(&ep_proxy2, VmoId::new(100), 1, 4096).await;
    assert_eq!(res.err(), Some(Status::INTERNAL));
}

#[fuchsia::test]
fn test_test_mode_try_from() {
    assert_eq!(TestMode::try_from(0), Ok(TestMode::SourceSink));
    assert_eq!(TestMode::try_from(1), Ok(TestMode::Loopback));
    assert_eq!(TestMode::try_from(2), Err(Status::INVALID_ARGS));
    assert_eq!(TestMode::try_from(255), Err(Status::INVALID_ARGS));
}

#[fuchsia::test]
fn test_control_request_parsing_and_types() {
    let type_standard = SetupRequestType::new(
        fusb_descriptor::EndpointDirection::Out,
        fusb_descriptor::RequestType::Standard,
        fusb_descriptor::RequestRecipient::Device,
    );
    let type_vendor = SetupRequestType::new(
        fusb_descriptor::EndpointDirection::Out,
        fusb_descriptor::RequestType::Vendor,
        fusb_descriptor::RequestRecipient::Device,
    );
    assert_eq!(
        ControlRequest::parse(
            type_standard,
            fusb_descriptor::StandardRequest::GetStatus.into_primitive()
        ),
        Ok(ControlRequest::Standard(fusb_descriptor::StandardRequest::GetStatus))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::SetStall as u8),
        Ok(ControlRequest::Vendor(VendorRequest::SetStall))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ClearStall as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ClearStall))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ConfigureEndpoint as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ConfigureEndpoint))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::DisableEndpoint as u8),
        Ok(ControlRequest::Vendor(VendorRequest::DisableEndpoint))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ConnectEndpoint as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ConnectEndpoint))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::Deconfigure as u8),
        Ok(ControlRequest::Vendor(VendorRequest::Deconfigure))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::WritePayload as u8),
        Ok(ControlRequest::Vendor(VendorRequest::WritePayload))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ReadPayload as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ReadPayload))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::SetTestMode as u8),
        Ok(ControlRequest::Vendor(VendorRequest::SetTestMode))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::GetTestMode as u8),
        Ok(ControlRequest::Vendor(VendorRequest::GetTestMode))
    );
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ControlLoopbackOut as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ControlLoopbackOut))
    );
    assert_eq!(VendorRequest::ControlLoopbackOut as u8, 0x5b);
    assert_eq!(
        ControlRequest::parse(type_vendor, VendorRequest::ControlLoopbackIn as u8),
        Ok(ControlRequest::Vendor(VendorRequest::ControlLoopbackIn))
    );
    assert_eq!(VendorRequest::ControlLoopbackIn as u8, 0x5c);
    assert_eq!(ControlRequest::parse(type_vendor, 0x99), Err(Status::NOT_SUPPORTED));
    assert_eq!(
        ControlRequest::parse(SetupRequestType::from_raw(0x20), 0),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        ControlRequest::parse(SetupRequestType::from_raw(0x60), 0),
        Err(Status::NOT_SUPPORTED)
    );
}

#[fuchsia::test]
fn test_get_usb_protocol_non_int_and_unknown_properties() {
    assert_eq!(
        get_usb_protocol([
            parent_property(bind_fuchsia_usb::PROTOCOL, "not_an_int"),
            parent_property("some.other.key", 42u32),
        ]),
        None
    );
}

#[fuchsia::test]
fn test_max_packet_size_for_speed_all_speeds() {
    assert_eq!(
        PipeType::Bulk.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Full),
        MaxPacketSize::FULL_SPEED_BULK
    );
    assert_eq!(
        PipeType::Bulk.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::High),
        MaxPacketSize::HIGH_SPEED_BULK
    );
    assert_eq!(
        PipeType::Bulk.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Super),
        MaxPacketSize::SUPER_SPEED_BULK
    );
    assert_eq!(
        PipeType::Bulk.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::EnhancedSuper),
        MaxPacketSize::SUPER_SPEED_BULK
    );
    assert_eq!(
        PipeType::Bulk.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Low),
        MaxPacketSize::HIGH_SPEED_BULK
    );
}

#[fuchsia::test]
fn test_validate_vendor_out_request_errors() {
    let setup_in = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(validate_vendor_out_request(&setup_in, &[]), Err(Status::INVALID_ARGS));

    let setup_nonzero_len = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 1,
        w_index: 0,
        w_length: 2,
    };
    assert_eq!(validate_vendor_out_request(&setup_nonzero_len, &[]), Err(Status::INVALID_ARGS));

    let setup_out = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(validate_vendor_out_request(&setup_out, &[0x01]), Err(Status::INVALID_ARGS));

    let setup_large_val = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 0x0100,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(validate_vendor_out_request(&setup_large_val, &[]), Err(Status::INVALID_ARGS));
}

#[fuchsia::test]
async fn test_mapped_vmo_and_completion_helpers() {
    let vmo = zx::Vmo::create(4096).unwrap();
    let mapped_vmos =
        map_vmos(vec![vmo], 4096, zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE).unwrap();
    assert_eq!(mapped_vmos.len(), 1);
    let mapped = &mapped_vmos[0];
    assert_ne!(mapped.as_ptr(), std::ptr::null());
    assert_ne!(mapped.as_mut_ptr(), std::ptr::null_mut());
    assert_eq!(mapped.size(), 4096);

    // Empty list map_vmos
    let empty_mapped = map_vmos(vec![], 4096, zx::VmarFlags::PERM_READ).unwrap();
    assert!(empty_mapped.is_empty());

    // queue_requests_batch with empty list
    let (ep_client, _ep_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    assert_eq!(queue_requests_batch(&ep_client.into_proxy(), vec![]).is_ok(), true);

    // completion_vmo_id variations
    let empty_completion = fusb_endpoint::Completion::default();
    assert_eq!(completion_vmo_id(&empty_completion), None);

    let no_data_completion = fusb_endpoint::Completion {
        request: Some(fusb_request::Request::default()),
        ..Default::default()
    };
    assert_eq!(completion_vmo_id(&no_data_completion), None);

    let empty_data_completion = fusb_endpoint::Completion {
        request: Some(fusb_request::Request { data: Some(vec![]), ..Default::default() }),
        ..Default::default()
    };
    assert_eq!(completion_vmo_id(&empty_data_completion), None);

    let vmo_buffer_completion = fusb_endpoint::Completion {
        request: Some(fusb_request::Request {
            data: Some(vec![fusb_request::BufferRegion { vmo_id: None, ..Default::default() }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(completion_vmo_id(&vmo_buffer_completion), None);
}

#[fuchsia::test]
async fn test_vendor_and_standard_control_request_edge_cases() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let scope = Arc::new(fasync::Scope::new_with_name("test_control_edges"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        ep_in_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));

    let f_p = func_c.into_proxy();
    let ep_i = ep_in_c.into_proxy();
    let ep_o = ep_out_c.into_proxy();
    let intr_eps = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_eps(ep_i, ep_o),
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::SourceSink,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();

    // 1. VendorRequest::SetStall on EP0 should fail with INVALID_ARGS
    let setup_stall_ep0 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::SetStall as u8,
        w_value: 0, // EP0
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_stall_ep0, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // 2. VendorRequest::ClearStall on EP0 should succeed (no-op)
    let setup_clear_ep0 = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ClearStall as u8,
        w_value: 0, // EP0
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(proxy.control(&setup_clear_ep0, &[]).await.unwrap(), Ok(vec![]));

    // 3. VendorRequest::WritePayload with invalid payloads or directions
    let setup_write_payload_in = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::WritePayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: USB_ZERO_WRITE_PAYLOAD.len() as u16,
    };
    assert_eq!(
        proxy.control(&setup_write_payload_in, USB_ZERO_WRITE_PAYLOAD).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    let setup_write_payload_bad = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::WritePayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: 4,
    };
    assert_eq!(
        proxy.control(&setup_write_payload_bad, &[0, 1, 2, 3]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // 4. VendorRequest::ReadPayload with invalid direction or small length
    let setup_read_payload_out = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ReadPayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: 4,
    };
    assert_eq!(
        proxy.control(&setup_read_payload_out, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    let setup_read_payload_short = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::ReadPayload as u8,
        w_value: 0,
        w_index: 0,
        w_length: 2,
    };
    assert_eq!(
        proxy.control(&setup_read_payload_short, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // 5. VendorRequest::GetTestMode invalid cases
    let setup_get_mode_bad_val = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::GetTestMode as u8,
        w_value: 1, // Must be 0
        w_index: 0,
        w_length: 1,
    };
    assert_eq!(
        proxy.control(&setup_get_mode_bad_val, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    let setup_get_mode_bad_len = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::GetTestMode as u8,
        w_value: 0,
        w_index: 0,
        w_length: 2, // Must be 1
    };
    assert_eq!(
        proxy.control(&setup_get_mode_bad_len, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // 6. VendorRequest::ControlLoopback partial/truncation read
    let cl_payload = vec![10, 20, 30, 40, 50, 60];
    let setup_cl_out = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ControlLoopbackOut as u8,
        w_value: 0,
        w_index: 0,
        w_length: cl_payload.len() as u16,
    };
    assert_eq!(proxy.control(&setup_cl_out, &cl_payload).await.unwrap(), Ok(vec![]));

    let setup_cl_in_trunc = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::ControlLoopbackIn as u8,
        w_value: 0,
        w_index: 0,
        w_length: 3, // Only request first 3 bytes
    };
    assert_eq!(proxy.control(&setup_cl_in_trunc, &[]).await.unwrap(), Ok(vec![10, 20, 30]));

    // 7. VendorRequest::Deconfigure invalid args
    let setup_deconfig_in = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_IN.get(),
        b_request: VendorRequest::Deconfigure as u8,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_deconfig_in, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    let setup_deconfig_bad_len = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::Deconfigure as u8,
        w_value: 0,
        w_index: 0,
        w_length: 4,
    };
    assert_eq!(
        proxy.control(&setup_deconfig_bad_len, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // 8. Standard GetStatus invalid conditions
    // Out request instead of In
    let setup_status_out = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_DEVICE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
        w_value: 0,
        w_index: 0,
        w_length: 2,
    };
    assert_eq!(
        proxy.control(&setup_status_out, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // Length != 2
    let setup_status_len = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_DEVICE_REQUEST_IN,
        b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
        w_value: 0,
        w_index: 0,
        w_length: 1,
    };
    assert_eq!(
        proxy.control(&setup_status_len, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // Unknown endpoint status
    let setup_status_bad_ep = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN,
        b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
        w_value: 0,
        w_index: 0x05, // Unknown endpoint
        w_length: 2,
    };
    assert_eq!(
        proxy.control(&setup_status_bad_ep, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // 9. Standard GetInterface invalid conditions
    let setup_get_iface_bad_idx = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_IN,
        b_request: fusb_descriptor::StandardRequest::GetInterface.into_primitive(),
        w_value: 0,
        w_index: 99, // Wrong interface number
        w_length: 1,
    };
    assert_eq!(
        proxy.control(&setup_get_iface_bad_idx, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // 10. Standard SetInterface invalid conditions
    let setup_set_iface_bad_idx = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_INTERFACE_REQUEST_OUT,
        b_request: fusb_descriptor::StandardRequest::SetInterface.into_primitive(),
        w_value: 0,
        w_index: 99, // Wrong interface number
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_set_iface_bad_idx, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );

    // 11. Unhandled standard request (e.g. 0x09 SetConfiguration)
    let setup_set_config = fusb_descriptor::UsbSetup {
        bm_request_type: fusb_descriptor::STANDARD_DEVICE_REQUEST_OUT,
        b_request: 0x09,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_set_config, &[]).await.unwrap(),
        Err(Status::NOT_SUPPORTED.into_raw())
    );
}

#[fuchsia::test]
async fn test_loopback_scatter_gather() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (_comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_loopback_sg"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        ep_in_s.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_s.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let (f_p, ep_i, ep_o) = (func_c.into_proxy(), ep_in_c.into_proxy(), ep_out_c.into_proxy());
    let intr_eps = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_eps(ep_i, ep_o),
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::Loopback,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(), Ok(()));

    // Drain initial registration and queue events; keep initial OUT requests in state_out
    // so ep_out.cancel_all() cancels them and triggers re-queuing with the new SG layout.
    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));

    // Send VendorRequest::ConfigureScatterGather (0x5d) with w_value = 1 (in_short_zlp = true),
    // 2 OUT regions: (offset: 4096, size: 300), (offset: 12288, size: 724)
    // 3 IN regions: (offset: 8192, size: 256), (offset: 16384, size: 256), (offset: 24576, size: 512)
    let mut payload = Vec::new();
    payload.extend_from_slice(&2u16.to_le_bytes()); // num_out = 2
    payload.extend_from_slice(&3u16.to_le_bytes()); // num_in = 3
    for (offset, size) in [
        (4096u32, 300u32),
        (12288u32, 724u32),
        (8192u32, 256u32),
        (16384u32, 256u32),
        (24576u32, 512u32),
    ] {
        payload.extend_from_slice(&offset.to_le_bytes());
        payload.extend_from_slice(&size.to_le_bytes());
    }

    let setup_sg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 1, // in_short_zlp = true
        w_index: 0,
        w_length: payload.len() as u16,
    };
    assert_eq!(proxy.control(&setup_sg, &payload).await.unwrap(), Ok(vec![]));

    // Wait for new SG OUT requests to be queued across both cancel_all() completion batches.
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    let (read_req, vmo_out) = {
        let mut state = state_out.lock().unwrap();
        assert_eq!(state.requests.len(), LOOPBACK_OUT_DEPTH);
        let req = state.requests.remove(0);
        let regions = req.data.as_ref().unwrap();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].offset, Some(4096));
        assert_eq!(regions[0].size, Some(300));
        assert_eq!(regions[1].offset, Some(12288));
        assert_eq!(regions[1].size, Some(724));
        let vmo = state
            .vmos
            .get(&USB_ZERO_OUT_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();
        (req, vmo)
    };

    let vmo_in = {
        let state = state_in.lock().unwrap();
        state
            .vmos
            .get(&USB_ZERO_IN_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap()
    };

    // Populate 600 bytes across out_regions[0] (300 bytes at 4096) and out_regions[1] (300 bytes at 12288).
    let expected_payload: Vec<u8> = (0..600).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
    vmo_out.write(&expected_payload[0..300], 4096).unwrap();
    vmo_out.write(&expected_payload[300..600], 12288).unwrap();

    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(600),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));

    let write_req = {
        let mut state = state_in.lock().unwrap();
        state.requests.pop().unwrap()
    };

    assert_eq!(write_req.short, Some(true));
    let in_regions = write_req.data.as_ref().unwrap();
    assert_eq!(in_regions.len(), 3);
    assert_eq!(in_regions[0].offset, Some(8192));
    assert_eq!(in_regions[0].size, Some(256));
    assert_eq!(in_regions[1].offset, Some(16384));
    assert_eq!(in_regions[1].size, Some(256));
    assert_eq!(in_regions[2].offset, Some(24576));
    assert_eq!(in_regions[2].size, Some(88));

    let mut actual_payload = Vec::with_capacity(600);
    let mut part0 = vec![0u8; 256];
    let mut part1 = vec![0u8; 256];
    let mut part2 = vec![0u8; 88];
    vmo_in.read(&mut part0, 8192).unwrap();
    vmo_in.read(&mut part1, 16384).unwrap();
    vmo_in.read(&mut part2, 24576).unwrap();
    actual_payload.extend_from_slice(&part0);
    actual_payload.extend_from_slice(&part1);
    actual_payload.extend_from_slice(&part2);
    assert_eq!(actual_payload, expected_payload);

    // Wait for loopback_task to re-queue the completed OUT request.
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    // Verify ZLP in SG mode queues an empty BufferRegion list rather than a size-0 region.
    let zlp_read_req = {
        let mut state = state_out.lock().unwrap();
        state.requests.remove(0)
    };
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(zlp_read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let mut state = state_in.lock().unwrap();
        let zlp_req = state.requests.pop().unwrap();
        assert_eq!(zlp_req.data.as_deref(), Some(&[][..]));
    }

    // Reconfigure with overlapping OUT/IN offsets to exercise the already-mapped
    // `SharedVmoPool::ensure_mapped()` path and in-place `scratch_buf` overlap safety:
    // OUT: (4096, 300), (4500, 300); IN: (4200, 600) overlaps both OUT regions.
    let mut overlap_payload = Vec::new();
    overlap_payload.extend_from_slice(&2u16.to_le_bytes()); // num_out = 2
    overlap_payload.extend_from_slice(&1u16.to_le_bytes()); // num_in = 1
    for (offset, size) in [(4096u32, 300u32), (4500u32, 300u32), (4200u32, 600u32)] {
        overlap_payload.extend_from_slice(&offset.to_le_bytes());
        overlap_payload.extend_from_slice(&size.to_le_bytes());
    }
    let setup_overlap_sg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: 0,
        w_length: overlap_payload.len() as u16,
    };
    assert_eq!(proxy.control(&setup_overlap_sg, &overlap_payload).await.unwrap(), Ok(vec![]));
    while state_out.lock().unwrap().requests.len() < LOOPBACK_OUT_DEPTH {
        assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    }
    while event_out_rx.try_recv().is_ok() {}

    let (overlap_read_req, overlap_out_vmo_id, overlap_vmo_out) = {
        let mut state = state_out.lock().unwrap();
        let req = state.requests.remove(0);
        let vmo_id = match req.data.as_ref().unwrap()[0].buffer.as_ref().unwrap() {
            fusb_request::Buffer::VmoId(id) => *id,
            _ => panic!("expected VmoId"),
        };
        let vmo =
            state.vmos.get(&vmo_id).unwrap().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        (req, vmo_id, vmo)
    };
    let overlap_slot = overlap_out_vmo_id - USB_ZERO_OUT_VMO_ID.get();
    let overlap_expected: Vec<u8> = (0..600).map(|i| ((i * 11 + 5) & 0xff) as u8).collect();
    overlap_vmo_out.write(&overlap_expected[0..300], 4096).unwrap();
    overlap_vmo_out.write(&overlap_expected[300..600], 4500).unwrap();

    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(overlap_read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(600),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let mut state = state_in.lock().unwrap();
        let write_req = state.requests.pop().unwrap();
        let in_regions = write_req.data.as_ref().unwrap();
        assert_eq!(in_regions.len(), 1);
        assert_eq!(in_regions[0].offset, Some(4200));
        assert_eq!(in_regions[0].size, Some(600));
        let in_vmo_id = match in_regions[0].buffer.as_ref().unwrap() {
            fusb_request::Buffer::VmoId(id) => *id,
            _ => panic!("expected VmoId"),
        };
        assert_eq!(in_vmo_id - USB_ZERO_IN_VMO_ID.get(), overlap_slot);
        let mut actual = vec![0u8; 600];
        state.vmos.get(&in_vmo_id).unwrap().read(&mut actual, 4200).unwrap();
        assert_eq!(actual, overlap_expected);
    }

    // Switch back from asymmetric SG to symmetric zero-copy SG:
    // OUT and IN both use (4096, 300), (12288, 300).
    let mut sym_payload = Vec::new();
    sym_payload.extend_from_slice(&2u16.to_le_bytes()); // num_out = 2
    sym_payload.extend_from_slice(&2u16.to_le_bytes()); // num_in = 2
    for (offset, size) in
        [(4096u32, 300u32), (12288u32, 300u32), (4096u32, 300u32), (12288u32, 300u32)]
    {
        sym_payload.extend_from_slice(&offset.to_le_bytes());
        sym_payload.extend_from_slice(&size.to_le_bytes());
    }
    let setup_sym_sg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: 0,
        w_length: sym_payload.len() as u16,
    };
    assert_eq!(proxy.control(&setup_sym_sg, &sym_payload).await.unwrap(), Ok(vec![]));
    while state_out.lock().unwrap().requests.len() < LOOPBACK_OUT_DEPTH {
        assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    }
    while event_out_rx.try_recv().is_ok() {}

    let (sym_read_req, sym_out_vmo_id, sym_vmo_out) = {
        let mut state = state_out.lock().unwrap();
        let req = state.requests.remove(0);
        let vmo_id = match req.data.as_ref().unwrap()[0].buffer.as_ref().unwrap() {
            fusb_request::Buffer::VmoId(id) => *id,
            _ => panic!("expected VmoId"),
        };
        let vmo =
            state.vmos.get(&vmo_id).unwrap().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        (req, vmo_id, vmo)
    };
    let sym_slot = sym_out_vmo_id - USB_ZERO_OUT_VMO_ID.get();
    let sym_expected: Vec<u8> = (0..600).map(|i| ((i * 13 + 9) & 0xff) as u8).collect();
    sym_vmo_out.write(&sym_expected[0..300], 4096).unwrap();
    sym_vmo_out.write(&sym_expected[300..600], 12288).unwrap();

    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(sym_read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(600),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let mut state = state_in.lock().unwrap();
        let write_req = state.requests.pop().unwrap();
        let in_regions = write_req.data.as_ref().unwrap();
        assert_eq!(in_regions.len(), 2);
        assert_eq!(in_regions[0].offset, Some(4096));
        assert_eq!(in_regions[0].size, Some(300));
        assert_eq!(in_regions[1].offset, Some(12288));
        assert_eq!(in_regions[1].size, Some(300));
        let in_vmo_id = match in_regions[0].buffer.as_ref().unwrap() {
            fusb_request::Buffer::VmoId(id) => *id,
            _ => panic!("expected VmoId"),
        };
        assert_eq!(in_vmo_id - USB_ZERO_IN_VMO_ID.get(), sym_slot);
        let mut part0 = vec![0u8; 300];
        let mut part1 = vec![0u8; 300];
        let vmo_in = state.vmos.get(&in_vmo_id).unwrap();
        vmo_in.read(&mut part0, 4096).unwrap();
        vmo_in.read(&mut part1, 12288).unwrap();
        let mut actual = Vec::with_capacity(600);
        actual.extend_from_slice(&part0);
        actual.extend_from_slice(&part1);
        assert_eq!(actual, sym_expected);
    }

    // Verify overlapping regions within the same request are rejected with INVALID_ARGS.
    let mut bad_payload = Vec::new();
    bad_payload.extend_from_slice(&2u16.to_le_bytes()); // num_out = 2
    bad_payload.extend_from_slice(&0u16.to_le_bytes()); // num_in = 0
    for (offset, size) in [(4096u32, 512u32), (4352u32, 512u32)] {
        bad_payload.extend_from_slice(&offset.to_le_bytes());
        bad_payload.extend_from_slice(&size.to_le_bytes());
    }
    let setup_bad_sg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: 0,
        w_length: bad_payload.len() as u16,
    };
    assert_eq!(
        proxy.control(&setup_bad_sg, &bad_payload).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // Verify ConfigureScatterGather returns BAD_STATE if loopback_task has already exited.
    let disconnect_req = state_out.lock().unwrap().requests.remove(0);
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(disconnect_req),
            status: Some(zx::sys::ZX_ERR_IO_NOT_PRESENT),
            transfer_size: Some(0),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(
        proxy.control(&setup_sym_sg, &sym_payload).await.unwrap(),
        Err(Status::BAD_STATE.into_raw())
    );
}

#[fuchsia::test]
async fn test_cleanup_endpoints_cancels_and_disables_before_unregistering_vmos() {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum TeardownStep {
        ClearStall(EndpointAddress),
        QueueIn,
        QueueOut,
        QueueIntrIn,
        QueueIntrOut,
        CancelIn,
        CancelOut,
        CancelIntrIn,
        CancelIntrOut,
        DisableEndpoint(EndpointAddress),
        UnregisterIn,
        UnregisterOut,
        UnregisterIntrIn,
        UnregisterIntrOut,
        Deconfigure,
    }

    let (interface_client, interface_server) =
        create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (function_client, function_server) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (endpoint_in_client, endpoint_in_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (endpoint_out_client, endpoint_out_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (endpoint_intr_in_client, endpoint_intr_in_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (endpoint_intr_out_client, endpoint_intr_out_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();

    let steps = Arc::new(Mutex::new(Vec::<TeardownStep>::new()));
    let record_queues = Arc::new(Mutex::new(false));
    let scope = Arc::new(fasync::Scope::new_with_name("test_teardown_order"));

    let function_steps = steps.clone();
    scope.spawn_local(async move {
        let mut stream = function_server.into_stream();
        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                fusb_function::UsbFunctionRequest::ConfigureEndpoint { responder, .. } => {
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::DisableEndpoint {
                    endpoint_address,
                    responder,
                } => {
                    function_steps.lock().expect("steps mutex").push(
                        TeardownStep::DisableEndpoint(
                            EndpointAddress::try_from(endpoint_address)
                                .expect("valid endpoint address"),
                        ),
                    );
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::EndpointClearStall {
                    endpoint_address,
                    responder,
                } => {
                    function_steps.lock().expect("steps mutex").push(TeardownStep::ClearStall(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    ));
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::Deconfigure { responder } => {
                    function_steps.lock().expect("steps mutex").push(TeardownStep::Deconfigure);
                    let _ = responder.send(Ok(()));
                }
                _ => {}
            }
        }
    });

    let spawn_ordered_endpoint =
        |mut stream: fusb_endpoint::EndpointRequestStream,
         queue_step: TeardownStep,
         cancel_step: TeardownStep,
         unregister_step: TeardownStep,
         queued_tx: mpsc::UnboundedSender<()>| {
            let endpoint_steps = steps.clone();
            let should_record_queues = record_queues.clone();
            scope.spawn_local(async move {
                let control_handle = stream.control_handle();
                let mut queued_requests = Vec::<fusb_request::Request>::new();
                while let Ok(Some(request)) = stream.try_next().await {
                    match request {
                        fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                            let vmos: Vec<fusb_endpoint::VmoHandle> = vmo_ids
                                .into_iter()
                                .map(|info| {
                                    let (id, vmo) = resolve_mock_vmo(info);
                                    fusb_endpoint::VmoHandle {
                                        id: Some(id),
                                        vmo: Some(vmo),
                                        ..Default::default()
                                    }
                                })
                                .collect();
                            let _ = responder.send(vmos);
                        }
                        fusb_endpoint::EndpointRequest::QueueRequests { req, .. } => {
                            if *should_record_queues.lock().expect("record_queues mutex") {
                                endpoint_steps.lock().expect("steps mutex").push(queue_step);
                            }
                            queued_requests.extend(req);
                            let _ = queued_tx.unbounded_send(());
                        }
                        fusb_endpoint::EndpointRequest::CancelAll { responder } => {
                            endpoint_steps.lock().expect("steps mutex").push(cancel_step);
                            let completions: Vec<fusb_endpoint::Completion> = queued_requests
                                .drain(..)
                                .map(|req| fusb_endpoint::Completion {
                                    request: Some(req),
                                    status: Some(zx::sys::ZX_ERR_CANCELED),
                                    transfer_size: Some(0),
                                    ..Default::default()
                                })
                                .collect();
                            if !completions.is_empty() {
                                let _ = control_handle.send_on_completion(completions);
                            }
                            let _ = responder.send(Ok(()));
                        }
                        fusb_endpoint::EndpointRequest::UnregisterVmos { responder, .. } => {
                            endpoint_steps.lock().expect("steps mutex").push(unregister_step);
                            let _ = responder.send(&[], &[]);
                        }
                        _ => {}
                    }
                }
            });
        };

    let (in_queued_tx, mut in_queued_rx) = mpsc::unbounded();
    let (out_queued_tx, mut out_queued_rx) = mpsc::unbounded();
    let (intr_in_queued_tx, mut intr_in_queued_rx) = mpsc::unbounded();
    let (intr_out_queued_tx, mut intr_out_queued_rx) = mpsc::unbounded();
    spawn_ordered_endpoint(
        endpoint_in_server.into_stream(),
        TeardownStep::QueueIn,
        TeardownStep::CancelIn,
        TeardownStep::UnregisterIn,
        in_queued_tx,
    );
    spawn_ordered_endpoint(
        endpoint_out_server.into_stream(),
        TeardownStep::QueueOut,
        TeardownStep::CancelOut,
        TeardownStep::UnregisterOut,
        out_queued_tx,
    );
    spawn_ordered_endpoint(
        endpoint_intr_in_server.into_stream(),
        TeardownStep::QueueIntrIn,
        TeardownStep::CancelIntrIn,
        TeardownStep::UnregisterIntrIn,
        intr_in_queued_tx,
    );
    spawn_ordered_endpoint(
        endpoint_intr_out_server.into_stream(),
        TeardownStep::QueueIntrOut,
        TeardownStep::CancelIntrOut,
        TeardownStep::UnregisterIntrOut,
        intr_out_queued_tx,
    );

    let function_proxy = function_client.into_proxy();
    let bulk_pair = bulk_eps(endpoint_in_client.into_proxy(), endpoint_out_client.into_proxy());
    let intr_pair = EndpointPair {
        ep_in: endpoint_intr_in_client.into_proxy(),
        ep_in_addr: TEST_EP_INTR_IN_ADDR,
        ep_out: endpoint_intr_out_client.into_proxy(),
        ep_out_addr: TEST_EP_INTR_OUT_ADDR,
    };
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            function_proxy,
            bulk_pair,
            Some(intr_pair),
            TEST_INTERFACE_NUM,
            TestMode::SourceSink,
        )
        .handle_requests(interface_server.into_stream())
        .await;
    });

    let proxy = interface_client.into_proxy();

    // While unconfigured, SetInterface(0, 0) must not issue EndpointClearStall on disabled
    // endpoints.
    assert_eq!(proxy.set_interface(0, 0).await.expect("set_interface"), Ok(()));
    assert!(steps.lock().expect("steps mutex").is_empty());

    // Once configured, SetInterface(0, 0) clears endpoint halts on all four interface endpoints.
    assert_eq!(
        proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.expect("configure"),
        Ok(())
    );
    assert_eq!(in_queued_rx.next().await, Some(()));
    assert_eq!(out_queued_rx.next().await, Some(()));
    assert_eq!(intr_in_queued_rx.next().await, Some(()));
    assert_eq!(intr_out_queued_rx.next().await, Some(()));
    steps.lock().expect("steps mutex").clear();

    assert_eq!(proxy.set_interface(0, 0).await.expect("set_interface configured"), Ok(()));
    let configured_set_interface_steps =
        steps.lock().expect("steps mutex").drain(..).collect::<Vec<_>>();
    assert_eq!(
        configured_set_interface_steps,
        vec![
            TeardownStep::ClearStall(TEST_EP_IN_ADDR),
            TeardownStep::ClearStall(TEST_EP_OUT_ADDR),
            TeardownStep::ClearStall(TEST_EP_INTR_IN_ADDR),
            TeardownStep::ClearStall(TEST_EP_INTR_OUT_ADDR),
        ]
    );

    // Deconfigure via SetConfigured(false) and verify CancelAll and DisableEndpoint run strictly
    // before UnregisterVmos across all four endpoints, with no stray QueueRequests arriving during
    // or after CancelAll.
    *record_queues.lock().expect("record_queues mutex") = true;
    assert_eq!(
        proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await.expect("deconfigure"),
        Ok(())
    );
    *record_queues.lock().expect("record_queues mutex") = false;

    let deconfigure_steps = steps.lock().expect("steps mutex").drain(..).collect::<Vec<_>>();
    assert_eq!(
        deconfigure_steps,
        vec![
            TeardownStep::CancelIn,
            TeardownStep::CancelOut,
            TeardownStep::CancelIntrIn,
            TeardownStep::CancelIntrOut,
            TeardownStep::DisableEndpoint(TEST_EP_IN_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_OUT_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_INTR_IN_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_INTR_OUT_ADDR),
            TeardownStep::UnregisterIn,
            TeardownStep::UnregisterOut,
            TeardownStep::UnregisterIntrIn,
            TeardownStep::UnregisterIntrOut,
        ]
    );

    // Re-configure and verify VendorRequest::Deconfigure follows the exact same teardown order
    // before calling function_client.deconfigure().
    assert_eq!(
        proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.expect("reconfigure"),
        Ok(())
    );
    assert_eq!(in_queued_rx.next().await, Some(()));
    assert_eq!(out_queued_rx.next().await, Some(()));
    assert_eq!(intr_in_queued_rx.next().await, Some(()));
    assert_eq!(intr_out_queued_rx.next().await, Some(()));
    steps.lock().expect("steps mutex").clear();

    *record_queues.lock().expect("record_queues mutex") = true;
    let vendor_deconfigure_setup = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::Deconfigure as u8,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&vendor_deconfigure_setup, &[]).await.expect("vendor deconfigure"),
        Ok(vec![])
    );
    *record_queues.lock().expect("record_queues mutex") = false;

    let vendor_deconfigure_steps = steps.lock().expect("steps mutex").drain(..).collect::<Vec<_>>();
    assert_eq!(
        vendor_deconfigure_steps,
        vec![
            TeardownStep::CancelIn,
            TeardownStep::CancelOut,
            TeardownStep::CancelIntrIn,
            TeardownStep::CancelIntrOut,
            TeardownStep::DisableEndpoint(TEST_EP_IN_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_OUT_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_INTR_IN_ADDR),
            TeardownStep::DisableEndpoint(TEST_EP_INTR_OUT_ADDR),
            TeardownStep::UnregisterIn,
            TeardownStep::UnregisterOut,
            TeardownStep::UnregisterIntrIn,
            TeardownStep::UnregisterIntrOut,
            TeardownStep::Deconfigure,
        ]
    );
}

#[fuchsia::test]
async fn test_loopback_reconfigure_drains_stale_cancel_completions() {
    let (interface_client, interface_server) =
        create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (function_client, function_server) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (endpoint_in_client, endpoint_in_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (endpoint_out_client, endpoint_out_server) =
        create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in = Arc::new(Mutex::new(MockEndpointState::default()));
    let state_out = Arc::new(Mutex::new(MockEndpointState::default()));

    let (_comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_loopback_reconfigure"));
    scope.spawn_local(run_mock_function(function_server.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        endpoint_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        endpoint_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let function_proxy = function_client.into_proxy();
    let bulk_pair = bulk_eps(endpoint_in_client.into_proxy(), endpoint_out_client.into_proxy());
    let intr_pair = spawn_dummy_intr_eps(&scope);
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            function_proxy,
            bulk_pair,
            Some(intr_pair),
            TEST_INTERFACE_NUM,
            TestMode::Loopback,
        )
        .handle_requests(interface_server.into_stream())
        .await;
    });

    let proxy = interface_client.into_proxy();

    // First configuration: wait until VMOs are registered and LOOPBACK_OUT_DEPTH OUT requests are
    // queued.
    assert_eq!(
        proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.expect("configure 1"),
        Ok(())
    );
    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(state_out.lock().expect("state_out").requests.len(), LOOPBACK_OUT_DEPTH);

    // Deconfigure: run_mock_endpoint emits OnCompletion(ZX_ERR_CANCELED) events during
    // CancelAll, which cleanup_endpoints() must drain before returning.
    assert_eq!(
        proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await.expect("deconfigure"),
        Ok(())
    );
    assert!(state_out.lock().expect("state_out").requests.is_empty());

    // Reconfigure: if stale OnCompletion(ZX_ERR_CANCELED) events were not drained, the new
    // loopback_task would decrement sg_config.in_flight_out down to 0, causing the
    // subsequent ConfigureScatterGather call to cancel and permanently drop all OUT requests.
    assert_eq!(
        proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.expect("configure 2"),
        Ok(())
    );
    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(state_out.lock().expect("state_out").requests.len(), LOOPBACK_OUT_DEPTH);

    let mut sg_payload = Vec::new();
    sg_payload.extend_from_slice(&1u16.to_le_bytes()); // num_out = 1
    sg_payload.extend_from_slice(&1u16.to_le_bytes()); // num_in = 1
    for (offset, size) in [(0u32, 512u32), (0u32, 512u32)] {
        sg_payload.extend_from_slice(&offset.to_le_bytes());
        sg_payload.extend_from_slice(&size.to_le_bytes());
    }
    let sg_setup = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: 0,
        w_length: sg_payload.len() as u16,
    };
    assert_eq!(proxy.control(&sg_setup, &sg_payload).await.expect("configure sg"), Ok(vec![]));
    while event_out_rx.try_recv().is_ok() {}
    assert_eq!(state_out.lock().expect("state_out").requests.len(), LOOPBACK_OUT_DEPTH);

    // Verify loopback data transfer still works cleanly on the reconfigured session.
    let (read_req, vmo_out) = {
        let mut state = state_out.lock().expect("state_out");
        let req = state.requests.remove(0);
        let vmo_id = req.data.as_ref().expect("data")[0].vmo_id.expect("vmo_id");
        let vmo = state
            .vmos
            .get(&vmo_id)
            .expect("vmo_out")
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("dup vmo_out");
        (req, vmo)
    };
    let payload = [0xA5u8; 64];
    vmo_out.write(&payload, 0).expect("write vmo_out");
    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(payload.len() as u64),
            ..Default::default()
        }])
        .expect("send completion");

    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    let (write_req, vmo_in) = {
        let mut state = state_in.lock().expect("state_in");
        let req = state.requests.pop().expect("write_req");
        let vmo_id = req.data.as_ref().expect("data")[0].vmo_id.expect("vmo_id");
        let vmo = state
            .vmos
            .get(&vmo_id)
            .expect("vmo_in")
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("dup vmo_in");
        (req, vmo)
    };
    assert_eq!(write_req.data.as_ref().expect("data")[0].size, Some(payload.len() as u64));
    let mut echoed = vec![0u8; payload.len()];
    vmo_in.read(&mut echoed, 0).expect("read vmo_in");
    assert_eq!(echoed, payload);
}

#[fuchsia::test]
fn test_interrupt_max_packet_size_for_speed_all_speeds() {
    assert_eq!(
        PipeType::Interrupt.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Low),
        MaxPacketSize::LOW_SPEED_MAX
    );
    assert_eq!(
        PipeType::Interrupt.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Full),
        MaxPacketSize::FULL_SPEED_BULK
    );
    assert_eq!(
        PipeType::Interrupt.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::High),
        MaxPacketSize::HIGH_SPEED_BULK
    );
    assert_eq!(
        PipeType::Interrupt.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::Super),
        MaxPacketSize::HIGH_SPEED_BULK
    );
    assert_eq!(
        PipeType::Interrupt.max_packet_size_for_speed(fusb_descriptor::UsbSpeed::EnhancedSuper),
        MaxPacketSize::HIGH_SPEED_BULK
    );

    let ss_bulk = PipeType::Bulk.endpoint_configuration(fusb_descriptor::UsbSpeed::Super);
    assert_eq!(ss_bulk.descriptor.as_ref().unwrap().w_max_packet_size, 1024);
    assert_eq!(ss_bulk.descriptor.as_ref().unwrap().b_interval, 0);
    assert_eq!(ss_bulk.super_speed_companion.as_ref().unwrap().w_bytes_per_interval, 0);

    let ss_intr = PipeType::Interrupt.endpoint_configuration(fusb_descriptor::UsbSpeed::Super);
    assert_eq!(ss_intr.descriptor.as_ref().unwrap().w_max_packet_size, 512);
    assert_eq!(ss_intr.descriptor.as_ref().unwrap().b_interval, USB_ZERO_INTERRUPT_INTERVAL.get());
    assert_eq!(ss_intr.super_speed_companion.as_ref().unwrap().w_bytes_per_interval, 512);
}

#[fuchsia::test]
async fn test_interrupt_source_sink() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_intr_source_sink"));
    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let mut registered_vmo_count = 0;
    let _tasks = run_source_sink(
        ep_in_client.into_proxy(),
        ep_out_client.into_proxy(),
        &mut registered_vmo_count,
        PipeType::Interrupt,
    )
    .await
    .unwrap();
    assert_eq!(registered_vmo_count, PipeType::Interrupt.queue_depth());

    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));

    let read_req = {
        let mut state = state_out.lock().unwrap();
        let req = state.requests.pop().unwrap();
        assert!(matches!(req.information, Some(fusb_request::RequestInfo::Interrupt(_))));
        assert_eq!(req.data.as_ref().unwrap()[0].size, Some(INTERRUPT_VMO_SIZE));
        req
    };
    let write_req = {
        let mut state = state_in.lock().unwrap();
        let req = state.requests.pop().unwrap();
        assert!(matches!(req.information, Some(fusb_request::RequestInfo::Interrupt(_))));
        assert_eq!(req.data.as_ref().unwrap()[0].size, Some(INTERRUPT_VMO_SIZE));
        req
    };

    comp_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(64),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let state = state_out.lock().unwrap();
        assert_eq!(state.requests.len(), INTERRUPT_QUEUE_DEPTH);
        assert!(matches!(
            state.requests.last().unwrap().information,
            Some(fusb_request::RequestInfo::Interrupt(_))
        ));
    }

    comp_in_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(write_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(512),
            ..Default::default()
        }])
        .unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    {
        let state = state_in.lock().unwrap();
        assert_eq!(state.requests.len(), INTERRUPT_QUEUE_DEPTH);
        assert!(matches!(
            state.requests.last().unwrap().information,
            Some(fusb_request::RequestInfo::Interrupt(_))
        ));
    }
}

#[fuchsia::test]
async fn test_interrupt_loopback_scatter_gather() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (bulk_in_c, bulk_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (bulk_out_c, bulk_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (intr_in_c, intr_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (intr_out_c, intr_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_bulk_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_intr_in =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));
    let state_intr_out =
        Arc::new(Mutex::new(MockEndpointState { requests: vec![], vmos: HashMap::new() }));

    let (_comp_intr_in_tx, comp_intr_in_rx) = mpsc::unbounded();
    let (comp_intr_out_tx, comp_intr_out_rx) = mpsc::unbounded();
    let (event_bulk_out_tx, mut event_bulk_out_rx) = mpsc::unbounded();
    let (event_intr_in_tx, mut event_intr_in_rx) = mpsc::unbounded();
    let (event_intr_out_tx, mut event_intr_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_intr_loopback_sg"));
    scope.spawn_local(run_mock_function(func_s.into_stream()));
    scope.spawn_local(run_mock_endpoint(
        bulk_in_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        bulk_out_s.into_stream(),
        state_bulk_out.clone(),
        mpsc::unbounded().1,
        event_bulk_out_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        intr_in_s.into_stream(),
        state_intr_in.clone(),
        comp_intr_in_rx,
        event_intr_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        intr_out_s.into_stream(),
        state_intr_out.clone(),
        comp_intr_out_rx,
        event_intr_out_tx,
        scope.clone(),
    ));

    let bulk_pair = bulk_eps(bulk_in_c.into_proxy(), bulk_out_c.into_proxy());
    let intr_pair = EndpointPair {
        ep_in: intr_in_c.into_proxy(),
        ep_in_addr: TEST_EP_INTR_IN_ADDR,
        ep_out: intr_out_c.into_proxy(),
        ep_out_addr: TEST_EP_INTR_OUT_ADDR,
    };
    let f_p = func_c.into_proxy();
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_pair,
            Some(intr_pair),
            TEST_INTERFACE_NUM,
            TestMode::Loopback,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::Super).await.unwrap(), Ok(()));

    assert_eq!(event_bulk_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_bulk_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_intr_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_intr_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_intr_in_rx.next().await, Some(MockEvent::VmoRegistered));

    // Reject invalid w_index (2).
    let setup_bad_target = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: 2,
        w_length: 0,
    };
    assert_eq!(
        proxy.control(&setup_bad_target, &[]).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // Without scatter-gather, interrupt loopback queues single-packet requests of the 512-byte
    // interrupt wMaxPacketSize, even at SuperSpeed where Bulk uses 1024-byte requests.
    {
        let state = state_intr_out.lock().unwrap();
        assert_eq!(state.requests.len(), INTERRUPT_QUEUE_DEPTH);
        let req = &state.requests[0];
        assert!(matches!(req.information, Some(fusb_request::RequestInfo::Interrupt(_))));
        let regions = req.data.as_ref().unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].offset, Some(0));
        assert_eq!(
            regions[0].size,
            Some(u64::from(USB_ZERO_DEFAULT_MAX_PACKET_SIZE.max_packet_bytes()))
        );
    }

    // Interrupt scatter-gather regions must fit within the smaller interrupt VMOs.
    let mut payload = Vec::new();
    payload.extend_from_slice(&1u16.to_le_bytes()); // num_out = 1
    payload.extend_from_slice(&0u16.to_le_bytes()); // num_in = 0
    let past_end_offset = u32::try_from(INTERRUPT_VMO_SIZE).unwrap() - 256;
    payload.extend_from_slice(&past_end_offset.to_le_bytes());
    payload.extend_from_slice(&512u32.to_le_bytes());
    let setup_intr_sg_too_large = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: 0,
        w_index: SG_TARGET_INTERRUPT,
        w_length: payload.len() as u16,
    };
    assert_eq!(
        proxy.control(&setup_intr_sg_too_large, &payload).await.unwrap(),
        Err(Status::INVALID_ARGS.into_raw())
    );

    // Configure SG on interrupt endpoints only (w_index = SG_TARGET_INTERRUPT = 1).
    let mut payload = Vec::new();
    payload.extend_from_slice(&2u16.to_le_bytes()); // num_out = 2
    payload.extend_from_slice(&2u16.to_le_bytes()); // num_in = 2
    for (offset, size) in
        [(2048u32, 200u32), (8192u32, 312u32), (4096u32, 128u32), (16384u32, 384u32)]
    {
        payload.extend_from_slice(&offset.to_le_bytes());
        payload.extend_from_slice(&size.to_le_bytes());
    }
    let setup_intr_sg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureScatterGather as u8,
        w_value: SG_IN_SHORT_ZLP_FLAG,
        w_index: SG_TARGET_INTERRUPT,
        w_length: payload.len() as u16,
    };
    assert_eq!(proxy.control(&setup_intr_sg, &payload).await.unwrap(), Ok(vec![]));

    assert_eq!(event_intr_out_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_intr_out_rx.next().await, Some(MockEvent::RequestQueued));

    // Bulk OUT requests must remain contiguous 1024-byte Bulk requests (untouched by w_index = 1).
    {
        let state = state_bulk_out.lock().unwrap();
        let req = &state.requests[0];
        assert!(matches!(req.information, Some(fusb_request::RequestInfo::Bulk(_))));
        let regions = req.data.as_ref().unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].offset, Some(0));
        assert_eq!(
            regions[0].size,
            Some(u64::from(MaxPacketSize::SUPER_SPEED_BULK.max_packet_bytes()))
        );
    }

    let (read_req, vmo_out) = {
        let mut state = state_intr_out.lock().unwrap();
        assert_eq!(state.requests.len(), INTERRUPT_QUEUE_DEPTH);
        let req = state.requests.remove(0);
        assert!(matches!(req.information, Some(fusb_request::RequestInfo::Interrupt(_))));
        let regions = req.data.as_ref().unwrap();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].offset, Some(2048));
        assert_eq!(regions[0].size, Some(200));
        assert_eq!(regions[1].offset, Some(8192));
        assert_eq!(regions[1].size, Some(312));
        let vmo = state
            .vmos
            .get(&USB_ZERO_OUT_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();
        (req, vmo)
    };

    let vmo_in = {
        let state = state_intr_in.lock().unwrap();
        state
            .vmos
            .get(&USB_ZERO_IN_VMO_ID.get())
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap()
    };

    let expected_payload: Vec<u8> = (0..350).map(|i| ((i * 11 + 5) & 0xff) as u8).collect();
    vmo_out.write(&expected_payload[0..200], 2048).unwrap();
    vmo_out.write(&expected_payload[200..350], 8192).unwrap();

    comp_intr_out_tx
        .unbounded_send(vec![fusb_endpoint::Completion {
            request: Some(read_req),
            status: Some(zx::sys::ZX_OK),
            transfer_size: Some(350),
            ..Default::default()
        }])
        .unwrap();

    assert_eq!(event_intr_in_rx.next().await, Some(MockEvent::RequestQueued));

    let write_req = {
        let mut state = state_intr_in.lock().unwrap();
        state.requests.pop().unwrap()
    };
    assert!(matches!(write_req.information, Some(fusb_request::RequestInfo::Interrupt(_))));
    assert_eq!(write_req.short, Some(true));
    let in_regions = write_req.data.as_ref().unwrap();
    assert_eq!(in_regions.len(), 2);
    assert_eq!(in_regions[0].offset, Some(4096));
    assert_eq!(in_regions[0].size, Some(128));
    assert_eq!(in_regions[1].offset, Some(16384));
    assert_eq!(in_regions[1].size, Some(222));

    let mut part0 = vec![0u8; 128];
    let mut part1 = vec![0u8; 222];
    vmo_in.read(&mut part0, 4096).unwrap();
    vmo_in.read(&mut part1, 16384).unwrap();
    let mut actual = part0;
    actual.extend_from_slice(&part1);
    assert_eq!(actual, expected_payload);
}

#[fuchsia::test]
async fn test_interrupt_endpoint_halt_configure_and_partial_activation_rollback() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    #[derive(Default)]
    struct RecordedFunctionCalls {
        configured: Vec<(EndpointAddress, fusb_function::EndpointConfiguration)>,
        disabled: Vec<EndpointAddress>,
        cleared_stalls: Vec<EndpointAddress>,
        fail_ep_addr: Option<EndpointAddress>,
    }

    let recorded = Arc::new(Mutex::new(RecordedFunctionCalls::default()));
    let recorded_clone = recorded.clone();
    let scope = Arc::new(fasync::Scope::new_with_name("test_intr_halt_and_rollback"));

    scope.spawn_local(async move {
        let mut stream = func_s.into_stream();
        while let Ok(Some(req)) = stream.try_next().await {
            match req {
                fusb_function::UsbFunctionRequest::ConfigureEndpoint {
                    endpoint_address,
                    endpoint_configuration,
                    responder,
                } => {
                    let ep_addr = EndpointAddress::try_from(endpoint_address)
                        .expect("valid endpoint address");
                    let mut rec = recorded_clone.lock().unwrap();
                    if rec.fail_ep_addr == Some(ep_addr) {
                        let _ = responder.send(Err(Status::NO_RESOURCES.into_raw()));
                    } else {
                        rec.configured.push((ep_addr, endpoint_configuration));
                        let _ = responder.send(Ok(()));
                    }
                }
                fusb_function::UsbFunctionRequest::DisableEndpoint {
                    endpoint_address,
                    responder,
                } => {
                    recorded_clone.lock().unwrap().disabled.push(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    );
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::EndpointSetStall { responder, .. } => {
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::EndpointClearStall {
                    endpoint_address,
                    responder,
                } => {
                    recorded_clone.lock().unwrap().cleared_stalls.push(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    );
                    let _ = responder.send(Ok(()));
                }
                _ => {}
            }
        }
    });

    scope.spawn_local(run_mock_endpoint(
        ep_in_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_s.into_stream(),
        Default::default(),
        mpsc::unbounded().1,
        mpsc::unbounded().0,
        scope.clone(),
    ));
    let intr_eps = spawn_dummy_intr_eps(&scope);
    let f_p = func_c.into_proxy();
    let bulk_pair = bulk_eps(ep_in_c.into_proxy(), ep_out_c.into_proxy());
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(
            f_p,
            bulk_pair,
            Some(intr_eps),
            TEST_INTERFACE_NUM,
            TestMode::SourceSink,
        )
        .handle_requests(iface_s.into_stream())
        .await;
    });

    let proxy = iface_c.into_proxy();
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::Super).await.unwrap(), Ok(()));

    // Verify SuperSpeed configuration configured Bulk (1024) and Interrupt (512, bInterval=1).
    {
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.configured.len(), 4);
        let intr_in_cfg =
            &rec.configured.iter().find(|(addr, _)| *addr == TEST_EP_INTR_IN_ADDR).unwrap().1;
        let desc = intr_in_cfg.descriptor.as_ref().unwrap();
        assert_eq!(desc.bm_attributes, fusb_descriptor::EndpointType::Interrupt.into_primitive());
        assert_eq!(desc.w_max_packet_size, 512);
        assert_eq!(desc.b_interval, USB_ZERO_INTERRUPT_INTERVAL.get());
        let ss = intr_in_cfg.super_speed_companion.as_ref().unwrap();
        assert_eq!(ss.w_bytes_per_interval, 512);
    }

    // Standard SetFeature / GetStatus / ClearFeature on interrupt endpoints.
    for ep_addr in [TEST_EP_INTR_IN_ADDR, TEST_EP_INTR_OUT_ADDR] {
        let set_halt = fusb_descriptor::UsbSetup {
            bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
            b_request: fusb_descriptor::StandardRequest::SetFeature.into_primitive(),
            w_value: fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            w_index: u16::from(ep_addr.get()),
            w_length: 0,
        };
        let get_status = fusb_descriptor::UsbSetup {
            bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_IN,
            b_request: fusb_descriptor::StandardRequest::GetStatus.into_primitive(),
            w_value: 0,
            w_index: u16::from(ep_addr.get()),
            w_length: 2,
        };
        let clear_halt = fusb_descriptor::UsbSetup {
            bm_request_type: fusb_descriptor::STANDARD_ENDPOINT_REQUEST_OUT,
            b_request: fusb_descriptor::StandardRequest::ClearFeature.into_primitive(),
            w_value: fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16,
            w_index: u16::from(ep_addr.get()),
            w_length: 0,
        };
        assert_eq!(proxy.control(&set_halt, &[]).await.unwrap(), Ok(vec![]));
        assert_eq!(proxy.control(&get_status, &[]).await.unwrap(), Ok(vec![1, 0]));
        assert_eq!(proxy.control(&clear_halt, &[]).await.unwrap(), Ok(vec![]));
        assert_eq!(proxy.control(&get_status, &[]).await.unwrap(), Ok(vec![0, 0]));
    }

    // SetInterface(0, 0) clears stalls on all 4 interface endpoints.
    recorded.lock().unwrap().cleared_stalls.clear();
    assert_eq!(proxy.set_interface(0, 0).await.unwrap(), Ok(()));
    assert_eq!(
        recorded.lock().unwrap().cleared_stalls,
        vec![TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR, TEST_EP_INTR_IN_ADDR, TEST_EP_INTR_OUT_ADDR]
    );

    // VendorRequest::ConfigureEndpoint on TEST_EP_INTR_IN_ADDR at SuperSpeed uses Interrupt + 512.
    recorded.lock().unwrap().configured.clear();
    let vendor_cfg = fusb_descriptor::UsbSetup {
        bm_request_type: USB_TYPE_VENDOR_OUT.get(),
        b_request: VendorRequest::ConfigureEndpoint as u8,
        w_value: u16::from(TEST_EP_INTR_IN_ADDR.get()),
        w_index: 0,
        w_length: 0,
    };
    assert_eq!(proxy.control(&vendor_cfg, &[]).await.unwrap(), Ok(vec![]));
    {
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.configured.len(), 1);
        let desc = rec.configured[0].1.descriptor.as_ref().unwrap();
        assert_eq!(desc.bm_attributes, fusb_descriptor::EndpointType::Interrupt.into_primitive());
        assert_eq!(desc.w_max_packet_size, 512);
        assert_eq!(desc.b_interval, USB_ZERO_INTERRUPT_INTERVAL.get());
    }

    // Partial activation failure on 4th endpoint rolls back the first 3 configured endpoints.
    {
        let mut rec = recorded.lock().unwrap();
        rec.fail_ep_addr = Some(TEST_EP_INTR_OUT_ADDR);
    }
    assert_eq!(
        proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(),
        Err(Status::NO_RESOURCES.into_raw())
    );
    {
        let rec = recorded.lock().unwrap();
        // cleanup_endpoints disables all 4, then rollback disables the 3 that succeeded.
        let tail = &rec.disabled[rec.disabled.len() - 3..];
        assert_eq!(tail, &[TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR, TEST_EP_INTR_IN_ADDR]);
    }
}

#[fuchsia::test]
async fn test_interrupt_register_vmos_failure_rolls_back_bulk() {
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Step {
        Register(EndpointAddress),
        RegisterFailed(EndpointAddress),
        Cancel(EndpointAddress),
        Disable(EndpointAddress),
        Unregister(EndpointAddress),
    }

    let steps = Arc::new(Mutex::new(Vec::<Step>::new()));
    let scope = Arc::new(fasync::Scope::new_with_name("test_intr_register_vmos_failure"));

    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let function_steps = steps.clone();
    scope.spawn_local(async move {
        let mut stream = func_s.into_stream();
        while let Ok(Some(req)) = stream.try_next().await {
            match req {
                fusb_function::UsbFunctionRequest::ConfigureEndpoint { responder, .. } => {
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::DisableEndpoint {
                    endpoint_address,
                    responder,
                } => {
                    function_steps.lock().unwrap().push(Step::Disable(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    ));
                    let _ = responder.send(Ok(()));
                }
                _ => {}
            }
        }
    });

    let spawn_endpoint = |addr: EndpointAddress, fail_register: bool| {
        let (client, server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
        let endpoint_steps = steps.clone();
        scope.spawn_local(async move {
            let mut stream = server.into_stream();
            let mut registered = false;
            while let Ok(Some(req)) = stream.try_next().await {
                match req {
                    fusb_endpoint::EndpointRequest::RegisterVmos { vmo_ids, responder } => {
                        if fail_register {
                            endpoint_steps.lock().unwrap().push(Step::RegisterFailed(addr));
                            // A response without the requested VMOs fails register_vmos().
                            let _ = responder.send(vec![]);
                            continue;
                        }
                        let vmos = vmo_ids
                            .into_iter()
                            .map(|info| fusb_endpoint::VmoHandle {
                                id: info.id,
                                vmo: Some(zx::Vmo::create(info.size.unwrap()).unwrap()),
                                ..Default::default()
                            })
                            .collect();
                        registered = true;
                        endpoint_steps.lock().unwrap().push(Step::Register(addr));
                        let _ = responder.send(vmos);
                    }
                    fusb_endpoint::EndpointRequest::UnregisterVmos { responder, .. } => {
                        // register_vmos() unregisters stale IDs before registering, so only
                        // record unregistering VMOs that were actually registered.
                        if registered {
                            endpoint_steps.lock().unwrap().push(Step::Unregister(addr));
                            registered = false;
                        }
                        let _ = responder.send(&[], &[]);
                    }
                    fusb_endpoint::EndpointRequest::CancelAll { responder } => {
                        endpoint_steps.lock().unwrap().push(Step::Cancel(addr));
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        client.into_proxy()
    };

    let bulk = EndpointPair {
        ep_in: spawn_endpoint(TEST_EP_IN_ADDR, false),
        ep_in_addr: TEST_EP_IN_ADDR,
        ep_out: spawn_endpoint(TEST_EP_OUT_ADDR, false),
        ep_out_addr: TEST_EP_OUT_ADDR,
    };
    let interrupt = EndpointPair {
        ep_in: spawn_endpoint(TEST_EP_INTR_IN_ADDR, false),
        ep_in_addr: TEST_EP_INTR_IN_ADDR,
        ep_out: spawn_endpoint(TEST_EP_INTR_OUT_ADDR, true),
        ep_out_addr: TEST_EP_INTR_OUT_ADDR,
    };
    let mut device = UsbZeroFunctionDevice::new(
        func_c.into_proxy(),
        bulk,
        Some(interrupt),
        TEST_INTERFACE_NUM,
        TestMode::SourceSink,
    );

    assert_eq!(
        device.handle_set_configured(true, fusb_descriptor::UsbSpeed::High).await,
        Err(Status::INTERNAL)
    );

    // The bulk pipe started before the interrupt pipe failed; it must be fully torn down.
    assert!(!device.is_configured);
    assert_eq!(device.speed, None);
    for pipe in device.pipes() {
        assert!(pipe.tasks.is_none(), "{:?} tasks still running", pipe.pipe_type);
        assert_eq!(pipe.registered_vmo_count, 0, "{:?} VMOs still registered", pipe.pipe_type);
    }

    let steps = steps.lock().unwrap().clone();
    let failed_at = steps
        .iter()
        .position(|s| *s == Step::RegisterFailed(TEST_EP_INTR_OUT_ADDR))
        .expect("interrupt OUT RegisterVmos was not attempted");
    let registered: Vec<_> =
        steps[..failed_at].iter().filter(|s| matches!(s, Step::Register(_))).cloned().collect();
    assert_eq!(registered, [Step::Register(TEST_EP_OUT_ADDR), Step::Register(TEST_EP_IN_ADDR)]);

    let teardown = &steps[failed_at + 1..];
    for addr in [TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR, TEST_EP_INTR_IN_ADDR, TEST_EP_INTR_OUT_ADDR] {
        assert!(teardown.contains(&Step::Cancel(addr)), "endpoint {addr:#x} not canceled");
        assert!(teardown.contains(&Step::Disable(addr)), "endpoint {addr:#x} not disabled");
    }
    let unregistered: Vec<_> =
        teardown.iter().filter(|s| matches!(s, Step::Unregister(_))).cloned().collect();
    assert_eq!(
        unregistered,
        [Step::Unregister(TEST_EP_IN_ADDR), Step::Unregister(TEST_EP_OUT_ADDR)]
    );
}

/// Serves AllocResources by replying with `replies` in order, recording the number of endpoints
/// requested by each call.
fn spawn_alloc_resources_server(
    scope: &Arc<fasync::Scope>,
    func_s: fidl::endpoints::ServerEnd<fusb_function::UsbFunctionMarker>,
    replies: Vec<Result<Vec<EndpointAddress>, Status>>,
) -> Arc<Mutex<Vec<usize>>> {
    let requested = Arc::new(Mutex::new(Vec::new()));
    let requested_clone = requested.clone();
    scope.spawn_local(async move {
        let mut replies = replies.into_iter();
        let mut stream = func_s.into_stream();
        while let Ok(Some(req)) = stream.try_next().await {
            if let fusb_function::UsbFunctionRequest::AllocResources {
                endpoints, responder, ..
            } = req
            {
                requested_clone.lock().unwrap().push(endpoints.len());
                let _ = match replies.next().expect("unexpected AllocResources call") {
                    Ok(ep_addrs) => {
                        let raw_ep_addrs: Vec<u8> =
                            ep_addrs.into_iter().map(EndpointAddress::get).collect();
                        responder.send(Ok((&[3], &raw_ep_addrs, &[5])))
                    }
                    Err(status) => responder.send(Err(status.into_raw())),
                };
            }
        }
    });
    requested
}

#[fuchsia::test]
async fn test_alloc_resources_with_interrupt_endpoints() {
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_alloc_with_interrupt"));
    let requested = spawn_alloc_resources_server(
        &scope,
        func_s,
        vec![Ok(vec![
            TEST_EP_IN_ADDR,
            TEST_EP_OUT_ADDR,
            TEST_EP_INTR_IN_ADDR,
            TEST_EP_INTR_OUT_ADDR,
        ])],
    );

    let resources =
        alloc_resources_with_fallback(&func_c.into_proxy(), "source and sink data").await.unwrap();
    assert_eq!(*requested.lock().unwrap(), vec![4]);
    assert_eq!(resources.interface_num, InterfaceNumber::new(3));
    assert_eq!(resources.interface_str_idx, StringDescriptorIndex::new(5));
    assert_eq!(
        [resources.bulk.ep_in_addr, resources.bulk.ep_out_addr],
        [TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR]
    );
    let intr = resources.interrupt.as_ref().unwrap();
    assert_eq!([intr.ep_in_addr, intr.ep_out_addr], [TEST_EP_INTR_IN_ADDR, TEST_EP_INTR_OUT_ADDR,]);
}

#[fuchsia::test]
async fn test_alloc_resources_falls_back_to_bulk_only() {
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_alloc_fallback"));
    let requested = spawn_alloc_resources_server(
        &scope,
        func_s,
        vec![Err(Status::NO_RESOURCES), Ok(vec![TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR])],
    );

    let resources =
        alloc_resources_with_fallback(&func_c.into_proxy(), "source and sink data").await.unwrap();
    // The first call asked for Bulk and Interrupt pairs, the retry for the Bulk pair alone.
    assert_eq!(*requested.lock().unwrap(), vec![4, 2]);
    assert_eq!(
        [resources.bulk.ep_in_addr, resources.bulk.ep_out_addr],
        [TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR]
    );
    assert!(resources.interrupt.is_none());
}

#[fuchsia::test]
async fn test_alloc_resources_does_not_retry_other_errors() {
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_alloc_no_retry"));
    let requested = spawn_alloc_resources_server(&scope, func_s, vec![Err(Status::BAD_STATE)]);

    // Only NO_RESOURCES triggers the Bulk-only retry; other failures are returned as is.
    let result = alloc_resources_with_fallback(&func_c.into_proxy(), "loop").await;
    assert_eq!(result.err(), Some(Status::BAD_STATE));
    assert_eq!(*requested.lock().unwrap(), vec![4]);
}

#[fuchsia::test]
async fn test_interface_descriptor_with_and_without_interrupt() {
    let dummy_pair = |ep_in_addr: EndpointAddress, ep_out_addr: EndpointAddress| {
        let (ep_in, _) = create_endpoints::<fusb_endpoint::EndpointMarker>();
        let (ep_out, _) = create_endpoints::<fusb_endpoint::EndpointMarker>();
        EndpointPair {
            ep_in: ep_in.into_proxy(),
            ep_in_addr,
            ep_out: ep_out.into_proxy(),
            ep_out_addr,
        }
    };
    let bulk_type = fusb_descriptor::EndpointType::Bulk.into_primitive();
    let intr_type = fusb_descriptor::EndpointType::Interrupt.into_primitive();
    let [mps_lo, mps_hi] = USB_ZERO_DEFAULT_MAX_PACKET_SIZE.get().to_le_bytes();
    let intf_desc_size = size_of::<InterfaceDescriptor>();
    let ep_desc_size = size_of::<EndpointDescriptor>();

    let mut resources = AllocatedResources {
        interface_num: InterfaceNumber::new(3),
        interface_str_idx: StringDescriptorIndex::new(5),
        bulk: dummy_pair(TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR),
        interrupt: Some(dummy_pair(TEST_EP_INTR_IN_ADDR, TEST_EP_INTR_OUT_ADDR)),
    };
    let desc = interface_descriptor(&resources, 2);
    assert_eq!(desc.len(), intf_desc_size + 4 * ep_desc_size);
    // bInterfaceNumber, bNumEndpoints, bInterfaceProtocol, and iInterface.
    assert_eq!([desc[2], desc[4], desc[7], desc[8]], [3, 4, 2, 5]);
    let ep_descs: Vec<&[u8]> = desc[intf_desc_size..].chunks(ep_desc_size).collect();
    assert_eq!(ep_descs[0], &[7, 5, TEST_EP_IN_ADDR.get(), bulk_type, mps_lo, mps_hi, 0]);
    assert_eq!(ep_descs[1], &[7, 5, TEST_EP_OUT_ADDR.get(), bulk_type, mps_lo, mps_hi, 0]);
    assert_eq!(
        ep_descs[2],
        &[
            7,
            5,
            TEST_EP_INTR_IN_ADDR.get(),
            intr_type,
            mps_lo,
            mps_hi,
            USB_ZERO_INTERRUPT_INTERVAL.get()
        ]
    );
    assert_eq!(
        ep_descs[3],
        &[
            7,
            5,
            TEST_EP_INTR_OUT_ADDR.get(),
            intr_type,
            mps_lo,
            mps_hi,
            USB_ZERO_INTERRUPT_INTERVAL.get()
        ]
    );

    resources.interrupt = None;
    let desc = interface_descriptor(&resources, 2);
    assert_eq!(desc.len(), intf_desc_size + 2 * ep_desc_size);
    assert_eq!(desc[4], 2); // bNumEndpoints
    let ep_descs: Vec<&[u8]> = desc[intf_desc_size..].chunks(ep_desc_size).collect();
    assert_eq!(ep_descs[0], &[7, 5, TEST_EP_IN_ADDR.get(), bulk_type, mps_lo, mps_hi, 0]);
    assert_eq!(ep_descs[1], &[7, 5, TEST_EP_OUT_ADDR.get(), bulk_type, mps_lo, mps_hi, 0]);
}

#[fuchsia::test]
async fn test_bulk_only_device() {
    let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
    let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
    let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let scope = Arc::new(fasync::Scope::new_with_name("test_bulk_only_device"));

    #[derive(Default)]
    struct RecordedFunctionCalls {
        configured: Vec<EndpointAddress>,
        disabled: Vec<EndpointAddress>,
        cleared_stalls: Vec<EndpointAddress>,
    }
    let recorded = Arc::new(Mutex::new(RecordedFunctionCalls::default()));
    let recorded_clone = recorded.clone();
    scope.spawn_local(async move {
        let mut stream = func_s.into_stream();
        while let Ok(Some(req)) = stream.try_next().await {
            match req {
                fusb_function::UsbFunctionRequest::ConfigureEndpoint {
                    endpoint_address,
                    responder,
                    ..
                } => {
                    recorded_clone.lock().unwrap().configured.push(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    );
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::DisableEndpoint {
                    endpoint_address,
                    responder,
                } => {
                    recorded_clone.lock().unwrap().disabled.push(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    );
                    let _ = responder.send(Ok(()));
                }
                fusb_function::UsbFunctionRequest::EndpointClearStall {
                    endpoint_address,
                    responder,
                } => {
                    recorded_clone.lock().unwrap().cleared_stalls.push(
                        EndpointAddress::try_from(endpoint_address)
                            .expect("valid endpoint address"),
                    );
                    let _ = responder.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    for ep_s in [ep_in_s, ep_out_s] {
        scope.spawn_local(run_mock_endpoint(
            ep_s.into_stream(),
            Default::default(),
            mpsc::unbounded().1,
            mpsc::unbounded().0,
            scope.clone(),
        ));
    }
    let f_p = func_c.into_proxy();
    let bulk_pair = bulk_eps(ep_in_c.into_proxy(), ep_out_c.into_proxy());
    scope.spawn_local(async move {
        UsbZeroFunctionDevice::new(f_p, bulk_pair, None, TEST_INTERFACE_NUM, TestMode::Loopback)
            .handle_requests(iface_s.into_stream())
            .await;
    });

    let proxy = iface_c.into_proxy();
    assert_eq!(proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(), Ok(()));
    assert_eq!(recorded.lock().unwrap().configured, vec![TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR]);

    // SetInterface(0, 0) only touches the Bulk endpoints.
    assert_eq!(proxy.set_interface(0, 0).await.unwrap(), Ok(()));
    assert_eq!(recorded.lock().unwrap().cleared_stalls, vec![TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR]);

    // Interrupt scatter-gather targets are rejected, while Bulk ones still work.
    for (w_index, expected) in
        [(SG_TARGET_INTERRUPT, Err(Status::NOT_SUPPORTED.into_raw())), (SG_TARGET_BULK, Ok(vec![]))]
    {
        let reset_sg = fusb_descriptor::UsbSetup {
            bm_request_type: USB_TYPE_VENDOR_OUT.get(),
            b_request: VendorRequest::ConfigureScatterGather as u8,
            w_value: 0,
            w_index,
            w_length: 0,
        };
        assert_eq!(proxy.control(&reset_sg, &[]).await.unwrap(), expected);
    }

    recorded.lock().unwrap().disabled.clear();
    assert_eq!(proxy.set_configured(false, fusb_descriptor::UsbSpeed::High).await.unwrap(), Ok(()));
    assert_eq!(recorded.lock().unwrap().disabled, vec![TEST_EP_IN_ADDR, TEST_EP_OUT_ADDR]);
}

#[fuchsia::test]
async fn test_register_vmo_infos_unregisters_on_partial_or_invalid_response() {
    let cases: &[(&str, u64, usize, &[Option<u64>], bool, &[u64])] = &[
        ("partial_count", 1, 4, &[Some(1), Some(2)], true, &[1, 2]),
        ("id_mismatch", 10, 2, &[Some(10), Some(99)], true, &[10, 99]),
        ("missing_vmo", 1, 2, &[Some(1), Some(2)], false, &[1, 2]),
    ];

    for &(name, base_id, count, returned_ids, include_all_vmos, expected_rollback) in cases {
        let (ep_client, ep_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
        let unregistered = Arc::new(Mutex::new(Vec::<Vec<u64>>::new()));
        let unregistered_clone = unregistered.clone();
        let returned_ids = returned_ids.to_vec();

        let _server = fasync::Task::local(async move {
            let mut stream = ep_server.into_stream();
            while let Ok(Some(req)) = stream.try_next().await {
                match req {
                    fusb_endpoint::EndpointRequest::UnregisterVmos { vmo_ids, responder } => {
                        unregistered_clone.lock().unwrap().push(vmo_ids);
                        let _ = responder.send(&[], &[]);
                    }
                    fusb_endpoint::EndpointRequest::RegisterVmos { responder, .. } => {
                        let handles = returned_ids
                            .iter()
                            .enumerate()
                            .map(|(i, &id)| {
                                let vmo = if include_all_vmos || i == 0 {
                                    Some(zx::Vmo::create(4096).unwrap())
                                } else {
                                    None
                                };
                                fusb_endpoint::VmoHandle { id, vmo, ..Default::default() }
                            })
                            .collect();
                        let _ = responder.send(handles);
                    }
                    _ => {}
                }
            }
        });

        let result = register_vmos(&ep_client.into_proxy(), VmoId::new(base_id), count, 4096).await;
        assert_eq!(result, Err(Status::INTERNAL), "case {name}");

        let calls = unregistered.lock().unwrap();
        assert_eq!(
            calls.len(),
            2,
            "case {name}: expected pre-cleanup and rollback UnregisterVmos calls, got {calls:?}"
        );
        assert_eq!(calls[1], expected_rollback, "case {name}");
    }
}

#[fuchsia::test]
async fn test_register_vmo_infos_with_client_supplied_vmos() {
    let (ep_client, ep_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let state = Arc::new(Mutex::new(MockEndpointState::default()));
    let (_comp_tx, comp_rx) = mpsc::unbounded();
    let (event_tx, mut event_rx) = mpsc::unbounded();
    let scope = Arc::new(fasync::Scope::new_with_name("test_client_supplied_vmos"));

    scope.spawn_local(run_mock_endpoint(
        ep_server.into_stream(),
        state.clone(),
        comp_rx,
        event_tx,
        scope.clone(),
    ));

    let proxy = ep_client.into_proxy();
    let vmo_a = zx::Vmo::create(4096).unwrap();
    let vmo_b = zx::Vmo::create(4096).unwrap();
    vmo_a.write(b"alpha", 0).unwrap();
    vmo_b.write(b"bravo", 0).unwrap();
    let koid_a = vmo_a.koid().unwrap();
    let koid_b = vmo_b.koid().unwrap();

    // Pass out-of-order IDs to verify register_vmo_infos derives expected IDs from `vmo_infos`
    // and returns handles sorted by ID.
    let vmo_infos = vec![
        fusb_endpoint::VmoInfo {
            id: Some(20),
            vmo: Some(vmo_b.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ..Default::default()
        },
        fusb_endpoint::VmoInfo {
            id: Some(10),
            vmo: Some(vmo_a.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ..Default::default()
        },
    ];
    let registered = register_vmo_infos(&proxy, vmo_infos).await.expect("register_vmo_infos");
    assert_eq!(event_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(registered.len(), 2);
    assert_eq!(registered[0].koid().unwrap(), koid_a);
    assert_eq!(registered[1].koid().unwrap(), koid_b);

    let mut buf = [0u8; 5];
    registered[0].read(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"alpha");
    registered[1].read(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"bravo");

    // Verify missing and duplicate IDs in `vmo_infos` are rejected up front.
    assert_eq!(
        register_vmo_infos(
            &proxy,
            vec![fusb_endpoint::VmoInfo { id: None, size: Some(4096), ..Default::default() }],
        )
        .await,
        Err(Status::INVALID_ARGS)
    );
    assert_eq!(
        register_vmo_infos(
            &proxy,
            vec![
                fusb_endpoint::VmoInfo { id: Some(5), size: Some(4096), ..Default::default() },
                fusb_endpoint::VmoInfo { id: Some(5), size: Some(4096), ..Default::default() },
            ],
        )
        .await,
        Err(Status::INVALID_ARGS)
    );
}

#[test]
fn test_sg_region_clamping_boundaries() {
    let make_completion = |regions: Vec<(u64, u64)>| fusb_endpoint::Completion {
        request: Some(fusb_request::Request {
            data: Some(
                regions
                    .into_iter()
                    .map(|(offset, size)| fusb_request::BufferRegion {
                        vmo_id: Some(1),
                        offset: Some(offset),
                        size: Some(size),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut scratch = vec![ScatterGatherRegion { offset: 99, size: 99 }];

    // Missing request data clears the scratch buffer.
    compute_out_actual_regions(&fusb_endpoint::Completion::default(), 512, 4096, &mut scratch);
    assert!(scratch.is_empty());

    // Zero actual_bytes yields empty output.
    let c = make_completion(vec![(0, 1024)]);
    compute_out_actual_regions(&c, 0, 4096, &mut scratch);
    assert!(scratch.is_empty());

    // Partial tail across multiple regions, skipping zero-size regions.
    let c = make_completion(vec![(100, 0), (200, 300), (1000, 500), (2000, 500)]);
    compute_out_actual_regions(&c, 450, 4096, &mut scratch);
    assert_eq!(
        scratch,
        vec![
            ScatterGatherRegion { offset: 200, size: 300 },
            ScatterGatherRegion { offset: 1000, size: 150 },
        ]
    );

    // Region straddling vmo_size is clamped to `vmo_size - offset`, and offset >= vmo_size stops.
    let c = make_completion(vec![(3800, 500), (4096, 200), (0, 100)]);
    compute_out_actual_regions(&c, 1000, 4096, &mut scratch);
    assert_eq!(scratch, vec![ScatterGatherRegion { offset: 3800, size: 296 }]);

    // actual_bytes exceeding vmo_size is capped at vmo_size.
    let c = make_completion(vec![(0, 8192)]);
    compute_out_actual_regions(&c, 8192, 4096, &mut scratch);
    assert_eq!(scratch, vec![ScatterGatherRegion { offset: 0, size: 4096 }]);

    // Empty in_regions defaults to [0, payload_len.min(vmo_size)).
    let default_sg = ScatterGatherConfig::default();
    compute_in_target_regions(&default_sg, 0, 4096, &mut scratch);
    assert!(scratch.is_empty());
    compute_in_target_regions(&default_sg, 6000, 4096, &mut scratch);
    assert_eq!(scratch, vec![ScatterGatherRegion { offset: 0, size: 4096 }]);

    // Configured in_regions: clamped to both total region capacity and vmo_size boundary.
    let sg = ScatterGatherConfig {
        in_regions: vec![
            ScatterGatherRegion { offset: 512, size: 0 },
            ScatterGatherRegion { offset: 1024, size: 1000 },
            ScatterGatherRegion { offset: 3900, size: 500 },
            ScatterGatherRegion { offset: 5000, size: 500 },
        ],
        ..Default::default()
    };
    compute_in_target_regions(&sg, 3000, 4096, &mut scratch);
    assert_eq!(
        scratch,
        vec![
            ScatterGatherRegion { offset: 1024, size: 1000 },
            ScatterGatherRegion { offset: 3900, size: 196 },
        ]
    );

    // Payload smaller than first region clamps cleanly and reuses the same scratch Vec.
    compute_in_target_regions(&sg, 250, 4096, &mut scratch);
    assert_eq!(scratch, vec![ScatterGatherRegion { offset: 1024, size: 250 }]);
}

#[fuchsia::test]
async fn test_zero_copy_shared_vmo_pipeline_and_symmetric_sg() {
    let (ep_in_client, ep_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (ep_out_client, ep_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let state_in = Arc::new(Mutex::new(MockEndpointState::default()));
    let state_out = Arc::new(Mutex::new(MockEndpointState::default()));

    let (comp_in_tx, comp_in_rx) = mpsc::unbounded();
    let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
    let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
    let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

    let scope = Arc::new(fasync::Scope::new_with_name("test_zero_copy_pipeline"));
    scope.spawn_local(run_mock_endpoint(
        ep_in_server.into_stream(),
        state_in.clone(),
        comp_in_rx,
        event_in_tx,
        scope.clone(),
    ));
    scope.spawn_local(run_mock_endpoint(
        ep_out_server.into_stream(),
        state_out.clone(),
        comp_out_rx,
        event_out_tx,
        scope.clone(),
    ));

    let sg_config = Rc::new(RefCell::new(ScatterGatherConfig {
        out_regions: vec![
            ScatterGatherRegion { offset: 4096, size: 1024 },
            ScatterGatherRegion { offset: 12288, size: 1024 },
        ],
        in_regions: vec![
            ScatterGatherRegion { offset: 4096, size: 1024 },
            ScatterGatherRegion { offset: 12288, size: 1024 },
        ],
        in_short_zlp: false,
        in_flight_out: 0,
        requeue_on_cancel: false,
    }));

    let mut registered_vmo_count = 0;
    let _task = run_loopback(
        ep_in_client.into_proxy(),
        ep_out_client.into_proxy(),
        &mut registered_vmo_count,
        DEFAULT_VMO_SIZE,
        sg_config,
        PipeType::Bulk,
    )
    .await
    .expect("run_loopback");
    assert_eq!(registered_vmo_count, LOOPBACK_POOL_DEPTH);

    assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    // Verify all LOOPBACK_POOL_DEPTH (32) slots share identical kernel VMO koids across ep_out and
    // ep_in.
    {
        let out_lock = state_out.lock().unwrap();
        let in_lock = state_in.lock().unwrap();
        assert_eq!(out_lock.vmos.len(), LOOPBACK_POOL_DEPTH);
        assert_eq!(in_lock.vmos.len(), LOOPBACK_POOL_DEPTH);
        for slot in 0..LOOPBACK_POOL_DEPTH as u64 {
            let out_vmo = out_lock.vmos.get(&(USB_ZERO_OUT_VMO_ID.get() + slot)).unwrap();
            let in_vmo = in_lock.vmos.get(&(USB_ZERO_IN_VMO_ID.get() + slot)).unwrap();
            assert_eq!(out_vmo.koid().unwrap(), in_vmo.koid().unwrap());
        }
    }

    // Complete all LOOPBACK_OUT_DEPTH (16) initial OUT requests in one batch while holding IN
    // completions: slots 0..16 should transition directly onto ep_in (batched) while slots 16..32
    // immediately replenish ep_out back to LOOPBACK_OUT_DEPTH (16).
    let initial_out_batch: Vec<fusb_endpoint::Completion> = {
        let mut out_lock = state_out.lock().unwrap();
        assert_eq!(out_lock.requests.len(), LOOPBACK_OUT_DEPTH);
        for (slot, req) in out_lock.requests.iter().enumerate() {
            let vmo = out_lock.vmos.get(&(USB_ZERO_OUT_VMO_ID.get() + slot as u64)).unwrap();
            vmo.write(&[slot as u8; 1024], 4096).unwrap();
            vmo.write(&[(slot as u8).wrapping_add(0x80); 500], 12288).unwrap();
            assert_eq!(
                req.data.as_ref().unwrap()[0].buffer,
                Some(fusb_request::Buffer::VmoId(USB_ZERO_OUT_VMO_ID.get() + slot as u64))
            );
        }
        out_lock
            .requests
            .drain(..)
            .map(|req| fusb_endpoint::Completion {
                request: Some(req),
                status: Some(zx::sys::ZX_OK),
                transfer_size: Some(1524),
                ..Default::default()
            })
            .collect()
    };

    comp_out_tx.unbounded_send(initial_out_batch).unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    // Verify ep_in received all LOOPBACK_OUT_DEPTH (16) zero-copy multi-region requests
    // (slots 0..16) and ep_out was immediately replenished with slots 16..32.
    let in_completions: Vec<fusb_endpoint::Completion> = {
        let mut in_lock = state_in.lock().unwrap();
        assert_eq!(in_lock.requests.len(), LOOPBACK_OUT_DEPTH);
        for (slot, req) in in_lock.requests.iter().enumerate() {
            let regions = req.data.as_ref().unwrap();
            assert_eq!(regions.len(), 2);
            assert_eq!(
                regions[0].buffer,
                Some(fusb_request::Buffer::VmoId(USB_ZERO_IN_VMO_ID.get() + slot as u64))
            );
            assert_eq!(regions[0].offset, Some(4096));
            assert_eq!(regions[0].size, Some(1024));
            assert_eq!(regions[1].offset, Some(12288));
            assert_eq!(regions[1].size, Some(500));

            let in_vmo = in_lock.vmos.get(&(USB_ZERO_IN_VMO_ID.get() + slot as u64)).unwrap();
            let mut buf0 = [0u8; 1024];
            let mut buf1 = [0u8; 500];
            in_vmo.read(&mut buf0, 4096).unwrap();
            in_vmo.read(&mut buf1, 12288).unwrap();
            assert_eq!(buf0, [slot as u8; 1024]);
            assert_eq!(buf1, [(slot as u8).wrapping_add(0x80); 500]);
        }
        in_lock
            .requests
            .drain(..)
            .map(|req| fusb_endpoint::Completion {
                request: Some(req),
                status: Some(zx::sys::ZX_OK),
                transfer_size: Some(1524),
                ..Default::default()
            })
            .collect()
    };

    let second_out_batch: Vec<fusb_endpoint::Completion> = {
        let mut out_lock = state_out.lock().unwrap();
        assert_eq!(out_lock.requests.len(), LOOPBACK_OUT_DEPTH);
        for (i, req) in out_lock.requests.iter().enumerate() {
            let expected_slot = (LOOPBACK_OUT_DEPTH + i) as u64;
            assert_eq!(
                req.data.as_ref().unwrap()[0].buffer,
                Some(fusb_request::Buffer::VmoId(USB_ZERO_OUT_VMO_ID.get() + expected_slot))
            );
        }
        out_lock
            .requests
            .drain(..)
            .map(|req| fusb_endpoint::Completion {
                request: Some(req),
                status: Some(zx::sys::ZX_OK),
                transfer_size: Some(1524),
                ..Default::default()
            })
            .collect()
    };

    // Complete IN batch so slots 0..16 sit ready in ep_in's channel, then complete the second OUT
    // batch (slots 16..32). With free_slots empty, the loopback task must burst-harvest slots
    // 0..16 from ep_in and recycle them back onto ep_out.
    comp_in_tx.unbounded_send(in_completions).unwrap();
    comp_out_tx.unbounded_send(second_out_batch).unwrap();
    assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
    assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

    {
        let in_lock = state_in.lock().unwrap();
        assert_eq!(in_lock.requests.len(), LOOPBACK_OUT_DEPTH);
        for (i, req) in in_lock.requests.iter().enumerate() {
            let expected_slot = (LOOPBACK_OUT_DEPTH + i) as u64;
            assert_eq!(
                req.data.as_ref().unwrap()[0].buffer,
                Some(fusb_request::Buffer::VmoId(USB_ZERO_IN_VMO_ID.get() + expected_slot))
            );
        }
    }
    {
        let out_lock = state_out.lock().unwrap();
        assert_eq!(out_lock.requests.len(), LOOPBACK_OUT_DEPTH);
        for (slot, req) in out_lock.requests.iter().enumerate() {
            assert_eq!(
                req.data.as_ref().unwrap()[0].buffer,
                Some(fusb_request::Buffer::VmoId(USB_ZERO_OUT_VMO_ID.get() + slot as u64))
            );
        }
    }
}

#[fuchsia::test]
async fn test_configure_scatter_gather_under_in_backpressure() {
    // Exercise both partial IN backpressure (26 IN / 6 OUT) and full IN backpressure
    // (32 IN / 0 OUT) where `free_slots` is empty when ConfigureScatterGather runs.
    for in_backpressure_count in [26usize, LOOPBACK_POOL_DEPTH] {
        let (iface_c, iface_s) = create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();
        let (func_c, func_s) = create_endpoints::<fusb_function::UsbFunctionMarker>();
        let (ep_in_c, ep_in_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();
        let (ep_out_c, ep_out_s) = create_endpoints::<fusb_endpoint::EndpointMarker>();

        let state_in = Arc::new(Mutex::new(MockEndpointState::default()));
        let state_out = Arc::new(Mutex::new(MockEndpointState::default()));
        let (_comp_in_tx, comp_in_rx) = mpsc::unbounded();
        let (comp_out_tx, comp_out_rx) = mpsc::unbounded();
        let (event_in_tx, mut event_in_rx) = mpsc::unbounded();
        let (event_out_tx, mut event_out_rx) = mpsc::unbounded();

        let scope = Arc::new(fasync::Scope::new_with_name("test_sg_under_in_backpressure"));
        scope.spawn_local(run_mock_function(func_s.into_stream()));
        scope.spawn_local(run_mock_endpoint(
            ep_in_s.into_stream(),
            state_in.clone(),
            comp_in_rx,
            event_in_tx,
            scope.clone(),
        ));
        scope.spawn_local(run_mock_endpoint(
            ep_out_s.into_stream(),
            state_out.clone(),
            comp_out_rx,
            event_out_tx,
            scope.clone(),
        ));

        let f_p = func_c.into_proxy();
        let bulk_pair = bulk_eps(ep_in_c.into_proxy(), ep_out_c.into_proxy());
        scope.spawn_local(async move {
            UsbZeroFunctionDevice::new(
                f_p,
                bulk_pair,
                None,
                TEST_INTERFACE_NUM,
                TestMode::Loopback,
            )
            .handle_requests(iface_s.into_stream())
            .await;
        });

        let proxy = iface_c.into_proxy();
        assert_eq!(
            proxy.set_configured(true, fusb_descriptor::UsbSpeed::High).await.unwrap(),
            Ok(())
        );
        assert_eq!(event_out_rx.next().await, Some(MockEvent::VmoRegistered));
        assert_eq!(event_in_rx.next().await, Some(MockEvent::VmoRegistered));
        assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));

        // Drive `in_backpressure_count` OUT completions without completing any IN requests so
        // `free_slots` empties and `in_flight_out` drops to `LOOPBACK_POOL_DEPTH - count`.
        let mut pushed_to_in = 0;
        while pushed_to_in < in_backpressure_count {
            let batch: Vec<_> = {
                let mut out_lock = state_out.lock().unwrap();
                let take = (in_backpressure_count - pushed_to_in).min(out_lock.requests.len());
                assert!(take > 0);
                out_lock
                    .requests
                    .drain(..take)
                    .map(|req| fusb_endpoint::Completion {
                        request: Some(req),
                        status: Some(zx::sys::ZX_OK),
                        transfer_size: Some(64),
                        ..Default::default()
                    })
                    .collect()
            };
            pushed_to_in += batch.len();
            comp_out_tx.unbounded_send(batch).unwrap();
            assert_eq!(event_in_rx.next().await, Some(MockEvent::RequestQueued));
            if pushed_to_in <= LOOPBACK_OUT_DEPTH {
                assert_eq!(event_out_rx.next().await, Some(MockEvent::RequestQueued));
            }
        }

        assert_eq!(state_in.lock().unwrap().requests.len(), in_backpressure_count);
        assert_eq!(
            state_out.lock().unwrap().requests.len(),
            LOOPBACK_POOL_DEPTH - in_backpressure_count
        );

        // Configure a new scatter-gather layout while ep_in holds `in_backpressure_count` slots.
        let mut sg_payload = Vec::new();
        sg_payload.extend_from_slice(&1u16.to_le_bytes()); // num_out = 1
        sg_payload.extend_from_slice(&1u16.to_le_bytes()); // num_in = 1
        for (offset, size) in [(4096u32, 1024u32), (4096u32, 1024u32)] {
            sg_payload.extend_from_slice(&offset.to_le_bytes());
            sg_payload.extend_from_slice(&size.to_le_bytes());
        }
        let sg_setup = fusb_descriptor::UsbSetup {
            bm_request_type: USB_TYPE_VENDOR_OUT.get(),
            b_request: VendorRequest::ConfigureScatterGather as u8,
            w_value: 0,
            w_index: 0,
            w_length: sg_payload.len() as u16,
        };
        assert_eq!(proxy.control(&sg_setup, &sg_payload).await.unwrap(), Ok(vec![]));

        // Before ConfigureScatterGather returns, ep_in must be drained and ep_out must be
        // restored to full LOOPBACK_OUT_DEPTH with the new scatter-gather regions.
        assert!(state_in.lock().unwrap().requests.is_empty());
        {
            let out_lock = state_out.lock().unwrap();
            assert_eq!(
                out_lock.requests.len(),
                LOOPBACK_OUT_DEPTH,
                "case in_backpressure_count={in_backpressure_count}"
            );
            for req in &out_lock.requests {
                let regions = req.data.as_ref().unwrap();
                assert_eq!(regions.len(), 1);
                assert_eq!(regions[0].offset, Some(4096));
                assert_eq!(regions[0].size, Some(1024));
            }
        }
    }
}
