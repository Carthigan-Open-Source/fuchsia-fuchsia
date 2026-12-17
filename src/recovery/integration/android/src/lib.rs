// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(test)]

use bootloader_message::{BootloaderMessage, BootloaderMessageRaw};
use diagnostics_data::{BuilderArgs, Data, Logs, LogsDataBuilder, Severity};
use fidl::endpoints::{DiscoverableProtocolMarker as _, RequestStream as _, ServiceMarker as _};
use fidl_fuchsia_data as fdata;
use fidl_fuchsia_diagnostics as fdiagnostics;
use fidl_fuchsia_fshost::{
    RecoveryMarker, RecoveryMountSystemBlobVolumeResponder, RecoveryRequest, RecoveryRequestStream,
};
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_display as fdisplay;
use fidl_fuchsia_hardware_power_statecontrol::{
    AdminMarker, ShutdownAction, ShutdownOptions, ShutdownReason,
};
use fidl_fuchsia_hardware_usb_peripheral as fperipheral;
use fidl_fuchsia_input as fkey_input;
use fidl_fuchsia_input_report as finput;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_mem as fmem;
use fidl_fuchsia_recovery::{FactoryResetMarker, FactoryResetRequest, FactoryResetRequestStream};
use fidl_fuchsia_recovery_android as frecovery_android;
use fidl_fuchsia_storage_block as fstorage_block;
use fidl_fuchsia_sysinfo as fsysinfo;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_testing as ftesting;
use fuchsia_async::TimeoutExt as _;
use fuchsia_component_test::{Capability, ChildOptions, RealmBuilder, RealmInstance, Ref, Route};
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt as _, StreamExt as _};
use mock_reboot::MockRebootService;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use usb_peripheral_descriptors::{
    ADB_FUNCTION_DESCRIPTOR, CDC_FUNCTION_DESCRIPTOR, FASTBOOT_FUNCTION_DESCRIPTOR, GOOGLE_USB_VID,
    VSOCK_BRIDGE_FUNCTION_DESCRIPTOR, derive_pid_and_product,
};
use vfs::execution_scope::ExecutionScope;
use vmo_backed_block_server::VmoBackedServer;
use zerocopy::IntoBytes as _;

const EXECUTOR_FLUSH_ROUNDS: usize = 4;
const CONSECUTIVE_POWER_KEYS_FOR_REBOOT: usize = 7;
const LOGS_ARCHIVE_ACCESSOR_PROTOCOL_NAME: &str = "fuchsia.diagnostics.ArchiveAccessor.logs";
const PRE_RECOVERY_BINDER_PROTOCOL_NAME: &str = "fuchsia.component.Binder.pre_recovery";
const TOUCH_AXIS_MAX: i64 = 1000;
const TOUCH_SWIPE_LOW: i64 = TOUCH_AXIS_MAX / 10;
const TOUCH_SWIPE_MID: i64 = TOUCH_AXIS_MAX / 2;
const TOUCH_SWIPE_HIGH: i64 = TOUCH_AXIS_MAX * 9 / 10;

#[derive(Debug)]
enum AdbEvent {
    SetSystemType(fadb::SystemType),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UsbPeripheralEvent {
    ClearFunctions,
    SetConfiguration(Vec<Vec<fperipheral::FunctionDescriptor>>),
}

#[derive(Debug)]
enum FactoryResetEvent {
    Request(FactoryResetRequest),
    Closed,
}

#[derive(Debug)]
enum ArchiveEvent {
    StreamRequested {
        stream_mode: Option<fdiagnostics::StreamMode>,
        data_type: Option<fdiagnostics::DataType>,
        format: Option<fdiagnostics::Format>,
        client_selector_configuration: Option<fdiagnostics::ClientSelectorConfiguration>,
    },
    Closed,
}

struct TestEnvBuilder {
    recovery_args: String,
    use_fake_clock: bool,
    hold_blob_mount: bool,
    unconfigured_usb: bool,
    touch_screen_enabled: bool,
    archive_logs: Vec<Data<Logs>>,
    pre_recovery_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

impl TestEnvBuilder {
    fn new() -> Self {
        Self {
            recovery_args: "".into(),
            use_fake_clock: false,
            hold_blob_mount: false,
            unconfigured_usb: false,
            touch_screen_enabled: false,
            archive_logs: Vec::new(),
            pre_recovery_gate: None,
        }
    }

    fn recovery_args(mut self, args: impl Into<String>) -> Self {
        self.recovery_args = args.into();
        self
    }

    fn use_fake_clock(mut self) -> Self {
        self.use_fake_clock = true;
        self
    }

    fn hold_blob_mount(mut self) -> Self {
        self.hold_blob_mount = true;
        self
    }

    fn unconfigured_usb(mut self) -> Self {
        self.unconfigured_usb = true;
        self
    }

    fn touch_screen_enabled(mut self) -> Self {
        self.touch_screen_enabled = true;
        self
    }

    fn archive_logs(mut self, logs: Vec<Data<Logs>>) -> Self {
        self.archive_logs = logs;
        self
    }

    fn pre_recovery_gate(
        mut self,
        connected: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    ) -> Self {
        self.pre_recovery_gate = Some((connected, release));
        self
    }

