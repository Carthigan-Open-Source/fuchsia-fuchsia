// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use bt_map::packets::event_report::*;
use bt_map::{Error, MapSupportedFeatures};
use bt_obex::header::{Header, HeaderIdentifier, HeaderSet};
use bt_obex::operation::{OpCode, ResponseCode as OperationResponseCode};
use bt_obex::profile::transport_type_from_protocol;
use bt_obex::server::*;
use fidl::endpoints::{ClientEnd, Proxy};
use fidl_fuchsia_bluetooth_map::{
    AccessorSetNotificationRegistrationResponder, Notification, NotificationRegistrationMarker,
    NotificationRegistrationNewEventReportRequest, NotificationRegistrationProxy,
};
use fuchsia_async::{self as fasync, TimeoutExt};
use fuchsia_bluetooth::profile::ProtocolDescriptor;
use fuchsia_bluetooth::types::Channel;
use fuchsia_sync::Mutex;
use futures::StreamExt;
use futures::channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use futures::channel::{mpsc, oneshot};
use futures::future::{FutureExt, TryFutureExt};
use log::{info, warn};
use objects::Parser;
use std::collections::HashMap;
use std::io::Cursor;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use uuid::{Uuid, uuid};

const MAS_INSTANCE_ID_TAG_ID: MasInstanceId = 0x0F;
/// MAP v1.4.2 Section 6.3 Table 6.5.
pub(crate) const MNS_TARGET_UUID: Uuid = uuid!("bb582b41-420c-11db-b0de-0800200c9a66");
const OBEX_CONNECT_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);

pub type MasInstanceId = u8;
/// Monotonically increasing identifier for a single MNS session registration attempt.
///
/// Internal to `bt-map-mce` (not sent on the wire) and stored in transient states so rollbacks
/// and transitions after an `.await` only mutate the attempt they belong to.
pub type SessionId = u64;

/// Thread-safe representation of the Message Notification Service session and its
/// initialization state.
#[derive(Default)]
pub struct Session {
    state: Mutex<State>,
    next_id: AtomicU64,
}

/// Signal used to send to active Accessor to perform actions based on
/// current Session status.
pub enum SessionSignal {
    // Client no longer wishes to to receive notifications from the
    // current session. Unregister notifications from all relevant
    // MAS instances.
    UnregisterNotifications,
    // Underlying OBEX server connection has been disconnected.
    // Session should terminate.
    Terminate,
}

pub struct SessionMaterial {
    relayer_proxy: NotificationRegistrationProxy,
    responder: AccessorSetNotificationRegistrationResponder,
    signal_sender: Sender<SessionSignal>,
}

// UIDs of MAS instances (aka Repositories) that are not yet registered
// for notifications.
#[derive(Default)]
enum State {
    #[default]
    NotInitialized,
    // MNS session was initiated and we're pending for connection request
    // from the remote MSE peer.
    Requested {
        id: SessionId,
        initiating_mas_id: MasInstanceId,
        // Map of MAS instances for which we want to establish a MNS
        // session for.
        mas_instances: HashMap<MasInstanceId, MapSupportedFeatures>,
        session_material: SessionMaterial,
    },
    // The MNS connection process has started and is awaiting the OBEX connection.
    Connecting {
        id: SessionId,
        mas_instances: HashMap<MasInstanceId, MapSupportedFeatures>,
    },
    // OBEX connection to the remote MSE peer was established and
    // the session is serving event reports from the peer to the client
    // through the FIDL protocol.
    Running {
        mas_instances: HashMap<MasInstanceId, MapSupportedFeatures>,
        // The background task that manages the MNS session. This task handles
        // the OBEX connection, relays event reports to the FIDL client, and
        // manages session termination. The task is dropped when the state
        // changes, which cancels the task and cleans up the session.
        _task: fasync::Task<()>,
    },
}

