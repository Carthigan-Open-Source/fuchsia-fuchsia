// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assert_matches::assert_matches;
use fidl::endpoints::{ServerEnd, create_request_stream};
use fidl_fuchsia_audio_device::{self as audio_device, DeviceType};
use fidl_fuchsia_bluetooth as fidl_bt;
use fidl_fuchsia_bluetooth_bredr as bredr;
use fidl_fuchsia_hardware_audio as audio;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_metrics::MetricEventLoggerFactoryMarker;
use fuchsia_async as fasync;
use fuchsia_bluetooth::types::{PeerId, Uuid, peer_audio_stream_id};
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::{
    Capability, ChildOptions, LocalComponentHandles, RealmBuilder, RealmInstance, Ref, Route,
};
use futures::channel::mpsc;
use futures::{AsyncReadExt, AsyncWriteExt, FutureExt, StreamExt};

const A2DP_URL: &str = "#meta/bt-a2dp.cm";
const ADR_URL: &str = "#meta/audio_device_registry.cm";
const FAKE_COBALT_URL: &str = "#meta/fake_cobalt.cm";

const TEST_PEER_ID: PeerId = PeerId(1);
const MAX_TX_SDU_SIZE: u16 = 672;
const AUDIO_SOURCE_UUID: Uuid =
    Uuid::new16(bredr::ServiceClassProfileIdentifier::AudioSource.into_primitive());

/// SBC codec info: 44.1 kHz, Joint Stereo, 16 blocks, 8 subbands, Loudness, bitpool 2..=51.
const SBC_CODEC_INFO: [u8; 4] = [0x21, 0x15, 2, 51];

#[derive(Debug)]
enum OffloadEvent {
    Started(bredr::AudioOffloadConfiguration),
    Stopped,
}

fn spawn_fake_offload_controller(
    controller: ServerEnd<bredr::AudioOffloadControllerMarker>,
    event_tx: mpsc::UnboundedSender<OffloadEvent>,
) -> fasync::Task<()> {
    fasync::Task::spawn(async move {
        let mut ctrl_stream = controller.into_stream();
        while let Some(Ok(ctrl_req)) = ctrl_stream.next().await {
            match ctrl_req {
                bredr::AudioOffloadControllerRequest::Stop { responder } => {
                    let _ = event_tx.unbounded_send(OffloadEvent::Stopped);
                    let _ = responder.send();
                    break;
                }
                bredr::AudioOffloadControllerRequest::_UnknownMethod { .. } => {}
            }
        }
    })
}

/// A BR/EDR L2CAP channel paired with a background task serving `AudioOffloadExt` (SBC).
struct FakeOffloadChannel {
    channel: Option<bredr::Channel>,
    _task: fasync::Task<()>,
}

impl FakeOffloadChannel {
    fn spawn(socket: zx::Socket, event_tx: mpsc::UnboundedSender<OffloadEvent>) -> Self {
        let (offload_client, mut stream) = create_request_stream::<bredr::AudioOffloadExtMarker>();
        let task = fasync::Task::spawn(async move {
            let mut controller_tasks = Vec::new();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    bredr::AudioOffloadExtRequest::GetSupportedFeatures { responder } => {
                        let _ =
                            responder.send(&bredr::AudioOffloadExtGetSupportedFeaturesResponse {
                                audio_offload_features: Some(vec![
                                    bredr::AudioOffloadFeatures::Sbc(
                                        bredr::AudioSbcSupport::default(),
                                    ),
                                ]),
                                ..Default::default()
                            });
                    }
                    bredr::AudioOffloadExtRequest::StartAudioOffload {
                        configuration,
                        controller,
                        ..
                    } => {
                        controller_tasks
                            .push(spawn_fake_offload_controller(controller, event_tx.clone()));
                        let _ = event_tx.unbounded_send(OffloadEvent::Started(configuration));
                    }
                    bredr::AudioOffloadExtRequest::_UnknownMethod { .. } => {}
                }
            }
            let _ = futures::future::join_all(controller_tasks).await;
        });
        let channel = bredr::Channel {
            socket: Some(socket),
            channel_mode: Some(fidl_bt::ChannelMode::Basic),
            max_tx_sdu_size: Some(MAX_TX_SDU_SIZE),
            ext_audio_offload: Some(offload_client),
            ..Default::default()
        };
        Self { channel: Some(channel), _task: task }
    }

    fn take_channel(&mut self) -> bredr::Channel {
        self.channel.take().expect("FakeOffloadChannel channel already taken")
    }
}

