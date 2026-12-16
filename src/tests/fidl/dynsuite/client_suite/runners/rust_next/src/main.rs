// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FIDL client dynsuite runner for `fidl_next` bindings.

use std::pin::pin;

use fidl_next::{
    Client, ClientDispatcher, Error, FrameworkError, ProtocolError, Request, Responder, Server,
    ServerDispatcher,
};
use fidl_next_fidl_clientsuite::{
    AjarTarget, AjarTargetClientHandler, AjarTargetEventReport, AjarTargetEventReporter,
    BindingsProperties, ByteAndHandleCount, ByteAndHandleCountResultClassification,
    CLIENT_SUITE_VERSION, ChildTarget, ClosedClientSession, ClosedClientSessionServerHandler,
    ClosedTarget, ClosedTargetClientHandler, ClosedTargetEventReport, ClosedTargetEventReporter,
    CountResultClassification, EmptyResultClassification, EmptyResultWithErrorClassification,
    FidlErrorKind, IoStyle, NonEmptyPayload, NonEmptyResultClassification,
    NonEmptyResultWithErrorClassification, OpenClientSession, OpenClientSessionServerHandler,
    OpenTarget, OpenTargetClientHandler, OpenTargetEventReport, OpenTargetEventReporter,
    RightsResultClassification, Runner, RunnerServerHandler, TableResultClassification, Test,
    UnionResultClassification, UnknownEvent, closed_client_session, closed_target,
    open_client_session, runner,
};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use futures::channel::oneshot;
use futures::{FutureExt as _, StreamExt as _, select};
use log::info;

const DISABLED_TESTS: &[Test] = &[
    // `fidl_next_protocol::wire::MessageHeader` does not validate wire format V2 or the magic
    // number byte during header decoding.
    Test::V1TwoWayNoPayload,
    Test::V1TwoWayStructPayload,
    Test::V1EventNoPayload,
    Test::V1EventStructPayload,
    Test::ReceiveEventBadMagicNumber,
    Test::ReceiveResponseBadMagicNumber,
    Test::ReceiveEpitaphBadMagicNumber,
    Test::ReceiveEpitaphV1,
    Test::AsyncClientClosesChannelOnBadMagicResponse,
    // `fidl_next` does not reject unaligned messages, trailing bytes/handles on empty-payload
    // messages, non-zero trailing padding bytes in 4-byte structs/epitaphs, or nonzero txids on
    // epitaphs.
    Test::ReceiveResponseNonAligned,
    Test::ReceiveEventNoPayloadExtraBytes,
    Test::ReceiveEventNoPayloadExtraHandle,
    Test::ReceiveResponseBadPayloadEncoding,
    Test::ReceiveEventBadPayloadEncoding,
    Test::AsyncClientClosesChannelOnBadPayloadEncoding,
    Test::ReceiveEpitaphNonZeroTxid,
    Test::ReceiveEpitaphNonZeroPadding,
    // `fidl_next` reports `ProtocolError::PeerClosed` / `PeerClosedWithEpitaph` on one-way sends
    // instead of hiding peer closure.
    Test::OneWayCallDoNotReportPeerClosed,
    Test::OneWayWithPayloadDoNotReportPeerClosed,
    Test::FlexibleOneWayDoNotReportPeerClosed,
    Test::OneWayCallAfterEpitaph,
    // `fidl_next` uses `zx_channel_read`/`zx_channel_write` rather than `*_etc` and does not yet
    // validate or attenuate handle object types and rights, or close all handles on extra-handle
    // decode failures.
    Test::ServerSendsTooManyHandles,
    Test::ServerSendsWrongHandleType,
    Test::ServerSendsTooManyRights,
    Test::ServerSendsTooFewRights,
    Test::ClientSendsWrongHandleType,
    Test::ClientSendsTooManyRights,
    Test::ClientSendsTooFewRights,
    Test::EventHandleRightsAttenuated,
    Test::EventWrongHandleType,
    Test::EventTooFewRights,
    // Outgoing transport write errors do not tear down the `ClientDispatcher` channel.
    Test::AsyncClientClosesChannelOnWriteFailure,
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
    Test::AsyncClientClosesChannelOnUnknownStrictEvent,
];

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum ErrorOrEpitaph {
    FidlError(FidlErrorKind),
    Epitaph(i32),
}

