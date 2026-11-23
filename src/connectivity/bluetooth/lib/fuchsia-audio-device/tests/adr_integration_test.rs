// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::create_proxy;
use fidl_fuchsia_audio_device as fadevice;
use fidl_fuchsia_hardware_audio as fhaudio;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_audio_device::codec::{CodecDirection, CodecRequest, SoftCodec};
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::{
    Capability, ChildOptions, LocalComponentHandles, RealmBuilder, RealmInstance, Ref, Route,
};
use futures::channel::mpsc;
use futures::{FutureExt, StreamExt};

/// Unique ID matching `fuchsia_bluetooth::types::peer_audio_stream_id(PeerId(1), AUDIO_SOURCE_UUID)`:
/// `"BT"` (`0x42, 0x54`) + `0x110A` big-endian + peer ID bytes.
const TEST_BT_A2DP_UNIQUE_ID: [u8; 16] =
    [0x42, 0x54, 0x11, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const TEST_DEVICE_NAME: &str = "Bluetooth A2DP";
const TEST_FRAME_RATE_44_1_KHZ: u32 = 44_100;
const TEST_FRAME_RATE_48_KHZ: u32 = 48_000;

async fn build_adr_realm() -> RealmInstance {
    let builder = RealmBuilder::new().await.expect("RealmBuilder::new");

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
        .expect("add empty-devfs");

    let adr = builder
        .add_child("audio_device_registry", "#meta/audio_device_registry.cm", ChildOptions::new())
        .await
        .expect("add audio_device_registry");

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
        .expect("route empty devfs");

    builder
        .add_route(
            Route::new()
                .capability(Capability::configuration("fuchsia.audio.device.IgnoreDevices"))
                .from(Ref::void())
                .to(&adr),
        )
        .await
        .expect("route IgnoreDevices");

    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.logger.LogSink"))
                .capability(Capability::protocol_by_name("fuchsia.inspect.InspectSink"))
                .from(Ref::parent())
                .to(&adr),
        )
        .await
        .expect("route LogSink and InspectSink");

    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<fadevice::ProviderMarker>())
                .capability(Capability::protocol::<fadevice::RegistryMarker>())
                .capability(Capability::protocol::<fadevice::ControlCreatorMarker>())
                .from(&adr)
                .to(Ref::parent()),
        )
        .await
        .expect("route ADR protocols");

    builder.build().await.expect("build ADR realm")
}

#[derive(Debug, PartialEq)]
enum CodecEvent {
    SetFormat(fhaudio::DaiFormat),
    Start(zx::MonotonicInstant),
    Stop(zx::MonotonicInstant),
}