/// Serves a mock `fuchsia.bluetooth.bredr.Profile` to `bt-a2dp` and relays the advertised
/// `ConnectionReceiver2Proxy` back to the test so it can inject incoming L2CAP channels.
async fn run_mock_profile(
    handles: LocalComponentHandles,
    receiver_tx: mpsc::UnboundedSender<bredr::ConnectionReceiver2Proxy>,
) -> Result<(), anyhow::Error> {
    let scope = fasync::Scope::new();
    let scope_handle = scope.to_handle();
    let mut fs = ServiceFs::new();
    let _ = fs.dir("svc").add_fidl_service(move |mut stream: bredr::ProfileRequestStream| {
        let receiver_tx = receiver_tx.clone();
        let _ = scope_handle.spawn(async move {
            // Keep Advertisement responders and SearchResults proxies alive so bt-a2dp's
            // ProfileClient does not observe premature termination.
            let mut _kept_search_results = Vec::new();
            let mut _kept_adv_responders = Vec::new();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    bredr::ProfileRequest::Advertise { payload, responder } => {
                        let conn_rx = payload
                            .connection_receiver
                            .expect("Advertise payload missing connection_receiver");
                        if let Err(e) = receiver_tx.unbounded_send(conn_rx.into_proxy()) {
                            log::error!("Failed to relay ConnectionReceiver2Proxy: {e:?}");
                        }
                        _kept_adv_responders.push(responder);
                    }
                    bredr::ProfileRequest::Search { payload, .. } => {
                        let results = payload.results.expect("Search payload missing results");
                        _kept_search_results.push(results);
                    }
                    // ProfileRequest::Connect (and other requests) are ignored; the test initiates
                    // connections via ConnectionReceiver2::Connected.
                    _ => {}
                }
            }
        });
    });
    let _ = fs.serve_connection(handles.outgoing_dir)?;
    fs.collect::<()>().await;
    drop(scope);
    Ok(())
}

