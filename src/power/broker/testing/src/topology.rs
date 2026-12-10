// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::element_control::{DependencyFilter, FakeElementControl, RecordedLevelDependency};
use fidl::endpoints::{
    ClientEnd, DiscoverableProtocolMarker, ServerEnd, create_endpoints, create_proxy_and_stream,
};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use fuchsia_component::server::{ServiceFsDir, ServiceObjTrait};
use fuchsia_sync::{Mutex, MutexGuard};
use futures::StreamExt;
use futures::lock::Mutex as AsyncMutex;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use zx::Peered;

struct ServerLeaseToken {
    token: fpb::LeaseToken,
    // Set by every `satisfy`/`unsatisfy` (including auto-satisfaction at registration) and held
    // across `signal_peer`, so `satisfy_if_unmodified` (used by `FakeElement::set_level` after
    // releasing `ElementState`) atomically yields to a satisfy/unsatisfy that lands in that gap.
    modified: Mutex<bool>,
}

impl ServerLeaseToken {
    fn new(token: fpb::LeaseToken) -> Self {
        Self { token, modified: Mutex::new(false) }
    }

    fn is_active(&self) -> bool {
        self.token.is_closed() == Ok(false)
    }

    fn satisfy(&self) -> Result<(), zx::Status> {
        self.signal_satisfied(self.modified.lock())
    }

    fn satisfy_if_unmodified(&self) -> Result<(), zx::Status> {
        let modified = self.modified.lock();
        if *modified {
            return Ok(());
        }
        self.signal_satisfied(modified)
    }

    fn unsatisfy(&self) -> Result<(), zx::Status> {
        let mut modified = self.modified.lock();
        *modified = true;
        self.token.signal_peer(
            zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
            zx::Signals::NONE,
        )
    }

    // Takes the held guard so the flag update and `signal_peer` stay under one leaf lock.
    fn signal_satisfied(&self, mut modified: MutexGuard<'_, bool>) -> Result<(), zx::Status> {
        *modified = true;
        self.token.signal_peer(
            zx::Signals::NONE,
            zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
        )
    }

    async fn wait_until_dropped(&self) {
        let _ = fasync::OnSignals::new(&self.token, zx::Signals::EVENTPAIR_PEER_CLOSED).await;
    }
}

struct LeaseTokenReceiver(Weak<fasync::condition::Condition<DirectLeaseToken>>);

impl fasync::PacketReceiver for LeaseTokenReceiver {
    fn receive_packet(&self, packet: zx::Packet) {
        let zx::PacketContents::SignalOne(sig) = packet.contents() else {
            return;
        };
        if !sig.observed().contains(zx::Signals::EVENTPAIR_PEER_CLOSED) {
            return;
        }
        let (registration, wakers): (_, Vec<_>) = match self.0.upgrade() {
            Some(token) => {
                let mut guard = token.lock();
                guard.peer_closed = true;
                (guard.registration.take(), guard.drain_wakers().collect())
            }
            None => (None, Vec::new()),
        };
        drop(registration);
        for waker in wakers {
            waker.wake();
        }
    }
}

struct DirectLeaseToken {
    token: Option<fpb::LeaseToken>,
    registration: Option<fasync::ReceiverRegistration<LeaseTokenReceiver>>,
    active_waiters: usize,
    peer_closed: bool,
}

impl Drop for DirectLeaseToken {
    fn drop(&mut self) {
        if let Some(reg) = self.registration.take() {
            let _ = reg.port().cancel(reg.key());
            drop(reg);
        }
    }
}

struct WaitUntilDroppedGuard<'a> {
    server_token: &'a fasync::condition::Condition<DirectLeaseToken>,
}

impl Drop for WaitUntilDroppedGuard<'_> {
    fn drop(&mut self) {
        let registration = {
            let mut guard = self.server_token.lock();
            guard.active_waiters -= 1;
            if guard.active_waiters == 0 { guard.registration.take() } else { None }
        };
        if let Some(reg) = registration {
            let _ = reg.port().cancel(reg.key());
            drop(reg);
        }
    }
}

/// Inspectable snapshot of a `fuchsia.power.broker/LeaseDependency` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedLeaseDependency {
    /// Kernel object ID of `requires_token`.
    pub requires_token_koid: zx::Koid,
    /// Single power level requested via `requires_level`, if provided.
    pub requires_level: Option<fpb::PowerLevel>,
    /// Ranked power levels requested via `requires_level_by_preference`, if provided.
    pub requires_level_by_preference: Option<Vec<fpb::PowerLevel>>,
}

impl TryFrom<fpb::LeaseDependency> for RecordedLeaseDependency {
    type Error = fpb::LeaseError;

    fn try_from(dep: fpb::LeaseDependency) -> Result<Self, Self::Error> {
        let requires_token_koid = dep
            .requires_token
            .as_ref()
            .and_then(|token| token.koid().ok())
            .ok_or(fpb::LeaseError::NotAuthorized)?;
        Ok(Self {
            requires_token_koid,
            requires_level: dep.requires_level,
            requires_level_by_preference: dep.requires_level_by_preference,
        })
    }
}

impl RecordedLeaseDependency {
    fn effective_level(&self, valid_levels: &[fpb::PowerLevel]) -> Option<fpb::PowerLevel> {
        let is_valid = |level: &fpb::PowerLevel| valid_levels.contains(level);
        match &self.requires_level_by_preference {
            Some(prefs) => prefs.iter().copied().find(is_valid),
            None => self.requires_level.filter(is_valid),
        }
    }
}

/// Inspectable handle for a lease created via `Topology::Lease`.
///
/// Retaining an `Arc<DirectLeaseRecord>` keeps its server-side `LeaseToken` peer open until
/// dropped or [`DirectLeaseRecord::close_token`] is called, even after all [`FakeTopology`] clones
/// have been dropped.
pub struct DirectLeaseRecord {
    id: u64,
    lease_name: String,
    should_return_pending_lease: Option<bool>,
    dependencies: Vec<RecordedLeaseDependency>,
    server_token: Arc<fasync::condition::Condition<DirectLeaseToken>>,
    pending_responder: Mutex<Option<fpb::TopologyLeaseResponder>>,
}

impl fmt::Debug for DirectLeaseRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectLeaseRecord")
            .field("id", &self.id)
            .field("lease_name", &self.lease_name)
            .field("should_return_pending_lease", &self.should_return_pending_lease)
            .field("dependencies", &self.dependencies)
            .field("is_active", &self.is_active())
            .finish()
    }
}

impl DirectLeaseRecord {
    /// Returns the unique lease ID assigned by [`FakeTopology`].
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns `lease_name` from `LeaseSchema`.
    pub fn lease_name(&self) -> &str {
        &self.lease_name
    }

    /// Returns `should_return_pending_lease` from `LeaseSchema`, if provided.
    pub fn should_return_pending_lease(&self) -> Option<bool> {
        self.should_return_pending_lease
    }

    /// Returns snapshots of the dependencies requested in `LeaseSchema.dependencies`.
    pub fn dependencies(&self) -> &[RecordedLeaseDependency] {
        &self.dependencies
    }

    /// Returns `true` while the client and server `LeaseToken` peers remain open.
    pub fn is_active(&self) -> bool {
        let guard = self.server_token.lock();
        !guard.peer_closed
            && guard.token.as_ref().is_some_and(|token| token.is_closed() == Ok(false))
    }

    /// Signals `fpb::LEASE_SIGNAL_SATISFIED` on the client's `LeaseToken` peer, and completes any
    /// pending `Topology::Lease` call waiting on satisfaction.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::PEER_CLOSED` if the client dropped its `LeaseToken` peer or
    /// [`Self::close_token`] was called.
    pub fn satisfy(&self) -> Result<(), zx::Status> {
        let result = {
            let guard = self.server_token.lock();
            match &guard.token {
                Some(token) => token.signal_peer(
                    zx::Signals::NONE,
                    zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                ),
                None => Err(zx::Status::PEER_CLOSED),
            }
        };
        if let Some(responder) = self.pending_responder.lock().take() {
            let _ = responder.send(Ok(()));
        }
        result
    }

    /// Clears `fpb::LEASE_SIGNAL_SATISFIED` on the client's `LeaseToken` peer.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::PEER_CLOSED` if the client dropped its `LeaseToken` peer or
    /// [`Self::close_token`] was called.
    pub fn unsatisfy(&self) -> Result<(), zx::Status> {
        let guard = self.server_token.lock();
        match &guard.token {
            Some(token) => token.signal_peer(
                zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                zx::Signals::NONE,
            ),
            None => Err(zx::Status::PEER_CLOSED),
        }
    }

    /// Closes the server-side `LeaseToken` peer while keeping [`FakeTopology`] alive.
    ///
    /// Synchronously closes the kernel handle (so [`Self::is_active`] returns `false` and the
    /// client observes `ZX_EVENTPAIR_PEER_CLOSED` immediately, even if [`Self::wait_until_dropped`]
    /// futures are parked), completes any parked `Topology::Lease` responder with `Ok(())`, and
    /// wakes all `wait_until_dropped` waiters. Call [`Self::drop_pending_responder`] beforehand if
    /// you want channel closure instead of `Ok(())`.
    pub fn close_token(&self) {
        let (token, registration, wakers): (_, _, Vec<_>) = {
            let mut guard = self.server_token.lock();
            (guard.token.take(), guard.registration.take(), guard.drain_wakers().collect())
        };
        if let Some(reg) = registration {
            let _ = reg.port().cancel(reg.key());
            drop(reg);
        }
        drop(token);
        if let Some(responder) = self.pending_responder.lock().take() {
            let _ = responder.send(Ok(()));
        }
        for waker in wakers {
            waker.wake();
        }
    }

    /// Drops any parked `Topology::Lease` responder without replying, closing the caller's
    /// `Topology` channel to simulate a FIDL error mid-lease. Returns `true` if a parked
    /// responder was present.
    ///
    /// If no other `Topology` channels or `ServiceFs` registrations remain open, closing the
    /// channel causes [`FakeTopology::wait_for_element`], [`FakeTopology::wait_for_element_level`]
    /// (pre-registration), and [`FakeTopology::next_lease`] to panic with a diagnostic error
    /// (use [`FakeTopology::try_wait_for_element`] / [`FakeTopology::try_next_lease`] if callers
    /// expect disconnect).
    pub fn drop_pending_responder(&self) -> bool {
        let responder = self.pending_responder.lock().take();
        responder.is_some()
    }

    /// Waits until the client drops its `LeaseToken` peer or [`Self::close_token`] is called.
    pub async fn wait_until_dropped(&self) {
        let _waiter_guard = {
            let mut guard = self.server_token.lock();
            if guard.peer_closed
                || guard.token.as_ref().is_none_or(|token| token.is_closed() != Ok(false))
            {
                return;
            }
            guard.active_waiters += 1;
            WaitUntilDroppedGuard { server_token: &self.server_token }
        };
        self.server_token
            .when(|state| {
                if state.peer_closed
                    || state.token.as_ref().is_none_or(|token| token.is_closed() != Ok(false))
                {
                    return Poll::Ready(());
                }
                if state.registration.is_none() {
                    let Some(token) = &state.token else {
                        return Poll::Ready(());
                    };
                    let reg = fasync::EHandle::local()
                        .register_receiver(LeaseTokenReceiver(Arc::downgrade(&self.server_token)));
                    if token
                        .wait_async(
                            reg.port(),
                            reg.key(),
                            zx::Signals::EVENTPAIR_PEER_CLOSED,
                            zx::WaitAsyncOpts::empty(),
                        )
                        .is_err()
                    {
                        state.peer_closed = true;
                        drop(reg);
                        return Poll::Ready(());
                    }
                    state.registration = Some(reg);
                }
                Poll::Pending
            })
            .await;
    }
}

/// Mutable runtime state for a [`FakeElement`], tracking driven power levels and the attached
/// `ElementRunner` proxy.
struct ElementState {
    level_history: Vec<fpb::PowerLevel>,
    runner: Option<fpb::ElementRunnerProxy>,
    registered_tokens: Vec<(zx::Koid, fpb::DependencyToken)>,
    satisfy_initial_lease_on_reach: bool,
}

enum ControlBacking {
    Attached(FakeElementControl),
    StaticDependencies(Vec<RecordedLevelDependency>),
}

struct ElementInner {
    name: String,
    initial_level: Option<fpb::PowerLevel>,
    valid_levels: Vec<fpb::PowerLevel>,
    initial_lease_token: Option<ServerLeaseToken>,
    control: ControlBacking,
    arbitration_lock: AsyncMutex<()>,
    state: fasync::condition::Condition<ElementState>,
}

/// Inspectable handle to an element registered via `Topology::AddElement`.
///
/// Closing an element's `ElementControl` channel only closes `Status` channels opened through it.
/// Attached `FakeElementControl` instances and `ElementRunner` teardown guards run on the owning
/// [`FakeTopology`]'s `Scope`, so dropping all clones of the topology or cancelling its enclosing
/// scope closes `ElementControl`, opened `Status`, and attached `ElementRunner` channels even if
/// this `FakeElement` is retained (use [`Self::close_runner`] to close `ElementRunner`
/// independently). Retaining this `FakeElement` keeps its `initial_lease_token` server handle (and
/// registered `DependencyToken` handles) open until dropped.
#[derive(Clone)]
pub struct FakeElement {
    inner: Arc<ElementInner>,
}

impl fmt::Debug for FakeElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.lock();
        f.debug_struct("FakeElement")
            .field("name", &self.inner.name)
            .field("initial_level", &self.inner.initial_level)
            .field("valid_levels", &self.inner.valid_levels)
            .field("current_level", &state.level_history.last().copied())
            .field("has_initial_lease", &self.has_initial_lease())
            .field("is_initial_lease_active", &self.is_initial_lease_active())
            .finish()
    }
}

impl FakeElement {
    fn level_satisfies_initial(&self, level: fpb::PowerLevel) -> bool {
        let Some(initial) = self.inner.initial_level else {
            return true;
        };
        if level == initial {
            return true;
        }
        match (
            self.inner.valid_levels.iter().position(|&l| l == level),
            self.inner.valid_levels.iter().position(|&l| l == initial),
        ) {
            (Some(cur_idx), Some(init_idx)) => cur_idx >= init_idx,
            _ => false,
        }
    }

    /// Returns the element's registered name.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Returns the element's initial level, which may not have been set.
    pub fn initial_level(&self) -> Option<fpb::PowerLevel> {
        self.inner.initial_level
    }

    /// Returns a list of this element's valid levels
    pub fn valid_levels(&self) -> &[fpb::PowerLevel] {
        &self.inner.valid_levels
    }

    /// Returns the element's current power level (or initial level, if unchanged).
    pub fn current_level(&self) -> Option<fpb::PowerLevel> {
        self.inner.state.lock().level_history.last().copied()
    }

    /// Returns the history of power level transitions for this element, including any initial
    /// level.
    pub fn level_history(&self) -> Vec<fpb::PowerLevel> {
        self.inner.state.lock().level_history.clone()
    }

    /// Returns snapshots of active dependencies on this element.
    pub fn dependencies(&self) -> Vec<RecordedLevelDependency> {
        match &self.inner.control {
            ControlBacking::Attached(ctrl) => ctrl.dependencies(DependencyFilter::Active),
            ControlBacking::StaticDependencies(deps) => deps.clone(),
        }
    }

    /// Returns `true` if `ElementSchema.initial_lease_token` was provided.
    pub fn has_initial_lease(&self) -> bool {
        self.inner.initial_lease_token.is_some()
    }

    /// Returns `true` if `ElementSchema.initial_lease_token` was provided and the client's
    /// `LeaseToken` peer has not been closed.
    pub fn is_initial_lease_active(&self) -> bool {
        self.inner.initial_lease_token.as_ref().is_some_and(ServerLeaseToken::is_active)
    }

    /// Signals `fpb::LEASE_SIGNAL_SATISFIED` on this element's `ElementSchema.initial_lease_token`
    /// peer.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::BAD_STATE` if this element was registered without an
    /// `initial_lease_token`, or `zx::Status::PEER_CLOSED` if the client already dropped its
    /// `LeaseToken` peer.
    pub fn satisfy_initial_lease(&self) -> Result<(), zx::Status> {
        let token = self.inner.initial_lease_token.as_ref().ok_or(zx::Status::BAD_STATE)?;
        self.inner.state.lock().satisfy_initial_lease_on_reach = false;
        token.satisfy()
    }

    /// Clears `fpb::LEASE_SIGNAL_SATISFIED` on this element's `ElementSchema.initial_lease_token`
    /// peer.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::BAD_STATE` if this element was registered without an
    /// `initial_lease_token`, or `zx::Status::PEER_CLOSED` if the client already dropped its
    /// `LeaseToken` peer.
    pub fn unsatisfy_initial_lease(&self) -> Result<(), zx::Status> {
        let token = self.inner.initial_lease_token.as_ref().ok_or(zx::Status::BAD_STATE)?;
        self.inner.state.lock().satisfy_initial_lease_on_reach = false;
        token.unsatisfy()
    }

    /// Waits until the client drops its `ElementSchema.initial_lease_token` peer.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::BAD_STATE` if this element was registered without an
    /// `initial_lease_token`.
    pub async fn wait_until_initial_lease_dropped(&self) -> Result<(), zx::Status> {
        let token = self.inner.initial_lease_token.as_ref().ok_or(zx::Status::BAD_STATE)?;
        token.wait_until_dropped().await;
        Ok(())
    }

    /// Returns the [`FakeElementControl`] serving this element, if `element_control` was provided.
    ///
    /// Closing the client `ElementControl` channel closes opened `Status` channels only; it does
    /// not close this element's `ElementRunner` channel. Attached control tasks run on a child of
    /// the owning [`FakeTopology`]'s `Scope`, so dropping the topology or cancelling its enclosing
    /// scope closes `ElementControl` and opened `Status` channels even if this [`FakeElement`] is
    /// retained.
    pub fn control(&self) -> Option<FakeElementControl> {
        match &self.inner.control {
            ControlBacking::Attached(ctrl) => Some(ctrl.clone()),
            ControlBacking::StaticDependencies(_) => None,
        }
    }

    fn has_registered_token(&self, koid: zx::Koid) -> bool {
        match &self.inner.control {
            ControlBacking::Attached(control) => control.has_registered_token(koid),
            ControlBacking::StaticDependencies(_) => {
                self.inner.state.lock().registered_tokens.iter().any(|(k, _)| *k == koid)
            }
        }
    }

    /// Synchronously registers a dependency token on this element for validating `Topology::Lease`
    /// requests without going through `ElementControl::RegisterDependencyToken` or
    /// [`FakeElementControl::set_token_error`].
    ///
    /// When an `element_control` channel was attached, the token is registered directly in the
    /// element's [`FakeElementControl`] state (and is reflected in
    /// [`FakeElementControl::registered_token_koids`]).
    ///
    /// # Errors
    ///
    /// Returns `RegisterDependencyTokenError::AlreadyInUse` if a token with the same koid is
    /// already registered on this element, or `RegisterDependencyTokenError::Internal` if the
    /// token's koid cannot be read.
    pub fn register_dependency_token(
        &self,
        token: fpb::DependencyToken,
    ) -> Result<(), fpb::RegisterDependencyTokenError> {
        match &self.inner.control {
            ControlBacking::Attached(control) => control.register_token_direct(token),
            ControlBacking::StaticDependencies(_) => {
                let Ok(koid) = token.koid() else {
                    return Err(fpb::RegisterDependencyTokenError::Internal);
                };
                let mut state = self.inner.state.lock();
                if state.registered_tokens.iter().any(|(k, _)| *k == koid) {
                    return Err(fpb::RegisterDependencyTokenError::AlreadyInUse);
                }
                state.registered_tokens.push((koid, token));
                Ok(())
            }
        }
    }

