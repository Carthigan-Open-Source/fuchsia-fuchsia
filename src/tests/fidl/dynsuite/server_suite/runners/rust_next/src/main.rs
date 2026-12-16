// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FIDL server dynsuite runner for `fidl_next` bindings.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use fidl_next::{ProtocolError, Request, Responder, Server, ServerDispatcher};
use fidl_next_fidl_serversuite::{
    AjarTarget, AjarTargetServerHandler, AnyTarget, ChildTarget, ChildTargetServerHandler,
    ClosedTarget, ClosedTargetByteAndHandleVectorSizeResponse,
    ClosedTargetCreateNByteAndHandleVectorResponse, ClosedTargetServerHandler,
    ClosedTargetTwoWayResultRequest, OneWayPayload, OpenTarget, OpenTargetFlexibleTwoWayErrRequest,
    OpenTargetFlexibleTwoWayFieldsErrRequest, OpenTargetServerHandler,
    OpenTargetStrictTwoWayErrRequest, OpenTargetStrictTwoWayFieldsErrRequest, Runner,
    RunnerServerHandler, SERVER_SUITE_VERSION, StartError, TablePayload, TeardownReason, Test,
    UnionPayload, UnknownMethodType, child_target, closed_target, open_target, runner,
};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use futures::StreamExt as _;
use log::{info, warn};

const DISABLED_TESTS: &[Test] = &[
    // This is for testing the test disabling functionality itself.
    Test::IgnoreDisabled,
    // `fidl_next` reports `ProtocolError::PeerClosed` when sending events or replies on a closed
    // channel instead of hiding `PEER_CLOSED`.
    Test::EventSendingDoNotReportPeerClosed,
    Test::FlexibleEventSendingDoNotReportPeerClosed,
    Test::ReplySendingDoNotReportPeerClosed,
    Test::ReceiveTwoWayAndOneWayFromPeerClosedChannel,
    // `fidl_next_protocol::wire::MessageHeader` does not validate wire format V2 or the magic
    // number byte during header decoding.
    Test::BadMagicNumberCausesClose,
    Test::BadMagicNumberOnOneWay,
    Test::BadMagicNumberOnUnknownFlexible,
    Test::V1TwoWayNoPayload,
    Test::V1TwoWayStructPayload,
    Test::V1OneWayNoPayload,
    Test::V1TwoWayTablePayload,
    Test::V1UnknownFlexibleTwoWay,
    // `fidl_next` does not reject unaligned messages or trailing bytes/handles on empty-payload
    // messages.
    Test::NonEightByteAlignedMessage,
    Test::OneWayNoPayloadExtraBytes,
    Test::TwoWayNoPayloadExtraBytes,
    Test::OneWayNoPayloadExtraHandle,
    Test::TwoWayNoPayloadExtraHandle,
    // `fidl_next` uses `zx_channel_read`/`zx_channel_write` rather than `*_etc` and does not yet
    // validate or attenuate handle object types and rights, or close all handles on extra-handle
    // decode failures.
    Test::ClientSendsTooManyHandles,
    Test::ClientSendsWrongHandleType,
    Test::ClientSendsTooManyRights,
    Test::ClientSendsTooFewRights,
    Test::OneWayClientSendsWrongHandleType,
    Test::OneWayClientSendsTooManyRights,
    Test::OneWayClientSendsTooFewRights,
    Test::ServerSendsWrongHandleType,
    Test::ServerSendsTooManyRights,
    Test::ServerSendsTooFewRights,
    Test::EventSendsWrongHandleType,
    Test::EventSendsTooManyRights,
    Test::EventSendsTooFewRights,
    // Outgoing encode or transport errors when sending a reply or event do not tear down the
    // `ServerDispatcher` connection.
    Test::ReencodeUnknownFlexibleUnionFails,
    Test::ServerSendsHandleMissingTransferRight,
    Test::ResponseExceedsByteLimit,
    Test::ResponseExceedsHandleLimit,
    Test::EventExceedsByteLimit,
    Test::EventExceedsHandleLimit,
    // TODO(https://fxbug.dev/595975532): Generated server dispatchers hold the unknown one-way
    // message (and its handles) across `on_unknown_interaction`, racing the harness's immediate
    // `ZX_EVENTPAIR_PEER_CLOSED` check.
    Test::UnknownFlexibleOneWayHandleOpenProtocol,
    Test::UnknownFlexibleOneWayHandleAjarProtocol,
    // Generated server dispatchers invoke `on_unknown_interaction` before rejecting strict unknown
    // methods, ajar two-way unknown methods, wrong-txid messages on open/ajar protocols, or
    // flexible epitaphs, do not pass `UnknownMethodType`, and encode the request ordinal rather
    // than `ORD_FRAMEWORK_ERR` in `Responder::respond_framework_error`.
    Test::OpenTargetFlexibleOneWayWithNonZeroTxid,
    Test::OpenTargetFlexibleTwoWayWithZeroTxid,
    Test::AjarTargetStrictOneWayWithNonZeroTxid,
    Test::AjarTargetStrictTwoWayWithZeroTxid,
    Test::ServerReceivesEpitaphFlexibleOpenProtocol,
    Test::ServerReceivesEpitaphFlexibleAjarProtocol,
    Test::ServerReceivesEpitaphFlexibleTwoWayOpenProtocol,
    Test::UnknownStrictOneWayOpenProtocol,
    Test::UnknownStrictOneWayHandleOpenProtocol,
    Test::UnknownStrictTwoWayOpenProtocol,
    Test::UnknownStrictTwoWayHandleOpenProtocol,
    Test::UnknownFlexibleTwoWayOpenProtocol,
    Test::UnknownFlexibleTwoWayHandleOpenProtocol,
    Test::UnknownFlexibleTwoWayClosesHandlesBeforeReply,
    Test::ServerHealthyAfterUnknownFlexibleTwoWay,
    Test::UnknownStrictOneWayAjarProtocol,
    Test::UnknownStrictTwoWayAjarProtocol,
    Test::UnknownFlexibleTwoWayAjarProtocol,
];

