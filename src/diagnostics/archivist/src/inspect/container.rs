// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::diagnostics::{GlobalConnectionStats, TRACE_CATEGORY};
use crate::identity::ComponentIdentity;
use crate::inspect::collector::{self as collector, InspectData};
use crate::pipeline::{ComponentAllowlist, PrivacyExplicitOption};
use diagnostics_data::{self as schema, InspectHandleName};
use diagnostics_hierarchy::{DiagnosticsHierarchy, HierarchyMatcher};
use fidl::endpoints::Proxy;
use fidl_fuchsia_diagnostics as fdiagnostics;
use fidl_fuchsia_inspect as finspect;
use flyweights::FlyStr;
use fuchsia_async as fasync;
use fuchsia_inspect::UintProperty;
use fuchsia_inspect::reader::snapshot::Snapshot;
use fuchsia_inspect::reader::{BlobFilter, BlobMatcher, read_with_timeout_and_blob_filter};
use fuchsia_trace as ftrace;
use futures::Stream;
use futures::channel::oneshot;
use selectors::SelectorExt;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;
use zx::{self as zx, AsHandleRef};

#[derive(Debug)]
pub enum InspectHandle {
    Tree {
        proxy: finspect::TreeProxy,
        name: Option<FlyStr>,
    },
    Escrow {
        vmo: Arc<zx::Vmo>,
        name: Option<FlyStr>,
        token: finspect::EscrowToken,
        related_koid: zx::Koid,
    },
}

impl InspectHandle {
    fn is_closed(&self) -> bool {
        match self {
            Self::Tree { proxy, .. } => proxy.as_channel().is_closed(),
            Self::Escrow { .. } => false,
        }
    }

    async fn on_closed(&self) -> Result<zx::Signals, zx::Status> {
        match self {
            Self::Tree { proxy, .. } => proxy.on_closed().await,
            Self::Escrow { token, .. } => {
                fasync::OnSignals::new(&token.token, fidl::Signals::OBJECT_PEER_CLOSED).await
            }
        }
    }

    pub fn koid(&self) -> zx::Koid {
        match self {
            Self::Tree { proxy, .. } => {
                proxy.as_channel().as_handle_ref().koid().expect("TreeProxy has koid")
            }
            // We return the related koid to index based on it so that the retrieval is more
            // efficient.
            Self::Escrow { related_koid, .. } => *related_koid,
        }
    }

    pub fn tree_name(&self) -> &str {
        match self {
            Self::Tree { name, .. } | Self::Escrow { name, .. } => {
                name.as_deref().unwrap_or(finspect::DEFAULT_TREE_NAME)
            }
        }
    }

    pub fn tree<T: Into<FlyStr>>(proxy: finspect::TreeProxy, name: Option<T>) -> Self {
        InspectHandle::Tree { proxy, name: name.map(|n| n.into()) }
    }

    pub fn escrow<T: Into<FlyStr>>(
        vmo: zx::Vmo,
        token: finspect::EscrowToken,
        name: Option<T>,
    ) -> Self {
        let related_koid = token.token.basic_info().unwrap().related_koid;
        InspectHandle::Escrow {
            vmo: Arc::new(vmo),
            name: name.map(|n| n.into()),
            token,
            related_koid,
        }
    }
}

struct StoredInspectHandle {
    handle: Arc<InspectHandle>,
    // Whenever we delete the stored handle from the map, we can leverage dropping this oneshot to
    // trigger completion of the Task listening for related handle peer closed.
    _control: oneshot::Sender<()>,
}

#[derive(Default)]
pub struct InspectArtifactsContainer {
    /// One or more proxies that this container is configured for.
    inspect_handles: HashMap<zx::Koid, StoredInspectHandle>,
}

impl InspectArtifactsContainer {
    /// Remove a handle via its `koid` from the set of proxies managed by `self`.
    pub fn remove_handle(&mut self, koid: zx::Koid) -> (Option<Arc<InspectHandle>>, usize) {
        let stored = self.inspect_handles.remove(&koid);
        (stored.map(|stored| stored.handle), self.inspect_handles.len())
    }

