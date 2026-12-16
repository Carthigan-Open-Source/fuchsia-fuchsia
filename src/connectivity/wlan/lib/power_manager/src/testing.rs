// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use async_trait::async_trait;
use fidl_fuchsia_power_system as fsystem;
use fuchsia_sync::Mutex;
use std::sync::Arc;
use wlan_power_manager::{
    InitSuspendBlocker, PowerLevel, PowerManager, SyncPowerManager, WakeLease,
};

pub struct TestPowerManager {
    pub calls: Arc<Mutex<Vec<String>>>,
    pub active_leases: Arc<Mutex<Vec<(String, fsystem::LeaseToken)>>>,
    pub mock_power_element_lease_result: Arc<Mutex<Result<(), String>>>,
    pub watched_driver_leases: Arc<Mutex<Vec<zx::EventPair>>>,
    pub driver_lease_alive_at_take: Arc<Mutex<Vec<(String, bool)>>>,
}

impl TestPowerManager {
    pub fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(vec![])),
            active_leases: Arc::new(Mutex::new(vec![])),
            mock_power_element_lease_result: Arc::new(Mutex::new(Ok(()))),
            watched_driver_leases: Arc::new(Mutex::new(vec![])),
            driver_lease_alive_at_take: Arc::new(Mutex::new(vec![])),
        }
    }

    pub fn watch_driver_lease(&self, peer_token: zx::EventPair) {
        self.watched_driver_leases.lock().push(peer_token);
    }

    pub fn was_driver_lease_alive_at_take(&self, name: &str) -> bool {
        self.driver_lease_alive_at_take
            .lock()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, alive)| *alive)
            .unwrap_or(false)
    }

    pub fn mock_power_element_lease_failure(&self) {
        *self.mock_power_element_lease_result.lock() =
            Err("mocked power element lease failure".to_string());
    }

    pub fn is_lease_dropped(&self, name: &str) -> bool {
        let leases = self.active_leases.lock();
        if let Some((_, token)) = leases.iter().rev().find(|(n, _)| n == name) {
            #[allow(clippy::match_like_matches_macro)]
            match token
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            {
                zx::WaitResult::TimedOut(_) => false,
                _ => true,
            }
        } else {
            true
        }
    }
}

#[async_trait]
impl PowerManager for TestPowerManager {
    async fn take_wake_lease(&self, name: &str) -> Option<WakeLease> {
        let any_driver_lease_alive = self.watched_driver_leases.lock().iter().any(|peer| {
            matches!(
                peer.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST,
                ),
                zx::WaitResult::TimedOut(_)
            )
        });
        self.driver_lease_alive_at_take.lock().push((name.to_string(), any_driver_lease_alive));
        self.calls.lock().push(name.to_string());
        let (local_token, token) = fsystem::LeaseToken::create();
        self.active_leases.lock().push((name.to_string(), local_token));
        Some(WakeLease::from_token_for_test(token))
    }

    async fn power_element_lease(
        &self,
        lease_name: &str,
        _dependency_token: fidl_fuchsia_power_broker::DependencyToken,
        _dependency_level: PowerLevel,
    ) -> Result<fidl_fuchsia_power_broker::LeaseToken, Error> {
        self.calls.lock().push(lease_name.to_string());
        if let Err(e) = self.mock_power_element_lease_result.lock().as_ref() {
            anyhow::bail!("{e}");
        }
        let (local_token, remote_token) = zx::EventPair::create();
        self.active_leases.lock().push((lease_name.to_string(), remote_token));
        Ok(local_token)
    }

    async fn register_suspend_blocker(&self, name: &str) -> Result<InitSuspendBlocker, Error> {
        self.calls.lock().push(name.to_string());
        let (local_token, token) = fsystem::LeaseToken::create();
        self.active_leases.lock().push((name.to_string(), local_token));
        let (_client, requests) =
            fidl::endpoints::create_request_stream::<fsystem::SuspendBlockerMarker>();
        Ok(InitSuspendBlocker::new(WakeLease::from_token_for_test(token), requests))
    }
}