    async fn build(self) -> TestEnv {
        let builder = RealmBuilder::new().await.unwrap();
        let system_recovery = builder
            .add_child(
                "system_recovery",
                "#meta/system_recovery_android.cm",
                ChildOptions::new().eager(),
            )
            .await
            .unwrap();

        let (reboot_sender, reboot_receiver) = mpsc::unbounded();
        let reboot_service = Arc::new(MockRebootService::new(Box::new(move |options| {
            reboot_sender.unbounded_send(options).unwrap();
            Ok(())
        })));

        let (factory_reset_sender, factory_reset_receiver) = mpsc::unbounded();
        let (adb_event_sender, adb_event_receiver) = mpsc::unbounded();
        let (usb_event_sender, usb_event_receiver) = mpsc::unbounded();
        let (archive_event_sender, archive_event_receiver) = mpsc::unbounded();
        let (input_reader_sender, input_reader_receiver) = mpsc::unbounded();
        let (blob_mount_sender, blob_mount_receiver) = mpsc::unbounded();
        let (misc_block_connected_sender, misc_block_connected_receiver) = mpsc::unbounded();
        let hold_blob_mount = self.hold_blob_mount;
        let archive_logs_json = (!self.archive_logs.is_empty())
            .then(|| Arc::new(serde_json::to_vec(&self.archive_logs).unwrap()));

        let msg: BootloaderMessageRaw =
            BootloaderMessage::with_args(&self.recovery_args).try_into().unwrap();
        let vmo_server = Arc::new(VmoBackedServer::new(8, 512, msg.as_bytes()).unwrap());

        let mount_called = Arc::new(AtomicU32::new(0));
        let mock_fshost_mount_called = Arc::clone(&mount_called);

        let usb_peripheral_state = Arc::new(Mutex::new(if self.unconfigured_usb {
            Vec::new()
        } else {
            vec![vec![
                CDC_FUNCTION_DESCRIPTOR,
                ADB_FUNCTION_DESCRIPTOR,
                VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
            ]]
        }));

        let service_reflector_root = vfs::pseudo_directory! {
            "block" => vfs::pseudo_directory! {
                "misc" => vfs::pseudo_directory! {
                    fstorage_block::BlockMarker::PROTOCOL_NAME => vfs::service::host(move |stream| {
                        let vmo_server = Arc::clone(&vmo_server);
                        let _ = misc_block_connected_sender.unbounded_send(());
                        async move {
                            let () = vmo_server.serve(stream).await.unwrap();
                        }
                    }),
                }
            },
            "svc" => vfs::pseudo_directory! {
                FactoryResetMarker::PROTOCOL_NAME => vfs::service::host(move |mut stream: FactoryResetRequestStream| {
                    let factory_reset_sender = factory_reset_sender.clone();
                    async move {
                        while let Some(Ok(request)) = stream.next().await {
                            let _ = factory_reset_sender
                                .unbounded_send(FactoryResetEvent::Request(request));
                        }
                        let _ = factory_reset_sender.unbounded_send(FactoryResetEvent::Closed);
                    }
                }),
                AdminMarker::PROTOCOL_NAME => vfs::service::host(move |stream| {
                    let reboot_service = Arc::clone(&reboot_service);
                    async move {
                        let () = reboot_service.run_reboot_service(stream).await.unwrap();
                    }
                }),
                fsysinfo::SysInfoMarker::PROTOCOL_NAME => vfs::service::host(move |mut stream: fsysinfo::SysInfoRequestStream| {
                    async move {
                        while let Some(Ok(request)) = stream.next().await {
                            if let fsysinfo::SysInfoRequest::GetSerialNumber { responder } = request {
                                responder.send(Ok("TESTSERIAL")).unwrap();
                            }
                        }
                    }
                }),
                fadb::StateControllerMarker::PROTOCOL_NAME => vfs::service::host(move |mut stream: fadb::StateControllerRequestStream| {
                    let adb_event_sender = adb_event_sender.clone();
                    async move {
                        while let Some(Ok(request)) = stream.next().await {
                            match request {
                                fadb::StateControllerRequest::SetSystemType { system_type, responder } => {
                                    responder.send(Ok(())).unwrap();
                                    let _ = adb_event_sender
                                        .unbounded_send(AdbEvent::SetSystemType(system_type));
                                }
                                _ => {}
                            }
                        }
                        let _ = adb_event_sender.unbounded_send(AdbEvent::Closed);
                    }
                }),
                RecoveryMarker::PROTOCOL_NAME => vfs::service::host(move |mut stream: RecoveryRequestStream| {
                    let mount_called = Arc::clone(&mock_fshost_mount_called);
                    let blob_mount_sender = blob_mount_sender.clone();
                    async move {
                        while let Some(Ok(RecoveryRequest::MountSystemBlobVolume {
                            blob_exposed_dir: _,
                            responder,
                        })) = stream.next().await
                        {
                            mount_called.fetch_add(1, Ordering::SeqCst);
                            if hold_blob_mount {
                                let _ = blob_mount_sender.unbounded_send(responder);
                            } else {
                                responder.send(Ok(())).unwrap();
                            }
                        }
                    }
                }),
                LOGS_ARCHIVE_ACCESSOR_PROTOCOL_NAME => vfs::service::host(
                    move |mut stream: fdiagnostics::ArchiveAccessorRequestStream| {
                        let archive_event_sender = archive_event_sender.clone();
                        let archive_logs_json = archive_logs_json.clone();
                        async move {
                            while let Some(Ok(request)) = stream.next().await {
                                if let fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                                    stream_parameters,
                                    result_stream,
                                    ..
                                } = request
                                {
                                    let _ = archive_event_sender.unbounded_send(
                                        ArchiveEvent::StreamRequested {
                                            stream_mode: stream_parameters.stream_mode,
                                            data_type: stream_parameters.data_type,
                                            format: stream_parameters.format,
                                            client_selector_configuration: stream_parameters
                                                .client_selector_configuration,
                                        },
                                    );
                                    let mut iter_stream = result_stream.into_stream();
                                    let mut sent_payload = false;
                                    while let Some(Ok(iter_request)) = iter_stream.next().await {
                                        if let fdiagnostics::BatchIteratorRequest::GetNext {
                                            responder,
                                        } = iter_request
                                        {
                                            if !sent_payload
                                                && let Some(payload) = &archive_logs_json
                                            {
                                                sent_payload = true;
                                                let vmo =
                                                    zx::Vmo::create(payload.len() as u64).unwrap();
                                                vmo.write(payload, 0).unwrap();
                                                let content = fdiagnostics::FormattedContent::Json(
                                                    fmem::Buffer {
                                                        vmo,
                                                        size: payload.len() as u64,
                                                    },
                                                );
                                                responder.send(Ok(vec![content])).unwrap();
                                            } else {
                                                responder.send(Ok(vec![])).unwrap();
                                            }
                                        }
                                    }
                                }
                            }
                            let _ = archive_event_sender.unbounded_send(ArchiveEvent::Closed);
                        }
                    },
                ),
                finput::ServiceMarker::SERVICE_NAME => vfs::pseudo_directory! {
                    "default" => vfs::pseudo_directory! {
                        "input_device" => vfs::service::host(move |mut stream: finput::InputDeviceRequestStream| {
                            let input_reader_sender = input_reader_sender.clone();
                            async move {
                                while let Some(Ok(request)) = stream.next().await {
                                    match request {
                                        finput::InputDeviceRequest::GetDescriptor { responder } => {
                                            responder.send(&touch_device_descriptor()).unwrap();
                                        }
                                        finput::InputDeviceRequest::GetInputReportsReaderV2 {
                                            reader,
                                            max_unacknowledged_reports_limit,
                                            responder,
                                        } => {
                                            responder.send(max_unacknowledged_reports_limit).unwrap();
                                            let _ = input_reader_sender.unbounded_send(reader.into_stream());
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }),
                    },
                },
                fperipheral::ServiceMarker::SERVICE_NAME => vfs::pseudo_directory! {
                    "default" => vfs::pseudo_directory! {
                        "device" => vfs::service::host(move |mut stream: fperipheral::DeviceRequestStream| {
                            let usb_event_sender = usb_event_sender.clone();
                            let usb_peripheral_state = Arc::clone(&usb_peripheral_state);
                            async move {
                                while let Some(Ok(request)) = stream.next().await {
                                    match request {
                                        fperipheral::DeviceRequest::GetConfiguration { responder } => {
                                            let state = usb_peripheral_state.lock();
                                            let (id_product, product) =
                                                derive_pid_and_product(state.as_slice())
                                                    .unwrap_or((0, String::new()));
                                            let desc = fperipheral::DeviceDescriptor {
                                                bcd_usb: 0x0200,
                                                b_device_class: 0,
                                                b_device_sub_class: 0,
                                                b_device_protocol: 0,
                                                b_max_packet_size0: 64,
                                                id_vendor: GOOGLE_USB_VID,
                                                id_product,
                                                bcd_device: 0x0100,
                                                manufacturer: "Zircon".to_string(),
                                                product,
                                                serial: "TESTSERIAL".to_string(),
                                                b_num_configurations: state.len() as u8,
                                            };
                                            responder.send(Ok((&desc, state.as_slice()))).unwrap();
                                        }
                                        fperipheral::DeviceRequest::ClearFunctions { responder } => {
                                            usb_peripheral_state.lock().clear();
                                            let _ = usb_event_sender.unbounded_send(UsbPeripheralEvent::ClearFunctions);
                                            responder.send().unwrap();
                                        }
                                        fperipheral::DeviceRequest::SetConfiguration {
                                            device_desc,
                                            config_descriptors,
                                            responder,
                                        } => {
                                            assert_eq!(device_desc.id_vendor, GOOGLE_USB_VID);
                                            assert_eq!(device_desc.serial, "TESTSERIAL");
                                            assert_eq!(
                                                device_desc.b_num_configurations,
                                                config_descriptors.len() as u8
                                            );
                                            assert_eq!(
                                                derive_pid_and_product(&config_descriptors),
                                                Some((device_desc.id_product, device_desc.product))
                                            );
                                            let mut state = usb_peripheral_state.lock();
                                            if !state.is_empty() {
                                                responder.send(Err(zx::Status::ALREADY_BOUND.into_raw())).unwrap();
                                                continue;
                                            }
                                            let _ = usb_event_sender.unbounded_send(
                                                UsbPeripheralEvent::SetConfiguration(config_descriptors.clone()),
                                            );
                                            *state = config_descriptors;
                                            responder.send(Ok(())).unwrap();
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }),
                    },
                },
            },
        };

        let service_reflector = builder
            .add_local_child(
                "service_reflector",
                move |handles| {
                    let scope = ExecutionScope::new();
                    vfs::directory::serve_on(
                        service_reflector_root.clone(),
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        scope.clone(),
                        handles.outgoing_dir,
                    );
                    async move { Ok(scope.wait().await) }.boxed()
                },
                ChildOptions::new(),
            )
            .await
            .unwrap();

        builder
            .add_route(
                Route::new()
                    .capability(
                        Capability::directory("block").path("/block").rights(fio::R_STAR_DIR),
                    )
                    .capability(Capability::protocol::<FactoryResetMarker>())
                    .capability(Capability::protocol::<AdminMarker>())
                    .capability(Capability::protocol::<fsysinfo::SysInfoMarker>())
                    .capability(Capability::protocol::<RecoveryMarker>())
                    .capability(Capability::protocol::<fadb::StateControllerMarker>())
                    .capability(Capability::protocol_by_name(LOGS_ARCHIVE_ACCESSOR_PROTOCOL_NAME))
                    .capability(Capability::service::<finput::ServiceMarker>())
                    .capability(Capability::service::<fperipheral::ServiceMarker>())
                    .from(&service_reflector)
                    .to(&system_recovery),
            )
            .await
            .unwrap();

        let fake_display = builder
            .add_child("fake-display", "#meta/fake-display-stack-host.cm", ChildOptions::new())
            .await
            .unwrap();
        builder
            .add_route(
                Route::new()
                    .capability(Capability::service::<fdisplay::ServiceMarker>())
                    .from(&fake_display)
                    .to(&system_recovery),
            )
            .await
            .unwrap();
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fsysmem2::AllocatorMarker>())
                    .from(Ref::parent())
                    .to(&fake_display),
            )
            .await
            .unwrap();

        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fsysmem2::AllocatorMarker>())
                    .from(Ref::parent())
                    .to(&system_recovery),
            )
            .await
            .unwrap();

        builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration(
                        "fuchsia.pkgcache.BlobFetchConcurrencyLimit",
                    ))
                    .capability(Capability::configuration("fuchsia.recovery.DisplayRotation"))
                    .capability(Capability::configuration(
                        "fuchsia.recovery.android.VerticalMargin",
                    ))
                    .capability(Capability::configuration(
                        "fuchsia.system-updater.ConcurrentBlobFetches",
                    ))
                    .from(Ref::void())
                    .to(&system_recovery),
            )
            .await
            .unwrap();
        if let Some((connected, release)) = self.pre_recovery_gate {
            let gate = Arc::new(Mutex::new(Some((connected, release))));
            let pre_recovery = builder
                .add_local_child(
                    "pre_recovery",
                    move |handles| {
                        let gate = Arc::clone(&gate);
                        let scope = ExecutionScope::new();
                        let root = vfs::pseudo_directory! {
                            "svc" => vfs::pseudo_directory! {
                                PRE_RECOVERY_BINDER_PROTOCOL_NAME => vfs::service::endpoint(
                                    move |scope, channel| {
                                        let Some((connected, release)) = gate.lock().take() else {
                                            return;
                                        };
                                        let _ = connected.send(());
                                        scope.spawn(async move {
                                            if release.await.is_ok() {
                                                assert!(
                                                    !channel.is_closed(),
                                                    "system_recovery dropped pre_recovery binder before exit"
                                                );
                                            }
                                            drop(channel);
                                        });
                                    },
                                ),
                            },
                        };
                        vfs::directory::serve_on(
                            root,
                            fio::PERM_READABLE | fio::PERM_WRITABLE,
                            scope.clone(),
                            handles.outgoing_dir,
                        );
                        async move { Ok(scope.wait().await) }.boxed()
                    },
                    ChildOptions::new(),
                )
                .await
                .unwrap();
            builder
                .add_route(
                    Route::new()
                        .capability(Capability::protocol_by_name(PRE_RECOVERY_BINDER_PROTOCOL_NAME))
                        .from(&pre_recovery)
                        .to(&system_recovery),
                )
                .await
                .unwrap();
        } else {
            builder
                .add_route(
                    Route::new()
                        .capability(
                            Capability::protocol_by_name(PRE_RECOVERY_BINDER_PROTOCOL_NAME)
                                .optional(),
                        )
                        .from(Ref::void())
                        .to(&system_recovery),
                )
                .await
                .unwrap();
        }
        let touch_config_source = if self.touch_screen_enabled {
            builder
                .add_capability(cm_rust::CapabilityDecl::Config(cm_rust::ConfigurationDecl {
                    name: "fuchsia.recovery.android.TouchScreenEnabled".parse().unwrap(),
                    value: true.into(),
                }))
                .await
                .unwrap();
            Ref::self_()
        } else {
            Ref::void()
        };
        builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration(
                        "fuchsia.recovery.android.TouchScreenEnabled",
                    ))
                    .from(touch_config_source)
                    .to(&system_recovery),
            )
            .await
            .unwrap();

        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<frecovery_android::UpdaterMarker>())
                    .from(&system_recovery)
                    .to(Ref::parent()),
            )
            .await
            .unwrap();

