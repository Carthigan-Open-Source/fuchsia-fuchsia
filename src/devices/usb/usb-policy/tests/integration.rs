// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use diagnostics_assertions::{AnyProperty, assert_data_tree};
use diagnostics_reader::{ArchiveReader, DiagnosticsHierarchy};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_hardware_usb_connector as fconnector;
use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fidl_fuchsia_usb_policy as usb_policy;
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::{
    Capability, ChildOptions, LocalComponentHandles, RealmBuilder, Ref, Route,
};
use futures::StreamExt;
use futures::channel::mpsc as fmpsc;

enum IncomingRequest {
    Controller(fpolicy::ControllerRequestStream),
    RoleWatcher(fpolicy::RoleWatcherRequestStream),
}

enum MockRoleCommand {
    Send(fconnector::DataRole),
    Close,
}

struct MockRoleScript {
    cmd_rx: fmpsc::UnboundedReceiver<MockRoleCommand>,
    step_tx: fmpsc::UnboundedSender<()>,
}

/// Handle a stream of `ControllerRequest`s for the mock USB policy service.
///
/// If `rx_opt` is `Some`, it will block responding to the first `WatchDeviceState`
/// until the receiver receives a signal. If `rx_opt` is `None`, it responds immediately.
async fn handle_controller_stream_generic(
    mut stream: fpolicy::ControllerRequestStream,
    rx_opt: Option<
        std::sync::Arc<std::sync::Mutex<Option<futures::channel::oneshot::Receiver<()>>>>,
    >,
) -> Result<(), Error> {
    let mut state_changed = true;
    while let Some(request) = stream.next().await {
        match request {
            Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }) => {
                if state_changed {
                    if let Some(ref rx) = rx_opt {
                        let rx_lock = rx.lock().unwrap().take();
                        if let Some(r) = rx_lock {
                            let _ = r.await;
                        }
                    }
                    let update = fpolicy::DeviceStateUpdate {
                        state: Some(fpolicy::DeviceState::Configured),
                        address: Some(42),
                        ..Default::default()
                    };
                    let _ = responder.send(Ok(&update));
                    state_changed = false;
                } else {
                    let () = std::future::pending().await;
                }
            }
            Ok(fpolicy::ControllerRequest::_UnknownMethod { .. }) => todo!(),
            Err(_) => break, // Client disconnected
        }
    }
    Ok(())
}

/// Runs a generic mock service server for testing `usb-policy`.
///
/// Dispatches incoming requests to `handle_controller_stream_generic`, and optionally exposes
/// `fuchsia.hardware.usb.policy.RoleService` when `role_script` is provided.
async fn mock_service_server_generic(
    handles: LocalComponentHandles,
    rx_opt: Option<
        std::sync::Arc<std::sync::Mutex<Option<futures::channel::oneshot::Receiver<()>>>>,
    >,
    role_script: Option<std::sync::Arc<std::sync::Mutex<Option<MockRoleScript>>>>,
) -> Result<(), Error> {
    let mut fs = ServiceFs::new();

    let mut svc_dir = fs.dir("svc");
    svc_dir.add_fidl_service_instance("default", |req: fpolicy::ServiceRequest| match req {
        fpolicy::ServiceRequest::Controller(stream) => IncomingRequest::Controller(stream),
    });
    if role_script.is_some() {
        svc_dir.add_fidl_service_instance(
            "default",
            |req: fpolicy::RoleServiceRequest| match req {
                fpolicy::RoleServiceRequest::Watcher(stream) => {
                    IncomingRequest::RoleWatcher(stream)
                }
            },
        );
    }

    fs.serve_connection(handles.outgoing_dir)?;
    fs.for_each_concurrent(None, |req| {
        let rx_clone = rx_opt.clone();
        let script_opt = role_script.clone();
        async move {
            match req {
                IncomingRequest::Controller(stream) => {
                    let _ = handle_controller_stream_generic(stream, rx_clone).await;
                }
                IncomingRequest::RoleWatcher(mut stream) => {
                    let Some(mut script) = script_opt.and_then(|cell| cell.lock().unwrap().take())
                    else {
                        // Subsequent watcher reconnects after Close stay parked without changing
                        // current_role or triggering error logs.
                        while let Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                            responder: _parked,
                        })) = stream.next().await
                        {
                            let () = std::future::pending().await;
                        }
                        return;
                    };
                    let mut parked = match stream.next().await {
                        Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                            let _ = responder.send(Ok(&fpolicy::RoleUpdate {
                                data_role: Some(fconnector::DataRole::Host),
                                ..Default::default()
                            }));
                            match stream.next().await {
                                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                                    let _ = script.step_tx.unbounded_send(());
                                    responder
                                }
                                _ => return,
                            }
                        }
                        _ => return,
                    };
                    while let Some(cmd) = script.cmd_rx.next().await {
                        match cmd {
                            MockRoleCommand::Send(role) => {
                                let _ = parked.send(Ok(&fpolicy::RoleUpdate {
                                    data_role: Some(role),
                                    ..Default::default()
                                }));
                                parked = match stream.next().await {
                                    Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                                        responder,
                                    })) => {
                                        let _ = script.step_tx.unbounded_send(());
                                        responder
                                    }
                                    _ => return,
                                };
                            }
                            MockRoleCommand::Close => {
                                drop(parked);
                                break;
                            }
                        }
                    }
                }
            }
        }
    })
    .await;
    Ok(())
}