#[derive(Copy, Clone, Debug)]
struct TestTag(Option<Test>);

impl std::fmt::Display for TestTag {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => write!(formatter, "[ServerTest_?]"),
            Some(test) => write!(formatter, "[ServerTest_{}]", u32::from(test)),
        }
    }
}

fn teardown_reason(error: Option<ProtocolError<zx::Status>>) -> TeardownReason {
    let Some(error) = error else {
        // When `ServerDispatcher::run` completes with `Ok`, it was either `PeerClosed` or `Stopped`.
        return TeardownReason::PEER_CLOSED | TeardownReason::VOLUNTARY_SHUTDOWN;
    };
    match error {
        ProtocolError::PeerClosed => TeardownReason::PEER_CLOSED,
        ProtocolError::Stopped => TeardownReason::VOLUNTARY_SHUTDOWN,
        ProtocolError::TransportError(_) => TeardownReason::WRITE_FAILURE,
        ProtocolError::InvalidMessageHeader(_)
        | ProtocolError::InvalidMessage { .. }
        | ProtocolError::InvalidEpitaphBody(_)
        | ProtocolError::InvalidFlexibleResponse
        | ProtocolError::UnknownFrameworkError { .. } => TeardownReason::DECODE_FAILURE,
        ProtocolError::UnknownOrdinal(_)
        | ProtocolError::UnrequestedResponse { .. }
        | ProtocolError::InvalidResponseOrdinal { .. } => TeardownReason::UNEXPECTED_MESSAGE,
        ProtocolError::PeerClosedWithEpitaph(_) | ProtocolError::FrameworkError(_) => {
            panic!("teardown_reason: unexpected error in a server: {error:?}")
        }
    }
}

struct ChildTargetHandler;

impl ChildTargetServerHandler for ChildTargetHandler {
    async fn echo(
        &mut self,
        request: Request<child_target::Echo>,
        responder: Responder<child_target::Echo>,
    ) {
        let _ = responder.respond(request.payload().v).await;
    }
}

type DeferredResponderMap = Arc<Mutex<HashMap<u32, Responder<closed_target::DeferredTwoWay>>>>;

struct ClosedTargetHandler {
    runner_server: Server<Runner>,
    deferred_responders: DeferredResponderMap,
    scope: fasync::ScopeHandle,
    tag: TestTag,
}

impl ClosedTargetServerHandler for ClosedTargetHandler {
    async fn one_way_no_payload(&mut self) {
        info!("{} Handling ClosedTarget::OneWayNoPayload", self.tag);
        self.runner_server
            .on_received_closed_target_one_way_no_payload()
            .await
            .expect("sending OnReceivedClosedTargetOneWayNoPayload should succeed");
    }

    async fn one_way_struct_payload(
        &mut self,
        request: Request<closed_target::OneWayStructPayload>,
    ) {
        info!("{} Handling ClosedTarget::OneWayStructPayload", self.tag);
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::StructV(request.payload().v))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn one_way_table_payload(&mut self, request: Request<closed_target::OneWayTablePayload>) {
        info!("{} Handling ClosedTarget::OneWayTablePayload", self.tag);
        let v = request.payload().v.expect("expected table field v to be present");
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::TableV(v))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn one_way_union_payload(&mut self, request: Request<closed_target::OneWayUnionPayload>) {
        info!("{} Handling ClosedTarget::OneWayUnionPayload", self.tag);
        let payload = request.payload();
        let UnionPayload::V(v) = payload else {
            panic!("{} unexpected union value: {payload:?}", self.tag);
        };
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::UnionV(v))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn one_way_signalable_event(
        &mut self,
        request: Request<closed_target::OneWaySignalableEvent>,
    ) {
        info!("{} Handling ClosedTarget::OneWaySignalableEvent", self.tag);
        let rights = request
            .payload()
            .handle
            .basic_info()
            .expect("querying event basic_info should work")
            .rights;
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::Rights(rights))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn one_way_byte_vector(&mut self, request: Request<closed_target::OneWayByteVector>) {
        info!("{} Handling ClosedTarget::OneWayByteVector", self.tag);
        let count: u32 =
            request.payload().vec.len().try_into().expect("vector length should fit in u32");
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::Count(count))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn one_way_handle_vector(&mut self, request: Request<closed_target::OneWayHandleVector>) {
        info!("{} Handling ClosedTarget::OneWayHandleVector", self.tag);
        let count: u32 =
            request.payload().vec.len().try_into().expect("vector length should fit in u32");
        self.runner_server
            .on_received_closed_target_one_way_with(OneWayPayload::Count(count))
            .await
            .expect("sending OnReceivedClosedTargetOneWay should succeed");
    }