        if self.use_fake_clock {
            let mut decl = builder.get_component_decl(&system_recovery).await.unwrap();
            let entries = decl
                .program
                .as_mut()
                .expect("program")
                .info
                .entries
                .as_mut()
                .expect("program entries");
            let binary =
                entries.iter_mut().find(|entry| entry.key == "binary").expect("binary entry");
            binary.value = Some(Box::new(fdata::DictionaryValue::Str(
                "bin/system_recovery_android_fake_time".to_string(),
            )));
            let mut uses = Vec::from(std::mem::take(&mut decl.uses));
            uses.push(cm_rust::UseDecl::Protocol(cm_rust::UseProtocolDecl {
                source: cm_rust::UseSource::Parent,
                source_name: ftesting::FakeClockMarker::PROTOCOL_NAME.parse().unwrap(),
                source_dictionary: Default::default(),
                target_path: Some(
                    format!("/svc/{}", ftesting::FakeClockMarker::PROTOCOL_NAME).parse().unwrap(),
                ),
                dependency_type: cm_rust::DependencyType::Strong,
                availability: cm_rust::Availability::Required,
                numbered_handle: None,
            }));
            decl.uses = uses.into_boxed_slice();
            builder.replace_component_decl(&system_recovery, decl).await.unwrap();

            let fake_clock = builder
                .add_child("fake_clock", "#meta/fake_clock.cm", ChildOptions::new())
                .await
                .unwrap();
            builder
                .add_route(
                    Route::new()
                        .capability(Capability::protocol::<ftesting::FakeClockMarker>())
                        .from(&fake_clock)
                        .to(&system_recovery),
                )
                .await
                .unwrap();
            builder
                .add_route(
                    Route::new()
                        .capability(Capability::protocol::<ftesting::FakeClockControlMarker>())
                        .from(&fake_clock)
                        .to(Ref::parent()),
                )
                .await
                .unwrap();
        }

