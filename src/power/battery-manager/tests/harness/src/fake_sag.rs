// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake System Activity Governor that hands out wake leases and reports their lifecycle.

use anyhow::Result;
use fidl_fuchsia_power_system as fsystem;
use fuchsia_async as fasync;
use fuchsia_component::server as fserver;
use fuchsia_component_test::LocalComponentHandles;
use futures::channel::mpsc;
use futures::{SinkExt as _, StreamExt as _, TryStreamExt as _};

/// Wake lease lifecycle event recorded by the fake System Activity Governor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseEvent {
    Acquired(String),
    Dropped(String),
}

/// Serves `fuchsia.power.system.ActivityGovernor` as a local component, sending a `LeaseEvent`
/// to `event_sender` when each wake lease is acquired and when it is dropped.
pub(crate) async fn run_fake_sag(
    handles: LocalComponentHandles,
    event_sender: mpsc::Sender<LeaseEvent>,
) -> Result<()> {
    let mut fs = fserver::ServiceFs::new();
    let mut tasks = vec![];

    fs.dir("svc").add_fidl_service(move |mut stream: fsystem::ActivityGovernorRequestStream| {
        let mut event_sender = event_sender.clone();
        tasks.push(fasync::Task::local(async move {
            while let Some(request) =
                stream.try_next().await.expect("failed to serve ActivityGovernor")
            {
                match request {
                    fsystem::ActivityGovernorRequest::AcquireWakeLease { name, responder } => {
                        log::info!("Fake SAG: AcquireWakeLease called: {}", name);
                        let (local_token, remote_token) = zx::EventPair::create();

                        let _ = event_sender.send(LeaseEvent::Acquired(name.clone())).await;

                        let mut event_sender = event_sender.clone();
                        fasync::Task::local(async move {
                            let _ = fasync::OnSignals::new(
                                &local_token,
                                zx::Signals::OBJECT_PEER_CLOSED,
                            )
                            .await;
                            log::info!("Fake SAG: Lease token dropped for {}", name);
                            let _ = event_sender.send(LeaseEvent::Dropped(name)).await;
                        })
                        .detach();

                        responder.send(Ok(remote_token)).expect("failed to send response");
                    }
                    fsystem::ActivityGovernorRequest::AcquireUnmonitoredWakeLease {
                        name,
                        responder,
                    } => {
                        log::info!("Fake SAG: AcquireUnmonitoredWakeLease called: {}", name);
                        let (local_token, remote_token) = zx::EventPair::create();

                        let _ = event_sender.send(LeaseEvent::Acquired(name.clone())).await;

                        let mut event_sender = event_sender.clone();
                        fasync::Task::local(async move {
                            let _ = fasync::OnSignals::new(
                                &local_token,
                                zx::Signals::OBJECT_PEER_CLOSED,
                            )
                            .await;
                            log::info!("Fake SAG: Lease token dropped for {}", name);
                            let _ = event_sender.send(LeaseEvent::Dropped(name)).await;
                        })
                        .detach();

                        responder.send(Ok(remote_token)).expect("failed to send response");
                    }
                    _ => panic!("Fake SAG: Unimplemented method"),
                }
            }
        }));
    });

    fs.serve_connection(handles.outgoing_dir)?;
    fs.collect::<()>().await;
    Ok(())
}
