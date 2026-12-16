// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake power stats provider for the Starnix power residency syscall test.

use anyhow::Error;
use fidl_fuchsia_hardware_power_stats as fpowerstats;
use fuchsia_component::server::ServiceFs;
use futures::{StreamExt as _, TryStreamExt as _};
use std::sync::atomic::{AtomicU32, Ordering};

/// Number of `GetStats` calls served so far.
static GET_STATS_CALLS: AtomicU32 = AtomicU32::new(0);

fn state(id: i32, name: &str) -> fpowerstats::StateResidency {
    fpowerstats::StateResidency {
        id,
        name: name.to_string(),
        total_time_ms: 0,
        entry_count: 0,
        last_entry_timestamp_ms: 0,
    }
}

fn stats(
    entity: &str,
    state_residency_data: Vec<fpowerstats::StateResidency>,
) -> fpowerstats::Stats {
    fpowerstats::Stats { entity: entity.to_string(), state_residency_data }
}

/// Residency reported for each entity, after `get_stats_calls` `GetStats` calls.
fn reports(get_stats_calls: u32) -> Vec<fpowerstats::Stats> {
    use fpowerstats::StateResidency;
    vec![
        // The entry count lets the test tell whether two reads were served by the same
        // `GetStats` reply.
        stats(
            "lpcm_get_stats_calls",
            vec![StateResidency { entry_count: get_stats_calls, ..state(0, "0") }],
        ),
        stats(
            "lpcm_gmc0",
            vec![
                StateResidency { entry_count: 11, total_time_ms: 2200, ..state(0, "0") },
                StateResidency { entry_count: 4, total_time_ms: 7, ..state(1, "1") },
            ],
        ),
        stats(
            "pwrblk_dpu",
            vec![
                StateResidency {
                    entry_count: 3,
                    total_time_ms: 12,
                    last_entry_timestamp_ms: 5,
                    ..state(0, "STATE_OFF")
                },
                StateResidency {
                    entry_count: 4,
                    total_time_ms: 7,
                    last_entry_timestamp_ms: 9,
                    ..state(1, "STATE_ON")
                },
            ],
        ),
        stats(
            "soc_power_state",
            vec![
                StateResidency {
                    entry_count: 2,
                    total_time_ms: 100,
                    last_entry_timestamp_ms: 1,
                    ..state(0, "ACTIVE")
                },
                state(1, "IDLE"),
            ],
        ),
        stats(
            "blockers_deep_sleep",
            vec![
                StateResidency {
                    entry_count: 5,
                    last_entry_timestamp_ms: 2,
                    ..state(0, "Kernel blocker")
                },
                StateResidency {
                    entry_count: 4,
                    total_time_ms: 120,
                    last_entry_timestamp_ms: 3,
                    ..state(1, "Hardware blocker")
                },
            ],
        ),
        stats(
            "cap_power_state",
            vec![
                StateResidency {
                    entry_count: 6,
                    total_time_ms: 250,
                    last_entry_timestamp_ms: 2,
                    ..state(0, "Cluster 0 off")
                },
                StateResidency { entry_count: 1, total_time_ms: 10, ..state(1, "Suspend") },
            ],
        ),
        stats(
            "cap_dvfs_clk_lit",
            vec![
                StateResidency {
                    entry_count: 7,
                    total_time_ms: 120,
                    last_entry_timestamp_ms: 3,
                    ..state(0, "0")
                },
                state(1, "1"),
            ],
        ),
        stats(
            "cap_dvfs_clk_dsu",
            vec![StateResidency {
                entry_count: 2,
                total_time_ms: 50,
                last_entry_timestamp_ms: 1,
                ..state(3, "3")
            }],
        ),
        // Neither of these is served: one is not a residency entity, and the other's name is not
        // safe to use as a file name.
        stats("other", vec![]),
        stats("lpcm_a-b", vec![]),
    ]
}

#[fuchsia::main]
async fn main() -> Result<(), Error> {
    let mut service_fs = ServiceFs::new_local();
    service_fs.dir("svc").add_fidl_service_instance(
        "default",
        |request: fpowerstats::ServiceRequest| {
            let fpowerstats::ServiceRequest::Device(stream) = request;
            stream
        },
    );
    service_fs.take_and_serve_directory_handle()?;

    service_fs
        .for_each_concurrent(None, |stream: fpowerstats::DeviceRequestStream| async move {
            let _ = stream
                .try_for_each(|request| async move {
                    match request {
                        fpowerstats::DeviceRequest::GetEntities { responder } => {
                            let entities: Vec<_> = reports(0)
                                .into_iter()
                                .map(|stats| fpowerstats::Entity {
                                    name: stats.entity,
                                    states: stats
                                        .state_residency_data
                                        .into_iter()
                                        .map(|state| fpowerstats::State {
                                            id: state.id,
                                            name: state.name,
                                        })
                                        .collect(),
                                })
                                .collect();
                            responder.send(&entities)?;
                        }
                        fpowerstats::DeviceRequest::GetStats { responder } => {
                            let calls = GET_STATS_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
                            responder.send(&reports(calls))?;
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .await;
        })
        .await;

    Ok(())
}