        let realm = builder.build().await.unwrap();
        TestEnv {
            realm,
            mount_called,
            reboot_receiver,
            factory_reset_receiver,
            adb_event_receiver,
            usb_event_receiver,
            archive_event_receiver,
            blob_mount_receiver,
            misc_block_connected_receiver,
            input_reader_receiver,
            input_reader_stream: None,
            next_report_stamp: 0,
        }
    }
}

struct TestEnv {
    realm: RealmInstance,
    mount_called: Arc<AtomicU32>,
    reboot_receiver: mpsc::UnboundedReceiver<ShutdownOptions>,
    factory_reset_receiver: mpsc::UnboundedReceiver<FactoryResetEvent>,
    adb_event_receiver: mpsc::UnboundedReceiver<AdbEvent>,
    usb_event_receiver: mpsc::UnboundedReceiver<UsbPeripheralEvent>,
    archive_event_receiver: mpsc::UnboundedReceiver<ArchiveEvent>,
    blob_mount_receiver: mpsc::UnboundedReceiver<RecoveryMountSystemBlobVolumeResponder>,
    misc_block_connected_receiver: mpsc::UnboundedReceiver<()>,
    input_reader_receiver: mpsc::UnboundedReceiver<finput::InputReportsReaderV2RequestStream>,
    input_reader_stream: Option<finput::InputReportsReaderV2RequestStream>,
    next_report_stamp: u64,
}

impl TestEnv {
    fn updater_proxy(&self) -> frecovery_android::UpdaterProxy {
        self.realm.root.connect_to_protocol_at_exposed_dir().expect("connect to updater")
    }

    fn fake_clock_control(&self) -> ftesting::FakeClockControlProxy {
        self.realm.root.connect_to_protocol_at_exposed_dir().expect("connect to fake clock control")
    }

    fn mount_called(&self) -> u32 {
        self.mount_called.load(Ordering::SeqCst)
    }

    async fn wait_for_reboot(&mut self) -> ShutdownOptions {
        self.reboot_receiver.next().await.expect("wait for reboot")
    }

    async fn wait_for_factory_reset_request(&mut self) -> FactoryResetRequest {
        match self.factory_reset_receiver.next().await.expect("wait for factory reset request") {
            FactoryResetEvent::Request(request) => request,
            FactoryResetEvent::Closed => panic!("factory reset channel closed before request"),
        }
    }

    async fn wait_for_factory_reset_closed(&mut self) {
        match self.factory_reset_receiver.next().await.expect("wait for factory reset closed") {
            FactoryResetEvent::Closed => {}
            other => panic!("expected factory reset close, got {other:?}"),
        }
    }

    async fn wait_for_adb_system_type(&mut self) -> fadb::SystemType {
        match self.adb_event_receiver.next().await.expect("wait for adb system type") {
            AdbEvent::SetSystemType(system_type) => system_type,
            AdbEvent::Closed => panic!("adb state controller closed before SetSystemType"),
        }
    }

    // Wait for `system_recovery` to drop its `StateController` proxy after `run_sideload`
    // finishes `SetSystemType(Recovery)`. Because `system_recovery` runs on Carnelian's
    // single-threaded executor with no `.await` between that drop and queueing
    // `RecoveryMessages::SideloadDone`, any input report sent afterwards is queued strictly after
    // `SideloadDone`.
    async fn wait_for_adb_state_controller_closed(&mut self) {
        match self.adb_event_receiver.next().await.expect("wait for adb state controller closed") {
            AdbEvent::Closed => {}
            other => panic!("expected adb state controller close, got {other:?}"),
        }
    }

