// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::Proxy;
use fidl_fidl_clientsuite::{
    AjarTargetEvent, AjarTargetEventReport, BindingsProperties, ByteAndHandleCount,
    ByteAndHandleCountResultClassification, CLIENT_SUITE_VERSION, ChildTargetMarker,
    ClosedClientSessionRequest, ClosedClientSessionRequestStream, ClosedTargetEvent,
    ClosedTargetEventReport, ClosedTargetEventReporterProxy, ClosedTargetEventStream,
    ClosedTargetProxy, CountResultClassification, Empty, EmptyResultClassification,
    EmptyResultWithErrorClassification, FidlErrorKind, IoStyle, NonEmptyPayload,
    NonEmptyResultClassification, NonEmptyResultWithErrorClassification, OpenClientSessionRequest,
    OpenClientSessionRequestStream, OpenTargetEvent, OpenTargetEventReport,
    OpenTargetEventReporterProxy, OpenTargetEventStream, OpenTargetProxy,
    RightsResultClassification, RunnerRequest, RunnerRequestStream, TableResultClassification,
    Test, UnionResultClassification, UnknownEvent,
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
    // TODO(https://fxbug.dev/42066009): Rust async Client records terminal_error on epitaph
    // without closing the underlying channel until dropped.
    Test::ReceiveEpitaphClosesImmediatelyIgnoringTrailingMessages,
    // Rust async client checks is_epitaph() before tx_id == 0 and passes an empty handle slice
    // to EpitaphBody decoding, so nonzero txids and extra handles on epitaphs are accepted.
    Test::ReceiveEpitaphNonZeroTxid,
    Test::ReceiveEpitaphWithHandle,
    // Rust async client pushes any txid == 0 message into the event queue without validating its
    // ordinal until an event stream is polled, leaving an in-flight two-way call hanging.
    Test::ReceiveResponseWithZeroTxid,
    // TODO(https://fxbug.dev/42066009): Rust async Client::push_message silently overwrites an
    // unread response with a duplicate txid via mem::replace when both replies arrive in the same
    // recv_all batch, and does not close the channel on protocol errors until dropped.
    Test::DuplicateResponseTxid,
    // Rust async Client is pull-based: without an active event stream being polled, txid == 0
    // events stay buffered in interests.events without closing handles until the client is dropped.
    Test::UnhandledKnownEventIgnored,
    // TODO(https://fxbug.dev/42066009, https://fxbug.dev/42159083): Rust async ClientInner keeps
    // its channel open after protocol errors until the proxy is dropped.
    Test::AsyncClientClosesChannelOnBadMagicResponse,
    Test::AsyncClientClosesChannelOnUnexpectedTxid,
    Test::AsyncClientClosesChannelOnWrongOrdinal,
    Test::AsyncClientClosesChannelOnUnknownStrictEvent,
    Test::AsyncClientClosesChannelOnBadPayloadEncoding,
    // Rust async Client returns outgoing transport write errors locally to the caller without
    // closing the underlying channel until the proxy is dropped.
    Test::AsyncClientClosesChannelOnWriteFailure,
];

fn closed_event_to_report(
    event: Result<ClosedTargetEvent, fidl::Error>,
) -> ClosedTargetEventReport {
    match event {
        Ok(ClosedTargetEvent::OnEventNoPayload {}) => {
            ClosedTargetEventReport::OnEventNoPayload(Empty)
        }
        Ok(ClosedTargetEvent::OnEventStructPayload { some_field }) => {
            ClosedTargetEventReport::OnEventStructPayload(NonEmptyPayload { some_field })
        }
        Ok(ClosedTargetEvent::OnEventTablePayload { payload }) => {
            ClosedTargetEventReport::OnEventTablePayload(payload)
        }
        Ok(ClosedTargetEvent::OnEventUnionPayload { payload }) => {
            ClosedTargetEventReport::OnEventUnionPayload(payload)
        }
        Ok(ClosedTargetEvent::OnEventSignalableEvent { handle }) => {
            ClosedTargetEventReport::OnEventSignalableEvent(handle.basic_info().unwrap().rights)
        }
        Err(fidl_err) => classify_error_as(fidl_err),
    }
}