/// Add standard capability routes between `mock_service`, `policy`, and the test parent.
///
/// Routes:
/// - `fuchsia.hardware.usb.policy.Service` from `mock_service` to `policy`
/// - `fuchsia.logger.LogSink` from parent to both
/// - `diagnostics` dictionary from parent to `policy`
/// - `fuchsia.usb.policy.Health` and `fuchsia.usb.policy.PolicyProvider` from `policy` to parent
async fn add_standard_routes(builder: &RealmBuilder) -> Result<(), Error> {
    builder
        .add_route(
            Route::new()
                .capability(Capability::service_by_name("fuchsia.hardware.usb.policy.Service"))
                .from(Ref::child("mock_service"))
                .to(Ref::child("policy")),
        )
        .await?;

    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.logger.LogSink"))
                .from(Ref::parent())
                .to(Ref::child("mock_service"))
                .to(Ref::child("policy")),
        )
        .await?;

    builder
        .add_route(
            Route::new()
                .capability(Capability::dictionary("diagnostics"))
                .from(Ref::parent())
                .to(Ref::child("policy")),
        )
        .await?;

    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.usb.policy.Health"))
                .capability(Capability::protocol_by_name("fuchsia.usb.policy.PolicyProvider"))
                .from(Ref::child("policy"))
                .to(Ref::parent()),
        )
        .await?;

    Ok(())
}

async fn read_policy_inspect(child_name: &str) -> Result<DiagnosticsHierarchy, Error> {
    ArchiveReader::inspect()
        .add_selector(format!("realm_builder\\:{child_name}/policy:root"))
        .snapshot()
        .await?
        .into_iter()
        .next()
        .and_then(|entry| entry.payload)
        .ok_or_else(|| format_err!("expected inspect payload for usb-policy"))
}