    async fn wait_for_usb_event(&mut self) -> UsbPeripheralEvent {
        self.usb_event_receiver.next().await.expect("wait for usb peripheral event")
    }

    async fn wait_for_blob_mount_request(&mut self) -> RecoveryMountSystemBlobVolumeResponder {
        self.blob_mount_receiver.next().await.expect("wait for blob mount request")
    }

    async fn assert_no_misc_block_connection(&mut self, msg: &str) {
        let connected = self
            .misc_block_connected_receiver
            .next()
            .map(|event| {
                assert!(event.is_some(), "misc block service unexpectedly closed");
                true
            })
            .on_timeout(zx::MonotonicDuration::from_millis(100), || false)
            .await;
        assert!(!connected, "{msg}");
    }

    async fn send_input_reports(&mut self, reports: Vec<finput::InputReport>) {
        let reader_stream = match &mut self.input_reader_stream {
            Some(stream) => stream,
            None => {
                let stream =
                    self.input_reader_receiver.next().await.expect("wait for input reader");
                self.input_reader_stream.insert(stream)
            }
        };
        self.next_report_stamp += 1;
        reader_stream
            .control_handle()
            .send_on_input_reports(reports, self.next_report_stamp)
            .expect("send input reports");
        match reader_stream.next().await {
            Some(Ok(finput::InputReportsReaderV2Request::AcknowledgeReports {
                last_acknowledged_report_stamp,
                ..
            })) => assert_eq!(last_acknowledged_report_stamp, self.next_report_stamp),
            other => panic!("unexpected input reader request: {other:?}"),
        }
    }

    async fn flush_recovery_executor(&mut self) {
        // Send a non-empty batch so Carnelian forwards a no-op report to its view loop.
        for _ in 0..EXECUTOR_FLUSH_ROUNDS {
            self.send_input_reports(vec![finput::InputReport::default()]).await;
        }
    }