async fn build_offload_realm() -> (RealmInstance, bredr::ConnectionReceiver2Proxy) {
    let builder = RealmBuilder::new().await.expect("RealmBuilder::new");

    let a2dp = builder.add_child("bt-a2dp", A2DP_URL, ChildOptions::new().eager()).await.unwrap();
    let adr =
        builder.add_child("audio_device_registry", ADR_URL, ChildOptions::new()).await.unwrap();
    let fake_cobalt =
        builder.add_child("fake-cobalt", FAKE_COBALT_URL, ChildOptions::new()).await.unwrap();

    let (receiver_tx, mut receiver_rx) = mpsc::unbounded();
    let mock_profile = builder
        .add_local_child(
            "mock-profile",
            move |handles| run_mock_profile(handles, receiver_tx.clone()).boxed(),
            ChildOptions::new(),
        )
        .await
        .unwrap();

    // Configure bt-a2dp as an offload-only A2DP source with initiation disabled so the test drives
    // AVDTP deterministically.
    let configs = [
        ("fuchsia.bluetooth.SourceType", cm_rust::ConfigSingleValue::String("offload".into())),
        ("fuchsia.bluetooth.EnableSink", cm_rust::ConfigSingleValue::Bool(false)),
        ("fuchsia.bluetooth.EnableAvrcpTarget", cm_rust::ConfigSingleValue::Bool(false)),
        ("fuchsia.bluetooth.EnableAac", cm_rust::ConfigSingleValue::Bool(false)),
        ("fuchsia.bluetooth.InitiatorDelay", cm_rust::ConfigSingleValue::Uint32(0)),
    ];
    for (name, value) in configs {
        builder
            .add_capability(cm_rust::CapabilityDecl::Config(cm_rust::ConfigurationDecl {
                name: name.parse().unwrap(),
                value: cm_rust::ConfigValue::Single(value),
            }))
            .await
            .unwrap();
        builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration(name))
                    .from(Ref::self_())
                    .to(&a2dp),
            )
            .await
            .unwrap();
    }
    builder
        .add_route(
            Route::new()
                .capability(Capability::configuration("fuchsia.bluetooth.Domain"))
                .capability(Capability::configuration("fuchsia.bluetooth.ChannelMode"))
                .capability(Capability::configuration("fuchsia.bluetooth.SourceFlushTimeout"))
                .from(Ref::void())
                .to(&a2dp),
        )
        .await
        .unwrap();

    // Route logging to all children.
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.logger.LogSink"))
                .from(Ref::parent())
                .to(&a2dp)
                .to(&adr)
                .to(&fake_cobalt)
                .to(&mock_profile),
        )
        .await
        .unwrap();

    // Route required protocols to bt-a2dp.
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<bredr::ProfileMarker>())
                .from(&mock_profile)
                .to(&a2dp),
        )
        .await
        .unwrap();
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<MetricEventLoggerFactoryMarker>())
                .from(&fake_cobalt)
                .to(&a2dp),
        )
        .await
        .unwrap();
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<audio_device::ProviderMarker>())
                .from(&adr)
                .to(&a2dp),
        )
        .await
        .unwrap();

    // Explicitly route unused optional protocols from void to silence routing warnings.
    builder
        .add_route(
            Route::new()
                .capability(
                    Capability::protocol_by_name("fuchsia.bluetooth.avrcp.PeerManager").optional(),
                )
                .capability(
                    Capability::protocol_by_name("fuchsia.media.AudioDeviceEnumerator").optional(),
                )
                .capability(
                    Capability::protocol_by_name("fuchsia.media.SessionAudioConsumerFactory")
                        .optional(),
                )
                .capability(
                    Capability::protocol_by_name("fuchsia.media.sessions2.Publisher").optional(),
                )
                .capability(
                    Capability::protocol_by_name("fuchsia.mediacodec.CodecFactory").optional(),
                )
                .capability(
                    Capability::protocol_by_name("fuchsia.power.battery.BatteryManager").optional(),
                )
                .capability(Capability::protocol_by_name("fuchsia.settings.Audio").optional())
                .capability(Capability::protocol_by_name("fuchsia.sysmem.Allocator").optional())
                .capability(Capability::protocol_by_name("fuchsia.sysmem2.Allocator").optional())
                .capability(
                    Capability::protocol_by_name("fuchsia.tracing.provider.Registry").optional(),
                )
                .from(Ref::void())
                .to(&a2dp),
        )
        .await
        .unwrap();

    // Local mock child exposing empty devfs directories so ADR's DeviceDetector
    // completes initial device discovery immediately without errors.
    let empty_devfs = builder
        .add_local_child(
            "empty-devfs",
            |handles: LocalComponentHandles| {
                async move {
                    let mut fs = ServiceFs::new();
                    let _ = fs.dir("dev-audio-composite");
                    let _ = fs.dir("dev-codec");
                    let _ = fs.serve_connection(handles.outgoing_dir)?;
                    fs.collect::<()>().await;
                    Ok(())
                }
                .boxed()
            },
            ChildOptions::new(),
        )
        .await
        .unwrap();

    builder
        .add_route(
            Route::new()
                .capability(
                    Capability::directory("dev-audio-composite")
                        .path("/dev-audio-composite")
                        .rights(fio::R_STAR_DIR),
                )
                .capability(
                    Capability::directory("dev-codec").path("/dev-codec").rights(fio::R_STAR_DIR),
                )
                .from(&empty_devfs)
                .to(&adr),
        )
        .await
        .unwrap();

    builder
        .add_route(
            Route::new()
                .capability(Capability::configuration("fuchsia.audio.device.IgnoreDevices"))
                .from(Ref::void())
                .to(&adr),
        )
        .await
        .unwrap();

    // Expose ADR Registry and ControlCreator to the test.
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<audio_device::RegistryMarker>())
                .capability(Capability::protocol::<audio_device::ControlCreatorMarker>())
                .from(&adr)
                .to(Ref::parent()),
        )
        .await
        .unwrap();

    let realm = builder.build().await.expect("RealmBuilder::build");
    let conn_receiver = receiver_rx.next().await.expect("bt-a2dp advertised Profile");
    (realm, conn_receiver)
}