fn ajar_event_to_report(event: Result<AjarTargetEvent, fidl::Error>) -> AjarTargetEventReport {
    match event {
        Ok(AjarTargetEvent::StrictEvent {}) => AjarTargetEventReport::StrictEvent(Empty),
        Ok(AjarTargetEvent::FlexibleEvent {}) => AjarTargetEventReport::FlexibleEvent(Empty),
        Ok(AjarTargetEvent::_UnknownEvent { ordinal, .. }) => {
            AjarTargetEventReport::UnknownEvent(UnknownEvent { ordinal })
        }
        Err(fidl_err) => classify_error_as(fidl_err),
    }
}

fn open_event_to_report(event: Result<OpenTargetEvent, fidl::Error>) -> OpenTargetEventReport {
    match event {
        Ok(OpenTargetEvent::StrictEvent {}) => OpenTargetEventReport::StrictEvent(Empty),
        Ok(OpenTargetEvent::FlexibleEvent {}) => OpenTargetEventReport::FlexibleEvent(Empty),
        Ok(OpenTargetEvent::_UnknownEvent { ordinal, .. }) => {
            OpenTargetEventReport::UnknownEvent(UnknownEvent { ordinal })
        }
        Err(fidl_err) => classify_error_as(fidl_err),
    }
}

async fn serve_closed_session_events(
    mut event_stream: ClosedTargetEventStream,
    reporter: ClosedTargetEventReporterProxy,
) {
    println!("Listening for ClosedTarget session events...");
    let mut saw_error = false;
    while let Some(event) = event_stream.next().await {
        match &event {
            Ok(event) => println!("Received ClosedTarget session event: {}", method_name(event)),
            Err(err) => {
                println!("Failed reading ClosedTarget session event: {}", err);
                saw_error = true;
            }
        }
        let report = closed_event_to_report(event);
        let _ = reporter.report_event(&report);
    }
    if !saw_error {
        let _ = reporter
            .report_event(&ClosedTargetEventReport::FidlError(FidlErrorKind::ChannelPeerClosed));
    }
}

async fn serve_open_session_events(
    mut event_stream: OpenTargetEventStream,
    reporter: OpenTargetEventReporterProxy,
) {
    println!("Listening for OpenTarget session events...");
    let mut saw_error = false;
    while let Some(event) = event_stream.next().await {
        match &event {
            Ok(event) => println!("Received OpenTarget session event: {}", method_name(event)),
            Err(err) => {
                println!("Failed reading OpenTarget session event: {}", err);
                saw_error = true;
            }
        }
        let report = open_event_to_report(event);
        let _ = reporter.report_event(&report);
    }
    if !saw_error {
        let _ = reporter
            .report_event(&OpenTargetEventReport::FidlError(FidlErrorKind::ChannelPeerClosed));
    }
}