    /// Creates and synchronously registers a new `DependencyToken` on this element.
    pub fn create_dependency_token(&self) -> fpb::DependencyToken {
        let token = fpb::DependencyToken::create();
        let duplicate =
            token.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate dependency token");
        self.register_dependency_token(duplicate).expect("fresh dependency token cannot collide");
        token
    }

    /// Sends `ElementRunner::SetLevel(level)`, updates `current_level` and any attached `Status`
    /// channels, and satisfies `initial_lease_token` if armed and `level` satisfies it.
    ///
    /// `Status` updates are published before `LEASE_SIGNAL_SATISFIED` is asserted, matching real
    /// Power Broker ordering.
    ///
    /// # Errors
    ///
    /// Returns a `fidl::Error` if an `ElementRunner` channel was attached and the `SetLevel`
    /// call fails (for example, if the client closed its `ElementRunner` endpoint).
    pub async fn set_level(&self, level: fpb::PowerLevel) -> Result<(), fidl::Error> {
        let _guard = self.inner.arbitration_lock.lock().await;
        let runner = self.inner.state.lock().runner.clone();
        if let Some(runner) = runner {
            runner.set_level(level).await?;
        }
        let (satisfy_initial, wakers) = {
            let mut state = self.inner.state.lock();
            state.level_history.push(level);
            let satisfy_initial =
                if state.satisfy_initial_lease_on_reach && self.level_satisfies_initial(level) {
                    state.satisfy_initial_lease_on_reach = false;
                    true
                } else {
                    false
                };
            let wakers: Vec<_> = state.drain_wakers().collect();
            (satisfy_initial, wakers)
        };
        if let ControlBacking::Attached(control) = &self.inner.control {
            control.set_status_level(level);
        }
        if satisfy_initial && let Some(token) = &self.inner.initial_lease_token {
            let _ = token.satisfy_if_unmodified();
        }
        for waker in wakers {
            waker.wake();
        }
        Ok(())
    }

    /// Sequentially sends `ElementRunner::SetLevel` for each level in `levels`.
    ///
    /// # Errors
    ///
    /// Returns the first `fidl::Error` encountered if an `ElementRunner::SetLevel` call fails,
    /// halting any remaining level transitions.
    pub async fn drive_levels(
        &self,
        levels: impl IntoIterator<Item = fpb::PowerLevel>,
    ) -> Result<(), fidl::Error> {
        for level in levels {
            self.set_level(level).await?;
        }
        Ok(())
    }

    /// Spawns a background task on [`fuchsia_async::Scope::current`] that sequentially drives
    /// `ElementRunner::SetLevel` for each level in `levels` and then calls [`Self::close_runner`].
    ///
    /// Returns the spawned task handle so callers can simply `.await.unwrap()` it after driving
    /// the unit under test instead of manually managing a `Scope`.
    ///
    /// Dropping the returned task before it completes cancels any remaining transitions and skips
    /// [`Self::close_runner`]; keep it alive or `.await` it for the drive to finish.
    ///
    /// # Errors
    ///
    /// The returned task resolves to the first `fidl::Error` encountered if an
    /// `ElementRunner::SetLevel` call fails, halting any remaining transitions while still calling
    /// [`Self::close_runner`].
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn_drive_levels_and_close(
        &self,
        levels: impl IntoIterator<Item = fpb::PowerLevel>,
    ) -> fasync::Task<Result<(), fidl::Error>> {
        let levels: Vec<fpb::PowerLevel> = levels.into_iter().collect();
        let element = self.clone();
        fasync::Scope::current().compute(async move {
            let result = element.drive_levels(levels).await;
            element.close_runner();
            result
        })
    }

    /// Drops this element's `ElementRunnerProxy`, closing the `ElementRunner` channel so client
    /// loops (such as `PowerElementContext::run`) terminate cleanly.
    pub fn close_runner(&self) {
        let runner = self.inner.state.lock().runner.take();
        drop(runner);
    }

    /// Waits until `expected` is observed at or after the element's current level when first
    /// polled (returning immediately if `current_level() == Some(expected)`, or once a subsequent
    /// transition reaches `expected`, even across back-to-back transitions).
    pub async fn wait_for_level(&self, expected: fpb::PowerLevel) {
        self.wait_for_level_from(expected, None).await;
    }

    async fn wait_for_level_from(&self, expected: fpb::PowerLevel, start_override: Option<usize>) {
        let mut start_index = start_override;
        self.inner
            .state
            .when(|state| {
                let start =
                    *start_index.get_or_insert_with(|| state.level_history.len().saturating_sub(1));
                if state.level_history[start..].contains(&expected) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
    }
}

struct RunnerTeardownGuard {
    element: Weak<ElementInner>,
}

impl Drop for RunnerTeardownGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.element.upgrade() {
            FakeElement { inner }.close_runner();
        }
    }
}

/// Controls whether [`FakeTopology`] automatically asserts `fpb::LEASE_SIGNAL_SATISFIED` on
/// leases or leaves them pending for explicit test control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeaseSatisfaction {
    /// Immediately assert `LEASE_SIGNAL_SATISFIED` on `Topology::Lease`, and assert it on
    /// `initial_lease_token` once [`FakeElement::set_level`] reaches or exceeds
    /// `initial_current_level` in `valid_levels` order (or on the first `set_level` when
    /// `initial_current_level` is unset, or during registration when no `element_runner` is
    /// attached).
    #[default]
    Auto,
    /// Leave `Topology::Lease` pending until [`DirectLeaseRecord::satisfy`] is called (or the
    /// client drops its `LeaseToken` or [`DirectLeaseRecord::close_token`] is called), unless
    /// `LeaseSchema.should_return_pending_lease` is `true`, and leave `initial_lease_token`
    /// unsatisfied until [`FakeElement::satisfy_initial_lease`].
    Manual,
}

/// Builder for configuring a [`FakeTopology`] before any elements or channels are created.
#[must_use = "FakeTopologyBuilder does nothing until build(), spawn(), or spawn_sync() is called"]
#[derive(Clone, Debug, Default)]
pub struct FakeTopologyBuilder {
    lease_satisfaction: LeaseSatisfaction,
    allow_unregistered_tokens: bool,
}

impl FakeTopologyBuilder {
    /// Creates a new `FakeTopologyBuilder` with strict real-broker token validation and automatic
    /// lease satisfaction (`LeaseSatisfaction::Auto`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures automatic vs. manual `LEASE_SIGNAL_SATISFIED` behavior. Defaults to
    /// [`LeaseSatisfaction::Auto`].
    pub fn lease_satisfaction(mut self, mode: LeaseSatisfaction) -> Self {
        self.lease_satisfaction = mode;
        self
    }

    /// Configures the topology to accept external unregistered `DependencyToken`s on
    /// `Topology::Lease`, ideal for unit tests that only mock `Topology::Lease` without
    /// registering elements first.
    ///
    /// Dependencies on unregistered tokens skip level validation (any `requires_level` is
    /// accepted) and are deduplicated only by token KOID, while [`FakeTopology::leases`] and
    /// [`FakeTopology::next_lease`] still record them. An empty `requires_level_by_preference` or
    /// omitted level still fails with `LeaseError::InvalidLevel`, and dependencies on registered
    /// element tokens keep strict validation.
    pub fn permissive(mut self) -> Self {
        self.allow_unregistered_tokens = true;
        self
    }

    /// Builds a [`FakeTopology`] on the current `fuchsia_async` executor scope.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn build(self) -> FakeTopology {
        FakeTopology::from_config(self.lease_satisfaction, self.allow_unregistered_tokens)
    }

    /// Builds a [`FakeTopology`] and spawns an async `TopologyProxy` connected to it.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn(self) -> (FakeTopology, fpb::TopologyProxy) {
        let topology = self.build();
        let proxy = topology.create_proxy();
        (topology, proxy)
    }

    /// Builds a [`FakeTopology`] and spawns a synchronous `TopologySynchronousProxy` connected to
    /// it.
    ///
    /// `FakeTopology` runs its server task on the `fuchsia_async` executor, so blocking calls on
    /// the returned `TopologySynchronousProxy` must run on a separate thread (for example via
    /// `fuchsia_async::unblock` or `std::thread::spawn`); calling from a single-threaded executor
    /// thread deadlocks.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn_sync(self) -> (FakeTopology, fpb::TopologySynchronousProxy) {
        let topology = self.build();
        let proxy = topology.create_sync_proxy();
        (topology, proxy)
    }
}

struct TopologyState {
    scope: fasync::Scope,
    auto_satisfy_leases: bool,
    allow_unregistered_tokens: bool,
    add_element_error: Option<fpb::AddElementError>,
    lease_error: Option<fpb::LeaseError>,
    drop_lease_requests: bool,
    next_lease_id: u64,
    active_streams: usize,
    active_service_fs: usize,
    ever_served: bool,
    elements: Vec<FakeElement>,
    leases: Vec<Arc<DirectLeaseRecord>>,
    unconsumed_leases: VecDeque<Arc<DirectLeaseRecord>>,
}

impl TopologyState {
    fn all_channels_closed(&self) -> bool {
        self.ever_served && self.active_streams == 0 && self.active_service_fs == 0
    }
}

fn decrement_and_collect_closed_wakers(
    weak: &Weak<fasync::condition::Condition<TopologyState>>,
    decrement: impl FnOnce(&mut TopologyState),
) -> Vec<Waker> {
    match weak.upgrade() {
        Some(state) => {
            let mut state = state.lock();
            decrement(&mut state);
            if state.all_channels_closed() { state.drain_wakers().collect() } else { Vec::new() }
        }
        None => Vec::new(),
    }
}

struct ServiceFsRegistrationGuard {
    weak: Weak<fasync::condition::Condition<TopologyState>>,
    released: Arc<AtomicBool>,
    _scope_task: Option<fasync::Task<()>>,
}

impl ServiceFsRegistrationGuard {
    fn upgrade(&self) -> Option<Arc<fasync::condition::Condition<TopologyState>>> {
        (!self.released.load(Ordering::Acquire)).then(|| self.weak.upgrade()).flatten()
    }
}

impl Drop for ServiceFsRegistrationGuard {
    fn drop(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            let wakers = decrement_and_collect_closed_wakers(&self.weak, |state| {
                state.active_service_fs = state.active_service_fs.saturating_sub(1);
            });
            for waker in wakers {
                waker.wake();
            }
        }
    }
}

impl Drop for TopologyState {
    fn drop(&mut self) {
        for element in &self.elements {
            element.close_runner();
        }
    }
}

enum TopologyStreamSource {
    Stream(fpb::TopologyRequestStream),
    Endpoint(ServerEnd<fpb::TopologyMarker>),
}

// Per-stream guard ensuring parked `TopologyLeaseResponder` handles created on this stream are
// evicted whenever `serve_stream` exits or is aborted on `Scope` cancellation or `FakeTopology`
// drop; without this `Drop` guard, any `TopologyLeaseResponder` left in
// `DirectLeaseRecord::pending_responder` would retain its `TopologyControlHandle`
// (`Arc<ServeInner>`), keeping the server `zx::Channel` open and leaving client `Topology::Lease`
// calls hung instead of observing `PEER_CLOSED`.
//
// Stores `Weak<DirectLeaseRecord>` directly rather than walking `TopologyState`, because dropping
// all `FakeTopology` clones brings `Arc<Condition<TopologyState>>`'s strong count to zero before
// `TopologyState::scope` drops and aborts stream tasks.
struct TopologyStreamGuard {
    source: Option<TopologyStreamSource>,
    parked_leases: Vec<Weak<DirectLeaseRecord>>,
    weak: Weak<fasync::condition::Condition<TopologyState>>,
}

impl TopologyStreamGuard {
    fn materialize_stream(&mut self) -> Option<&mut fpb::TopologyRequestStream> {
        if matches!(self.source, Some(TopologyStreamSource::Endpoint(_)))
            && let Some(TopologyStreamSource::Endpoint(server_end)) = self.source.take()
        {
            self.source = Some(TopologyStreamSource::Stream(server_end.into_stream()));
        }
        match self.source.as_mut() {
            Some(TopologyStreamSource::Stream(stream)) => Some(stream),
            _ => None,
        }
    }
}

impl Drop for TopologyStreamGuard {
    fn drop(&mut self) {
        // Drop the request stream before evicting parked responders so the server channel closes
        // cleanly even when the stream task is aborted at an `.await` point.
        drop(self.source.take());
        for weak_lease in self.parked_leases.drain(..) {
            if let Some(record) = weak_lease.upgrade() {
                drop(record.pending_responder.lock().take());
            }
        }
        let wakers = decrement_and_collect_closed_wakers(&self.weak, |state| {
            state.active_streams = state.active_streams.saturating_sub(1);
        });
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Fake server for `fuchsia.power.broker/Topology`.
///
/// Use [`FakeTopology::builder`] to customize lease satisfaction or permissive token validation
/// before creating channels.
///
/// Dropping all clones of a `FakeTopology` or cancelling its enclosing `Scope` aborts its server
/// tasks and closes its `Topology`, attached `FakeElementControl` (and opened `Status`), and
/// `ElementRunner` channels. Dropping all clones of a `FakeTopology` also closes unretained
/// `LeaseToken` server handles (cancelling the enclosing `Scope` while `FakeTopology` remains alive
/// keeps them open); retaining a [`FakeElement`] keeps its `initial_lease_token` server handle open
/// until dropped, and retaining an `Arc<`[`DirectLeaseRecord`]`>` keeps its `LeaseToken` server
/// handle open until dropped or [`DirectLeaseRecord::close_token`] is called.
/// Dropping an individual element's `ElementControl` channel closes only the `Status` channels
/// opened via that `ElementControl`.
#[must_use = "dropping FakeTopology aborts its server tasks and closes its channels"]
#[derive(Clone)]
pub struct FakeTopology {
    state: Arc<fasync::condition::Condition<TopologyState>>,
}

impl Default for FakeTopology {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FakeTopology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        let element_names: Vec<&str> =
            state.elements.iter().map(|element| element.name()).collect();
        f.debug_struct("FakeTopology")
            .field("elements", &element_names)
            .field("lease_count", &state.leases.len())
            .finish()
    }
}

impl FakeTopology {
    /// Returns a [`FakeTopologyBuilder`] for configuring a new `FakeTopology`.
    pub fn builder() -> FakeTopologyBuilder {
        FakeTopologyBuilder::new()
    }

    fn from_config(lease_satisfaction: LeaseSatisfaction, allow_unregistered_tokens: bool) -> Self {
        Self {
            state: Arc::new(fasync::condition::Condition::new(TopologyState {
                scope: fasync::Scope::new(),
                auto_satisfy_leases: matches!(lease_satisfaction, LeaseSatisfaction::Auto),
                allow_unregistered_tokens,
                add_element_error: None,
                lease_error: None,
                drop_lease_requests: false,
                next_lease_id: 1,
                active_streams: 0,
                active_service_fs: 0,
                ever_served: false,
                elements: Vec::new(),
                leases: Vec::new(),
                unconsumed_leases: VecDeque::new(),
            })),
        }
    }

    /// Creates a new `FakeTopology` with default configuration.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time; dropping all clones of this `FakeTopology` or cancelling that enclosing scope aborts
    /// its server tasks and closes its `Topology` and element channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn new() -> Self {
        Self::builder().build()
    }