    /// Push a new handle into the container.
    ///
    /// Returns a future that completes, after calling `on_closed`, once the handle's peer is
    /// closed or the handle is removed from the container.
    pub fn push_handle<T: FnOnce(zx::Koid)>(
        &mut self,
        handle: InspectHandle,
        on_closed: T,
    ) -> impl Future<Output = ()> + use<T> {
        let (control_snd, control_rcv) = oneshot::channel();
        let handle = Arc::new(handle);
        let stored = StoredInspectHandle { _control: control_snd, handle: Arc::clone(&handle) };
        let koid = handle.koid();
        self.inspect_handles.insert(koid, stored);
        async move {
            if !handle.is_closed() {
                let closed_fut = handle.on_closed();
                futures::pin_mut!(closed_fut);
                let _ = futures::future::select(closed_fut, control_rcv).await;
            }
            on_closed(koid);
        }
    }

    /// Generate an `UnpopulatedInspectDataContainer` from the proxies managed by `self`.
    ///
    /// Returns `None` if there are no valid proxies.
    pub fn create_unpopulated(
        &self,
        identity: &Arc<ComponentIdentity>,
        allowlist: ComponentAllowlist,
        dynamic_selectors: &Option<impl AsRef<[fdiagnostics::Selector]>>,
    ) -> Option<UnpopulatedInspectDataContainer> {
        if self.inspect_handles.is_empty() {
            return None;
        }

        if allowlist.all_filtered_out() {
            return None;
        }

        // Dynamic selectors that match this component's moniker and will be evaluated against its
        // tree names and Inspect hierarchy. If dynamic selectors were provided and none match this
        // moniker, skip the component.
        let selectors_matching_moniker = match dynamic_selectors {
            Some(all_components) => {
                let matched: Vec<&fdiagnostics::Selector> = identity
                    .moniker
                    .match_against_selectors(all_components.as_ref())
                    .filter_map(|result| match result {
                        Ok(selector) => Some(selector),
                        Err(err) => {
                            log::error!(
                                moniker:? = identity.moniker, err:?;
                                "Failed to evaluate client selectors",
                            );
                            None
                        }
                    })
                    .collect();
                if matched.is_empty() {
                    return None;
                }
                Some(matched)
            }
            None => None,
        };

        let inspect_handles = self
            .inspect_handles
            .values()
            .filter(|s| {
                !matches!(allowlist.matcher(s.handle.tree_name()), PrivacyExplicitOption::NotFound)
                    && Self::name_filters_satisfied(
                        s.handle.as_ref(),
                        selectors_matching_moniker.as_ref().map(|m| m.iter().copied()),
                    )
            })
            .map(|s| Arc::downgrade(&s.handle))
            .collect::<Vec<_>>();

        // TODO(https://fxbug.dev/587988117): Bucket dynamic client selectors by `Selector.tree_names`
        // (matching `ComponentAllowlist`) instead of merging all moniker-matching selectors into a
        // single component-wide `HierarchyMatcher`.
        let dynamic_matcher = match (&selectors_matching_moniker, inspect_handles.is_empty()) {
            (Some(matched), false) => match HierarchyMatcher::try_from(matched.as_slice()) {
                Ok(matcher) => Some(Arc::new(matcher)),
                Err(err) => {
                    log::error!(
                        moniker:? = identity.moniker, err:?;
                        "Failed to create hierarchy matcher",
                    );
                    return None;
                }
            },
            _ => None,
        };

        Some(UnpopulatedInspectDataContainer {
            identity: Arc::clone(identity),
            component_allowlist: allowlist,
            dynamic_matcher,
            inspect_handles,
        })
    }

    fn name_filters_satisfied<'a>(
        handle: &InspectHandle,
        mut dynamic_selectors: Option<impl Iterator<Item = &'a fdiagnostics::Selector>>,
    ) -> bool {
        let Some(ref mut selectors) = dynamic_selectors else {
            return true;
        };
        let name = handle.tree_name();
        selectors.any(|s| selectors::match_tree_name_against_selector(name, s))
    }
}

