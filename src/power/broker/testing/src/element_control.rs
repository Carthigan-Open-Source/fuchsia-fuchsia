// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::status::FakeStatus;
use fidl::endpoints::{ClientEnd, create_proxy_and_stream, create_request_stream};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use futures::StreamExt;
use std::fmt;
use std::sync::{Arc, Weak};
use std::task::Poll;

/// Selects the type of `DependencyTokenError` to set
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyTokenError {
    Register(Option<fpb::RegisterDependencyTokenError>),
    Unregister(Option<fpb::UnregisterDependencyTokenError>),
}

/// Selects the type of `ModifyDependencyError` to set
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyError {
    Add(Option<fpb::ModifyDependencyError>),
    Remove(Option<fpb::ModifyDependencyError>),
}

/// Selects which recorded dependencies [`FakeElementControl::dependencies`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyFilter {
    /// Currently active dependencies on the element.
    Active,
    /// All dependencies added via `ElementControl::AddDependency`.
    Added,
    /// Original stored dependencies removed via `ElementControl::RemoveDependency`.
    Removed,
}

/// Inspectable snapshot of a `fuchsia.power.broker/LevelDependency` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedLevelDependency {
    pub dependent_level: fpb::PowerLevel,
    pub requires_token_koid: zx::Koid,
    pub requires_level_by_preference: Vec<fpb::PowerLevel>,
    pub remove_with_required_element: Option<bool>,
}

impl RecordedLevelDependency {
    /// Approximates `fuchsia.power.broker/ElementControl` dependency identity for duplicate and
    /// removal matching.
    ///
    /// Power Broker identifies a dependency by `(dependent_level, requires_token, first valid
    /// level in requires_level_by_preference)`. Because standalone `FakeElementControl` has no
    /// visibility into other elements' `valid_levels`, this compares the first entry in
    /// `requires_level_by_preference` and ignores `remove_with_required_element`.
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.dependent_level == other.dependent_level
            && self.requires_token_koid == other.requires_token_koid
            && self.requires_level_by_preference.first()
                == other.requires_level_by_preference.first()
    }
}

impl TryFrom<&fpb::LevelDependency> for RecordedLevelDependency {
    type Error = fpb::ModifyDependencyError;

    fn try_from(dep: &fpb::LevelDependency) -> Result<Self, Self::Error> {
        let dependent_level = dep.dependent_level.ok_or(fpb::ModifyDependencyError::Invalid)?;
        let requires_token_koid = dep
            .requires_token
            .as_ref()
            .and_then(|t| t.koid().ok())
            .ok_or(fpb::ModifyDependencyError::Invalid)?;
        let requires_level_by_preference = dep
            .requires_level_by_preference
            .as_ref()
            .filter(|levels| !levels.is_empty())
            .cloned()
            .ok_or(fpb::ModifyDependencyError::Invalid)?;
        Ok(Self {
            dependent_level,
            requires_token_koid,
            requires_level_by_preference,
            remove_with_required_element: dep.remove_with_required_element,
        })
    }
}

struct ElementControlState {
    scope: fasync::Scope,
    initial_status_level: Option<fpb::PowerLevel>,
    registered_tokens: Vec<(zx::Koid, fpb::DependencyToken)>,

    // Dependencies
    dependencies: Vec<RecordedLevelDependency>,
    added_dependencies: Vec<RecordedLevelDependency>,
    removed_dependencies: Vec<RecordedLevelDependency>,

    status: Option<FakeStatus>,

    // Optional returned errors
    register_token_error: Option<fpb::RegisterDependencyTokenError>,
    unregister_token_error: Option<fpb::UnregisterDependencyTokenError>,
    add_dependency_error: Option<fpb::ModifyDependencyError>,
    remove_dependency_error: Option<fpb::ModifyDependencyError>,

    active_streams: usize,
    ever_served: bool,
}

impl ElementControlState {
    /// Registers a dependency token. Returns a `RegisterDependencyTokenError` in case of logic
    /// failure or if one is optionally set for instrumentation.
    fn register_token(
        &mut self,
        token: fpb::DependencyToken,
    ) -> Result<(), fpb::RegisterDependencyTokenError> {
        if let Some(err) = self.register_token_error {
            return Err(err);
        }
        self.register_token_direct(token)
    }