#[fuchsia::test]
async fn test_usb_policy() -> Result<(), Error> {
    let builder = RealmBuilder::new().await?;

    builder
        .add_local_child(
            "mock_service",
            move |handles| Box::pin(mock_service_server_generic(handles, None, None)),
            ChildOptions::new(),
        )
        .await?;

    builder.add_child("policy", "#meta/usb-policy.cm", ChildOptions::new()).await?;

    add_standard_routes(&builder).await?;

    let instance = builder.build().await?;

    let (provider_proxy, server_end) = create_proxy::<usb_policy::PolicyProviderMarker>();
    instance.root.connect_request_to_named_protocol_at_exposed_dir(
        "fuchsia.usb.policy.PolicyProvider",
        server_end.into_channel(),
    )?;
    let mut update =
        provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    while update.state != Some(fpolicy::DeviceState::Configured) {
        update = provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    }
    assert_eq!(update.state, Some(fpolicy::DeviceState::Configured));
    assert_eq!(update.address, Some(42));

    let health_proxy: usb_policy::HealthProxy =
        instance.root.connect_to_protocol_at_exposed_dir()?;
    let report = health_proxy.get_report().await?.expect("Failed to get report");
    let peripheral = report
        .controllers
        .as_deref()
        .and_then(|controllers| {
            controllers.iter().find_map(|c| match c.details.as_ref() {
                Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                _ => None,
            })
        })
        .expect("expected peripheral controller health");
    assert_eq!(peripheral.state, Some(fpolicy::DeviceState::Configured));
    assert_eq!(peripheral.address, Some(42));

    let data = read_policy_inspect(instance.root.child_name()).await?;
    assert_data_tree!(data, root: contains {
        policy_state: contains {
            current_role: "Unavailable",
            role_transition_counts: {
                none: 0u64,
                device: 0u64,
                host: 0u64,
                unknown: 0u64,
            },
        },
    });
    assert!(data.get_child_by_path(&["policy_state", "role_history"]).is_none());

    Ok(())
}

#[fuchsia::test]
async fn test_usb_policy_delayed() -> Result<(), Error> {
    let (tx, rx) = futures::channel::oneshot::channel::<()>();
    let rx_opt = std::sync::Arc::new(std::sync::Mutex::new(Some(rx)));

    let builder = RealmBuilder::new().await?;

    builder
        .add_local_child(
            "mock_service",
            move |handles| {
                let rx_clone = rx_opt.clone();
                Box::pin(mock_service_server_generic(handles, Some(rx_clone), None))
            },
            ChildOptions::new(),
        )
        .await?;

    builder.add_child("policy", "#meta/usb-policy.cm", ChildOptions::new()).await?;

    add_standard_routes(&builder).await?;

    let instance = builder.build().await?;

    // Verify Health is initially None (unblocked startup)
    let health_proxy: usb_policy::HealthProxy =
        instance.root.connect_to_protocol_at_exposed_dir()?;
    let report = health_proxy.get_report().await?.expect("Failed to get report");
    let initial_state = report.controllers.as_deref().and_then(|controllers| {
        controllers.iter().find_map(|c| match c.details.as_ref() {
            Some(usb_policy::ControllerDetails::Peripheral(p)) => p.state,
            _ => None,
        })
    });
    assert!(matches!(initial_state, None | Some(fpolicy::DeviceState::NotAttached)));

    // Unblock mock service
    let _ = tx.send(());

    // Wait for PolicyProvider to become ready using watch (blocks until driver answers)
    let (provider_proxy, server_end) = create_proxy::<usb_policy::PolicyProviderMarker>();
    instance.root.connect_request_to_named_protocol_at_exposed_dir(
        "fuchsia.usb.policy.PolicyProvider",
        server_end.into_channel(),
    )?;
    let mut update =
        provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    while update.state != Some(fpolicy::DeviceState::Configured) {
        update = provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    }
    assert_eq!(update.state, Some(fpolicy::DeviceState::Configured));

    // Verify Health is now ready
    let report = health_proxy.get_report().await?.expect("Failed to get report");
    let ready_state = report.controllers.as_deref().and_then(|controllers| {
        controllers.iter().find_map(|c| match c.details.as_ref() {
            Some(usb_policy::ControllerDetails::Peripheral(p)) => p.state,
            _ => None,
        })
    });
    assert_eq!(ready_state, Some(fpolicy::DeviceState::Configured));

    Ok(())
}