#[fuchsia::test]
async fn soft_codec_end_to_end_with_real_adr() {
    let realm = build_adr_realm().await;
    let provider = realm
        .root
        .connect_to_protocol_at_exposed_dir::<fadevice::ProviderProxy>()
        .expect("connect to fuchsia.audio.device.Provider");
    let registry = realm
        .root
        .connect_to_protocol_at_exposed_dir::<fadevice::RegistryProxy>()
        .expect("connect to fuchsia.audio.device.Registry");
    let control_creator = realm
        .root
        .connect_to_protocol_at_exposed_dir::<fadevice::ControlCreatorProxy>()
        .expect("connect to fuchsia.audio.device.ControlCreator");

    let supported_formats = fhaudio::DaiSupportedFormats {
        number_of_channels: vec![2],
        sample_formats: vec![fhaudio::DaiSampleFormat::PcmSigned],
        frame_formats: vec![fhaudio::DaiFrameFormat::FrameFormatStandard(
            fhaudio::DaiFrameFormatStandard::I2S,
        )],
        frame_rates: vec![TEST_FRAME_RATE_44_1_KHZ, TEST_FRAME_RATE_48_KHZ],
        bits_per_slot: vec![16],
        bits_per_sample: vec![16],
    };

    let (mut soft_codec, codec_client) = SoftCodec::create(
        Some(&TEST_BT_A2DP_UNIQUE_ID),
        "Fuchsia",
        TEST_DEVICE_NAME,
        CodecDirection::Output,
        supported_formats,
        true,
    );

    let (event_tx, mut event_rx) = mpsc::unbounded();
    let codec_task = fasync::Task::local(async move {
        while let Some(req) = soft_codec.next().await {
            match req.expect("SoftCodec request ok") {
                CodecRequest::SetFormat { format, responder } => {
                    event_tx.unbounded_send(CodecEvent::SetFormat(format)).expect("send event");
                    responder(Ok(()));
                }
                CodecRequest::Start { responder } => {
                    let now: zx::MonotonicInstant = fasync::MonotonicInstant::now().into();
                    event_tx.unbounded_send(CodecEvent::Start(now)).expect("send event");
                    responder(Ok(now));
                }
                CodecRequest::Stop { responder } => {
                    let now: zx::MonotonicInstant = fasync::MonotonicInstant::now().into();
                    event_tx.unbounded_send(CodecEvent::Stop(now)).expect("send event");
                    responder(Ok(now));
                }
            }
        }
    });

    // 1. Register SoftCodec with real AudioDeviceRegistry via Provider::AddDevice.
    let _ = provider
        .add_device(fadevice::ProviderAddDeviceRequest {
            device_name: Some(TEST_DEVICE_NAME.to_string()),
            device_type: Some(fadevice::DeviceType::Codec),
            driver_client: Some(fadevice::DriverClient::Codec(codec_client)),
            ..Default::default()
        })
        .await
        .expect("Provider::AddDevice FIDL")
        .expect("ADR must accept SoftCodec");

    // 2. Discover the Codec device via Registry::WatchDevicesAdded.
    let added_info = loop {
        let resp = registry
            .watch_devices_added()
            .await
            .expect("Registry::WatchDevicesAdded FIDL")
            .expect("WatchDevicesAdded Ok");
        if let Some(dev) = resp
            .devices
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.unique_instance_id == Some(TEST_BT_A2DP_UNIQUE_ID))
        {
            break dev;
        }
    };
    assert_eq!(added_info.device_type, Some(fadevice::DeviceType::Codec));
    assert_eq!(added_info.device_name.as_deref(), Some(TEST_DEVICE_NAME));
    assert_eq!(added_info.is_input, Some(false));
    let token_id = added_info.token_id.expect("token_id");
    assert!(
        added_info.dai_format_sets.as_ref().is_some_and(|sets| {
            sets.iter().any(|s| {
                s.format_sets.as_ref().is_some_and(|fs| {
                    fs.iter().any(|f| {
                        f.frame_rates.contains(&TEST_FRAME_RATE_44_1_KHZ)
                            && f.frame_rates.contains(&TEST_FRAME_RATE_48_KHZ)
                    })
                })
            })
        }),
        "ADR must expose SoftCodec DAI format sets (44.1 kHz and 48 kHz)"
    );

    // 3. Acquire Control for the discovered Codec device.
    let (control, control_server) = create_proxy::<fadevice::ControlMarker>();
    let _ = control_creator
        .create(fadevice::ControlCreatorCreateRequest {
            token_id: Some(token_id),
            control_server: Some(control_server),
            ..Default::default()
        })
        .await
        .expect("ControlCreator::Create FIDL")
        .expect("ControlCreator::Create Ok");

    // 4. Configure DAI format (44.1 kHz 16-bit stereo I2S).
    let dai_format = fhaudio::DaiFormat {
        number_of_channels: 2,
        channels_to_use_bitmask: 0x3,
        sample_format: fhaudio::DaiSampleFormat::PcmSigned,
        frame_format: fhaudio::DaiFrameFormat::FrameFormatStandard(
            fhaudio::DaiFrameFormatStandard::I2S,
        ),
        frame_rate: TEST_FRAME_RATE_44_1_KHZ,
        bits_per_slot: 16,
        bits_per_sample: 16,
    };
    let _format_resp = control
        .set_dai_format(&fadevice::ControlSetDaiFormatRequest {
            dai_format: Some(dai_format.clone()),
            ..Default::default()
        })
        .await
        .expect("SetDaiFormat FIDL")
        .expect("SetDaiFormat Ok");
    assert_eq!(
        event_rx.try_recv().expect("SetFormat event queued"),
        CodecEvent::SetFormat(dai_format)
    );

    // 5. Start the Codec; verify ADR propagates start_time from SoftCodec.
    let start_resp = control.codec_start().await.expect("CodecStart FIDL").expect("CodecStart Ok");
    let CodecEvent::Start(start_time) = event_rx.try_recv().expect("Start event queued") else {
        panic!("expected CodecEvent::Start");
    };
    assert_eq!(start_resp.start_time, Some(start_time.into_nanos()));

    // 6. Stop the Codec; verify ADR propagates stop_time from SoftCodec.
    let stop_resp = control.codec_stop().await.expect("CodecStop FIDL").expect("CodecStop Ok");
    let CodecEvent::Stop(stop_time) = event_rx.try_recv().expect("Stop event queued") else {
        panic!("expected CodecEvent::Stop");
    };
    assert_eq!(stop_resp.stop_time, Some(stop_time.into_nanos()));

    // 7. Restart the Codec after stop; verify clean second start.
    let restart_resp =
        control.codec_start().await.expect("CodecStart (2nd) FIDL").expect("CodecStart (2nd) Ok");
    let CodecEvent::Start(restart_time) = event_rx.try_recv().expect("restart Start event queued")
    else {
        panic!("expected second CodecEvent::Start");
    };
    assert_eq!(restart_resp.start_time, Some(restart_time.into_nanos()));

    // 8. Dropping codec_task closes SoftCodec; ADR must report WatchDeviceRemoved.
    drop(codec_task);
    drop(control);
    let removed = registry
        .watch_device_removed()
        .await
        .expect("WatchDeviceRemoved FIDL")
        .expect("WatchDeviceRemoved Ok");
    assert_eq!(removed.token_id, Some(token_id));
    realm.destroy().await.expect("destroy ADR realm");
}
