// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake `fuchsia.hardware.power.charger.Service` that serves `Charger` and `Controller`.

use anyhow::Result;
use fidl::endpoints::ServiceMarker as _;
use fidl_fuchsia_hardware_power_charger as fcharger;
use fuchsia_async as fasync;
use fuchsia_component::server as fserver;
use fuchsia_component_test::LocalComponentHandles;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::future::FutureExt as _;
use futures::{StreamExt as _, TryStreamExt as _};
use std::sync::Arc;

/// Default maximum charge current (in microamps) reported by `FakeCharger`.
pub const DEFAULT_CHARGER_MAX_CURRENT_UA: u32 = 3_000_000;
/// Default maximum charge voltage (in microvolts) reported by `FakeCharger`.
pub const DEFAULT_CHARGER_MAX_VOLTAGE_UV: u32 = 4_400_000;

struct FakeChargerInner {
    spec: fcharger::Spec,
    status: fcharger::Status,
    pending_watch: Option<fcharger::ChargerWatchResponder>,
    next_wake_lease: Option<zx::EventPair>,
    last_received_watch_lease_koid: Option<zx::Koid>,
    dirty: bool,
    disconnected: bool,
    disconnect_senders: Vec<oneshot::Sender<()>>,
    instance_tx: mpsc::UnboundedSender<String>,
    instance_rx: Option<mpsc::UnboundedReceiver<String>>,
}

/// Fake implementation of `fuchsia.hardware.power.charger.Service` (`Charger` and `Controller`).
#[derive(Clone)]
pub struct FakeCharger {
    inner: Arc<Mutex<FakeChargerInner>>,
}

impl FakeCharger {
    /// Creates a `FakeCharger` and publishes its `"default"` service instance.
    pub fn new(spec: fcharger::Spec, initial_status: fcharger::Status) -> Self {
        let charger = Self::new_unpublished(spec, initial_status);
        charger.publish_instance("default");
        charger
    }

    /// Creates a `FakeCharger` without publishing a service instance yet.
    fn new_unpublished(spec: fcharger::Spec, initial_status: fcharger::Status) -> Self {
        let (instance_tx, instance_rx) = mpsc::unbounded();
        Self {
            inner: Arc::new(Mutex::new(FakeChargerInner {
                spec,
                status: initial_status,
                pending_watch: None,
                next_wake_lease: None,
                last_received_watch_lease_koid: None,
                dirty: false,
                disconnected: false,
                disconnect_senders: Vec::new(),
                instance_tx,
                instance_rx: Some(instance_rx),
            })),
        }
    }

    /// Creates a `FakeCharger` published as `"default"` and fast-charging from USB.
    pub fn default_usb_charging() -> Self {
        Self::new(
            fcharger::Spec {
                max_charge_current_ua: Some(DEFAULT_CHARGER_MAX_CURRENT_UA),
                max_charge_voltage_uv: Some(DEFAULT_CHARGER_MAX_VOLTAGE_UV),
                model: Some("FakeCharger".to_string()),
                ..Default::default()
            },
            fcharger::Status {
                online: Some(true),
                source_type: Some(fcharger::SourceType::Usb),
                operating_mode: Some(fcharger::OperatingMode::Charging),
                charge_phase: Some(fcharger::ChargePhase::Fast),
                ..Default::default()
            },
        )
    }

    /// Creates an unpublished `FakeCharger` configured to fast-charge from USB.
    pub fn default_usb_charging_unpublished() -> Self {
        Self::new_unpublished(
            fcharger::Spec {
                max_charge_current_ua: Some(DEFAULT_CHARGER_MAX_CURRENT_UA),
                max_charge_voltage_uv: Some(DEFAULT_CHARGER_MAX_VOLTAGE_UV),
                model: Some("FakeCharger".to_string()),
                ..Default::default()
            },
            fcharger::Status {
                online: Some(true),
                source_type: Some(fcharger::SourceType::Usb),
                operating_mode: Some(fcharger::OperatingMode::Charging),
                charge_phase: Some(fcharger::ChargePhase::Fast),
                ..Default::default()
            },
        )
    }

    /// Publishes a charger service instance named `instance_name`.
    pub fn publish_instance(&self, instance_name: &str) {
        let mut inner = self.inner.lock();
        inner.disconnected = false;
        inner.pending_watch = None;
        let _ = inner.instance_tx.unbounded_send(instance_name.to_string());
    }

    /// Updates the charger's status and notifies any pending `Watch` caller.
    pub fn set_status(&self, status: fcharger::Status) {
        self.set_status_with_wake_lease(status, None);
    }

    /// Updates the charger's status with an optional `wake_lease` and notifies any pending `Watch`.
    pub fn set_status_with_wake_lease(
        &self,
        status: fcharger::Status,
        wake_lease: Option<zx::EventPair>,
    ) {
        let mut inner = self.inner.lock();
        inner.status = status;
        inner.next_wake_lease = wake_lease;
        if let Some(responder) = inner.pending_watch.take() {
            inner.dirty = false;
            let lease = inner.next_wake_lease.take();
            let _ = responder.send(Ok((&inner.status, lease)));
        } else {
            inner.dirty = true;
        }
    }

