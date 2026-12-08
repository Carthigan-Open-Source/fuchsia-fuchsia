// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::accessor::PerformanceConfig;
use crate::diagnostics::{BatchIteratorConnectionStats, TRACE_CATEGORY};
use crate::inspect::container::{
    PopulatedInspectDataContainer, ReadSnapshot, SnapshotData, UnpopulatedInspectDataContainer,
};
use crate::pipeline::{ComponentAllowlist, PrivacyExplicitOption};
use diagnostics_data::{self as schema, Data, Inspect, InspectDataBuilder, InspectHandleName};
use diagnostics_hierarchy::{DiagnosticsHierarchy, HierarchyMatcher};
use fidl_fuchsia_diagnostics::Selector;
use fidl_fuchsia_inspect::DEFAULT_TREE_NAME;
use fuchsia_inspect::reader::PartialNodeHierarchy;
use fuchsia_trace as ftrace;
use futures::prelude::*;
use log::error;
use selectors::SelectorExt;
use std::sync::Arc;

/// Packet containing a node hierarchy and all the metadata needed to
/// populate a diagnostics schema for that node hierarchy.
#[derive(Debug)]
pub struct NodeHierarchyData {
    // Name of the file that created this snapshot.
    name: Option<InspectHandleName>,
    // Timestamp at which this snapshot resolved or failed.
    timestamp: zx::BootInstant,
    // Errors encountered when processing this snapshot.
    errors: Vec<schema::InspectError>,
    // Optional DiagnosticsHierarchy of the inspect hierarchy, in case reading fails
    // and we have errors to share with client.
    hierarchy: Option<DiagnosticsHierarchy>,
    // Whether or not this data comes from an escrowed VMO.
    escrowed: bool,
}

impl From<SnapshotData> for NodeHierarchyData {
    fn from(data: SnapshotData) -> NodeHierarchyData {
        match data.snapshot {
            Some(snapshot) => match convert_snapshot_to_node_hierarchy(snapshot) {
                Ok(node_hierarchy) => {
                    let errors = data
                        .errors
                        .into_iter()
                        .chain(node_hierarchy.error_iter().filter_map(|(key, mv)| {
                            mv.map(|mv| schema::InspectError {
                                message: format!(
                                    "Lazy value {} could not be loaded: {:?}",
                                    key.join("/"),
                                    mv.reason
                                ),
                            })
                        }))
                        .collect();
                    NodeHierarchyData {
                        name: data.name,
                        timestamp: data.timestamp,
                        errors,
                        hierarchy: Some(node_hierarchy),
                        escrowed: data.escrowed,
                    }
                }
                Err(e) => NodeHierarchyData {
                    name: data.name,
                    timestamp: data.timestamp,
                    errors: vec![schema::InspectError { message: format!("{e:?}") }],
                    hierarchy: None,
                    escrowed: data.escrowed,
                },
            },
            None => NodeHierarchyData {
                name: data.name,
                timestamp: data.timestamp,
                errors: data.errors,
                hierarchy: None,
                escrowed: data.escrowed,
            },
        }
    }
}

/// ReaderServer holds the state and data needed to serve Inspect data
/// reading requests for a single client.
pub struct ReaderServer {
    /// Selectors provided by the client which define what inspect data is returned by read
    /// requests. A none type implies that all available data should be returned.
    selectors: Option<Vec<Selector>>,
}

fn convert_snapshot_to_node_hierarchy(
    snapshot: ReadSnapshot,
) -> Result<DiagnosticsHierarchy, fuchsia_inspect::reader::ReaderError> {
    match snapshot {
        ReadSnapshot::Single(snapshot) => Ok(PartialNodeHierarchy::try_from(snapshot)?.into()),
        ReadSnapshot::Tree(snapshot_tree) => snapshot_tree.try_into(),
    }
}