async fn serve_closed_session(
    proxy: ClosedTargetProxy,
    mut session_stream: ClosedClientSessionRequestStream,
    event_scope: fasync::Scope,
) {
    let call_scope = fasync::Scope::new();
    let (close_tx, close_rx) = futures::channel::oneshot::channel::<()>();
    let close_rx = close_rx.shared();
    let mut close_tx = Some(close_tx);

    while let Ok(Some(request)) = session_stream.try_next().await {
        println!("Handling ClosedClientSession request: {}", method_name(&request));
        match request {
            ClosedClientSessionRequest::CallTwoWayNoPayload { responder } => {
                let fut = proxy.two_way_no_payload();
                let close_rx = close_rx.clone();
                call_scope.spawn(async move {
                    let res = {
                        let fut = std::pin::pin!(fut);
                        let close_rx = std::pin::pin!(close_rx);
                        match futures::future::select(fut, close_rx).await {
                            futures::future::Either::Left((res, _)) => Some(res),
                            futures::future::Either::Right(_) => None,
                        }
                    };
                    let classification = match res {
                        Some(Ok(())) => EmptyResultClassification::Success(Empty),
                        Some(Err(err)) => classify_error_as(err),
                        None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
                    };
                    let _ = responder.send(&classification);
                });
            }
            ClosedClientSessionRequest::CallTwoWayStructPayload { responder } => {
                let fut = proxy.two_way_struct_payload();
                let close_rx = close_rx.clone();
                call_scope.spawn(async move {
                    let res = {
                        let fut = std::pin::pin!(fut);
                        let close_rx = std::pin::pin!(close_rx);
                        match futures::future::select(fut, close_rx).await {
                            futures::future::Either::Left((res, _)) => Some(res),
                            futures::future::Either::Right(_) => None,
                        }
                    };
                    let classification = match res {
                        Some(Ok(some_field)) => {
                            NonEmptyResultClassification::Success(NonEmptyPayload { some_field })
                        }
                        Some(Err(err)) => classify_error_as(err),
                        None => NonEmptyResultClassification::FidlError(FidlErrorKind::OtherError),
                    };
                    let _ = responder.send(&classification);
                });
            }
            ClosedClientSessionRequest::CallOneWayNoRequest { responder } => {
                let classification = match proxy.one_way_no_request() {
                    Ok(()) => EmptyResultClassification::Success(Empty),
                    Err(err) => classify_error_as(err),
                };
                let _ = responder.send(&classification);
            }
            ClosedClientSessionRequest::CallSendNByteVector { n, responder } => {
                let bytes = vec![0u8; n.try_into().unwrap()];
                let fut = proxy.send_byte_vector(&bytes);
                let close_rx = close_rx.clone();
                call_scope.spawn(async move {
                    let res = {
                        let fut = std::pin::pin!(fut);
                        let close_rx = std::pin::pin!(close_rx);
                        match futures::future::select(fut, close_rx).await {
                            futures::future::Either::Left((res, _)) => Some(res),
                            futures::future::Either::Right(_) => None,
                        }
                    };
                    let classification = match res {
                        Some(Ok(())) => EmptyResultClassification::Success(Empty),
                        Some(Err(err)) => classify_error_as(err),
                        None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
                    };
                    let _ = responder.send(&classification);
                });
            }
            ClosedClientSessionRequest::Close { responder } => {
                close_tx.take();
                event_scope.cancel().await;
                call_scope.close().await;
                drop(proxy);
                let _ = responder.send();
                return;
            }
        }
    }

    close_tx.take();
    event_scope.cancel().await;
    call_scope.close().await;
    drop(proxy);
}

