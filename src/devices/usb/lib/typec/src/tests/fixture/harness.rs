// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake-time harness, synchronization gates, shared CC/role constants, and setup helpers.

use super::FakeTcpc;
use crate::tests::*;

pub(in crate::tests) async fn poll_until_oneshot<F: Future>(
    fut: Pin<&mut F>,
    rx: oneshot::Receiver<()>,
) {
    match futures::future::select(fut, rx).await {
        futures::future::Either::Right((Ok(()), _)) => {}
        _ => panic!("expected oneshot to fire while future is still pending"),
    }
}

/// Returns `true` once the peer handle of `observer` has closed.
pub(in crate::tests) fn is_lease_closed(observer: &zx::EventPair) -> bool {
    match observer
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
    {
        Ok(signals) => signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED),
        Err(zx::Status::TIMED_OUT) => false,
        Err(status) => panic!("unexpected wait_one status: {status:?}"),
    }
}

/// Fake-time test harness driving [`FakeTcpc`] and its background `Scope` tasks deterministically.
pub(in crate::tests) struct FakeTimeHarness {
    pub(in crate::tests) tcpc: Arc<FakeTcpc>,
    // Declared before `exec` so spawned `Scope` timers drop before their `TestExecutor`.
    pub(in crate::tests) scope: Option<fasync::Scope>,
    pub(in crate::tests) exec: fasync::TestExecutor,
}

impl FakeTimeHarness {
    pub(in crate::tests) fn new(
        initial_cc: CcStatus,
        configure: impl FnOnce(TypecConfig) -> TypecConfig,
    ) -> Self {
        let exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let scope = fasync::Scope::new();
        let config =
            configure(FakeTcpc::default_config().with_port_type(PortType::Drp(TryRole::None)));
        let tcpc = FakeTcpc::new_with_config(&scope, config, initial_cc);
        Self { tcpc, scope: Some(scope), exec }
    }

    pub(in crate::tests) fn run<T>(&mut self, fut: impl Future<Output = T>) -> T {
        let mut fut = pin!(fut);
        match self.exec.run_until_stalled(&mut fut) {
            Poll::Ready(val) => {
                self.flush();
                val
            }
            Poll::Pending => panic!("expected future to complete without stalling"),
        }
    }

    pub(in crate::tests) fn flush(&mut self) {
        let _ = self.exec.run_until_stalled(&mut pin!(futures::future::pending::<()>()));
    }

    pub(in crate::tests) fn reset_to_disconnected(&mut self) {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.reset_to_disconnected().await });
    }

    pub(in crate::tests) fn test_mutate(
        &mut self,
        f: impl FnOnce(&mut crate::runner::PortState) + Send + 'static,
    ) {
        let handle = self.tcpc.handle.clone();
        self.run(async move { handle.test_mutate(f).await });
    }

    pub(in crate::tests) fn sync(&mut self, lease: Option<zx::EventPair>) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.sync_initial_state(lease).await })
    }

    pub(in crate::tests) fn cc_alert(
        &mut self,
        cc: CcStatus,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        self.tcpc.set_cc(cc);
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_cc_status(lease).await })
    }

    pub(in crate::tests) fn vbus_alert(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_vbus_change(lease).await })
    }

    /// Advances fake time by `duration`, returning whether any timer expired and flushing woken
    /// scope tasks.
    pub(in crate::tests) fn advance(&mut self, duration: zx::BootDuration) -> bool {
        self.flush();
        let delta = fasync::MonotonicDuration::from_nanos(duration.into_nanos());
        self.exec.set_fake_time(self.exec.now() + delta);
        let woke = self.exec.wake_expired_timers();
        if woke {
            self.flush();
        }
        woke
    }

    /// Asserts that no timer expires `1ns` before `duration` and that a timer expires on the final
    /// `1ns` of `duration`.
    pub(in crate::tests) fn advance_to_expiry(&mut self, duration: zx::BootDuration) {
        const ONE_NS: zx::BootDuration = zx::BootDuration::from_nanos(1);
        assert!(duration >= ONE_NS, "advance_to_expiry requires duration >= 1ns, got {duration:?}");
        assert!(!self.advance(duration - ONE_NS), "timer expired before {duration:?}");
        assert!(self.advance(ONE_NS), "expected timer to expire at {duration:?}");
    }

    pub(in crate::tests) fn cancel_scope(&mut self) {
        let scope = self.scope.take().expect("scope already cancelled");
        let mut fut = pin!(scope.cancel());
        assert_matches!(self.exec.run_until_stalled(&mut fut), Poll::Ready(()));
    }
}

