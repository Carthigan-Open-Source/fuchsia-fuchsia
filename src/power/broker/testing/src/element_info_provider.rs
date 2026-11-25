// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::status::FakeStatus;
use fidl::endpoints::{ServerEnd, ServiceMarker, create_proxy_and_stream};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use fuchsia_component::server::{ServiceFsDir, ServiceObjTrait};
use fuchsia_sync::Mutex;
use futures::StreamExt;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

// Member name of `ElementInfoProviderService.status_provider` in
// `sdk/fidl/fuchsia.power.broker/broker.fidl`.
const STATUS_PROVIDER_MEMBER: &str = "status_provider";

#[derive(Clone)]
struct ConfiguredElementInfo {
    identifier: String,
    levels: Vec<fpb::PowerLevelName>,
    status: FakeStatus,
}

#[derive(Default)]
struct ElementInfoProviderState {
    scope: fasync::Scope,
    elements: Vec<ConfiguredElementInfo>,
    raw_level_names: Option<Vec<fpb::ElementPowerLevelNames>>,
    raw_status_endpoints: VecDeque<Vec<fpb::ElementStatusEndpoint>>,
    level_names_error: Option<fpb::ElementInfoProviderError>,
    status_endpoints_error: Option<fpb::ElementInfoProviderError>,
}

/// Fake server for `fuchsia.power.broker/ElementInfoProvider` and `ElementInfoProviderService`.
///
/// Its `with_*` builder methods mutate the underlying shared state in place (affecting any clones)
/// and are intended for initial test setup before serving channels or calling
/// [`Self::wait_for_all_watches`].
///
/// Dropping all clones of a `FakeElementInfoProvider` aborts its server tasks and closes its
/// `ElementInfoProvider` channels (and any element `Status` channels without a retained
/// [`FakeStatus`] clone).
#[must_use = "dropping FakeElementInfoProvider aborts its server tasks and closes its channels"]
#[derive(Clone)]
pub struct FakeElementInfoProvider {
    state: Arc<Mutex<ElementInfoProviderState>>,
}

impl Default for FakeElementInfoProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FakeElementInfoProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        let ids: Vec<&str> = state.elements.iter().map(|e| e.identifier.as_str()).collect();
        f.debug_struct("FakeElementInfoProvider")
            .field("elements", &ids)
            .field("level_names_error", &state.level_names_error)
            .field("status_endpoints_error", &state.status_endpoints_error)
            .finish()
    }
}