    async fn two_way_no_payload(&mut self, responder: Responder<closed_target::TwoWayNoPayload>) {
        info!("{} Handling ClosedTarget::TwoWayNoPayload", self.tag);
        responder.respond(()).await.expect("sending TwoWayNoPayload response should succeed");
    }

    async fn two_way_struct_payload(
        &mut self,
        request: Request<closed_target::TwoWayStructPayload>,
        responder: Responder<closed_target::TwoWayStructPayload>,
    ) {
        info!("{} Handling ClosedTarget::TwoWayStructPayload", self.tag);
        responder
            .respond(request.payload().v)
            .await
            .expect("sending TwoWayStructPayload response should succeed");
    }

    async fn two_way_table_payload(
        &mut self,
        request: Request<closed_target::TwoWayTablePayload>,
        responder: Responder<closed_target::TwoWayTablePayload>,
    ) {
        info!("{} Handling ClosedTarget::TwoWayTablePayload", self.tag);
        let response = TablePayload { v: request.payload().v, ..Default::default() };
        responder
            .respond(response)
            .await
            .expect("sending TwoWayTablePayload response should succeed");
    }

    async fn two_way_union_payload(
        &mut self,
        request: Request<closed_target::TwoWayUnionPayload>,
        responder: Responder<closed_target::TwoWayUnionPayload>,
    ) {
        info!("{} Handling ClosedTarget::TwoWayUnionPayload", self.tag);
        if let Err(error) = responder.respond(request.payload()).await {
            warn!("{} Failed sending TwoWayUnionPayload response: {error:?}", self.tag);
        }
    }

    async fn two_way_result(
        &mut self,
        request: Request<closed_target::TwoWayResult>,
        responder: Responder<closed_target::TwoWayResult>,
    ) {
        info!("{} Handling ClosedTarget::TwoWayResult", self.tag);
        match request.payload() {
            ClosedTargetTwoWayResultRequest::Payload(payload) => {
                responder
                    .respond(payload)
                    .await
                    .expect("sending TwoWayResult success response should succeed");
            }
            ClosedTargetTwoWayResultRequest::Error(error) => {
                responder
                    .respond_err(error)
                    .await
                    .expect("sending TwoWayResult error response should succeed");
            }
        }
    }

    async fn get_handle_rights(
        &mut self,
        request: Request<closed_target::GetHandleRights>,
        responder: Responder<closed_target::GetHandleRights>,
    ) {
        info!("{} Handling ClosedTarget::GetHandleRights", self.tag);
        let basic_info =
            request.payload().handle.basic_info().expect("querying handle basic_info should work");
        responder
            .respond(basic_info.rights)
            .await
            .expect("sending GetHandleRights response should succeed");
    }

    async fn get_signalable_event_rights(
        &mut self,
        request: Request<closed_target::GetSignalableEventRights>,
        responder: Responder<closed_target::GetSignalableEventRights>,
    ) {
        info!("{} Handling ClosedTarget::GetSignalableEventRights", self.tag);
        let basic_info =
            request.payload().handle.basic_info().expect("querying event basic_info should work");
        responder
            .respond(basic_info.rights)
            .await
            .expect("sending GetSignalableEventRights response should succeed");
    }

    async fn echo_as_transferable_signalable_event(
        &mut self,
        request: Request<closed_target::EchoAsTransferableSignalableEvent>,
        responder: Responder<closed_target::EchoAsTransferableSignalableEvent>,
    ) {
        info!("{} Handling ClosedTarget::EchoAsTransferableSignalableEvent", self.tag);
        let event = zx::Event::from(request.payload().handle);
        if let Err(error) = responder.respond(event).await {
            warn!(
                "{} Failed sending EchoAsTransferableSignalableEvent response: {error:?}",
                self.tag
            );
        }
    }

    async fn create_event_without_transfer_right(
        &mut self,
        responder: Responder<closed_target::CreateEventWithoutTransferRight>,
    ) {
        info!("{} Handling ClosedTarget::CreateEventWithoutTransferRight", self.tag);
        let stripped = zx::Event::create()
            .replace_handle(zx::Rights::SIGNAL)
            .expect("replacing event handle rights should succeed");
        if let Err(error) = responder.respond(stripped).await {
            warn!(
                "{} Failed sending CreateEventWithoutTransferRight response: {error:?}",
                self.tag
            );
        }
    }