trait FromErrorOrEpitaph {
    fn from_error_or_epitaph(err: ErrorOrEpitaph) -> Self;
}

macro_rules! impl_from_error_or_epitaph {
    ($($ty:ty),* $(,)?) => {
        $(
            impl FromErrorOrEpitaph for $ty {
                fn from_error_or_epitaph(err: ErrorOrEpitaph) -> Self {
                    match err {
                        ErrorOrEpitaph::FidlError(kind) => Self::FidlError(kind),
                        ErrorOrEpitaph::Epitaph(status) => Self::Epitaph(status),
                    }
                }
            }
        )*
    };
}

impl_from_error_or_epitaph!(
    EmptyResultClassification,
    EmptyResultWithErrorClassification,
    NonEmptyResultClassification,
    NonEmptyResultWithErrorClassification,
    TableResultClassification,
    UnionResultClassification,
    RightsResultClassification,
    CountResultClassification,
    ByteAndHandleCountResultClassification,
    ClosedTargetEventReport,
    AjarTargetEventReport,
    OpenTargetEventReport,
);

fn classify_protocol_error(error: ProtocolError<zx::Status>) -> ErrorOrEpitaph {
    match error {
        ProtocolError::PeerClosed => ErrorOrEpitaph::FidlError(FidlErrorKind::ChannelPeerClosed),
        ProtocolError::PeerClosedWithEpitaph(status) => {
            if status == zx::sys::ZX_ERR_PEER_CLOSED {
                ErrorOrEpitaph::FidlError(FidlErrorKind::ChannelPeerClosed)
            } else {
                ErrorOrEpitaph::Epitaph(status)
            }
        }
        ProtocolError::InvalidMessageHeader(_)
        | ProtocolError::InvalidEpitaphBody(_)
        | ProtocolError::InvalidResponseOrdinal { .. }
        | ProtocolError::InvalidMessage { .. }
        | ProtocolError::InvalidFlexibleResponse
        | ProtocolError::UnknownFrameworkError { .. } => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::DecodingError)
        }
        ProtocolError::UnrequestedResponse { .. } | ProtocolError::UnknownOrdinal(_) => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::UnexpectedMessage)
        }
        ProtocolError::FrameworkError(FrameworkError::UnknownMethod) => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::UnknownMethod)
        }
        ProtocolError::TransportError(_) | ProtocolError::Stopped => {
            ErrorOrEpitaph::FidlError(FidlErrorKind::OtherError)
        }
    }
}

fn classify_error(error: Error<zx::Status>) -> ErrorOrEpitaph {
    match error {
        Error::Decode(_) => ErrorOrEpitaph::FidlError(FidlErrorKind::DecodingError),
        Error::Encode(_) => ErrorOrEpitaph::FidlError(FidlErrorKind::OtherError),
        Error::Protocol(protocol_error) => classify_protocol_error(protocol_error),
    }
}

fn classify_protocol_error_as<T: FromErrorOrEpitaph>(error: ProtocolError<zx::Status>) -> T {
    T::from_error_or_epitaph(classify_protocol_error(error))
}

fn classify_error_as<T: FromErrorOrEpitaph>(error: Error<zx::Status>) -> T {
    T::from_error_or_epitaph(classify_error(error))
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
        let _ =
            self.reporter.report_event_with(ClosedTargetEventReport::OnEventNoPayload(())).await;
    }

    async fn on_event_struct_payload(
        &mut self,
        request: Request<closed_target::OnEventStructPayload>,
    ) {
        let _ = self
            .reporter
            .report_event_with(ClosedTargetEventReport::OnEventStructPayload(request.payload()))
            .await;
    }

    async fn on_event_table_payload(
        &mut self,
        request: Request<closed_target::OnEventTablePayload>,
    ) {
        let _ = self
            .reporter
            .report_event_with(ClosedTargetEventReport::OnEventTablePayload(request.payload()))
            .await;
    }

    async fn on_event_union_payload(
        &mut self,
        request: Request<closed_target::OnEventUnionPayload>,
    ) {
        let _ = self
            .reporter
            .report_event_with(ClosedTargetEventReport::OnEventUnionPayload(request.payload()))
            .await;
    }

    async fn on_event_signalable_event(
        &mut self,
        request: Request<closed_target::OnEventSignalableEvent>,
    ) {
        let rights = request
            .payload()
            .handle
            .basic_info()
            .expect("querying event basic_info should succeed")
            .rights;
        let _ = self
            .reporter
            .report_event_with(ClosedTargetEventReport::OnEventSignalableEvent(rights))
            .await;
    }
}