#[cfg(test)]
impl InspectArtifactsContainer {
    pub(crate) fn handles(&self) -> impl ExactSizeIterator<Item = &InspectHandle> {
        self.inspect_handles.values().map(|stored| stored.handle.as_ref())
    }
}

#[derive(Debug)]
pub enum ReadSnapshot {
    Single(Snapshot),
    Tree(DiagnosticsHierarchy),
}

/// Packet containing a snapshot and all the metadata needed to
/// populate a diagnostics schema for that snapshot.
#[derive(Debug)]
pub struct SnapshotData {
    /// Optional name of the file or InspectSink proxy that created this snapshot.
    pub name: Option<InspectHandleName>,
    /// Timestamp at which this snapshot resolved or failed.
    pub timestamp: zx::BootInstant,
    /// Errors encountered when processing this snapshot.
    pub errors: Vec<schema::InspectError>,
    /// Optional snapshot of the inspect hierarchy, in case reading fails
    /// and we have errors to share with client.
    pub snapshot: Option<ReadSnapshot>,
    /// Whether or not the data was escrowed.
    pub escrowed: bool,
}

impl SnapshotData {
    async fn new(
        name: Option<InspectHandleName>,
        data: InspectData,
        lazy_child_timeout: Duration,
        unpopulated: &UnpopulatedInspectDataContainer,
        parent_trace_id: ftrace::Id,
        timeout_counter: &UintProperty,
    ) -> SnapshotData {
        let trace_id = ftrace::Id::new();
        let _trace_guard = ftrace::async_enter!(
            trace_id,
            TRACE_CATEGORY,
            c"SnapshotData::new",
            // An async duration cannot have multiple concurrent child async durations
            // so we include the nonce as metadata to manually determine relationship.
            "parent_trace_id" => u64::from(parent_trace_id),
            "trace_id" => u64::from(trace_id),
            "moniker" => unpopulated.identity.to_string().as_ref(),
            "filename" => name
                    .as_ref()
                    .and_then(InspectHandleName::as_filename)
                    .unwrap_or(""),
            "name" => name
                    .as_ref()
                    .and_then(InspectHandleName::as_name)
                    .unwrap_or("")
        );
        match data {
            InspectData::Tree(tree) => {
                let handle_name =
                    name.as_ref().map(|name| name.as_ref()).unwrap_or(finspect::DEFAULT_TREE_NAME);
                let both_matchers;
                let single_matcher;
                let blob_filter = match (
                    unpopulated.component_allowlist.matcher(handle_name),
                    unpopulated.dynamic_matcher.as_deref(),
                ) {
                    // `InspectArtifactsContainer::create_unpopulated` already skips statically
                    // `NotFound` handles; keep `DenyAll` here as defense in depth if a container is
                    // constructed directly.
                    (PrivacyExplicitOption::NotFound, _) => BlobFilter::DenyAll,
                    (PrivacyExplicitOption::FilteringDisabled, None) => BlobFilter::AllowAll,
                    (PrivacyExplicitOption::Found(static_m), Some(dynamic_m)) => {
                        both_matchers = [BlobMatcher(static_m), BlobMatcher(dynamic_m)];
                        BlobFilter::IntersectAllowLists(&both_matchers)
                    }
                    (PrivacyExplicitOption::Found(matcher), None)
                    | (PrivacyExplicitOption::FilteringDisabled, Some(matcher)) => {
                        single_matcher = [BlobMatcher(matcher)];
                        BlobFilter::IntersectAllowLists(&single_matcher)
                    }
                };
                match read_with_timeout_and_blob_filter(
                    &tree,
                    lazy_child_timeout,
                    timeout_counter,
                    blob_filter,
                )
                .await
                {
                    Ok(hierarchy) => {
                        SnapshotData::successful(ReadSnapshot::Tree(hierarchy), name, false)
                    }
                    Err(e) => SnapshotData::failed(
                        schema::InspectError { message: format!("{e:?}") },
                        name,
                        false,
                    ),
                }
            }
            InspectData::Vmo { data: vmo, escrowed } => match Snapshot::try_from(vmo.as_ref()) {
                Ok(snapshot) => {
                    SnapshotData::successful(ReadSnapshot::Single(snapshot), name, escrowed)
                }
                Err(e) => SnapshotData::failed(
                    schema::InspectError { message: format!("{e:?}") },
                    name,
                    escrowed,
                ),
            },
        }
    }