impl FakeElementInfoProvider {
    /// Creates an empty `FakeElementInfoProvider`.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time; dropping all clones of this `FakeElementInfoProvider` or cancelling that enclosing
    /// scope aborts its server tasks and closes its `ElementInfoProvider` channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn new() -> Self {
        Self { state: Arc::new(Mutex::new(ElementInfoProviderState::default())) }
    }

    fn add_element<I, S>(self, identifier: impl Into<String>, levels: I, status: FakeStatus) -> Self
    where
        I: IntoIterator<Item = (fpb::PowerLevel, S)>,
        S: Into<String>,
    {
        let identifier = identifier.into();
        assert!(
            identifier.len() <= fpb::MAX_ELEMENT_NAME_LEN as usize,
            "element identifier `{identifier}` exceeds MAX_ELEMENT_NAME_LEN ({})",
            fpb::MAX_ELEMENT_NAME_LEN
        );
        let levels: Vec<fpb::PowerLevelName> = levels
            .into_iter()
            .map(|(level, name)| {
                let name = name.into();
                assert!(
                    name.len() <= fpb::MAX_LEVEL_NAME_LEN as usize,
                    "power level name `{name}` on `{identifier}` exceeds MAX_LEVEL_NAME_LEN ({})",
                    fpb::MAX_LEVEL_NAME_LEN
                );
                fpb::PowerLevelName { level: Some(level), name: Some(name), ..Default::default() }
            })
            .collect();
        assert!(
            levels.len() <= fpb::MAX_VALID_POWER_LEVELS as usize,
            "power levels on `{identifier}` exceed MAX_VALID_POWER_LEVELS ({})",
            fpb::MAX_VALID_POWER_LEVELS
        );
        {
            let mut state = self.state.lock();
            assert!(
                !state.elements.iter().any(|e| e.identifier == identifier),
                "duplicate element identifier `{identifier}`"
            );
            state.elements.push(ConfiguredElementInfo { identifier, levels, status });
        }
        self
    }

    /// Registers a power element backed by an uninitialized `FakeStatus` whose server tasks run on
    /// a child of [`fuchsia_async::Scope::current`]. Mutates shared state in place and should be
    /// called before serving channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor, if
    /// `identifier` or any level name/count exceeds `fuchsia.power.broker` FIDL bounds, or if
    /// `identifier` was already registered.
    pub fn with_element<I, S>(self, identifier: impl Into<String>, levels: I) -> Self
    where
        I: IntoIterator<Item = (fpb::PowerLevel, S)>,
        S: Into<String>,
    {
        self.add_element(identifier, levels, FakeStatus::new_uninitialized())
    }

    /// Registers a power element backed by a [`FakeStatus`] initialized to `initial_level` whose
    /// server tasks run on a child of [`fuchsia_async::Scope::current`]. Mutates shared state in
    /// place and should be called before serving channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor, if
    /// `identifier` or any level name/count exceeds `fuchsia.power.broker` FIDL bounds, or if
    /// `identifier` was already registered.
    pub fn with_element_initial_level<I, S>(
        self,
        identifier: impl Into<String>,
        initial_level: fpb::PowerLevel,
        levels: I,
    ) -> Self
    where
        I: IntoIterator<Item = (fpb::PowerLevel, S)>,
        S: Into<String>,
    {
        self.add_element(identifier, levels, FakeStatus::new(initial_level))
    }

    /// Overrides the raw `ElementPowerLevelNames` vector returned by `GetElementPowerLevelNames`.
    /// Mutates shared state in place and should be called before serving channels.
    pub fn with_raw_power_level_names(self, level_names: Vec<fpb::ElementPowerLevelNames>) -> Self {
        self.state.lock().raw_level_names = Some(level_names);
        self
    }

    /// Enqueues a raw `ElementStatusEndpoint` vector to be returned by `GetStatusEndpoints`.
    /// Mutates shared state in place and should be called before serving channels.
    pub fn with_raw_status_endpoints(self, endpoints: Vec<fpb::ElementStatusEndpoint>) -> Self {
        self.state.lock().raw_status_endpoints.push_back(endpoints);
        self
    }

    /// Creates a new `ElementInfoProviderProxy` connected to this server.
    pub fn create_proxy(&self) -> fpb::ElementInfoProviderProxy {
        let (proxy, stream) = create_proxy_and_stream::<fpb::ElementInfoProviderMarker>();
        self.serve_stream(stream);
        proxy
    }

    fn serve_channel(&self, channel: zx::Channel) {
        self.serve_stream(ServerEnd::<fpb::ElementInfoProviderMarker>::new(channel).into_stream());
    }

    /// Serves an `ElementInfoProviderRequestStream` on this fake's internal `Scope`.
    pub fn serve_stream(&self, mut stream: fpb::ElementInfoProviderRequestStream) {
        let scope = self.state.lock().scope.to_handle();
        let weak = Arc::downgrade(&self.state);
        scope.spawn(async move {
            while let Some(Ok(request)) = stream.next().await {
                let Some(state) = weak.upgrade() else {
                    break;
                };
                match request {
                    fpb::ElementInfoProviderRequest::GetElementPowerLevelNames { responder } => {
                        let reply = {
                            let state = state.lock();
                            if let Some(err) = state.level_names_error {
                                Err(err)
                            } else if let Some(raw) = &state.raw_level_names {
                                Ok(raw.clone())
                            } else {
                                Ok(state
                                    .elements
                                    .iter()
                                    .map(|elem| fpb::ElementPowerLevelNames {
                                        identifier: Some(elem.identifier.clone()),
                                        levels: Some(elem.levels.clone()),
                                        ..Default::default()
                                    })
                                    .collect::<Vec<_>>())
                            }
                        };
                        let _ = responder.send(reply.as_deref().map_err(|err| *err));
                    }
                    fpb::ElementInfoProviderRequest::GetStatusEndpoints { responder } => {
                        let reply = {
                            let mut state = state.lock();
                            if let Some(err) = state.status_endpoints_error {
                                Err(err)
                            } else if let Some(raw) = state.raw_status_endpoints.pop_front() {
                                Ok(raw)
                            } else {
                                Ok(state
                                    .elements
                                    .iter()
                                    .map(|elem| fpb::ElementStatusEndpoint {
                                        identifier: Some(elem.identifier.clone()),
                                        status: Some(elem.status.create_client_end()),
                                        ..Default::default()
                                    })
                                    .collect::<Vec<_>>())
                            }
                        };
                        let _ = responder.send(reply);
                    }
                    fpb::ElementInfoProviderRequest::_UnknownMethod { ordinal, .. } => {
                        log::warn!(
                            "FakeElementInfoProvider ignoring unknown method ordinal: {ordinal}"
                        );
                    }
                }
            }
        });
    }

    /// Registers an `ElementInfoProviderService` instance on `dir`.
    ///
    /// The registered service closure holds only a weak reference to this
    /// `FakeElementInfoProvider`, so callers must keep at least one clone alive while `dir` serves
    /// connections; dropping all clones closes active channels and causes subsequent connection
    /// attempts on `dir` to drop incoming channels immediately.
    pub fn add_service_instance<Obj>(&self, instance: &str, dir: &mut ServiceFsDir<'_, Obj>)
    where
        Obj: ServiceObjTrait + From<Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>>,
        Obj::Output: 'static,
    {
        let mut service_dir = dir.dir(fpb::ElementInfoProviderServiceMarker::SERVICE_NAME);
        let mut instance_dir = service_dir.dir(instance);
        let weak = Arc::downgrade(&self.state);
        instance_dir.add_service_at(
            STATUS_PROVIDER_MEMBER,
            Box::new(move |channel| {
                if let Some(state) = weak.upgrade() {
                    Self { state }.serve_channel(channel);
                }
                None
            }) as Box<dyn FnMut(zx::Channel) -> Option<Obj::Output> + Send>,
        );
    }

    /// Sets an error to be returned by `GetElementPowerLevelNames`.
    pub fn set_level_names_error(&self, err: Option<fpb::ElementInfoProviderError>) {
        self.state.lock().level_names_error = err;
    }

    /// Sets an error to be returned by `GetStatusEndpoints`.
    pub fn set_status_endpoints_error(&self, err: Option<fpb::ElementInfoProviderError>) {
        self.state.lock().status_endpoints_error = err;
    }

    /// Returns the [`FakeStatus`] controller for `identifier`, if configured.
    pub fn status(&self, identifier: &str) -> Option<FakeStatus> {
        self.state
            .lock()
            .elements
            .iter()
            .find(|e| e.identifier == identifier)
            .map(|e| e.status.clone())
    }

    /// Waits until every configured element has received at least `watches_per_element`
    /// `WatchPowerLevel` requests.
    pub async fn wait_for_all_watches(&self, watches_per_element: usize) {
        let statuses: Vec<FakeStatus> =
            self.state.lock().elements.iter().map(|e| e.status.clone()).collect();
        for status in statuses {
            status.wait_for_watches(watches_per_element).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_endpoints;
    use fuchsia_component::client::Service;
    use fuchsia_component::server::ServiceFs;
    use std::pin::pin;
    use test_case::test_case;

    // Verify FakeElementInfoProvider element schemas, status endpoints, and raw overrides.
    #[fuchsia::test]
    async fn element_info_provider_serves_names_and_status_updates() {
        // Verify get_element_power_level_names returns configured element schemas in order.
        let info = FakeElementInfoProvider::new()
            .with_element("elem_a", [(0, "off"), (1, "on")])
            .with_element_initial_level("elem_b", 2, [(0, "off"), (2, "boost")]);
        let proxy = info.create_proxy();

        let level_name = |level, name: &str| fpb::PowerLevelName {
            level: Some(level),
            name: Some(name.to_string()),
            ..Default::default()
        };
        let names = proxy.get_element_power_level_names().await.unwrap().unwrap();
        assert_eq!(
            names,
            vec![
                fpb::ElementPowerLevelNames {
                    identifier: Some("elem_a".to_string()),
                    levels: Some(vec![level_name(0, "off"), level_name(1, "on")]),
                    ..Default::default()
                },
                fpb::ElementPowerLevelNames {
                    identifier: Some("elem_b".to_string()),
                    levels: Some(vec![level_name(0, "off"), level_name(2, "boost")]),
                    ..Default::default()
                },
            ]
        );

        // Verify get_status_endpoints returns live channels with initial levels and updates.
        let endpoints = proxy.get_status_endpoints().await.unwrap().unwrap();
        assert_eq!(
            endpoints.iter().map(|ep| ep.identifier.as_deref()).collect::<Vec<_>>(),
            vec![Some("elem_a"), Some("elem_b")]
        );
        let mut iter = endpoints.into_iter();
        let status_a = iter.next().unwrap().status.unwrap().into_proxy();
        let status_b = iter.next().unwrap().status.unwrap().into_proxy();

        // elem_b starts pre-initialized at level 2.
        assert_eq!(status_b.watch_power_level().await.unwrap(), Ok(2));

        let mut watch_a = status_a.watch_power_level();
        assert!(futures::poll!(&mut watch_a).is_pending());
        info.status("elem_a").unwrap().wait_for_watches(1).await;
        info.status("elem_a").unwrap().set_level(1);
        assert_eq!(watch_a.await.unwrap(), Ok(1));

        // Verify wait_for_all_watches stays pending until every element reaches the target count.
        let mut next_watch_b = status_b.watch_power_level();
        assert!(futures::poll!(&mut next_watch_b).is_pending());
        info.status("elem_b").unwrap().wait_for_watches(2).await;

        let mut wait_all = pin!(info.wait_for_all_watches(2));
        assert!(futures::poll!(&mut wait_all).is_pending());

        let mut next_watch_a = status_a.watch_power_level();
        assert!(futures::poll!(&mut next_watch_a).is_pending());
        wait_all.await;

        info.status("elem_a").unwrap().set_level(0);
        info.status("elem_b").unwrap().set_level(0);
        assert_eq!(next_watch_a.await.unwrap(), Ok(0));
        assert_eq!(next_watch_b.await.unwrap(), Ok(0));

        // Verify with_raw_power_level_names and FIFO with_raw_status_endpoints interact with
        // error injection properly and fall back to configured elements.
        let raw_info = FakeElementInfoProvider::new()
            .with_element_initial_level("fallback_elem", 1, [(0, "off"), (1, "on")])
            .with_raw_power_level_names(vec![fpb::ElementPowerLevelNames {
                identifier: Some("raw_only".to_string()),
                levels: None,
                ..Default::default()
            }])
            .with_raw_status_endpoints(vec![fpb::ElementStatusEndpoint {
                identifier: Some("missing_status_handle".to_string()),
                status: None,
                ..Default::default()
            }])
            .with_raw_status_endpoints(vec![fpb::ElementStatusEndpoint {
                identifier: Some("second_raw_batch".to_string()),
                status: None,
                ..Default::default()
            }]);
        let raw_proxy = raw_info.create_proxy();

        let raw_names = raw_proxy.get_element_power_level_names().await.unwrap().unwrap();
        assert_eq!(raw_names.len(), 1);
        assert_eq!(raw_names[0].identifier.as_deref(), Some("raw_only"));
        assert!(raw_names[0].levels.is_none());

        // An injected error must not consume queued raw endpoint batches.
        raw_info.set_status_endpoints_error(Some(fpb::ElementInfoProviderError::Failed));
        assert_eq!(
            raw_proxy.get_status_endpoints().await.unwrap().unwrap_err(),
            fpb::ElementInfoProviderError::Failed
        );
        raw_info.set_status_endpoints_error(None);

        let first_eps = raw_proxy.get_status_endpoints().await.unwrap().unwrap();
        assert_eq!(first_eps.len(), 1);
        assert_eq!(first_eps[0].identifier.as_deref(), Some("missing_status_handle"));
        assert!(first_eps[0].status.is_none());

        let second_eps = raw_proxy.get_status_endpoints().await.unwrap().unwrap();
        assert_eq!(second_eps.len(), 1);
        assert_eq!(second_eps[0].identifier.as_deref(), Some("second_raw_batch"));
        assert!(second_eps[0].status.is_none());

        let fallback_eps = raw_proxy.get_status_endpoints().await.unwrap().unwrap();
        assert_eq!(fallback_eps.len(), 1);
        assert_eq!(fallback_eps[0].identifier.as_deref(), Some("fallback_elem"));
        let fallback_status = fallback_eps.into_iter().next().unwrap().status.unwrap().into_proxy();
        assert_eq!(fallback_status.watch_power_level().await.unwrap(), Ok(1));
    }

    // Verify FakeElementInfoProvider ServiceFs registration, error injection, and drop semantics.
    #[fuchsia::test]
    async fn element_info_provider_service_fs_and_errors() {
        // Verify add_service_instance exposes ElementInfoProvider over ServiceFs.
        let info = FakeElementInfoProvider::new().with_element("elem_svc", [(0, "off"), (1, "on")]);
        let mut fs = ServiceFs::new();
        info.add_service_instance("default", &mut fs.root_dir());

        let (dir_client, dir_server) = create_endpoints();
        fs.serve_connection(dir_server).unwrap();
        let scope = fasync::Scope::new();
        scope.spawn(fs.collect::<()>());

        let dir_proxy = dir_client.into_proxy();
        let svc = Service::open_from_dir(&dir_proxy, fpb::ElementInfoProviderServiceMarker)
            .unwrap()
            .connect_to_instance("default")
            .unwrap();
        let proxy = svc.connect_to_status_provider().unwrap();

        let names = proxy.get_element_power_level_names().await.unwrap().unwrap();
        assert_eq!(
            names,
            vec![fpb::ElementPowerLevelNames {
                identifier: Some("elem_svc".to_string()),
                levels: Some(vec![
                    fpb::PowerLevelName {
                        level: Some(0),
                        name: Some("off".to_string()),
                        ..Default::default()
                    },
                    fpb::PowerLevelName {
                        level: Some(1),
                        name: Some("on".to_string()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }]
        );

        // Verify set_level_names_error and set_status_endpoints_error inject FIDL errors.
        info.set_level_names_error(Some(fpb::ElementInfoProviderError::Failed));
        assert_eq!(
            proxy.get_element_power_level_names().await.unwrap(),
            Err(fpb::ElementInfoProviderError::Failed)
        );
        info.set_status_endpoints_error(Some(fpb::ElementInfoProviderError::Unknown));
        assert_eq!(
            proxy.get_status_endpoints().await.unwrap().unwrap_err(),
            fpb::ElementInfoProviderError::Unknown
        );

        // Verify add_service_instance supports custom ServiceFs output types without emitting items.
        enum CustomService {}
        info.set_level_names_error(None);
        let mut typed_fs = ServiceFs::new();
        info.add_service_instance("typed", &mut typed_fs.root_dir());
        let (typed_client, typed_server) = create_endpoints();
        typed_fs.serve_connection(typed_server).unwrap();
        scope.spawn(typed_fs.for_each(|svc: CustomService| async move { match svc {} }));

        let typed_proxy = Service::open_from_dir(
            &typed_client.into_proxy(),
            fpb::ElementInfoProviderServiceMarker,
        )
        .unwrap()
        .connect_to_instance("typed")
        .unwrap()
        .connect_to_status_provider()
        .unwrap();
        assert_eq!(typed_proxy.get_element_power_level_names().await.unwrap().unwrap().len(), 1);

        // Verify dropping FakeElementInfoProvider while ServiceFs is still running closes active
        // ServiceFs-connected proxies and drops subsequent connection attempts.
        drop(info);
        assert!(proxy.get_element_power_level_names().await.unwrap_err().is_closed());
        assert!(typed_proxy.get_element_power_level_names().await.unwrap_err().is_closed());
        let post_drop_proxy = svc.connect_to_status_provider().unwrap();
        assert!(post_drop_proxy.get_element_power_level_names().await.unwrap_err().is_closed());

        // Verify dropping FakeElementInfoProvider closes its channels and any unretained element
        // Status channels, while leaving retained FakeStatus instances alive.
        let drop_info = FakeElementInfoProvider::new()
            .with_element_initial_level("unretained", 1, [(0, "off"), (1, "on")])
            .with_element_initial_level("retained", 2, [(0, "off"), (2, "on")]);
        let drop_proxy = drop_info.create_proxy();
        let retained_status = drop_info.status("retained").unwrap();
        let drop_eps = drop_proxy.get_status_endpoints().await.unwrap().unwrap();
        assert_eq!(
            drop_eps.iter().map(|ep| ep.identifier.as_deref()).collect::<Vec<_>>(),
            vec![Some("unretained"), Some("retained")]
        );
        let mut drop_eps = drop_eps.into_iter();
        let unretained_ep = drop_eps.next().unwrap().status.unwrap().into_proxy();
        let retained_ep = drop_eps.next().unwrap().status.unwrap().into_proxy();
        drop(drop_info);
        assert!(drop_proxy.get_element_power_level_names().await.is_err());
        assert!(unretained_ep.watch_power_level().await.is_err());
        assert_eq!(retained_ep.watch_power_level().await.unwrap(), Ok(2));
        drop(retained_status);
    }

    // Verify FakeElementInfoProvider rejects element registrations that exceed FIDL identifier,
    // level-name, or level-count bounds, or reuse an existing element identifier.
    #[test_case(
        |p| p.with_element("x".repeat(fpb::MAX_ELEMENT_NAME_LEN as usize + 1), [(0, "off")])
        => panics "exceeds MAX_ELEMENT_NAME_LEN";
        "oversized_identifier"
    )]
    #[test_case(
        |p| p.with_element("elem", [(0, "x".repeat(fpb::MAX_LEVEL_NAME_LEN as usize + 1))])
        => panics "on `elem` exceeds MAX_LEVEL_NAME_LEN";
        "oversized_level_name"
    )]
    #[test_case(
        |p| p.with_element(
            "elem",
            std::iter::repeat_n((0, "lvl"), fpb::MAX_VALID_POWER_LEVELS as usize + 1),
        )
        => panics "power levels on `elem` exceed MAX_VALID_POWER_LEVELS";
        "too_many_levels"
    )]
    #[test_case(
        |p| p
            .with_element("dup", [(0, "off")])
            .with_element_initial_level("dup", 1, [(0, "off"), (1, "on")])
        => panics "duplicate element identifier `dup`";
        "duplicate_identifier"
    )]
    // `test-case` 3.4.1 emits `#[should_panic(expected = ...)]` both before and after passthrough
    // attributes like `#[fuchsia::test]`, which otherwise triggers `-D unused-attributes`.
    #[allow(unused_attributes)]
    #[fuchsia::test(logging = false, allow_stalls = false)]
    async fn element_info_provider_panics_on_invalid_element(
        configure: fn(FakeElementInfoProvider) -> FakeElementInfoProvider,
    ) {
        let _ = configure(FakeElementInfoProvider::new());
    }
}