async fn send_avdtp_cmd_and_receive_response(socket: &mut fasync::Socket, cmd: &[u8]) -> Vec<u8> {
    socket.write_all(cmd).await.expect("write AVDTP command");
    let mut buf = vec![0u8; usize::from(MAX_TX_SDU_SIZE)];
    let n = socket.read(&mut buf).await.expect("read AVDTP response");
    buf.truncate(n);
    assert!(n >= 2, "AVDTP response too short: {buf:02x?}");
    assert_eq!(buf[0], cmd[0] | 0x02, "expected AVDTP Response Accept, got {buf:02x?}");
    assert_eq!(buf[1], cmd[1], "unexpected AVDTP signal ID in {buf:02x?}");
    buf
}

async fn wait_for_device_removed(registry: &audio_device::RegistryProxy, token_id: u64) {
    let removed = registry
        .watch_device_removed()
        .await
        .expect("WatchDeviceRemoved FIDL")
        .expect("WatchDeviceRemoved Ok");
    assert_eq!(removed.token_id, Some(token_id));
}

#[fuchsia::test]
async fn offload_source_end_to_end_with_real_adr() {
    let (realm, conn_receiver) = build_offload_realm().await;

    let registry = realm
        .root
        .connect_to_protocol_at_exposed_dir::<audio_device::RegistryProxy>()
        .expect("connect Registry");
    let control_creator = realm
        .root
        .connect_to_protocol_at_exposed_dir::<audio_device::ControlCreatorProxy>()
        .expect("connect ControlCreator");

    let (offload_tx, mut offload_rx) = mpsc::unbounded();

    // 1. Connect an AVDTP signaling channel carrying AudioOffloadExt (SBC).
    let (signaling_local, signaling_remote) = zx::Socket::create_datagram();
    let mut signaling_offload = FakeOffloadChannel::spawn(signaling_remote, offload_tx.clone());
    conn_receiver
        .connected(bredr::ConnectionReceiver2ConnectedRequest {
            peer_id: Some(TEST_PEER_ID.into()),
            channel: Some(signaling_offload.take_channel()),
            ..Default::default()
        })
        .await
        .expect("Connected signaling FIDL");

    let mut signaling_socket = fasync::Socket::from_socket(signaling_local);

    // 2. Drive AVDTP signaling to discover, configure, open, and start bt-a2dp's SBC source.
    // AVDTP Discover (tx_label=0, signal=0x01).
    let discover_resp =
        send_avdtp_cmd_and_receive_response(&mut signaling_socket, &[0x00, 0x01]).await;
    let remote_seid = discover_resp[2..]
        .chunks_exact(2)
        // Media Type = Audio (0x00 << 4), TSEP = Source (0x00 << 3).
        .find(|entry| entry[1] == 0x00)
        .map(|entry| entry[0] >> 2)
        .expect("bt-a2dp advertised an audio source endpoint");

    // AVDTP SetConfiguration (tx_label=1, signal=0x03): MediaTransport (0x01, len 0) +
    // MediaCodec (0x07, len 6: Audio=0x00, SBC=0x00, SBC_CODEC_INFO).
    let set_config_cmd = [
        0x10,
        0x03,
        remote_seid << 2,
        1 << 2,
        0x01,
        0x00,
        0x07,
        0x06,
        0x00,
        0x00,
        SBC_CODEC_INFO[0],
        SBC_CODEC_INFO[1],
        SBC_CODEC_INFO[2],
        SBC_CODEC_INFO[3],
    ];
    let _ = send_avdtp_cmd_and_receive_response(&mut signaling_socket, &set_config_cmd).await;

    // AVDTP Open (tx_label=2, signal=0x06).
    let _ =
        send_avdtp_cmd_and_receive_response(&mut signaling_socket, &[0x20, 0x06, remote_seid << 2])
            .await;

    // Connect the AVDTP media transport channel carrying AudioOffloadExt.
    let (_media_local, media_remote) = zx::Socket::create_datagram();
    let mut media_offload = FakeOffloadChannel::spawn(media_remote, offload_tx);
    conn_receiver
        .connected(bredr::ConnectionReceiver2ConnectedRequest {
            peer_id: Some(TEST_PEER_ID.into()),
            channel: Some(media_offload.take_channel()),
            ..Default::default()
        })
        .await
        .expect("Connected media FIDL");

    // Accept AVDTP Start (signal=0x07) initiated by bt-a2dp once the transport channel opens.
    let mut start_cmd = vec![0u8; usize::from(MAX_TX_SDU_SIZE)];
    let n = signaling_socket.read(&mut start_cmd).await.expect("read AVDTP Start");
    assert!(n >= 2 && start_cmd[1] == 0x07, "expected AVDTP Start, got {:02x?}", &start_cmd[..n]);
    signaling_socket
        .write_all(&[(start_cmd[0] & 0xF0) | 0x02, 0x07])
        .await
        .expect("write AVDTP Start Accept");

    // 4. Verify bt-a2dp sent StartAudioOffload with the expected SBC configuration.
    match offload_rx.next().await {
        Some(OffloadEvent::Started(config)) => {
            assert_eq!(
                config.codec,
                Some(bredr::AudioOffloadFeatures::Sbc(bredr::AudioSbcSupport::default()))
            );
            assert_eq!(config.encoded_bit_rate, Some(328_000));
            assert_eq!(config.sampling_frequency, Some(bredr::AudioSamplingFrequency::Hz44100));
            assert_eq!(config.bits_per_sample, Some(bredr::AudioBitsPerSample::Bps16));
            assert_eq!(config.channel_mode, Some(bredr::AudioChannelMode::Stereo));
            assert_matches!(config.encoder_settings, Some(bredr::AudioEncoderSettings::Sbc(_)));
        }
        other => panic!("expected OffloadEvent::Started, got {other:?}"),
    }

    // 5. Verify bt-a2dp registered the SoftCodec in real AudioDeviceRegistry.
    let expected_unique_id = peer_audio_stream_id(TEST_PEER_ID, AUDIO_SOURCE_UUID);
    let added_info = loop {
        let resp = registry
            .watch_devices_added()
            .await
            .expect("WatchDevicesAdded FIDL")
            .expect("WatchDevicesAdded Ok");
        if let Some(dev) = resp
            .devices
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.unique_instance_id == Some(expected_unique_id))
        {
            break dev;
        }
    };
    let token_id = added_info.token_id.expect("token_id present");
    assert_eq!(added_info.device_type, Some(DeviceType::Codec));
    assert_eq!(added_info.device_name.as_deref(), Some("Bluetooth A2DP"));
    assert_eq!(added_info.is_input, Some(false));
    assert_eq!(added_info.unique_instance_id, Some(expected_unique_id));

    // 6. Exercise Control lifecycle through real AudioDeviceRegistry.
    let (control, control_server) = fidl::endpoints::create_proxy::<audio_device::ControlMarker>();
    let _ = control_creator
        .create(audio_device::ControlCreatorCreateRequest {
            token_id: Some(token_id),
            control_server: Some(control_server),
            ..Default::default()
        })
        .await
        .expect("ControlCreator::Create FIDL")
        .expect("ControlCreator::Create Ok");

    let dai_format = audio::DaiFormat {
        number_of_channels: 2,
        channels_to_use_bitmask: 0x3,
        sample_format: audio::DaiSampleFormat::PcmSigned,
        frame_format: audio::DaiFrameFormat::FrameFormatStandard(
            audio::DaiFrameFormatStandard::I2S,
        ),
        frame_rate: 44_100,
        bits_per_slot: 16,
        bits_per_sample: 16,
    };
    let codec_format_info = control
        .set_dai_format(&audio_device::ControlSetDaiFormatRequest {
            dai_format: Some(dai_format),
            ..Default::default()
        })
        .await
        .expect("SetDaiFormat FIDL")
        .expect("SetDaiFormat Ok");
    assert!(codec_format_info.state.is_some());

    let start_resp = control.codec_start().await.expect("CodecStart FIDL").expect("CodecStart Ok");
    assert!(start_resp.start_time.is_some());

    let stop_resp = control.codec_stop().await.expect("CodecStop FIDL").expect("CodecStop Ok");
    assert!(stop_resp.stop_time.is_some());

    let restart_resp =
        control.codec_start().await.expect("second CodecStart FIDL").expect("second CodecStart Ok");
    assert!(restart_resp.start_time.is_some());

    // Close the AVDTP stream and verify bt-a2dp stops offload and unregisters the codec in ADR.
    // AVDTP Close (tx_label=3, signal=0x08).
    let _ =
        send_avdtp_cmd_and_receive_response(&mut signaling_socket, &[0x30, 0x08, remote_seid << 2])
            .await;

    assert_matches!(offload_rx.next().await, Some(OffloadEvent::Stopped));

    wait_for_device_removed(&registry, token_id).await;

    realm.destroy().await.expect("realm destroy");
}