impl ReaderServer {
    /// Create a stream of filtered inspect data, ready to serve.
    pub fn stream(
        unpopulated_diagnostics_sources: Vec<UnpopulatedInspectDataContainer>,
        performance_configuration: PerformanceConfig,
        selectors: Option<Vec<Selector>>,
        stats: Arc<BatchIteratorConnectionStats>,
        parent_trace_id: ftrace::Id,
    ) -> impl Stream<Item = Data<Inspect>> + Send + 'static {
        let server = Arc::new(Self { selectors });

        let batch_timeout = performance_configuration.batch_timeout_sec;
        let maximum_concurrent_snapshots_per_reader =
            performance_configuration.maximum_concurrent_snapshots_per_reader;

        futures::stream::iter(unpopulated_diagnostics_sources)
            .map(move |unpopulated| {
                let global_stats = Arc::clone(stats.global_stats());
                unpopulated.populate(batch_timeout, global_stats, parent_trace_id).boxed()
            })
            // snapshot a small number of components concurrently so that a component that
            // times out doesn't block the components after it
            .flatten_unordered(maximum_concurrent_snapshots_per_reader as usize)
            // filter each component's inspect
            .filter_map(move |populated| {
                let server_clone = Arc::clone(&server);
                async move { server_clone.filter_snapshot(populated, parent_trace_id) }
            })
    }

    fn filter_single_components_snapshot(
        snapshot_data: SnapshotData,
        static_allowlist: ComponentAllowlist,
        client_matcher: Option<HierarchyMatcher>,
        moniker: &str,
        parent_trace_id: ftrace::Id,
    ) -> Option<NodeHierarchyData> {
        let filename = snapshot_data.name.clone();
        let node_hierarchy_data = {
            let unfiltered_node_hierarchy_data: NodeHierarchyData = {
                let trace_id = ftrace::Id::new();
                let _trace_guard = ftrace::async_enter!(
                    trace_id,
                    TRACE_CATEGORY,
                    c"SnapshotData -> NodeHierarchyData",
                    // An async duration cannot have multiple concurrent child async durations
                    // so we include the nonce as metadata to manually determine relationship.
                    "parent_trace_id" => u64::from(parent_trace_id),
                    "trace_id" => u64::from(trace_id),
                    "moniker" => moniker,
                    "filename" => filename
                            .as_ref()
                            .and_then(InspectHandleName::as_filename)
                            .unwrap_or(""),
                    "name" => filename
                            .as_ref()
                            .and_then(InspectHandleName::as_name)
                            .unwrap_or("")
                );
                NodeHierarchyData::from(snapshot_data)
            };

            let handle_name = unfiltered_node_hierarchy_data
                .name
                .as_ref()
                .map(|name| name.as_ref())
                .unwrap_or(DEFAULT_TREE_NAME);
            match static_allowlist.matcher(handle_name) {
                PrivacyExplicitOption::Found(matcher) => {
                    let Some(node_hierarchy) = unfiltered_node_hierarchy_data.hierarchy else {
                        return Some(unfiltered_node_hierarchy_data);
                    };
                    let trace_id = ftrace::Id::new();
                    let _trace_guard = ftrace::async_enter!(
                        trace_id,
                        TRACE_CATEGORY,
                        c"ReaderServer::filter_single_components_snapshot.filter_hierarchy",
                        // An async duration cannot have multiple concurrent child async durations
                        // so we include the nonce as metadata to manually determine relationship.
                        "parent_trace_id" => u64::from(parent_trace_id),
                        "trace_id" => u64::from(trace_id),
                        "moniker" => moniker,
                        "filename"  => unfiltered_node_hierarchy_data
                                .name
                                .as_ref()
                                .and_then(InspectHandleName::as_filename)
                                .unwrap_or(""),
                        "name" => unfiltered_node_hierarchy_data
                                .name
                                .as_ref()
                                .and_then(InspectHandleName::as_name)
                                .unwrap_or(""),
                        "selector_type" => "static"
                    );
                    let filtered_hierarchy =
                        diagnostics_hierarchy::filter_hierarchy(node_hierarchy, matcher)?;
                    NodeHierarchyData {
                        name: unfiltered_node_hierarchy_data.name,
                        timestamp: unfiltered_node_hierarchy_data.timestamp,
                        errors: unfiltered_node_hierarchy_data.errors,
                        hierarchy: Some(filtered_hierarchy),
                        escrowed: unfiltered_node_hierarchy_data.escrowed,
                    }
                }
                PrivacyExplicitOption::NotFound => return None,
                PrivacyExplicitOption::FilteringDisabled => unfiltered_node_hierarchy_data,
            }
        };

        let Some(dynamic_matcher) = client_matcher else {
            // If matcher is present, and there was an HierarchyMatcher,
            // then this means the client provided their own selectors, and a subset of
            // them matched this component. So we need to filter each of the snapshots from
            // this component with the dynamically provided components.
            return Some(node_hierarchy_data);
        };
        let Some(node_hierarchy) = node_hierarchy_data.hierarchy else {
            return Some(node_hierarchy_data);
        };

        let trace_id = ftrace::Id::new();
        let _trace_guard = ftrace::async_enter!(
            trace_id,
            TRACE_CATEGORY,
            c"ReaderServer::filter_single_components_snapshot.filter_hierarchy",
            // An async duration cannot have multiple concurrent child async durations
            // so we include the nonce as metadata to manually determine relationship.
            "parent_trace_id" => u64::from(parent_trace_id),
            "trace_id" => u64::from(trace_id),
            "moniker" => moniker,
            "filename" => {
                node_hierarchy_data
                    .name
                    .as_ref()
                    .and_then(InspectHandleName::as_filename)
                    .unwrap_or("")
            },
            "name" => {
                node_hierarchy_data
                    .name
                    .as_ref()
                    .and_then(InspectHandleName::as_name)
                    .unwrap_or("")
            },
            "selector_type" => "client"
        );
        diagnostics_hierarchy::filter_hierarchy(node_hierarchy, &dynamic_matcher).map(
            |filtered_hierarchy| NodeHierarchyData {
                name: node_hierarchy_data.name,
                timestamp: node_hierarchy_data.timestamp,
                errors: node_hierarchy_data.errors,
                hierarchy: Some(filtered_hierarchy),
                escrowed: node_hierarchy_data.escrowed,
            },
        )
    }

    /// Takes a PopulatedInspectDataContainer and converts all non-error
    /// results into in-memory node hierarchies. The hierarchies are filtered
    /// such that the only diagnostics properties they contain are those
    /// configured by the static and client-provided selectors.
    ///
    // TODO(https://fxbug.dev/42122598): Error entries should still be included, but with a custom hierarchy
    //             that makes it clear to clients that snapshotting failed.
    fn filter_snapshot(
        &self,
        pumped_inspect_data: PopulatedInspectDataContainer,
        parent_trace_id: ftrace::Id,
    ) -> Option<Data<Inspect>> {
        // Since a single PopulatedInspectDataContainer shares a moniker for all pieces of data it
        // contains, we can store the result of component selector filtering to avoid reapplying
        // the selectors.
        let mut client_selectors: Option<HierarchyMatcher> = None;

        // We iterate the vector of pumped inspect data packets, consuming each inspect vmo
        // and filtering it using the provided selector regular expressions. Each filtered
        // inspect hierarchy is then added to an accumulator as a HierarchyData to be converted
        // into a JSON string and returned.
        if let Some(configured_selectors) = &self.selectors {
            client_selectors = {
                let matching_selectors = pumped_inspect_data
                    .identity
                    .moniker
                    .match_against_selectors(configured_selectors.as_slice())
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_or_else(|err| {
                        error!(
                            moniker:? = pumped_inspect_data.identity.moniker, err:?;
                            "Failed to evaluate client selectors",
                        );
                        Vec::new()
                    });

                if matching_selectors.is_empty() {
                    None
                } else {
                    match matching_selectors.try_into() {
                        Ok(hierarchy_matcher) => Some(hierarchy_matcher),
                        Err(e) => {
                            error!(e:?; "Failed to create hierarchy matcher");
                            None
                        }
                    }
                }
            };

            // If there were configured matchers and none of them matched
            // this component, then we should return early since there is no data to
            // extract.
            client_selectors.as_ref()?;
        }

        let identity = Arc::clone(&pumped_inspect_data.identity);

        let hierarchy_data = ReaderServer::filter_single_components_snapshot(
            pumped_inspect_data.snapshot,
            pumped_inspect_data.component_allowlist,
            client_selectors,
            identity.to_string().as_str(),
            parent_trace_id,
        )?;
        let mut builder = InspectDataBuilder::new(
            pumped_inspect_data.identity.moniker.clone(),
            identity.url.clone(),
            hierarchy_data.timestamp,
        );
        if let Some(hierarchy) = hierarchy_data.hierarchy {
            builder = builder.with_hierarchy(hierarchy);
        }
        if let Some(name) = hierarchy_data.name {
            builder = builder.with_name(name);
        }
        if !hierarchy_data.errors.is_empty() {
            builder = builder.with_errors(hierarchy_data.errors);
        }
        Some(builder.escrowed(hierarchy_data.escrowed).build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::AccessorStats;
    use crate::identity::ComponentIdentity;
    use crate::inspect::container::InspectHandle;
    use crate::inspect::repository::InspectRepository;
    use crate::inspect::testing::{
        TEST_URL, VerifyMode, inspector_for_reader_test,
        read_snapshot_verify_batch_count_and_batch_size, verify_reader, verify_reader_with_mode,
    };
    use crate::pipeline::Pipeline;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_inspect::{TreeMarker, TreeProxy, TreeRequestStream};
    use fuchsia_async as fasync;
    use fuchsia_inspect::{Inspector, InspectorConfig};
    use inspect_runtime::{TreeServerSendPreference, service};
    use moniker::ExtendedMoniker;
    use std::collections::HashMap;
    use test_case::test_case;
    use zx::Peered;

    #[fuchsia::test]
    async fn read_server_formatting_tree_inspect_sink() {
        let inspector = inspector_for_reader_test();
        let scope = fasync::Scope::new();
        let tree_client =
            service::spawn_tree_server(inspector, TreeServerSendPreference::default(), &scope);
        verify_reader(tree_client).await;
    }

    #[fuchsia::test]
    async fn reader_server_reports_errors() {
        // This inspector doesn't contain valid inspect data.
        let vmo = zx::Vmo::create(4096).unwrap();
        let inspector = Inspector::new(InspectorConfig::default().vmo(vmo));
        let scope = fasync::Scope::new();
        let tree_client =
            service::spawn_tree_server(inspector, TreeServerSendPreference::default(), &scope);
        let (done0, done1) = zx::Channel::create();
        // Run the actual test in a separate thread so that it does not block on FS operations.
        // Use signalling on a zx::Channel to indicate that the test is done.
        std::thread::spawn(move || {
            let done = done1;
            let mut executor = fasync::LocalExecutor::default();
            executor.run_singlethreaded(async {
                verify_reader_with_mode(tree_client, VerifyMode::ExpectComponentFailure).await;
                done.signal_peer(zx::Signals::NONE, zx::Signals::USER_0).expect("signalling peer");
            });
        });

        fasync::OnSignals::new(&done0, zx::Signals::USER_0).await.unwrap();
    }

    const CONCURRENCY_TEST_BATCH_TIMEOUT_SECONDS: i64 = 10;

    /// State that must be kept alive while a `ReaderServer` stream built by
    /// `reader_server_with_hanging_component` is polled.
    struct ConcurrencyTestHarness {
        _scope: fasync::Scope,
        _pipeline: Arc<Pipeline>,
        _inspect_repo: Arc<InspectRepository>,
        _hanging_tree_requests: TreeRequestStream,
        _accessor_stats: Arc<AccessorStats>,
        inspector: Inspector,
        stream: std::pin::Pin<Box<dyn Stream<Item = Data<Inspect>> + Send>>,
    }

    /// Builds a `ReaderServer` stream over a component whose `fuchsia.inspect.Tree` never
    /// responds, followed by two healthy components.
    fn reader_server_with_hanging_component(
        maximum_concurrent_snapshots_per_reader: u64,
    ) -> ConcurrencyTestHarness {
        let scope = fasync::Scope::new();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], fasync::Scope::new()));

        // Requests on this stream are never served, so reading this tree hangs.
        let (hanging_proxy, hanging_tree_requests) = create_proxy_and_stream::<TreeMarker>();
        let components = [
            ("a_hanging", hanging_proxy),
            (
                "b_healthy",
                service::spawn_tree_server(
                    inspector_for_reader_test(),
                    TreeServerSendPreference::default(),
                    &scope,
                )
                .into_proxy(),
            ),
            (
                "c_healthy",
                service::spawn_tree_server(
                    inspector_for_reader_test(),
                    TreeServerSendPreference::default(),
                    &scope,
                )
                .into_proxy(),
            ),
        ];
        for (name, proxy) in components {
            let moniker = ExtendedMoniker::parse_str(name).unwrap();
            let identity = Arc::new(ComponentIdentity::new(moniker, TEST_URL));
            inspect_repo.add_inspect_handle(identity, InspectHandle::tree(proxy, None::<&str>));
        }

        // The repository doesn't guarantee an order, so put the hanging component first.
        let mut sources =
            inspect_repo.fetch_inspect_data(&None, pipeline.static_hierarchy_allowlist());
        sources.sort_by_key(|source| source.identity.moniker.to_string());

        let inspector = Inspector::default();
        let accessor_stats = Arc::new(AccessorStats::new(
            inspector.root().create_child("test_archive_accessor_node"),
        ));
        let stats = Arc::new(accessor_stats.new_inspect_batch_iterator());

        let stream = ReaderServer::stream(
            sources,
            PerformanceConfig {
                batch_timeout_sec: CONCURRENCY_TEST_BATCH_TIMEOUT_SECONDS,
                aggregated_content_limit_bytes: None,
                maximum_concurrent_snapshots_per_reader,
            },
            None,
            stats,
            ftrace::Id::new(),
        )
        .boxed();

        ConcurrencyTestHarness {
            _scope: scope,
            _pipeline: pipeline,
            _inspect_repo: inspect_repo,
            _hanging_tree_requests: hanging_tree_requests,
            _accessor_stats: accessor_stats,
            inspector,
            stream,
        }
    }

    async fn poll_next_moniker(
        stream: &mut std::pin::Pin<Box<dyn Stream<Item = Data<Inspect>> + Send>>,
    ) -> std::task::Poll<Option<String>> {
        fasync::TestExecutor::poll_until_stalled(stream.next())
            .await
            .map(|data| data.map(|data| data.moniker.to_string()))
    }

    fn moniker_string(name: &str) -> String {
        ExtendedMoniker::parse_str(name).unwrap().to_string()
    }

    async fn advance_past_batch_timeout() {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::after(
            zx::MonotonicDuration::from_seconds(CONCURRENCY_TEST_BATCH_TIMEOUT_SECONDS),
        ))
        .await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn reader_server_snapshots_components_concurrently() {
        let mut harness = reader_server_with_hanging_component(4);

        // The healthy components are returned without waiting for the hanging one.
        let mut healthy = vec![];
        for _ in 0..2 {
            match poll_next_moniker(&mut harness.stream).await {
                std::task::Poll::Ready(Some(moniker)) => healthy.push(moniker),
                other => panic!("expected a healthy component, got {other:?}"),
            }
        }
        healthy.sort();
        assert_eq!(healthy, vec![moniker_string("b_healthy"), moniker_string("c_healthy")]);
        assert!(poll_next_moniker(&mut harness.stream).await.is_pending());
        assert_data_tree!(harness.inspector, root: {
            test_archive_accessor_node: contains {
                inspect: contains {
                    component_timeouts_count: 0u64,
                },
            },
        });

        // The hanging component is returned once it times out.
        advance_past_batch_timeout().await;
        assert_eq!(
            poll_next_moniker(&mut harness.stream).await,
            std::task::Poll::Ready(Some(moniker_string("a_hanging")))
        );
        assert_eq!(poll_next_moniker(&mut harness.stream).await, std::task::Poll::Ready(None));
        assert_data_tree!(harness.inspector, root: {
            test_archive_accessor_node: contains {
                inspect: contains {
                    component_timeouts_count: 1u64,
                },
            },
        });
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn reader_server_respects_concurrency_limit() {
        let mut harness = reader_server_with_hanging_component(1);

        // Only one component is snapshotted at a time, so the hanging component blocks the rest.
        assert!(poll_next_moniker(&mut harness.stream).await.is_pending());

        advance_past_batch_timeout().await;
        let mut monikers = vec![];
        loop {
            match poll_next_moniker(&mut harness.stream).await {
                std::task::Poll::Ready(Some(moniker)) => monikers.push(moniker),
                std::task::Poll::Ready(None) => break,
                std::task::Poll::Pending => panic!("stream should not stall after the timeout"),
            }
        }
        assert_eq!(
            monikers,
            vec![
                moniker_string("a_hanging"),
                moniker_string("b_healthy"),
                moniker_string("c_healthy")
            ]
        );
        assert_data_tree!(harness.inspector, root: {
            test_archive_accessor_node: contains {
                inspect: contains {
                    component_timeouts_count: 1u64,
                },
            },
        });
    }

    #[test_case(vec![63, 65], vec![64, 64] ; "merge_errorful_component_into_next_batch")]
    #[test_case(vec![64, 65, 64, 64], vec![64, 64, 64, 64, 1] ; "errorful_component_doesnt_halt_iteration")]
    #[test_case(vec![65], vec![64, 1] ; "component_with_more_than_max_batch_size_is_split_in_two")]
    #[test_case(vec![1usize; 64], vec![64] ; "sixty_four_vmos_packed_into_one_batch")]
    #[test_case(vec![64, 63, 1], vec![64, 64] ; "max_batch_intact_two_batches_merged")]
    #[test_case(vec![33, 33, 33], vec![64, 35] ; "three_directories_two_batches")]
    #[fuchsia::test]
    async fn stress_test_diagnostics_repository(
        component_handle_counts: Vec<usize>,
        expected_batch_results: Vec<usize>,
    ) {
        let component_name_handle_counts: Vec<(String, usize)> = component_handle_counts
            .into_iter()
            .enumerate()
            .map(|(index, handle_count)| (format!("diagnostics_{index}"), handle_count))
            .collect();

        let inspector = inspector_for_reader_test();

        let mut clients = HashMap::<String, Vec<TreeProxy>>::new();
        let scope = fasync::Scope::new();
        for (component_name, handle_count) in component_name_handle_counts.clone() {
            for _ in 0..handle_count {
                let inspector_dup = Inspector::new(
                    InspectorConfig::default()
                        .vmo(inspector.duplicate_vmo().expect("failed to duplicate vmo")),
                );
                let client = service::spawn_tree_server(
                    inspector_dup,
                    TreeServerSendPreference::default(),
                    &scope,
                );
                clients.entry(component_name.clone()).or_default().push(client.into_proxy());
            }
        }

        let pipeline = Arc::new(Pipeline::for_test(None));
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], fasync::Scope::new()));

        for (component, handles) in clients {
            let moniker = ExtendedMoniker::parse_str(&component).unwrap();
            let identity = Arc::new(ComponentIdentity::new(moniker, TEST_URL));
            for (i, handle) in handles.into_iter().enumerate() {
                inspect_repo.add_inspect_handle(
                    Arc::clone(&identity),
                    InspectHandle::tree(handle, Some(format!("tree_{i}"))),
                );
            }
        }

        let inspector = Inspector::default();
        let root = inspector.root();
        let test_archive_accessor_node = root.create_child("test_archive_accessor_node");

        let test_accessor_stats = Arc::new(AccessorStats::new(test_archive_accessor_node));
        let test_batch_iterator_stats1 = Arc::new(test_accessor_stats.new_inspect_batch_iterator());

        let _result_json = read_snapshot_verify_batch_count_and_batch_size(
            Arc::clone(&inspect_repo),
            Arc::clone(&pipeline),
            expected_batch_results,
            test_batch_iterator_stats1,
        )
        .await;
    }
}
