// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FIDL server dynsuite runner for `fidl_next` bindings.

use fidl_next::{ProtocolError, Request, Responder, Server, ServerDispatcher};
use fidl_next_fidl_serversuite::{
    AjarTarget, AjarTargetServerHandler, AnyTarget, ClosedTarget, ClosedTargetServerHandler,
    ClosedTargetTwoWayResultRequest, ClosedTargetTwoWayTablePayloadResponse,
    ClosedTargetTwoWayUnionPayloadRequest, ClosedTargetTwoWayUnionPayloadResponse, OpenTarget,
    OpenTargetFlexibleTwoWayErrRequest, OpenTargetFlexibleTwoWayFieldsErrRequest,
    OpenTargetServerHandler, OpenTargetStrictTwoWayErrRequest,
    OpenTargetStrictTwoWayFieldsErrRequest, Runner, RunnerServerHandler, SERVER_SUITE_VERSION,
    StartError, TeardownReason, Test, UnknownMethodType, closed_target, open_target, runner,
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
    Test::ReplySendingDoNotReportPeerClosed,
    // `fidl_next_protocol::wire::MessageHeader` does not validate wire format V2 or the magic
    // number byte during header decoding.
    Test::BadMagicNumberCausesClose,
    Test::V1TwoWayNoPayload,
    Test::V1TwoWayStructPayload,
    // `fidl_next` uses `zx_channel_read`/`zx_channel_write` rather than `*_etc` and does not yet
    // validate or attenuate handle object types and rights.
    Test::ClientSendsWrongHandleType,
    Test::ClientSendsTooManyRights,
    Test::ClientSendsTooFewRights,
    Test::ServerSendsWrongHandleType,
    Test::ServerSendsTooManyRights,
    Test::ServerSendsTooFewRights,
    // Terminal transport errors when sending a reply via `Responder` do not tear down the
    // `ServerDispatcher` connection.
    Test::ResponseExceedsByteLimit,
    Test::ResponseExceedsHandleLimit,
    // Generated server dispatchers invoke `on_unknown_interaction` before rejecting strict unknown
    // methods or ajar two-way unknown methods, do not pass `UnknownMethodType`, and encode the
    // request ordinal rather than `ORD_FRAMEWORK_ERR` in `Responder::respond_framework_error`.
    Test::UnknownStrictOneWayOpenProtocol,
    Test::UnknownStrictTwoWayOpenProtocol,
    Test::UnknownFlexibleTwoWayOpenProtocol,
    Test::UnknownFlexibleTwoWayHandleOpenProtocol,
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

struct ClosedTargetHandler {
    runner_server: Server<Runner>,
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
        let response =
            ClosedTargetTwoWayTablePayloadResponse { v: request.payload().v, ..Default::default() };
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
        let payload = request.payload();
        let ClosedTargetTwoWayUnionPayloadRequest::V(value) = payload else {
            panic!("{} unexpected union value: {payload:?}", self.tag);
        };
        responder
            .respond(ClosedTargetTwoWayUnionPayloadResponse::V(value))
            .await
            .expect("sending TwoWayUnionPayload response should succeed");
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
}

struct AjarTargetHandler {
    runner_server: Server<Runner>,
    tag: TestTag,
}

impl AjarTargetServerHandler for AjarTargetHandler {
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
    fn close_with_epitaph(&self, epitaph_status: i32) {
        match self {
            TargetServer::Closed(server) => server.close_with_epitaph(epitaph_status),
            TargetServer::Ajar(server) => server.close_with_epitaph(epitaph_status),
            TargetServer::Open(server) => server.close_with_epitaph(epitaph_status),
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
    tag: TestTag,
    scope: fasync::ScopeHandle,
}

impl RunnerServer {
    fn new(runner_server: Server<Runner>, scope: fasync::ScopeHandle) -> Self {
        Self { runner_server, target: None, tag: TestTag(None), scope }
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
        let tag = self.tag;

        match payload.any_target {
            AnyTarget::Closed(target_end) => {
                let dispatcher = ServerDispatcher::new(target_end);
                self.target = Some(TargetServer::Closed(dispatcher.server()));
                self.scope.spawn(async move {
                    let result = dispatcher
                        .run(ClosedTargetHandler { runner_server: runner_server.clone(), tag })
                        .await;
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
        self.target().close_with_epitaph(epitaph_status);
        responder.respond(()).await.expect("sending ShutdownWithEpitaph response should succeed");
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