struct AjarEventHandler {
    reporter: Client<AjarTargetEventReporter>,
}

impl AjarTargetClientHandler for AjarEventHandler {
    async fn strict_event(&mut self) {
        let _ = self.reporter.report_event_with(AjarTargetEventReport::StrictEvent(())).await;
    }

    async fn flexible_event(&mut self) {
        let _ = self.reporter.report_event_with(AjarTargetEventReport::FlexibleEvent(())).await;
    }

    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        let _ = self
            .reporter
            .report_event_with(AjarTargetEventReport::UnknownEvent(UnknownEvent { ordinal }))
            .await;
    }
}

struct OpenEventHandler {
    reporter: Client<OpenTargetEventReporter>,
}

impl OpenTargetClientHandler for OpenEventHandler {
    async fn strict_event(&mut self) {
        let _ = self.reporter.report_event_with(OpenTargetEventReport::StrictEvent(())).await;
    }

    async fn flexible_event(&mut self) {
        let _ = self.reporter.report_event_with(OpenTargetEventReport::FlexibleEvent(())).await;
    }

    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        let _ = self
            .reporter
            .report_event_with(OpenTargetEventReport::UnknownEvent(UnknownEvent { ordinal }))
            .await;
    }
}

struct ClosedClientSessionServer {
    target_client: Client<ClosedTarget>,
    session_server: Server<ClosedClientSession>,
    call_scope: Option<fasync::Scope>,
    event_scope: Option<fasync::Scope>,
    close_tx: Option<oneshot::Sender<()>>,
    close_rx: futures::future::Shared<oneshot::Receiver<()>>,
}

impl Drop for ClosedClientSessionServer {
    fn drop(&mut self) {
        self.close_tx.take();
        self.target_client.close();
    }
}

impl ClosedClientSessionServerHandler for ClosedClientSessionServer {
    async fn call_two_way_no_payload(
        &mut self,
        responder: Responder<closed_client_session::CallTwoWayNoPayload>,
    ) {
        let target_client = self.target_client.clone();
        let close_rx = self.close_rx.clone();
        self.call_scope.as_ref().expect("session call_scope active").spawn(async move {
            let res = {
                let fut = pin!(target_client.two_way_no_payload());
                let close_rx = pin!(close_rx);
                match futures::future::select(fut, close_rx).await {
                    futures::future::Either::Left((res, _)) => Some(res),
                    futures::future::Either::Right(_) => None,
                }
            };
            let classification = match res {
                Some(Ok(())) => EmptyResultClassification::Success(()),
                Some(Err(error)) => classify_error_as(error),
                None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
            };
            let _ = responder.respond(classification).await;
        });
    }

    async fn call_two_way_struct_payload(
        &mut self,
        responder: Responder<closed_client_session::CallTwoWayStructPayload>,
    ) {
        let target_client = self.target_client.clone();
        let close_rx = self.close_rx.clone();
        self.call_scope.as_ref().expect("session call_scope active").spawn(async move {
            let res = {
                let fut = pin!(target_client.two_way_struct_payload());
                let close_rx = pin!(close_rx);
                match futures::future::select(fut, close_rx).await {
                    futures::future::Either::Left((res, _)) => Some(res),
                    futures::future::Either::Right(_) => None,
                }
            };
            let classification = match res {
                Some(Ok(payload)) => NonEmptyResultClassification::Success(payload),
                Some(Err(error)) => classify_error_as(error),
                None => NonEmptyResultClassification::FidlError(FidlErrorKind::OtherError),
            };
            let _ = responder.respond(classification).await;
        });
    }

    async fn call_one_way_no_request(
        &mut self,
        responder: Responder<closed_client_session::CallOneWayNoRequest>,
    ) {
        let classification = match self.target_client.one_way_no_request().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        let _ = responder.respond(classification).await;
    }