impl Session {
    /// Initializes a [Session] from an Accessor client's request
    /// to register for notifications. `initiating_mas_id` must be present in
    /// `mas_instances`. On success, [Session] is in [State::Requested] state
    /// and returns its [SessionId].
    /// If the initialization fails, `responder` is consumed to
    /// respond to the register notification request with an error.
    pub fn initialize(
        &self,
        mas_instances: HashMap<MasInstanceId, MapSupportedFeatures>,
        initiating_mas_id: MasInstanceId,
        relayer_client: ClientEnd<NotificationRegistrationMarker>,
        responder: AccessorSetNotificationRegistrationResponder,
        signal_sender: Sender<SessionSignal>,
    ) -> Result<SessionId, Error> {
        let mut lock = self.state.lock();
        let State::NotInitialized = *lock else {
            let _ = responder.send(Err(Error::InvalidMnsState.into()));
            return Err(Error::InvalidMnsState);
        };
        if !mas_instances.contains_key(&initiating_mas_id) {
            let _ = responder.send(Err(Error::InvalidParameters.into()));
            return Err(Error::InvalidParameters);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let relayer_proxy = relayer_client.into_proxy();
        *lock = State::Requested {
            id,
            initiating_mas_id,
            mas_instances,
            session_material: SessionMaterial { relayer_proxy, responder, signal_sender },
        };
        Ok(id)
    }

    /// Rolls back a [State::Requested] session matching `session_id` to [State::NotInitialized]
    /// and replies to its stored FIDL responder with `error`.
    pub fn fail_requested(&self, session_id: SessionId, error: fidl_fuchsia_bluetooth_map::Error) {
        let material = {
            let mut lock = self.state.lock();
            match std::mem::replace(&mut *lock, State::NotInitialized) {
                State::Requested { id, session_material, .. } if id == session_id => {
                    session_material
                }
                prev_state => {
                    // Does nothing if the session has already progressed past [State::Requested]
                    // or been replaced by a newer session.
                    *lock = prev_state;
                    return;
                }
            }
        };
        let _ = material
            .responder
            .send(Err(error))
            .inspect_err(|e| warn!(e:%; "Failed to send FIDL response"));
    }

    /// Resets a [State::Connecting] session matching `session_id` to [State::NotInitialized]
    /// and always replies to `responder` with `error` after releasing the state lock, even if the
    /// session has already changed or `session_id` no longer matches.
    fn fail_connecting(
        &self,
        session_id: SessionId,
        responder: AccessorSetNotificationRegistrationResponder,
        error: fidl_fuchsia_bluetooth_map::Error,
    ) {
        {
            let mut lock = self.state.lock();
            if matches!(*lock, State::Connecting { id, .. } if id == session_id) {
                *lock = State::NotInitialized;
            }
        }
        let _ =
            responder.send(Err(error)).inspect_err(|e| warn!(e:%; "Failed to send FIDL response"));
    }

    /// Set the [Session] as not initialized.
    pub fn clean_up(&self) {
        let mut lock = self.state.lock();
        let _ = std::mem::replace(&mut *lock, State::NotInitialized);
    }

    /// Returns the MAS instances that the notification session is
    /// initialized to look out for notifications for.
    /// If the [Session] isn't initialized, returns empty map.
    pub fn mas_instances(&self) -> HashMap<u8, MapSupportedFeatures> {
        let lock = self.state.lock();
        match &(*lock) {
            State::NotInitialized => HashMap::default(),
            State::Requested { mas_instances, .. } => mas_instances.clone(),
            State::Running { mas_instances, .. } => mas_instances.clone(),
            State::Connecting { mas_instances, .. } => mas_instances.clone(),
        }
    }

    /// Accepts incoming L2CAP/RFCOMM connection from the remote MSE peer to connect to the
    /// MNS server.
    /// On success, [Session] transitions to [State::Running] and returns the MAS instance ID
    /// that initiated the session.
    /// On failure after leaving [State::Requested], [Session] is reset to [State::NotInitialized]
    /// if it still represents this connecting attempt, and the stored FIDL responder receives an
    /// error. If [Session] is not in [State::Requested], returns [Error::InvalidMnsState] without
    /// modifying state.
    pub async fn run(
        &self,
        protocol: Vec<ProtocolDescriptor>,
        channel: Channel,
    ) -> Result<MasInstanceId, Error> {
        // Atomically transition from Requested -> Connecting.
        let (session_id, initiating_mas_id, mas_instances, session_material) = {
            let mut lock = self.state.lock();
            let prev_state = std::mem::replace(&mut *lock, State::NotInitialized);
            let State::Requested { id, initiating_mas_id, mas_instances, session_material } =
                prev_state
            else {
                *lock = prev_state;
                return Err(Error::InvalidMnsState);
            };
            *lock = State::Connecting { id, mas_instances: mas_instances.clone() };
            (id, initiating_mas_id, mas_instances, session_material)
        };

        let SessionMaterial { responder, relayer_proxy, mut signal_sender } = session_material;

        let Some(transport_type) = transport_type_from_protocol(&protocol) else {
            self.fail_connecting(session_id, responder, fidl_fuchsia_bluetooth_map::Error::Unknown);
            return Err(Error::other(format!(
                "can't determine TransportType from protocols {protocol:?}"
            )));
        };
        let (handler, mut notification_receiver) = ServerHandler::new();

        let obex_server_task = match handler.start_obex(channel, transport_type).await {
            Ok(task) => task,
            Err(e) => {
                self.fail_connecting(
                    session_id,
                    responder,
                    fidl_fuchsia_bluetooth_map::Error::Unknown,
                );
                return Err(e);
            }
        };

        {
            let mut lock = self.state.lock();
            if !matches!(*lock, State::Connecting { id, .. } if id == session_id) {
                drop(lock);
                let _ = responder
                    .send(Err(fidl_fuchsia_bluetooth_map::Error::Unknown))
                    .inspect_err(|e| warn!(e:%; "Failed to send FIDL response"));
                return Err(Error::InvalidMnsState);
            }

            // Session should process the obex server task as well as notifications that we receive from the peer.
            let session_task = fasync::Task::spawn(async move {
                let mut obex_server_fut = obex_server_task.fuse();
                let mut fidl_closed_fut = pin!(relayer_proxy.on_closed().fuse());
                info!("MNS session task started");
                loop {
                    futures::select! {
                        res = obex_server_fut => {
                            info!(res:?; "Underlying OBEX connection terminated");
                            break;
                        }
                        item = notification_receiver.select_next_some() => {
                            let _ = relayer_proxy.new_event_report(&NotificationRegistrationNewEventReportRequest {
                                    notification: Some(item.0),
                                    received: Some(item.1.into_zx().into_nanos()),
                                    ..Default::default()
                                })
                                .await
                                .inspect_err(|err| warn!(err:%; "Failed to send new event report"));
                        }
                        // FIDL server end closed which means the client no longer needs the service.
                        _ = fidl_closed_fut => {
                            if let Err(e) = signal_sender.try_send(SessionSignal::UnregisterNotifications) {
                                warn!(e:?; "Failed to send session signal");
                            }
                        }
                    }
                }
                info!("MNS session task completed");
                if let Err(e) = signal_sender.try_send(SessionSignal::Terminate) {
                    warn!(e:?; "Failed to send session signal");
                }
            });
            *lock = State::Running { mas_instances, _task: session_task };
        }

        let _ = responder.send(Ok(())).inspect_err(|e| warn!(e:%; "Failed to send FIDL response"));
        Ok(initiating_mas_id)
    }
}

/// Implements the [ObexServerHandler] to handle OBEX requests from remote
/// MNS OBEX client.
struct ServerHandler {
    notification_sender: UnboundedSender<(Notification, fasync::MonotonicInstant)>,
    // Expected to be `Some<T>` until the OBEX CONNECT operation is completed, after which it will
    // be `None`.
    obex_connection_notifier: Option<oneshot::Sender<Result<(), Error>>>,
}

impl ServerHandler {
    /// Creates a new OBEX server handler for Message Notification Server and an [UnboundedReceiver]
    /// for notifications received through the PUT operation from the peer.
    fn new() -> (Self, UnboundedReceiver<(Notification, fasync::MonotonicInstant)>) {
        let (notification_sender, notification_receiver) = mpsc::unbounded();
        (Self { notification_sender, obex_connection_notifier: None }, notification_receiver)
    }