    /// Spawns a default `FakeTopology` and returns `(Self, TopologyProxy)`.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn() -> (Self, fpb::TopologyProxy) {
        Self::builder().spawn()
    }

    /// Creates a new `TopologyProxy` connected to this server.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn create_proxy(&self) -> fpb::TopologyProxy {
        let (proxy, stream) = create_proxy_and_stream::<fpb::TopologyMarker>();
        self.serve_stream(stream);
        proxy
    }

    /// Creates a new `TopologySynchronousProxy` connected to this server.
    ///
    /// `FakeTopology` runs its server task on its capturing `fuchsia_async` executor, so blocking
    /// calls on the returned `TopologySynchronousProxy` must run on a separate thread (for example
    /// via `fuchsia_async::unblock` or `std::thread::spawn`); calling from a single-threaded
    /// executor thread deadlocks. May be called from non-executor threads.
    pub fn create_sync_proxy(&self) -> fpb::TopologySynchronousProxy {
        let client_end = self.create_client_end();
        fpb::TopologySynchronousProxy::new(client_end.into_channel())
    }

    /// Creates a new `ClientEnd<TopologyMarker>` connected to this server.
    ///
    /// May be called from non-executor threads; binding the server end is deferred onto this
    /// topology's internal `Scope`. If that scope is already closed (or all clones of this
    /// `FakeTopology` are dropped before binding), the returned `ClientEnd` observes
    /// `PEER_CLOSED`. Note that closing all served `Topology` channels and `ServiceFs`
    /// registrations causes [`Self::wait_for_element`], [`Self::wait_for_element_level`]
    /// (pre-registration), and [`Self::next_lease`] to panic immediately; if a test disconnects
    /// and reconnects lazily, keep another channel or `ServiceFs` registration active or use
    /// [`Self::try_wait_for_element`] / [`Self::try_next_lease`].
    pub fn create_client_end(&self) -> ClientEnd<fpb::TopologyMarker> {
        let (client_end, server_end) = create_endpoints::<fpb::TopologyMarker>();
        self.serve_source(TopologyStreamSource::Endpoint(server_end));
        client_end
    }

    /// Registers `fuchsia.power.broker.Topology` on `dir`.
    ///
    /// The registered service closure holds only a weak reference to this `FakeTopology`, so
    /// callers must keep at least one clone alive while `dir` serves connections; dropping all
    /// clones closes active channels and causes subsequent connection attempts on `dir` to drop
    /// incoming channels immediately.
    ///
    /// The registration counts as an open `Topology` source until `dir`'s `ServiceFs` drops its
    /// service entry or this topology's `Scope` is cancelled, so [`Self::wait_for_element`],
    /// [`Self::wait_for_element_level`] (pre-registration), and [`Self::next_lease`] keep waiting
    /// instead of panicking while it is alive, even with no connected clients.
    pub fn add_to_service_fs<Obj>(&self, dir: &mut ServiceFsDir<'_, Obj>)
    where
        Obj: ServiceObjTrait + From<Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>>,
        Obj::Output: 'static,
    {
        let scope = {
            let mut state = self.state.lock();
            state.active_service_fs += 1;
            state.ever_served = true;
            state.scope.to_handle()
        };
        let weak = Arc::downgrade(&self.state);
        let released = Arc::new(AtomicBool::new(false));
        let scope_guard = ServiceFsRegistrationGuard {
            weak: weak.clone(),
            released: released.clone(),
            _scope_task: None,
        };
        let scope_task = scope.compute(async move {
            let _guard = scope_guard;
            std::future::pending::<()>().await;
        });
        let fs_guard = ServiceFsRegistrationGuard { weak, released, _scope_task: Some(scope_task) };
        dir.add_service_at(
            fpb::TopologyMarker::PROTOCOL_NAME,
            Box::new(move |channel| {
                if let Some(state) = fs_guard.upgrade() {
                    Self { state }
                        .serve_stream(ServerEnd::<fpb::TopologyMarker>::new(channel).into_stream());
                }
                None
            }) as Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>,
        );
    }

    /// Serves a `TopologyRequestStream` on this fake's internal `Scope`.
    ///
    /// Note that closing all served `Topology` channels and `ServiceFs` registrations causes
    /// [`Self::wait_for_element`], [`Self::wait_for_element_level`] (pre-registration), and
    /// [`Self::next_lease`] to panic immediately; use [`Self::try_wait_for_element`] or
    /// [`Self::try_next_lease`] for disconnect-tolerant watchers.
    pub fn serve_stream(&self, stream: fpb::TopologyRequestStream) {
        self.serve_source(TopologyStreamSource::Stream(stream));
    }

    fn serve_source(&self, source: TopologyStreamSource) {
        let scope = {
            let mut state = self.state.lock();
            state.active_streams += 1;
            state.ever_served = true;
            state.scope.to_handle()
        };
        let weak = Arc::downgrade(&self.state);
        // Construct the guard before `Scope::spawn` so cleanup still runs if the scope is already
        // closed or cancelled before the task is first polled.
        let mut guard = TopologyStreamGuard {
            source: Some(source),
            parked_leases: Vec::new(),
            weak: weak.clone(),
        };
        scope.spawn(async move {
            loop {
                let next_req = guard
                    .materialize_stream()
                    .expect("source stays Some until guard drops")
                    .next()
                    .await;
                let Some(Ok(request)) = next_req else {
                    break;
                };
                let Some(state) = weak.upgrade() else {
                    break;
                };
                let topology = Self { state };
                match request {
                    fpb::TopologyRequest::AddElement { payload, responder } => {
                        let reply = topology.handle_add_element(payload);
                        let _ = responder.send(reply);
                    }
                    fpb::TopologyRequest::Lease { payload, responder } => {
                        if let Some(parked) = topology.handle_lease(payload, responder) {
                            guard.parked_leases.retain(|lease| {
                                lease
                                    .upgrade()
                                    .is_some_and(|record| record.pending_responder.lock().is_some())
                            });
                            guard.parked_leases.push(parked);
                        }
                    }
                    fpb::TopologyRequest::_UnknownMethod { ordinal, .. } => {
                        log::warn!("FakeTopology ignoring unknown method ordinal: {ordinal}");
                    }
                }
            }
        });
    }

    /// Handles `Topology::AddElement` requests by wiring attached `ElementControl` and
    /// `ElementRunner` channels and registering the new [`FakeElement`]. Returns an
    /// `AddElementError` when configured via [`Self::set_add_element_error`] or
    /// `AddElementError::Invalid` when any entry in `dependencies` is invalid or duplicated.
    fn handle_add_element(&self, payload: fpb::ElementSchema) -> Result<(), fpb::AddElementError> {
        self.register_element(payload, true).map(|_| ())
    }

    /// Synchronously registers an element on this fake topology without going through FIDL or
    /// [`Self::set_add_element_error`], returning its [`FakeElement`] handle.
    ///
    /// Attached `element_control` servers run on a child of this topology's `Scope` (not the
    /// caller's task scope), so dropping the topology or cancelling its enclosing `Scope` closes
    /// `ElementControl` and opened `Status` channels even when the returned [`FakeElement`] is
    /// kept alive. Must be called from within the context of an active `fuchsia_async` executor
    /// whenever channel endpoints (`element_control` or `element_runner`) are provided.
    ///
    /// # Errors
    ///
    /// Returns `AddElementError::Invalid` when any entry in `payload.dependencies` is invalid or
    /// duplicated.
    pub fn add_element(
        &self,
        payload: fpb::ElementSchema,
    ) -> Result<FakeElement, fpb::AddElementError> {
        self.register_element(payload, false)
    }

    /// Synchronously registers a simple element with `name`, `valid_levels`, and
    /// `initial_current_level`, returning its [`FakeElement`] handle.
    pub fn add_simple_element(
        &self,
        name: &str,
        valid_levels: &[fpb::PowerLevel],
        initial_level: fpb::PowerLevel,
    ) -> FakeElement {
        self.add_element(fpb::ElementSchema {
            element_name: Some(name.to_string()),
            initial_current_level: Some(initial_level),
            valid_levels: Some(valid_levels.to_vec()),
            ..Default::default()
        })
        .expect("simple element schema cannot fail")
    }

    fn register_element(
        &self,
        payload: fpb::ElementSchema,
        check_error_injection: bool,
    ) -> Result<FakeElement, fpb::AddElementError> {
        let (auto_satisfy_leases, scope) = {
            let state = self.state.lock();
            if check_error_injection && let Some(err) = state.add_element_error {
                return Err(err);
            }
            (state.auto_satisfy_leases, state.scope.to_handle())
        };

        let name = payload.element_name.unwrap_or_default();
        let initial_level = payload.initial_current_level;
        let valid_levels = payload.valid_levels.unwrap_or_default();
        let dependencies: Vec<RecordedLevelDependency> = payload
            .dependencies
            .iter()
            .flatten()
            .map(RecordedLevelDependency::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| fpb::AddElementError::Invalid)?;
        if dependencies
            .iter()
            .enumerate()
            .any(|(i, dep)| dependencies[..i].iter().any(|prev| prev.same_identity(dep)))
        {
            return Err(fpb::AddElementError::Invalid);
        }

        let runner = payload.element_runner.map(|client_end| client_end.into_proxy());
        let has_runner = runner.is_some();
        let initial_lease_token = payload.initial_lease_token.map(ServerLeaseToken::new);

        let control = match payload.element_control {
            Some(server_end) => {
                let ctrl = FakeElementControl::with_initial_state(
                    scope.new_child(),
                    initial_level,
                    dependencies,
                );
                ctrl.serve_stream(server_end.into_stream());
                ControlBacking::Attached(ctrl)
            }
            None => ControlBacking::StaticDependencies(dependencies),
        };

        if payload.lessor_channel.is_some() {
            log::warn!("FakeTopology ignoring deprecated ElementSchema.lessor_channel");
        }

        let satisfy_initial_lease_on_reach =
            match (auto_satisfy_leases, &initial_lease_token, has_runner) {
                (true, Some(_), true) => true,
                (true, Some(lease_token), false) => {
                    let _ = lease_token.satisfy();
                    false
                }
                _ => false,
            };

        let element = FakeElement {
            inner: Arc::new(ElementInner {
                name,
                initial_level,
                valid_levels,
                initial_lease_token,
                control,
                arbitration_lock: AsyncMutex::new(()),
                state: fasync::condition::Condition::new(ElementState {
                    level_history: initial_level.into_iter().collect(),
                    runner,
                    registered_tokens: Vec::new(),
                    satisfy_initial_lease_on_reach,
                }),
            }),
        };

        if has_runner {
            let guard = RunnerTeardownGuard { element: Arc::downgrade(&element.inner) };
            scope.spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
        }
        let wakers: Vec<_> = {
            let mut state = self.state.lock();
            state.elements.push(element.clone());
            state.drain_wakers().collect()
        };
        for waker in wakers {
            waker.wake();
        }

        Ok(element)
    }

    fn validate_lease(
        state: &TopologyState,
        payload: fpb::LeaseSchema,
    ) -> Result<
        (fpb::LeaseToken, String, Option<bool>, Vec<RecordedLeaseDependency>),
        fpb::LeaseError,
    > {
        if let Some(err) = state.lease_error {
            return Err(err);
        }
        let Some(server_token) = payload.lease_token else {
            return Err(fpb::LeaseError::InvalidArgument);
        };
        let Some(lease_name) = payload.lease_name else {
            return Err(fpb::LeaseError::InvalidArgument);
        };
        let Some(deps_fidl) = payload.dependencies.filter(|deps| !deps.is_empty()) else {
            return Err(fpb::LeaseError::InvalidArgument);
        };
        for dep in &deps_fidl {
            if dep.requires_level.is_none() && dep.requires_level_by_preference.is_none() {
                return Err(fpb::LeaseError::InvalidLevel);
            }
        }
        let recorded_deps: Vec<RecordedLeaseDependency> = deps_fidl
            .into_iter()
            .map(RecordedLeaseDependency::try_from)
            .collect::<Result<_, _>>()?;

        // Lock order: `TopologyState` -> `ElementControlState` and `TopologyState` -> `ElementState`
        // (never acquire in reverse inside `FakeElementControl` or `FakeElement`).
        let mut seen_elements: Vec<&FakeElement> = Vec::with_capacity(recorded_deps.len());
        let mut seen_tokens: Vec<zx::Koid> = Vec::with_capacity(recorded_deps.len());
        for dep in &recorded_deps {
            if seen_tokens.contains(&dep.requires_token_koid) {
                return Err(fpb::LeaseError::InvalidArgument);
            }
            seen_tokens.push(dep.requires_token_koid);
            let matching_element = state
                .elements
                .iter()
                .rfind(|element| element.has_registered_token(dep.requires_token_koid));
            let Some(element) = matching_element else {
                if !state.allow_unregistered_tokens {
                    return Err(fpb::LeaseError::NotAuthorized);
                }
                if let Some(preferences) = &dep.requires_level_by_preference
                    && preferences.is_empty()
                {
                    return Err(fpb::LeaseError::InvalidLevel);
                }
                continue;
            };
            if seen_elements.iter().any(|existing| Arc::ptr_eq(&existing.inner, &element.inner)) {
                return Err(fpb::LeaseError::InvalidArgument);
            }
            if dep.effective_level(element.valid_levels()).is_none() {
                return Err(fpb::LeaseError::InvalidLevel);
            }
            seen_elements.push(element);
        }

        Ok((server_token, lease_name, payload.should_return_pending_lease, recorded_deps))
    }

    fn handle_lease(
        &self,
        payload: fpb::LeaseSchema,
        responder: fpb::TopologyLeaseResponder,
    ) -> Option<Weak<DirectLeaseRecord>> {
        let (record, parked_weak, parked_scope, immediate_responder, wakers) = {
            let mut state = self.state.lock();
            if state.drop_lease_requests {
                drop(state);
                drop(responder);
                return None;
            }
            let (server_token, lease_name, should_return_pending_lease, recorded_deps) =
                match Self::validate_lease(&state, payload) {
                    Ok(validated) => validated,
                    Err(err) => {
                        drop(state);
                        let _ = responder.send(Err(err));
                        return None;
                    }
                };

            let auto_satisfy = state.auto_satisfy_leases;
            let return_immediately = auto_satisfy || should_return_pending_lease.unwrap_or(false);
            let (immediate_responder, parked_responder) =
                if return_immediately { (Some(responder), None) } else { (None, Some(responder)) };
            // Assert LEASE_SIGNAL_SATISFIED before publishing `record` so next_lease() waiters
            // and leases() observers never see an unsatisfied auto-satisfied token.
            if auto_satisfy {
                let _ = server_token.signal_peer(
                    zx::Signals::NONE,
                    zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                );
            }
            let server_token_state =
                Arc::new(fasync::condition::Condition::new(DirectLeaseToken {
                    token: Some(server_token),
                    registration: None,
                    active_waiters: 0,
                    peer_closed: false,
                }));
            let id = state.next_lease_id;
            state.next_lease_id += 1;
            let record = Arc::new(DirectLeaseRecord {
                id,
                lease_name,
                should_return_pending_lease,
                dependencies: recorded_deps,
                server_token: server_token_state,
                pending_responder: Mutex::new(parked_responder),
            });
            let parked_weak = (!return_immediately).then(|| Arc::downgrade(&record));
            let parked_scope = (!return_immediately).then(|| state.scope.to_handle());
            state.leases.push(record.clone());
            state.unconsumed_leases.push_back(record.clone());
            let wakers: Vec<_> = state.drain_wakers().collect();
            (record, parked_weak, parked_scope, immediate_responder, wakers)
        };
        for waker in wakers {
            waker.wake();
        }

        if let Some(scope) = parked_scope {
            scope.spawn(async move {
                record.wait_until_dropped().await;
                if let Some(responder) = record.pending_responder.lock().take() {
                    let _ = responder.send(Ok(()));
                }
            });
        }
        if let Some(responder) = immediate_responder {
            let _ = responder.send(Ok(()));
        }
        parked_weak
    }

    /// Sets the error to be returned by `Topology::AddElement`.
    pub fn set_add_element_error(&self, error: Option<fpb::AddElementError>) {
        self.state.lock().add_element_error = error;
    }

    /// Configures `Topology::Lease` error injection.
    pub fn set_lease_error(&self, error: Option<fpb::LeaseError>) {
        self.state.lock().lease_error = error;
    }

    /// Configures whether incoming `Topology::Lease` requests drop their responder without
    /// replying (closing the caller's channel to simulate a FIDL error).
    ///
    /// Dropped requests are not recorded: they never appear in [`Self::leases`] or
    /// [`Self::next_lease`], and their `LeaseToken` server end is closed immediately. If no other
    /// `Topology` channels or `ServiceFs` registrations remain open, closing the caller's channel
    /// causes [`Self::wait_for_element`], [`Self::wait_for_element_level`] (pre-registration), and
    /// [`Self::next_lease`] to panic (use [`Self::try_wait_for_element`] / [`Self::try_next_lease`]
    /// if callers reconnect lazily).
    pub fn set_drop_lease_requests(&self, drop_requests: bool) {
        self.state.lock().drop_lease_requests = drop_requests;
    }

    /// Returns `true` if an element with the given name has been registered.
    pub fn has_element(&self, name: &str) -> bool {
        self.state.lock().elements.iter().any(|element| element.name() == name)
    }

    /// Returns the most recently registered [`FakeElement`] with the given name, if any.
    pub fn element(&self, name: &str) -> Option<FakeElement> {
        self.state.lock().elements.iter().rfind(|element| element.name() == name).cloned()
    }

    /// Returns all registered [`FakeElement`] instances.
    pub fn elements(&self) -> Vec<FakeElement> {
        self.state.lock().elements.clone()
    }

    async fn wait_for_element_with_registration(
        &self,
        name: &str,
    ) -> Result<(FakeElement, bool), Vec<String>> {
        let mut waited = false;
        self.state
            .when(|state| {
                if let Some(element) =
                    state.elements.iter().rfind(|element| element.name() == name).cloned()
                {
                    return Poll::Ready(Ok((element, waited)));
                }
                if state.all_channels_closed() {
                    return Poll::Ready(Err(state
                        .elements
                        .iter()
                        .map(|element| element.name().to_string())
                        .collect()));
                }
                waited = true;
                Poll::Pending
            })
            .await
    }

    /// Waits until an element with `name` is registered via `Topology::AddElement`, returning `None`
    /// if all served `Topology` channels and `ServiceFs` registrations close before it arrives.
    pub async fn try_wait_for_element(&self, name: &str) -> Option<FakeElement> {
        self.wait_for_element_with_registration(name).await.ok().map(|(element, _)| element)
    }

    /// Waits until an element with the given name is registered via `Topology::AddElement`,
    /// returning the most recently registered match.
    ///
    /// # Panics
    ///
    /// Panics if all served `Topology` channels and `ServiceFs` registrations close before `name`
    /// is registered. If no channel or `ServiceFs` registration has been served yet, this remains
    /// pending until `name` is registered or all subsequently served channels close.
    pub async fn wait_for_element(&self, name: &str) -> FakeElement {
        match self.wait_for_element_with_registration(name).await {
            Ok((element, _)) => element,
            Err(registered) => panic!(
                "FakeTopology channels closed before element '{name}' was registered (registered: {registered:?})"
            ),
        }
    }

    /// Waits until element `name` is registered and reaches `expected` power level.
    ///
    /// If `name` is already registered when first polled, this follows [`FakeElement::wait_for_level`]
    /// semantics (matching `current_level` or any subsequent transition). If `name` is registered
    /// after first poll, any level recorded from registration onward (including
    /// `initial_current_level` and back-to-back transitions before re-poll) satisfies the wait.
    ///
    /// # Panics
    ///
    /// Panics if all served `Topology` channels and `ServiceFs` registrations close before `name`
    /// is registered. If no channel or `ServiceFs` registration has been served yet, this remains
    /// pending until `name` is registered or all subsequently served channels close.
    pub async fn wait_for_element_level(&self, name: &str, expected: fpb::PowerLevel) {
        let (element, waited_for_registration) = match self
            .wait_for_element_with_registration(name)
            .await
        {
            Ok(res) => res,
            Err(registered) => panic!(
                "FakeTopology channels closed before element '{name}' was registered (registered: {registered:?})"
            ),
        };
        element.wait_for_level_from(expected, waited_for_registration.then_some(0)).await;
    }

    /// Returns all [`DirectLeaseRecord`]s created via `Topology::Lease`.
    pub fn leases(&self) -> Vec<Arc<DirectLeaseRecord>> {
        self.state.lock().leases.clone()
    }

    /// Returns all currently active [`DirectLeaseRecord`]s created via `Topology::Lease`.
    pub fn active_leases(&self) -> Vec<Arc<DirectLeaseRecord>> {
        self.state.lock().leases.iter().filter(|lease| lease.is_active()).cloned().collect()
    }

    /// Returns `true` if at least one active `Topology::Lease` has `lease_name == name`.
    pub fn is_lease_active(&self, lease_name: &str) -> bool {
        self.state
            .lock()
            .leases
            .iter()
            .any(|lease| lease.lease_name() == lease_name && lease.is_active())
    }

    async fn next_lease_or_closed(&self) -> Result<Arc<DirectLeaseRecord>, usize> {
        self.state
            .when(|state| {
                if let Some(lease) = state.unconsumed_leases.pop_front() {
                    return Poll::Ready(Ok(lease));
                }
                if state.all_channels_closed() {
                    return Poll::Ready(Err(state.leases.len()));
                }
                Poll::Pending
            })
            .await
    }

    /// Awaits the next `Topology::Lease` request in FIFO order, returning `None` if all served
    /// `Topology` channels and `ServiceFs` registrations close before another lease arrives.
    pub async fn try_next_lease(&self) -> Option<Arc<DirectLeaseRecord>> {
        self.next_lease_or_closed().await.ok()
    }

    /// Awaits the next `Topology::Lease` request in FIFO order.
    ///
    /// # Panics
    ///
    /// Panics if all served `Topology` channels and `ServiceFs` registrations close before another
    /// lease request arrives. If no channel or `ServiceFs` registration has been served yet, this
    /// remains pending until a lease arrives or all subsequently served channels close.
    pub async fn next_lease(&self) -> Arc<DirectLeaseRecord> {
        match self.next_lease_or_closed().await {
            Ok(lease) => lease,
            Err(recorded_leases) => panic!(
                "FakeTopology channels closed before another Topology::Lease arrived (recorded leases: {recorded_leases})"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::BasicElementRunner;
    use fidl::endpoints::{Proxy, create_request_stream};
    use fuchsia_component::client::connect_to_protocol_at_dir_root;
    use fuchsia_component::server::ServiceFs;
    use std::pin::pin;
    use test_case::test_case;

    struct WiredElementChannels {
        control_proxy: fpb::ElementControlProxy,
        status_proxy: fpb::StatusProxy,
        runner_stream: fpb::ElementRunnerRequestStream,
    }

    async fn register_wired_element(
        proxy: &fpb::TopologyProxy,
        name: &str,
    ) -> WiredElementChannels {
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (runner_client, runner_stream) = create_request_stream::<fpb::ElementRunnerMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some(name.to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        control_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(0));

        WiredElementChannels { control_proxy, status_proxy, runner_stream }
    }

    async fn assert_wired_channels_closed(
        proxy: &fpb::TopologyProxy,
        mut channels: WiredElementChannels,
    ) {
        assert!(proxy.add_element(fpb::ElementSchema::default()).await.unwrap_err().is_closed());
        assert!(
            channels
                .control_proxy
                .register_dependency_token(fpb::DependencyToken::create())
                .await
                .unwrap_err()
                .is_closed()
        );
        assert!(channels.status_proxy.watch_power_level().await.unwrap_err().is_closed());
        assert!(channels.runner_stream.next().await.is_none());
    }

    // Verify FakeTopology::AddElement registration and FakeElement manual level controls.
    #[fuchsia::test]
    async fn topology_add_element_and_manual_levels() {
        let (topology, proxy) = FakeTopology::spawn();
        let (runner, runner_client) = BasicElementRunner::spawn();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();

        // Verify AddElement registers the element and wakes wait_for_element / lookup helpers.
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("test_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let element = topology.wait_for_element("test_elem").await;
        assert!(topology.has_element("test_elem"));
        assert_eq!(topology.elements().len(), 1);
        assert_eq!(element.initial_level(), Some(0));
        assert_eq!(element.valid_levels(), &[0, 1, 2]);
        assert_eq!(element.current_level(), Some(0));

        // Verify FakeElement::drive_levels drives ElementRunner::SetLevel and attached Status channels.
        let control_proxy = control_client.into_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        control_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(0));

        element.drive_levels([1, 2]).await.unwrap();
        element.wait_for_level(2).await;
        runner.wait_for_level(2).await;
        assert_eq!(runner.level_history(), vec![1, 2]);
        assert_eq!(element.level_history(), vec![0, 1, 2]);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(2));

        // Verify close_runner drops the ElementRunner client channel without failing set_level.
        element.close_runner();
        element.set_level(3).await.unwrap();
        assert_eq!(element.current_level(), Some(3));
        assert_eq!(runner.level_history(), vec![1, 2]);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(3));
    }

    // Verify FakeTopology ServiceFs registration, AddElement error injection, and ServiceFs
    // teardown when FakeTopology drops.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_service_fs_integration() {
        // Verify add_to_service_fs serves Topology over ServiceFs.
        let topology = FakeTopology::new();
        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());

        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());

        // Verify set_add_element_error injects the configured AddElementError.
        let dir_proxy = dir_client.into_proxy();
        let proxy = connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        topology.set_add_element_error(Some(fpb::AddElementError::Invalid));
        assert_eq!(
            proxy.add_element(fpb::ElementSchema::default()).await.unwrap(),
            Err(fpb::AddElementError::Invalid)
        );

        // Verify clearing the error allows AddElement registration over ServiceFs.
        topology.set_add_element_error(None);
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("svc_elem".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert!(topology.has_element("svc_elem"));

        // Verify dropping a short-lived ServiceFs client proxy does not panic parked
        // wait_for_element / next_lease futures while ServiceFs is still serving, and return an
        // already-established second proxy to verify drop(topology) closes active ServiceFs channels.
        let proxy2 = {
            let mut wait_second = pin!(topology.wait_for_element("svc_elem_2"));
            let mut wait_lease = pin!(topology.next_lease());
            assert!(futures::poll!(&mut wait_second).is_pending());
            assert!(futures::poll!(&mut wait_lease).is_pending());
            drop(proxy);
            let mut drain = std::future::pending::<()>();
            assert!(fasync::TestExecutor::poll_until_stalled(&mut drain).await.is_pending());
            assert!(futures::poll!(&mut wait_second).is_pending());
            assert!(futures::poll!(&mut wait_lease).is_pending());

            let proxy2 =
                connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
            proxy2
                .add_element(fpb::ElementSchema {
                    element_name: Some("svc_elem_2".to_string()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(wait_second.await.name(), "svc_elem_2");
            proxy2
        };

        // Verify dropping FakeTopology while ServiceFs is serving closes active proxies and drops
        // subsequent connection attempts.
        drop(topology);
        assert!(proxy2.add_element(fpb::ElementSchema::default()).await.unwrap_err().is_closed());
        let post_drop_proxy =
            connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        assert!(
            post_drop_proxy
                .add_element(fpb::ElementSchema::default())
                .await
                .unwrap_err()
                .is_closed()
        );
    }

    // Verify dropping FakeTopology closes all wired channels (including ElementRunner) even when a
    // FakeElement clone is still retained.
    #[fuchsia::test]
    async fn topology_drop_closes_channels_even_with_retained_element() {
        let (topology, proxy) = FakeTopology::spawn();
        let channels = register_wired_element(&proxy, "drop_elem").await;
        let retained = topology.wait_for_element("drop_elem").await;

        drop(topology);
        assert_wired_channels_closed(&proxy, channels).await;
        drop(retained);
    }

    // Verify cancelling an enclosing Scope while FakeTopology is alive closes Topology and all
    // attached element channels (including ElementRunner).
    #[fuchsia::test]
    async fn topology_scope_cancellation_closes_channels() {
        let parent_scope = fasync::Scope::new();
        let (scoped_topology, scoped_proxy) =
            parent_scope.compute(async { FakeTopology::spawn() }).await;
        let channels = register_wired_element(&scoped_proxy, "scoped_elem").await;

        parent_scope.cancel().await;
        assert_wired_channels_closed(&scoped_proxy, channels).await;
        drop(scoped_topology);
    }

    // Verify AddElement rejects malformed and duplicate initial LevelDependency entries.
    #[fuchsia::test]
    async fn topology_add_element_rejects_invalid_and_duplicate_dependencies() {
        let (topology, proxy) = FakeTopology::spawn();
        let token = fpb::DependencyToken::create();
        let make_dep = || fpb::LevelDependency {
            dependent_level: Some(1),
            requires_token: Some(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            requires_level_by_preference: Some(vec![2, 1]),
            ..Default::default()
        };

        // Verify missing or empty LevelDependency fields return AddElementError::Invalid.
        let invalid_deps = [
            fpb::LevelDependency { dependent_level: None, ..make_dep() },
            fpb::LevelDependency { requires_token: None, ..make_dep() },
            fpb::LevelDependency { requires_level_by_preference: None, ..make_dep() },
            fpb::LevelDependency { requires_level_by_preference: Some(vec![]), ..make_dep() },
        ];
        for dep in invalid_deps {
            assert_eq!(
                proxy
                    .add_element(fpb::ElementSchema {
                        element_name: Some("invalid_elem".to_string()),
                        dependencies: Some(vec![dep]),
                        ..Default::default()
                    })
                    .await
                    .unwrap(),
                Err(fpb::AddElementError::Invalid)
            );
        }

        // Verify duplicate initial dependencies (matching on first preferred level) return
        // AddElementError::Invalid without registering the element.
        assert_eq!(
            proxy
                .add_element(fpb::ElementSchema {
                    element_name: Some("dup_dep_elem".to_string()),
                    dependencies: Some(vec![
                        make_dep(),
                        fpb::LevelDependency {
                            requires_level_by_preference: Some(vec![2]),
                            ..make_dep()
                        },
                    ]),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Err(fpb::AddElementError::Invalid)
        );
        assert!(topology.elements().is_empty());
    }

    // Verify minimal ElementSchema omitting element_control, initial_current_level, and
    // valid_levels preserves static dependencies and closes any deprecated lessor_channel.
    #[fuchsia::test]
    async fn topology_minimal_schema_static_deps_and_drops_lessor_channel() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = fpb::DependencyToken::create();
        let dep_koid = dep_token.koid().unwrap();
        let (lessor_client, lessor_server) = create_endpoints::<fpb::LessorMarker>();

        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("minimal".to_string()),
                dependencies: Some(vec![fpb::LevelDependency {
                    dependent_level: Some(1),
                    requires_token: Some(dep_token),
                    requires_level_by_preference: Some(vec![1]),
                    ..Default::default()
                }]),
                lessor_channel: Some(lessor_server),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let minimal = topology.element("minimal").unwrap();
        assert_eq!(minimal.initial_level(), None);
        assert_eq!(minimal.current_level(), None);
        assert!(minimal.valid_levels().is_empty());
        assert!(minimal.control().is_none());
        assert_eq!(
            minimal.dependencies(),
            vec![RecordedLevelDependency {
                dependent_level: 1,
                requires_token_koid: dep_koid,
                requires_level_by_preference: vec![1],
                remove_with_required_element: None,
            }]
        );
        assert!(lessor_client.into_proxy().lease(1).await.unwrap_err().is_closed());
    }

    // Verify FakeElement::dependencies reflects dynamic AddDependency and RemoveDependency calls.
    #[fuchsia::test]
    async fn topology_element_dependencies_reflect_live_updates() {
        let (topology, proxy) = FakeTopology::spawn();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("live_deps".to_string()),
                element_control: Some(control_server),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let element = topology.element("live_deps").unwrap();
        let control_proxy = control_client.into_proxy();
        let dep_token = fpb::DependencyToken::create();
        let make_dep = || fpb::LevelDependency {
            dependent_level: Some(1),
            requires_token: Some(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            requires_level_by_preference: Some(vec![2]),
            ..Default::default()
        };

        control_proxy.add_dependency(make_dep()).await.unwrap().unwrap();
        assert_eq!(element.dependencies().len(), 1);
        control_proxy.remove_dependency(make_dep()).await.unwrap().unwrap();
        assert!(element.dependencies().is_empty());
    }

    // Verify duplicate element names preserve all entries in elements() while element() and
    // wait_for_element() return the most recent registration.
    #[fuchsia::test]
    async fn topology_duplicate_element_names_return_latest() {
        let (topology, proxy) = FakeTopology::spawn();
        for initial_level in [0, 7] {
            proxy
                .add_element(fpb::ElementSchema {
                    element_name: Some("dup_name".to_string()),
                    initial_current_level: Some(initial_level),
                    ..Default::default()
                })
                .await
                .unwrap()
                .unwrap();
        }

        assert_eq!(topology.elements().len(), 2);
        assert_eq!(topology.element("dup_name").unwrap().initial_level(), Some(7));
        assert_eq!(topology.wait_for_element("dup_name").await.initial_level(), Some(7));
    }

    // Verify FakeElement::wait_for_level resolves when back-to-back drive_levels transitions pass
    // through the expected level.
    #[fuchsia::test]
    async fn topology_wait_for_level_across_back_to_back_transitions() {
        let (topology, proxy) = FakeTopology::spawn();
        let (_runner, runner_client) = BasicElementRunner::spawn();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("fast_elem".to_string()),
                initial_current_level: Some(0),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let element = topology.wait_for_element("fast_elem").await;
        let mut wait_1 = pin!(element.wait_for_level(1));
        assert!(futures::poll!(&mut wait_1).is_pending());
        element.drive_levels([1, 2]).await.unwrap();
        wait_1.await;
        assert_eq!(element.current_level(), Some(2));
    }

    // Verify pending waiter wakeups, historical level filtering, inspection helpers, and error
    // paths in FakeTopology and FakeElement.
    #[fuchsia::test]
    async fn topology_pending_waiters_and_error_paths() {
        // Verify FakeTopology::spawn, create_client_end, and error clearing on AddElement.
        let (topology, proxy) = FakeTopology::spawn();
        topology.set_add_element_error(Some(fpb::AddElementError::Invalid));
        assert_eq!(
            proxy.add_element(fpb::ElementSchema::default()).await.unwrap(),
            Err(fpb::AddElementError::Invalid)
        );
        assert!(topology.element("late_elem").is_none());

        topology.set_add_element_error(None);
        let client_proxy = topology.create_client_end().into_proxy();

        // Verify wait_for_element parks Poll::Pending until AddElement registers the element.
        let mut wait_element = pin!(topology.wait_for_element("late_elem"));
        assert!(futures::poll!(&mut wait_element).is_pending());

        let dep_token = fpb::DependencyToken::create();
        let dep_koid = dep_token.koid().unwrap();
        let (runner, runner_client) = BasicElementRunner::spawn();
        let (_control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        client_proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("late_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                dependencies: Some(vec![fpb::LevelDependency {
                    dependent_level: Some(1),
                    requires_token: Some(dep_token),
                    requires_level_by_preference: Some(vec![2]),
                    ..Default::default()
                }]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let element = wait_element.await;
        assert!(topology.element("late_elem").is_some());
        assert!(element.control().is_some());
        assert_eq!(
            element.dependencies(),
            vec![RecordedLevelDependency {
                dependent_level: 1,
                requires_token_koid: dep_koid,
                requires_level_by_preference: vec![2],
                remove_with_required_element: None,
            }]
        );

        // Verify wait_for_level parks until a subsequent transition reaches target, ignoring
        // earlier historical occurrences before the current level.
        element.drive_levels([2, 1]).await.unwrap();
        assert_eq!(runner.level_history(), vec![2, 1]);

        let mut wait_level = pin!(element.wait_for_level(2));
        assert!(futures::poll!(&mut wait_level).is_pending());
        element.set_level(2).await.unwrap();
        wait_level.await;
        assert_eq!(element.current_level(), Some(2));

        // Verify set_level returns Err without mutating current_level or level_history if the
        // client closes its ElementRunner channel.
        drop(runner);
        assert!(element.set_level(0).await.is_err());
        assert_eq!(element.current_level(), Some(2));
        assert_eq!(element.level_history(), vec![0, 2, 1, 2]);
    }

    // Verify set_lease_error injects and clears the configured LeaseError without recording any
    // leases.
    #[fuchsia::test]
    async fn topology_lease_error_injection() {
        let topology = FakeTopology::new();
        let proxy = topology.create_proxy();

        topology.set_lease_error(Some(fpb::LeaseError::NotAuthorized));
        assert_eq!(
            proxy.lease(fpb::LeaseSchema::default()).await.unwrap(),
            Err(fpb::LeaseError::NotAuthorized)
        );
        assert_eq!(
            proxy
                .lease(fpb::LeaseSchema {
                    dependencies: Some(vec![fpb::LeaseDependency {
                        requires_token: Some(fpb::DependencyToken::create()),
                        requires_level: Some(2),
                        ..Default::default()
                    }]),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Err(fpb::LeaseError::NotAuthorized)
        );
        assert!(topology.leases().is_empty());

        topology.set_lease_error(None);
        assert_eq!(
            proxy.lease(fpb::LeaseSchema::default()).await.unwrap(),
            Err(fpb::LeaseError::InvalidArgument)
        );
        assert!(topology.leases().is_empty());
    }

    // Verify Topology::Lease rejects invalid schemas and power levels without recording leases.
    #[test_case(
        false,
        true,
        Some(vec![fpb::LeaseDependency { requires_level: Some(2), ..Default::default() }]),
        Some(true),
        fpb::LeaseError::InvalidArgument ;
        "missing_lease_token"
    )]
    #[test_case(
        true,
        false,
        Some(vec![fpb::LeaseDependency { requires_level: Some(2), ..Default::default() }]),
        Some(true),
        fpb::LeaseError::InvalidArgument ;
        "missing_lease_name"
    )]
    #[test_case(true, true, None, None, fpb::LeaseError::InvalidArgument ; "missing_dependencies")]
    #[test_case(
        true,
        true,
        Some(vec![]),
        None,
        fpb::LeaseError::InvalidArgument ;
        "empty_dependencies"
    )]
    #[test_case(
        true,
        true,
        Some(vec![fpb::LeaseDependency::default()]),
        None,
        fpb::LeaseError::InvalidLevel ;
        "missing_level_and_preferences"
    )]
    #[test_case(
        true,
        true,
        Some(vec![fpb::LeaseDependency { requires_level: Some(2), ..Default::default() }]),
        None,
        fpb::LeaseError::NotAuthorized ;
        "missing_requires_token"
    )]
    #[test_case(
        true,
        true,
        Some(vec![fpb::LeaseDependency { requires_level: Some(2), ..Default::default() }]),
        Some(false),
        fpb::LeaseError::NotAuthorized ;
        "unregistered_requires_token"
    )]
    #[test_case(
        true,
        true,
        Some(vec![fpb::LeaseDependency { requires_level: Some(1), ..Default::default() }]),
        Some(true),
        fpb::LeaseError::InvalidLevel ;
        "level_not_in_valid_levels"
    )]
    #[test_case(
        true,
        true,
        Some(vec![fpb::LeaseDependency {
            requires_level: Some(2),
            requires_level_by_preference: Some(vec![1, 3]),
            ..Default::default()
        }]),
        Some(true),
        fpb::LeaseError::InvalidLevel ;
        "preferences_precedence_over_valid_requires_level"
    )]
    #[fuchsia::test]
    async fn topology_lease_validation_errors(
        include_lease_token: bool,
        include_lease_name: bool,
        deps: Option<Vec<fpb::LeaseDependency>>,
        token_mode: Option<bool>,
        expected_err: fpb::LeaseError,
    ) {
        let topology = FakeTopology::new();
        let proxy = topology.create_proxy();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();

        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("target_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 2]),
                element_control: Some(control_server),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let dep_token = fpb::DependencyToken::create();
        control_proxy
            .register_dependency_token(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let dependencies = deps.map(|mut list| {
            for dep in &mut list {
                dep.requires_token = match token_mode {
                    Some(true) => {
                        Some(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                    }
                    Some(false) => Some(fpb::DependencyToken::create()),
                    None => None,
                };
            }
            list
        });
        let (_client_lease, server_lease) = fpb::LeaseToken::create();
        let schema = fpb::LeaseSchema {
            lease_token: include_lease_token.then_some(server_lease),
            lease_name: include_lease_name.then(|| "invalid_lease".to_string()),
            dependencies,
            ..Default::default()
        };
        assert_eq!(proxy.lease(schema).await.unwrap(), Err(expected_err));
        assert!(topology.leases().is_empty());
    }

    // Verify DirectLeaseRecord metadata inspection, LeaseToken auto-satisfaction, next_lease
    // delivery, and active-lease lifetime tracking.
    #[fuchsia::test]
    async fn topology_direct_lease_inspection_and_token_lifetime() {
        let topology = FakeTopology::new();
        let proxy = topology.create_proxy();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();

        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("target_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 2]),
                element_control: Some(control_server),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let dep_token = fpb::DependencyToken::create();
        let dep_koid = dep_token.koid().unwrap();
        control_proxy
            .register_dependency_token(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        // Verify next_lease parks Poll::Pending before Topology::Lease arrives, then wakes once
        // Lease auto-satisfies LeaseToken and records DirectLeaseRecord.
        let mut next_lease_fut = pin!(topology.next_lease());
        assert!(futures::poll!(&mut next_lease_fut).is_pending());

        let satisfied_sig = zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED);
        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(server_lease),
                lease_name: Some("pref_lease".to_string()),
                should_return_pending_lease: Some(true),
                dependencies: Some(vec![fpb::LeaseDependency {
                    requires_token: Some(
                        dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                    ),
                    requires_level_by_preference: Some(vec![3, 2, 0]),
                    ..Default::default()
                }]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert!(client_lease.wait_one(satisfied_sig, zx::MonotonicInstant::INFINITE_PAST).is_ok());

        let pref_lease = next_lease_fut.await;
        assert_eq!(pref_lease.id(), 1);
        assert_eq!(pref_lease.lease_name(), "pref_lease");
        assert_eq!(pref_lease.should_return_pending_lease(), Some(true));
        assert_eq!(
            pref_lease.dependencies(),
            &[RecordedLeaseDependency {
                requires_token_koid: dep_koid,
                requires_level: None,
                requires_level_by_preference: Some(vec![3, 2, 0]),
            }]
        );
        assert!(pref_lease.is_active());
        assert!(topology.is_lease_active("pref_lease"));

        // Verify an exact-level lease is recorded and dropping client tokens updates
        // leases(), active_leases(), and is_lease_active().
        let (exact_client_lease, exact_server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(exact_server_lease),
                lease_name: Some("exact_lease".to_string()),
                dependencies: Some(vec![fpb::LeaseDependency {
                    requires_token: Some(dep_token),
                    requires_level: Some(2),
                    ..Default::default()
                }]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let exact_lease = topology.next_lease().await;
        assert_eq!(exact_lease.id(), 2);
        assert_eq!(exact_lease.lease_name(), "exact_lease");
        assert_eq!(
            exact_lease.dependencies(),
            &[RecordedLeaseDependency {
                requires_token_koid: dep_koid,
                requires_level: Some(2),
                requires_level_by_preference: None,
            }]
        );
        assert!(exact_lease.is_active());
        assert_eq!(topology.leases().len(), 2);
        assert_eq!(topology.active_leases().len(), 2);

        drop(client_lease);
        assert!(!topology.is_lease_active("pref_lease"));
        assert!(!pref_lease.is_active());
        assert!(topology.is_lease_active("exact_lease"));
        assert_eq!(topology.active_leases().len(), 1);

        drop(exact_client_lease);
        assert!(!topology.is_lease_active("exact_lease"));
        assert!(!exact_lease.is_active());
        assert!(topology.active_leases().is_empty());
    }

    // Verify dropping all FakeTopology clones closes Topology, unretained element channels, and
    // unretained LeaseToken handles, while a retained Arc<DirectLeaseRecord> keeps its token open.
    #[fuchsia::test]
    async fn topology_drop_closes_channels_and_unretained_leases() {
        let (topology, proxy) = FakeTopology::spawn();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (runner_client, mut runner_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("drop_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let _ = topology.wait_for_element("drop_elem").await;

        let control_proxy = control_client.into_proxy();
        let dep_token = fpb::DependencyToken::create();
        control_proxy
            .register_dependency_token(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let (retained_client, retained_server) = fpb::LeaseToken::create();
        let (unretained_client, unretained_server) = fpb::LeaseToken::create();
        let make_dep = || fpb::LeaseDependency {
            requires_token: Some(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            requires_level: Some(1),
            ..Default::default()
        };
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(retained_server),
                lease_name: Some("retained_lease".to_string()),
                dependencies: Some(vec![make_dep()]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(unretained_server),
                lease_name: Some("unretained_lease".to_string()),
                dependencies: Some(vec![make_dep()]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let retained_record = topology.next_lease().await;
        let _ = topology.next_lease().await;

        // Verify dropping FakeTopology closes Topology, element channels, and unretained tokens.
        drop(topology);
        assert!(proxy.add_element(fpb::ElementSchema::default()).await.unwrap_err().is_closed());
        assert!(
            control_proxy
                .register_dependency_token(fpb::DependencyToken::create())
                .await
                .unwrap_err()
                .is_closed()
        );
        assert!(runner_stream.next().await.is_none());
        assert_eq!(unretained_client.is_closed(), Ok(true));
        assert_eq!(retained_client.is_closed(), Ok(false));
        assert!(retained_record.is_active());

        // Verify dropping the retained DirectLeaseRecord closes its LeaseToken peer.
        drop(retained_record);
        assert_eq!(retained_client.is_closed(), Ok(true));
    }

    // Verify synchronous FakeTopology::add_element and FakeElement dependency token helpers
    // (create_dependency_token and register_dependency_token) both without and with
    // ElementControl.
    #[fuchsia::test]
    async fn topology_direct_add_element_and_dependency_tokens() {
        let (topology, proxy) = FakeTopology::spawn();
        let make_lease_schema =
            |server_lease: fpb::LeaseToken, name: &str, dep_token: &fpb::DependencyToken| {
                fpb::LeaseSchema {
                    lease_token: Some(server_lease),
                    lease_name: Some(name.to_string()),
                    dependencies: Some(vec![fpb::LeaseDependency {
                        requires_token: Some(
                            dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                        ),
                        requires_level: Some(1),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }
            };

        // Verify FakeTopology::add_element bypasses set_add_element_error and attaches
        // element_runner.
        topology.set_add_element_error(Some(fpb::AddElementError::Invalid));
        let (runner, runner_client) = BasicElementRunner::spawn();
        let static_elem = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("static_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();
        assert!(static_elem.control().is_none());
        static_elem.set_level(1).await.unwrap();
        assert_eq!(runner.level_history(), vec![1]);

        // Verify FakeTopology::add_element still rejects invalid/duplicate dependencies.
        assert_eq!(
            topology
                .add_element(fpb::ElementSchema {
                    element_name: Some("bad_dep".to_string()),
                    dependencies: Some(vec![fpb::LevelDependency::default()]),
                    ..Default::default()
                })
                .err(),
            Some(fpb::AddElementError::Invalid)
        );

        // Verify create_dependency_token and register_dependency_token work without
        // element_control, reject duplicates with AlreadyInUse, and authorize Topology::Lease.
        let created_token = static_elem.create_dependency_token();
        assert_eq!(
            static_elem.register_dependency_token(
                created_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            ),
            Err(fpb::RegisterDependencyTokenError::AlreadyInUse)
        );
        let manual_token = fpb::DependencyToken::create();
        static_elem
            .register_dependency_token(
                manual_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            )
            .unwrap();
        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(make_lease_schema(server_lease, "static_lease", &manual_token))
            .await
            .unwrap()
            .unwrap();
        assert!(topology.is_lease_active("static_lease"));
        drop(client_lease);

        // Verify register_dependency_token with attached element_control bypasses
        // set_token_error, updates registered_token_koids, rejects duplicates, and authorizes
        // Topology::Lease.
        let (_control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let controlled_elem = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("controlled_elem".to_string()),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                ..Default::default()
            })
            .unwrap();
        let control = controlled_elem.control().unwrap();
        control.set_token_error(crate::DependencyTokenError::Register(Some(
            fpb::RegisterDependencyTokenError::Internal,
        )));
        let attached_token = controlled_elem.create_dependency_token();
        let attached_koid = attached_token.koid().unwrap();
        assert_eq!(control.registered_token_koids(), vec![attached_koid]);
        assert_eq!(
            controlled_elem.register_dependency_token(
                attached_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            ),
            Err(fpb::RegisterDependencyTokenError::AlreadyInUse)
        );
        let (_attached_client_lease, attached_server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(make_lease_schema(attached_server_lease, "controlled_lease", &attached_token))
            .await
            .unwrap()
            .unwrap();
        assert!(topology.is_lease_active("controlled_lease"));
    }

    #[track_caller]
    fn assert_lease_satisfied(token: &fpb::LeaseToken, expected: bool) {
        let satisfied_sig = zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED);
        let expected_res = if expected { Ok(satisfied_sig) } else { Err(zx::Status::TIMED_OUT) };
        assert_eq!(
            token.wait_one(satisfied_sig, zx::MonotonicInstant::INFINITE_PAST).to_result(),
            expected_res
        );
    }

    async fn add_element_with_initial_lease(
        proxy: &fpb::TopologyProxy,
        name: &str,
    ) -> fpb::LeaseToken {
        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some(name.to_string()),
                initial_lease_token: Some(server_lease),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        client_lease
    }

    async fn add_runner_element_with_initial_lease(
        topology: &FakeTopology,
        proxy: &fpb::TopologyProxy,
        name: &str,
        initial_level: Option<fpb::PowerLevel>,
        valid_levels: Vec<fpb::PowerLevel>,
    ) -> (BasicElementRunner, FakeElement, fpb::LeaseToken) {
        let (runner, runner_client) = BasicElementRunner::spawn();
        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some(name.to_string()),
                initial_current_level: initial_level,
                valid_levels: Some(valid_levels),
                element_runner: Some(runner_client),
                initial_lease_token: Some(server_lease),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let element = topology.wait_for_element(name).await;
        (runner, element, client_lease)
    }

    async fn add_element_with_registered_dep_token(
        proxy: &fpb::TopologyProxy,
        name: &str,
    ) -> fpb::DependencyToken {
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some(name.to_string()),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let dep_token = fpb::DependencyToken::create();
        control_client
            .into_proxy()
            .register_dependency_token(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();
        dep_token
    }

    fn direct_lease_schema(
        server_lease: fpb::LeaseToken,
        lease_name: &str,
        dep_token: &fpb::DependencyToken,
        should_return_pending_lease: Option<bool>,
    ) -> fpb::LeaseSchema {
        fpb::LeaseSchema {
            lease_token: Some(server_lease),
            lease_name: Some(lease_name.to_string()),
            should_return_pending_lease,
            dependencies: Some(vec![fpb::LeaseDependency {
                requires_token: Some(dep_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                requires_level: Some(1),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    // Verify elements registered without ElementSchema.initial_lease_token report inactive status
    // and reject manual initial-lease controls with BAD_STATE.
    #[fuchsia::test]
    async fn topology_initial_lease_absent_returns_bad_state() {
        let (topology, proxy) = FakeTopology::spawn();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("no_init".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let no_init_elem = topology.wait_for_element("no_init").await;

        // Verify has_initial_lease and is_initial_lease_active report false.
        assert!(!no_init_elem.has_initial_lease());
        assert!(!no_init_elem.is_initial_lease_active());

        // Verify satisfy_initial_lease and unsatisfy_initial_lease return BAD_STATE.
        assert_eq!(no_init_elem.satisfy_initial_lease(), Err(zx::Status::BAD_STATE));
        assert_eq!(no_init_elem.unsatisfy_initial_lease(), Err(zx::Status::BAD_STATE));

        // Verify wait_until_initial_lease_dropped returns BAD_STATE.
        assert_eq!(
            no_init_elem.wait_until_initial_lease_dropped().await,
            Err(zx::Status::BAD_STATE)
        );
    }

    // Verify default LeaseSatisfaction::Auto asserts LEASE_SIGNAL_SATISFIED during AddElement for a
    // runnerless element with initial_lease_token.
    #[fuchsia::test]
    async fn topology_initial_lease_auto_satisfies_without_runner() {
        let (topology, proxy) = FakeTopology::spawn();
        let auto_client_lease = add_element_with_initial_lease(&proxy, "auto_init").await;

        assert!(topology.wait_for_element("auto_init").await.has_initial_lease());
        assert_lease_satisfied(&auto_client_lease, true);
    }

    // Verify when an ElementRunner is attached, default LeaseSatisfaction::Auto defers
    // LEASE_SIGNAL_SATISFIED on initial_lease_token until set_level reaches or exceeds
    // initial_current_level in valid_levels (or on the first set_level when unset).
    #[test_case(Some(1), vec![0, 1, 2], Some(0), 1 ; "exact_initial_level")]
    #[test_case(Some(5), vec![10, 5, 20], Some(10), 20 ; "above_initial_index_non_monotonic")]
    #[test_case(None, vec![0, 1], None, 0 ; "unset_initial_level")]
    #[fuchsia::test]
    async fn topology_initial_lease_runner_deferred_satisfaction(
        initial_level: Option<fpb::PowerLevel>,
        valid_levels: Vec<fpb::PowerLevel>,
        unsatisfying_level: Option<fpb::PowerLevel>,
        satisfying_level: fpb::PowerLevel,
    ) {
        let (topology, proxy) = FakeTopology::spawn();
        let (_runner, elem, client_lease) = add_runner_element_with_initial_lease(
            &topology,
            &proxy,
            "runner_init",
            initial_level,
            valid_levels,
        )
        .await;
        assert_lease_satisfied(&client_lease, false);

        if let Some(level) = unsatisfying_level {
            elem.set_level(level).await.unwrap();
            assert_lease_satisfied(&client_lease, false);
        }

        elem.set_level(satisfying_level).await.unwrap();
        assert_lease_satisfied(&client_lease, true);
    }

    // Verify LeaseSatisfaction::Manual defers LEASE_SIGNAL_SATISFIED on initial_lease_token
    // until satisfy_initial_lease is called and returns PEER_CLOSED after client drop.
    #[fuchsia::test]
    async fn topology_initial_lease_manual_satisfy() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let init_client_lease = add_element_with_initial_lease(&proxy, "manual_elem").await;

        let manual_elem = topology.wait_for_element("manual_elem").await;
        assert!(manual_elem.has_initial_lease());
        assert_lease_satisfied(&init_client_lease, false);
        manual_elem.satisfy_initial_lease().unwrap();
        assert_lease_satisfied(&init_client_lease, true);
        drop(init_client_lease);
        assert_eq!(manual_elem.satisfy_initial_lease(), Err(zx::Status::PEER_CLOSED));
    }

    // Verify DirectLeaseRecord::satisfy unblocks a parked Topology::Lease call, asserts
    // LEASE_SIGNAL_SATISFIED, and returns PEER_CLOSED after client drop.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_lease_manual_satisfy() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "manual_elem").await;

        let (client_lease, server_lease) = fpb::LeaseToken::create();
        let mut lease_fut =
            pin!(proxy.lease(direct_lease_schema(server_lease, "manual_lease", &dep_token, None)));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut lease_fut).await.is_pending());

        let lease_record = topology.next_lease().await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut lease_fut).await.is_pending());
        assert_lease_satisfied(&client_lease, false);

        // Verify satisfy() asserts LEASE_SIGNAL_SATISFIED and completes Topology::Lease.
        lease_record.satisfy().unwrap();
        lease_fut.await.unwrap().unwrap();
        assert_lease_satisfied(&client_lease, true);

        // Verify satisfy() returns PEER_CLOSED once the client drops its LeaseToken peer.
        drop(client_lease);
        assert_eq!(lease_record.satisfy(), Err(zx::Status::PEER_CLOSED));
    }

    // Verify DirectLeaseRecord::wait_until_dropped stays pending while the client LeaseToken peer
    // is open, wakes on client drop, and returns immediately once already closed.
    #[fuchsia::test]
    async fn topology_direct_lease_wait_until_dropped() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "drop_wait_elem").await;

        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(server_lease, "drop_wait_lease", &dep_token, None))
            .await
            .unwrap()
            .unwrap();
        let lease_record = topology.next_lease().await;

        {
            let mut wait_dropped = pin!(lease_record.wait_until_dropped());
            assert!(futures::poll!(&mut wait_dropped).is_pending());
            drop(client_lease);
            wait_dropped.await;
        }
        lease_record.wait_until_dropped().await;
    }

    // Verify explicit should_return_pending_lease: Some(false) parks Topology::Lease, and dropping
    // the client LeaseToken resolves the pending call cleanly without satisfy().
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_lease_client_drop_unblocks_parked_call() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "manual_elem").await;

        let (early_client_lease, early_server_lease) = fpb::LeaseToken::create();
        let mut early_lease_fut = pin!(proxy.lease(direct_lease_schema(
            early_server_lease,
            "dropped_early_lease",
            &dep_token,
            Some(false),
        )));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut early_lease_fut).await.is_pending());

        let early_record = topology.next_lease().await;
        assert_eq!(early_record.should_return_pending_lease(), Some(false));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut early_lease_fut).await.is_pending());

        drop(early_client_lease);
        early_lease_fut.await.unwrap().unwrap();
        assert_eq!(early_record.satisfy(), Err(zx::Status::PEER_CLOSED));
    }

    // Verify should_return_pending_lease: Some(true) returns immediately from Topology::Lease
    // without asserting LEASE_SIGNAL_SATISFIED under LeaseSatisfaction::Manual, and
    // DirectLeaseRecord::satisfy signals it afterward.
    #[fuchsia::test]
    async fn topology_direct_lease_return_pending_lease() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "pending_elem").await;

        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(server_lease, "pending_lease", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        let record = topology.next_lease().await;
        assert_eq!(record.should_return_pending_lease(), Some(true));

        // Verify LEASE_SIGNAL_SATISFIED remains unset until satisfy() is called.
        assert_lease_satisfied(&client_lease, false);
        record.satisfy().unwrap();
        assert_lease_satisfied(&client_lease, true);
    }

    // Verify retaining an Arc<DirectLeaseRecord> across FakeTopology drop keeps its server
    // LeaseToken peer open and resolves wait_until_dropped on client peer drop.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_lease_retained_wait_until_dropped_after_teardown() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "retained_elem").await;

        let (surviving_client_lease, surviving_server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(surviving_server_lease, "surviving_lease", &dep_token, None))
            .await
            .unwrap()
            .unwrap();
        let surviving_record = topology.next_lease().await;

        drop(dep_token);
        drop(proxy);
        drop(topology);
        let mut drain = std::future::pending::<()>();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut drain).await.is_pending());

        assert_eq!(surviving_client_lease.is_closed(), Ok(false));
        let mut wait_surviving = pin!(surviving_record.wait_until_dropped());
        assert!(futures::poll!(&mut wait_surviving).is_pending());
        drop(surviving_client_lease);
        wait_surviving.await;
    }

    // Verify FakeElement::unsatisfy_initial_lease clears auto-satisfied initial leases, allows
    // manual re-satisfaction via satisfy_initial_lease, and returns PEER_CLOSED after client drop.
    #[fuchsia::test]
    async fn topology_initial_lease_unsatisfy() {
        let (topology, proxy) = FakeTopology::spawn();
        let auto_client_lease = add_element_with_initial_lease(&proxy, "auto_init").await;
        let auto_init_elem = topology.wait_for_element("auto_init").await;

        // Verify unsatisfy_initial_lease clears LEASE_SIGNAL_SATISFIED on an auto-satisfied
        // initial lease.
        assert_lease_satisfied(&auto_client_lease, true);
        auto_init_elem.unsatisfy_initial_lease().unwrap();
        assert_lease_satisfied(&auto_client_lease, false);

        // Verify satisfy_initial_lease re-asserts LEASE_SIGNAL_SATISFIED.
        auto_init_elem.satisfy_initial_lease().unwrap();
        assert_lease_satisfied(&auto_client_lease, true);

        // Verify unsatisfy_initial_lease returns PEER_CLOSED after client drop.
        drop(auto_client_lease);
        assert_eq!(auto_init_elem.unsatisfy_initial_lease(), Err(zx::Status::PEER_CLOSED));
    }

    // Verify calling unsatisfy_initial_lease before set_level reaches initial_current_level
    // suppresses subsequent deferred auto-satisfaction.
    #[fuchsia::test]
    async fn topology_initial_lease_pre_reach_unsatisfy_disarms_auto_satisfy() {
        let (topology, proxy) = FakeTopology::spawn();
        let (_runner, elem, client_lease) = add_runner_element_with_initial_lease(
            &topology,
            &proxy,
            "pre_unsatisfy_runner",
            Some(1),
            vec![0, 1, 2],
        )
        .await;

        elem.unsatisfy_initial_lease().unwrap();
        elem.set_level(1).await.unwrap();
        assert_lease_satisfied(&client_lease, false);
    }

    // Verify calling satisfy_initial_lease before set_level reaches initial_current_level
    // satisfies immediately and disarms subsequent deferred auto-satisfaction.
    #[fuchsia::test]
    async fn topology_initial_lease_pre_reach_satisfy_disarms_auto_satisfy() {
        let (topology, proxy) = FakeTopology::spawn();
        let (_runner, elem, client_lease) = add_runner_element_with_initial_lease(
            &topology,
            &proxy,
            "pre_satisfy_runner",
            Some(1),
            vec![0, 1, 2],
        )
        .await;

        elem.satisfy_initial_lease().unwrap();
        assert_lease_satisfied(&client_lease, true);
        // Clear locally so reaching initial_level via set_level(1) verifies satisfy_initial_lease
        // disarmed satisfy_initial_lease_on_reach rather than relying on an already-set bit.
        client_lease
            .signal(zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED), zx::Signals::NONE)
            .unwrap();
        elem.set_level(1).await.unwrap();
        assert_lease_satisfied(&client_lease, false);
    }

    // Verify calling unsatisfy_initial_lease after set_level reaches initial_current_level clears
    // LEASE_SIGNAL_SATISFIED and suppresses re-satisfaction on further level transitions.
    #[fuchsia::test]
    async fn topology_initial_lease_post_reach_unsatisfy_stays_unsatisfied() {
        let (topology, proxy) = FakeTopology::spawn();
        let (_runner, elem, client_lease) = add_runner_element_with_initial_lease(
            &topology,
            &proxy,
            "post_unsatisfy_runner",
            Some(1),
            vec![0, 1, 2],
        )
        .await;

        elem.set_level(1).await.unwrap();
        assert_lease_satisfied(&client_lease, true);
        elem.unsatisfy_initial_lease().unwrap();
        assert_lease_satisfied(&client_lease, false);
        elem.set_level(2).await.unwrap();
        assert_lease_satisfied(&client_lease, false);
    }

    // Verify DirectLeaseRecord::unsatisfy clears an auto-satisfied direct lease and allows
    // subsequent re-satisfaction via satisfy.
    #[fuchsia::test]
    async fn topology_direct_lease_unsatisfy_auto_satisfied() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "auto_direct_elem").await;
        let (auto_direct_client, auto_direct_server) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(auto_direct_server, "auto_direct_lease", &dep_token, None))
            .await
            .unwrap()
            .unwrap();
        let auto_record = topology.next_lease().await;

        // Verify unsatisfy clears LEASE_SIGNAL_SATISFIED on an auto-satisfied lease.
        assert_lease_satisfied(&auto_direct_client, true);
        auto_record.unsatisfy().unwrap();
        assert_lease_satisfied(&auto_direct_client, false);

        // Verify satisfy re-asserts LEASE_SIGNAL_SATISFIED afterward.
        auto_record.satisfy().unwrap();
        assert_lease_satisfied(&auto_direct_client, true);
    }

    // Verify DirectLeaseRecord::unsatisfy leaves parked Topology::Lease calls blocked, clears
    // post-satisfaction signals once unblocked, and returns PEER_CLOSED after client drop.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_lease_unsatisfy_manual_and_parked() {
        let (manual_topology, manual_proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let manual_dep_token =
            add_element_with_registered_dep_token(&manual_proxy, "manual_direct_elem").await;
        let (manual_direct_client, manual_direct_server) = fpb::LeaseToken::create();
        let mut lease_fut = pin!(manual_proxy.lease(direct_lease_schema(
            manual_direct_server,
            "manual_direct_lease",
            &manual_dep_token,
            None,
        )));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut lease_fut).await.is_pending());
        let manual_record = manual_topology.next_lease().await;

        // Verify unsatisfy while parked keeps Topology::Lease Poll::Pending and signal unset.
        manual_record.unsatisfy().unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut lease_fut).await.is_pending());
        assert_lease_satisfied(&manual_direct_client, false);

        // Verify satisfy unblocks Topology::Lease and a subsequent unsatisfy clears the signal.
        manual_record.satisfy().unwrap();
        lease_fut.await.unwrap().unwrap();
        assert_lease_satisfied(&manual_direct_client, true);
        manual_record.unsatisfy().unwrap();
        assert_lease_satisfied(&manual_direct_client, false);

        // Verify unsatisfy returns PEER_CLOSED after client drop.
        drop(manual_direct_client);
        assert_eq!(manual_record.unsatisfy(), Err(zx::Status::PEER_CLOSED));
    }

    // Verify FakeElement::is_initial_lease_active and wait_until_initial_lease_dropped across
    // open and client-dropped initial_lease_token states.
    #[fuchsia::test]
    async fn topology_initial_lease_active_and_wait_until_dropped() {
        let (topology, proxy) = FakeTopology::spawn();
        let active_client_lease = add_element_with_initial_lease(&proxy, "active_init").await;
        let active_elem = topology.wait_for_element("active_init").await;

        // Verify initial active state reports true on both accessors.
        assert!(active_elem.has_initial_lease());
        assert!(active_elem.is_initial_lease_active());

        // Verify client drop wakes concurrent wait_until_initial_lease_dropped futures.
        {
            let mut wait_dropped_a = pin!(active_elem.wait_until_initial_lease_dropped());
            let mut wait_dropped_b = pin!(active_elem.wait_until_initial_lease_dropped());
            assert!(futures::poll!(&mut wait_dropped_a).is_pending());
            assert!(futures::poll!(&mut wait_dropped_b).is_pending());
            drop(active_client_lease);
            wait_dropped_a.await.unwrap();
            wait_dropped_b.await.unwrap();
        }

        // Verify subsequent wait_until_initial_lease_dropped calls return immediately and
        // is_initial_lease_active reports false while has_initial_lease stays true.
        active_elem.wait_until_initial_lease_dropped().await.unwrap();
        assert!(active_elem.has_initial_lease());
        assert!(!active_elem.is_initial_lease_active());
    }

    // Verify dropping FakeTopology closes unretained FakeElement initial_lease_token peers
    // immediately.
    #[fuchsia::test]
    async fn topology_initial_lease_unretained_closes_on_topology_drop() {
        let (topology, proxy) = FakeTopology::spawn();
        let unretained_client_lease =
            add_element_with_initial_lease(&proxy, "unretained_init").await;

        drop(proxy);
        drop(topology);

        assert_eq!(unretained_client_lease.is_closed(), Ok(true));
    }

    // Verify retaining a FakeElement keeps its initial_lease_token peer open across FakeTopology
    // drop until the FakeElement is dropped.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_initial_lease_retained_element_drop_closes_token() {
        let (topology, proxy) = FakeTopology::spawn();
        let server_drop_client_lease =
            add_element_with_initial_lease(&proxy, "retained_server_drop").await;
        let retained_server_drop_elem = topology.wait_for_element("retained_server_drop").await;

        drop(proxy);
        drop(topology);
        let mut drain = std::future::pending::<()>();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut drain).await.is_pending());

        assert_eq!(server_drop_client_lease.is_closed(), Ok(false));
        assert!(retained_server_drop_elem.is_initial_lease_active());
        drop(retained_server_drop_elem);
        assert_eq!(server_drop_client_lease.is_closed(), Ok(true));
    }

    // Verify retaining a FakeElement across FakeTopology drop keeps its initial_lease_token peer
    // open until client drop and wakes wait_until_initial_lease_dropped.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_initial_lease_retained_client_drop_wakes_waiter() {
        let (topology, proxy) = FakeTopology::spawn();
        let client_drop_client_lease =
            add_element_with_initial_lease(&proxy, "retained_client_drop").await;
        let retained_client_drop_elem = topology.wait_for_element("retained_client_drop").await;

        drop(proxy);
        drop(topology);
        let mut drain = std::future::pending::<()>();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut drain).await.is_pending());

        assert!(retained_client_drop_elem.is_initial_lease_active());
        assert_eq!(client_drop_client_lease.is_closed(), Ok(false));
        let mut wait_surviving = pin!(retained_client_drop_elem.wait_until_initial_lease_dropped());
        assert!(futures::poll!(&mut wait_surviving).is_pending());
        drop(client_drop_client_lease);
        wait_surviving.await.unwrap();
        assert!(retained_client_drop_elem.has_initial_lease());
        assert!(!retained_client_drop_elem.is_initial_lease_active());
    }

    // Verify dropping FakeTopology while an Arc<DirectLeaseRecord> is retained evicts its parked
    // Topology::Lease responder so the pending call fails with is_closed() while keeping the
    // server LeaseToken peer open.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_parked_lease_teardown_with_retained_record() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "teardown_elem").await;

        let (client_lease, server_lease) = fpb::LeaseToken::create();
        let mut parked_lease = pin!(proxy.lease(direct_lease_schema(
            server_lease,
            "retained_parked_lease",
            &dep_token,
            None,
        )));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_lease).await.is_pending());
        let retained_record = topology.next_lease().await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_lease).await.is_pending());

        drop(topology);
        assert!(parked_lease.await.unwrap_err().is_closed());
        let mut drain = std::future::pending::<()>();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut drain).await.is_pending());
        assert!(retained_record.is_active());
        assert_eq!(client_lease.is_closed(), Ok(false));
        drop(client_lease);
        assert!(!retained_record.is_active());
    }

    // Verify cancelling an enclosing fasync::Scope while FakeTopology remains alive evicts parked
    // Topology::Lease responders so pending calls fail with is_closed() without closing client
    // LeaseToken peers.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_parked_lease_teardown_on_scope_cancel() {
        let parent_scope = fasync::Scope::new();
        let scoped_topology = parent_scope
            .compute(async {
                FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).build()
            })
            .await;
        let scoped_proxy = scoped_topology.create_proxy();
        let scoped_dep_token =
            add_element_with_registered_dep_token(&scoped_proxy, "scoped_elem").await;

        let (scoped_client_lease, scoped_server_lease) = fpb::LeaseToken::create();
        let mut scoped_parked_lease = pin!(scoped_proxy.lease(direct_lease_schema(
            scoped_server_lease,
            "scoped_parked_lease",
            &scoped_dep_token,
            None,
        )));
        assert!(
            fasync::TestExecutor::poll_until_stalled(&mut scoped_parked_lease).await.is_pending()
        );
        let scoped_record = scoped_topology.next_lease().await;
        assert!(
            fasync::TestExecutor::poll_until_stalled(&mut scoped_parked_lease).await.is_pending()
        );

        parent_scope.cancel().await;
        assert!(scoped_parked_lease.await.unwrap_err().is_closed());
        assert!(scoped_record.is_active());
        assert_eq!(scoped_client_lease.is_closed(), Ok(false));
        drop(scoped_topology);
    }

    // Verify cancelling an enclosing fasync::Scope while FakeTopology remains alive closes
    // attached ElementControl and opened Status channels.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_attached_control_and_status_close_on_scope_cancel() {
        let parent_scope = fasync::Scope::new();
        let scoped_topology = parent_scope.compute(async { FakeTopology::new() }).await;
        let scoped_proxy = scoped_topology.create_proxy();
        let _dep_token = add_element_with_registered_dep_token(&scoped_proxy, "scoped_elem").await;

        let scoped_ctrl_proxy =
            scoped_topology.element("scoped_elem").unwrap().control().unwrap().create_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        scoped_ctrl_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        let mut parked_status = status_proxy.watch_power_level();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_status).await.is_pending());

        parent_scope.cancel().await;
        assert!(parked_status.await.unwrap_err().is_closed());
        assert_eq!(scoped_ctrl_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));
        drop(scoped_topology);
    }

    // Verify cancelling FakeTopology's enclosing Scope closes attached ElementControl, Status,
    // and ElementRunner channels even when registered synchronously via FakeTopology::add_element
    // from outside that Scope and callers retain both FakeElement and FakeTopology.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_add_element_control_and_status_close_on_scope_cancel() {
        let parent_scope = fasync::Scope::new();
        let scoped_topology = parent_scope.compute(async { FakeTopology::new() }).await;
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (runner_client, mut runner_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        let elem = scoped_topology
            .add_element(fpb::ElementSchema {
                element_name: Some("direct_scoped_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        control_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(0));

        let mut parked_status = status_proxy.watch_power_level();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_status).await.is_pending());

        parent_scope.cancel().await;
        assert!(parked_status.await.unwrap_err().is_closed());
        assert_eq!(control_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));
        assert!(runner_stream.next().await.is_none());
        drop((elem, scoped_topology));
    }

    // Verify dropping FakeTopology closes attached ElementControl, Status, and ElementRunner
    // channels for an element registered synchronously via FakeTopology::add_element even while
    // FakeElement is retained.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_add_element_control_and_status_close_on_topology_drop() {
        let topology = FakeTopology::new();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (runner_client, mut runner_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        let elem = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("direct_drop_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        control_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(0));

        let mut parked_status = status_proxy.watch_power_level();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_status).await.is_pending());

        drop(topology);
        assert!(parked_status.await.unwrap_err().is_closed());
        assert_eq!(control_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));
        assert!(runner_stream.next().await.is_none());
        drop(elem);
    }

    // Verify synchronous FakeTopology::add_element on an already-cancelled Scope publishes the
    // element with its attached ElementControl and ElementRunner channels already torn down.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_add_element_on_cancelled_scope_closes_channels() {
        let parent_scope = fasync::Scope::new();
        let scoped_topology = parent_scope.compute(async { FakeTopology::new() }).await;
        parent_scope.cancel().await;

        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (runner_client, mut runner_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        let elem = scoped_topology
            .add_element(fpb::ElementSchema {
                element_name: Some("cancelled_scope_direct_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(
            scoped_topology.wait_for_element("cancelled_scope_direct_elem").await.name(),
            "cancelled_scope_direct_elem"
        );
        let control_proxy = control_client.into_proxy();
        assert_eq!(control_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));
        assert!(runner_stream.next().await.is_none());
        assert_eq!(elem.current_level(), Some(0));
    }

    // Verify Topology::Lease accepts multiple dependencies targeting distinct FakeElements even
    // when those elements share the same element_name.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_lease_accepts_multiple_distinct_target_elements() {
        let (topology, proxy) = FakeTopology::spawn();
        let elem_a = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("shared_name".to_string()),
                valid_levels: Some(vec![0, 1]),
                ..Default::default()
            })
            .unwrap();
        let elem_b = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("shared_name".to_string()),
                valid_levels: Some(vec![0, 2]),
                ..Default::default()
            })
            .unwrap();
        let token_a = elem_a.create_dependency_token();
        let token_b = elem_b.create_dependency_token();
        let koid_a = token_a.koid().unwrap();
        let koid_b = token_b.koid().unwrap();

        let (_client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(server_lease),
                lease_name: Some("multi_target_lease".to_string()),
                dependencies: Some(vec![
                    fpb::LeaseDependency {
                        requires_token: Some(token_a),
                        requires_level: Some(1),
                        ..Default::default()
                    },
                    fpb::LeaseDependency {
                        requires_token: Some(token_b),
                        requires_level: Some(2),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let leases = topology.leases();
        assert_eq!(leases.len(), 1);
        assert_eq!(
            leases[0].dependencies(),
            &[
                RecordedLeaseDependency {
                    requires_token_koid: koid_a,
                    requires_level: Some(1),
                    requires_level_by_preference: None,
                },
                RecordedLeaseDependency {
                    requires_token_koid: koid_b,
                    requires_level: Some(2),
                    requires_level_by_preference: None,
                },
            ]
        );
    }

    #[derive(Clone, Copy)]
    enum DuplicateLeaseDepSpec {
        ElemA(fpb::PowerLevel),
        ElemADistinctToken(fpb::PowerLevel),
        ElemB(fpb::PowerLevel),
    }

    // Verify Topology::Lease rejects multiple dependencies targeting the same FakeElement (via
    // the same token, distinct registered tokens, non-adjacent entries, or duplicate invalid level)
    // with LeaseError::InvalidArgument while reporting InvalidLevel if an earlier entry is invalid.
    #[test_case(
        &[DuplicateLeaseDepSpec::ElemA(1), DuplicateLeaseDepSpec::ElemA(2)],
        fpb::LeaseError::InvalidArgument ;
        "same_dependency_token"
    )]
    #[test_case(
        &[DuplicateLeaseDepSpec::ElemA(1), DuplicateLeaseDepSpec::ElemADistinctToken(2)],
        fpb::LeaseError::InvalidArgument ;
        "distinct_tokens_on_same_element"
    )]
    #[test_case(
        &[
            DuplicateLeaseDepSpec::ElemA(1),
            DuplicateLeaseDepSpec::ElemB(1),
            DuplicateLeaseDepSpec::ElemA(2),
        ],
        fpb::LeaseError::InvalidArgument ;
        "non_adjacent_duplicate_target_element"
    )]
    #[test_case(
        &[DuplicateLeaseDepSpec::ElemA(1), DuplicateLeaseDepSpec::ElemA(99)],
        fpb::LeaseError::InvalidArgument ;
        "duplicate_with_invalid_level_still_invalid_argument"
    )]
    #[test_case(
        &[DuplicateLeaseDepSpec::ElemA(99), DuplicateLeaseDepSpec::ElemA(2)],
        fpb::LeaseError::InvalidLevel ;
        "first_entry_invalid_level_precedes_duplicate"
    )]
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_lease_rejects_duplicate_target_element(
        specs: &[DuplicateLeaseDepSpec],
        expected_error: fpb::LeaseError,
    ) {
        let (topology, proxy) = FakeTopology::spawn();
        let elem_a = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("dup_target_a".to_string()),
                valid_levels: Some(vec![0, 1, 2]),
                ..Default::default()
            })
            .unwrap();
        let elem_b = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("dup_target_b".to_string()),
                valid_levels: Some(vec![0, 1]),
                ..Default::default()
            })
            .unwrap();
        let token_a = elem_a.create_dependency_token();
        let token_b = elem_b.create_dependency_token();
        let dependencies = specs
            .iter()
            .map(|spec| {
                let (token, level) = match *spec {
                    DuplicateLeaseDepSpec::ElemA(level) => {
                        (token_a.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), level)
                    }
                    DuplicateLeaseDepSpec::ElemADistinctToken(level) => {
                        (elem_a.create_dependency_token(), level)
                    }
                    DuplicateLeaseDepSpec::ElemB(level) => {
                        (token_b.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), level)
                    }
                };
                fpb::LeaseDependency {
                    requires_token: Some(token),
                    requires_level: Some(level),
                    ..Default::default()
                }
            })
            .collect();

        let (_client_lease, server_lease) = fpb::LeaseToken::create();
        let err = proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(server_lease),
                lease_name: Some("dup_target_lease".to_string()),
                dependencies: Some(dependencies),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, expected_error);
        assert!(topology.leases().is_empty());
    }

    // Verify FakeElement::set_level publishes Status::WatchPowerLevel updates before asserting
    // LEASE_SIGNAL_SATISFIED on initial_lease_token.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_set_level_updates_status_before_initial_lease_satisfied() {
        let (topology, _proxy) = FakeTopology::spawn();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (_runner, runner_client) = BasicElementRunner::spawn();
        let (init_client, init_server) = fpb::LeaseToken::create();
        let elem = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("status_first".to_string()),
                initial_current_level: Some(1),
                valid_levels: Some(vec![0, 1, 2]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                initial_lease_token: Some(init_server),
                ..Default::default()
            })
            .unwrap();

        let control_proxy = control_client.into_proxy();
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        control_proxy.open_status_channel(status_server).unwrap();
        let status_proxy = status_client.into_proxy();
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(1));

        // Park the hanging get before set_level() so the reply packet is queued before
        // LEASE_SIGNAL_SATISFIED is asserted on initial_lease_token.
        let mut parked_watch = pin!(status_proxy.watch_power_level());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_watch).await.is_pending());
        assert_lease_satisfied(&init_client, false);

        // Register both waits on a single zx::Port before calling set_level(2); Zircon queues
        // packets in exact syscall FIFO order so STATUS_KEY must precede LEASE_KEY.
        const STATUS_KEY: u64 = 1;
        const LEASE_KEY: u64 = 2;
        let port = zx::Port::create();
        let status_channel: &zx::Channel = status_proxy.as_channel().as_ref();
        status_channel
            .wait_async(
                &port,
                STATUS_KEY,
                zx::Signals::CHANNEL_READABLE,
                zx::WaitAsyncOpts::empty(),
            )
            .unwrap();
        init_client
            .wait_async(
                &port,
                LEASE_KEY,
                zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                zx::WaitAsyncOpts::empty(),
            )
            .unwrap();

        elem.set_level(2).await.unwrap();

        let first = port.wait(zx::MonotonicInstant::INFINITE_PAST).unwrap();
        let second = port.wait(zx::MonotonicInstant::INFINITE_PAST).unwrap();
        assert_eq!(first.key(), STATUS_KEY);
        assert_eq!(second.key(), LEASE_KEY);
        assert_eq!(parked_watch.await.unwrap(), Ok(2));
        assert_lease_satisfied(&init_client, true);
    }

    // Verify ServerLeaseToken::satisfy_if_unmodified asserts LEASE_SIGNAL_SATISFIED only on the
    // first unmodified call and yields once satisfy, unsatisfy, or satisfy_if_unmodified has run.
    #[test_case(|_token, _client| {}, true ; "unmodified")]
    #[test_case(|token, _client| token.unsatisfy().unwrap(), false ; "after_unsatisfy")]
    #[test_case(
        |token, client| {
            token.satisfy().unwrap();
            client
                .signal(
                    zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                    zx::Signals::NONE,
                )
                .unwrap();
        },
        false ;
        "after_satisfy"
    )]
    #[test_case(
        |token, client| {
            token.satisfy_if_unmodified().unwrap();
            client
                .signal(
                    zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                    zx::Signals::NONE,
                )
                .unwrap();
        },
        false ;
        "after_prior_satisfy_if_unmodified"
    )]
    #[fuchsia::test]
    fn server_lease_token_satisfy_if_unmodified_respects_prior_modification(
        prepare: fn(&ServerLeaseToken, &fpb::LeaseToken),
        expected_satisfied: bool,
    ) {
        let (client, server) = fpb::LeaseToken::create();
        let token = ServerLeaseToken::new(server);
        prepare(&token, &client);
        token.satisfy_if_unmodified().unwrap();
        assert_lease_satisfied(&client, expected_satisfied);
    }

    // Verify auto-satisfied Topology::Lease asserts LEASE_SIGNAL_SATISFIED on LeaseToken before
    // sending the Topology::Lease FIDL reply.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_auto_satisfy_signals_lease_before_reply() {
        let (topology, proxy) = FakeTopology::spawn();
        let elem = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("auto_order_elem".to_string()),
                valid_levels: Some(vec![0, 1]),
                ..Default::default()
            })
            .unwrap();
        let dep_token = elem.create_dependency_token();
        let (client_lease, server_lease) = fpb::LeaseToken::create();

        const LEASE_KEY: u64 = 1;
        const REPLY_KEY: u64 = 2;
        let port = zx::Port::create();
        client_lease
            .wait_async(
                &port,
                LEASE_KEY,
                zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
                zx::WaitAsyncOpts::empty(),
            )
            .unwrap();
        let proxy_channel: &zx::Channel = proxy.as_channel().as_ref();
        proxy_channel
            .wait_async(&port, REPLY_KEY, zx::Signals::CHANNEL_READABLE, zx::WaitAsyncOpts::empty())
            .unwrap();

        proxy
            .lease(direct_lease_schema(server_lease, "ordered_lease", &dep_token, None))
            .await
            .unwrap()
            .unwrap();

        let first = port.wait(zx::MonotonicInstant::INFINITE_PAST).unwrap();
        let second = port.wait(zx::MonotonicInstant::INFINITE_PAST).unwrap();
        assert_eq!(first.key(), LEASE_KEY);
        assert_eq!(second.key(), REPLY_KEY);
        assert_lease_satisfied(&client_lease, true);
    }

    // Verify FakeTopologyBuilder::permissive accepts unregistered external DependencyTokens,
    // records their metadata, and tracks leases on mixed registered/unregistered leases.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_builder_permissive_accepts_unregistered_tokens() {
        let (topology, proxy) = FakeTopology::builder().permissive().spawn();

        let external_token = fpb::DependencyToken::create();
        let external_koid = external_token.koid().unwrap();
        let (client_lease, server_lease) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(server_lease),
                lease_name: Some("external".to_string()),
                dependencies: Some(vec![fpb::LeaseDependency {
                    requires_token: Some(
                        external_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                    ),
                    requires_level: Some(1),
                    ..Default::default()
                }]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let record = topology.next_lease().await;
        assert!(record.is_active());
        assert_eq!(record.lease_name(), "external");
        assert_eq!(
            record.dependencies(),
            &[RecordedLeaseDependency {
                requires_token_koid: external_koid,
                requires_level: Some(1),
                requires_level_by_preference: None,
            }]
        );
        assert_lease_satisfied(&client_lease, true);
        assert_eq!(topology.active_leases().len(), 1);
        assert_eq!(topology.leases().len(), 1);

        // Distinct unregistered tokens in one lease are accepted (dedup is by KOID only).
        let (external_token_a, external_token_b) =
            (fpb::DependencyToken::create(), fpb::DependencyToken::create());
        let (koid_a, koid_b) = (external_token_a.koid().unwrap(), external_token_b.koid().unwrap());
        let (_two_client, two_server) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(two_server),
                lease_name: Some("two_external".to_string()),
                dependencies: Some(vec![
                    fpb::LeaseDependency {
                        requires_token: Some(external_token_a),
                        requires_level: Some(1),
                        ..Default::default()
                    },
                    fpb::LeaseDependency {
                        requires_token: Some(external_token_b),
                        requires_level: Some(1),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let two_record = topology.next_lease().await;
        assert_eq!(
            two_record
                .dependencies()
                .iter()
                .map(|dependency| dependency.requires_token_koid)
                .collect::<Vec<_>>(),
            vec![koid_a, koid_b]
        );
        assert!(two_record.is_active());
        assert_eq!(topology.active_leases().len(), 2);

        // Registered elements inside a permissive topology still validate levels and record leases,
        // even when paired after an unregistered dependency in the same lease.
        let registered_element = topology.add_simple_element("reg_elem", &[0, 2], 0);
        let registered_token = registered_element.create_dependency_token();
        let registered_koid = registered_token.koid().unwrap();
        let mixed_external_token = fpb::DependencyToken::create();
        let mixed_external_koid = mixed_external_token.koid().unwrap();
        let (mixed_client, mixed_server) = fpb::LeaseToken::create();
        proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(mixed_server),
                lease_name: Some("mixed_permissive".to_string()),
                dependencies: Some(vec![
                    fpb::LeaseDependency {
                        requires_token: Some(mixed_external_token),
                        requires_level_by_preference: Some(vec![3, 1]),
                        ..Default::default()
                    },
                    fpb::LeaseDependency {
                        requires_token: Some(registered_token),
                        requires_level: Some(2),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let mixed_record = topology.next_lease().await;
        assert_eq!(mixed_record.lease_name(), "mixed_permissive");
        assert_eq!(
            mixed_record.dependencies(),
            &[
                RecordedLeaseDependency {
                    requires_token_koid: mixed_external_koid,
                    requires_level: None,
                    requires_level_by_preference: Some(vec![3, 1]),
                },
                RecordedLeaseDependency {
                    requires_token_koid: registered_koid,
                    requires_level: Some(2),
                    requires_level_by_preference: None,
                },
            ]
        );
        assert!(mixed_record.is_active());
        assert_eq!(topology.active_leases().len(), 3);
        drop(mixed_client);
        mixed_record.wait_until_dropped().await;
        assert!(!mixed_record.is_active());
        assert_eq!(topology.active_leases().len(), 2);
    }

    // Verify permissive mode still rejects duplicate tokens, empty preference lists, missing levels,
    // missing tokens, and invalid levels on registered elements without recording lease state.
    #[derive(Clone, Copy)]
    enum PermissiveRejectCase {
        DuplicateExternalToken,
        EmptyPreferenceList,
        MissingLevels,
        MissingToken,
        InvalidRegisteredLevel,
        MixedInvalidRegisteredLevel,
    }

    #[test_case(PermissiveRejectCase::DuplicateExternalToken => fpb::LeaseError::InvalidArgument; "duplicate_external_token")]
    #[test_case(PermissiveRejectCase::EmptyPreferenceList => fpb::LeaseError::InvalidLevel; "empty_preference_list")]
    #[test_case(PermissiveRejectCase::MissingLevels => fpb::LeaseError::InvalidLevel; "missing_levels")]
    #[test_case(PermissiveRejectCase::MissingToken => fpb::LeaseError::NotAuthorized; "missing_token")]
    #[test_case(PermissiveRejectCase::InvalidRegisteredLevel => fpb::LeaseError::InvalidLevel; "invalid_registered_level")]
    #[test_case(PermissiveRejectCase::MixedInvalidRegisteredLevel => fpb::LeaseError::InvalidLevel; "mixed_invalid_registered_level")]
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_builder_permissive_rejects_invalid_leases(
        case: PermissiveRejectCase,
    ) -> fpb::LeaseError {
        let (topology, proxy) = FakeTopology::builder().permissive().spawn();
        let registered_element = topology.add_simple_element("reg_elem", &[0, 2], 0);
        let registered_token = registered_element.create_dependency_token();
        let external_token = fpb::DependencyToken::create();

        let dependencies = match case {
            PermissiveRejectCase::DuplicateExternalToken => vec![
                fpb::LeaseDependency {
                    requires_token: Some(
                        external_token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                    ),
                    requires_level: Some(1),
                    ..Default::default()
                },
                fpb::LeaseDependency {
                    requires_token: Some(external_token),
                    requires_level: Some(2),
                    ..Default::default()
                },
            ],
            PermissiveRejectCase::EmptyPreferenceList => vec![fpb::LeaseDependency {
                requires_token: Some(external_token),
                requires_level: Some(1),
                requires_level_by_preference: Some(vec![]),
                ..Default::default()
            }],
            PermissiveRejectCase::MissingLevels => {
                vec![fpb::LeaseDependency {
                    requires_token: Some(external_token),
                    ..Default::default()
                }]
            }
            PermissiveRejectCase::MissingToken => {
                vec![fpb::LeaseDependency { requires_level: Some(1), ..Default::default() }]
            }
            PermissiveRejectCase::InvalidRegisteredLevel => vec![fpb::LeaseDependency {
                requires_token: Some(registered_token),
                requires_level: Some(99),
                ..Default::default()
            }],
            PermissiveRejectCase::MixedInvalidRegisteredLevel => vec![
                fpb::LeaseDependency {
                    requires_token: Some(external_token),
                    requires_level: Some(1),
                    ..Default::default()
                },
                fpb::LeaseDependency {
                    requires_token: Some(registered_token),
                    requires_level: Some(99),
                    ..Default::default()
                },
            ],
        };

        let (_client, server) = fpb::LeaseToken::create();
        let err = proxy
            .lease(fpb::LeaseSchema {
                lease_token: Some(server),
                lease_name: Some("rejected".to_string()),
                dependencies: Some(dependencies),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap_err();
        assert!(topology.leases().is_empty());
        assert!(topology.active_leases().is_empty());
        err
    }

    // Verify FakeTopology::create_client_end closes its channel immediately when FakeTopology
    // drops before the deferred binding task polls or when its enclosing Scope is already cancelled.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_create_client_end_teardown_closes_channel() {
        let topology = FakeTopology::new();
        let dropped_before_poll = topology.create_client_end().into_proxy();
        drop(topology);
        assert!(
            dropped_before_poll
                .add_element(fpb::ElementSchema::default())
                .await
                .unwrap_err()
                .is_closed()
        );

        let scope = fasync::Scope::new();
        let scoped_topology = scope.compute(async { FakeTopology::new() }).await;
        scope.cancel().await;
        let cancelled_client_end = scoped_topology.create_client_end();
        assert_eq!(cancelled_client_end.channel().is_closed(), Ok(true));
        let cancelled_proxy = cancelled_client_end.into_proxy();
        assert!(
            cancelled_proxy
                .add_element(fpb::ElementSchema::default())
                .await
                .unwrap_err()
                .is_closed()
        );
    }

    // Verify DirectLeaseRecord::close_token revokes a single lease in isolation, synchronously
    // closes the client LeaseToken peer even while concurrent wait_until_dropped futures or
    // post-satisfy parked watchers remain, updates is_active/is_lease_active and satisfy/unsatisfy
    // errors, and synchronously completes a parked Topology::Lease call with Ok(()).
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_direct_lease_close_token_revokes_single_lease() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "fault_elem").await;

        let (c1, s1) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s1, "lease_1", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        let r1 = topology.next_lease().await;

        let (c_keep, s_keep) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s_keep, "lease_keep", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        let r_keep = topology.next_lease().await;

        assert!(r1.is_active());
        assert_eq!(topology.active_leases().len(), 2);

        let mut wait_r1_dropped = fasync::Scope::current().compute({
            let r1 = r1.clone();
            async move { r1.wait_until_dropped().await }
        });
        let mut wait_r1_dropped_b = fasync::Scope::current().compute({
            let r1 = r1.clone();
            async move { r1.wait_until_dropped().await }
        });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_r1_dropped).await.is_pending());
        assert!(futures::poll!(&mut wait_r1_dropped_b).is_pending());

        // Revoking r1 closes c1 synchronously (while wait_r1_dropped and wait_r1_dropped_b tasks
        // are parked), updates active_leases/is_lease_active, wakes both waiters, and preserves
        // r_keep.
        r1.close_token();
        assert_eq!(c1.is_closed(), Ok(true));
        assert!(!r1.is_active());
        assert!(r_keep.is_active());
        assert_eq!(topology.active_leases().len(), 1);
        assert!(!topology.is_lease_active("lease_1"));
        assert!(topology.is_lease_active("lease_keep"));
        assert_eq!(r1.satisfy(), Err(zx::Status::PEER_CLOSED));
        assert_eq!(r1.unsatisfy(), Err(zx::Status::PEER_CLOSED));
        wait_r1_dropped.await;
        wait_r1_dropped_b.await;
        r1.wait_until_dropped().await;
        assert_eq!(c_keep.is_closed(), Ok(false));

        // Revoking a Manual lease after satisfy() still closes its client peer synchronously even
        // though the background handle_lease watcher remains parked.
        let (c_sat, s_sat) = fpb::LeaseToken::create();
        let sat_schema = direct_lease_schema(s_sat, "lease_post_satisfy", &dep_token, None);
        let mut sat_fut = fasync::Scope::current().compute({
            let proxy = proxy.clone();
            async move { proxy.lease(sat_schema).await }
        });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut sat_fut).await.is_pending());
        let r_sat = topology.next_lease().await;
        r_sat.satisfy().unwrap();
        assert_eq!(sat_fut.await.unwrap(), Ok(()));
        r_sat.close_token();
        assert_eq!(c_sat.is_closed(), Ok(true));
        r_sat.wait_until_dropped().await;

        // Revoking a parked manual lease synchronously closes c_parked and completes Lease with
        // Ok(()) (without asserting LEASE_SIGNAL_SATISFIED), beating subsequent topology drop.
        let (c_parked, s_parked) = fpb::LeaseToken::create();
        let parked_schema = direct_lease_schema(s_parked, "lease_parked", &dep_token, None);
        let mut parked_fut =
            fasync::Scope::current().compute(async move { proxy.lease(parked_schema).await });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_fut).await.is_pending());
        let r_parked = topology.next_lease().await;
        r_parked.close_token();
        drop(topology);
        assert_eq!(c_parked.is_closed(), Ok(true));
        assert_eq!(parked_fut.await.unwrap(), Ok(()));
        assert_lease_satisfied(&c_parked, false);
    }

    // Verify DirectLeaseRecord::drop_pending_responder ignores unparked leases, drops a parked
    // Topology::Lease responder once while leaving the server LeaseToken open until close_token(),
    // closes the Topology channel, and transitions waiters to closed/fail-fast.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_drop_pending_responder_closes_channel() {
        let (topology, proxy) =
            FakeTopology::builder().lease_satisfaction(LeaseSatisfaction::Manual).spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "responder_elem").await;

        let (_c_unparked, s_unparked) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s_unparked, "lease_unparked", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        let unparked_record = topology.next_lease().await;
        assert!(!unparked_record.drop_pending_responder());

        let (c, s) = fpb::LeaseToken::create();
        let schema = direct_lease_schema(s, "lease_drop_responder", &dep_token, None);
        let mut parked_fut =
            fasync::Scope::current().compute(async move { proxy.lease(schema).await });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_fut).await.is_pending());
        let record = topology.next_lease().await;
        assert!(record.drop_pending_responder());
        assert!(!record.drop_pending_responder());
        assert!(record.is_active());
        assert_eq!(c.is_closed(), Ok(false));
        record.close_token();
        assert_eq!(c.is_closed(), Ok(true));
        assert!(parked_fut.await.unwrap_err().is_closed());
        assert!(topology.try_next_lease().await.is_none());
    }

    // Verify retained FakeTopology and DirectLeaseRecord handles (even after polling
    // wait_until_dropped) can outlive their executor without panicking at executor drop.
    #[fuchsia::test]
    fn topology_direct_lease_record_can_outlive_executor() {
        let mut exec = fasync::LocalExecutor::default();
        let (topology, record, client_lease) = exec.run_singlethreaded(async {
            let (topology, proxy) = FakeTopology::spawn();
            let dep_token = add_element_with_registered_dep_token(&proxy, "exec_elem").await;
            let (client_lease, server_lease) = fpb::LeaseToken::create();
            proxy
                .lease(direct_lease_schema(server_lease, "exec_lease", &dep_token, None))
                .await
                .unwrap()
                .unwrap();
            let record = topology.next_lease().await;
            {
                let mut wait = pin!(record.wait_until_dropped());
                assert!(futures::poll!(&mut wait).is_pending());
            }
            (topology, record, client_lease)
        });
        drop(exec);
        drop(client_lease);
        assert!(!record.is_active());
        drop(record);
        drop(topology);
    }

    // Verify set_drop_lease_requests drops Lease requests without recording them, preserves
    // non-Lease RPCs, and restores normal Lease handling when disabled again.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_set_drop_lease_requests_injects_and_recovers() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "drop_req_elem").await;
        topology.set_drop_lease_requests(true);

        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("allowed_while_dropping".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let (c_drop, s_drop) = fpb::LeaseToken::create();
        assert!(
            proxy
                .lease(direct_lease_schema(s_drop, "dropped_lease", &dep_token, Some(true)))
                .await
                .unwrap_err()
                .is_closed()
        );
        assert!(topology.leases().is_empty());
        assert_eq!(c_drop.is_closed(), Ok(true));

        topology.set_drop_lease_requests(false);
        let proxy2 = topology.create_proxy();
        let (_c_ok, s_ok) = fpb::LeaseToken::create();
        proxy2
            .lease(direct_lease_schema(s_ok, "recovered_lease", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(topology.next_lease().await.lease_name(), "recovered_lease");
    }

    // Verify FakeTopologyBuilder::spawn_sync and FakeTopology::create_sync_proxy serve synchronous
    // TopologySynchronousProxy callers, including create_sync_proxy invoked off the executor thread.
    #[fuchsia::test]
    async fn topology_sync_proxy_serves_requests() {
        let (topology, sync_proxy) = FakeTopology::builder().permissive().spawn_sync();
        let dep_token = fpb::DependencyToken::create();
        let (client_lease, server_lease) = fpb::LeaseToken::create();

        fasync::unblock(move || {
            sync_proxy
                .lease(
                    fpb::LeaseSchema {
                        lease_token: Some(server_lease),
                        lease_name: Some("sync_lease".to_string()),
                        dependencies: Some(vec![fpb::LeaseDependency {
                            requires_token: Some(dep_token),
                            requires_level: Some(1),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    zx::MonotonicInstant::INFINITE,
                )
                .unwrap()
                .unwrap();
        })
        .await;

        let record = topology.next_lease().await;
        assert_eq!(record.lease_name(), "sync_lease");
        assert_lease_satisfied(&client_lease, true);

        let topology_for_thread = topology.clone();
        let (thread_client, thread_server) = fpb::LeaseToken::create();
        let external_token = fpb::DependencyToken::create();
        fasync::unblock(move || {
            let sync_from_worker = topology_for_thread.create_sync_proxy();
            sync_from_worker
                .lease(
                    fpb::LeaseSchema {
                        lease_token: Some(thread_server),
                        lease_name: Some("thread_sync_lease".to_string()),
                        dependencies: Some(vec![fpb::LeaseDependency {
                            requires_token: Some(external_token),
                            requires_level: Some(1),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    zx::MonotonicInstant::INFINITE,
                )
                .unwrap()
                .unwrap();
        })
        .await;
        let thread_record = topology.next_lease().await;
        assert_eq!(thread_record.lease_name(), "thread_sync_lease");
        assert_lease_satisfied(&thread_client, true);
    }

    // Verify synchronous proxies fail promptly with channel closure when FakeTopology drops before
    // binding or when its enclosing Scope is already cancelled.
    #[fuchsia::test]
    async fn topology_sync_proxy_closed_teardown_returns_err() {
        let (topology, sync_proxy) = FakeTopology::builder().spawn_sync();
        drop(topology);
        fasync::unblock(move || {
            let err = sync_proxy
                .add_element(fpb::ElementSchema::default(), zx::MonotonicInstant::INFINITE)
                .unwrap_err();
            assert!(err.is_closed(), "expected closed channel error, got {err:?}");
        })
        .await;

        let scope = fasync::Scope::new();
        let scoped_topology = scope.compute(async { FakeTopology::new() }).await;
        scope.cancel().await;
        fasync::unblock(move || {
            let sync_proxy = scoped_topology.create_sync_proxy();
            let err = sync_proxy
                .add_element(fpb::ElementSchema::default(), zx::MonotonicInstant::INFINITE)
                .unwrap_err();
            assert!(err.is_closed(), "expected closed channel error, got {err:?}");
        })
        .await;
    }

    // Verify add_simple_element registers valid_levels/initial_current_level synchronously.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_add_simple_element_sets_initial_state() {
        let topology = FakeTopology::new();
        let plain = topology.add_simple_element("plain", &[0, 1, 2], 1);
        assert_eq!(plain.name(), "plain");
        assert_eq!(plain.valid_levels(), &[0, 1, 2]);
        assert_eq!(plain.initial_level(), Some(1));
        assert_eq!(topology.wait_for_element("plain").await.current_level(), Some(1));
    }

    // Verify spawn_drive_levels_and_close drives levels, closes the runner on completion, and
    // pairs with wait_for_element_level.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_spawn_drive_levels_and_close_completes_and_closes_runner() {
        let (topology, _proxy) = FakeTopology::spawn();
        let (runner, runner_client) = BasicElementRunner::spawn();
        let element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("simple_with_runner".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();

        let driver = element.spawn_drive_levels_and_close([1, 2]);
        topology.wait_for_element_level("simple_with_runner", 2).await;
        driver.await.unwrap();
        assert_eq!(runner.level_history(), vec![1, 2]);

        let (manual_client, mut manual_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        let manual_element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("manual_runner_close".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 3]),
                element_runner: Some(manual_client),
                ..Default::default()
            })
            .unwrap();
        let manual_driver = manual_element.spawn_drive_levels_and_close([3]);
        match manual_stream.next().await.unwrap().unwrap() {
            fpb::ElementRunnerRequest::SetLevel { level, responder } => {
                assert_eq!(level, 3);
                responder.send().unwrap();
            }
            other => panic!("unexpected ElementRunner request: {other:?}"),
        }
        manual_driver.await.unwrap();
        assert!(manual_stream.next().await.is_none());
    }

    // Verify spawn_drive_levels_and_close with no levels closes the runner without any SetLevel.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_spawn_drive_levels_and_close_empty_levels_only_closes_runner() {
        let topology = FakeTopology::new();
        let (client, mut stream) = create_request_stream::<fpb::ElementRunnerMarker>();
        let element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("empty_drive".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_runner: Some(client),
                ..Default::default()
            })
            .unwrap();
        element.spawn_drive_levels_and_close([]).await.unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(element.level_history(), vec![0]);
    }

    // Verify dropping the Task returned by spawn_drive_levels_and_close cancels remaining
    // transitions and skips close_runner().
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_spawn_drive_levels_and_close_drop_cancels_and_leaves_runner_open() {
        let topology = FakeTopology::new();
        let (client, mut stream) = create_request_stream::<fpb::ElementRunnerMarker>();
        let element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("cancel_driver".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                element_runner: Some(client),
                ..Default::default()
            })
            .unwrap();
        let driver = element.spawn_drive_levels_and_close([1, 2]);
        let responder = match stream.next().await.unwrap().unwrap() {
            fpb::ElementRunnerRequest::SetLevel { level, responder } => {
                assert_eq!(level, 1);
                responder
            }
            other => panic!("unexpected ElementRunner request: {other:?}"),
        };
        drop(driver);
        responder.send().unwrap();
        let mut next_req = stream.next();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut next_req).await.is_pending());
        assert_eq!(element.level_history(), vec![0]);
    }

    // Verify spawn_drive_levels_and_close still calls close_runner() if drive_levels errors.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_spawn_drive_levels_and_close_closes_runner_on_error() {
        let topology = FakeTopology::new();
        let (error_client, error_stream) = create_request_stream::<fpb::ElementRunnerMarker>();
        let error_element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("err_runner_close".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_runner: Some(error_client),
                ..Default::default()
            })
            .unwrap();
        drop(error_stream);
        let error_driver = error_element.spawn_drive_levels_and_close([1]);
        assert!(error_driver.await.unwrap_err().is_closed());
        // set_level only succeeds without a runner, proving close_runner() ran on the error path.
        error_element.set_level(1).await.unwrap();
        assert_eq!(error_element.level_history(), vec![0, 1]);
    }

    // Verify wait_for_element_level excludes already-overwritten historical levels when the
    // element is already registered on first poll.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_wait_for_element_level_ignores_stale_history_when_already_registered() {
        let topology = FakeTopology::new();
        let element = topology.add_simple_element("already_registered", &[0, 1, 2], 0);
        element.drive_levels([2, 1]).await.unwrap();

        topology.wait_for_element_level("already_registered", 1).await;

        let mut wait_stale = pin!(topology.wait_for_element_level("already_registered", 2));
        assert!(futures::poll!(&mut wait_stale).is_pending());
        element.set_level(2).await.unwrap();
        wait_stale.await;
    }

    // Verify wait_for_element_level still resolves when an unregistered element is registered and
    // transitions through the expected level (including initial_current_level) before re-poll,
    // and stays pending across registration until the expected level arrives.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_wait_for_element_level_observes_transitions_before_repoll() {
        let (topology, _proxy) = FakeTopology::spawn();
        let mut wait_transition = pin!(topology.wait_for_element_level("late_trans", 1));
        assert!(futures::poll!(&mut wait_transition).is_pending());

        let (runner, runner_client) = BasicElementRunner::spawn();
        let element = topology
            .add_element(fpb::ElementSchema {
                element_name: Some("late_trans".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .unwrap();
        element.drive_levels([1, 2]).await.unwrap();
        wait_transition.await;
        assert_eq!(runner.level_history(), vec![1, 2]);

        let mut wait_initial = pin!(topology.wait_for_element_level("late_init", 1));
        assert!(futures::poll!(&mut wait_initial).is_pending());
        let initial_element = topology.add_simple_element("late_init", &[0, 1], 1);
        initial_element.set_level(0).await.unwrap();
        wait_initial.await;

        let mut wait_pending = pin!(topology.wait_for_element_level("late_pending", 2));
        assert!(futures::poll!(&mut wait_pending).is_pending());
        let pending_element = topology.add_simple_element("late_pending", &[0, 1, 2], 0);
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_pending).await.is_pending());
        pending_element.set_level(2).await.unwrap();
        wait_pending.await;
    }

    // Verify wait_for_element and next_lease fail fast with a diagnostic panic when all served
    // Topology channels close before the expected element or lease arrives.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered"
    )]
    async fn topology_wait_for_element_panics_when_channels_closed() {
        let (topology, proxy) = FakeTopology::spawn();
        {
            let mut probe = pin!(topology.wait_for_element("probe_before_close"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.wait_for_element("missing"));
        assert!(futures::poll!(&mut wait).is_pending());
        drop(proxy);
        wait.await;
    }

    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before another Topology::Lease arrived (recorded leases: 1)"
    )]
    async fn topology_next_lease_panics_when_channels_closed() {
        let (topology, proxy) = FakeTopology::spawn();
        let dep_token = add_element_with_registered_dep_token(&proxy, "lease_elem").await;
        let (_c, s) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s, "prior_lease", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(topology.next_lease().await.lease_name(), "prior_lease");

        {
            let mut probe = pin!(topology.try_next_lease());
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.next_lease());
        assert!(futures::poll!(&mut wait).is_pending());
        drop(proxy);
        wait.await;
    }

    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered (registered: [\"first\"])"
    )]
    async fn topology_wait_for_element_panics_after_service_fs_and_clients_close() {
        let topology = FakeTopology::new();
        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());
        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());

        let dir_proxy = dir_client.into_proxy();
        let proxy = connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("first".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        {
            let mut wait_before_fs_close = pin!(topology.wait_for_element("before_fs_close"));
            assert!(futures::poll!(&mut wait_before_fs_close).is_pending());
            drop(proxy);
            assert!(
                fasync::TestExecutor::poll_until_stalled(&mut wait_before_fs_close)
                    .await
                    .is_pending()
            );
        }

        let mut wait = pin!(topology.wait_for_element("missing"));
        assert!(futures::poll!(&mut wait).is_pending());
        fasync::Scope::current().spawn(async move {
            fs_scope.cancel().await;
        });
        wait.await;
    }

    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'unused_fs' was registered"
    )]
    async fn topology_wait_for_element_panics_when_unused_service_fs_closes() {
        let topology = FakeTopology::new();
        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());
        let (_dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());

        {
            let mut probe = pin!(topology.wait_for_element("probe_before_fs_close"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.wait_for_element("unused_fs"));
        assert!(futures::poll!(&mut wait).is_pending());
        fs_scope.cancel().await;
        wait.await;
    }

    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered"
    )]
    async fn topology_wait_for_element_level_panics_when_channels_closed() {
        let (topology, proxy) = FakeTopology::spawn();
        {
            let mut probe = pin!(topology.wait_for_element_level("probe_before_close", 1));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.wait_for_element_level("missing", 1));
        assert!(futures::poll!(&mut wait).is_pending());
        drop(proxy);
        wait.await;
    }

    // Verify wait_for_element_level still resolves via FakeElement::set_level once registered even
    // if all Topology channels close before the expected level is reached.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_wait_for_element_level_resolves_after_channels_close_if_registered() {
        let (topology, proxy) = FakeTopology::spawn();
        let _dep = add_element_with_registered_dep_token(&proxy, "post_reg_elem").await;
        let elem = topology.element("post_reg_elem").unwrap();
        let mut wait_level = pin!(topology.wait_for_element_level("post_reg_elem", 1));
        assert!(futures::poll!(&mut wait_level).is_pending());

        drop(proxy);
        let _: Poll<()> =
            fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        assert!(futures::poll!(&mut wait_level).is_pending());

        elem.set_level(1).await.unwrap();
        wait_level.await;
    }

    // Verify try_wait_for_element and try_next_lease resolve to Some when an element/lease
    // arrives while channels are active and return None without panicking once all channels close.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_try_waiters_return_none_when_channels_closed() {
        let (topology, proxy) = FakeTopology::spawn();
        let mut try_arriving_elem = pin!(topology.try_wait_for_element("arrived"));
        let mut try_arriving_lease = pin!(topology.try_next_lease());
        assert!(
            fasync::TestExecutor::poll_until_stalled(&mut try_arriving_elem).await.is_pending()
        );
        assert!(futures::poll!(&mut try_arriving_lease).is_pending());

        let dep_token = add_element_with_registered_dep_token(&proxy, "arrived").await;
        let (_c, s) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s, "arrived_lease", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(try_arriving_elem.await.unwrap().name(), "arrived");
        assert_eq!(try_arriving_lease.await.unwrap().lease_name(), "arrived_lease");

        let mut try_elem = pin!(topology.try_wait_for_element("never"));
        let mut try_lease = pin!(topology.try_next_lease());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut try_elem).await.is_pending());
        assert!(futures::poll!(&mut try_lease).is_pending());

        drop(proxy);
        assert!(try_elem.await.is_none());
        assert!(try_lease.await.is_none());
    }

    // Verify fresh FakeTopology::new() (ever_served == false) keeps waiters pending, and already
    // registered elements / queued leases still resolve after all served channels close.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_waiters_before_first_serve_and_for_existing_items_after_close() {
        let topology = FakeTopology::new();
        let mut wait_elem = pin!(topology.wait_for_element("late"));
        let mut wait_lease = pin!(topology.next_lease());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_elem).await.is_pending());
        assert!(futures::poll!(&mut wait_lease).is_pending());

        let proxy = topology.create_proxy();
        let dep_token = add_element_with_registered_dep_token(&proxy, "late").await;
        let (_c, s) = fpb::LeaseToken::create();
        proxy
            .lease(direct_lease_schema(s, "queued", &dep_token, Some(true)))
            .await
            .unwrap()
            .unwrap();
        drop(proxy);
        let _: Poll<()> =
            fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;

        assert_eq!(wait_elem.await.name(), "late");
        assert_eq!(topology.wait_for_element("late").await.name(), "late");
        assert_eq!(wait_lease.await.lease_name(), "queued");
    }

    // Verify reverse close order (ServiceFs closes while a connected client stays open) and
    // multi-stream refcounting (2 -> 1 -> 0) keep waiters pending until the final stream closes.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'never_registered' was registered"
    )]
    async fn topology_fail_fast_reverse_close_order_and_multi_stream_refcount() {
        let topology = FakeTopology::new();
        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());
        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());

        let dir_proxy = dir_client.into_proxy();
        let svc_proxy = connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        svc_proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("connected_via_fs".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        let extra_proxy = topology.create_proxy();

        {
            let mut probe = pin!(topology.wait_for_element("before_any_close"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.wait_for_element("never_registered"));
        assert!(futures::poll!(&mut wait).is_pending());

        // Cancel ServiceFs first: active_streams == 2 keeps wait pending.
        fs_scope.cancel().await;
        {
            let mut probe = pin!(topology.wait_for_element("after_fs_cancel"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        assert!(futures::poll!(&mut wait).is_pending());

        // Drop extra_proxy: active_streams == 1 still keeps wait pending.
        drop(extra_proxy);
        {
            let mut probe = pin!(topology.wait_for_element("after_extra_drop"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        assert!(futures::poll!(&mut wait).is_pending());

        // Drop the final connected proxy: wait must now wake and panic.
        drop(svc_proxy);
        wait.await;
    }

    // Verify creating a client end on an already-cancelled enclosing Scope closes its endpoint,
    // cleans up active_streams, and wakes parked waiters.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before another Topology::Lease arrived"
    )]
    async fn topology_cancelled_scope_client_end_panics_next_lease() {
        let child_scope = fasync::Scope::new();
        let topology = child_scope.compute(async { FakeTopology::new() }).await;
        child_scope.cancel().await;

        {
            let mut probe = pin!(topology.try_next_lease());
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.next_lease());
        assert!(futures::poll!(&mut wait).is_pending());
        let topology_for_task = topology.clone();
        fasync::Scope::current().spawn(async move {
            let client_end = topology_for_task.create_client_end();
            assert_eq!(client_end.channel().is_closed(), Ok(true));
        });
        wait.await;
    }

    // Verify multiple ServiceFs registrations refcount active_service_fs (2 -> 1 -> 0) without
    // double-decrementing when the first ServiceFs drops its internal scope task.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_multi_service_fs_refcount_keeps_waiter_until_last_closes() {
        let topology = FakeTopology::new();
        let mut fs1 = ServiceFs::new();
        topology.add_to_service_fs(&mut fs1.root_dir());
        let (_dir_client1, dir_server1) = create_endpoints();
        fs1.serve_connection(dir_server1).unwrap();
        let fs_scope1 = fasync::Scope::new();
        fs_scope1.spawn(fs1.collect::<()>());

        let mut fs2 = ServiceFs::new();
        topology.add_to_service_fs(&mut fs2.root_dir());
        let (_dir_client2, dir_server2) = create_endpoints();
        fs2.serve_connection(dir_server2).unwrap();
        let fs_scope2 = fasync::Scope::new();
        fs_scope2.spawn(fs2.collect::<()>());

        let mut try_wait = fasync::Scope::current().compute({
            let topology = topology.clone();
            async move { topology.try_wait_for_element("never").await }
        });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut try_wait).await.is_pending());

        fs_scope1.cancel().await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut try_wait).await.is_pending());

        fs_scope2.cancel().await;
        assert!(try_wait.await.is_none());
    }

    // Verify cancelling FakeTopology's enclosing Scope while a stream is active cleans up
    // active_streams and wakes parked waiters even while the client proxy remains open.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered"
    )]
    async fn topology_scope_cancel_while_serving_panics_parked_waiter() {
        let child_scope = fasync::Scope::new();
        let (topology, _proxy) = child_scope.compute(async { FakeTopology::spawn() }).await;
        {
            let mut probe = pin!(topology.wait_for_element("probe_before_cancel"));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut probe).await.is_pending());
        }
        let mut wait = pin!(topology.wait_for_element("missing"));
        assert!(futures::poll!(&mut wait).is_pending());
        fasync::Scope::current().spawn(async move {
            child_scope.cancel().await;
        });
        wait.await;
    }

    // Verify cancelling FakeTopology's enclosing Scope while registered in a live ServiceFs clears
    // active_service_fs, rejects subsequent ServiceFs connections, and wakes parked waiters.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered"
    )]
    async fn topology_service_fs_scope_cancel_panics_parked_waiter() {
        let child_scope = fasync::Scope::new();
        let topology = child_scope.compute(async { FakeTopology::new() }).await;
        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());
        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());
        let dir_proxy = dir_client.into_proxy();

        let mut parked_try = fasync::Scope::current().compute({
            let topology = topology.clone();
            async move { topology.try_wait_for_element("parked_before_scope_cancel").await }
        });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_try).await.is_pending());
        let mut wait = pin!(topology.wait_for_element("missing"));
        assert!(futures::poll!(&mut wait).is_pending());

        child_scope.cancel().await;
        assert!(parked_try.await.is_none());
        let late_proxy =
            connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        assert_eq!(late_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));
        wait.await;
    }

    // Verify registering add_to_service_fs on an already-cancelled FakeTopology Scope still wakes
    // parked waiters and closes incoming ServiceFs connections immediately.
    #[fuchsia::test(logging = false, allow_stalls = false)]
    #[should_panic(
        expected = "FakeTopology channels closed before element 'missing' was registered"
    )]
    async fn topology_add_to_service_fs_on_cancelled_scope_panics_waiter() {
        let child_scope = fasync::Scope::new();
        let topology = child_scope.compute(async { FakeTopology::new() }).await;
        child_scope.cancel().await;

        let mut parked_try = fasync::Scope::current().compute({
            let topology = topology.clone();
            async move { topology.try_wait_for_element("parked_before_service_fs").await }
        });
        assert!(fasync::TestExecutor::poll_until_stalled(&mut parked_try).await.is_pending());

        let mut fs = ServiceFs::new();
        topology.add_to_service_fs(&mut fs.root_dir());
        assert!(parked_try.await.is_none());
        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let fs_scope = fasync::Scope::new();
        fs_scope.spawn(fs.collect::<()>());
        let dir_proxy = dir_client.into_proxy();
        let late_proxy =
            connect_to_protocol_at_dir_root::<fpb::TopologyMarker>(&dir_proxy).unwrap();
        assert_eq!(late_proxy.on_closed().await, Ok(zx::Signals::CHANNEL_PEER_CLOSED));

        topology.wait_for_element("missing").await;
    }

    // Verify create_client_end synchronously reserves active_streams before the spawned task polls
    // so waiters do not fail fast when opening a new client end after a prior stream closed.
    #[fuchsia::test(allow_stalls = false)]
    async fn topology_create_client_end_after_prior_close_keeps_waiter_alive() {
        let (topology, proxy1) = FakeTopology::spawn();
        drop(proxy1);
        let _: Poll<()> =
            fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;

        let client_end = topology.create_client_end();
        let mut wait = pin!(topology.wait_for_element("reopened"));
        assert!(futures::poll!(&mut wait).is_pending());

        let proxy2 = client_end.into_proxy();
        proxy2
            .add_element(fpb::ElementSchema {
                element_name: Some("reopened".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wait.await.name(), "reopened");
    }
}
