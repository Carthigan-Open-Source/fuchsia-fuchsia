// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FIDL client dynsuite runner for `fidl_next` bindings.

use std::pin::pin;

use fidl_next::{
    Client, ClientDispatcher, Error, FrameworkError, ProtocolError, Request, Responder,
};
use fidl_next_fidl_clientsuite::{
    AjarTarget, AjarTargetClientHandler, AjarTargetEventReport, AjarTargetEventReporter,
    BindingsProperties, CLIENT_SUITE_VERSION, ClosedTarget, ClosedTargetClientHandler,
    ClosedTargetEventReport, ClosedTargetEventReporter, EmptyResultClassification,
    EmptyResultWithErrorClassification, FidlErrorKind, IoStyle, NonEmptyPayload,
    NonEmptyResultClassification, NonEmptyResultWithErrorClassification, OpenTarget,
    OpenTargetClientHandler, OpenTargetEventReport, OpenTargetEventReporter, Runner,
    RunnerServerHandler, TableResultClassification, Test, UnionResultClassification, UnknownEvent,
    closed_target, runner,
};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use futures::{FutureExt as _, StreamExt as _, select};
use log::info;

const DISABLED_TESTS: &[Test] = &[
    // `fidl_next_protocol::wire::MessageHeader` does not validate wire format V2 or the magic
    // number byte during header decoding.
    Test::V1TwoWayNoPayload,
    Test::V1TwoWayStructPayload,
    Test::ReceiveEventBadMagicNumber,
    Test::ReceiveResponseBadMagicNumber,
    // `fidl_next` reports `ProtocolError::PeerClosed` on one-way sends instead of hiding
    // `PEER_CLOSED`.
    Test::OneWayCallDoNotReportPeerClosed,
    // `ClientDispatcher` checks the incoming response header's `FLEXIBLE_METHOD` dynamic flag
    // rather than the method's static flexibility when handling framework errors.
    Test::TwoWayStrictSendMismatchedStrictness,
    Test::TwoWayStrictErrorSyntaxSendMismatchedStrictnessUnknownMethodResponse,
    Test::TwoWayFlexibleSendMismatchedStrictnessUnknownMethodResponse,
    Test::TwoWayFlexibleErrorSyntaxSendMismatchedStrictnessUnknownMethodResponse,
    // Generated event dispatchers invoke `on_unknown_interaction` before rejecting unknown strict
    // events on open and ajar protocols.
    Test::UnknownStrictEventOpenProtocol,
    Test::UnknownStrictEventAjarProtocol,
];

fn classify_protocol_error(error: ProtocolError<zx::Status>) -> FidlErrorKind {
    match error {
        ProtocolError::PeerClosed | ProtocolError::PeerClosedWithEpitaph(_) => {
            FidlErrorKind::ChannelPeerClosed
        }
        ProtocolError::InvalidMessageHeader(_)
        | ProtocolError::InvalidEpitaphBody(_)
        | ProtocolError::InvalidResponseOrdinal { .. }
        | ProtocolError::InvalidMessage { .. }
        | ProtocolError::InvalidFlexibleResponse
        | ProtocolError::UnknownFrameworkError { .. } => FidlErrorKind::DecodingError,
        ProtocolError::UnrequestedResponse { .. } | ProtocolError::UnknownOrdinal(_) => {
            FidlErrorKind::UnexpectedMessage
        }
        ProtocolError::FrameworkError(FrameworkError::UnknownMethod) => {
            FidlErrorKind::UnknownMethod
        }
        ProtocolError::TransportError(_) | ProtocolError::Stopped => FidlErrorKind::OtherError,
    }
}

fn classify_error(error: Error<zx::Status>) -> FidlErrorKind {
    match error {
        Error::Decode(_) => FidlErrorKind::DecodingError,
        Error::Encode(_) => FidlErrorKind::OtherError,
        Error::Protocol(protocol_error) => classify_protocol_error(protocol_error),
    }
}

fn is_clean_peer_close(error: &Error<zx::Status>) -> bool {
    matches!(
        error,
        Error::Protocol(ProtocolError::PeerClosed)
            | Error::Protocol(ProtocolError::PeerClosedWithEpitaph(zx::sys::ZX_OK))
    )
}

struct ClosedEventHandler {
    reporter: Client<ClosedTargetEventReporter>,
}

impl ClosedTargetClientHandler for ClosedEventHandler {
    async fn on_event_no_payload(&mut self) {
        self.reporter
            .report_event_with(ClosedTargetEventReport::OnEventNoPayload(()))
            .await
            .expect("reporting OnEventNoPayload should succeed");
    }