#[derive(Clone)]
pub(in crate::tests) struct Gate {
    mutex: Arc<AsyncMutex<()>>,
    started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl Gate {
    pub(in crate::tests) fn new() -> Self {
        Self { mutex: Arc::new(AsyncMutex::new(())), started: Arc::new(Mutex::new(None)) }
    }

    pub(in crate::tests) async fn arm(&self) -> (AsyncMutexGuard<'_, ()>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        *self.started.lock() = Some(tx);
        (self.mutex.lock().await, rx)
    }

    pub(in crate::tests) async fn pass(&self) {
        if let Some(tx) = self.started.lock().take() {
            let _ = tx.send(());
        }
        drop(self.mutex.lock().await);
    }
}

pub(in crate::tests) fn arm_gate_now<'a>(
    exec: &mut fasync::TestExecutor,
    gate: &'a Gate,
) -> (AsyncMutexGuard<'a, ()>, oneshot::Receiver<()>) {
    match exec.run_until_stalled(&mut pin!(gate.arm())) {
        Poll::Ready(armed) => armed,
        Poll::Pending => panic!("gate should lock immediately"),
    }
}

pub(in crate::tests) const SNK_CC1: CcStatus =
    CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
pub(in crate::tests) const SNK_CC2: CcStatus =
    CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
pub(in crate::tests) const SRC_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
pub(in crate::tests) const SRC_CC2: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
pub(in crate::tests) const OPEN: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::Open);
pub(in crate::tests) const SRC_RA_RA: CcStatus =
    CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
/// `ROLE_CONTROL` once a standard CC1 Sink attach locks to `Rd/Open` (TCPCI Figure 4-24).
pub(in crate::tests) const SINK_CC1_RD: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rd,
    cc2: CcTermination::Open,
};
/// `ROLE_CONTROL` once a standard CC2 Sink attach locks to `Open/Rd` (TCPCI Figure 4-24).
pub(in crate::tests) const SINK_CC2_RD: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Open,
    cc2: CcTermination::Rd,
};
/// `ROLE_CONTROL` once a DRP connection resolves as Source or in `TryWait.SRC` (TCPCI Figure 4-24).
pub(in crate::tests) const RESOLVED_SRC: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rp,
    cc2: CcTermination::Rp,
};

/// Creates a zero-debounce [`FakeTcpc`] with `port_type`, entered into `Unattached`.
pub(in crate::tests) async fn unattached_tcpc(
    scope: &fasync::Scope,
    port_type: PortType,
) -> Arc<FakeTcpc> {
    let tcpc = FakeTcpc::new_with_config(
        scope,
        FakeTcpc::default_config().with_port_type(port_type),
        OPEN,
    );
    tcpc.sync_initial_state(None).await.unwrap();
    tcpc
}

/// Creates a zero-debounce DRP [`FakeTcpc`] with `TryRole::None`, entered into `Unattached`.
pub(in crate::tests) async fn unattached_drp(scope: &fasync::Scope) -> Arc<FakeTcpc> {
    unattached_tcpc(scope, PortType::Drp(TryRole::None)).await
}

/// Drives a CC change to `cc` and waits for any debounce to finish.
pub(in crate::tests) async fn settle_cc(tcpc: &Arc<FakeTcpc>, cc: CcStatus) {
    tcpc.set_cc(cc);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
}