#[fuchsia::test]
async fn test_usb_policy_watches_role_service() -> Result<(), Error> {
    let (cmd_tx, cmd_rx) = fmpsc::unbounded::<MockRoleCommand>();
    let (step_tx, mut step_rx) = fmpsc::unbounded::<()>();
    let role_script =
        std::sync::Arc::new(std::sync::Mutex::new(Some(MockRoleScript { cmd_rx, step_tx })));

    let builder = RealmBuilder::new().await?;
    builder
        .add_local_child(
            "mock_service",
            move |handles| {
                let script = role_script.clone();
                Box::pin(mock_service_server_generic(handles, None, Some(script)))
            },
            ChildOptions::new(),
        )
        .await?;

    builder.add_child("policy", "#meta/usb-policy.cm", ChildOptions::new().eager()).await?;
    add_standard_routes(&builder).await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::service_by_name("fuchsia.hardware.usb.policy.RoleService"))
                .from(Ref::child("mock_service"))
                .to(Ref::child("policy")),
        )
        .await?;

    let instance = builder.build().await?;
    let child_name = instance.root.child_name();

    step_rx.next().await.ok_or_else(|| format_err!("expected initial Host role observation"))?;
    let data = read_policy_inspect(child_name).await?;
    assert_data_tree!(data, root: contains {
        policy_state: contains {
            current_role: "Host",
            role_transition_counts: {
                none: 0u64,
                device: 0u64,
                host: 1u64,
                unknown: 0u64,
            },
            role_history: {
                "0": {
                    "@time": AnyProperty,
                    role: "Host",
                },
            },
        },
    });

    let health_proxy: usb_policy::HealthProxy =
        instance.root.connect_to_protocol_at_exposed_dir()?;
    let report = health_proxy
        .get_report()
        .await?
        .map_err(|status| anyhow::anyhow!("get_report failed: {status}"))?;
    assert_eq!(
        report,
        usb_policy::HealthReport {
            ports: Some(vec![usb_policy::PortHealth {
                cable_status: Some(usb_policy::CableStatus::Connected),
                data_role: Some(fconnector::DataRole::Host),
                ..Default::default()
            }]),
            ..Default::default()
        }
    );

    // Send a second role transition and verify both counts and role_history update.
    cmd_tx.unbounded_send(MockRoleCommand::Send(fconnector::DataRole::Device))?;
    step_rx.next().await.ok_or_else(|| format_err!("expected Device role observation"))?;
    let data = read_policy_inspect(child_name).await?;
    assert_data_tree!(data, root: contains {
        policy_state: contains {
            current_role: "Device",
            role_transition_counts: {
                none: 0u64,
                device: 1u64,
                host: 1u64,
                unknown: 0u64,
            },
            role_history: {
                "0": {
                    "@time": AnyProperty,
                    role: "Host",
                },
                "1": {
                    "@time": AnyProperty,
                    role: "Device",
                },
            },
        },
    });

    // Wait for controller discovery so Device health assertions observe Configured(42).
    let (provider_proxy, server_end) = create_proxy::<usb_policy::PolicyProviderMarker>();
    instance.root.connect_request_to_named_protocol_at_exposed_dir(
        "fuchsia.usb.policy.PolicyProvider",
        server_end.into_channel(),
    )?;
    let mut update =
        provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    while update.state != Some(fpolicy::DeviceState::Configured) {
        update = provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    }

    let report = health_proxy
        .get_report()
        .await?
        .map_err(|status| anyhow::anyhow!("get_report failed: {status}"))?;
    let port = report
        .ports
        .as_deref()
        .and_then(|ports| ports.first())
        .ok_or_else(|| format_err!("expected port health"))?;
    let controllers = report.controllers.as_deref().unwrap_or(&[]);
    assert_eq!(controllers.len(), 1);
    let peripheral = match controllers[0].details.as_ref() {
        Some(usb_policy::ControllerDetails::Peripheral(p)) => p,
        other => return Err(format_err!("expected peripheral controller health, got {other:?}")),
    };
    assert_eq!(peripheral.state, Some(fpolicy::DeviceState::Configured));
    assert_eq!(peripheral.address, Some(42));
    assert_eq!(port.cable_status, Some(usb_policy::CableStatus::Connected));
    assert_eq!(port.data_role, Some(fconnector::DataRole::Device));

    // Close the RoleWatcher stream and poll until current_role transitions back to Unavailable
    // while role_history and role_transition_counts remain intact.
    cmd_tx.unbounded_send(MockRoleCommand::Close)?;
    let data = loop {
        let snapshot = read_policy_inspect(child_name).await?;
        let current_role = snapshot
            .get_property_by_path(&["policy_state", "current_role"])
            .and_then(|prop| prop.string());
        if current_role == Some("Unavailable") {
            break snapshot;
        }
        fuchsia_async::Timer::new(zx::MonotonicDuration::from_millis(20)).await;
    };
    assert_data_tree!(data, root: contains {
        policy_state: contains {
            current_role: "Unavailable",
            role_transition_counts: {
                none: 0u64,
                device: 1u64,
                host: 1u64,
                unknown: 0u64,
            },
            role_history: {
                "0": {
                    "@time": AnyProperty,
                    role: "Host",
                },
                "1": {
                    "@time": AnyProperty,
                    role: "Device",
                },
            },
        },
    });

    let report = health_proxy
        .get_report()
        .await?
        .map_err(|status| anyhow::anyhow!("get_report failed: {status}"))?;
    let port = report
        .ports
        .as_deref()
        .and_then(|ports| ports.first())
        .ok_or_else(|| format_err!("expected port health"))?;
    assert_eq!(port.data_role, None);
    let peripheral = report
        .controllers
        .as_deref()
        .and_then(|controllers| {
            controllers.iter().find_map(|c| match c.details.as_ref() {
                Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                _ => None,
            })
        })
        .ok_or_else(|| format_err!("expected peripheral controller health"))?;
    assert_eq!(peripheral.state, Some(fpolicy::DeviceState::Configured));
    assert_eq!(peripheral.address, Some(42));
    Ok(())
}