async fn serve_open_session(
    proxy: OpenTargetProxy,
    mut session_stream: OpenClientSessionRequestStream,
    event_scope: fasync::Scope,
) {
    let call_scope = fasync::Scope::new();
    let (close_tx, close_rx) = futures::channel::oneshot::channel::<()>();
    let close_rx = close_rx.shared();
    let mut close_tx = Some(close_tx);

    while let Ok(Some(request)) = session_stream.try_next().await {
        println!("Handling OpenClientSession request: {}", method_name(&request));
        match request {
            OpenClientSessionRequest::CallStrictTwoWay { responder } => {
                let fut = proxy.strict_two_way();
                let close_rx = close_rx.clone();
                call_scope.spawn(async move {
                    let res = {
                        let fut = std::pin::pin!(fut);
                        let close_rx = std::pin::pin!(close_rx);
                        match futures::future::select(fut, close_rx).await {
                            futures::future::Either::Left((res, _)) => Some(res),
                            futures::future::Either::Right(_) => None,
                        }
                    };
                    let classification = match res {
                        Some(Ok(())) => EmptyResultClassification::Success(Empty),
                        Some(Err(err)) => classify_error_as(err),
                        None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
                    };
                    let _ = responder.send(&classification);
                });
            }
            OpenClientSessionRequest::CallFlexibleTwoWay { responder } => {
                let fut = proxy.flexible_two_way();
                let close_rx = close_rx.clone();
                call_scope.spawn(async move {
                    let res = {
                        let fut = std::pin::pin!(fut);
                        let close_rx = std::pin::pin!(close_rx);
                        match futures::future::select(fut, close_rx).await {
                            futures::future::Either::Left((res, _)) => Some(res),
                            futures::future::Either::Right(_) => None,
                        }
                    };
                    let classification = match res {
                        Some(Ok(())) => EmptyResultClassification::Success(Empty),
                        Some(Err(err)) => classify_error_as(err),
                        None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
                    };
                    let _ = responder.send(&classification);
                });
            }
            OpenClientSessionRequest::CallStrictOneWay { responder } => {
                let classification = match proxy.strict_one_way() {
                    Ok(()) => EmptyResultClassification::Success(Empty),
                    Err(err) => classify_error_as(err),
                };
                let _ = responder.send(&classification);
            }
            OpenClientSessionRequest::CallFlexibleOneWay { responder } => {
                let classification = match proxy.flexible_one_way() {
                    Ok(()) => EmptyResultClassification::Success(Empty),
                    Err(err) => classify_error_as(err),
                };
                let _ = responder.send(&classification);
            }
            OpenClientSessionRequest::Close { responder } => {
                close_tx.take();
                event_scope.cancel().await;
                call_scope.close().await;
                drop(proxy);
                let _ = responder.send();
                return;
            }
        }
    }

    close_tx.take();
    event_scope.cancel().await;
    call_scope.close().await;
    drop(proxy);
}