    async fn on_event_struct_payload(
        &mut self,
        request: Request<closed_target::OnEventStructPayload>,
    ) {
        self.reporter
            .report_event_with(ClosedTargetEventReport::OnEventStructPayload(request.payload()))
            .await
            .expect("reporting OnEventStructPayload should succeed");
    }

    async fn on_event_table_payload(
        &mut self,
        request: Request<closed_target::OnEventTablePayload>,
    ) {
        self.reporter
            .report_event_with(ClosedTargetEventReport::OnEventTablePayload(request.payload()))
            .await
            .expect("reporting OnEventTablePayload should succeed");
    }

    async fn on_event_union_payload(
        &mut self,
        request: Request<closed_target::OnEventUnionPayload>,
    ) {
        self.reporter
            .report_event_with(ClosedTargetEventReport::OnEventUnionPayload(request.payload()))
            .await
            .expect("reporting OnEventUnionPayload should succeed");
    }
}

struct AjarEventHandler {
    reporter: Client<AjarTargetEventReporter>,
}

impl AjarTargetClientHandler for AjarEventHandler {
    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        self.reporter
            .report_event_with(AjarTargetEventReport::UnknownEvent(UnknownEvent { ordinal }))
            .await
            .expect("reporting AjarTarget unknown event should succeed");
    }
}

struct OpenEventHandler {
    reporter: Client<OpenTargetEventReporter>,
}

impl OpenTargetClientHandler for OpenEventHandler {
    async fn strict_event(&mut self) {
        self.reporter
            .report_event_with(OpenTargetEventReport::StrictEvent(()))
            .await
            .expect("reporting StrictEvent should succeed");
    }

    async fn flexible_event(&mut self) {
        self.reporter
            .report_event_with(OpenTargetEventReport::FlexibleEvent(()))
            .await
            .expect("reporting FlexibleEvent should succeed");
    }

    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        self.reporter
            .report_event_with(OpenTargetEventReport::UnknownEvent(UnknownEvent { ordinal }))
            .await
            .expect("reporting OpenTarget unknown event should succeed");
    }
}

#[derive(Clone)]
struct RunnerServer {
    scope: fasync::ScopeHandle,
}

impl RunnerServerHandler for RunnerServer {
    async fn get_version(&mut self, responder: Responder<runner::GetVersion>) {
        responder.respond(CLIENT_SUITE_VERSION).await.expect("sending version should succeed");
    }

    async fn is_test_enabled(
        &mut self,
        request: Request<runner::IsTestEnabled>,
        responder: Responder<runner::IsTestEnabled>,
    ) {
        let is_enabled = !DISABLED_TESTS.contains(&request.payload().test);
        responder.respond(is_enabled).await.expect("sending test enabled status should succeed");
    }

    async fn check_alive(&mut self, responder: Responder<runner::CheckAlive>) {
        responder.respond(()).await.expect("sending CheckAlive response should succeed");
    }

    async fn get_bindings_properties(
        &mut self,
        responder: Responder<runner::GetBindingsProperties>,
    ) {
        let properties =
            BindingsProperties { io_style: Some(IoStyle::Async), ..Default::default() };
        responder.respond(properties).await.expect("sending bindings properties should succeed");
    }