    fn register_token_direct(
        &mut self,
        token: fpb::DependencyToken,
    ) -> Result<(), fpb::RegisterDependencyTokenError> {
        let Ok(koid) = token.koid() else {
            return Err(fpb::RegisterDependencyTokenError::Internal);
        };
        if self.registered_tokens.iter().any(|(k, _)| *k == koid) {
            return Err(fpb::RegisterDependencyTokenError::AlreadyInUse);
        }
        self.registered_tokens.push((koid, token));
        Ok(())
    }

    /// Unregisters a dependency token. Returns an `UnregisterDependencyTokenError` in case of logic
    /// failure or if one is optionally set for instrumentation.
    fn unregister_token(
        &mut self,
        token: fpb::DependencyToken,
    ) -> Result<(), fpb::UnregisterDependencyTokenError> {
        if let Some(err) = self.unregister_token_error {
            return Err(err);
        }
        let Ok(koid) = token.koid() else {
            return Err(fpb::UnregisterDependencyTokenError::NotFound);
        };
        let Some(idx) = self.registered_tokens.iter().position(|(k, _)| *k == koid) else {
            return Err(fpb::UnregisterDependencyTokenError::NotFound);
        };
        self.registered_tokens.remove(idx);
        Ok(())
    }

    /// Adds a dependency. Returns a `ModifyDependencyError` in case of logic failure or if one is
    /// optionally set for instrumentation.
    fn add_dependency(
        &mut self,
        payload: &fpb::LevelDependency,
    ) -> Result<(), fpb::ModifyDependencyError> {
        if let Some(err) = self.add_dependency_error {
            return Err(err);
        }
        let recorded = RecordedLevelDependency::try_from(payload)?;
        if self.dependencies.iter().any(|d| d.same_identity(&recorded)) {
            return Err(fpb::ModifyDependencyError::AlreadyExists);
        }
        self.dependencies.push(recorded.clone());
        self.added_dependencies.push(recorded);
        Ok(())
    }

    /// Removes a dependency. Returns a `ModifyDependencyError` in case of logic failure or if one
    /// is  optionally set for instrumentation.
    fn remove_dependency(
        &mut self,
        payload: &fpb::LevelDependency,
    ) -> Result<(), fpb::ModifyDependencyError> {
        if let Some(err) = self.remove_dependency_error {
            return Err(err);
        }
        let recorded = RecordedLevelDependency::try_from(payload)?;
        let Some(idx) = self.dependencies.iter().position(|d| d.same_identity(&recorded)) else {
            return Err(fpb::ModifyDependencyError::NotFound);
        };
        let removed = self.dependencies.remove(idx);
        self.removed_dependencies.push(removed);
        Ok(())
    }
}

// Ensures `active_streams` is decremented and `wait_until_closed` waiters are woken on normal
// exit, stream error, and task cancellation. If an enclosing `fasync::Scope` cancels the stream
// task at `stream.next().await` (or is already closed when `serve_stream` spawns), post-loop code
// never runs and `wait_until_closed` would otherwise deadlock. Dropping `stream` before notifying
// waiters also ensures the server `zx::Channel` closes before callers resume from
// `wait_until_closed`, preventing a race ahead of client-side `PEER_CLOSED`.
struct ElementControlStreamGuard {
    stream: Option<fpb::ElementControlRequestStream>,
    weak: Weak<fasync::condition::Condition<ElementControlState>>,
}

