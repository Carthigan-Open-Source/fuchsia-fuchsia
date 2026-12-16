// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fidl_clientsuite::{
    AjarTargetEvent, AjarTargetEventReport, AjarTargetEventReporterSynchronousProxy,
    AjarTargetSynchronousProxy, BindingsProperties, ByteAndHandleCount,
    ByteAndHandleCountResultClassification, CLIENT_SUITE_VERSION, ChildTargetMarker,
    ClosedClientSessionRequest, ClosedTargetEvent, ClosedTargetEventReport,
    ClosedTargetEventReporterSynchronousProxy, ClosedTargetSynchronousProxy,
    CountResultClassification, Empty, EmptyResultClassification,
    EmptyResultWithErrorClassification, FidlErrorKind, IoStyle, NonEmptyPayload,
    NonEmptyResultClassification, NonEmptyResultWithErrorClassification, OpenClientSessionRequest,
    OpenTargetEvent, OpenTargetEventReport, OpenTargetEventReporterSynchronousProxy,
    OpenTargetSynchronousProxy, RightsResultClassification, RunnerRequest, RunnerRequestStream,
    TableResultClassification, Test, UnionResultClassification, UnknownEvent,
};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use futures::prelude::*;
use rust_util::{classify_error_as, method_name};

const DISABLED_TESTS: &[Test] = &[
    // TODO(https://fxbug.dev/42083366): Should reject flexible unknown-method response with
    // strict dynamic flag.
    Test::TwoWayFlexibleSendMismatchedStrictnessUnknownMethodResponse,
    Test::TwoWayFlexibleErrorSyntaxSendMismatchedStrictnessUnknownMethodResponse,
    // TODO(https://fxbug.dev/42153053): Sync two-way calls use zx_channel_call, which ignores
    // txid == 0 epitaphs and returns ZX_ERR_PEER_CLOSED.
    Test::ReceiveEpitaphDuringTwoWayCallOk,
    Test::ReceiveEpitaphDuringTwoWayCallError,
    Test::ReceiveEpitaphBeforeTwoWayCall,
    // Sync wait_for_event borrows the channel and returns the epitaph error without closing the
    // underlying channel handle.
    Test::ReceiveEpitaphClosesImmediatelyIgnoringTrailingMessages,
    // Rust sync wait_for_event checks is_epitaph() before tx_id == 0 and passes an empty handle
    // slice to EpitaphBody decoding.
    Test::ReceiveEpitaphNonZeroTxid,
    Test::ReceiveEpitaphWithHandle,
    // Rust sync send_query reads reply handles into a [MaybeUninit<zx::HandleInfo>; 64] array
    // and leaks unconsumed extra handles on decode error.
    Test::ServerSendsTooManyHandles,
    Test::ReceiveResponseNoPayloadExtraHandle,
];