#[derive(Debug)]
pub struct FakeSyncPowerManager {
    pub calls: Arc<Mutex<Vec<String>>>,
    pub active_leases: Arc<Mutex<Vec<(String, fsystem::LeaseToken)>>>,
    pub held_leases_at_take: Arc<Mutex<Vec<(String, Vec<String>)>>>,
    pub watched_driver_leases: Arc<Mutex<Vec<zx::EventPair>>>,
    pub driver_lease_alive_at_take: Arc<Mutex<Vec<(String, bool)>>>,
}

impl FakeSyncPowerManager {
    pub fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(vec![])),
            active_leases: Arc::new(Mutex::new(vec![])),
            held_leases_at_take: Arc::new(Mutex::new(vec![])),
            watched_driver_leases: Arc::new(Mutex::new(vec![])),
            driver_lease_alive_at_take: Arc::new(Mutex::new(vec![])),
        }
    }

    pub fn was_lease_held_at_take(&self, held_lease: &str, acquired_lease: &str) -> bool {
        self.held_leases_at_take
            .lock()
            .iter()
            .rev()
            .find(|(n, _)| n == acquired_lease)
            .map(|(_, held)| held.iter().any(|h| h == held_lease))
            .unwrap_or(false)
    }

    pub fn watch_driver_lease(&self, peer_token: zx::EventPair) {
        self.watched_driver_leases.lock().push(peer_token);
    }

    pub fn was_driver_lease_alive_at_take(&self, name: &str) -> bool {
        self.driver_lease_alive_at_take
            .lock()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, alive)| *alive)
            .unwrap_or(false)
    }

    pub fn is_lease_dropped(&self, name: &str) -> bool {
        let leases = self.active_leases.lock();
        if let Some((_, token)) = leases.iter().rev().find(|(n, _)| n == name) {
            #[allow(clippy::match_like_matches_macro)]
            match token
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            {
                zx::WaitResult::TimedOut(_) => false,
                _ => true,
            }
        } else {
            true
        }
    }
}

impl SyncPowerManager for FakeSyncPowerManager {
    fn take_wake_lease(&self, name: &str) -> Option<WakeLease> {
        let held = self
            .active_leases
            .lock()
            .iter()
            .filter_map(|(held_name, token)| {
                matches!(
                    token.wait_one(
                        zx::Signals::EVENTPAIR_PEER_CLOSED,
                        zx::MonotonicInstant::INFINITE_PAST,
                    ),
                    zx::WaitResult::TimedOut(_)
                )
                .then(|| held_name.clone())
            })
            .collect();
        self.held_leases_at_take.lock().push((name.to_string(), held));
        let any_driver_lease_alive = self.watched_driver_leases.lock().iter().any(|peer| {
            matches!(
                peer.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST,
                ),
                zx::WaitResult::TimedOut(_)
            )
        });
        self.driver_lease_alive_at_take.lock().push((name.to_string(), any_driver_lease_alive));
        self.calls.lock().push(name.to_string());
        let (local_token, token) = fsystem::LeaseToken::create();
        self.active_leases.lock().push((name.to_string(), local_token));
        Some(WakeLease::from_token(token))
    }
}

/// Asserts that at least one client handle paired with `peer` is still open.
#[track_caller]
pub fn assert_lease_alive(peer: &zx::EventPair) {
    assert_eq!(
        peer.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
        zx::WaitResult::TimedOut(zx::Signals::empty())
    );
}

/// Asserts that all client handles paired with `peer` have been closed.
#[track_caller]
pub fn assert_lease_closed(peer: &zx::EventPair) {
    assert_eq!(
        peer.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
        zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
    );
}

/// Asserts that `lease` is paired with `peer`, is currently alive, and is the sole remaining
/// client handle (dropping it immediately signals `EVENTPAIR_PEER_CLOSED` on `peer`).
#[track_caller]
pub fn assert_sole_lease_handle(lease: zx::EventPair, peer: &zx::EventPair) {
    assert_eq!(lease.basic_info().unwrap().related_koid, peer.koid().unwrap());
    assert_lease_alive(peer);
    drop(lease);
    assert_lease_closed(peer);
}
