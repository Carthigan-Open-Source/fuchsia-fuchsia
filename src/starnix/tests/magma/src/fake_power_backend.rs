// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_gpu_magma as fmagma;
use fidl_fuchsia_power_broker as fpbroker;
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::LocalComponentHandles;
use fuchsia_sync::Mutex;
use futures::StreamExt as _;
use futures::channel::oneshot;
use log::info;
use std::sync::Arc;
use zx::Peered as _;

const GPU_POWER_LEVEL_ON: fpbroker::PowerLevel = 1;
const GPU_CLOCK_SPEED_LEVEL: fpbroker::PowerLevel = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FaultMode {
    #[default]
    None,
    Internal,
    NotSupported,
}

#[derive(Default)]
struct FakePowerState {
    power_goals_calls: usize,
    power_goals_ready: Option<oneshot::Sender<()>>,
    power_goal_koid: Option<zx::Koid>,
    clock_token_koid: Option<zx::Koid>,
    clock_speed_fault: FaultMode,
    clock_limit_fault: FaultMode,
    lease_calls: Vec<String>,
    clock_speed_calls: Vec<u64>,
    clock_limit_calls: Vec<u64>,
    active_leases: Vec<zx::EventPair>,
    active_limit_handles: Vec<zx::EventPair>,
}

pub struct FakePowerBackend {
    state: Mutex<FakePowerState>,
    ready_rx: Mutex<Option<oneshot::Receiver<()>>>,
}

impl FakePowerBackend {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = oneshot::channel();
        Arc::new(Self {
            state: Mutex::new(FakePowerState { power_goals_ready: Some(tx), ..Default::default() }),
            ready_rx: Mutex::new(Some(rx)),
        })
    }

    pub async fn wait_power_goals_ready(&self) {
        let rx = self.ready_rx.lock().take();
        if let Some(rx) = rx {
            rx.await.expect("power_goals_ready");
        }
    }

    pub fn set_clock_speed_fault(&self, fault: FaultMode) {
        self.state.lock().clock_speed_fault = fault;
    }

    pub fn set_clock_limit_fault(&self, fault: FaultMode) {
        self.state.lock().clock_limit_fault = fault;
    }

    pub fn power_goals_calls(&self) -> usize {
        self.state.lock().power_goals_calls
    }

    pub fn lease_calls(&self) -> Vec<String> {
        self.state.lock().lease_calls.clone()
    }

    pub fn clear_lease_calls(&self) {
        self.state.lock().lease_calls.clear();
    }

    pub fn clock_speed_calls(&self) -> Vec<u64> {
        self.state.lock().clock_speed_calls.clone()
    }

    pub fn clock_limit_calls(&self) -> Vec<u64> {
        self.state.lock().clock_limit_calls.clone()
    }

    pub fn live_lease_count(&self) -> usize {
        self.state.lock().active_leases.iter().filter(|h| !h.is_closed().unwrap_or(true)).count()
    }

    pub fn live_limit_count(&self) -> usize {
        self.state
            .lock()
            .active_limit_handles
            .iter()
            .filter(|h| !h.is_closed().unwrap_or(true))
            .count()
    }

    pub fn total_lease_count(&self) -> usize {
        self.state.lock().active_leases.len()
    }

    pub fn total_limit_count(&self) -> usize {
        self.state.lock().active_limit_handles.len()
    }

    pub async fn serve(
        self: Arc<Self>,
        handles: LocalComponentHandles,
    ) -> Result<(), anyhow::Error> {
        let mut fs = ServiceFs::new();
        let scope = fasync::Scope::new();

        let self_for_svc = Arc::clone(&self);
        let scope_for_svc = scope.to_handle();
        fs.dir("svc").add_fidl_service_instance(
            "default",
            move |req: fmagma::PowerServiceRequest| {
                let backend = Arc::clone(&self_for_svc);
                if let fmagma::PowerServiceRequest::PowerElementProvider(stream) = req {
                    scope_for_svc.spawn(serve_provider(stream, backend));
                }
            },
        );

        let self_for_topo = Arc::clone(&self);
        let scope_for_topo = scope.to_handle();
        fs.dir("svc").add_fidl_service(move |stream: fpbroker::TopologyRequestStream| {
            let backend = Arc::clone(&self_for_topo);
            scope_for_topo.spawn(serve_topology(stream, backend));
        });

        fs.serve_connection(handles.outgoing_dir)?;
        fs.collect::<()>().await;
        Ok(())
    }
}