async fn handle_runner_request(request: RunnerRequest) {
    match request {
        // =====================================================================
        //      Test management methods
        // =====================================================================
        RunnerRequest::CheckAlive { responder } => {
            responder.send().unwrap();
        }
        RunnerRequest::GetVersion { responder } => {
            responder.send(CLIENT_SUITE_VERSION).unwrap();
        }
        RunnerRequest::IsTestEnabled { test, responder } => {
            responder.send(!DISABLED_TESTS.contains(&test)).unwrap();
        }
        RunnerRequest::GetBindingsProperties { responder } => {
            responder
                .send(&BindingsProperties { io_style: Some(IoStyle::Sync), ..Default::default() })
                .unwrap();
        }

        // =====================================================================
        //      Closed target methods
        // =====================================================================
        RunnerRequest::CallTwoWayNoPayload { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_no_payload(zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayStructPayload { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_struct_payload(zx::MonotonicInstant::INFINITE) {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayTablePayload { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_table_payload(zx::MonotonicInstant::INFINITE) {
                Ok(payload) => {
                    responder.send(&TableResultClassification::Success(payload)).unwrap()
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayUnionPayload { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_union_payload(zx::MonotonicInstant::INFINITE) {
                Ok(payload) => {
                    responder.send(&UnionResultClassification::Success(payload)).unwrap()
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayStructPayloadErr { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_struct_payload_err(zx::MonotonicInstant::INFINITE) {
                Ok(Ok(some_field)) => responder
                    .send(&NonEmptyResultWithErrorClassification::Success(NonEmptyPayload {
                        some_field,
                    }))
                    .unwrap(),
                Ok(Err(application_err)) => responder
                    .send(&NonEmptyResultWithErrorClassification::ApplicationError(application_err))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayStructRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_struct_request(request.some_field, zx::MonotonicInstant::INFINITE)
            {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayTableRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_table_request(&request, zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayUnionRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.two_way_union_request(&request, zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayNoRequest { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.one_way_no_request() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayStructRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.one_way_struct_request(request.some_field) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayTableRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.one_way_table_request(&request) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayUnionRequest { target, request, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.one_way_union_request(&request) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceivePlainHandle { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.receive_plain_handle(zx::MonotonicInstant::INFINITE) {
                Ok(handle) => {
                    let rights = handle.basic_info().unwrap().rights;
                    responder.send(&RightsResultClassification::Success(rights)).unwrap();
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveSignalableEvent { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.receive_signalable_event(zx::MonotonicInstant::INFINITE) {
                Ok(event) => {
                    let rights = event.basic_info().unwrap().rights;
                    responder.send(&RightsResultClassification::Success(rights)).unwrap();
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendTransferableSignalableEvent { target, handle, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.send_transferable_signalable_event(
                zx::Event::from(handle),
                zx::MonotonicInstant::INFINITE,
            ) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNByteVector { target, n, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            let bytes = vec![0u8; n.try_into().unwrap()];
            match client.send_byte_vector(&bytes, zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNHandleVector { target, n, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            let handles: Vec<zx::Event> = (0..n).map(|_| zx::Event::create()).collect();
            match client.send_handle_vector(handles, zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveByteVector { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.receive_byte_vector(zx::MonotonicInstant::INFINITE) {
                Ok(vec) => responder
                    .send(&CountResultClassification::Success(vec.len().try_into().unwrap()))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveHandleVector { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.receive_handle_vector(zx::MonotonicInstant::INFINITE) {
                Ok(vec) => responder
                    .send(&CountResultClassification::Success(vec.len().try_into().unwrap()))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNByteAndMHandleVectors { target, n_bytes, n_handles, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            let bytes = vec![0u8; n_bytes.try_into().unwrap()];
            let handles: Vec<zx::Event> = (0..n_handles).map(|_| zx::Event::create()).collect();
            match client.send_byte_and_handle_vectors(
                &bytes,
                handles,
                zx::MonotonicInstant::INFINITE,
            ) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveByteAndHandleVectors { target, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            match client.receive_byte_and_handle_vectors(zx::MonotonicInstant::INFINITE) {
                Ok((bytes, handles)) => responder
                    .send(&ByteAndHandleCountResultClassification::Success(ByteAndHandleCount {
                        byte_count: bytes.len().try_into().unwrap(),
                        handle_count: handles.len().try_into().unwrap(),
                    }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallPipelinedChild { target, v, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            let (child_proxy, child_server) =
                fidl::endpoints::create_sync_proxy::<ChildTargetMarker>();
            if let Err(err) = client.open_child(child_server) {
                responder.send(&classify_error_as(err)).unwrap();
                return;
            }
            match child_proxy.echo(v, zx::MonotonicInstant::INFINITE) {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }

        // =====================================================================
        //      Ajar target methods
        // =====================================================================
        RunnerRequest::CallAjarStrictTwoWay { target, responder } => {
            let client = AjarTargetSynchronousProxy::new(target.into_channel());
            match client.strict_two_way(zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }

        // =====================================================================
        //      Open target methods
        // =====================================================================
        RunnerRequest::CallStrictOneWay { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.strict_one_way() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleOneWay { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.flexible_one_way() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWay { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.strict_two_way(zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWayFields { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.strict_two_way_fields(zx::MonotonicInstant::INFINITE) {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWayErr { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.strict_two_way_err(zx::MonotonicInstant::INFINITE) {
                Ok(Ok(())) => {
                    responder.send(&EmptyResultWithErrorClassification::Success(Empty)).unwrap()
                }
                Ok(Err(application_err)) => responder
                    .send(&EmptyResultWithErrorClassification::ApplicationError(application_err))
                    .unwrap(),
                Err(fidl_err) => responder.send(&classify_error_as(fidl_err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWayFieldsErr { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.strict_two_way_fields_err(zx::MonotonicInstant::INFINITE) {
                Ok(Ok(some_field)) => responder
                    .send(&NonEmptyResultWithErrorClassification::Success(NonEmptyPayload {
                        some_field,
                    }))
                    .unwrap(),
                Ok(Err(application_err)) => responder
                    .send(&NonEmptyResultWithErrorClassification::ApplicationError(application_err))
                    .unwrap(),
                Err(fidl_err) => responder.send(&classify_error_as(fidl_err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWay { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.flexible_two_way(zx::MonotonicInstant::INFINITE) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWayFields { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.flexible_two_way_fields(zx::MonotonicInstant::INFINITE) {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWayErr { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.flexible_two_way_err(zx::MonotonicInstant::INFINITE) {
                Ok(Ok(())) => {
                    responder.send(&EmptyResultWithErrorClassification::Success(Empty)).unwrap()
                }
                Ok(Err(application_err)) => responder
                    .send(&EmptyResultWithErrorClassification::ApplicationError(application_err))
                    .unwrap(),
                Err(fidl_err) => responder.send(&classify_error_as(fidl_err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWayFieldsErr { target, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            match client.flexible_two_way_fields_err(zx::MonotonicInstant::INFINITE) {
                Ok(Ok(some_field)) => responder
                    .send(&NonEmptyResultWithErrorClassification::Success(NonEmptyPayload {
                        some_field,
                    }))
                    .unwrap(),
                Ok(Err(application_err)) => responder
                    .send(&NonEmptyResultWithErrorClassification::ApplicationError(application_err))
                    .unwrap(),
                Err(fidl_err) => responder.send(&classify_error_as(fidl_err)).unwrap(),
            }
        }

        // =====================================================================
        //      Event handling methods
        // =====================================================================
        RunnerRequest::ReceiveClosedEvents { target, reporter, responder } => {
            let client = ClosedTargetSynchronousProxy::new(target.into_channel());
            let reporter = ClosedTargetEventReporterSynchronousProxy::new(reporter.into_channel());
            std::thread::spawn(move || {
                println!("Listening for ClosedTarget events...");
                loop {
                    let event = client.wait_for_event(zx::MonotonicInstant::INFINITE);
                    match &event {
                        Ok(event) => {
                            println!("Received ClosedTarget event: {}", method_name(event))
                        }
                        Err(err) => println!("Failed reading ClosedTarget event: {}", err),
                    }
                    match event {
                        Ok(ClosedTargetEvent::OnEventNoPayload {}) => reporter
                            .report_event(&ClosedTargetEventReport::OnEventNoPayload(Empty))
                            .unwrap(),
                        Ok(ClosedTargetEvent::OnEventStructPayload { some_field }) => reporter
                            .report_event(&ClosedTargetEventReport::OnEventStructPayload(
                                NonEmptyPayload { some_field },
                            ))
                            .unwrap(),
                        Ok(ClosedTargetEvent::OnEventTablePayload { payload }) => reporter
                            .report_event(&ClosedTargetEventReport::OnEventTablePayload(payload))
                            .unwrap(),
                        Ok(ClosedTargetEvent::OnEventUnionPayload { payload }) => reporter
                            .report_event(&ClosedTargetEventReport::OnEventUnionPayload(payload))
                            .unwrap(),
                        Ok(ClosedTargetEvent::OnEventSignalableEvent { handle }) => {
                            let rights = handle.basic_info().unwrap().rights;
                            reporter
                                .report_event(&ClosedTargetEventReport::OnEventSignalableEvent(
                                    rights,
                                ))
                                .unwrap();
                        }
                        Err(fidl_err @ fidl::Error::ClientEvent(_))
                        | Err(fidl_err @ fidl::Error::ClientChannelClosed { .. }) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                            break;
                        }
                        Err(fidl_err) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                        }
                    }
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter
                    .into_channel()
                    .as_handle_ref()
                    .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE);
            });
            responder.send().unwrap();
        }
        RunnerRequest::ReceiveAjarEvents { target, reporter, responder } => {
            let client = AjarTargetSynchronousProxy::new(target.into_channel());
            let reporter = AjarTargetEventReporterSynchronousProxy::new(reporter.into_channel());
            std::thread::spawn(move || {
                println!("Listening for AjarTarget events...");
                loop {
                    let event = client.wait_for_event(zx::MonotonicInstant::INFINITE);
                    match &event {
                        Ok(event) => println!("Received AjarTarget event: {}", method_name(event)),
                        Err(err) => println!("Failed reading AjarTarget event: {}", err),
                    }
                    match event {
                        Ok(AjarTargetEvent::StrictEvent {}) => reporter
                            .report_event(&AjarTargetEventReport::StrictEvent(Empty))
                            .unwrap(),
                        Ok(AjarTargetEvent::FlexibleEvent {}) => reporter
                            .report_event(&AjarTargetEventReport::FlexibleEvent(Empty))
                            .unwrap(),
                        Ok(AjarTargetEvent::_UnknownEvent { ordinal, .. }) => reporter
                            .report_event(&AjarTargetEventReport::UnknownEvent(UnknownEvent {
                                ordinal,
                            }))
                            .unwrap(),
                        Err(fidl_err @ fidl::Error::ClientEvent(_))
                        | Err(fidl_err @ fidl::Error::ClientChannelClosed { .. }) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                            break;
                        }
                        Err(fidl_err) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                        }
                    }
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter
                    .into_channel()
                    .as_handle_ref()
                    .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE);
            });
            responder.send().unwrap();
        }
        RunnerRequest::ReceiveOpenEvents { target, reporter, responder } => {
            let client = OpenTargetSynchronousProxy::new(target.into_channel());
            let reporter = OpenTargetEventReporterSynchronousProxy::new(reporter.into_channel());
            std::thread::spawn(move || {
                println!("Listening for OpenTarget events...");
                loop {
                    let event = client.wait_for_event(zx::MonotonicInstant::INFINITE);
                    match &event {
                        Ok(event) => println!("Received OpenTarget event: {}", method_name(event)),
                        Err(err) => println!("Failed reading OpenTarget event: {}", err),
                    }
                    match event {
                        Ok(OpenTargetEvent::StrictEvent {}) => reporter
                            .report_event(&OpenTargetEventReport::StrictEvent(Empty))
                            .unwrap(),
                        Ok(OpenTargetEvent::FlexibleEvent {}) => reporter
                            .report_event(&OpenTargetEventReport::FlexibleEvent(Empty))
                            .unwrap(),
                        Ok(OpenTargetEvent::_UnknownEvent { ordinal, .. }) => reporter
                            .report_event(&OpenTargetEventReport::UnknownEvent(UnknownEvent {
                                ordinal,
                            }))
                            .unwrap(),
                        Err(fidl_err @ fidl::Error::ClientEvent(_))
                        | Err(fidl_err @ fidl::Error::ClientChannelClosed { .. }) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                            break;
                        }
                        Err(fidl_err) => {
                            reporter.report_event(&classify_error_as(fidl_err)).unwrap();
                        }
                    }
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter
                    .into_channel()
                    .as_handle_ref()
                    .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE);
            });
            responder.send().unwrap();
        }

        // =====================================================================
        //      Persistent client sessions
        // =====================================================================
        RunnerRequest::CreateClosedClientSession { target, reporter, session, responder } => {
            let mut client = Some(ClosedTargetSynchronousProxy::new(target.into_channel()));
            std::thread::spawn(move || {
                let _reporter = reporter;
                fasync::LocalExecutor::default().run_singlethreaded(async move {
                    let mut stream = session.into_stream();
                    while let Ok(Some(request)) = stream.try_next().await {
                        println!("Handling ClosedClientSession request: {}", method_name(&request));
                        match request {
                            ClosedClientSessionRequest::CallTwoWayNoPayload { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => {
                                        match c.two_way_no_payload(zx::MonotonicInstant::INFINITE) {
                                            Ok(()) => EmptyResultClassification::Success(Empty),
                                            Err(err) => classify_error_as(err),
                                        }
                                    }
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            ClosedClientSessionRequest::CallTwoWayStructPayload { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => {
                                        match c
                                            .two_way_struct_payload(zx::MonotonicInstant::INFINITE)
                                        {
                                            Ok(some_field) => {
                                                NonEmptyResultClassification::Success(
                                                    NonEmptyPayload { some_field },
                                                )
                                            }
                                            Err(err) => classify_error_as(err),
                                        }
                                    }
                                    None => NonEmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            ClosedClientSessionRequest::CallOneWayNoRequest { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => match c.one_way_no_request() {
                                        Ok(()) => EmptyResultClassification::Success(Empty),
                                        Err(err) => classify_error_as(err),
                                    },
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            ClosedClientSessionRequest::CallSendNByteVector { n, responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => {
                                        let bytes = vec![0u8; n.try_into().unwrap()];
                                        match c.send_byte_vector(
                                            &bytes,
                                            zx::MonotonicInstant::INFINITE,
                                        ) {
                                            Ok(()) => EmptyResultClassification::Success(Empty),
                                            Err(err) => classify_error_as(err),
                                        }
                                    }
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            ClosedClientSessionRequest::Close { responder } => {
                                drop(client.take());
                                let _ = responder.send();
                                break;
                            }
                        }
                    }
                });
            });
            responder.send().unwrap();
        }
        RunnerRequest::CreateOpenClientSession { target, reporter, session, responder } => {
            let mut client = Some(OpenTargetSynchronousProxy::new(target.into_channel()));
            std::thread::spawn(move || {
                let _reporter = reporter;
                fasync::LocalExecutor::default().run_singlethreaded(async move {
                    let mut stream = session.into_stream();
                    while let Ok(Some(request)) = stream.try_next().await {
                        println!("Handling OpenClientSession request: {}", method_name(&request));
                        match request {
                            OpenClientSessionRequest::CallStrictTwoWay { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => {
                                        match c.strict_two_way(zx::MonotonicInstant::INFINITE) {
                                            Ok(()) => EmptyResultClassification::Success(Empty),
                                            Err(err) => classify_error_as(err),
                                        }
                                    }
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            OpenClientSessionRequest::CallFlexibleTwoWay { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => {
                                        match c.flexible_two_way(zx::MonotonicInstant::INFINITE) {
                                            Ok(()) => EmptyResultClassification::Success(Empty),
                                            Err(err) => classify_error_as(err),
                                        }
                                    }
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            OpenClientSessionRequest::CallStrictOneWay { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => match c.strict_one_way() {
                                        Ok(()) => EmptyResultClassification::Success(Empty),
                                        Err(err) => classify_error_as(err),
                                    },
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            OpenClientSessionRequest::CallFlexibleOneWay { responder } => {
                                let result = match client.as_ref() {
                                    Some(c) => match c.flexible_one_way() {
                                        Ok(()) => EmptyResultClassification::Success(Empty),
                                        Err(err) => classify_error_as(err),
                                    },
                                    None => EmptyResultClassification::FidlError(
                                        FidlErrorKind::OtherError,
                                    ),
                                };
                                let _ = responder.send(&result);
                            }
                            OpenClientSessionRequest::Close { responder } => {
                                drop(client.take());
                                let _ = responder.send();
                                break;
                            }
                        }
                    }
                });
            });
            responder.send().unwrap();
        }
    }
}

enum IncomingService {
    Runner(RunnerRequestStream),
}

#[fuchsia::main]
async fn main() {
    let mut fs = ServiceFs::new();
    fs.dir("svc").add_fidl_service(IncomingService::Runner);
    fs.take_and_serve_directory_handle().unwrap();

    println!("Listening for incoming connections...");
    const MAX_CONCURRENT: usize = 10_000;
    fs.for_each_concurrent(MAX_CONCURRENT, |IncomingService::Runner(mut stream)| async move {
        println!("Received connection, serving requests...");
        while let Some(request) = stream.try_next().await.unwrap() {
            println!("Handling Runner request: {}", method_name(&request));
            handle_runner_request(request).await;
        }
    })
    .await;
}