    async fn call_send_n_byte_vector(
        &mut self,
        request: Request<closed_client_session::CallSendNByteVector>,
        responder: Responder<closed_client_session::CallSendNByteVector>,
    ) {
        let bytes = vec![0u8; request.payload().n.try_into().unwrap()];
        let target_client = self.target_client.clone();
        let close_rx = self.close_rx.clone();
        self.call_scope.as_ref().expect("session call_scope active").spawn(async move {
            let res = {
                let fut = pin!(target_client.send_byte_vector(bytes));
                let close_rx = pin!(close_rx);
                match futures::future::select(fut, close_rx).await {
                    futures::future::Either::Left((res, _)) => Some(res),
                    futures::future::Either::Right(_) => None,
                }
            };
            let classification = match res {
                Some(Ok(())) => EmptyResultClassification::Success(()),
                Some(Err(error)) => classify_error_as(error),
                None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
            };
            let _ = responder.respond(classification).await;
        });
    }

    async fn close(&mut self, responder: Responder<closed_client_session::Close>) {
        self.close_tx.take();
        self.target_client.close();
        if let Some(event_scope) = self.event_scope.take() {
            event_scope.cancel().await;
        }
        if let Some(call_scope) = self.call_scope.take() {
            call_scope.close().await;
        }
        let _ = responder.respond(()).await;
        self.session_server.close();
    }
}

struct OpenClientSessionServer {
    target_client: Client<OpenTarget>,
    session_server: Server<OpenClientSession>,
    call_scope: Option<fasync::Scope>,
    event_scope: Option<fasync::Scope>,
    close_tx: Option<oneshot::Sender<()>>,
    close_rx: futures::future::Shared<oneshot::Receiver<()>>,
}

impl Drop for OpenClientSessionServer {
    fn drop(&mut self) {
        self.close_tx.take();
        self.target_client.close();
    }
}

impl OpenClientSessionServerHandler for OpenClientSessionServer {
    async fn call_strict_two_way(
        &mut self,
        responder: Responder<open_client_session::CallStrictTwoWay>,
    ) {
        let target_client = self.target_client.clone();
        let close_rx = self.close_rx.clone();
        self.call_scope.as_ref().expect("session call_scope active").spawn(async move {
            let res = {
                let fut = pin!(target_client.strict_two_way());
                let close_rx = pin!(close_rx);
                match futures::future::select(fut, close_rx).await {
                    futures::future::Either::Left((res, _)) => Some(res),
                    futures::future::Either::Right(_) => None,
                }
            };
            let classification = match res {
                Some(Ok(())) => EmptyResultClassification::Success(()),
                Some(Err(error)) => classify_error_as(error),
                None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
            };
            let _ = responder.respond(classification).await;
        });
    }

    async fn call_flexible_two_way(
        &mut self,
        responder: Responder<open_client_session::CallFlexibleTwoWay>,
    ) {
        let target_client = self.target_client.clone();
        let close_rx = self.close_rx.clone();
        self.call_scope.as_ref().expect("session call_scope active").spawn(async move {
            let res = {
                let fut = pin!(target_client.flexible_two_way());
                let close_rx = pin!(close_rx);
                match futures::future::select(fut, close_rx).await {
                    futures::future::Either::Left((res, _)) => Some(res),
                    futures::future::Either::Right(_) => None,
                }
            };
            let classification = match res {
                Some(Ok(())) => EmptyResultClassification::Success(()),
                Some(Err(error)) => classify_error_as(error),
                None => EmptyResultClassification::FidlError(FidlErrorKind::OtherError),
            };
            let _ = responder.respond(classification).await;
        });
    }

    async fn call_strict_one_way(
        &mut self,
        responder: Responder<open_client_session::CallStrictOneWay>,
    ) {
        let classification = match self.target_client.strict_one_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        let _ = responder.respond(classification).await;
    }

    async fn call_flexible_one_way(
        &mut self,
        responder: Responder<open_client_session::CallFlexibleOneWay>,
    ) {
        let classification = match self.target_client.flexible_one_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        let _ = responder.respond(classification).await;
    }