    async fn byte_vector_size(
        &mut self,
        request: Request<closed_target::ByteVectorSize>,
        responder: Responder<closed_target::ByteVectorSize>,
    ) {
        info!("{} Handling ClosedTarget::ByteVectorSize", self.tag);
        let length: u32 =
            request.payload().vec.len().try_into().expect("vector length should fit in u32");
        responder.respond(length).await.expect("sending ByteVectorSize response should succeed");
    }

    async fn handle_vector_size(
        &mut self,
        request: Request<closed_target::HandleVectorSize>,
        responder: Responder<closed_target::HandleVectorSize>,
    ) {
        info!("{} Handling ClosedTarget::HandleVectorSize", self.tag);
        let length: u32 =
            request.payload().vec.len().try_into().expect("vector length should fit in u32");
        responder.respond(length).await.expect("sending HandleVectorSize response should succeed");
    }

    async fn create_n_byte_vector(
        &mut self,
        request: Request<closed_target::CreateNByteVector>,
        responder: Responder<closed_target::CreateNByteVector>,
    ) {
        info!("{} Handling ClosedTarget::CreateNByteVector", self.tag);
        let length: usize =
            request.payload().n.try_into().expect("requested byte count should fit in usize");
        let bytes = vec![0u8; length];
        if let Err(error) = responder.respond(bytes).await {
            warn!("{} Failed sending CreateNByteVector response: {error:?}", self.tag);
        }
    }

    async fn create_n_handle_vector(
        &mut self,
        request: Request<closed_target::CreateNHandleVector>,
        responder: Responder<closed_target::CreateNHandleVector>,
    ) {
        info!("{} Handling ClosedTarget::CreateNHandleVector", self.tag);
        let count = request.payload().n;
        let handles: Vec<zx::Event> = (0..count).map(|_| zx::Event::create()).collect();
        if let Err(error) = responder.respond(handles).await {
            warn!("{} Failed sending CreateNHandleVector response: {error:?}", self.tag);
        }
    }

    async fn byte_and_handle_vector_size(
        &mut self,
        request: Request<closed_target::ByteAndHandleVectorSize>,
        responder: Responder<closed_target::ByteAndHandleVectorSize>,
    ) {
        info!("{} Handling ClosedTarget::ByteAndHandleVectorSize", self.tag);
        let payload = request.payload();
        let num_bytes: u32 =
            payload.bytes.len().try_into().expect("byte vector length should fit in u32");
        let num_handles: u32 =
            payload.handles.len().try_into().expect("handle vector length should fit in u32");
        responder
            .respond(ClosedTargetByteAndHandleVectorSizeResponse { num_bytes, num_handles })
            .await
            .expect("sending ByteAndHandleVectorSize response should succeed");
    }

    async fn create_n_byte_and_handle_vector(
        &mut self,
        request: Request<closed_target::CreateNByteAndHandleVector>,
        responder: Responder<closed_target::CreateNByteAndHandleVector>,
    ) {
        info!("{} Handling ClosedTarget::CreateNByteAndHandleVector", self.tag);
        let payload = request.payload();
        let bytes =
            vec![0u8; payload.num_bytes.try_into().expect("byte count should fit in usize")];
        let handles: Vec<zx::Event> =
            (0..payload.num_handles).map(|_| zx::Event::create()).collect();
        if let Err(error) = responder
            .respond(ClosedTargetCreateNByteAndHandleVectorResponse { bytes, handles })
            .await
        {
            warn!("{} Failed sending CreateNByteAndHandleVector response: {error:?}", self.tag);
        }
    }

    async fn deferred_two_way(
        &mut self,
        request: Request<closed_target::DeferredTwoWay>,
        responder: Responder<closed_target::DeferredTwoWay>,
    ) {
        let id = request.payload().id;
        info!("{} Handling ClosedTarget::DeferredTwoWay(id={id})", self.tag);
        let prev = self.deferred_responders.lock().unwrap().insert(id, responder);
        assert!(prev.is_none(), "{} duplicate deferred id {id}", self.tag);
        self.runner_server
            .on_received_deferred_two_way(id)
            .await
            .expect("sending OnReceivedDeferredTwoWay should succeed");
    }

    async fn open_child(&mut self, request: Request<closed_target::OpenChild>) {
        info!("{} Handling ClosedTarget::OpenChild", self.tag);
        let dispatcher = ServerDispatcher::<ChildTarget>::new(request.payload().server_end);
        self.scope.spawn(async move {
            let _ = dispatcher.run(ChildTargetHandler).await;
        });
    }
}

struct AjarTargetHandler {
    runner_server: Server<Runner>,
    tag: TestTag,
}

impl AjarTargetServerHandler for AjarTargetHandler {
    async fn strict_one_way(&mut self) {
        info!("{} Handling AjarTarget::StrictOneWay", self.tag);
        self.runner_server
            .on_received_ajar_target_strict_one_way()
            .await
            .expect("sending OnReceivedAjarTargetStrictOneWay should succeed");
    }