#[fuchsia::test]
async fn test_multi_port_role_service_discovery_and_health_report() -> Result<(), Error> {
    let builder = RealmBuilder::new().await?;
    let policy =
        builder.add_child("policy", "#meta/usb-policy.cm", ChildOptions::new().eager()).await?;

    let (ready_tx, mut ready_rx) = fmpsc::unbounded::<&'static str>();
    let mock_service = builder
        .add_local_child(
            "mock_multi_port_service",
            move |handles: LocalComponentHandles| {
                let ready_tx = ready_tx.clone();
                Box::pin(async move {
                    enum MultiReq {
                        Controller(fpolicy::ControllerRequestStream),
                        Role(
                            &'static str,
                            fconnector::DataRole,
                            bool,
                            fpolicy::RoleWatcherRequestStream,
                        ),
                    }
                    let mut multi_fs = ServiceFs::new();
                    let mut multi_svc = multi_fs.dir("svc");
                    multi_svc.add_fidl_service_instance(
                        "default",
                        |req: fpolicy::ServiceRequest| match req {
                            fpolicy::ServiceRequest::Controller(stream) => {
                                MultiReq::Controller(stream)
                            }
                        },
                    );
                    multi_svc.add_fidl_service_instance(
                        "port_usbc",
                        |req: fpolicy::RoleServiceRequest| match req {
                            fpolicy::RoleServiceRequest::Watcher(stream) => {
                                MultiReq::Role("usb-c", fconnector::DataRole::Device, false, stream)
                            }
                        },
                    );
                    multi_svc.add_fidl_service_instance(
                        "port_usba",
                        |req: fpolicy::RoleServiceRequest| match req {
                            fpolicy::RoleServiceRequest::Watcher(stream) => {
                                MultiReq::Role("usb-a", fconnector::DataRole::Host, true, stream)
                            }
                        },
                    );
                    multi_fs.serve_connection(handles.outgoing_dir)?;
                    multi_fs
                        .for_each_concurrent(None, |req| {
                            let ready_tx = ready_tx.clone();
                            async move {
                                match req {
                                    MultiReq::Controller(stream) => {
                                        let _ =
                                            handle_controller_stream_generic(stream, None).await;
                                    }
                                    MultiReq::Role(port_id, role, fixed_role, mut stream) => {
                                        let mut sent = false;
                                        while let Some(Ok(
                                            fpolicy::RoleWatcherRequest::WatchRole { responder },
                                        )) = stream.next().await
                                        {
                                            if !sent {
                                                let _ = responder.send(Ok(&fpolicy::RoleUpdate {
                                                    data_role: Some(role),
                                                    port_id: Some(port_id.to_string()),
                                                    fixed_role: Some(fixed_role),
                                                    ..Default::default()
                                                }));
                                                sent = true;
                                            } else {
                                                // Second WatchRole confirms usb-policy processed
                                                // the initial update and parked its next get.
                                                let _ = ready_tx.unbounded_send(port_id);
                                                let _parked = responder;
                                                let () = std::future::pending().await;
                                            }
                                        }
                                    }
                                }
                            }
                        })
                        .await;
                    Ok(())
                })
            },
            ChildOptions::new(),
        )
        .await?;

    builder
        .add_route(
            Route::new()
                .capability(Capability::service_by_name("fuchsia.hardware.usb.policy.Service"))
                .capability(Capability::service_by_name("fuchsia.hardware.usb.policy.RoleService"))
                .from(&mock_service)
                .to(&policy),
        )
        .await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.logger.LogSink"))
                .capability(Capability::dictionary("diagnostics"))
                .from(Ref::parent())
                .to(&policy),
        )
        .await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol_by_name("fuchsia.usb.policy.Health"))
                .capability(Capability::protocol_by_name("fuchsia.usb.policy.PolicyProvider"))
                .from(&policy)
                .to(Ref::parent()),
        )
        .await?;

    let instance = builder.build().await?;
    let child_name = instance.root.child_name();

    // Wait deterministically until both RoleWatchers have observed their initial updates and
    // issued their follow-up hanging get.
    let mut seen = std::collections::BTreeSet::new();
    while seen.len() < 2 {
        let port = ready_rx
            .next()
            .await
            .ok_or_else(|| format_err!("mock multi-port RoleService closed early"))?;
        seen.insert(port);
    }

    // Also wait until controller Configured(42) is observed by usb-policy.
    let (provider_proxy, server_end) = create_proxy::<usb_policy::PolicyProviderMarker>();
    instance.root.connect_request_to_named_protocol_at_exposed_dir(
        "fuchsia.usb.policy.PolicyProvider",
        server_end.into_channel(),
    )?;
    let mut update =
        provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    while update.state != Some(fpolicy::DeviceState::Configured) {
        update = provider_proxy.watch_device_state().await?.expect("Failed to watch device state");
    }

    let data = read_policy_inspect(child_name).await?;
    assert_data_tree!(data, root: contains {
        policy_state: contains {
            current_role: "MultiPort",
            ports: {
                "usb-a": "Host",
                "usb-c": "Device",
            },
        },
    });

    let health_proxy: usb_policy::HealthProxy =
        instance.root.connect_to_protocol_at_exposed_dir()?;
    let report = health_proxy
        .get_report()
        .await?
        .map_err(|status| anyhow::anyhow!("get_report failed: {status}"))?;
    let ports = report.ports.as_deref().ok_or_else(|| format_err!("expected ports"))?;
    assert_eq!(ports.len(), 2);
    assert_eq!(ports[0].id.as_deref(), Some("usb-a"));
    assert_eq!(ports[0].data_role, Some(fconnector::DataRole::Host));
    assert_eq!(ports[0].cable_status, None);
    assert_eq!(ports[1].id.as_deref(), Some("usb-c"));
    assert_eq!(ports[1].data_role, Some(fconnector::DataRole::Device));
    assert_eq!(ports[1].cable_status, Some(usb_policy::CableStatus::Connected));
    assert_eq!(ports[1].active_controller_id.as_deref(), Some("peripheral"));
    let controllers = report.controllers.as_deref().unwrap_or(&[]);
    assert_eq!(controllers.len(), 1);
    assert_eq!(controllers[0].id.as_deref(), Some("peripheral"));
    let peripheral = match controllers[0].details.as_ref() {
        Some(usb_policy::ControllerDetails::Peripheral(p)) => p,
        other => return Err(format_err!("expected peripheral controller, got {other:?}")),
    };
    assert_eq!(peripheral.state, Some(fpolicy::DeviceState::Configured));
    assert_eq!(peripheral.address, Some(42));
    Ok(())
}