    /// Closes all active `Charger` connections and stops accepting new ones until the next
    /// `publish_instance`.
    pub fn disconnect(&self) {
        let mut inner = self.inner.lock();
        inner.disconnected = true;
        inner.pending_watch = None;
        for sender in inner.disconnect_senders.drain(..) {
            let _ = sender.send(());
        }
    }

    /// Returns the related koid of the wake lease passed to the most recent `Charger.Watch` call.
    pub fn last_received_watch_lease_related_koid(&self) -> Option<zx::Koid> {
        self.inner.lock().last_received_watch_lease_koid
    }
}

/// Serves `charger` as a local component until its outgoing directory closes.
pub(crate) async fn run_fake_charger(
    handles: LocalComponentHandles,
    charger: FakeCharger,
) -> Result<()> {
    let mut fs = fserver::ServiceFs::new();
    let mut tasks = vec![];
    let mut instance_rx =
        charger.inner.lock().instance_rx.take().expect("run_fake_charger called more than once");

    // Ensure the service directory exists in `/svc` so `Service::open(...).watch()` can observe
    // dynamically added instances.
    let _ = fs.dir("svc").dir(fcharger::ServiceMarker::SERVICE_NAME);
    while let Ok(instance_name) = instance_rx.try_recv() {
        fs.dir("svc").add_fidl_service_instance(
            instance_name.as_str(),
            |request: fcharger::ServiceRequest| request,
        );
    }
    fs.serve_connection(handles.outgoing_dir)?;

    enum ChargerFsEvent {
        PublishInstance(String),
        Request(fcharger::ServiceRequest),
        Done,
    }

    loop {
        let event = std::future::poll_fn(|cx| {
            if let std::task::Poll::Ready(Some(instance_name)) = instance_rx.poll_next_unpin(cx) {
                return std::task::Poll::Ready(ChargerFsEvent::PublishInstance(instance_name));
            }
            match fs.poll_next_unpin(cx) {
                std::task::Poll::Ready(Some(req)) => {
                    std::task::Poll::Ready(ChargerFsEvent::Request(req))
                }
                std::task::Poll::Ready(None) => std::task::Poll::Ready(ChargerFsEvent::Done),
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await;

        let request = match event {
            ChargerFsEvent::PublishInstance(instance_name) => {
                fs.dir("svc").add_fidl_service_instance(
                    instance_name.as_str(),
                    |request: fcharger::ServiceRequest| request,
                );
                continue;
            }
            ChargerFsEvent::Request(req) => req,
            ChargerFsEvent::Done => break,
        };

        match request {
            fcharger::ServiceRequest::Charger(mut stream) => {
                let charger = charger.clone();
                let (disconnect_tx, mut disconnect_rx) = oneshot::channel::<()>();
                {
                    let mut inner = charger.inner.lock();
                    if inner.disconnected {
                        continue;
                    }
                    inner.disconnect_senders.push(disconnect_tx);
                }
                tasks.push(fasync::Task::local(async move {
                    let mut first_watch = true;
                    loop {
                        let req = futures::select! {
                            req = stream.try_next().fuse() => req,
                            _ = disconnect_rx => break,
                        };
                        let Some(req) = req.expect("failed to serve Charger") else {
                            break;
                        };
                        match req {
                            fcharger::ChargerRequest::GetSpec { responder } => {
                                let spec = charger.inner.lock().spec.clone();
                                let _ = responder.send(Ok(&spec));
                            }
                            fcharger::ChargerRequest::GetStatus { responder } => {
                                let status = charger.inner.lock().status.clone();
                                let _ = responder.send(Ok(&status));
                            }
                            fcharger::ChargerRequest::ConfigureWatch { options, responder } => {
                                let _ = responder.send(Ok(&options));
                            }
                            fcharger::ChargerRequest::Watch { lease, responder } => {
                                let mut inner = charger.inner.lock();
                                if let Some(lease_token) = lease {
                                    if let Ok(info) = lease_token.basic_info() {
                                        inner.last_received_watch_lease_koid =
                                            Some(info.related_koid);
                                    }
                                }
                                if first_watch || inner.dirty {
                                    first_watch = false;
                                    inner.dirty = false;
                                    let status = inner.status.clone();
                                    let wake_lease = inner.next_wake_lease.take();
                                    let _ = responder.send(Ok((&status, wake_lease)));
                                } else {
                                    inner.pending_watch = Some(responder);
                                }
                            }
                            _ => panic!("Fake Charger: Unimplemented method"),
                        }
                    }
                }));
            }
            fcharger::ServiceRequest::Controller(_stream) => {}
        }
    }
    Ok(())
}