    async fn strict_two_way(
        &mut self,
        responder: Responder<fidl_next_fidl_serversuite::ajar_target::StrictTwoWay>,
    ) {
        info!("{} Handling AjarTarget::StrictTwoWay", self.tag);
        responder
            .respond(())
            .await
            .expect("sending AjarTarget::StrictTwoWay response should succeed");
    }

    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        info!("{} Handling AjarTarget unknown interaction: ordinal={ordinal}", self.tag);
        self.runner_server
            .on_received_unknown_method(ordinal, UnknownMethodType::OneWay)
            .await
            .expect("sending OnReceivedUnknownMethod should succeed");
    }
}

struct OpenTargetHandler {
    runner_server: Server<Runner>,
    tag: TestTag,
}

impl OpenTargetServerHandler for OpenTargetHandler {
    async fn strict_one_way(&mut self) {
        info!("{} Handling OpenTarget::StrictOneWay", self.tag);
        self.runner_server
            .on_received_open_target_strict_one_way()
            .await
            .expect("sending OnReceivedOpenTargetStrictOneWay should succeed");
    }

    async fn flexible_one_way(&mut self) {
        info!("{} Handling OpenTarget::FlexibleOneWay", self.tag);
        self.runner_server
            .on_received_open_target_flexible_one_way()
            .await
            .expect("sending OnReceivedOpenTargetFlexibleOneWay should succeed");
    }

    async fn strict_two_way(&mut self, responder: Responder<open_target::StrictTwoWay>) {
        info!("{} Handling OpenTarget::StrictTwoWay", self.tag);
        responder.respond(()).await.expect("sending StrictTwoWay response should succeed");
    }

    async fn strict_two_way_fields(
        &mut self,
        request: Request<open_target::StrictTwoWayFields>,
        responder: Responder<open_target::StrictTwoWayFields>,
    ) {
        info!("{} Handling OpenTarget::StrictTwoWayFields", self.tag);
        responder
            .respond(request.payload().reply_with)
            .await
            .expect("sending StrictTwoWayFields response should succeed");
    }

    async fn strict_two_way_err(
        &mut self,
        request: Request<open_target::StrictTwoWayErr>,
        responder: Responder<open_target::StrictTwoWayErr>,
    ) {
        info!("{} Handling OpenTarget::StrictTwoWayErr", self.tag);
        match request.payload() {
            OpenTargetStrictTwoWayErrRequest::ReplySuccess(()) => {
                responder
                    .respond(())
                    .await
                    .expect("sending StrictTwoWayErr success response should succeed");
            }
            OpenTargetStrictTwoWayErrRequest::ReplyError(reply_error) => {
                responder
                    .respond_err(reply_error)
                    .await
                    .expect("sending StrictTwoWayErr error response should succeed");
            }
        }
    }

    async fn strict_two_way_fields_err(
        &mut self,
        request: Request<open_target::StrictTwoWayFieldsErr>,
        responder: Responder<open_target::StrictTwoWayFieldsErr>,
    ) {
        info!("{} Handling OpenTarget::StrictTwoWayFieldsErr", self.tag);
        match request.payload() {
            OpenTargetStrictTwoWayFieldsErrRequest::ReplySuccess(reply_success) => {
                responder
                    .respond(reply_success)
                    .await
                    .expect("sending StrictTwoWayFieldsErr success response should succeed");
            }
            OpenTargetStrictTwoWayFieldsErrRequest::ReplyError(reply_error) => {
                responder
                    .respond_err(reply_error)
                    .await
                    .expect("sending StrictTwoWayFieldsErr error response should succeed");
            }
        }
    }

    async fn flexible_two_way(&mut self, responder: Responder<open_target::FlexibleTwoWay>) {
        info!("{} Handling OpenTarget::FlexibleTwoWay", self.tag);
        responder.respond(()).await.expect("sending FlexibleTwoWay response should succeed");
    }

    async fn flexible_two_way_fields(
        &mut self,
        request: Request<open_target::FlexibleTwoWayFields>,
        responder: Responder<open_target::FlexibleTwoWayFields>,
    ) {
        info!("{} Handling OpenTarget::FlexibleTwoWayFields", self.tag);
        responder
            .respond(request.payload().reply_with)
            .await
            .expect("sending FlexibleTwoWayFields response should succeed");
    }

    async fn flexible_two_way_err(
        &mut self,
        request: Request<open_target::FlexibleTwoWayErr>,
        responder: Responder<open_target::FlexibleTwoWayErr>,
    ) {
        info!("{} Handling OpenTarget::FlexibleTwoWayErr", self.tag);
        match request.payload() {
            OpenTargetFlexibleTwoWayErrRequest::ReplySuccess(()) => {
                responder
                    .respond(())
                    .await
                    .expect("sending FlexibleTwoWayErr success response should succeed");
            }
            OpenTargetFlexibleTwoWayErrRequest::ReplyError(reply_error) => {
                responder
                    .respond_err(reply_error)
                    .await
                    .expect("sending FlexibleTwoWayErr error response should succeed");
            }
        }
    }