    async fn start_obex(
        mut self,
        channel: Channel,
        transport_type: TransportType,
    ) -> Result<fasync::Task<Result<(), Error>>, Error> {
        // Create a one-shot channel for OBEX connection establishment.
        let (connect_sender, connect_receiver) = oneshot::channel();

        // Start OBEX server in the background.
        self.obex_connection_notifier = Some(connect_sender);
        let obex_server = ObexServer::new(channel, transport_type, Box::new(self));

        let obex_server_task = fasync::Task::local(obex_server.run().map_err(|e| Error::Obex(e)));
        connect_receiver
            .map(|res| match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Error::other(e)),
                Err(e) => Err(Error::other(e)),
            })
            .on_timeout(OBEX_CONNECT_TIMEOUT, || {
                Err(Error::other("timed out waiting for OBEX CONNECT"))
            })
            .await?;
        Ok(obex_server_task)
    }
}

#[async_trait]
impl ObexServerHandler for ServerHandler {
    async fn connect(&mut self, headers: HeaderSet) -> Result<HeaderSet, ObexOperationError> {
        // We only expect one OBEX CONNECT.
        let Some(conn_notifier) = self.obex_connection_notifier.take() else {
            warn!("Unexpected incoming MNS connection request. Ignoring...");
            return Err(new_operation_error(
                OperationResponseCode::Forbidden,
                "MNS Obex connection already exists",
            ));
        };

        let err = new_operation_error(
            OperationResponseCode::BadRequest,
            &format!("Invalid headers: {headers:?}"),
        );
        let Some(Header::Target(val)) = headers.get(&HeaderIdentifier::Target) else {
            let _ = conn_notifier.send(Err(Error::Obex(bt_obex::ObexError::operation(
                OpCode::Connect,
                "Missing target header",
            ))));
            return Err(err);
        };

        // Target UUID based on MAP v1.4.2 Section 6.3.
        if Uuid::from_slice(val.as_slice()) != Ok(MNS_TARGET_UUID) {
            let _ = conn_notifier.send(Err(Error::Obex(bt_obex::ObexError::operation(
                OpCode::Connect,
                "Invalid target value",
            ))));
            return Err(err);
        }

        // See MAP v1.4.2 Section 6.4.1 for response headers of Connect operation.
        // We omit adding ConnectionId header since it'll be automatically
        // handled by the ObexServer.
        let response_headers =
            HeaderSet::from_headers(vec![Header::Who(MNS_TARGET_UUID.into_bytes().to_vec())])
                .unwrap();

        // Notify that the connection was established successfully.
        let _ = conn_notifier.send(Ok(()));
        Ok(response_headers)
    }

    async fn disconnect(&mut self, _headers: HeaderSet) -> HeaderSet {
        // The session lifecycle, including disconnection, is managed by the `session_task` in
        // `Session::run`. No explicit cleanup is needed here.
        HeaderSet::new()
    }

    async fn set_path(
        &mut self,
        _headers: HeaderSet,
        _backup: bool,
        _create: bool,
    ) -> Result<HeaderSet, ObexOperationError> {
        Err(new_operation_error(
            OperationResponseCode::MethodNotAllowed,
            "Set Path not yet implemented",
        ))
    }

    async fn get_info(&mut self, _headers: HeaderSet) -> Result<HeaderSet, ObexOperationError> {
        Err(new_operation_error(
            OperationResponseCode::MethodNotAllowed,
            "Get Info not yet implemented",
        ))
    }

    async fn get_data(
        &mut self,
        _headers: HeaderSet,
    ) -> Result<(Vec<u8>, HeaderSet), ObexOperationError> {
        Err(new_operation_error(
            OperationResponseCode::MethodNotAllowed,
            "Get Data not yet implemented",
        ))
    }

    /// Checks if the put request is the SendEvent from MAP v1.4.3
    /// Section 5.1.
    async fn put(
        &mut self,
        data: Vec<u8>,
        headers: HeaderSet,
    ) -> Result<HeaderSet, ObexOperationError> {
        let received_time = fasync::MonotonicInstant::now();
        // Check connection ID.
        if !headers.contains_header(&HeaderIdentifier::ConnectionId) {
            return Err(new_operation_error(
                OperationResponseCode::NotAcceptable,
                "Connection ID header missing",
            ));
        };
        let app_params =
            headers.get(&HeaderIdentifier::ApplicationParameters).ok_or_else(|| {
                new_operation_error(
                    OperationResponseCode::NotAcceptable,
                    "Application Parameters header missing",
                )
            })?;
        let Header::ApplicationParameters(params) = app_params else { unreachable!() };

        // Parse MAS instance ID.
        let Some((_tag, value)) = params.iter().find(|&&(t, _)| t == MAS_INSTANCE_ID_TAG_ID) else {
            return Err(new_operation_error(
                OperationResponseCode::NotAcceptable,
                "Missing MAS instance ID application parameters",
            ));
        };
        if value.len() != 1 {
            return Err(new_operation_error(
                OperationResponseCode::NotAcceptable,
                "Invalid MAS instance ID value",
            ));
        }
        let mas_instance_id = value[0];

        let event_report = EventReport::parse(Cursor::new(data)).map_err(|e| {
            new_operation_error(OperationResponseCode::NotAcceptable, &format!("{e:?}"))
        })?;

        let maybe_notification: Result<Notification, _> = (&event_report).try_into();
        let Ok(mut notification) = maybe_notification else {
            warn!(e:% = maybe_notification.err().unwrap();  "Failed to convert event report to notification: {event_report:?}");
            return Ok(HeaderSet::new());
        };

        // Send the notification to the FIDL server end.
        notification.mas_instance_id = Some(mas_instance_id);
        let _ = self
            .notification_sender
            .unbounded_send((notification, received_time))
            .inspect_err(|err| warn!(err:%; "Failed to relay notification"));
        Ok(HeaderSet::new())
    }

