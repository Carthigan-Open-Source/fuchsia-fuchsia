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
pub(crate) fn is_lease_closed(observer: &zx::EventPair) -> bool {
    match observer
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
    {
        Ok(signals) => signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED),
        Err(zx::Status::TIMED_OUT) => false,
        Err(status) => panic!("unexpected wait_one status: {status:?}"),
    }
}

type EnableFuture = Pin<Box<dyn Future<Output = crate::Result<()>>>>;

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

    pub(in crate::tests) fn set_enabled(
        &mut self,
        enabled: bool,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.set_enabled(enabled, lease).await })
    }

    pub(in crate::tests) fn recover_from_reset(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.recover_from_reset(lease).await })
    }

    pub(in crate::tests) fn set_port_type(
        &mut self,
        port_type: PortType,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.set_port_type(port_type, lease).await })
    }

    pub(in crate::tests) fn retry_source_attach(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.retry_source_attach(lease).await })
    }

    pub(in crate::tests) fn vbus_fault(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_vbus_fault(lease).await })
    }

    pub(in crate::tests) fn source_supply_lost(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_source_supply_lost(lease).await })
    }

    pub(in crate::tests) fn vconn_fault(
        &mut self,
        lease: Option<zx::EventPair>,
    ) -> crate::Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_vconn_fault(lease).await })
    }

    #[track_caller]
    pub(in crate::tests) fn start_enable(&mut self, lease: Option<zx::EventPair>) -> EnableFuture {
        let tcpc = Arc::clone(&self.tcpc);
        let mut fut: EnableFuture = Box::pin(async move { tcpc.set_enabled(true, lease).await });
        assert!(self.exec.run_until_stalled(&mut fut).is_pending());
        fut
    }

    #[track_caller]
    pub(in crate::tests) fn finish_enable_at(
        &mut self,
        enable: &mut EnableFuture,
        hold: zx::BootDuration,
    ) {
        self.advance_to_expiry(hold);
        assert_matches!(self.exec.run_until_stalled(enable), Poll::Ready(Ok(())));
    }

    #[track_caller]
    pub(in crate::tests) fn finish_enable_after(
        &mut self,
        enable: &mut EnableFuture,
        elapsed: zx::BootDuration,
    ) {
        self.advance(elapsed);
        assert_matches!(self.exec.run_until_stalled(enable), Poll::Ready(Ok(())));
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
pub(in crate::tests) const SNK_CC1_1A5: CcStatus =
    CcStatus::new(CcPinState::SnkPower1_5, CcPinState::Open);
pub(in crate::tests) const SNK_CC1_3A0: CcStatus =
    CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
pub(in crate::tests) const SNK_CC2: CcStatus =
    CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
pub(in crate::tests) const SNK_DBG: CcStatus =
    CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
pub(in crate::tests) const SRC_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
pub(in crate::tests) const SRC_CC2: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
pub(in crate::tests) const SRC_RD_RA_CC1: CcStatus =
    CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);
pub(in crate::tests) const SRC_RD_RA_CC2: CcStatus =
    CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);
pub(in crate::tests) const SRC_DBG: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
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

/// Creates a zero-debounce DRP [`FakeTcpc`] and settles `cc`, asserting it ends attached.
pub(in crate::tests) async fn attached_drp(scope: &fasync::Scope, cc: CcStatus) -> Arc<FakeTcpc> {
    let tcpc = unattached_drp(scope).await;
    settle_cc(&tcpc, cc).await;
    assert!(tcpc.is_connected(), "{cc:?} -> {:?}", tcpc.typec_state());
    tcpc
}

#[track_caller]
pub(in crate::tests) fn assert_in_order<T: PartialEq + std::fmt::Debug>(seen: &[T], want: &[T]) {
    let mut iter = seen.iter();
    for (step, expected) in want.iter().enumerate() {
        assert!(
            iter.any(|item| item == expected),
            "missing step {step} {expected:?} in order: {seen:?}"
        );
    }
}

#[track_caller]
pub(in crate::tests) fn assert_in_order_by<T: std::fmt::Debug>(
    seen: &[T],
    matchers: &[&dyn Fn(&T) -> bool],
) {
    let mut start = 0;
    for (step, matches) in matchers.iter().enumerate() {
        let rel_pos = seen[start..]
            .iter()
            .position(|item| matches(item))
            .unwrap_or_else(|| panic!("missing step {step} after index {start}: {seen:?}"));
        start += rel_pos + 1;
    }
}

pub(in crate::tests) fn source_stuck(
    detached_partner: bool,
    vbus_source_enabled: bool,
    vconn_enabled: bool,
) -> impl Fn(&super::CallbackEvent) -> bool {
    move |event| {
        matches!(
            *event,
            super::CallbackEvent::PortDisabled {
                reason: DisableReason::SourceStuck {
                    detached_partner: d,
                    vbus_source_enabled: v,
                    vconn_enabled: c,
                },
                ..
            } if (d, v, c) == (detached_partner, vbus_source_enabled, vconn_enabled)
        )
    }
}

pub(in crate::tests) fn inspect_snapshot<D: 'static, E>(
    tcpc: &PortHandle<D, E>,
) -> fuchsia_inspect::Inspector {
    let inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(inspector.root());
    inspector
}

pub(in crate::tests) async fn assert_no_inspect_property<D: 'static, E>(
    tcpc: &PortHandle<D, E>,
    name: &str,
) {
    let inspector = inspect_snapshot(tcpc);
    let hierarchy = fuchsia_inspect::reader::read(&inspector).await.expect("read Inspect");
    assert!(hierarchy.get_property(name).is_none(), "unexpected Inspect property {name:?}");
}