    async fn flexible_two_way_fields_err(
        &mut self,
        request: Request<open_target::FlexibleTwoWayFieldsErr>,
        responder: Responder<open_target::FlexibleTwoWayFieldsErr>,
    ) {
        info!("{} Handling OpenTarget::FlexibleTwoWayFieldsErr", self.tag);
        match request.payload() {
            OpenTargetFlexibleTwoWayFieldsErrRequest::ReplySuccess(reply_success) => {
                responder
                    .respond(reply_success)
                    .await
                    .expect("sending FlexibleTwoWayFieldsErr success response should succeed");
            }
            OpenTargetFlexibleTwoWayFieldsErrRequest::ReplyError(reply_error) => {
                responder
                    .respond_err(reply_error)
                    .await
                    .expect("sending FlexibleTwoWayFieldsErr error response should succeed");
            }
        }
    }

    async fn on_unknown_interaction(&mut self, ordinal: u64) {
        info!("{} Handling OpenTarget unknown interaction: ordinal={ordinal}", self.tag);
        // `fidl_next`'s `on_unknown_interaction` does not currently distinguish one-way vs two-way
        // unknown methods; two-way unknown interaction tests are disabled accordingly.
        self.runner_server
            .on_received_unknown_method(ordinal, UnknownMethodType::OneWay)
            .await
            .expect("sending OnReceivedUnknownMethod should succeed");
    }
}

enum TargetServer {
    Closed(Server<ClosedTarget>),
    Ajar(Server<AjarTarget>),
    Open(Server<OpenTarget>),
}

impl TargetServer {
    fn close(&self) {
        match self {
            TargetServer::Closed(server) => server.close(),
            TargetServer::Ajar(server) => server.close(),
            TargetServer::Open(server) => server.close(),
        }
    }

    fn close_with_epitaph(&self, epitaph_status: i32) {
        match self {
            TargetServer::Closed(server) => server.close_with_epitaph(epitaph_status),
            TargetServer::Ajar(server) => server.close_with_epitaph(epitaph_status),
            TargetServer::Open(server) => server.close_with_epitaph(epitaph_status),
        }
    }

    fn as_closed(&self) -> &Server<ClosedTarget> {
        match self {
            TargetServer::Closed(server) => server,
            TargetServer::Ajar(_) | TargetServer::Open(_) => {
                panic!("target is not a ClosedTarget")
            }
        }
    }

    fn as_ajar(&self) -> &Server<AjarTarget> {
        match self {
            TargetServer::Ajar(server) => server,
            TargetServer::Closed(_) | TargetServer::Open(_) => {
                panic!("target is not an AjarTarget")
            }
        }
    }

    fn as_open(&self) -> &Server<OpenTarget> {
        match self {
            TargetServer::Open(server) => server,
            TargetServer::Closed(_) | TargetServer::Ajar(_) => {
                panic!("target is not an OpenTarget")
            }
        }
    }
}

struct RunnerServer {
    runner_server: Server<Runner>,
    target: Option<TargetServer>,
    deferred_responders: DeferredResponderMap,
    tag: TestTag,
    scope: fasync::ScopeHandle,
}

impl RunnerServer {
    fn new(runner_server: Server<Runner>, scope: fasync::ScopeHandle) -> Self {
        Self {
            runner_server,
            target: None,
            deferred_responders: Arc::new(Mutex::new(HashMap::new())),
            tag: TestTag(None),
            scope,
        }
    }

    fn target(&self) -> &TargetServer {
        self.target.as_ref().expect(
            "the Runner is trying to access the Target either before Start() or after teardown",
        )
    }
}

impl RunnerServerHandler for RunnerServer {
    async fn get_version(&mut self, responder: Responder<runner::GetVersion>) {
        responder.respond(SERVER_SUITE_VERSION).await.expect("sending version should succeed");
    }

    async fn check_alive(&mut self, responder: Responder<runner::CheckAlive>) {
        responder.respond(()).await.expect("sending CheckAlive response should succeed");
    }