    async fn delete(&mut self, headers: HeaderSet) -> Result<HeaderSet, ObexOperationError> {
        // Unlike other handler methods, we don't return an error and just ignore delete requests
        // since underlying OBEX operation is still PUT so it's not totally unexpected.
        warn!(
            "Received unexpected OBEX DELETE operation for headers: {headers:?}. Ignoring request"
        );
        Ok(HeaderSet::new())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use async_test_helpers::expect_stream_item;
    use async_utils::PollExt;
    use bt_channel_test_support::{Transport, create_test_channels};
    use bt_obex::operation::{RequestPacket, ResponsePacket};
    use fidl::endpoints::{create_proxy_and_stream, create_request_stream};
    use fidl_fuchsia_bluetooth_bredr as bredr;
    use fidl_fuchsia_bluetooth_map::{
        AccessorMarker, AccessorRequest, AccessorSetNotificationRegistrationRequest,
        NotificationRegistrationMarker, NotificationRegistrationRequest,
        NotificationRegistrationRequestStream,
    };
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::profile::DataElement;
    use futures::SinkExt;
    use futures::channel::mpsc::Receiver;
    use objects::Builder;
    use packet_encoding::Encodable;
    use std::pin::pin;
    use test_case::test_case;

    // Version = 1.0, Flags = 0, Max packet = 0xffff.
    const CONNECTION_RESPONSE_DATA: [u8; 4] = [0x10, 0x00, 0xff, 0xff];
    const TEST_MAS_ID_1: u8 = 1;
    const TEST_MAS_ID_2: u8 = 2;

    /// Sends the `packet` over the provided `channel`.
    #[track_caller]
    pub(crate) fn send_packet<T>(exec: &mut fasync::TestExecutor, channel: &mut Channel, packet: T)
    where
        T: Encodable,
        <T as Encodable>::Error: std::fmt::Debug,
    {
        let mut buf = vec![0; packet.encoded_len()];
        packet.encode(&mut buf[..]).expect("can encode packet");
        let write_fut = channel.send(buf.to_vec());
        exec.run_until_stalled(&mut pin!(write_fut))
            .expect("write to channel success")
            .expect("write successful");
    }

    fn l2cap_protocol() -> Vec<ProtocolDescriptor> {
        vec![ProtocolDescriptor {
            protocol: bredr::ProtocolIdentifier::L2Cap,
            params: vec![DataElement::Uint16(1234)],
        }]
    }

    fn rfcomm_protocol() -> Vec<ProtocolDescriptor> {
        vec![
            ProtocolDescriptor { protocol: bredr::ProtocolIdentifier::L2Cap, params: vec![] },
            ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::Rfcomm,
                params: vec![DataElement::Uint8(8)],
            },
        ]
    }