async fn handle_runner_request(request: RunnerRequest, scope: &fasync::Scope) {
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
                .send(&BindingsProperties { io_style: Some(IoStyle::Async), ..Default::default() })
                .unwrap();
        }

        // =====================================================================
        //      Closed target methods
        // =====================================================================
        RunnerRequest::CallTwoWayNoPayload { target, responder } => {
            let client = target.into_proxy();
            match client.two_way_no_payload().await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayStructPayload { target, responder } => {
            let client = target.into_proxy();
            match client.two_way_struct_payload().await {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayTablePayload { target, responder } => {
            let client = target.into_proxy();
            match client.two_way_table_payload().await {
                Ok(payload) => {
                    responder.send(&TableResultClassification::Success(payload)).unwrap()
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayUnionPayload { target, responder } => {
            let client = target.into_proxy();
            match client.two_way_union_payload().await {
                Ok(payload) => {
                    responder.send(&UnionResultClassification::Success(payload)).unwrap()
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayStructPayloadErr { target, responder } => {
            let client = target.into_proxy();
            match client.two_way_struct_payload_err().await {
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
            let client = target.into_proxy();
            match client.two_way_struct_request(request.some_field).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayTableRequest { target, request, responder } => {
            let client = target.into_proxy();
            match client.two_way_table_request(&request).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallTwoWayUnionRequest { target, request, responder } => {
            let client = target.into_proxy();
            match client.two_way_union_request(&request).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayNoRequest { target, responder } => {
            let client = target.into_proxy();
            match client.one_way_no_request() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayStructRequest { target, request, responder } => {
            let client = target.into_proxy();
            match client.one_way_struct_request(request.some_field) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayTableRequest { target, request, responder } => {
            let client = target.into_proxy();
            match client.one_way_table_request(&request) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallOneWayUnionRequest { target, request, responder } => {
            let client = target.into_proxy();
            match client.one_way_union_request(&request) {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceivePlainHandle { target, responder } => {
            let client = target.into_proxy();
            match client.receive_plain_handle().await {
                Ok(handle) => {
                    let rights = handle.basic_info().unwrap().rights;
                    responder.send(&RightsResultClassification::Success(rights)).unwrap();
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveSignalableEvent { target, responder } => {
            let client = target.into_proxy();
            match client.receive_signalable_event().await {
                Ok(event) => {
                    let rights = event.basic_info().unwrap().rights;
                    responder.send(&RightsResultClassification::Success(rights)).unwrap();
                }
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendTransferableSignalableEvent { target, handle, responder } => {
            let client = target.into_proxy();
            match client.send_transferable_signalable_event(zx::Event::from(handle)).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNByteVector { target, n, responder } => {
            let client = target.into_proxy();
            let bytes = vec![0u8; n.try_into().unwrap()];
            match client.send_byte_vector(&bytes).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNHandleVector { target, n, responder } => {
            let client = target.into_proxy();
            let handles: Vec<zx::Event> = (0..n).map(|_| zx::Event::create()).collect();
            match client.send_handle_vector(handles).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveByteVector { target, responder } => {
            let client = target.into_proxy();
            match client.receive_byte_vector().await {
                Ok(vec) => responder
                    .send(&CountResultClassification::Success(vec.len().try_into().unwrap()))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveHandleVector { target, responder } => {
            let client = target.into_proxy();
            match client.receive_handle_vector().await {
                Ok(vec) => responder
                    .send(&CountResultClassification::Success(vec.len().try_into().unwrap()))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallSendNByteAndMHandleVectors { target, n_bytes, n_handles, responder } => {
            let client = target.into_proxy();
            let bytes = vec![0u8; n_bytes.try_into().unwrap()];
            let handles: Vec<zx::Event> = (0..n_handles).map(|_| zx::Event::create()).collect();
            match client.send_byte_and_handle_vectors(&bytes, handles).await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallReceiveByteAndHandleVectors { target, responder } => {
            let client = target.into_proxy();
            match client.receive_byte_and_handle_vectors().await {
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
            let client = target.into_proxy();
            let (child_proxy, child_server) = fidl::endpoints::create_proxy::<ChildTargetMarker>();
            if let Err(err) = client.open_child(child_server) {
                responder.send(&classify_error_as(err)).unwrap();
                return;
            }
            match child_proxy.echo(v).await {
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
            let client = target.into_proxy();
            match client.strict_two_way().await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }

        // =====================================================================
        //      Open target methods
        // =====================================================================
        RunnerRequest::CallStrictOneWay { target, responder } => {
            let client = target.into_proxy();
            match client.strict_one_way() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleOneWay { target, responder } => {
            let client = target.into_proxy();
            match client.flexible_one_way() {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWay { target, responder } => {
            let client = target.into_proxy();
            match client.strict_two_way().await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWayFields { target, responder } => {
            let client = target.into_proxy();
            match client.strict_two_way_fields().await {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallStrictTwoWayErr { target, responder } => {
            let client = target.into_proxy();
            match client.strict_two_way_err().await {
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
            let client = target.into_proxy();
            match client.strict_two_way_fields_err().await {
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
            let client = target.into_proxy();
            match client.flexible_two_way().await {
                Ok(()) => responder.send(&EmptyResultClassification::Success(Empty)).unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWayFields { target, responder } => {
            let client = target.into_proxy();
            match client.flexible_two_way_fields().await {
                Ok(some_field) => responder
                    .send(&NonEmptyResultClassification::Success(NonEmptyPayload { some_field }))
                    .unwrap(),
                Err(err) => responder.send(&classify_error_as(err)).unwrap(),
            }
        }
        RunnerRequest::CallFlexibleTwoWayErr { target, responder } => {
            let client = target.into_proxy();
            match client.flexible_two_way_err().await {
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
            let client = target.into_proxy();
            match client.flexible_two_way_fields_err().await {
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
            scope.spawn(async move {
                println!("Listening for ClosedTarget events...");
                let mut event_stream = target.into_proxy().take_event_stream();
                let reporter = reporter.into_proxy();
                let mut saw_error = false;
                while let Some(event) = event_stream.next().await {
                    match &event {
                        Ok(event) => {
                            println!("Received ClosedTarget event: {}", method_name(event));
                        }
                        Err(err) => {
                            println!("Failed reading ClosedTarget event: {}", err);
                            saw_error = true;
                        }
                    }
                    let report = closed_event_to_report(event);
                    if reporter.report_event(&report).is_err() {
                        break;
                    }
                }
                if !saw_error {
                    let _ = reporter.report_event(&ClosedTargetEventReport::FidlError(
                        FidlErrorKind::ChannelPeerClosed,
                    ));
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter.on_closed().await;
            });
            responder.send().unwrap();
        }
        RunnerRequest::ReceiveAjarEvents { target, reporter, responder } => {
            scope.spawn(async move {
                println!("Listening for AjarTarget events...");
                let mut event_stream = target.into_proxy().take_event_stream();
                let reporter = reporter.into_proxy();
                let mut saw_error = false;
                while let Some(event) = event_stream.next().await {
                    match &event {
                        Ok(event) => println!("Received AjarTarget event: {}", method_name(event)),
                        Err(err) => {
                            println!("Failed reading AjarTarget event: {}", err);
                            saw_error = true;
                        }
                    }
                    let report = ajar_event_to_report(event);
                    if reporter.report_event(&report).is_err() {
                        break;
                    }
                }
                if !saw_error {
                    let _ = reporter.report_event(&AjarTargetEventReport::FidlError(
                        FidlErrorKind::ChannelPeerClosed,
                    ));
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter.on_closed().await;
            });
            responder.send().unwrap();
        }
        RunnerRequest::ReceiveOpenEvents { target, reporter, responder } => {
            scope.spawn(async move {
                println!("Listening for OpenTarget events...");
                let mut event_stream = target.into_proxy().take_event_stream();
                let reporter = reporter.into_proxy();
                let mut saw_error = false;
                while let Some(event) = event_stream.next().await {
                    match &event {
                        Ok(event) => println!("Received OpenTarget event: {}", method_name(event)),
                        Err(err) => {
                            println!("Failed reading OpenTarget event: {}", err);
                            saw_error = true;
                        }
                    }
                    let report = open_event_to_report(event);
                    if reporter.report_event(&report).is_err() {
                        break;
                    }
                }
                if !saw_error {
                    let _ = reporter.report_event(&OpenTargetEventReport::FidlError(
                        FidlErrorKind::ChannelPeerClosed,
                    ));
                }
                println!("Waiting for Reporter server to close channel");
                let _ = reporter.on_closed().await;
            });
            responder.send().unwrap();
        }

        // =====================================================================
        //      Persistent client sessions
        // =====================================================================
        RunnerRequest::CreateClosedClientSession { target, reporter, session, responder } => {
            let proxy = target.into_proxy();
            let session_stream = session.into_stream();
            let event_scope = scope.new_child();
            if let Some(reporter) = reporter {
                let event_stream = proxy.take_event_stream();
                let reporter = reporter.into_proxy();
                event_scope.spawn(serve_closed_session_events(event_stream, reporter));
            }
            scope.spawn(serve_closed_session(proxy, session_stream, event_scope));
            responder.send().unwrap();
        }
        RunnerRequest::CreateOpenClientSession { target, reporter, session, responder } => {
            let proxy = target.into_proxy();
            let session_stream = session.into_stream();
            let event_scope = scope.new_child();
            if let Some(reporter) = reporter {
                let event_stream = proxy.take_event_stream();
                let reporter = reporter.into_proxy();
                event_scope.spawn(serve_open_session_events(event_stream, reporter));
            }
            scope.spawn(serve_open_session(proxy, session_stream, event_scope));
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
        let scope = fasync::Scope::new();
        println!("Received connection, serving requests...");
        while let Some(request) = stream.try_next().await.unwrap() {
            println!("Handling Runner request: {}", method_name(&request));
            handle_runner_request(request, &scope).await;
        }
        scope.cancel().await;
    })
    .await;
}