impl Drop for ElementControlStreamGuard {
    fn drop(&mut self) {
        // Drop the request stream before waking `wait_until_closed` waiters so the client channel
        // observes `PEER_CLOSED` even when the server task is aborted at an `.await` point.
        drop(self.stream.take());
        let (closed_status, wakers) = match self.weak.upgrade() {
            Some(state) => {
                let mut state = state.lock();
                state.active_streams = state.active_streams.saturating_sub(1);
                if state.ever_served && state.active_streams == 0 {
                    (state.status.take(), state.drain_wakers().collect::<Vec<_>>())
                } else {
                    (None, Vec::new())
                }
            }
            None => (None, Vec::new()),
        };
        if let Some(status) = closed_status {
            status.close();
        }
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Fake server for `fuchsia.power.broker/ElementControl`.
///
/// Because standalone `FakeElementControl` has no visibility into other elements' `valid_levels`
/// or registered tokens, dependency duplicate/removal matching compares the first entry in
/// `requires_level_by_preference` and `NotAuthorized` is only returned when injected.
///
/// `Status` channels opened via `OpenStatusChannel` before any [`Self::set_status_level`] call
/// start uninitialized, so their first `WatchPowerLevel` call parks until `set_status_level` is
/// called. Call `set_status_level` beforehand when testing clients that expect an immediate initial
/// level response.
///
/// Dropping all clones of a `FakeElementControl` (or cancelling its enclosing `Scope`) aborts its
/// server tasks and closes its `ElementControl` and opened `Status` channels. Closing all
/// connected `ElementControl` client channels also closes any `Status` channels opened through
/// this `FakeElementControl`.
#[must_use = "dropping FakeElementControl aborts its server tasks and closes its channels"]
#[derive(Clone)]
pub struct FakeElementControl {
    state: Arc<fasync::condition::Condition<ElementControlState>>,
}

impl Default for FakeElementControl {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FakeElementControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        let koids: Vec<zx::Koid> = state.registered_tokens.iter().map(|(k, _)| *k).collect();
        f.debug_struct("FakeElementControl")
            .field("registered_token_koids", &koids)
            .field("dependencies", &state.dependencies)
            .field("added_dependencies", &state.added_dependencies)
            .field("removed_dependencies", &state.removed_dependencies)
            .field("status", &state.status)
            .finish()
    }
}

impl FakeElementControl {
    /// Creates a new `FakeElementControl`.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time; dropping all clones of this `FakeElementControl` or cancelling that enclosing scope
    /// aborts its server tasks and closes its `ElementControl` and opened `Status` channels.
    /// Closing all connected `ElementControl` client channels also closes its opened `Status`
    /// channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn new() -> Self {
        Self::with_initial_state(fasync::Scope::new(), None, Vec::new())
    }

    pub(crate) fn with_initial_state(
        scope: fasync::Scope,
        initial_status_level: Option<fpb::PowerLevel>,
        initial_dependencies: Vec<RecordedLevelDependency>,
    ) -> Self {
        Self {
            state: Arc::new(fasync::condition::Condition::new(ElementControlState {
                scope,
                initial_status_level,
                registered_tokens: Vec::new(),
                dependencies: initial_dependencies,
                added_dependencies: Vec::new(),
                removed_dependencies: Vec::new(),
                status: None,
                register_token_error: None,
                unregister_token_error: None,
                add_dependency_error: None,
                remove_dependency_error: None,
                active_streams: 0,
                ever_served: false,
            })),
        }
    }