    // Starts the MNS session and returns the high-level AccessorProxy
    // Accessor server request stream, remote peer end of the OBEX connection,
    // and the repository notifier client that can be used for testing.
    // The MNS is registered for two MASes (MAS with ID 1 and MAS with ID 2).
    fn run_mns_session(
        exec: &mut fasync::TestExecutor,
        transport: Transport,
        protocol: Vec<ProtocolDescriptor>,
    ) -> (Channel, NotificationRegistrationRequestStream, Session, Receiver<SessionSignal>) {
        // Set up fake client request for notifications.
        let (accessor_proxy, mut accessor_requests) = create_proxy_and_stream::<AccessorMarker>();
        let (relayer_client, relayer_request_stream) =
            create_request_stream::<NotificationRegistrationMarker>();
        let register_fut = accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![TEST_MAS_ID_1, TEST_MAS_ID_2]),
                server: Some(relayer_client),
                ..Default::default()
            },
        );
        let (session_signal_sender, session_signal_receiver) = mpsc::channel(1);

        let mut register_fut = pin!(register_fut);

        let request = expect_stream_item(exec, &mut accessor_requests).unwrap();
        let AccessorRequest::SetNotificationRegistration { payload, responder } = request else {
            panic!("Should have received register for notifications request");
        };

        let mas_instances = HashMap::from([
            (
                TEST_MAS_ID_1,
                MapSupportedFeatures::NOTIFICATION
                    | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
            ),
            (
                TEST_MAS_ID_2,
                MapSupportedFeatures::NOTIFICATION
                    | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
            ),
        ]);
        let session = Session::default();
        let _ = session
            .initialize(
                mas_instances,
                TEST_MAS_ID_1,
                payload.server.unwrap(),
                responder,
                session_signal_sender,
            )
            .expect("should initialize");

        let _ = exec.run_until_stalled(&mut register_fut).expect_pending("should be pending");

        // Test out Session start.
        let (local, mut remote) = create_test_channels(transport);
        {
            let run_fut = session.run(protocol, local);
            let mut run_fut = pin!(run_fut);

            // Should be pending since OBEX connection wasn't established yet.
            let _ = exec.run_until_stalled(&mut run_fut).expect_pending("should be pending");

            // Fake an incoming OBEX connection from remote server.
            let connect_packet = RequestPacket::new(
                OpCode::Connect,
                CONNECTION_RESPONSE_DATA.to_vec(),
                HeaderSet::from_headers(vec![Header::Target(MNS_TARGET_UUID.as_bytes().to_vec())])
                    .unwrap(),
            );
            send_packet(exec, &mut remote, connect_packet);

            assert_eq!(
                exec.run_until_stalled(&mut run_fut).expect("should be ready").expect("no error"),
                TEST_MAS_ID_1
            );

            let response_raw = expect_stream_item(exec, &mut remote).expect("response");
            let response = ResponsePacket::decode(&response_raw[..], OpCode::Connect)
                .expect("can decode request");
            assert_eq!(
                response.headers().get(&HeaderIdentifier::Who),
                Some(&Header::Who(MNS_TARGET_UUID.as_bytes().to_vec()))
            );
            assert_eq!(response.code(), &OperationResponseCode::Ok);
        };

        // Register notification future isn't resolved until we actually run the server.
        let _ = exec
            .run_until_stalled(&mut register_fut)
            .expect("should be ready")
            .expect("no fidl error")
            .expect("success");

        (remote, relayer_request_stream, session, session_signal_receiver)
    }

    #[track_caller]
    fn new_msg_event_report_packet(repo_id: u8, msg_handle: u64) -> RequestPacket {
        let event_report = EventReport::v1_0(vec![
            EventAttribute::Type(Type::NewMessage),
            EventAttribute::Handle(msg_handle),
            EventAttribute::Folder("TELECOM/MSG/INBOX".to_string()),
            EventAttribute::MessageType(bt_map::MessageType::SmsCdma),
        ])
        .unwrap();
        let mut buf = Vec::new();
        event_report.build(&mut buf).unwrap();

        RequestPacket::new(
            OpCode::PutFinal,
            vec![],
            HeaderSet::from_headers(vec![
                Header::ConnectionId(1.try_into().unwrap()),
                Header::Type("x-bt/MAP-event-report".to_string().into()),
                Header::ApplicationParameters(
                    vec![(0x0F /* MASInstanceID */, vec![repo_id])].into(),
                ),
                Header::EndOfBody(buf),
            ])
            .unwrap(),
        )
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn new_event_report(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut remote, mut relayer_stream, _session, mut signal_receiver) =
            run_mns_session(&mut exec, transport, l2cap_protocol());

        // Mimic incoming event report from remote MNS client.
        send_packet(&mut exec, &mut remote, new_msg_event_report_packet(TEST_MAS_ID_1, 1234));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have sent notifications.
        let relayer_request =
            expect_stream_item(&mut exec, &mut relayer_stream).expect("should be ready");
        let NotificationRegistrationRequest::NewEventReport { payload, responder } =
            relayer_request
        else {
            panic!("expected new event report request");
        };
        assert_eq!(
            payload.notification,
            Some(Notification {
                type_: Some(fidl_fuchsia_bluetooth_map::NotificationType::NewMessage),
                mas_instance_id: Some(TEST_MAS_ID_1),
                message_handle: Some(1234),
                folder: Some("TELECOM/MSG/INBOX".to_string()),
                message_type: Some(fidl_fuchsia_bluetooth_map::MessageType::SMS_CDMA),
                ..Default::default()
            }),
        );
        assert!(responder.send().is_ok());

        // 2 more messages from remote peer.
        send_packet(&mut exec, &mut remote, new_msg_event_report_packet(TEST_MAS_ID_1, 2345));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        send_packet(&mut exec, &mut remote, new_msg_event_report_packet(TEST_MAS_ID_2, 1234));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Server end should have received 2 requests for new event report.
        let relayer_request =
            expect_stream_item(&mut exec, &mut relayer_stream).expect("should be ready");
        let NotificationRegistrationRequest::NewEventReport { payload: _, responder } =
            relayer_request
        else {
            panic!("expected new event report request");
        };
        assert!(responder.send().is_ok());

        let relayer_request =
            expect_stream_item(&mut exec, &mut relayer_stream).expect("should be ready");
        let NotificationRegistrationRequest::NewEventReport { payload: _, responder } =
            relayer_request
        else {
            panic!("expected new event report request");
        };
        assert!(responder.send().is_ok());

        // No more messages.
        let mut next_message = relayer_stream.next();
        let _ = exec.run_until_stalled(&mut next_message).expect_pending("should be pending");

        // We shouldn't have received any signals.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let mut signal_fut = signal_receiver.next();
        let _ = exec.run_until_stalled(&mut signal_fut).expect_pending("no outstanding signals");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn notification_registration_client_close(transport: Transport) {
        let mut exec: fuchsia_async::TestExecutor = fasync::TestExecutor::new();

        let (_remote, notifier_stream, _session, mut signal_receiver) =
            run_mns_session(&mut exec, transport, l2cap_protocol());

        // Mimic client dropping the NotificationRegistration stream.
        drop(notifier_stream);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have received signal to unregister from notifications.
        let mut signal_fut = signal_receiver.next();
        let Some(SessionSignal::UnregisterNotifications) =
            exec.run_until_stalled(&mut signal_fut).expect("should have received signal")
        else {
            panic!("unexpected signal received");
        };

        // No more signals.
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        let mut signal_fut = signal_receiver.next();
        let _ = exec.run_until_stalled(&mut signal_fut).expect_pending("no outstanding signals");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn obex_disconnect(transport: Transport) {
        let mut exec: fuchsia_async::TestExecutor = fasync::TestExecutor::new();

        let (mut remote, _notifier_stream, _session, mut signal_receiver) =
            run_mns_session(&mut exec, transport, l2cap_protocol());

        // Mimic a OBEX DISCONNECT request from remote MNS client.
        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new(OpCode::Disconnect, vec![], HeaderSet::new()),
        );

        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        // Should have received signal to terminate session.
        let mut signal_fut = signal_receiver.next();
        let Some(SessionSignal::Terminate) =
            exec.run_until_stalled(&mut signal_fut).expect("should have received signal")
        else {
            panic!("unexpected signal received");
        };

        // No more signals can be expected from this session.
        let mut signal_fut = signal_receiver.next();
        let None = exec.run_until_stalled(&mut signal_fut).expect("not pending") else {
            panic!("unexpected signal sender status");
        };
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn new_event_report_over_rfcomm(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut remote, mut relayer_stream, _session, _signal_receiver) =
            run_mns_session(&mut exec, transport, rfcomm_protocol());

        send_packet(&mut exec, &mut remote, new_msg_event_report_packet(TEST_MAS_ID_1, 1234));
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

        let relayer_request =
            expect_stream_item(&mut exec, &mut relayer_stream).expect("should be ready");
        let NotificationRegistrationRequest::NewEventReport { payload, responder } =
            relayer_request
        else {
            panic!("expected new event report request");
        };
        assert_eq!(payload.notification.and_then(|n| n.mas_instance_id), Some(TEST_MAS_ID_1));
        assert!(responder.send().is_ok());
    }

    #[fuchsia::test]
    fn initialize_empty_mas_instances_replies_with_error() {
        let mut exec = fasync::TestExecutor::new();
        let (accessor_proxy, mut accessor_requests) = create_proxy_and_stream::<AccessorMarker>();
        let (relayer_client, _relayer_stream) =
            create_request_stream::<NotificationRegistrationMarker>();
        let register_fut = accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![]),
                server: Some(relayer_client),
                ..Default::default()
            },
        );
        let mut register_fut = pin!(register_fut);
        let request = expect_stream_item(&mut exec, &mut accessor_requests).unwrap();
        let AccessorRequest::SetNotificationRegistration { payload, responder } = request else {
            panic!("expected register for notifications request");
        };

        let (signal_sender, _signal_receiver) = mpsc::channel(1);
        let session = Session::default();
        let err = session
            .initialize(
                HashMap::new(),
                TEST_MAS_ID_1,
                payload.server.unwrap(),
                responder,
                signal_sender,
            )
            .expect_err("empty mas_instances should fail");
        assert!(matches!(err, Error::InvalidParameters));

        let fidl_err = exec
            .run_until_stalled(&mut register_fut)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return map error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::BadRequest);
        assert!(session.mas_instances().is_empty());
    }

    #[fuchsia::test]
    fn initialize_missing_initiating_mas_replies_with_error() {
        let mut exec = fasync::TestExecutor::new();
        let (accessor_proxy, mut accessor_requests) = create_proxy_and_stream::<AccessorMarker>();
        let (relayer_client, _relayer_stream) =
            create_request_stream::<NotificationRegistrationMarker>();
        let mut register_fut = pin!(accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![TEST_MAS_ID_1]),
                server: Some(relayer_client),
                ..Default::default()
            },
        ));
        let AccessorRequest::SetNotificationRegistration { payload, responder } =
            expect_stream_item(&mut exec, &mut accessor_requests).unwrap()
        else {
            panic!("expected register for notifications request");
        };

        let (signal_sender, _signal_receiver) = mpsc::channel(1);
        let session = Session::default();
        let mas_instances = HashMap::from([(
            TEST_MAS_ID_1,
            MapSupportedFeatures::NOTIFICATION | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
        )]);
        let err = session
            .initialize(
                mas_instances,
                TEST_MAS_ID_2,
                payload.server.unwrap(),
                responder,
                signal_sender,
            )
            .expect_err("unknown initiating_mas_id should fail");
        assert!(matches!(err, Error::InvalidParameters));

        let fidl_err = exec
            .run_until_stalled(&mut register_fut)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return map error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::BadRequest);
        assert!(session.mas_instances().is_empty());
    }

    #[fuchsia::test]
    fn fail_requested_resets_matching_session_and_ignores_stale_or_running() {
        let mut exec = fasync::TestExecutor::new();
        let (accessor_proxy, mut accessor_requests) = create_proxy_and_stream::<AccessorMarker>();
        let session = Session::default();
        let mas_instances = HashMap::from([(
            TEST_MAS_ID_1,
            MapSupportedFeatures::NOTIFICATION | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
        )]);

        // Initialize session 1 and roll it back via fail_requested.
        let (relayer_client1, _relayer_stream1) =
            create_request_stream::<NotificationRegistrationMarker>();
        let register_fut1 = accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![TEST_MAS_ID_1]),
                server: Some(relayer_client1),
                ..Default::default()
            },
        );
        let mut register_fut1 = pin!(register_fut1);
        let AccessorRequest::SetNotificationRegistration { payload, responder } =
            expect_stream_item(&mut exec, &mut accessor_requests).unwrap()
        else {
            panic!("expected register request");
        };
        let (signal_sender1, _signal_receiver1) = mpsc::channel(1);
        let id1 = session
            .initialize(
                mas_instances.clone(),
                TEST_MAS_ID_1,
                payload.server.unwrap(),
                responder,
                signal_sender1,
            )
            .expect("first initialize should succeed");

        session.fail_requested(id1, fidl_fuchsia_bluetooth_map::Error::Unknown);
        let fidl_err = exec
            .run_until_stalled(&mut register_fut1)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().is_empty());

        // Initialize session 2; a stale fail_requested(id1) must not disturb session 2.
        let (relayer_client2, _relayer_stream2) =
            create_request_stream::<NotificationRegistrationMarker>();
        let register_fut2 = accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![TEST_MAS_ID_1]),
                server: Some(relayer_client2),
                ..Default::default()
            },
        );
        let mut register_fut2 = pin!(register_fut2);
        let AccessorRequest::SetNotificationRegistration { payload, responder } =
            expect_stream_item(&mut exec, &mut accessor_requests).unwrap()
        else {
            panic!("expected register request");
        };
        let (signal_sender2, _signal_receiver2) = mpsc::channel(1);
        let id2 = session
            .initialize(
                mas_instances,
                TEST_MAS_ID_1,
                payload.server.unwrap(),
                responder,
                signal_sender2,
            )
            .expect("second initialize should succeed");
        assert!(id2 > id1);

        session.fail_requested(id1, fidl_fuchsia_bluetooth_map::Error::Unknown);
        exec.run_until_stalled(&mut register_fut2).expect_pending("session 2 unaffected");
        assert!(session.mas_instances().contains_key(&TEST_MAS_ID_1));

        // Transition session 2 through Connecting to Running; fail_requested(id2) must be a no-op
        // in both states.
        let (local, mut remote) = create_test_channels(Transport::Socket);
        {
            let run_fut = session.run(l2cap_protocol(), local);
            let mut run_fut = pin!(run_fut);
            exec.run_until_stalled(&mut run_fut).expect_pending("awaiting OBEX CONNECT");

            session.fail_requested(id2, fidl_fuchsia_bluetooth_map::Error::Unknown);
            exec.run_until_stalled(&mut register_fut2).expect_pending("connecting unaffected");
            assert!(session.mas_instances().contains_key(&TEST_MAS_ID_1));

            let connect_packet = RequestPacket::new(
                OpCode::Connect,
                CONNECTION_RESPONSE_DATA.to_vec(),
                HeaderSet::from_headers(vec![Header::Target(MNS_TARGET_UUID.as_bytes().to_vec())])
                    .unwrap(),
            );
            send_packet(&mut exec, &mut remote, connect_packet);
            assert_eq!(
                exec.run_until_stalled(&mut run_fut).expect("ready").expect("run succeeds"),
                TEST_MAS_ID_1
            );
        }
        exec.run_until_stalled(&mut register_fut2)
            .expect("ready")
            .expect("fidl ok")
            .expect("session 2 succeeded");

        session.fail_requested(id2, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().contains_key(&TEST_MAS_ID_1));
    }

    fn request_mns_session(
        exec: &mut fasync::TestExecutor,
        session: &Session,
    ) -> (
        fidl::client::QueryResponseFut<Result<(), fidl_fuchsia_bluetooth_map::Error>>,
        NotificationRegistrationRequestStream,
    ) {
        let (accessor_proxy, mut accessor_requests) = create_proxy_and_stream::<AccessorMarker>();
        let (relayer_client, relayer_stream) =
            create_request_stream::<NotificationRegistrationMarker>();
        let register_fut = accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![TEST_MAS_ID_1]),
                server: Some(relayer_client),
                ..Default::default()
            },
        );
        let AccessorRequest::SetNotificationRegistration { payload, responder } =
            expect_stream_item(exec, &mut accessor_requests).unwrap()
        else {
            panic!("expected register for notifications request");
        };
        let (signal_sender, _signal_receiver) = mpsc::channel(1);
        let mas_instances = HashMap::from([(
            TEST_MAS_ID_1,
            MapSupportedFeatures::NOTIFICATION | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
        )]);
        let _ = session
            .initialize(
                mas_instances,
                TEST_MAS_ID_1,
                payload.server.unwrap(),
                responder,
                signal_sender,
            )
            .expect("session should initialize");
        (register_fut, relayer_stream)
    }

    #[test_case(HeaderSet::new() ; "missing_target")]
    #[test_case(
        HeaderSet::from_headers(vec![Header::Target(vec![0u8; 16])]).unwrap() ;
        "invalid_target"
    )]
    #[fuchsia::test]
    fn session_can_be_requested_after_obex_connect_without_target(headers: HeaderSet) {
        let mut exec = fasync::TestExecutor::new();
        let session = Session::default();
        let (mut register_fut, _relayer_stream) = request_mns_session(&mut exec, &session);

        let (local, mut remote) = create_test_channels(Transport::Socket);
        {
            let mut run_fut = pin!(session.run(l2cap_protocol(), local));
            exec.run_until_stalled(&mut run_fut).expect_pending("awaiting OBEX CONNECT");

            let connect_packet =
                RequestPacket::new(OpCode::Connect, CONNECTION_RESPONSE_DATA.to_vec(), headers);
            send_packet(&mut exec, &mut remote, connect_packet);
            let _ =
                exec.run_until_stalled(&mut run_fut).expect("ready").expect_err("run should fail");
        }

        let fidl_err = exec
            .run_until_stalled(&mut register_fut)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().is_empty());

        let _ = request_mns_session(&mut exec, &session);
    }

    #[fuchsia::test]
    fn session_can_be_requested_after_peer_closes_channel() {
        let mut exec = fasync::TestExecutor::new();
        let session = Session::default();
        let (mut register_fut, _relayer_stream) = request_mns_session(&mut exec, &session);

        let (local, remote) = create_test_channels(Transport::Socket);
        {
            let mut run_fut = pin!(session.run(l2cap_protocol(), local));
            exec.run_until_stalled(&mut run_fut).expect_pending("awaiting OBEX CONNECT");

            drop(remote);
            let _ =
                exec.run_until_stalled(&mut run_fut).expect("ready").expect_err("run should fail");
        }

        let fidl_err = exec
            .run_until_stalled(&mut register_fut)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().is_empty());

        let _ = request_mns_session(&mut exec, &session);
    }

    #[test_case(vec![] ; "empty")]
    #[test_case(
        vec![ProtocolDescriptor {
            protocol: bredr::ProtocolIdentifier::L2Cap,
            params: vec![DataElement::Uint16(0x0003)],
        }] ;
        "bare_rfcomm_psm"
    )]
    #[test_case(
        vec![
            ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::L2Cap,
                params: vec![DataElement::Uint16(1234)],
            },
            ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::Rfcomm,
                params: vec![DataElement::Uint8(8)],
            },
        ] ;
        "mixed_l2cap_and_rfcomm"
    )]
    #[fuchsia::test]
    fn session_can_be_requested_after_invalid_protocol(protocol: Vec<ProtocolDescriptor>) {
        let mut exec = fasync::TestExecutor::new();
        let session = Session::default();
        let (mut register_fut, _relayer_stream) = request_mns_session(&mut exec, &session);

        let (local, _remote) = create_test_channels(Transport::Socket);
        {
            let mut run_fut = pin!(session.run(protocol, local));
            let _ = exec
                .run_until_stalled(&mut run_fut)
                .expect("ready")
                .expect_err("invalid protocol should fail");
        }

        let fidl_err = exec
            .run_until_stalled(&mut register_fut)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().is_empty());

        let _ = request_mns_session(&mut exec, &session);
    }

    #[fuchsia::test]
    fn session_can_be_requested_after_obex_connect_timeout() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let session = Session::default();
        let (mut register_fut1, _relayer_stream1) = request_mns_session(&mut exec, &session);

        let (local1, mut remote1) = create_test_channels(Transport::Socket);
        {
            let mut run_fut1 = pin!(session.run(l2cap_protocol(), local1));
            exec.run_until_stalled(&mut run_fut1).expect_pending("awaiting OBEX CONNECT");

            exec.set_fake_time(fasync::MonotonicInstant::after(
                OBEX_CONNECT_TIMEOUT - zx::MonotonicDuration::from_seconds(1),
            ));
            assert!(!exec.wake_expired_timers());
            exec.run_until_stalled(&mut run_fut1).expect_pending("not yet timed out");

            exec.set_fake_time(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_seconds(1),
            ));
            assert!(exec.wake_expired_timers());
            let _ =
                exec.run_until_stalled(&mut run_fut1).expect("ready").expect_err("should time out");
        }

        let fidl_err = exec
            .run_until_stalled(&mut register_fut1)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("should return error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);
        assert!(session.mas_instances().is_empty());
        assert!(exec.run_until_stalled(&mut remote1.next()).expect("ready").is_none());

        // A subsequent session can initialize and complete normally.
        let (mut register_fut2, _relayer_stream2) = request_mns_session(&mut exec, &session);
        let (local2, mut remote2) = create_test_channels(Transport::Socket);
        {
            let mut run_fut2 = pin!(session.run(l2cap_protocol(), local2));
            exec.run_until_stalled(&mut run_fut2).expect_pending("awaiting OBEX CONNECT");
            let connect_packet = RequestPacket::new(
                OpCode::Connect,
                CONNECTION_RESPONSE_DATA.to_vec(),
                HeaderSet::from_headers(vec![Header::Target(MNS_TARGET_UUID.as_bytes().to_vec())])
                    .unwrap(),
            );
            send_packet(&mut exec, &mut remote2, connect_packet);
            assert_eq!(
                exec.run_until_stalled(&mut run_fut2).expect("ready").expect("retry succeeds"),
                TEST_MAS_ID_1
            );
        }
        exec.run_until_stalled(&mut register_fut2)
            .expect("ready")
            .expect("fidl ok")
            .expect("retry ok");
    }

    #[fuchsia::test]
    fn clean_up_during_connecting_does_not_overwrite_or_reset_newer_session() {
        let mut exec = fasync::TestExecutor::new();
        let session = Session::default();

        // Session 1 enters Connecting, gets cleared by clean_up, and session 2 enters Connecting.
        let (mut register_fut1, _relayer_stream1) = request_mns_session(&mut exec, &session);
        let (local1, mut remote1) = create_test_channels(Transport::Socket);
        let mut run_fut1 = pin!(session.run(l2cap_protocol(), local1));
        exec.run_until_stalled(&mut run_fut1).expect_pending("session 1 connecting");

        session.clean_up();
        let (mut register_fut2, _relayer_stream2) = request_mns_session(&mut exec, &session);
        let (local2, mut remote2) = create_test_channels(Transport::Socket);
        let mut run_fut2 = pin!(session.run(l2cap_protocol(), local2));
        exec.run_until_stalled(&mut run_fut2).expect_pending("session 2 connecting");

        // Session 1 finishing OBEX CONNECT must fail without overwriting session 2 or replying Ok.
        let connect_packet = RequestPacket::new(
            OpCode::Connect,
            CONNECTION_RESPONSE_DATA.to_vec(),
            HeaderSet::from_headers(vec![Header::Target(MNS_TARGET_UUID.as_bytes().to_vec())])
                .unwrap(),
        );
        send_packet(&mut exec, &mut remote1, connect_packet.clone());
        let err = exec
            .run_until_stalled(&mut run_fut1)
            .expect("ready")
            .expect_err("stale session 1 should fail");
        assert!(matches!(err, Error::InvalidMnsState));
        let fidl_err = exec
            .run_until_stalled(&mut register_fut1)
            .expect("responder should reply")
            .expect("fidl ok")
            .expect_err("stale session 1 should reply error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);

        // Session 2 remains intact and can complete cleanly.
        exec.run_until_stalled(&mut register_fut2).expect_pending("session 2 still connecting");
        send_packet(&mut exec, &mut remote2, connect_packet);
        assert_eq!(
            exec.run_until_stalled(&mut run_fut2).expect("ready").expect("session 2 succeeds"),
            TEST_MAS_ID_1
        );
        exec.run_until_stalled(&mut register_fut2)
            .expect("ready")
            .expect("fidl ok")
            .expect("session 2 ok");
    }

    #[fuchsia::test]
    fn failed_stale_connecting_does_not_reset_newer_session() {
        let mut exec = fasync::TestExecutor::new();
        let session = Session::default();

        let (mut register_fut1, _relayer_stream1) = request_mns_session(&mut exec, &session);
        let (local1, remote1) = create_test_channels(Transport::Socket);
        let mut run_fut1 = pin!(session.run(l2cap_protocol(), local1));
        exec.run_until_stalled(&mut run_fut1).expect_pending("session 1 connecting");

        session.clean_up();
        let (mut register_fut2, _relayer_stream2) = request_mns_session(&mut exec, &session);
        let (local2, _remote2) = create_test_channels(Transport::Socket);
        let mut run_fut2 = pin!(session.run(l2cap_protocol(), local2));
        exec.run_until_stalled(&mut run_fut2).expect_pending("session 2 connecting");

        // Closing session 1's channel must fail session 1 without clearing session 2.
        drop(remote1);
        let _ = exec
            .run_until_stalled(&mut run_fut1)
            .expect("ready")
            .expect_err("session 1 should fail");
        let fidl_err = exec
            .run_until_stalled(&mut register_fut1)
            .expect("ready")
            .expect("fidl ok")
            .expect_err("session 1 should reply error");
        assert_eq!(fidl_err, fidl_fuchsia_bluetooth_map::Error::Unknown);

        assert!(session.mas_instances().contains_key(&TEST_MAS_ID_1));
        exec.run_until_stalled(&mut register_fut2).expect_pending("session 2 unaffected");
    }
}