    async fn close(&mut self, responder: Responder<open_client_session::Close>) {
        self.close_tx.take();
        self.target_client.close();
        if let Some(event_scope) = self.event_scope.take() {
            event_scope.cancel().await;
        }
        if let Some(call_scope) = self.call_scope.take() {
            call_scope.close().await;
        }
        let _ = responder.respond(()).await;
        self.session_server.close();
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_receive_plain_handle(
        &mut self,
        request: Request<runner::CallReceivePlainHandle>,
        responder: Responder<runner::CallReceivePlainHandle>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.receive_plain_handle().await {
            Ok(payload) => {
                let rights = payload
                    .handle
                    .basic_info()
                    .expect("querying handle basic_info should succeed")
                    .rights;
                RightsResultClassification::Success(rights)
            }
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_receive_signalable_event(
        &mut self,
        request: Request<runner::CallReceiveSignalableEvent>,
        responder: Responder<runner::CallReceiveSignalableEvent>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.receive_signalable_event().await {
            Ok(payload) => {
                let rights = payload
                    .handle
                    .basic_info()
                    .expect("querying event basic_info should succeed")
                    .rights;
                RightsResultClassification::Success(rights)
            }
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_send_transferable_signalable_event(
        &mut self,
        request: Request<runner::CallSendTransferableSignalableEvent>,
        responder: Responder<runner::CallSendTransferableSignalableEvent>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let event = zx::Event::from(payload.handle);
        let classification = match client.send_transferable_signalable_event(event).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_send_n_byte_vector(
        &mut self,
        request: Request<runner::CallSendNByteVector>,
        responder: Responder<runner::CallSendNByteVector>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let bytes = vec![0u8; payload.n.try_into().unwrap()];
        let classification = match client.send_byte_vector(bytes).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_send_n_handle_vector(
        &mut self,
        request: Request<runner::CallSendNHandleVector>,
        responder: Responder<runner::CallSendNHandleVector>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let handles: Vec<zx::Event> = (0..payload.n).map(|_| zx::Event::create()).collect();
        let classification = match client.send_handle_vector(handles).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_receive_byte_vector(
        &mut self,
        request: Request<runner::CallReceiveByteVector>,
        responder: Responder<runner::CallReceiveByteVector>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.receive_byte_vector().await {
            Ok(payload) => {
                CountResultClassification::Success(payload.vec.len().try_into().unwrap())
            }
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_receive_handle_vector(
        &mut self,
        request: Request<runner::CallReceiveHandleVector>,
        responder: Responder<runner::CallReceiveHandleVector>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.receive_handle_vector().await {
            Ok(payload) => {
                CountResultClassification::Success(payload.vec.len().try_into().unwrap())
            }
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_send_n_byte_and_m_handle_vectors(
        &mut self,
        request: Request<runner::CallSendNByteAndMHandleVectors>,
        responder: Responder<runner::CallSendNByteAndMHandleVectors>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let bytes = vec![0u8; payload.n_bytes.try_into().unwrap()];
        let handles: Vec<zx::Event> = (0..payload.n_handles).map(|_| zx::Event::create()).collect();
        let classification = match client.send_byte_and_handle_vectors(bytes, handles).await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_receive_byte_and_handle_vectors(
        &mut self,
        request: Request<runner::CallReceiveByteAndHandleVectors>,
        responder: Responder<runner::CallReceiveByteAndHandleVectors>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.receive_byte_and_handle_vectors().await {
            Ok(payload) => ByteAndHandleCountResultClassification::Success(ByteAndHandleCount {
                byte_count: payload.bytes.len().try_into().unwrap(),
                handle_count: payload.handles.len().try_into().unwrap(),
            }),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_pipelined_child(
        &mut self,
        request: Request<runner::CallPipelinedChild>,
        responder: Responder<runner::CallPipelinedChild>,
    ) {
        let payload = request.payload();
        let client = payload.target.spawn_on(&self.scope);
        let (child_client_end, child_server_end) =
            fidl_next::fuchsia::create_channel::<ChildTarget>();
        if let Err(error) = client.open_child(child_server_end).await {
            responder
                .respond(classify_error_as::<NonEmptyResultClassification>(error))
                .await
                .expect("sending classification should succeed");
            return;
        }
        let child_client = child_client_end.spawn_on(&self.scope);
        let classification = match child_client.echo(payload.v).await {
            Ok(res) => NonEmptyResultClassification::Success(NonEmptyPayload { some_field: res.v }),
            Err(error) => classify_error_as(error),
        };
        responder.respond(classification).await.expect("sending classification should succeed");
    }

    async fn call_ajar_strict_two_way(
        &mut self,
        request: Request<runner::CallAjarStrictTwoWay>,
        responder: Responder<runner::CallAjarStrictTwoWay>,
    ) {
        let client = request.payload().target.spawn_on(&self.scope);
        let classification = match client.strict_two_way().await {
            Ok(()) => EmptyResultClassification::Success(()),
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
            Err(error) => classify_error_as(error),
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
                        let report: ClosedTargetEventReport =
                            classify_protocol_error_as(protocol_error);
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
                        let report: AjarTargetEventReport =
                            classify_protocol_error_as(protocol_error);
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
                        let report: OpenTargetEventReport =
                            classify_protocol_error_as(protocol_error);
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

    async fn create_closed_client_session(
        &mut self,
        request: Request<runner::CreateClosedClientSession>,
        responder: Responder<runner::CreateClosedClientSession>,
    ) {
        let payload = request.payload();
        let dispatcher = ClientDispatcher::<ClosedTarget>::new(payload.target);
        let target_client = dispatcher.client();
        let event_scope = self.scope.new_child();
        if let Some(reporter_end) = payload.reporter {
            let reporter_scope = event_scope.to_handle();
            event_scope.spawn(async move {
                let reporter_client = reporter_end.spawn_on(&reporter_scope);
                let handler = ClosedEventHandler { reporter: reporter_client.clone() };
                if let Err(protocol_error) = dispatcher.run(handler).await {
                    let report: ClosedTargetEventReport =
                        classify_protocol_error_as(protocol_error);
                    let _ = reporter_client.report_event_with(report).await;
                }
            });
        } else {
            event_scope.spawn(async move {
                let _ = dispatcher.run_client().await;
            });
        }

        let session_dispatcher = ServerDispatcher::<ClosedClientSession>::new(payload.session);
        let session_server = session_dispatcher.server();
        let call_scope = self.scope.new_child();
        let (close_tx, close_rx) = oneshot::channel::<()>();
        let handler = ClosedClientSessionServer {
            target_client,
            session_server,
            call_scope: Some(call_scope),
            event_scope: Some(event_scope),
            close_tx: Some(close_tx),
            close_rx: close_rx.shared(),
        };
        self.scope.spawn(async move {
            let _ = session_dispatcher.run(handler).await;
        });
        responder
            .respond(())
            .await
            .expect("sending CreateClosedClientSession response should succeed");
    }

    async fn create_open_client_session(
        &mut self,
        request: Request<runner::CreateOpenClientSession>,
        responder: Responder<runner::CreateOpenClientSession>,
    ) {
        let payload = request.payload();
        let dispatcher = ClientDispatcher::<OpenTarget>::new(payload.target);
        let target_client = dispatcher.client();
        let event_scope = self.scope.new_child();
        if let Some(reporter_end) = payload.reporter {
            let reporter_scope = event_scope.to_handle();
            event_scope.spawn(async move {
                let reporter_client = reporter_end.spawn_on(&reporter_scope);
                let handler = OpenEventHandler { reporter: reporter_client.clone() };
                if let Err(protocol_error) = dispatcher.run(handler).await {
                    let report: OpenTargetEventReport = classify_protocol_error_as(protocol_error);
                    let _ = reporter_client.report_event_with(report).await;
                }
            });
        } else {
            event_scope.spawn(async move {
                let _ = dispatcher.run_client().await;
            });
        }

        let session_dispatcher = ServerDispatcher::<OpenClientSession>::new(payload.session);
        let session_server = session_dispatcher.server();
        let call_scope = self.scope.new_child();
        let (close_tx, close_rx) = oneshot::channel::<()>();
        let handler = OpenClientSessionServer {
            target_client,
            session_server,
            call_scope: Some(call_scope),
            event_scope: Some(event_scope),
            close_tx: Some(close_tx),
            close_rx: close_rx.shared(),
        };
        self.scope.spawn(async move {
            let _ = session_dispatcher.run(handler).await;
        });
        responder
            .respond(())
            .await
            .expect("sending CreateOpenClientSession response should succeed");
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