    /// Spawns a standalone `FakeElementControl` and returns `(Self, ElementControlProxy)`.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn() -> (Self, fpb::ElementControlProxy) {
        let ctrl = Self::new();
        let proxy = ctrl.create_proxy();
        (ctrl, proxy)
    }

    /// Creates a new `ElementControlProxy` connected to this server.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn create_proxy(&self) -> fpb::ElementControlProxy {
        let (proxy, stream) = create_proxy_and_stream::<fpb::ElementControlMarker>();
        self.serve_stream(stream);
        proxy
    }

    /// Creates a new `ClientEnd<ElementControlMarker>` connected to this server.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn create_client_end(&self) -> ClientEnd<fpb::ElementControlMarker> {
        let (client_end, stream) = create_request_stream::<fpb::ElementControlMarker>();
        self.serve_stream(stream);
        client_end
    }

    /// Serves an `ElementControlRequestStream` on this fake's internal `Scope`.
    pub fn serve_stream(&self, stream: fpb::ElementControlRequestStream) {
        let scope = {
            let mut state = self.state.lock();
            state.active_streams += 1;
            state.ever_served = true;
            state.scope.to_handle()
        };
        // Construct the guard after incrementing `active_streams` and before `Scope::spawn` so
        // `active_streams` stays balanced even if the scope is already closed before first poll.
        let mut guard =
            ElementControlStreamGuard { stream: Some(stream), weak: Arc::downgrade(&self.state) };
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
                let Some(state) = guard.weak.upgrade() else {
                    break;
                };
                match request {
                    fpb::ElementControlRequest::OpenStatusChannel { status_channel, .. } => {
                        let status = {
                            let mut state = state.lock();
                            let initial_level = state.initial_status_level;
                            let parent_scope = state.scope.to_handle();
                            state
                                .status
                                .get_or_insert_with(|| {
                                    FakeStatus::new_in_scope(
                                        parent_scope.new_child(),
                                        initial_level,
                                    )
                                })
                                .clone()
                        };
                        status.serve_stream(status_channel.into_stream());
                    }
                    fpb::ElementControlRequest::RegisterDependencyToken { token, responder } => {
                        let reply = state.lock().register_token(token);
                        let _ = responder.send(reply);
                    }
                    fpb::ElementControlRequest::UnregisterDependencyToken { token, responder } => {
                        let reply = state.lock().unregister_token(token);
                        let _ = responder.send(reply);
                    }
                    fpb::ElementControlRequest::AddDependency { payload, responder } => {
                        let reply = state.lock().add_dependency(&payload);
                        let _ = responder.send(reply);
                    }
                    fpb::ElementControlRequest::RemoveDependency { payload, responder } => {
                        let reply = state.lock().remove_dependency(&payload);
                        let _ = responder.send(reply);
                    }
                    fpb::ElementControlRequest::_UnknownMethod { ordinal, .. } => {
                        log::warn!("FakeElementControl ignoring unknown method ordinal: {ordinal}");
                    }
                }
            }
        });
    }

    /// Publishes `level` to all currently opened `Status` channels and records `level` as the
    /// initial power level for any subsequent `OpenStatusChannel` requests.
    ///
    /// `Status` channels opened before the first call to `set_status_level` start uninitialized and
    /// park their first `WatchPowerLevel` request until `set_status_level` is called.
    pub fn set_status_level(&self, level: fpb::PowerLevel) {
        let status = {
            let mut state = self.state.lock();
            state.initial_status_level = Some(level);
            state.status.clone()
        };
        if let Some(status) = status {
            status.set_level(level);
        }
    }

    /// Sets the error returned when attempting to register or unregister a dependency token.
    pub fn set_token_error(&self, err: DependencyTokenError) {
        let mut state = self.state.lock();
        match err {
            DependencyTokenError::Register(err) => state.register_token_error = err,
            DependencyTokenError::Unregister(err) => state.unregister_token_error = err,
        }
    }

    /// Sets the error returned when attempting to add or remove a dependency.
    pub fn set_dependency_error(&self, err: DependencyError) {
        let mut state = self.state.lock();
        match err {
            DependencyError::Add(err) => state.add_dependency_error = err,
            DependencyError::Remove(err) => state.remove_dependency_error = err,
        }
    }

    /// Returns the koids of all currently registered dependency tokens.
    pub fn registered_token_koids(&self) -> Vec<zx::Koid> {
        self.state.lock().registered_tokens.iter().map(|(k, _)| *k).collect()
    }

    pub(crate) fn has_registered_token(&self, koid: zx::Koid) -> bool {
        self.state.lock().registered_tokens.iter().any(|(k, _)| *k == koid)
    }

    pub(crate) fn register_token_direct(
        &self,
        token: fpb::DependencyToken,
    ) -> Result<(), fpb::RegisterDependencyTokenError> {
        self.state.lock().register_token_direct(token)
    }

    /// Returns snapshots of active, added, or removed dependencies.
    pub fn dependencies(&self, filter: DependencyFilter) -> Vec<RecordedLevelDependency> {
        let state = self.state.lock();
        match filter {
            DependencyFilter::Active => state.dependencies.clone(),
            DependencyFilter::Added => state.added_dependencies.clone(),
            DependencyFilter::Removed => state.removed_dependencies.clone(),
        }
    }

    #[cfg(test)]
    fn status(&self) -> Option<FakeStatus> {
        self.state.lock().status.clone()
    }

    /// Waits until all connected `ElementControl` channels have closed.
    ///
    /// If no `ElementControl` stream has ever been served (`create_proxy`, `spawn`, or
    /// `serve_stream`), this remains pending until at least one stream is served and then closes.
    pub async fn wait_until_closed(&self) {
        self.state
            .when(|state| {
                if state.ever_served && state.active_streams == 0 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl::endpoints::create_endpoints;
    use std::pin::pin;

    // Opens a Status channel on `proxy` and synchronizes via a two-way call so OpenStatusChannel
    // has created (or reused) the shared, possibly uninitialized FakeStatus before returning.
    async fn open_status_proxy(proxy: &fpb::ElementControlProxy) -> fpb::StatusProxy {
        let (status_client, status_server) = create_endpoints::<fpb::StatusMarker>();
        proxy.open_status_channel(status_server).unwrap();
        assert_eq!(
            proxy.unregister_dependency_token(fpb::DependencyToken::create()).await.unwrap(),
            Err(fpb::UnregisterDependencyTokenError::NotFound)
        );
        status_client.into_proxy()
    }

    // Verify FakeElementControl dependency token registration and unregistration tracking.
    #[fuchsia::test]
    async fn element_control_dependency_tokens() {
        let (ctrl, proxy) = FakeElementControl::spawn();

        // Verify register_dependency_token tracks KOIDs and rejects duplicates.
        let token = fpb::DependencyToken::create();
        let koid = token.koid().unwrap();
        proxy
            .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctrl.registered_token_koids(), vec![koid]);

        assert_eq!(
            proxy
                .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .unwrap(),
            Err(fpb::RegisterDependencyTokenError::AlreadyInUse)
        );

        // Verify unregister_dependency_token removes KOIDs and rejects unknown tokens.
        proxy
            .unregister_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(ctrl.registered_token_koids().is_empty());
        assert_eq!(
            proxy
                .unregister_dependency_token(
                    token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                )
                .await
                .unwrap(),
            Err(fpb::UnregisterDependencyTokenError::NotFound)
        );
    }

    // Verify FakeElementControl::create_client_end connects to the same FakeElementControl instance.
    #[fuchsia::test]
    async fn element_control_create_client_end() {
        let ctrl = FakeElementControl::new();
        let proxy = ctrl.create_client_end().into_proxy();
        let token = fpb::DependencyToken::create();
        let koid = token.koid().unwrap();
        proxy.register_dependency_token(token).await.unwrap().unwrap();
        assert_eq!(ctrl.registered_token_koids(), vec![koid]);
    }

    // Verify FakeElementControl dependency tracking, first-level matching, removal recording, and
    // per-field validation errors.
    #[fuchsia::test]
    async fn element_control_dependencies_and_validation() {
        let (ctrl, proxy) = FakeElementControl::spawn();
        let token = fpb::DependencyToken::create();
        let req_koid = token.koid().unwrap();
        let make_dep = |remove_with_required_element| fpb::LevelDependency {
            dependent_level: Some(1),
            requires_token: Some(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            requires_level_by_preference: Some(vec![2, 1]),
            remove_with_required_element,
            ..Default::default()
        };
        let expected_dep = RecordedLevelDependency {
            dependent_level: 1,
            requires_token_koid: req_koid,
            requires_level_by_preference: vec![2, 1],
            remove_with_required_element: Some(true),
        };

        // Verify add_dependency records full dependency details and detects duplicates by first
        // preferred level while ignoring remove_with_required_element.
        proxy.add_dependency(make_dep(Some(true))).await.unwrap().unwrap();
        assert_eq!(ctrl.dependencies(DependencyFilter::Active), vec![expected_dep.clone()]);
        assert_eq!(ctrl.dependencies(DependencyFilter::Added), vec![expected_dep.clone()]);
        assert_eq!(
            proxy.add_dependency(make_dep(Some(false))).await.unwrap(),
            Err(fpb::ModifyDependencyError::AlreadyExists)
        );
        assert_eq!(
            proxy
                .add_dependency(fpb::LevelDependency {
                    requires_level_by_preference: Some(vec![2]),
                    ..make_dep(None)
                })
                .await
                .unwrap(),
            Err(fpb::ModifyDependencyError::AlreadyExists)
        );

        // Verify remove_dependency returns NotFound when dependent_level, requires_token, or the
        // first preferred level differs individually.
        let other_token = fpb::DependencyToken::create();
        assert_eq!(
            proxy
                .remove_dependency(fpb::LevelDependency {
                    dependent_level: Some(2),
                    ..make_dep(None)
                })
                .await
                .unwrap(),
            Err(fpb::ModifyDependencyError::NotFound)
        );
        assert_eq!(
            proxy
                .remove_dependency(fpb::LevelDependency {
                    requires_token: Some(other_token),
                    ..make_dep(None)
                })
                .await
                .unwrap(),
            Err(fpb::ModifyDependencyError::NotFound)
        );
        assert_eq!(
            proxy
                .remove_dependency(fpb::LevelDependency {
                    requires_level_by_preference: Some(vec![1, 2]),
                    ..make_dep(None)
                })
                .await
                .unwrap(),
            Err(fpb::ModifyDependencyError::NotFound)
        );
        assert_eq!(ctrl.dependencies(DependencyFilter::Active), vec![expected_dep.clone()]);

        // Verify remove_dependency matches on first preferred level, records the stored removed
        // entry, and returns NotFound once absent.
        proxy
            .remove_dependency(fpb::LevelDependency {
                requires_level_by_preference: Some(vec![2]),
                ..make_dep(Some(false))
            })
            .await
            .unwrap()
            .unwrap();
        assert!(ctrl.dependencies(DependencyFilter::Active).is_empty());
        assert_eq!(ctrl.dependencies(DependencyFilter::Removed), vec![expected_dep]);
        assert_eq!(
            proxy.remove_dependency(make_dep(None)).await.unwrap(),
            Err(fpb::ModifyDependencyError::NotFound)
        );

        // Verify add_dependency and remove_dependency reject each missing or empty field
        // individually.
        let invalid_cases: [(&str, fn(fpb::LevelDependency) -> fpb::LevelDependency); 4] = [
            ("missing dependent_level", |d| fpb::LevelDependency { dependent_level: None, ..d }),
            ("missing requires_token", |d| fpb::LevelDependency { requires_token: None, ..d }),
            ("missing levels", |d| fpb::LevelDependency {
                requires_level_by_preference: None,
                ..d
            }),
            ("empty levels", |d| fpb::LevelDependency {
                requires_level_by_preference: Some(vec![]),
                ..d
            }),
        ];
        for (name, invalidate) in invalid_cases {
            assert_eq!(
                proxy.add_dependency(invalidate(make_dep(None))).await.unwrap(),
                Err(fpb::ModifyDependencyError::Invalid),
                "add: {name}"
            );
            assert_eq!(
                proxy.remove_dependency(invalidate(make_dep(None))).await.unwrap(),
                Err(fpb::ModifyDependencyError::Invalid),
                "remove: {name}"
            );
        }
    }

    // Verify set_token_error and set_dependency_error inject custom errors and restore normal calls
    // when cleared.
    #[fuchsia::test]
    async fn element_control_error_injection() {
        let (ctrl, proxy) = FakeElementControl::spawn();
        let token = fpb::DependencyToken::create();
        let dep = || fpb::LevelDependency {
            dependent_level: Some(1),
            requires_token: Some(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            requires_level_by_preference: Some(vec![2]),
            ..Default::default()
        };

        // Verify all four injected errors take effect.
        ctrl.set_token_error(DependencyTokenError::Register(Some(
            fpb::RegisterDependencyTokenError::Internal,
        )));
        assert_eq!(
            proxy
                .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .unwrap(),
            Err(fpb::RegisterDependencyTokenError::Internal)
        );
        ctrl.set_token_error(DependencyTokenError::Unregister(Some(
            fpb::UnregisterDependencyTokenError::NotAuthorized,
        )));
        assert_eq!(
            proxy
                .unregister_dependency_token(
                    token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                )
                .await
                .unwrap(),
            Err(fpb::UnregisterDependencyTokenError::NotAuthorized)
        );
        ctrl.set_dependency_error(DependencyError::Add(Some(
            fpb::ModifyDependencyError::NotAuthorized,
        )));
        assert_eq!(
            proxy.add_dependency(dep()).await.unwrap(),
            Err(fpb::ModifyDependencyError::NotAuthorized)
        );
        ctrl.set_dependency_error(DependencyError::Remove(Some(
            fpb::ModifyDependencyError::NotAuthorized,
        )));
        assert_eq!(
            proxy.remove_dependency(dep()).await.unwrap(),
            Err(fpb::ModifyDependencyError::NotAuthorized)
        );

        // Verify clearing all four errors restores normal request handling.
        ctrl.set_token_error(DependencyTokenError::Register(None));
        ctrl.set_token_error(DependencyTokenError::Unregister(None));
        ctrl.set_dependency_error(DependencyError::Add(None));
        ctrl.set_dependency_error(DependencyError::Remove(None));

        proxy
            .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();
        proxy
            .unregister_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();
        proxy.add_dependency(dep()).await.unwrap().unwrap();
        proxy.remove_dependency(dep()).await.unwrap().unwrap();
    }

    // Verify FakeElementControl OpenStatusChannel creation and set_status_level broadcasting.
    #[fuchsia::test]
    async fn element_control_status_channels() {
        let (ctrl, proxy) = FakeElementControl::spawn();
        let status_proxy = open_status_proxy(&proxy).await;
        let status = ctrl.status().expect("OpenStatusChannel creates FakeStatus");
        let mut parked_status = status_proxy.watch_power_level();
        assert!(futures::poll!(&mut parked_status).is_pending());
        status.wait_for_watches(1).await;

        ctrl.set_status_level(3);
        assert_eq!(parked_status.await.unwrap(), Ok(3));

        ctrl.set_status_level(4);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(4));

        // Subsequent OpenStatusChannel calls start with the latest published level.
        let (seeded_client, seeded_server) = create_endpoints::<fpb::StatusMarker>();
        proxy.open_status_channel(seeded_server).unwrap();
        let seeded_proxy = seeded_client.into_proxy();
        assert_eq!(seeded_proxy.watch_power_level().await.unwrap(), Ok(4));

        // Verify set_status_level broadcasts updates to all currently open Status channels.
        ctrl.set_status_level(5);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(5));
        assert_eq!(seeded_proxy.watch_power_level().await.unwrap(), Ok(5));
    }

    // Verify FakeElementControl closure via client drop, scope cancellation, instance drop,
    // unserved wait_until_closed, and multi-stream tracking, plus cascading Status channel closure.
    #[fuchsia::test(allow_stalls = false)]
    async fn element_control_close_and_lifecycle() {
        let token = fpb::DependencyToken::create();

        // Verify dropping the ElementControl proxy closes both ElementControl and opened Status
        // channels.
        let (ctrl, proxy) = FakeElementControl::spawn();
        let status_proxy = open_status_proxy(&proxy).await;
        ctrl.set_status_level(2);
        assert_eq!(status_proxy.watch_power_level().await.unwrap(), Ok(2));
        let mut parked_status = status_proxy.watch_power_level();
        assert!(futures::poll!(&mut parked_status).is_pending());
        ctrl.status().unwrap().wait_for_watches(2).await;

        drop(proxy);
        ctrl.wait_until_closed().await;
        ctrl.set_status_level(9);
        assert_matches!(parked_status.await, Err(err) if err.is_closed());
        assert!(status_proxy.watch_power_level().await.unwrap_err().is_closed());

        // Verify cancelling an enclosing Scope closes ElementControl and opened Status channels and
        // wakes wait_until_closed.
        let parent_scope = fasync::Scope::new();
        let (scoped_ctrl, scoped_proxy) =
            parent_scope.compute(async { FakeElementControl::spawn() }).await;
        let scoped_status_proxy = open_status_proxy(&scoped_proxy).await;
        let mut wait_closed = pin!(scoped_ctrl.wait_until_closed());
        assert!(futures::poll!(&mut wait_closed).is_pending());
        parent_scope.cancel().await;
        wait_closed.await;
        assert!(
            scoped_proxy
                .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .is_err()
        );
        assert!(scoped_status_proxy.watch_power_level().await.unwrap_err().is_closed());

        // Verify creating a proxy on a cancelled Scope cleans up and wakes wait_until_closed.
        let late_proxy = scoped_ctrl.create_proxy();
        scoped_ctrl.wait_until_closed().await;
        assert!(
            late_proxy
                .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .is_err()
        );

        // Verify dropping all FakeElementControl clones closes both ElementControl and opened
        // Status channels.
        let (drop_ctrl, drop_proxy) = FakeElementControl::spawn();
        let drop_status_proxy = open_status_proxy(&drop_proxy).await;
        drop(drop_ctrl);
        assert!(
            drop_proxy
                .register_dependency_token(token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                .await
                .is_err()
        );
        assert!(drop_status_proxy.watch_power_level().await.is_err());

        // Verify wait_until_closed stays pending when unserved or while another stream is active.
        let multi_ctrl = FakeElementControl::new();
        let mut unserved_wait = pin!(multi_ctrl.wait_until_closed());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut unserved_wait).await.is_pending());
        drop(unserved_wait);

        let proxy_a = multi_ctrl.create_proxy();
        let proxy_b = multi_ctrl.create_proxy();
        let (multi_status_client, multi_status_server) = create_endpoints::<fpb::StatusMarker>();
        proxy_a.open_status_channel(multi_status_server).unwrap();
        multi_ctrl.set_status_level(4);
        let multi_status_proxy = multi_status_client.into_proxy();
        assert_eq!(multi_status_proxy.watch_power_level().await.unwrap(), Ok(4));
        let mut multi_wait = pin!(multi_ctrl.wait_until_closed());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut multi_wait).await.is_pending());
        drop(proxy_a);
        assert!(fasync::TestExecutor::poll_until_stalled(&mut multi_wait).await.is_pending());
        multi_ctrl.set_status_level(5);
        assert_eq!(multi_status_proxy.watch_power_level().await.unwrap(), Ok(5));
        drop(proxy_b);
        multi_wait.await;
        assert!(multi_status_proxy.watch_power_level().await.unwrap_err().is_closed());

        // Verify a new proxy after all streams closed lazily creates a fresh FakeStatus, so newly
        // opened Status channels serve the latest level and close with the new stream.
        multi_ctrl.set_status_level(6);
        let reopened_proxy = multi_ctrl.create_proxy();
        let (reopened_status_client, reopened_status_server) =
            create_endpoints::<fpb::StatusMarker>();
        reopened_proxy.open_status_channel(reopened_status_server).unwrap();
        let reopened_status_proxy = reopened_status_client.into_proxy();
        assert_eq!(reopened_status_proxy.watch_power_level().await.unwrap(), Ok(6));
        drop(reopened_proxy);
        multi_ctrl.wait_until_closed().await;
        assert!(reopened_status_proxy.watch_power_level().await.unwrap_err().is_closed());

        // Verify a retained FakeStatus clone (such as during a concurrent set_status_level) does
        // not keep opened Status channels open once all ElementControl connections close.
        let (retained_ctrl, retained_proxy) = FakeElementControl::spawn();
        let retained_status_proxy = open_status_proxy(&retained_proxy).await;
        let retained_status = retained_ctrl.status().expect("OpenStatusChannel creates FakeStatus");
        let mut retained_parked = retained_status_proxy.watch_power_level();
        assert!(futures::poll!(&mut retained_parked).is_pending());
        retained_status.wait_for_watches(1).await;
        drop(retained_proxy);
        retained_ctrl.wait_until_closed().await;
        retained_ctrl.set_status_level(10);
        retained_status.set_level(11);
        assert_matches!(retained_parked.await, Err(err) if err.is_closed());
        assert!(retained_status_proxy.watch_power_level().await.unwrap_err().is_closed());
        drop(retained_status);
    }
}