    // Constructs packet that timestamps and packages inspect snapshot for exfiltration.
    fn successful(
        snapshot: ReadSnapshot,
        name: Option<InspectHandleName>,
        escrowed: bool,
    ) -> SnapshotData {
        SnapshotData {
            name,
            timestamp: zx::BootInstant::get(),
            errors: Vec::new(),
            snapshot: Some(snapshot),
            escrowed,
        }
    }

    // Constructs packet that timestamps and packages inspect snapshot failure for exfiltration.
    fn failed(
        error: schema::InspectError,
        name: Option<InspectHandleName>,
        escrowed: bool,
    ) -> SnapshotData {
        SnapshotData {
            name,
            timestamp: zx::BootInstant::get(),
            errors: vec![error],
            snapshot: None,
            escrowed,
        }
    }
}

/// PopulatedInspectDataContainer is the container that
/// holds the actual Inspect data for a given component,
/// along with all information needed to transform that data
/// to be returned to the client.
pub struct PopulatedInspectDataContainer {
    pub identity: Arc<ComponentIdentity>,
    /// Vector of all the snapshots of inspect hierarchies under
    /// the diagnostics directory of the component identified by
    /// moniker, along with the metadata needed to populate
    /// this snapshot's diagnostics schema.
    pub snapshot: SnapshotData,
    pub component_allowlist: ComponentAllowlist,
    pub dynamic_matcher: Option<Arc<HierarchyMatcher>>,
}

enum Status {
    Begin,
    Pending(collector::InspectHandleDeque),
}

struct State {
    status: Status,
    unpopulated: Arc<UnpopulatedInspectDataContainer>,
    batch_timeout: zx::MonotonicDuration,
    elapsed_time: zx::MonotonicDuration,
    global_stats: Arc<GlobalConnectionStats>,
    trace_guard: Arc<Option<ftrace::AsyncScope>>,
    trace_id: ftrace::Id,
}

impl State {
    fn into_pending(
        self,
        pending: collector::InspectHandleDeque,
        start_time: zx::MonotonicInstant,
    ) -> Self {
        Self {
            unpopulated: self.unpopulated,
            status: Status::Pending(pending),
            batch_timeout: self.batch_timeout,
            global_stats: self.global_stats,
            elapsed_time: self.elapsed_time + (zx::MonotonicInstant::get() - start_time),
            trace_guard: self.trace_guard,
            trace_id: self.trace_id,
        }
    }

    fn add_elapsed_time(&mut self, start_time: zx::MonotonicInstant) {
        self.elapsed_time += zx::MonotonicInstant::get() - start_time
    }

    async fn iterate(
        mut self,
        start_time: zx::MonotonicInstant,
    ) -> Option<(PopulatedInspectDataContainer, State)> {
        let timeout = Duration::from_nanos(self.batch_timeout.into_nanos() as u64);
        loop {
            match &mut self.status {
                Status::Begin => {
                    let data_map = collector::populate_data_map(&self.unpopulated.inspect_handles);
                    self = self.into_pending(data_map, start_time);
                }
                Status::Pending(pending) => match pending.pop_front() {
                    None => {
                        self.global_stats.record_component_duration(
                            self.unpopulated.identity.moniker.as_ref(),
                            self.elapsed_time + (zx::MonotonicInstant::get() - start_time),
                        );
                        return None;
                    }
                    Some((name, data)) => {
                        let snapshot = SnapshotData::new(
                            name,
                            data,
                            timeout,
                            &self.unpopulated,
                            self.trace_id,
                            self.global_stats.timeout_counter(),
                        )
                        .await;
                        let result = PopulatedInspectDataContainer {
                            identity: Arc::clone(&self.unpopulated.identity),
                            snapshot,
                            component_allowlist: self.unpopulated.component_allowlist.clone(),
                            dynamic_matcher: self.unpopulated.dynamic_matcher.clone(),
                        };
                        self.add_elapsed_time(start_time);
                        return Some((result, self));
                    }
                },
            }
        }
    }
}