    async fn start(
        &mut self,
        request: Request<runner::Start>,
        responder: Responder<runner::Start>,
    ) {
        assert!(self.target.is_none(), "must only call Start() once");
        let payload = request.payload();
        self.tag = TestTag(Some(payload.test));
        info!("{} Handling Runner::Start", self.tag);

        if DISABLED_TESTS.contains(&payload.test) {
            responder
                .respond_err(StartError::TestDisabled)
                .await
                .expect("sending TestDisabled error should succeed");
            return;
        }

        let runner_server = self.runner_server.clone();
        let deferred_responders = Arc::clone(&self.deferred_responders);
        let child_scope = self.scope.clone();
        let tag = self.tag;

        match payload.any_target {
            AnyTarget::Closed(target_end) => {
                let dispatcher = ServerDispatcher::new(target_end);
                self.target = Some(TargetServer::Closed(dispatcher.server()));
                self.scope.spawn(async move {
                    let result = dispatcher
                        .run(ClosedTargetHandler {
                            runner_server: runner_server.clone(),
                            deferred_responders: Arc::clone(&deferred_responders),
                            scope: child_scope,
                            tag,
                        })
                        .await;
                    drop(std::mem::take(&mut *deferred_responders.lock().unwrap()));
                    let reason = teardown_reason(result.err());
                    info!("{tag} Sending OnTeardown event: {reason:?}");
                    let _ = runner_server.on_teardown(reason).await;
                });
            }
            AnyTarget::Ajar(target_end) => {
                let dispatcher = ServerDispatcher::new(target_end);
                self.target = Some(TargetServer::Ajar(dispatcher.server()));
                self.scope.spawn(async move {
                    let result = dispatcher
                        .run(AjarTargetHandler { runner_server: runner_server.clone(), tag })
                        .await;
                    let reason = teardown_reason(result.err());
                    info!("{tag} Sending OnTeardown event: {reason:?}");
                    let _ = runner_server.on_teardown(reason).await;
                });
            }
            AnyTarget::Open(target_end) => {
                let dispatcher = ServerDispatcher::new(target_end);
                self.target = Some(TargetServer::Open(dispatcher.server()));
                self.scope.spawn(async move {
                    let result = dispatcher
                        .run(OpenTargetHandler { runner_server: runner_server.clone(), tag })
                        .await;
                    let reason = teardown_reason(result.err());
                    info!("{tag} Sending OnTeardown event: {reason:?}");
                    let _ = runner_server.on_teardown(reason).await;
                });
            }
        }

        responder.respond(()).await.expect("sending Start response should succeed");
    }

    async fn shutdown_with_epitaph(
        &mut self,
        request: Request<runner::ShutdownWithEpitaph>,
        responder: Responder<runner::ShutdownWithEpitaph>,
    ) {
        info!("{} Handling Runner::ShutdownWithEpitaph", self.tag);
        let epitaph_status = request.payload().epitaph_status;
        if let Some(target) = &self.target {
            target.close_with_epitaph(epitaph_status);
        }
        responder.respond(()).await.expect("sending ShutdownWithEpitaph response should succeed");
    }

    async fn close_without_epitaph(&mut self, responder: Responder<runner::CloseWithoutEpitaph>) {
        info!("{} Handling Runner::CloseWithoutEpitaph", self.tag);
        if let Some(target) = &self.target {
            target.close();
        }
        responder.respond(()).await.expect("sending CloseWithoutEpitaph response should succeed");
    }

    async fn send_closed_target_no_payload_event(
        &mut self,
        responder: Responder<runner::SendClosedTargetNoPayloadEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetNoPayloadEvent", self.tag);
        self.target()
            .as_closed()
            .on_event_no_payload()
            .await
            .expect("sending ClosedTarget::OnEventNoPayload should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetNoPayloadEvent response should succeed");
    }

    async fn send_closed_target_struct_payload_event(
        &mut self,
        request: Request<runner::SendClosedTargetStructPayloadEvent>,
        responder: Responder<runner::SendClosedTargetStructPayloadEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetStructPayloadEvent", self.tag);
        self.target()
            .as_closed()
            .on_event_struct_payload(request.payload().v)
            .await
            .expect("sending ClosedTarget::OnEventStructPayload should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetStructPayloadEvent response should succeed");
    }

    async fn send_closed_target_table_payload_event(
        &mut self,
        request: Request<runner::SendClosedTargetTablePayloadEvent>,
        responder: Responder<runner::SendClosedTargetTablePayloadEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetTablePayloadEvent", self.tag);
        let payload = TablePayload { v: Some(request.payload().v), ..Default::default() };
        self.target()
            .as_closed()
            .on_event_table_payload_with(payload)
            .await
            .expect("sending ClosedTarget::OnEventTablePayload should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetTablePayloadEvent response should succeed");
    }

    async fn send_closed_target_union_payload_event(
        &mut self,
        request: Request<runner::SendClosedTargetUnionPayloadEvent>,
        responder: Responder<runner::SendClosedTargetUnionPayloadEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetUnionPayloadEvent", self.tag);
        self.target()
            .as_closed()
            .on_event_union_payload_with(UnionPayload::V(request.payload().v))
            .await
            .expect("sending ClosedTarget::OnEventUnionPayload should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetUnionPayloadEvent response should succeed");
    }

    async fn send_closed_target_transferable_signalable_event(
        &mut self,
        request: Request<runner::SendClosedTargetTransferableSignalableEvent>,
        responder: Responder<runner::SendClosedTargetTransferableSignalableEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetTransferableSignalableEvent", self.tag);
        let event = zx::Event::from(request.payload().handle);
        if let Err(error) =
            self.target().as_closed().on_event_transferable_signalable_event(event).await
        {
            warn!(
                "{} Failed sending ClosedTarget::OnEventTransferableSignalableEvent: {error:?}",
                self.tag
            );
        }
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetTransferableSignalableEvent response should succeed");
    }

