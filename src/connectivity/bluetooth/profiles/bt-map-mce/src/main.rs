// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "1024"]

use anyhow::{Context, Error, format_err};
use fidl_fuchsia_bluetooth_bredr as bredr;
use fidl_fuchsia_bluetooth_map as fidl_map;
use fidl_map::MessagingClientRequestStream;
use fuchsia_async as fasync;
use fuchsia_bluetooth::profile::ProtocolDescriptor;
use fuchsia_bluetooth::types::{Channel, PeerId};
use fuchsia_component::server::ServiceFs;
use fuchsia_inspect::health::Reporter;
use futures::channel::mpsc::{self, UnboundedReceiver};
use futures::stream::FuturesUnordered;
use futures::{StreamExt, future, pin_mut};
use log::{error, info, warn};
use profile_client::{ProfileClient, ProfileEvent};

mod message_access_service;
mod message_notification_service;
mod messaging_client;
mod profile;

use messaging_client::{AccessorTasks, MessagingClient};
use profile::MasConfig;

/// The maximum number of FIDL service client connections that will be serviced concurrently.
const MAX_CONCURRENT_CONNECTIONS: usize = 10;

/// All FIDL services that are exposed by this component's ServiceFs.
enum Service {
    MessagingClient(MessagingClientRequestStream),
}

// Remote MSE peer can assume two roles. One as a client of the Message Notification Service and
// the other as the server of the Message Access Service.
enum Peer {
    MnsClient(PeerId, Vec<ProtocolDescriptor>, Channel),
    MasServer(PeerId, MasConfig),
}

impl TryFrom<ProfileEvent> for Peer {
    type Error = anyhow::Error;

    fn try_from(value: ProfileEvent) -> Result<Peer, Error> {
        match value {
            ProfileEvent::PeerConnected { id, protocol, channel } => {
                let protocol = protocol
                    .iter()
                    .map(|p| ProtocolDescriptor::try_from(p))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format_err!("{e:?}"))?;

                return Ok(Peer::MnsClient(id, protocol, channel));
            }
            ProfileEvent::SearchResult { id, protocol, attributes } => {
                let Some(protocol) = protocol else {
                    return Err(format_err!("Received peer ({id:}) with no protocol"));
                };

                match MasConfig::from_search_result(protocol, attributes) {
                    Ok(mas_config) => return Ok(Peer::MasServer(id, mas_config)),
                    Err(e) => return Err(e.into()),
                };
            }
        }
    }
}

async fn run_messaging_client(
    mut profile_client: ProfileClient,
    mut messaging_client: MessagingClient,
    mut fidl_stream_receiver: UnboundedReceiver<MessagingClientRequestStream>,
) {
    // Tracks all the running Accessor and NotificationRelayer tasks.
    let mut accessor_service_futs = FuturesUnordered::new();
    let mut mns_signal_process_futs = FuturesUnordered::new();
    let mns_connect_scope = fasync::Scope::new();

    loop {
        futures::select! {
            request = profile_client.select_next_some() => {
                if let Err(e) = request {
                    warn!(e:%; "Failed to get profile client event");
                    break;
                }
                let maybe_peer: Result<Peer, _> = request.unwrap().try_into();
                match maybe_peer {
                    Err(e) => warn!(e:?; "Failed to process profile event"),
                    Ok(Peer::MnsClient(id, protocol, channel)) => {
                        info!(peer_id:% = id; "Received connection from MNS client");
                        let connect_fut =
                            messaging_client.new_mns_connection(id, protocol, channel);
                        let _ = mns_connect_scope.spawn_local(async move {
                            if let Err(e) = connect_fut.await {
                                warn!(peer_id:% = id, e:%; "Failed to establish MNS connection");
                            }
                        });
                    }
                    Ok(Peer::MasServer(id, mas_config)) => {
                        if let Err(e) = messaging_client.connect_new_mas(id, mas_config).await {
                            warn!(peer_id:% = id, e:%; "Could not connect to MAS");
                            continue;
                        }
                        info!(peer_id:% = id; "Connected to new MAS");
                    }
                }
            }
            stream = fidl_stream_receiver.select_next_some() => {
                if let Err(e) = messaging_client.set_fidl_stream(stream) {
                    warn!(e:?; "Failed to set client connection");
                }
            }
            tasks = messaging_client.select_next_some() => {
                info!("Running a new Accessor FIDL server");
                let AccessorTasks{fidl_task, mns_signal_process_task} = tasks;
                accessor_service_futs.push(fidl_task);
                mns_signal_process_futs.push(mns_signal_process_task);
            }
            peer_id = accessor_service_futs.select_next_some() => {
                info!(peer_id:%; "Accessor FIDL server terminated");
            }
            _ = mns_signal_process_futs.select_next_some() => {},
            complete => break,
        }
    }
}