/// UnpopulatedInspectDataContainer is the container that holds
/// all information needed to retrieve Inspect data
/// for a given component, when requested.
#[derive(Debug)]
pub struct UnpopulatedInspectDataContainer {
    pub identity: Arc<ComponentIdentity>,
    /// Proxies configured for container.
    pub inspect_handles: Vec<Weak<InspectHandle>>,
    /// Optional hierarchy matcher. If unset, the reader is running
    /// in all-access mode, meaning no matching or filtering is required.
    pub component_allowlist: ComponentAllowlist,
    /// Dynamic hierarchy matcher built from client-provided selectors matching `identity`.
    pub dynamic_matcher: Option<Arc<HierarchyMatcher>>,
}

impl UnpopulatedInspectDataContainer {
    /// Populates this data container with a timeout. On the timeout firing returns a
    /// container suitable to return to clients, but with timeout error information recorded.
    pub fn populate(
        self,
        timeout: i64,
        global_stats: Arc<GlobalConnectionStats>,
        parent_trace_id: ftrace::Id,
    ) -> impl Stream<Item = PopulatedInspectDataContainer> {
        let trace_id = ftrace::Id::new();
        let trace_guard = ftrace::async_enter!(
            trace_id,
            TRACE_CATEGORY,
            c"UnpopulatedInspectDataContainer::populate",
            // An async duration cannot have multiple concurrent child async durations
            // so we include the nonce as metadata to manually determine relationship.
            "parent_trace_id" => u64::from(parent_trace_id),
            "trace_id" => u64::from(trace_id),
            "moniker" => self.identity.to_string().as_ref()
        );
        let this = Arc::new(self);
        let state = State {
            status: Status::Begin,
            unpopulated: this,
            batch_timeout: zx::MonotonicDuration::from_seconds(timeout),
            global_stats,
            elapsed_time: zx::MonotonicDuration::ZERO,
            trace_guard: Arc::new(trace_guard),
            trace_id,
        };

        futures::stream::unfold(state, |state| {
            let start_time = zx::MonotonicInstant::get();

            state.iterate(start_time)
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::pipeline::StaticHierarchyAllowlist;
    use std::sync::LazyLock;

    static O_K_IDENTITY: LazyLock<Arc<ComponentIdentity>> =
        LazyLock::new(|| Arc::new(ComponentIdentity::from(vec!["o", "k"])));

    fn push_tree(container: &mut InspectArtifactsContainer, name: Option<&str>) {
        let (proxy, _) = fidl::endpoints::create_proxy::<finspect::TreeMarker>();
        let _on_closed = container.push_handle(InspectHandle::tree(proxy, name), |_| {});
    }

    fn push_escrow(container: &mut InspectArtifactsContainer, name: Option<&str>) {
        let vmo = zx::Vmo::create(4096).unwrap();
        let (_ep0, ep1) = zx::EventPair::create();
        let token = finspect::EscrowToken { token: ep1 };
        let _on_closed = container.push_handle(InspectHandle::escrow(vmo, token, name), |_| {});
    }

    fn allowlist_for_o_k(selectors: &[&str]) -> ComponentAllowlist {
        let parsed = selectors
            .iter()
            .map(|s| selectors::parse_selector::<selectors::VerboseError>(s).unwrap())
            .collect();
        let mut static_allowlist = StaticHierarchyAllowlist::new(Some(parsed));
        static_allowlist.add_component(O_K_IDENTITY.moniker.clone()).unwrap();
        static_allowlist.get(&O_K_IDENTITY.moniker)
    }

    fn retained_tree_names(container: &UnpopulatedInspectDataContainer) -> Vec<String> {
        let mut names = container
            .inspect_handles
            .iter()
            .map(|h| h.upgrade().unwrap().tree_name().to_string())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn inspect_artifacts_container_with_n_trees<'a>(
        tree_names: impl IntoIterator<Item = &'a str>,
    ) -> InspectArtifactsContainer {
        let mut container = InspectArtifactsContainer::default();
        for name in tree_names {
            push_tree(&mut container, Some(name));
        }
        container
    }

    #[fuchsia::test]
    fn name_filter_with_no_matches() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let b_only = fdiagnostics::Selector {
            tree_names: Some(fdiagnostics::TreeNames::Some(vec!["b".to_string()])),
            component_selector: Some(fdiagnostics::ComponentSelector {
                moniker_segments: Some(vec![
                    fdiagnostics::StringSelector::ExactMatch("o".to_string()),
                    fdiagnostics::StringSelector::ExactMatch("k".to_string()),
                ]),
                ..Default::default()
            }),
            tree_selector: Some(fdiagnostics::TreeSelector::SubtreeSelector(
                fdiagnostics::SubtreeSelector {
                    node_path: vec![fdiagnostics::StringSelector::ExactMatch("root".to_string())],
                },
            )),
            ..Default::default()
        };
        let selectors = Some(vec![b_only]);

        let iac = inspect_artifacts_container_with_n_trees(["a"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(0, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_none());
    }

    #[fuchsia::test]
    fn all_name_filter_matches_everything() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let iac = inspect_artifacts_container_with_n_trees(["a", "b"]);
        let container = iac
            .create_unpopulated(
                &O_K_IDENTITY,
                ComponentAllowlist::new_disabled(),
                &None::<&[fdiagnostics::Selector]>,
            )
            .unwrap();
        assert_eq!(2, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_none());

        let all_selector = fdiagnostics::Selector {
            tree_names: Some(fdiagnostics::TreeNames::All(fdiagnostics::All {})),
            component_selector: Some(fdiagnostics::ComponentSelector {
                moniker_segments: Some(vec![
                    fdiagnostics::StringSelector::ExactMatch("o".to_string()),
                    fdiagnostics::StringSelector::ExactMatch("k".to_string()),
                ]),
                ..Default::default()
            }),
            tree_selector: Some(fdiagnostics::TreeSelector::SubtreeSelector(
                fdiagnostics::SubtreeSelector {
                    node_path: vec![fdiagnostics::StringSelector::ExactMatch("root".to_string())],
                },
            )),
            ..Default::default()
        };
        let selectors = Some(vec![all_selector]);

        let iac = inspect_artifacts_container_with_n_trees(["a", "b"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(2, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_some());
    }

    #[fuchsia::test]
    fn none_name_filter_matches_root_only() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let lists_each_name = fdiagnostics::Selector {
            tree_names: None,
            component_selector: Some(fdiagnostics::ComponentSelector {
                moniker_segments: Some(vec![
                    fdiagnostics::StringSelector::ExactMatch("o".to_string()),
                    fdiagnostics::StringSelector::ExactMatch("k".to_string()),
                ]),
                ..Default::default()
            }),
            tree_selector: Some(fdiagnostics::TreeSelector::SubtreeSelector(
                fdiagnostics::SubtreeSelector {
                    node_path: vec![fdiagnostics::StringSelector::ExactMatch("root".to_string())],
                },
            )),
            ..Default::default()
        };
        let selectors = Some(vec![lists_each_name]);

        let iac = inspect_artifacts_container_with_n_trees(["a", "b", "root"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(1, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_some());
    }

    #[fuchsia::test]
    fn select_subset_of_names() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let a_only = fdiagnostics::Selector {
            tree_names: Some(fdiagnostics::TreeNames::Some(vec!["a".to_string()])),
            component_selector: Some(fdiagnostics::ComponentSelector {
                moniker_segments: Some(vec![
                    fdiagnostics::StringSelector::ExactMatch("o".to_string()),
                    fdiagnostics::StringSelector::ExactMatch("k".to_string()),
                ]),
                ..Default::default()
            }),
            tree_selector: Some(fdiagnostics::TreeSelector::SubtreeSelector(
                fdiagnostics::SubtreeSelector {
                    node_path: vec![fdiagnostics::StringSelector::ExactMatch("root".to_string())],
                },
            )),
            ..Default::default()
        };
        let selectors = Some(vec![a_only]);

        let iac = inspect_artifacts_container_with_n_trees(["a", "b"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(1, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_some());

        match container.inspect_handles[0].upgrade().unwrap().as_ref() {
            InspectHandle::Tree { name: Some(n), .. } => assert_eq!(n.as_str(), "a"),
            bad_handle => {
                panic!("filtering failed, got {bad_handle:?}");
            }
        };
    }

    #[fuchsia::test]
    fn names_are_case_sensitive() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let a_but_wrong_case = fdiagnostics::Selector {
            tree_names: Some(fdiagnostics::TreeNames::Some(vec!["A".to_string()])),
            component_selector: Some(fdiagnostics::ComponentSelector {
                moniker_segments: Some(vec![
                    fdiagnostics::StringSelector::ExactMatch("o".to_string()),
                    fdiagnostics::StringSelector::ExactMatch("k".to_string()),
                ]),
                ..Default::default()
            }),
            tree_selector: Some(fdiagnostics::TreeSelector::SubtreeSelector(
                fdiagnostics::SubtreeSelector {
                    node_path: vec![fdiagnostics::StringSelector::ExactMatch("root".to_string())],
                },
            )),
            ..Default::default()
        };
        let selectors = Some(vec![a_but_wrong_case]);

        let iac = inspect_artifacts_container_with_n_trees(["a", "b"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(0, container.inspect_handles.len());
        assert!(container.dynamic_matcher.is_none());
    }

    #[fuchsia::test]
    fn dynamic_matcher_populates_property_filter() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let selector =
            selectors::parse_selector::<selectors::VerboseError>("o/k:[name=a]root/child:wanted")
                .unwrap();
        let selectors = Some(vec![selector]);

        let iac = inspect_artifacts_container_with_n_trees(["a"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, ComponentAllowlist::new_disabled(), &selectors)
            .unwrap();
        assert_eq!(1, container.inspect_handles.len());
        let matcher = container.dynamic_matcher.expect("dynamic matcher populated");
        assert!(matcher.matches_property(&["root", "child"], "wanted"));
        assert!(!matcher.matches_property(&["root", "child"], "unwanted"));
    }

    #[fuchsia::test]
    fn static_allowlist_drops_excluded_tree_and_escrow_handles() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let mut iac = InspectArtifactsContainer::default();
        push_tree(&mut iac, Some("allowed_tree"));
        push_tree(&mut iac, Some("excluded_tree"));
        push_escrow(&mut iac, Some("allowed_escrow"));
        push_escrow(&mut iac, Some("excluded_escrow"));

        let allowlist = allowlist_for_o_k(&[
            "o/k:[name=allowed_tree]root:a",
            "o/k:[name=allowed_escrow]root:b",
        ]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, allowlist, &None::<&[fdiagnostics::Selector]>)
            .unwrap();
        assert!(container.dynamic_matcher.is_none());
        assert_eq!(retained_tree_names(&container), vec!["allowed_escrow", "allowed_tree"]);

        let mut saw_tree = false;
        let mut saw_escrow = false;
        for handle in &container.inspect_handles {
            match handle.upgrade().unwrap().as_ref() {
                InspectHandle::Tree { name: Some(n), .. } if n.as_str() == "allowed_tree" => {
                    saw_tree = true;
                }
                InspectHandle::Escrow { name: Some(n), .. } if n.as_str() == "allowed_escrow" => {
                    saw_escrow = true;
                }
                other => panic!("unexpected retained handle: {other:?}"),
            }
        }
        assert!(saw_tree && saw_escrow);

        // When the static allowlist matches the moniker only on a different tree name, all handles
        // are skipped while preserving an empty `UnpopulatedInspectDataContainer`.
        let disjoint_allowlist = allowlist_for_o_k(&["o/k:[name=other]root:a"]);
        assert!(!disjoint_allowlist.all_filtered_out());
        let empty_container = iac
            .create_unpopulated(
                &O_K_IDENTITY,
                disjoint_allowlist,
                &None::<&[fdiagnostics::Selector]>,
            )
            .unwrap();
        assert!(empty_container.inspect_handles.is_empty());
        assert!(empty_container.dynamic_matcher.is_none());
    }

    #[fuchsia::test]
    fn static_allowlist_default_tree_name_filtering() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let mut iac = InspectArtifactsContainer::default();
        push_tree(&mut iac, None);
        push_escrow(&mut iac, None);
        push_tree(&mut iac, Some("other"));

        // Unnamed handles resolve to `DEFAULT_TREE_NAME` and are retained when the static allowlist
        // permits the default tree.
        let default_allowlist = allowlist_for_o_k(&["o/k:root:a"]);
        let container = iac
            .create_unpopulated(
                &O_K_IDENTITY,
                default_allowlist,
                &None::<&[fdiagnostics::Selector]>,
            )
            .unwrap();
        assert_eq!(container.inspect_handles.len(), 2);
        let mut saw_tree = false;
        let mut saw_escrow = false;
        for handle in &container.inspect_handles {
            let handle = handle.upgrade().unwrap();
            assert_eq!(handle.tree_name(), finspect::DEFAULT_TREE_NAME);
            match handle.as_ref() {
                InspectHandle::Tree { name: None, .. } => saw_tree = true,
                InspectHandle::Escrow { name: None, .. } => saw_escrow = true,
                other => panic!("unexpected retained handle: {other:?}"),
            }
        }
        assert!(saw_tree && saw_escrow);

        // Unnamed handles are dropped when only other named trees are statically allowed.
        let other_only_allowlist = allowlist_for_o_k(&["o/k:[name=other]root:a"]);
        let container = iac
            .create_unpopulated(
                &O_K_IDENTITY,
                other_only_allowlist,
                &None::<&[fdiagnostics::Selector]>,
            )
            .unwrap();
        assert_eq!(retained_tree_names(&container), vec!["other"]);
    }

    #[fuchsia::test]
    fn static_allowlist_with_all_fallback_retains_unlisted_trees() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let mut iac = InspectArtifactsContainer::default();
        push_tree(&mut iac, Some("a"));
        push_tree(&mut iac, Some("unlisted"));
        push_tree(&mut iac, None);
        push_escrow(&mut iac, Some("unlisted_escrow"));

        let allowlist = allowlist_for_o_k(&["o/k:[name=a]root:x", "o/k:[...]root:y"]);
        let container = iac
            .create_unpopulated(&O_K_IDENTITY, allowlist, &None::<&[fdiagnostics::Selector]>)
            .unwrap();
        assert_eq!(
            retained_tree_names(&container),
            vec!["a", finspect::DEFAULT_TREE_NAME, "unlisted", "unlisted_escrow"]
        );
    }

    #[fuchsia::test]
    fn static_allowlist_combined_with_dynamic_selectors() {
        let _executor = fuchsia_async::LocalExecutor::default();

        let mut iac = InspectArtifactsContainer::default();
        push_tree(&mut iac, Some("a"));
        push_tree(&mut iac, Some("b"));
        push_tree(&mut iac, Some("c"));
        push_tree(&mut iac, None);

        let allowlist = allowlist_for_o_k(&["o/k:[name=a]root:x", "o/k:[name=b]root:y"]);
        let dynamic_selectors = Some(vec![
            selectors::parse_selector::<selectors::VerboseError>("o/k:[name=b, name=c]root:z")
                .unwrap(),
        ]);
        let container =
            iac.create_unpopulated(&O_K_IDENTITY, allowlist, &dynamic_selectors).unwrap();
        assert_eq!(retained_tree_names(&container), vec!["b"]);
        assert!(container.dynamic_matcher.is_some());

        // When static allowlist and dynamic selectors permit disjoint tree names, all handles are
        // dropped and `dynamic_matcher` is skipped.
        let disjoint_allowlist = allowlist_for_o_k(&["o/k:[name=a]root:x"]);
        let disjoint_dynamic = Some(vec![
            selectors::parse_selector::<selectors::VerboseError>("o/k:[name=c]root:z").unwrap(),
        ]);
        let empty_container =
            iac.create_unpopulated(&O_K_IDENTITY, disjoint_allowlist, &disjoint_dynamic).unwrap();
        assert!(empty_container.inspect_handles.is_empty());
        assert!(empty_container.dynamic_matcher.is_none());
    }
}