    async fn call_two_way_no_payload(
        &mut self,
        request: Request<runner::CallTwoWayNoPayload>,
        responder: Responder<runner::CallTwoWayNoPayload>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.two_way_no_payload().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_struct_payload(
        &mut self,
        request: Request<runner::CallTwoWayStructPayload>,
        responder: Responder<runner::CallTwoWayStructPayload>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.two_way_struct_payload().await {
            Ok(payload) => NonEmptyResultClassification::Success(payload),
            Err(error) => NonEmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_table_payload(
        &mut self,
        request: Request<runner::CallTwoWayTablePayload>,
        responder: Responder<runner::CallTwoWayTablePayload>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.two_way_table_payload().await {
            Ok(payload) => TableResultClassification::Success(payload),
            Err(error) => TableResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_union_payload(
        &mut self,
        request: Request<runner::CallTwoWayUnionPayload>,
        responder: Responder<runner::CallTwoWayUnionPayload>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.two_way_union_payload().await {
            Ok(payload) => UnionResultClassification::Success(payload),
            Err(error) => UnionResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_struct_payload_err(
        &mut self,
        request: Request<runner::CallTwoWayStructPayloadErr>,
        responder: Responder<runner::CallTwoWayStructPayloadErr>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.two_way_struct_payload_err().await {
            Ok(Ok(payload)) => NonEmptyResultWithErrorClassification::Success(payload),
            Ok(Err(application_error)) => {
                NonEmptyResultWithErrorClassification::ApplicationError(application_error)
            }
            Err(error) => NonEmptyResultWithErrorClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_struct_request(
        &mut self,
        request: Request<runner::CallTwoWayStructRequest>,
        responder: Responder<runner::CallTwoWayStructRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.two_way_struct_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_table_request(
        &mut self,
        request: Request<runner::CallTwoWayTableRequest>,
        responder: Responder<runner::CallTwoWayTableRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.two_way_table_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_two_way_union_request(
        &mut self,
        request: Request<runner::CallTwoWayUnionRequest>,
        responder: Responder<runner::CallTwoWayUnionRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.two_way_union_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_one_way_no_request(
        &mut self,
        request: Request<runner::CallOneWayNoRequest>,
        responder: Responder<runner::CallOneWayNoRequest>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.one_way_no_request().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_one_way_struct_request(
        &mut self,
        request: Request<runner::CallOneWayStructRequest>,
        responder: Responder<runner::CallOneWayStructRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.one_way_struct_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_one_way_table_request(
        &mut self,
        request: Request<runner::CallOneWayTableRequest>,
        responder: Responder<runner::CallOneWayTableRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.one_way_table_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_one_way_union_request(
        &mut self,
        request: Request<runner::CallOneWayUnionRequest>,
        responder: Responder<runner::CallOneWayUnionRequest>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let classification = match client.one_way_union_request_with(payload.request).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_strict_one_way(
        &mut self,
        request: Request<runner::CallStrictOneWay>,
        responder: Responder<runner::CallStrictOneWay>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_one_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_flexible_one_way(
        &mut self,
        request: Request<runner::CallFlexibleOneWay>,
        responder: Responder<runner::CallFlexibleOneWay>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.flexible_one_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_strict_two_way(
        &mut self,
        request: Request<runner::CallStrictTwoWay>,
        responder: Responder<runner::CallStrictTwoWay>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_two_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_strict_two_way_fields(
        &mut self,
        request: Request<runner::CallStrictTwoWayFields>,
        responder: Responder<runner::CallStrictTwoWayFields>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_two_way_fields().await {
            Ok(payload) => NonEmptyResultClassification::Success(NonEmptyPayload {
                some_field: payload.some_field,
            }),
            Err(error) => NonEmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_strict_two_way_err(
        &mut self,
        request: Request<runner::CallStrictTwoWayErr>,
        responder: Responder<runner::CallStrictTwoWayErr>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_two_way_err().await {
            Ok(Ok(())) => EmptyResultWithErrorClassification::Success(()),
            Ok(Err(application_error)) => {
                EmptyResultWithErrorClassification::ApplicationError(application_error)
            }
            Err(error) => EmptyResultWithErrorClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_strict_two_way_fields_err(
        &mut self,
        request: Request<runner::CallStrictTwoWayFieldsErr>,
        responder: Responder<runner::CallStrictTwoWayFieldsErr>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_two_way_fields_err().await {
            Ok(Ok(payload)) => NonEmptyResultWithErrorClassification::Success(payload),
            Ok(Err(application_error)) => {
                NonEmptyResultWithErrorClassification::ApplicationError(application_error)
            }
            Err(error) => NonEmptyResultWithErrorClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_flexible_two_way(
        &mut self,
        request: Request<runner::CallFlexibleTwoWay>,
        responder: Responder<runner::CallFlexibleTwoWay>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.flexible_two_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => EmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_flexible_two_way_fields(
        &mut self,
        request: Request<runner::CallFlexibleTwoWayFields>,
        responder: Responder<runner::CallFlexibleTwoWayFields>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.flexible_two_way_fields().await {
            Ok(payload) => NonEmptyResultClassification::Success(payload),
            Err(error) => NonEmptyResultClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_flexible_two_way_err(
        &mut self,
        request: Request<runner::CallFlexibleTwoWayErr>,
        responder: Responder<runner::CallFlexibleTwoWayErr>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.flexible_two_way_err().await {
            Ok(Ok(())) => EmptyResultWithErrorClassification::Success(()),
            Ok(Err(application_error)) => {
                EmptyResultWithErrorClassification::ApplicationError(application_error)
            }
            Err(error) => EmptyResultWithErrorClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_flexible_two_way_fields_err(
        &mut self,
        request: Request<runner::CallFlexibleTwoWayFieldsErr>,
        responder: Responder<runner::CallFlexibleTwoWayFieldsErr>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.flexible_two_way_fields_err().await {
            Ok(Ok(payload)) => NonEmptyResultWithErrorClassification::Success(payload),
            Ok(Err(application_error)) => {
                NonEmptyResultWithErrorClassification::ApplicationError(application_error)
            }
            Err(error) => NonEmptyResultWithErrorClassification::FidlError(classify_error(error)),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn receive_closed_events(
        &mut self,
        request: Request<runner::ReceiveClosedEvents>,
        responder: Responder<runner::ReceiveClosedEvents>,
    ) {
        let payload = request.payload();
        let scope = self.scope.clone();
        self.scope.spawn(async move {
            let (reporter_client, reporter_task) = payload.reporter.spawn_full_on(&scope);
            let mut reporter_future = reporter_task.fuse();
            let dispatcher = ClientDispatcher::<ClosedTarget>::new(payload.target);
            let target_client = dispatcher.client();
            let handler = ClosedEventHandler { reporter: reporter_client.clone() };
            let mut target_future = pin!(dispatcher.run(handler).fuse());

            select! {
                result = target_future => {
                    if let Err(protocol_error) = result {
                        let report = ClosedTargetEventReport::FidlError(
                            classify_protocol_error(protocol_error),
                        );
                        if let Err(send_error) = reporter_client.report_event_with(report).await {
                            assert!(
                                is_clean_peer_close(&send_error),
                                "failed to report ClosedTarget event error: {send_error:?}",
                            );
                        }
                    }
                    let _ = reporter_future.await;
                    drop(target_client);
                }
                _ = reporter_future => {
                    target_client.close();
                    let _ = target_future.await;
                }
            }
        });
        responder.respond(()).await.expect("sending ReceiveClosedEvents response should succeed");
    }

    async fn receive_ajar_events(
        &mut self,
        request: Request<runner::ReceiveAjarEvents>,
        responder: Responder<runner::ReceiveAjarEvents>,
    ) {
        let payload = request.payload();
        let scope = self.scope.clone();
        self.scope.spawn(async move {
            let (reporter_client, reporter_task) = payload.reporter.spawn_full_on(&scope);
            let mut reporter_future = reporter_task.fuse();
            let dispatcher = ClientDispatcher::<AjarTarget>::new(payload.target);
            let target_client = dispatcher.client();
            let handler = AjarEventHandler { reporter: reporter_client.clone() };
            let mut target_future = pin!(dispatcher.run(handler).fuse());

            select! {
                result = target_future => {
                    if let Err(protocol_error) = result {
                        let report = AjarTargetEventReport::FidlError(
                            classify_protocol_error(protocol_error),
                        );
                        if let Err(send_error) = reporter_client.report_event_with(report).await {
                            assert!(
                                is_clean_peer_close(&send_error),
                                "failed to report AjarTarget event error: {send_error:?}",
                            );
                        }
                    }
                    let _ = reporter_future.await;
                    drop(target_client);
                }
                _ = reporter_future => {
                    target_client.close();
                    let _ = target_future.await;
                }
            }
        });
        responder.respond(()).await.expect("sending ReceiveAjarEvents response should succeed");
    }

    async fn receive_open_events(
        &mut self,
        request: Request<runner::ReceiveOpenEvents>,
        responder: Responder<runner::ReceiveOpenEvents>,
    ) {
        let payload = request.payload();
        let scope = self.scope.clone();
        self.scope.spawn(async move {
            let (reporter_client, reporter_task) = payload.reporter.spawn_full_on(&scope);
            let mut reporter_future = reporter_task.fuse();
            let dispatcher = ClientDispatcher::<OpenTarget>::new(payload.target);
            let target_client = dispatcher.client();
            let handler = OpenEventHandler { reporter: reporter_client.clone() };
            let mut target_future = pin!(dispatcher.run(handler).fuse());

            select! {
                result = target_future => {
                    if let Err(protocol_error) = result {
                        let report = OpenTargetEventReport::FidlError(
                            classify_protocol_error(protocol_error),
                        );
                        if let Err(send_error) = reporter_client.report_event_with(report).await {
                            assert!(
                                is_clean_peer_close(&send_error),
                                "failed to report OpenTarget event error: {send_error:?}",
                            );
                        }
                    }
                    let _ = reporter_future.await;
                    drop(target_client);
                }
                _ = reporter_future => {
                    target_client.close();
                    let _ = target_future.await;
                }
            }
        });
        responder.respond(()).await.expect("sending ReceiveOpenEvents response should succeed");
    }
}

#[fuchsia::main(logging_tags = ["rust_next"])]
async fn main() {
    let scope = fasync::Scope::new();
    let scope_handle = scope.to_handle();

    let mut service_fs = ServiceFs::new();
    service_fs
        .dir("svc")
        .add_fidl_next_protocol::<Runner, _>(move |_| RunnerServer { scope: scope_handle.clone() });
    service_fs
        .take_and_serve_directory_handle()
        .expect("serving outgoing directory should succeed");

    info!("Rust next clientsuite runner: ready!");
    service_fs.collect::<()>().await;
    scope.join().await;
}