async fn serve_provider(
    mut stream: fmagma::PowerElementProviderRequestStream,
    backend: Arc<FakePowerBackend>,
) {
    while let Some(Ok(req)) = stream.next().await {
        match req {
            fmagma::PowerElementProviderRequest::GetPowerGoals { responder } => {
                let event = zx::Event::create();
                let koid = event.koid().expect("power goal koid");
                let goals = vec![fmagma::PowerGoal {
                    type_: Some(fmagma::PowerGoalType::OnReadyForWork),
                    token: Some(event),
                    ..Default::default()
                }];
                let ready = {
                    let mut guard = backend.state.lock();
                    guard.power_goals_calls += 1;
                    guard.power_goal_koid = Some(koid);
                    guard.power_goals_ready.take()
                };
                let _ = responder.send(goals);
                if let Some(tx) = ready {
                    let _ = tx.send(());
                }
            }
            fmagma::PowerElementProviderRequest::GetClockSpeedLevel { payload, responder } => {
                let hz = payload.hz.unwrap_or(0);
                info!("fake GetClockSpeedLevel({hz})");
                let fault = {
                    let mut guard = backend.state.lock();
                    guard.clock_speed_calls.push(hz);
                    guard.clock_speed_fault
                };
                match fault {
                    FaultMode::Internal => {
                        let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                    }
                    FaultMode::NotSupported => {
                        let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                    }
                    FaultMode::None => {
                        let token = zx::Event::create();
                        let koid = token.koid().expect("clock token koid");
                        backend.state.lock().clock_token_koid = Some(koid);
                        let _ = responder.send(Ok(
                            fmagma::PowerElementProviderGetClockSpeedLevelResponse {
                                token: Some(token),
                                level: Some(GPU_CLOCK_SPEED_LEVEL),
                                ..Default::default()
                            },
                        ));
                    }
                }
            }
            fmagma::PowerElementProviderRequest::SetClockLimit { payload, responder } => {
                let hz = payload.hz.unwrap_or(0);
                info!("fake SetClockLimit({hz})");
                let fault = {
                    let mut guard = backend.state.lock();
                    guard.clock_limit_calls.push(hz);
                    guard.clock_limit_fault
                };
                match fault {
                    FaultMode::Internal => {
                        let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                    }
                    FaultMode::NotSupported => {
                        let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                    }
                    FaultMode::None => {
                        let (client, server) = zx::EventPair::create();
                        backend.state.lock().active_limit_handles.push(server);
                        let _ =
                            responder.send(Ok(fmagma::PowerElementProviderSetClockLimitResponse {
                                handle: Some(client),
                                actual_hz: Some(hz),
                                ..Default::default()
                            }));
                    }
                }
            }
            _ => {}
        }
    }
}

async fn serve_topology(
    mut stream: fpbroker::TopologyRequestStream,
    backend: Arc<FakePowerBackend>,
) {
    while let Some(Ok(req)) = stream.next().await {
        if let fpbroker::TopologyRequest::Lease { payload, responder } = req {
            assert_eq!(payload.should_return_pending_lease, Some(true));
            let name = payload.lease_name.clone().unwrap_or_default();
            info!("fake Topology::Lease({name})");
            let mut guard = backend.state.lock();
            guard.lease_calls.push(name.clone());
            let deps = payload.dependencies.as_ref().expect("expected lease dependencies");
            assert_eq!(deps.len(), 1);
            let dep = &deps[0];
            let req_koid = dep.requires_token.as_ref().and_then(|t| t.koid().ok());
            if name == "starnix-gpu-power-on" {
                assert_eq!(req_koid, guard.power_goal_koid);
                assert_eq!(dep.requires_level, Some(GPU_POWER_LEVEL_ON));
            } else if name == "starnix-gpu-min-freq" {
                assert_eq!(req_koid, guard.clock_token_koid);
                assert_eq!(dep.requires_level, Some(GPU_CLOCK_SPEED_LEVEL));
            } else {
                panic!("unexpected GPU lease name: {name}");
            }
            if let Some(lease_token) = payload.lease_token {
                guard.active_leases.push(lease_token);
            }
            drop(guard);
            let _ = responder.send(Ok(()));
        }
    }
}
