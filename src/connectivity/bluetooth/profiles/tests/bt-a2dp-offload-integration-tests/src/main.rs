// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assert_matches::assert_matches;
use fidl_fuchsia_audio_device::{self as audio_device, DeviceType};
use fidl_fuchsia_bluetooth_bredr as bredr;
use fidl_fuchsia_hardware_audio as audio;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_metrics::MetricEventLoggerFactoryMarker;
use fuchsia_async as fasync;
use fuchsia_bluetooth::types::{Uuid, peer_audio_stream_id};
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::{
    Capability, ChildOptions, LocalComponentHandles, RealmInstance, Ref, Route,
};
use futures::{AsyncReadExt, AsyncWriteExt, FutureExt, StreamExt};
use mock_piconet_client::{BtProfileComponent, PiconetHarness, PiconetMember};

const A2DP_URL: &str = "#meta/bt-a2dp.cm";
const A2DP_MONIKER: &str = "bt-a2dp";
const ADR_URL: &str = "#meta/audio_device_registry.cm";
const FAKE_COBALT_URL: &str = "#meta/fake_cobalt.cm";
const MOCK_PEER_NAME: &str = "mock-peer";

const MAX_TX_SDU_SIZE: u16 = 672;
const AUDIO_SOURCE_UUID: Uuid =
    Uuid::new16(bredr::ServiceClassProfileIdentifier::AudioSource.into_primitive());

/// SBC codec info: 44.1 kHz, Joint Stereo, 16 blocks, 8 subbands, Loudness, bitpool 2..=51.
const SBC_CODEC_INFO: [u8; 4] = [0x21, 0x15, 2, 51];

fn avdtp_connect_params() -> bredr::ConnectParameters {
    bredr::ConnectParameters::L2cap(bredr::L2capParameters {
        psm: Some(bredr::PSM_AVDTP),
        ..Default::default()
    })
}

struct OffloadTestRealm {
    realm: RealmInstance,
    a2dp_profile: BtProfileComponent,
    mock_peer: PiconetMember,
}