#[fuchsia::main(logging_tags = ["bt-map-mce"])]
async fn main() -> Result<(), Error> {
    // Connect to Profile service.
    let profile_proxy = fuchsia_component::client::connect_to_protocol::<bredr::ProfileMarker>()
        .context("Failed to connect to Bluetooth Profile service")?;

    // First advertise ourselves as MCE and look for MSE peers.
    let profile_client = profile::connect_and_advertise(profile_proxy.clone())
        .context("Unable to connect to BrEdr Profile Service")?;

    let (fidl_stream_sender, fidl_stream_receiver) = mpsc::unbounded();

    // Run the messaging client.
    let messaging_client = MessagingClient::new(profile_proxy);
    let mce_fut = run_messaging_client(profile_client, messaging_client, fidl_stream_receiver);
    pin_mut!(mce_fut);

    // Run the fidl service to accept incoming fidl requests.
    let mut fs = ServiceFs::new();
    let _ = fs.dir("svc").add_fidl_service(Service::MessagingClient);
    let _ = fs.take_and_serve_directory_handle().context("Failed to serve ServiceFs directory")?;

    fuchsia_inspect::component::health().set_ok();
    let fidl_fut = fs.for_each_concurrent(
        MAX_CONCURRENT_CONNECTIONS,
        |Service::MessagingClient(stream)| async {
            let _ = fidl_stream_sender
                .unbounded_send(stream)
                .inspect_err(|e| warn!(e:%; "failed to send MessagingClientRequestStream"));
        },
    );
    pin_mut!(fidl_fut);

    info!("MAP Messaging Client Equipment running.");

    match future::select(mce_fut, fidl_fut).await {
        future::Either::Left((_, _)) => {
            error!("MessagingClient server loop finished unexpectedly");
        }
        future::Either::Right((result, _)) => {
            error!("Service FS unexpectedly finished: {:?}. Exiting", result);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_test_helpers::expect_stream_item;
    use async_utils::PollExt;
    use bt_map::{MapSupportedFeatures, MessageType};
    use bt_obex::header::{Header, HeaderSet};
    use bt_obex::operation::{OpCode, RequestPacket, ResponseCode};
    use fidl::endpoints::{Proxy, create_proxy_and_stream, create_request_stream};
    use fidl_map::{
        AccessorSetNotificationRegistrationRequest, MessagingClientMarker,
        NotificationRegistrationMarker,
    };
    use std::pin::pin;
    use test_profile_server::TestProfileServer;

    use crate::message_access_service::tests::{
        expect_notification_put_and_respond, send_ok_response,
    };
    use crate::message_notification_service::MNS_TARGET_UUID;
    use crate::message_notification_service::tests::send_packet;
    use packet_encoding::Decodable;

    #[fuchsia::test]
    fn run_messaging_client_does_not_stall_on_silent_mns_peer() {
        let mut exec = fasync::TestExecutor::new();
        let peer_id = PeerId(1);
        let (profile_proxy, mut profile_server) = TestProfileServer::create_endpoints();
        let profile_client =
            profile::connect_and_advertise(profile_proxy.clone()).expect("profile client");
        exec.run_until_stalled(&mut pin!(profile_server.expect_search_and_advertise()))
            .expect("search and advertise registered");

        let mut messaging_client = MessagingClient::new(profile_proxy);
        let mut remote_mas = {
            let mut connect_fut = pin!(messaging_client.connect_new_mas(
                peer_id,
                MasConfig::new(
                    1,
                    "test",
                    vec![MessageType::SmsGsm],
                    bredr::ConnectParameters::L2cap(bredr::L2capParameters {
                        psm: Some(0x1),
                        ..Default::default()
                    }),
                    MapSupportedFeatures::NOTIFICATION
                        | MapSupportedFeatures::NOTIFICATION_REGISTRATION,
                ),
            ));
            exec.run_until_stalled(&mut connect_fut).expect_pending("awaiting transport");
            let mut remote = exec
                .run_until_stalled(&mut pin!(profile_server.expect_connect_request()))
                .expect("connect request")
                .accept();
            exec.run_until_stalled(&mut connect_fut).expect_pending("awaiting OBEX CONNECT");
            let raw = expect_stream_item(&mut exec, &mut remote).expect("connect request");
            let req = RequestPacket::decode(&raw[..]).expect("decode");
            assert_eq!(req.code(), &OpCode::Connect);
            exec.run_until_stalled(&mut pin!(send_ok_response(
                &mut remote,
                vec![Header::ConnectionId(1.try_into().unwrap())],
                vec![0x10, 0x00, 0xff, 0xff],
            )))
            .expect("response sent");
            exec.run_until_stalled(&mut connect_fut).expect("ready").expect("mas connected");
            remote
        };

        let (fidl_stream_sender, fidl_stream_receiver) = mpsc::unbounded();
        let mut mce_fut =
            pin!(run_messaging_client(profile_client, messaging_client, fidl_stream_receiver));

        let (client_proxy, client_stream) = create_proxy_and_stream::<MessagingClientMarker>();
        fidl_stream_sender.unbounded_send(client_stream).expect("send stream");
        let mut watch_fut = pin!(client_proxy.watch_accessor());
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop running");
        let accessor_proxy = exec
            .run_until_stalled(&mut watch_fut)
            .expect("ready")
            .expect("fidl ok")
            .expect("accessor")
            .accessor
            .expect("client end")
            .into_proxy();

        let (relayer_client, _relayer_stream) =
            create_request_stream::<NotificationRegistrationMarker>();
        let mut register_fut = pin!(accessor_proxy.set_notification_registration(
            AccessorSetNotificationRegistrationRequest {
                mas_instance_ids: Some(vec![1]),
                server: Some(relayer_client),
                ..Default::default()
            },
        ));
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop running");
        expect_notification_put_and_respond(&mut exec, &mut remote_mas, true, ResponseCode::Ok);
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop running");

        // Peer opens MNS and sends nothing; run_messaging_client must keep handling other arms.
        let mut remote_mns = profile_server.send_connected(
            peer_id,
            vec![bredr::ProtocolDescriptor {
                protocol: Some(bredr::ProtocolIdentifier::L2Cap),
                params: Some(vec![bredr::DataElement::Uint16(1234)]),
                ..Default::default()
            }],
        );
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop running with silent peer");
        exec.run_until_stalled(&mut register_fut).expect_pending("awaiting OBEX CONNECT");

        let (extra_proxy, extra_stream) = create_proxy_and_stream::<MessagingClientMarker>();
        fidl_stream_sender.unbounded_send(extra_stream).expect("send extra stream");
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop processed extra stream");
        let _ = exec
            .run_until_stalled(&mut pin!(extra_proxy.on_closed()))
            .expect("second client should be closed while first MNS peer is silent");

        // Sending OBEX CONNECT later still finishes the spawned task cleanly.
        send_packet(
            &mut exec,
            &mut remote_mns,
            RequestPacket::new(
                OpCode::Connect,
                vec![0x10, 0x00, 0xff, 0xff],
                HeaderSet::from_headers(vec![Header::Target(MNS_TARGET_UUID.as_bytes().to_vec())])
                    .unwrap(),
            ),
        );
        exec.run_until_stalled(&mut mce_fut).expect_pending("loop drained completed connect task");
        exec.run_until_stalled(&mut register_fut).expect("ready").expect("fidl ok").expect("ok");
    }
}