    async fn send_closed_target_byte_vector_event(
        &mut self,
        request: Request<runner::SendClosedTargetByteVectorEvent>,
        responder: Responder<runner::SendClosedTargetByteVectorEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetByteVectorEvent", self.tag);
        let bytes =
            vec![0u8; request.payload().n.try_into().expect("byte count should fit in usize")];
        if let Err(error) = self.target().as_closed().on_event_byte_vector(bytes).await {
            warn!("{} Failed sending ClosedTarget::OnEventByteVector: {error:?}", self.tag);
        }
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetByteVectorEvent response should succeed");
    }

    async fn send_closed_target_handle_vector_event(
        &mut self,
        request: Request<runner::SendClosedTargetHandleVectorEvent>,
        responder: Responder<runner::SendClosedTargetHandleVectorEvent>,
    ) {
        info!("{} Handling Runner::SendClosedTargetHandleVectorEvent", self.tag);
        let handles: Vec<zx::Event> =
            (0..request.payload().n).map(|_| zx::Event::create()).collect();
        if let Err(error) = self.target().as_closed().on_event_handle_vector(handles).await {
            warn!("{} Failed sending ClosedTarget::OnEventHandleVector: {error:?}", self.tag);
        }
        responder
            .respond(())
            .await
            .expect("sending SendClosedTargetHandleVectorEvent response should succeed");
    }

    async fn send_ajar_target_strict_event(
        &mut self,
        responder: Responder<runner::SendAjarTargetStrictEvent>,
    ) {
        info!("{} Handling Runner::SendAjarTargetStrictEvent", self.tag);
        self.target()
            .as_ajar()
            .strict_event()
            .await
            .expect("sending AjarTarget::StrictEvent should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendAjarTargetStrictEvent response should succeed");
    }

    async fn send_ajar_target_flexible_event(
        &mut self,
        responder: Responder<runner::SendAjarTargetFlexibleEvent>,
    ) {
        info!("{} Handling Runner::SendAjarTargetFlexibleEvent", self.tag);
        self.target()
            .as_ajar()
            .flexible_event()
            .await
            .expect("sending AjarTarget::FlexibleEvent should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendAjarTargetFlexibleEvent response should succeed");
    }

    async fn send_open_target_strict_event(
        &mut self,
        responder: Responder<runner::SendOpenTargetStrictEvent>,
    ) {
        info!("{} Handling Runner::SendOpenTargetStrictEvent", self.tag);
        self.target()
            .as_open()
            .strict_event()
            .await
            .expect("sending OpenTarget::StrictEvent should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendOpenTargetStrictEvent response should succeed");
    }

    async fn send_open_target_flexible_event(
        &mut self,
        responder: Responder<runner::SendOpenTargetFlexibleEvent>,
    ) {
        info!("{} Handling Runner::SendOpenTargetFlexibleEvent", self.tag);
        self.target()
            .as_open()
            .flexible_event()
            .await
            .expect("sending OpenTarget::FlexibleEvent should succeed");
        responder
            .respond(())
            .await
            .expect("sending SendOpenTargetFlexibleEvent response should succeed");
    }

    async fn complete_deferred_two_way(
        &mut self,
        request: Request<runner::CompleteDeferredTwoWay>,
        responder: Responder<runner::CompleteDeferredTwoWay>,
    ) {
        let id = request.payload().id;
        info!("{} Handling Runner::CompleteDeferredTwoWay(id={id})", self.tag);
        let deferred = self
            .deferred_responders
            .lock()
            .unwrap()
            .remove(&id)
            .unwrap_or_else(|| panic!("{} no deferred call with id {id}", self.tag));
        deferred.respond(id).await.expect("sending DeferredTwoWay response should succeed");
        responder
            .respond(())
            .await
            .expect("sending CompleteDeferredTwoWay response should succeed");
    }

    async fn drop_deferred_two_way(
        &mut self,
        request: Request<runner::DropDeferredTwoWay>,
        responder: Responder<runner::DropDeferredTwoWay>,
    ) {
        let id = request.payload().id;
        info!("{} Handling Runner::DropDeferredTwoWay(id={id})", self.tag);
        let deferred = self
            .deferred_responders
            .lock()
            .unwrap()
            .remove(&id)
            .unwrap_or_else(|| panic!("{} no deferred call with id {id}", self.tag));
        drop(deferred);
        responder.respond(()).await.expect("sending DropDeferredTwoWay response should succeed");
    }
}

#[fuchsia::main(logging_tags = ["rust_next"])]
async fn main() {
    let scope = fasync::Scope::new();
    let scope_handle = scope.to_handle();

    let mut service_fs = ServiceFs::new();
    service_fs.dir("svc").add_fidl_next_protocol::<Runner, _>(move |runner_server| {
        RunnerServer::new(runner_server, scope_handle.clone())
    });
    service_fs
        .take_and_serve_directory_handle()
        .expect("serving outgoing directory should succeed");

    info!("Rust next serversuite runner: ready!");
    service_fs.collect::<()>().await;
    scope.join().await;
}
