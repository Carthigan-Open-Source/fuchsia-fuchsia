// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::element_control::{DependencyFilter, FakeElementControl, RecordedLevelDependency};
use crate::lessor::FakeLessor;
use fidl::endpoints::{
    ClientEnd, DiscoverableProtocolMarker, ServerEnd, create_proxy_and_stream,
    create_request_stream,
};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use fuchsia_component::server::{ServiceFsDir, ServiceObjTrait};
use fuchsia_sync::Mutex;
use futures::StreamExt;
use futures::lock::Mutex as AsyncMutex;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Weak};
use std::task::Poll;
use zx::Peered;

struct ServerLeaseToken(fpb::LeaseToken);

impl ServerLeaseToken {
    fn is_active(&self) -> bool {
        self.0.is_closed() == Ok(false)
    }

    fn satisfy(&self) -> Result<(), zx::Status> {
        self.0.signal_peer(
            zx::Signals::NONE,
            zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
        )
    }

    fn unsatisfy(&self) -> Result<(), zx::Status> {
        self.0.signal_peer(
            zx::Signals::from_bits_retain(fpb::LEASE_SIGNAL_SATISFIED),
            zx::Signals::NONE,
        )
    }

    async fn wait_until_dropped(&self) {
        let _ = fasync::OnSignals::new(&self.0, zx::Signals::EVENTPAIR_PEER_CLOSED).await;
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
/// Retaining an `Arc<DirectLeaseRecord>` keeps its server-side `LeaseToken` peer open even after
/// all [`FakeTopology`] clones have been dropped.
pub struct DirectLeaseRecord {
    id: u64,
    lease_name: String,
    should_return_pending_lease: Option<bool>,
    dependencies: Vec<RecordedLeaseDependency>,
    server_token: ServerLeaseToken,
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

    /// Returns `true` while the client's `LeaseToken` peer has not been closed.
    pub fn is_active(&self) -> bool {
        self.server_token.is_active()
    }

    /// Signals `fpb::LEASE_SIGNAL_SATISFIED` on the client's `LeaseToken` peer, and completes any
    /// pending `Topology::Lease` call waiting on satisfaction.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::PEER_CLOSED` if the client already dropped its `LeaseToken` peer.
    pub fn satisfy(&self) -> Result<(), zx::Status> {
        let result = self.server_token.satisfy();
        if let Some(responder) = self.pending_responder.lock().take() {
            let _ = responder.send(Ok(()));
        }
        result
    }

    /// Clears `fpb::LEASE_SIGNAL_SATISFIED` on the client's `LeaseToken` peer.
    ///
    /// # Errors
    ///
    /// Returns `zx::Status::PEER_CLOSED` if the client already dropped its `LeaseToken` peer.
    pub fn unsatisfy(&self) -> Result<(), zx::Status> {
        self.server_token.unsatisfy()
    }

    /// Waits until the client drops its `LeaseToken` peer.
    pub async fn wait_until_dropped(&self) {
        self.server_token.wait_until_dropped().await;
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
    lessor: Option<FakeLessor>,
    arbitration_lock: AsyncMutex<()>,
    state: fasync::condition::Condition<ElementState>,
}

/// Inspectable handle to an element registered via `Topology::AddElement`.
///
/// Closing an element's `ElementControl` channel only closes `Status` channels opened through it;
/// attached `ElementRunner` and `Lessor` channels remain open until [`Self::close_runner`] is
/// called or the owning [`FakeTopology`] (or its enclosing `Scope`) is torn down.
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
        let mut state = self.inner.state.lock();
        state.satisfy_initial_lease_on_reach = false;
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
        let mut state = self.inner.state.lock();
        state.satisfy_initial_lease_on_reach = false;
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
    /// not close this element's `ElementRunner` or `Lessor` channels.
    pub fn control(&self) -> Option<FakeElementControl> {
        match &self.inner.control {
            ControlBacking::Attached(ctrl) => Some(ctrl.clone()),
            ControlBacking::StaticDependencies(_) => None,
        }
    }

    /// Returns the [`FakeLessor`] serving this element, if `lessor_channel` was provided.
    pub fn lessor(&self) -> Option<FakeLessor> {
        self.inner.lessor.clone()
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

    /// Sends `ElementRunner::SetLevel(level)`, updates `current_level`, and updates any attached
    /// `Status` channels opened via `ElementControl::OpenStatusChannel`.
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
        let wakers: Vec<_> = {
            let mut state = self.inner.state.lock();
            state.level_history.push(level);
            if state.satisfy_initial_lease_on_reach && self.level_satisfies_initial(level) {
                state.satisfy_initial_lease_on_reach = false;
                if let Some(token) = &self.inner.initial_lease_token {
                    let _ = token.satisfy();
                }
            }
            state.drain_wakers().collect()
        };
        if let ControlBacking::Attached(control) = &self.inner.control {
            control.set_status_level(level);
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
        let mut start_index = None;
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

struct TopologyState {
    scope: fasync::Scope,
    auto_satisfy_leases: bool,
    default_lease_status: fpb::LeaseStatus,
    add_element_error: Option<fpb::AddElementError>,
    lease_error: Option<fpb::LeaseError>,
    next_lease_id: u64,
    elements: Vec<FakeElement>,
    leases: Vec<Arc<DirectLeaseRecord>>,
    unconsumed_leases: VecDeque<Arc<DirectLeaseRecord>>,
}

impl Drop for TopologyState {
    fn drop(&mut self) {
        for element in &self.elements {
            element.close_runner();
        }
    }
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
    stream: Option<fpb::TopologyRequestStream>,
    parked_leases: Vec<Weak<DirectLeaseRecord>>,
}

impl Drop for TopologyStreamGuard {
    fn drop(&mut self) {
        // Drop the request stream before evicting parked responders so the server channel closes
        // cleanly even when the stream task is aborted at an `.await` point.
        drop(self.stream.take());
        for weak_lease in self.parked_leases.drain(..) {
            if let Some(record) = weak_lease.upgrade() {
                drop(record.pending_responder.lock().take());
            }
        }
    }
}

/// Fake server for `fuchsia.power.broker/Topology`.
///
/// Dropping all clones of a `FakeTopology` aborts its server tasks and closes its `Topology` and
/// unretained element and `LeaseToken` server handles (retaining a [`FakeElement`] or
/// `Arc<`[`DirectLeaseRecord`]`>` keeps its `LeaseToken` server handle open until dropped).
/// Dropping an individual element's `ElementControl` channel closes only the `Status` channels
/// opened via that `ElementControl`; use [`FakeElement::close_runner`] to close an element's
/// `ElementRunner` independently.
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
        Self {
            state: Arc::new(fasync::condition::Condition::new(TopologyState {
                scope: fasync::Scope::new(),
                auto_satisfy_leases: true,
                default_lease_status: fpb::LeaseStatus::Satisfied,
                add_element_error: None,
                lease_error: None,
                next_lease_id: 1,
                elements: Vec::new(),
                leases: Vec::new(),
                unconsumed_leases: VecDeque::new(),
            })),
        }
    }

    /// Configures whether `Topology::Lease` and `initial_lease_token` automatically assert
    /// `fpb::LEASE_SIGNAL_SATISFIED` on the client peer. Defaults to `true`.
    ///
    /// When `true`, `Topology::Lease` asserts `LEASE_SIGNAL_SATISFIED` immediately, and
    /// `ElementSchema.initial_lease_token` asserts it once [`FakeElement::set_level`] reaches
    /// `initial_current_level` if an `element_runner` is attached (or during `AddElement` if not).
    /// When `false`, `Topology::Lease` stays pending until [`DirectLeaseRecord::satisfy`] is
    /// called (or the client drops its `LeaseToken` peer), unless
    /// `LeaseSchema.should_return_pending_lease` is `true`.
    pub fn with_auto_satisfy_leases(self, auto_satisfy: bool) -> Self {
        self.state.lock().auto_satisfy_leases = auto_satisfy;
        self
    }

    /// Sets the default `LeaseStatus` assigned to `FakeLeaseControl` channels spawned by element
    /// `FakeLessor` servers. Defaults to `fpb::LeaseStatus::Satisfied`.
    pub fn with_default_lease_status(self, status: fpb::LeaseStatus) -> Self {
        self.state.lock().default_lease_status = status;
        self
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
        let topology = Self::new();
        let proxy = topology.create_proxy();
        (topology, proxy)
    }

    /// Creates a new `TopologyProxy` connected to this server.
    pub fn create_proxy(&self) -> fpb::TopologyProxy {
        let (proxy, stream) = create_proxy_and_stream::<fpb::TopologyMarker>();
        self.serve_stream(stream);
        proxy
    }

    /// Creates a new `ClientEnd<TopologyMarker>` connected to this server.
    pub fn create_client_end(&self) -> ClientEnd<fpb::TopologyMarker> {
        let (client_end, stream) = create_request_stream::<fpb::TopologyMarker>();
        self.serve_stream(stream);
        client_end
    }

    /// Registers `fuchsia.power.broker.Topology` on `dir`.
    ///
    /// The registered service closure holds only a weak reference to this `FakeTopology`, so
    /// callers must keep at least one clone alive while `dir` serves connections; dropping all
    /// clones closes active channels and causes subsequent connection attempts on `dir` to drop
    /// incoming channels immediately.
    pub fn add_to_service_fs<Obj>(&self, dir: &mut ServiceFsDir<'_, Obj>)
    where
        Obj: ServiceObjTrait + From<Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>>,
        Obj::Output: 'static,
    {
        let weak = Arc::downgrade(&self.state);
        dir.add_service_at(
            fpb::TopologyMarker::PROTOCOL_NAME,
            Box::new(move |channel| {
                if let Some(state) = weak.upgrade() {
                    Self { state }
                        .serve_stream(ServerEnd::<fpb::TopologyMarker>::new(channel).into_stream());
                }
                None
            }) as Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>,
        );
    }

    /// Serves a `TopologyRequestStream` on this fake's internal `Scope`.
    pub fn serve_stream(&self, stream: fpb::TopologyRequestStream) {
        let scope = self.state.lock().scope.to_handle();
        let weak = Arc::downgrade(&self.state);
        // Construct the guard before `Scope::spawn` so cleanup still runs if the scope is already
        // closed or cancelled before the task is first polled.
        let mut guard = TopologyStreamGuard { stream: Some(stream), parked_leases: Vec::new() };
        scope.spawn(async move {
            loop {
                let next_req = guard
                    .stream
                    .as_mut()
                    .expect("stream stays Some until guard drops")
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

    /// Handles `Topology::AddElement` requests by wiring attached `ElementControl`, `Lessor`, and
    /// `ElementRunner` channels and registering the new [`FakeElement`]. Returns an
    /// `AddElementError` when configured via [`Self::set_add_element_error`] or
    /// `AddElementError::Invalid` when any entry in `dependencies` is invalid or duplicated.
    fn handle_add_element(&self, payload: fpb::ElementSchema) -> Result<(), fpb::AddElementError> {
        self.register_element(payload, true).map(|_| ())
    }

    /// Synchronously registers an element on this fake topology without going through FIDL or
    /// [`Self::set_add_element_error`], returning its [`FakeElement`] handle.
    ///
    /// Must be called from within the context of an active `fuchsia_async` executor whenever
    /// channel endpoints (`element_control`, `lessor_channel`, or `element_runner`) are provided.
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

    fn register_element(
        &self,
        payload: fpb::ElementSchema,
        check_error_injection: bool,
    ) -> Result<FakeElement, fpb::AddElementError> {
        let (auto_satisfy_leases, default_lease_status) = {
            let state = self.state.lock();
            if check_error_injection && let Some(err) = state.add_element_error {
                return Err(err);
            }
            (state.auto_satisfy_leases, state.default_lease_status)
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
        let initial_lease_token = payload.initial_lease_token.map(ServerLeaseToken);

        let control = match payload.element_control {
            Some(server_end) => {
                let ctrl = FakeElementControl::with_initial_state(initial_level, dependencies);
                ctrl.serve_stream(server_end.into_stream());
                ControlBacking::Attached(ctrl)
            }
            None => ControlBacking::StaticDependencies(dependencies),
        };

        let lessor = payload.lessor_channel.map(|server_end| {
            let lessor = if valid_levels.is_empty() {
                FakeLessor::new(default_lease_status)
            } else {
                FakeLessor::with_valid_levels(default_lease_status, valid_levels.clone())
            };
            lessor.serve_stream(server_end.into_stream());
            lessor
        });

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
                lessor,
                arbitration_lock: AsyncMutex::new(()),
                state: fasync::condition::Condition::new(ElementState {
                    level_history: initial_level.into_iter().collect(),
                    runner,
                    registered_tokens: Vec::new(),
                    satisfy_initial_lease_on_reach,
                }),
            }),
        };

        let scope = {
            let mut state = self.state.lock();
            state.elements.push(element.clone());
            for waker in state.drain_wakers() {
                waker.wake();
            }
            state.scope.to_handle()
        };
        if has_runner {
            let guard = RunnerTeardownGuard { element: Arc::downgrade(&element.inner) };
            scope.spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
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
        for dep in &recorded_deps {
            let Some(element) = state
                .elements
                .iter()
                .rfind(|element| element.has_registered_token(dep.requires_token_koid))
            else {
                return Err(fpb::LeaseError::NotAuthorized);
            };
            if dep.effective_level(element.valid_levels()).is_none() {
                return Err(fpb::LeaseError::InvalidLevel);
            }
        }

        Ok((server_token, lease_name, payload.should_return_pending_lease, recorded_deps))
    }

    fn handle_lease(
        &self,
        payload: fpb::LeaseSchema,
        responder: fpb::TopologyLeaseResponder,
    ) -> Option<Weak<DirectLeaseRecord>> {
        let mut state = self.state.lock();
        let (server_token, lease_name, should_return_pending_lease, recorded_deps) =
            match Self::validate_lease(&state, payload) {
                Ok(validated) => validated,
                Err(err) => {
                    drop(state);
                    let _ = responder.send(Err(err));
                    return None;
                }
            };

        let id = state.next_lease_id;
        state.next_lease_id += 1;
        let return_immediately =
            state.auto_satisfy_leases || should_return_pending_lease.unwrap_or(false);
        let (immediate_responder, parked_responder) =
            if return_immediately { (Some(responder), None) } else { (None, Some(responder)) };

        let record = Arc::new(DirectLeaseRecord {
            id,
            lease_name,
            should_return_pending_lease,
            dependencies: recorded_deps,
            server_token: ServerLeaseToken(server_token),
            pending_responder: Mutex::new(parked_responder),
        });
        if state.auto_satisfy_leases {
            let _ = record.satisfy();
        }
        let scope = (!return_immediately).then(|| state.scope.to_handle());
        let parked_weak = (!return_immediately).then(|| Arc::downgrade(&record));
        state.leases.push(record.clone());
        state.unconsumed_leases.push_back(record.clone());
        for waker in state.drain_wakers() {
            waker.wake();
        }
        drop(state);

        if let Some(scope) = scope {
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

    /// Waits until an element with the given name is registered via `Topology::AddElement`,
    /// returning the most recently registered match.
    pub async fn wait_for_element(&self, name: &str) -> FakeElement {
        self.state
            .when(|state| {
                match state.elements.iter().rfind(|element| element.name() == name).cloned() {
                    Some(element) => Poll::Ready(element),
                    None => Poll::Pending,
                }
            })
            .await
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

    /// Awaits the next `Topology::Lease` request in FIFO order.
    pub async fn next_lease(&self) -> Arc<DirectLeaseRecord> {
        self.state
            .when(|state| match state.unconsumed_leases.pop_front() {
                Some(lease) => Poll::Ready(lease),
                None => Poll::Pending,
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::BasicElementRunner;
    use fidl::endpoints::create_endpoints;
    use fuchsia_component::client::connect_to_protocol_at_dir_root;
    use fuchsia_component::server::ServiceFs;
    use std::pin::pin;
    use test_case::test_case;

    struct WiredElementChannels {
        control_proxy: fpb::ElementControlProxy,
        status_proxy: fpb::StatusProxy,
        lessor_proxy: fpb::LessorProxy,
        lease_proxy: fpb::LeaseControlProxy,
        runner_stream: fpb::ElementRunnerRequestStream,
    }

    async fn register_wired_element(
        proxy: &fpb::TopologyProxy,
        name: &str,
    ) -> WiredElementChannels {
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (lessor_client, lessor_server) = create_endpoints::<fpb::LessorMarker>();
        let (runner_client, runner_stream) = create_request_stream::<fpb::ElementRunnerMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some(name.to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                lessor_channel: Some(lessor_server),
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

        let lessor_proxy = lessor_client.into_proxy();
        let lease_proxy = lessor_proxy.lease(1).await.unwrap().unwrap().into_proxy();
        assert_eq!(
            lease_proxy.watch_status(fpb::LeaseStatus::Unknown).await.unwrap(),
            fpb::LeaseStatus::Satisfied
        );

        WiredElementChannels {
            control_proxy,
            status_proxy,
            lessor_proxy,
            lease_proxy,
            runner_stream,
        }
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
        assert!(channels.lessor_proxy.lease(1).await.unwrap_err().is_closed());
        assert!(
            channels
                .lease_proxy
                .watch_status(fpb::LeaseStatus::Satisfied)
                .await
                .unwrap_err()
                .is_closed()
        );
        assert!(channels.runner_stream.next().await.is_none());
    }

    // Verify FakeTopology::AddElement registration and FakeElement manual level controls.
    #[fuchsia::test]
    async fn topology_add_element_and_manual_levels() {
        let topology = FakeTopology::new().with_default_lease_status(fpb::LeaseStatus::Pending);
        let proxy = topology.create_proxy();
        let (runner, runner_client) = BasicElementRunner::spawn();
        let (control_client, control_server) = create_endpoints::<fpb::ElementControlMarker>();
        let (lessor_client, lessor_server) = create_endpoints::<fpb::LessorMarker>();

        // Verify AddElement registers the element and wakes wait_for_element / lookup helpers.
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("test_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1, 2]),
                lessor_channel: Some(lessor_server),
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

        // Verify attached FakeLessor enforces valid_levels and uses configured default_lease_status.
        let lessor_proxy = lessor_client.into_proxy();
        assert_eq!(lessor_proxy.lease(99).await.unwrap(), Err(fpb::LeaseError::InvalidLevel));
        let lease_client = lessor_proxy.lease(1).await.unwrap().unwrap();
        let lease_proxy = lease_client.into_proxy();
        assert_eq!(
            lease_proxy.watch_status(fpb::LeaseStatus::Unknown).await.unwrap(),
            fpb::LeaseStatus::Pending
        );

        // Verify close_runner drops the ElementRunner client channel without failing set_level.
        element.close_runner();
        element.set_level(3).await.unwrap();
        assert_eq!(element.current_level(), Some(3));
        assert_eq!(runner.level_history(), vec![1, 2]);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(3));
    }

    // Verify FakeTopology ServiceFs registration, AddElement error injection, and ServiceFs
    // teardown when FakeTopology drops.
    #[fuchsia::test]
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

        // Verify dropping FakeTopology while ServiceFs is serving closes active proxies and drops
        // subsequent connection attempts.
        drop(topology);
        assert!(proxy.add_element(fpb::ElementSchema::default()).await.unwrap_err().is_closed());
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
    // valid_levels preserves static dependencies and creates an unconstrained FakeLessor.
    #[fuchsia::test]
    async fn topology_minimal_schema_static_deps_and_unconstrained_lessor() {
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
        let _lease = lessor_client.into_proxy().lease(42).await.unwrap().unwrap();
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
        let (_lessor_client, lessor_server) = create_endpoints::<fpb::LessorMarker>();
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
                lessor_channel: Some(lessor_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

        let element = wait_element.await;
        assert!(topology.element("late_elem").is_some());
        assert!(element.control().is_some());
        assert!(element.lessor().is_some());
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
        let (lessor_client, lessor_server) = create_endpoints::<fpb::LessorMarker>();
        let (runner_client, mut runner_stream) =
            create_request_stream::<fpb::ElementRunnerMarker>();
        proxy
            .add_element(fpb::ElementSchema {
                element_name: Some("drop_elem".to_string()),
                initial_current_level: Some(0),
                valid_levels: Some(vec![0, 1]),
                element_control: Some(control_server),
                lessor_channel: Some(lessor_server),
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
        assert!(lessor_client.into_proxy().lease(1).await.unwrap_err().is_closed());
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

    // Verify default auto_satisfy_leases asserts LEASE_SIGNAL_SATISFIED during AddElement for a
    // runnerless element with initial_lease_token.
    #[fuchsia::test]
    async fn topology_initial_lease_auto_satisfies_without_runner() {
        let (topology, proxy) = FakeTopology::spawn();
        let auto_client_lease = add_element_with_initial_lease(&proxy, "auto_init").await;

        assert!(topology.wait_for_element("auto_init").await.has_initial_lease());
        assert_lease_satisfied(&auto_client_lease, true);
    }

    // Verify when an ElementRunner is attached, default auto_satisfy_leases defers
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

    // Verify with_auto_satisfy_leases(false) defers LEASE_SIGNAL_SATISFIED on initial_lease_token
    // until satisfy_initial_lease is called and returns PEER_CLOSED after client drop.
    #[fuchsia::test]
    async fn topology_initial_lease_manual_satisfy() {
        let topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let proxy = topology.create_proxy();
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
        let topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let proxy = topology.create_proxy();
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
        let topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let proxy = topology.create_proxy();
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
    // without asserting LEASE_SIGNAL_SATISFIED when auto_satisfy_leases is false, and
    // DirectLeaseRecord::satisfy signals it afterward.
    #[fuchsia::test]
    async fn topology_direct_lease_return_pending_lease() {
        let topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let proxy = topology.create_proxy();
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
        let manual_topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let manual_proxy = manual_topology.create_proxy();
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
        let topology = FakeTopology::new().with_auto_satisfy_leases(false);
        let proxy = topology.create_proxy();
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
            .compute(async { FakeTopology::new().with_auto_satisfy_leases(false) })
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
}