    async fn set_pressed_buttons(&mut self, pressed_buttons: Vec<finput::ConsumerControlButton>) {
        self.send_input_reports(vec![finput::InputReport {
            event_time: Some(0),
            consumer_control: Some(finput::ConsumerControlInputReport {
                pressed_buttons: Some(pressed_buttons),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .await;
    }

    async fn wait_for_archive_snapshot(&mut self) {
        match self.archive_event_receiver.next().await.expect("wait for archive request") {
            ArchiveEvent::StreamRequested {
                stream_mode,
                data_type,
                format,
                client_selector_configuration,
            } => {
                assert_eq!(stream_mode, Some(fdiagnostics::StreamMode::Snapshot));
                assert_eq!(data_type, Some(fdiagnostics::DataType::Logs));
                assert_eq!(format, Some(fdiagnostics::Format::Fxt));
                assert_eq!(
                    client_selector_configuration,
                    Some(fdiagnostics::ClientSelectorConfiguration::SelectAll(true))
                );
            }
            ArchiveEvent::Closed => panic!("archive accessor closed before StreamDiagnostics"),
        }
        // Wait for `system_recovery` to close `ArchiveAccessor` after `read_recovery_logs()`.
        // There is no `.await` between dropping the proxy and queueing `RecoveryMessages::SetLogs`,
        // so any input report sent afterwards runs after `SetLogs`.
        match self.archive_event_receiver.next().await.expect("wait for archive close") {
            ArchiveEvent::Closed => {}
            other => panic!("expected archive accessor close, got {other:?}"),
        }
    }

    async fn press_button(&mut self, button: finput::ConsumerControlButton) {
        let make_report = |pressed_buttons| finput::InputReport {
            event_time: Some(0),
            consumer_control: Some(finput::ConsumerControlInputReport {
                pressed_buttons: Some(pressed_buttons),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.send_input_reports(vec![make_report(vec![button]), make_report(vec![])]).await;
    }

    async fn swipe(&mut self, from: (i64, i64), to: (i64, i64)) {
        let make_contact = |x, y| finput::ContactInputReport {
            contact_id: Some(1),
            position_x: Some(x),
            position_y: Some(y),
            ..Default::default()
        };
        let make_report = |contacts| finput::InputReport {
            event_time: Some(0),
            touch: Some(finput::TouchInputReport {
                contacts: Some(contacts),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Carnelian's `InputReportHandler` uses `self.raw_contacts.intersection(&raw_contacts)`,
        // which yields the previous sample's coordinates for maintained contacts, so send `to`
        // twice before releasing to deliver a `Moved(to)` event before `Up`.
        self.send_input_reports(vec![
            make_report(vec![make_contact(from.0, from.1)]),
            make_report(vec![make_contact(to.0, to.1)]),
            make_report(vec![make_contact(to.0, to.1)]),
            make_report(vec![]),
        ])
        .await;
    }

    async fn swipe_down(&mut self) {
        self.swipe((TOUCH_SWIPE_MID, TOUCH_SWIPE_LOW), (TOUCH_SWIPE_MID, TOUCH_SWIPE_HIGH)).await;
    }

    async fn swipe_up(&mut self) {
        self.swipe((TOUCH_SWIPE_MID, TOUCH_SWIPE_HIGH), (TOUCH_SWIPE_MID, TOUCH_SWIPE_LOW)).await;
    }

    async fn swipe_right(&mut self) {
        self.swipe((TOUCH_SWIPE_LOW, TOUCH_SWIPE_MID), (TOUCH_SWIPE_HIGH, TOUCH_SWIPE_MID)).await;
    }
}

fn touch_device_descriptor() -> finput::DeviceDescriptor {
    let axis = fkey_input::Axis {
        range: fkey_input::Range { min: 0, max: TOUCH_AXIS_MAX },
        unit: fkey_input::Unit { type_: fkey_input::UnitType::None, exponent: 0 },
    };
    finput::DeviceDescriptor {
        touch: Some(finput::TouchDescriptor {
            input: Some(finput::TouchInputDescriptor {
                contacts: Some(vec![finput::ContactInputDescriptor {
                    position_x: Some(axis),
                    position_y: Some(axis),
                    ..Default::default()
                }]),
                max_contacts: Some(1),
                touch_type: Some(finput::TouchType::Touchscreen),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[fuchsia::test]
async fn test_wipe_data() {
    let mut env = TestEnvBuilder::new().recovery_args("--wipe_data\n").build().await;
    match env.wait_for_factory_reset_request().await {
        FactoryResetRequest::Reset { responder } => {
            responder.send(zx::sys::ZX_OK).unwrap();
        }
    }
}

#[fuchsia::test]
async fn test_manual_wipe_data_failure_returns_to_menu() {
    let mut env = TestEnvBuilder::new().build().await;

    // Select "Wipe data/factory reset" (index 4 in MAIN_MENU), then "Factory data reset"
    // (index 1 in WIPE_DATA_MENU).
    for _ in 0..4 {
        env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    }
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    match env.wait_for_factory_reset_request().await {
        FactoryResetRequest::Reset { responder } => {
            responder.send(zx::sys::ZX_ERR_INTERNAL).unwrap();
        }
    }
    env.wait_for_factory_reset_closed().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // `TaskDone` restores the main menu with cursor still at "Wipe data/factory reset" (index 4);
    // select "Reboot to bootloader" (index 1) rather than "Reboot system now" so a 5-second
    // `WipeFailedReboot` fallback cannot satisfy this assertion.
    for _ in 0..3 {
        env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    }
    env.press_button(finput::ConsumerControlButton::Power).await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::RebootToBootloader));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

async fn assert_wipe_failure_reboots_after_delay(env: &mut TestEnv) {
    let fake_clock = env.fake_clock_control();
    fake_clock.pause().await.expect("pause fake clock");

    match env.wait_for_factory_reset_request().await {
        FactoryResetRequest::Reset { responder } => {
            responder.send(zx::sys::ZX_ERR_INTERNAL).unwrap();
        }
    }
    env.wait_for_factory_reset_closed().await;
    env.flush_recovery_executor().await;

    // Advance 4 seconds: error screen should still be displayed without rebooting.
    fake_clock
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(4).into_nanos(),
        ))
        .await
        .expect("advance fidl")
        .expect("advance 4 seconds");
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // Advance past 5 seconds: recovery automatically reboots.
    fast_forward_fake_clock(&fake_clock).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_automated_wipe_data_failure_reboots_after_delay() {
    let mut env =
        TestEnvBuilder::new().recovery_args("--wipe_data\n").use_fake_clock().build().await;
    assert_wipe_failure_reboots_after_delay(&mut env).await;
}

#[fuchsia::test]
async fn test_prompt_and_wipe_data_failure_reboots_after_delay() {
    // The test realm mounts no `system-recovery-config`, so `--locale=` verifies the flag is
    // accepted and falls back cleanly while exercising the prompted-wipe reboot delay.
    let mut env = TestEnvBuilder::new()
        .recovery_args("--prompt_and_wipe_data\n--reason=RescueParty\n--locale=ar-EG-u-nu-latn\n")
        .use_fake_clock()
        .build()
        .await;

    // Select "Factory data reset" (index 1 in PROMPT_WIPE_DATA_MENU), then confirm (index 1 in
    // WIPE_DATA_MENU).
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    assert_wipe_failure_reboots_after_delay(&mut env).await;
}

#[fuchsia::test]
async fn test_power_up_after_sideload_done_does_not_reboot() {
    let mut env =
        TestEnvBuilder::new().recovery_args("--sideload\n").hold_blob_mount().build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    let update_future = env.updater_proxy().update("https://fuchsia.com/ota_manifest");
    let mount_responder = env.wait_for_blob_mount_request().await;

    // Hold Power down while sideload is running, then release after `SideloadDone` restores the
    // main menu at "Reboot system now".
    env.set_pressed_buttons(vec![finput::ConsumerControlButton::Power]).await;

    mount_responder.send(Err(zx::Status::INTERNAL.into_raw())).unwrap();
    let () = update_future.await.unwrap();
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;

    env.set_pressed_buttons(vec![]).await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // A full Power press on the restored menu still selects "Reboot system now".
    env.press_button(finput::ConsumerControlButton::Power).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_sideload_auto_reboot() {
    let mut env = TestEnvBuilder::new().recovery_args("--sideload_auto_reboot\n").build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    // This returns after update has finished, but the update is expected to fail, because the test
    // doesn't provide all the dependencies needed for a successful update.
    let () = env.updater_proxy().update("https://fuchsia.com/ota_manifest").await.unwrap();
    assert_eq!(env.mount_called(), 1);

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_update_rejected_outside_sideload() {
    let env = TestEnvBuilder::new().build().await;

    let err = env
        .updater_proxy()
        .update("https://fuchsia.com/ota_manifest")
        .await
        .expect_err("update outside sideload should be rejected");
    assert!(err.is_closed(), "unexpected error: {err:?}");
    assert_eq!(env.mount_called(), 0);
}

#[fuchsia::test]
async fn test_sideload_from_menu() {
    let mut env = TestEnvBuilder::new().build().await;

    // Move down past "Apply update from ADB" and back up to select it from the main menu.
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    let () = env.updater_proxy().update("https://fuchsia.com/ota_manifest").await.unwrap();
    assert_eq!(env.mount_called(), 1);
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // `SideloadDone` returns directly to the main menu with cursor still on
    // "Apply update from ADB" (index 3); move up three times to "Reboot system now" (index 0).
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

async fn fast_forward_fake_clock(fake_clock: &ftesting::FakeClockControlProxy) {
    fake_clock.pause().await.expect("pause fake clock");
    fake_clock
        .resume_with_increments(
            zx::MonotonicDuration::from_millis(1).into_nanos(),
            &ftesting::Increment::Determined(zx::MonotonicDuration::from_seconds(10).into_nanos()),
        )
        .await
        .expect("resume_with_increments fidl")
        .expect("resume_with_increments");
}

#[fuchsia::test]
async fn test_sideload_timeout() {
    let mut env =
        TestEnvBuilder::new().recovery_args("--sideload\n").use_fake_clock().build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);
    let fake_clock = env.fake_clock_control();
    fake_clock.pause().await.expect("pause fake clock");
    env.flush_recovery_executor().await;

    fake_clock
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_minutes(4).into_nanos(),
        ))
        .await
        .expect("advance fidl")
        .expect("advance 4 minutes");
    env.flush_recovery_executor().await;
    assert!(env.adb_event_receiver.try_recv().is_err());

    fast_forward_fake_clock(&fake_clock).await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    fake_clock.pause().await.expect("pause fake clock");
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    let err = env
        .updater_proxy()
        .update("https://fuchsia.com/ota_manifest")
        .await
        .expect_err("update after sideload timeout should be rejected");
    assert!(err.is_closed(), "unexpected error: {err:?}");
    assert_eq!(env.mount_called(), 0);
    env.realm.destroy().await.unwrap();
    assert!(env.reboot_receiver.try_recv().is_err());
}

#[fuchsia::test]
async fn test_sideload_auto_reboot_timeout() {
    let mut env = TestEnvBuilder::new()
        .recovery_args("--sideload_auto_reboot\n")
        .use_fake_clock()
        .build()
        .await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    let fake_clock = env.fake_clock_control();
    fast_forward_fake_clock(&fake_clock).await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
    assert_eq!(env.mount_called(), 0);
}

#[fuchsia::test]
async fn test_sideload_timeout_from_menu() {
    let mut env = TestEnvBuilder::new().use_fake_clock().build().await;

    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    let fake_clock = env.fake_clock_control();
    fast_forward_fake_clock(&fake_clock).await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    fake_clock.pause().await.expect("pause fake clock");
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    assert_eq!(env.mount_called(), 0);
    assert!(env.reboot_receiver.try_recv().is_err());

    // `SideloadDone` returns directly to the main menu with cursor still on
    // "Apply update from ADB" (index 3); move up three times to "Reboot system now" (index 0).
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_power_button_reboot_during_sideload() {
    let mut env = TestEnvBuilder::new().recovery_args("--sideload\n").build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    for _ in 0..CONSECUTIVE_POWER_KEYS_FOR_REBOOT {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
    let err = env
        .updater_proxy()
        .update("https://fuchsia.com/ota_manifest")
        .await
        .expect_err("update after power-button reboot should be rejected");
    assert!(err.is_closed(), "unexpected error: {err:?}");
    assert_eq!(env.mount_called(), 0);
}

#[fuchsia::test]
async fn test_power_button_count_resets_on_other_button() {
    let mut env =
        TestEnvBuilder::new().recovery_args("--sideload\n").use_fake_clock().build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    for _ in 0..(CONSECUTIVE_POWER_KEYS_FOR_REBOOT - 1) {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    for _ in 0..(CONSECUTIVE_POWER_KEYS_FOR_REBOOT - 1) {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }

    // Time out the sideload wait to prove the sideload task was not cancelled by a premature
    // reboot. `SideloadDone` returns directly to the main menu; navigate to Sideload, reset the
    // power-key count with VolumeDown, and verify 7 consecutive Power presses do reboot.
    let fake_clock = env.fake_clock_control();
    fast_forward_fake_clock(&fake_clock).await;
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    fake_clock.pause().await.expect("pause fake clock");
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    for _ in 0..CONSECUTIVE_POWER_KEYS_FOR_REBOOT {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    env.flush_recovery_executor().await;
    env.realm.destroy().await.unwrap();
    assert!(env.reboot_receiver.try_recv().is_err());
}

#[fuchsia::test]
async fn test_power_button_count_resets_on_touch() {
    let mut env = TestEnvBuilder::new()
        .recovery_args("--sideload\n")
        .use_fake_clock()
        .touch_screen_enabled()
        .build()
        .await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    for _ in 0..(CONSECUTIVE_POWER_KEYS_FOR_REBOOT - 1) {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }
    env.swipe_down().await;
    for _ in 0..(CONSECUTIVE_POWER_KEYS_FOR_REBOOT - 1) {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }

    // Time out the sideload wait to prove the sideload task was not cancelled by a premature
    // reboot.
    let fake_clock = env.fake_clock_control();
    fast_forward_fake_clock(&fake_clock).await;
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    fake_clock.pause().await.expect("pause fake clock");
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    env.realm.destroy().await.unwrap();
    assert!(env.reboot_receiver.try_recv().is_err());
}

#[fuchsia::test]
async fn test_power_button_reboot_during_wipe_data() {
    let mut env = TestEnvBuilder::new().recovery_args("--wipe_data\n").build().await;

    let _reset_request = env.wait_for_factory_reset_request().await;

    for _ in 0..CONSECUTIVE_POWER_KEYS_FOR_REBOOT {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_power_button_ignored_during_sideload_update() {
    let mut env =
        TestEnvBuilder::new().recovery_args("--sideload\n").hold_blob_mount().build().await;

    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    let update_future = env.updater_proxy().update("https://fuchsia.com/ota_manifest");
    let mount_responder = env.wait_for_blob_mount_request().await;

    for _ in 0..(CONSECUTIVE_POWER_KEYS_FOR_REBOOT + 1) {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }

    mount_responder.send(Err(zx::Status::INTERNAL.into_raw())).unwrap();
    let () = update_future.await.unwrap();
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Recovery);
    env.wait_for_adb_state_controller_closed().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // Re-enter Sideload directly from the restored main menu, reset with VolumeDown, and verify
    // power-key reboot works again and only one reboot was ever sent.
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    assert_eq!(env.wait_for_adb_system_type().await, fadb::SystemType::Sideload);

    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    for _ in 0..CONSECUTIVE_POWER_KEYS_FOR_REBOOT {
        env.press_button(finput::ConsumerControlButton::Power).await;
    }
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    env.flush_recovery_executor().await;
    env.realm.destroy().await.unwrap();
    assert!(env.reboot_receiver.try_recv().is_err());
}

#[fuchsia::test]
async fn test_fastboot_from_bcb_and_return_to_recovery() {
    let mut env = TestEnvBuilder::new().recovery_args("recovery\n--fastboot\n").build().await;

    assert_eq!(env.wait_for_usb_event().await, UsbPeripheralEvent::ClearFunctions);
    assert_eq!(
        env.wait_for_usb_event().await,
        UsbPeripheralEvent::SetConfiguration(vec![vec![
            CDC_FUNCTION_DESCRIPTOR,
            FASTBOOT_FUNCTION_DESCRIPTOR,
            VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
        ]])
    );

    // Select "Enter recovery" (index 1 in FASTBOOT_MENU) to return to the recovery main menu.
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    assert_eq!(env.wait_for_usb_event().await, UsbPeripheralEvent::ClearFunctions);
    assert_eq!(
        env.wait_for_usb_event().await,
        UsbPeripheralEvent::SetConfiguration(vec![vec![
            CDC_FUNCTION_DESCRIPTOR,
            ADB_FUNCTION_DESCRIPTOR,
            VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
        ]])
    );
}

#[fuchsia::test]
async fn test_enter_fastboot_from_menu() {
    let mut env = TestEnvBuilder::new().build().await;

    // Select "Enter fastboot" (index 2 in MAIN_MENU).
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    assert_eq!(env.wait_for_usb_event().await, UsbPeripheralEvent::ClearFunctions);
    assert_eq!(
        env.wait_for_usb_event().await,
        UsbPeripheralEvent::SetConfiguration(vec![vec![
            CDC_FUNCTION_DESCRIPTOR,
            FASTBOOT_FUNCTION_DESCRIPTOR,
            VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
        ]])
    );

    // Select "Reboot to bootloader" (index 2 in FASTBOOT_MENU) to verify FASTBOOT_MENU is active.
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::RebootToBootloader));
}

#[fuchsia::test]
async fn test_unconfigured_usb_configures_standalone_adb() {
    let mut env = TestEnvBuilder::new().unconfigured_usb().build().await;

    assert_eq!(env.wait_for_usb_event().await, UsbPeripheralEvent::ClearFunctions);
    assert_eq!(
        env.wait_for_usb_event().await,
        UsbPeripheralEvent::SetConfiguration(vec![vec![ADB_FUNCTION_DESCRIPTOR]])
    );
}

#[fuchsia::test]
async fn test_touch_menu_navigation() {
    let mut env = TestEnvBuilder::new().touch_screen_enabled().build().await;

    // Swipe down twice from "Reboot system now" (index 0) to "Enter fastboot" (index 2),
    // swipe up once to "Reboot to bootloader" (index 1), then swipe horizontally to select.
    env.swipe_down().await;
    env.swipe_down().await;
    env.swipe_up().await;
    env.swipe_right().await;

    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::RebootToBootloader));
}

#[fuchsia::test]
async fn test_touch_ignored_when_disabled() {
    let mut env = TestEnvBuilder::new().build().await;

    // Swipes should neither move the selection off "Reboot system now" nor select it.
    env.swipe_down().await;
    env.swipe_right().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    env.press_button(finput::ConsumerControlButton::Power).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
}

fn make_log_entry(index: usize) -> Data<Logs> {
    LogsDataBuilder::new(BuilderArgs {
        timestamp: zx::BootInstant::from_nanos((index as i64 + 1) * 1_000_000_000),
        component_url: Some("fuchsia-pkg://fuchsia.com/test#meta/test.cm".into()),
        moniker: "core/system_recovery".try_into().unwrap(),
        severity: Severity::Info,
    })
    .set_message(format!("recovery log entry {index}"))
    .build()
}

#[fuchsia::test]
async fn test_view_recovery_logs() {
    let logs = (0..50).map(make_log_entry).collect();
    let mut env = TestEnvBuilder::new().archive_logs(logs).build().await;

    // Navigate from "Reboot system now" (index 0) to "View recovery logs" (index 5) and select it.
    for _ in 0..5 {
        env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    }
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.wait_for_archive_snapshot().await;
    env.flush_recovery_executor().await;

    // Volume buttons scroll up from the bottom and back down without exiting to the main menu.
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeUp).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // Power dismisses the log view back to the main menu with cursor still on
    // "View recovery logs", so an accidental extra Power press re-opens the viewer instead of
    // rebooting.
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    env.press_button(finput::ConsumerControlButton::Power).await;
    env.wait_for_archive_snapshot().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // Dismiss again, wrap from "View recovery logs" (index 5) to "Reboot system now" (index 0),
    // and select it.
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_view_recovery_logs_empty() {
    let mut env = TestEnvBuilder::new().build().await;

    for _ in 0..5 {
        env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    }
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.wait_for_archive_snapshot().await;
    env.flush_recovery_executor().await;

    // Dismiss back to "View recovery logs", then wrap to "Reboot system now".
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
}

#[fuchsia::test]
async fn test_view_recovery_logs_touch_swipe() {
    let logs = (0..50).map(make_log_entry).collect();
    let mut env = TestEnvBuilder::new().archive_logs(logs).touch_screen_enabled().build().await;

    for _ in 0..5 {
        env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    }
    env.press_button(finput::ConsumerControlButton::Power).await;
    env.wait_for_archive_snapshot().await;
    env.flush_recovery_executor().await;

    // Swipe vertically to scroll without leaving the log view.
    env.swipe_down().await;
    env.swipe_down().await;
    env.swipe_up().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    // Swipe horizontally to return to the main menu at "View recovery logs", then wrap to
    // "Reboot system now".
    env.swipe_right().await;
    env.flush_recovery_executor().await;
    assert!(env.reboot_receiver.try_recv().is_err());

    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::VolumeDown).await;
    env.press_button(finput::ConsumerControlButton::Power).await;
    let reboot_options = env.wait_for_reboot().await;
    assert_eq!(reboot_options.action, Some(ShutdownAction::Reboot));
    assert_eq!(reboot_options.reasons, Some(vec![ShutdownReason::DeveloperRequest]));
}

#[fuchsia::test]
async fn test_pre_recovery_blocks_bcb_until_exit() {
    let (connected_sender, connected_receiver) = oneshot::channel();
    let (release_sender, release_receiver) = oneshot::channel();
    let mut env = TestEnvBuilder::new()
        .recovery_args("--wipe_data\n")
        .pre_recovery_gate(connected_sender, release_receiver)
        .build()
        .await;

    connected_receiver.await.expect("system_recovery should connect to pre_recovery binder");
    env.assert_no_misc_block_connection(
        "/block/misc should not be accessed while pre_recovery is running",
    )
    .await;
    assert!(
        env.factory_reset_receiver.try_recv().is_err(),
        "factory reset should not start while pre_recovery is running"
    );

    release_sender.send(()).expect("release pre_recovery binder");

    env.misc_block_connected_receiver
        .next()
        .await
        .expect("system_recovery should access /block/misc after pre_recovery exits");
    let FactoryResetRequest::Reset { responder } = env.wait_for_factory_reset_request().await;
    responder.send(zx::sys::ZX_OK).unwrap();
}

#[fuchsia::test]
async fn test_pre_recovery_timeout_unblocks_recovery() {
    let (connected_sender, connected_receiver) = oneshot::channel();
    let (_release_sender, release_receiver) = oneshot::channel();
    let mut env = TestEnvBuilder::new()
        .recovery_args("--wipe_data\n")
        .use_fake_clock()
        .pre_recovery_gate(connected_sender, release_receiver)
        .build()
        .await;

    connected_receiver.await.expect("system_recovery should connect to pre_recovery binder");
    let fake_clock = env.fake_clock_control();
    fake_clock.pause().await.expect("pause fake clock");

    fake_clock
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_minutes(9).into_nanos(),
        ))
        .await
        .expect("advance fidl")
        .expect("advance 9 minutes");
    env.assert_no_misc_block_connection(
        "/block/misc should still wait before 10-minute pre_recovery timeout",
    )
    .await;
    assert!(
        env.factory_reset_receiver.try_recv().is_err(),
        "factory reset should still wait before 10-minute pre_recovery timeout"
    );

    fast_forward_fake_clock(&fake_clock).await;

    env.misc_block_connected_receiver
        .next()
        .await
        .expect("system_recovery should access /block/misc after pre_recovery timeout");
    let FactoryResetRequest::Reset { responder } = env.wait_for_factory_reset_request().await;
    responder.send(zx::sys::ZX_OK).unwrap();
}