impl OffloadTestRealm {
    async fn build() -> Self {
        let mut harness = PiconetHarness::new().await;

        let mock_peer_spec = harness
            .add_mock_piconet_member(MOCK_PEER_NAME.to_string(), None)
            .await
            .expect("add mock peer");

        let a2dp_profile = harness
            .add_profile_with_audio_offload(
                A2DP_MONIKER.to_string(),
                A2DP_URL.to_string(),
                None,
                vec![],
                vec![],
                vec![bredr::AudioOffloadFeatures::Sbc(bredr::AudioSbcSupport::default())],
            )
            .await
            .expect("add bt-a2dp profile");

        let adr = harness
            .builder
            .add_child("audio_device_registry", ADR_URL, ChildOptions::new())
            .await
            .unwrap();
        let fake_cobalt = harness
            .builder
            .add_child("fake-cobalt", FAKE_COBALT_URL, ChildOptions::new())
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
            harness
                .builder
                .add_capability(cm_rust::CapabilityDecl::Config(cm_rust::ConfigurationDecl {
                    name: name.parse().unwrap(),
                    value: cm_rust::ConfigValue::Single(value),
                }))
                .await
                .unwrap();
            harness
                .builder
                .add_route(
                    Route::new()
                        .capability(Capability::configuration(name))
                        .from(Ref::self_())
                        .to(Ref::child(A2DP_MONIKER)),
                )
                .await
                .unwrap();
        }
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration("fuchsia.bluetooth.Domain"))
                    .capability(Capability::configuration("fuchsia.bluetooth.ChannelMode"))
                    .capability(Capability::configuration("fuchsia.bluetooth.SourceFlushTimeout"))
                    .from(Ref::void())
                    .to(Ref::child(A2DP_MONIKER)),
            )
            .await
            .unwrap();

        // Route logging to ADR and fake-cobalt (bt-a2dp and MPS already receive LogSink via harness).
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol_by_name("fuchsia.logger.LogSink"))
                    .from(Ref::parent())
                    .to(&adr)
                    .to(&fake_cobalt),
            )
            .await
            .unwrap();

        // Route required protocols to bt-a2dp.
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<MetricEventLoggerFactoryMarker>())
                    .from(&fake_cobalt)
                    .to(Ref::child(A2DP_MONIKER)),
            )
            .await
            .unwrap();
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<audio_device::ProviderMarker>())
                    .from(&adr)
                    .to(Ref::child(A2DP_MONIKER)),
            )
            .await
            .unwrap();

        // Explicitly route unused optional protocols from void to silence routing warnings.
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(
                        Capability::protocol_by_name("fuchsia.bluetooth.avrcp.PeerManager")
                            .optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.media.AudioDeviceEnumerator")
                            .optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.media.SessionAudioConsumerFactory")
                            .optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.media.sessions2.Publisher")
                            .optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.mediacodec.CodecFactory").optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.power.battery.BatteryManager")
                            .optional(),
                    )
                    .capability(Capability::protocol_by_name("fuchsia.settings.Audio").optional())
                    .capability(Capability::protocol_by_name("fuchsia.sysmem.Allocator").optional())
                    .capability(
                        Capability::protocol_by_name("fuchsia.sysmem2.Allocator").optional(),
                    )
                    .capability(
                        Capability::protocol_by_name("fuchsia.tracing.provider.Registry")
                            .optional(),
                    )
                    .from(Ref::void())
                    .to(Ref::child(A2DP_MONIKER)),
            )
            .await
            .unwrap();

        // Local mock child exposing empty devfs directories so ADR's DeviceDetector
        // completes initial device discovery immediately without errors.
        let empty_devfs = harness
            .builder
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

        harness
            .builder
            .add_route(
                Route::new()
                    .capability(
                        Capability::directory("dev-audio-composite")
                            .path("/dev-audio-composite")
                            .rights(fio::R_STAR_DIR),
                    )
                    .capability(
                        Capability::directory("dev-codec")
                            .path("/dev-codec")
                            .rights(fio::R_STAR_DIR),
                    )
                    .from(&empty_devfs)
                    .to(&adr),
            )
            .await
            .unwrap();

        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration("fuchsia.audio.device.IgnoreDevices"))
                    .from(Ref::void())
                    .to(&adr),
            )
            .await
            .unwrap();

        // Expose ADR Registry and ControlCreator to the test.
        harness
            .builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<audio_device::RegistryMarker>())
                    .capability(Capability::protocol::<audio_device::ControlCreatorMarker>())
                    .from(&adr)
                    .to(Ref::parent()),
            )
            .await
            .unwrap();

        let realm = harness.build().await.expect("PiconetHarness::build");
        let mock_peer =
            PiconetMember::new_from_spec(mock_peer_spec, &realm).expect("build mock peer");

        // Wait for bt-a2dp to advertise its AudioSource service before connecting.
        let mut search_results = mock_peer
            .register_service_search(bredr::ServiceClassProfileIdentifier::AudioSource, vec![])
            .expect("register AudioSource search");
        match search_results.select_next_some().await.expect("discover AudioSource") {
            bredr::SearchResultsRequest::ServiceFound { peer_id, responder, .. } => {
                assert_eq!(peer_id, a2dp_profile.peer_id().into());
                responder.send().expect("ack ServiceFound");
            }
            bredr::SearchResultsRequest::_UnknownMethod { .. } => {
                panic!("unexpected SearchResults unknown method");
            }
        }

        Self { realm, a2dp_profile, mock_peer }
    }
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
    let OffloadTestRealm { realm, mut a2dp_profile, mock_peer } = OffloadTestRealm::build().await;

    let registry = realm
        .root
        .connect_to_protocol_at_exposed_dir::<audio_device::RegistryProxy>()
        .expect("connect Registry");
    let control_creator = realm
        .root
        .connect_to_protocol_at_exposed_dir::<audio_device::ControlCreatorProxy>()
        .expect("connect ControlCreator");

    // Connect an AVDTP signaling channel via mock-piconet-server (carrying AudioOffloadExt).
    let signaling_channel = mock_peer
        .make_connection(a2dp_profile.peer_id(), avdtp_connect_params())
        .await
        .expect("connect AVDTP signaling");
    a2dp_profile
        .expect_observer_connection_request(mock_peer.peer_id())
        .await
        .expect("observe signaling connection");

    let mut signaling_socket =
        fasync::Socket::from_socket(signaling_channel.socket.expect("signaling socket"));

    // Drive AVDTP signaling to discover, configure, open, and start bt-a2dp's SBC source.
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

    // Connect the AVDTP media transport channel via mock-piconet-server.
    let _media_channel = mock_peer
        .make_connection(a2dp_profile.peer_id(), avdtp_connect_params())
        .await
        .expect("connect AVDTP media transport");
    a2dp_profile
        .expect_observer_connection_request(mock_peer.peer_id())
        .await
        .expect("observe media connection");

    // Accept AVDTP Start (signal=0x07) initiated by bt-a2dp once the transport channel opens.
    let mut start_cmd = vec![0u8; usize::from(MAX_TX_SDU_SIZE)];
    let n = signaling_socket.read(&mut start_cmd).await.expect("read AVDTP Start");
    assert!(n >= 2 && start_cmd[1] == 0x07, "expected AVDTP Start, got {:02x?}", &start_cmd[..n]);
    signaling_socket
        .write_all(&[(start_cmd[0] & 0xF0) | 0x02, 0x07])
        .await
        .expect("write AVDTP Start Accept");

    // Verify bt-a2dp sent StartAudioOffload with the expected SBC configuration.
    let config = a2dp_profile
        .expect_audio_offload_started(mock_peer.peer_id())
        .await
        .expect("expected AudioOffloadEvent::Started");
    assert_eq!(
        config.codec,
        Some(bredr::AudioOffloadFeatures::Sbc(bredr::AudioSbcSupport::default()))
    );
    assert_eq!(config.encoded_bit_rate, Some(328_000));
    assert_eq!(config.sampling_frequency, Some(bredr::AudioSamplingFrequency::Hz44100));
    assert_eq!(config.bits_per_sample, Some(bredr::AudioBitsPerSample::Bps16));
    assert_eq!(config.channel_mode, Some(bredr::AudioChannelMode::Stereo));
    assert_matches!(config.encoder_settings, Some(bredr::AudioEncoderSettings::Sbc(_)));

    // Verify bt-a2dp registered the SoftCodec in real AudioDeviceRegistry.
    let expected_unique_id = peer_audio_stream_id(mock_peer.peer_id(), AUDIO_SOURCE_UUID);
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

    // Exercise Control lifecycle through real AudioDeviceRegistry.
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

    a2dp_profile
        .expect_audio_offload_stopped(mock_peer.peer_id())
        .await
        .expect("expected AudioOffloadEvent::Stopped");

    wait_for_device_removed(&registry, token_id).await;

    realm.destroy().await.expect("realm destroy");
}
