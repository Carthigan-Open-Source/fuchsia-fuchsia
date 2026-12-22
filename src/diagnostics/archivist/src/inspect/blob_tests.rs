// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::accessor::PerformanceConfig;
use crate::diagnostics::AccessorStats;
use crate::identity::ComponentIdentity;
use crate::inspect::container::{InspectHandle, ReadSnapshot, UnpopulatedInspectDataContainer};
use crate::inspect::reader::stream_filtered_inspect_data;
use crate::inspect::repository::InspectRepository;
use crate::inspect::testing::{BATCH_RETRIEVAL_TIMEOUT_SECONDS, TEST_URL};
use crate::pipeline::{Pipeline, StaticHierarchyAllowlist};
use diagnostics_assertions::assert_data_tree;
use diagnostics_data::{Data, Inspect, InspectHandleName};
use fidl::endpoints::{create_proxy, create_proxy_and_stream};
use fidl_fuchsia_inspect::{TreeMarker, TreeProxy, TreeRequest, TreeRequestStream};
use fuchsia_async as fasync;
use fuchsia_inspect::Inspector;
use fuchsia_trace as ftrace;
use futures::{FutureExt, StreamExt};
use inspect_runtime::{TreeServerSendPreference, service};
use moniker::ExtendedMoniker;
use selectors::VerboseError;
use std::sync::Arc;

/// Builds a test `Inspector` containing two `BlobProperty` entries (`selected_blob` and
/// `unselected_blob`) alongside a regular integer property (`val`) so tests can verify both
/// blob expansion into `Property::Bytes` and preservation of standard properties.
fn create_blob_test_inspector() -> Inspector {
    let inspector = Inspector::default();
    inspector.root().record_blob_property("selected_blob", 4, |blob| {
        blob.atomic_write(|rw| rw.write_at(0, b"\x01\x02\x03\x04").unwrap()).unwrap();
    });
    inspector.root().record_blob_property("unselected_blob", 4, |blob| {
        blob.atomic_write(|rw| rw.write_at(0, b"\x05\x06\x07\x08").unwrap()).unwrap();
    });
    inspector.root().record_int("val", 42);
    inspector
}

/// Builds a test `Inspector` with `BlobProperty` entries across the root VMO and nested lazy child
/// VMOs so tests can exercise recursive `OpenChild` wrapping and lazy-child blob pre-filtering:
///
/// ```text
/// root
/// ├── root_blob (BlobProperty, link: "root_blob-0")
/// └── lazy_child (lazy child VMO)
///     ├── lazy_selected_blob (BlobProperty, link: "lazy_selected_blob-0")
///     ├── lazy_unselected_blob (BlobProperty, link: "lazy_unselected_blob-1")
///     ├── lazy_val: 7
///     └── nested_lazy (lazy child VMO)
///         └── nested_blob (BlobProperty, link: "nested_blob-0")
/// ```
fn create_lazy_child_blob_test_inspector() -> Inspector {
    let inspector = Inspector::default();
    inspector.root().record_blob_property("root_blob", 4, |blob| {
        blob.atomic_write(|rw| rw.write_at(0, b"\x01\x02\x03\x04").unwrap()).unwrap();
    });
    inspector.root().record_lazy_child("lazy_child", || {
        async move {
            let lazy = Inspector::default();
            lazy.root().record_blob_property("lazy_selected_blob", 4, |blob| {
                blob.atomic_write(|rw| rw.write_at(0, b"\x05\x06\x07\x08").unwrap()).unwrap();
            });
            lazy.root().record_blob_property("lazy_unselected_blob", 4, |blob| {
                blob.atomic_write(|rw| rw.write_at(0, b"\x09\x0a\x0b\x0c").unwrap()).unwrap();
            });
            lazy.root().record_int("lazy_val", 7);
            lazy.root().record_lazy_child("nested_lazy", || {
                async move {
                    let nested = Inspector::default();
                    nested.root().record_blob_property("nested_blob", 4, |blob| {
                        blob.atomic_write(|rw| rw.write_at(0, b"\x0d\x0e\x0f\x10").unwrap())
                            .unwrap();
                    });
                    Ok(nested)
                }
                .boxed()
            });
            Ok(lazy)
        }
        .boxed()
    });
    inspector
}

/// Spawns a task on `scope` that forwards `TreeRequest`s from `outer_requests` to `inner_proxy`,
/// recursively wrapping `OpenChild` streams and handling two-way calls concurrently so lazy-child
/// `OpenBlobChild` calls are recorded and a slow request cannot block the request loop.
fn spawn_recording_tree_proxy(
    inner_proxy: TreeProxy,
    mut outer_requests: TreeRequestStream,
    opened_blobs: Arc<fuchsia_sync::Mutex<Vec<String>>>,
    scope: &fasync::ScopeHandle,
) {
    let task_scope = scope.clone();
    scope.spawn(async move {
        while let Some(Ok(request)) = outer_requests.next().await {
            match request {
                TreeRequest::GetContent { responder } => {
                    let inner_proxy = inner_proxy.clone();
                    task_scope.spawn(async move {
                        if let Ok(content) = inner_proxy.get_content().await {
                            let _ = responder.send(content);
                        }
                    });
                }
                TreeRequest::ListChildNames { tree_iterator, control_handle: _ } => {
                    let _ = inner_proxy.list_child_names(tree_iterator);
                }
                TreeRequest::OpenChild { child_name, tree, control_handle: _ } => {
                    let (child_proxy, child_server) = create_proxy::<TreeMarker>();
                    if inner_proxy.open_child(&child_name, child_server).is_ok() {
                        spawn_recording_tree_proxy(
                            child_proxy,
                            tree.into_stream(),
                            Arc::clone(&opened_blobs),
                            &task_scope,
                        );
                    }
                }
                TreeRequest::ListBlobChildNames { tree_iterator, control_handle: _ } => {
                    let _ = inner_proxy.list_blob_child_names(tree_iterator);
                }
                TreeRequest::OpenBlobChild { child_name, responder } => {
                    opened_blobs.lock().push(child_name.clone());
                    let inner_proxy = inner_proxy.clone();
                    task_scope.spawn(async move {
                        if let Ok(result) = inner_proxy.open_blob_child(&child_name).await {
                            let _ = responder.send(result);
                        }
                    });
                }
                TreeRequest::_UnknownMethod { .. } => {}
            }
        }
    });
}

/// Spawns a real `fuchsia.inspect.Tree` server for `inspector` on `scope` fronted by an
/// intercepting `TreeProxy` that forwards all `TreeRequest`s (including recursively wrapping
/// `OpenChild` streams) while recording every `child_name` passed to `OpenBlobChild`.
///
/// Recording `OpenBlobChild` at the FIDL boundary lets tests distinguish pre-fetch filtering
/// via `BlobFilter` from post-snapshot filtering in `inspect::reader`.
fn spawn_recording_tree_server(
    inspector: Inspector,
    scope: &fasync::Scope,
) -> (TreeProxy, Arc<fuchsia_sync::Mutex<Vec<String>>>) {
    let inner_proxy =
        service::spawn_tree_server(inspector, TreeServerSendPreference::default(), scope)
            .into_proxy();
    let (outer_proxy, outer_requests) = create_proxy_and_stream::<TreeMarker>();
    let opened_blobs = Arc::new(fuchsia_sync::Mutex::new(Vec::new()));
    spawn_recording_tree_proxy(inner_proxy, outer_requests, Arc::clone(&opened_blobs), scope);
    (outer_proxy, opened_blobs)
}

/// Registers `tree_proxy` (with optional `tree_name`) under `./test_component` in a fresh
/// `InspectRepository` backed by a test `Pipeline` configured with `static_selector`, then streams
/// and collects the resulting `Data<Inspect>` records via [`stream_filtered_inspect_data`] using
/// `client_selector`.
async fn collect_reader_inspect_data(
    tree_proxy: TreeProxy,
    tree_name: Option<&str>,
    static_selector: Option<&str>,
    client_selector: Option<&str>,
) -> Vec<Data<Inspect>> {
    let static_selectors =
        static_selector.map(|s| vec![selectors::parse_selector::<VerboseError>(s).unwrap()]);
    let client_selectors =
        client_selector.map(|s| vec![selectors::parse_selector::<VerboseError>(s).unwrap()]);

    let pipeline = Arc::new(Pipeline::for_test(static_selectors));
    let inspect_repo =
        Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], fasync::Scope::new()));
    let moniker = ExtendedMoniker::parse_str("./test_component").unwrap();
    let identity = Arc::new(ComponentIdentity::new(moniker, TEST_URL));
    inspect_repo.add_inspect_handle(identity, InspectHandle::tree(tree_proxy, tree_name));

    let sources =
        inspect_repo.fetch_inspect_data(&client_selectors, pipeline.static_hierarchy_allowlist());
    let stats_inspector = Inspector::default();
    let accessor_stats = Arc::new(AccessorStats::new(
        stats_inspector.root().create_child("test_archive_accessor_node"),
    ));
    let stats = Arc::new(accessor_stats.new_inspect_batch_iterator());

    stream_filtered_inspect_data(
        sources,
        PerformanceConfig {
            batch_timeout_sec: BATCH_RETRIEVAL_TIMEOUT_SECONDS,
            aggregated_content_limit_bytes: None,
            maximum_concurrent_snapshots_per_reader: 4,
        },
        stats,
        ftrace::Id::new(),
    )
    .collect()
    .await
}

/// Runs an end-to-end [`stream_filtered_inspect_data`] read against `inspector` registered with
/// `tree_name` and returns `(results, opened_blobs)` with `opened_blobs` sorted alphabetically for
/// deterministic assertions.
async fn run_blob_filter_case_for_inspector(
    inspector: Inspector,
    tree_name: Option<&str>,
    static_selector: Option<&str>,
    client_selector: Option<&str>,
) -> (Vec<Data<Inspect>>, Vec<String>) {
    let scope = fasync::Scope::new();
    let (tree_proxy, opened_blobs) = spawn_recording_tree_server(inspector, &scope);
    let results =
        collect_reader_inspect_data(tree_proxy, tree_name, static_selector, client_selector).await;

    let mut recorded_opens = opened_blobs.lock().clone();
    recorded_opens.sort();
    (results, recorded_opens)
}

/// Runs an end-to-end [`stream_filtered_inspect_data`] read against the standard two-blob test
/// fixture registered with `tree_name` and returns `(results, opened_blobs)` with `opened_blobs`
/// sorted alphabetically for deterministic assertions.
async fn run_blob_filter_case_with_tree_name(
    tree_name: Option<&str>,
    static_selector: Option<&str>,
    client_selector: Option<&str>,
) -> (Vec<Data<Inspect>>, Vec<String>) {
    run_blob_filter_case_for_inspector(
        create_blob_test_inspector(),
        tree_name,
        static_selector,
        client_selector,
    )
    .await
}

/// Runs an end-to-end [`stream_filtered_inspect_data`] read against the standard two-blob test
/// fixture on the default (`None`) tree name and returns `(results, opened_blobs)`.
async fn run_blob_filter_case(
    static_selector: Option<&str>,
    client_selector: Option<&str>,
) -> (Vec<Data<Inspect>>, Vec<String>) {
    run_blob_filter_case_with_tree_name(None, static_selector, client_selector).await
}

#[fuchsia::test]
async fn reader_expands_unfiltered_blob_properties() {
    let (results, opened_blobs) = run_blob_filter_case(None, None).await;
    assert_eq!(opened_blobs, vec!["selected_blob-0", "unselected_blob-1"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
        unselected_blob: vec![5u8, 6, 7, 8],
        val: 42i64,
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_by_static_allowlist() {
    let (results, opened_blobs) = run_blob_filter_case(Some("*:root:selected_blob"), None).await;
    assert_eq!(opened_blobs, vec!["selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_by_client_selector() {
    let (results, opened_blobs) = run_blob_filter_case(None, Some("*:root:selected_blob")).await;
    assert_eq!(opened_blobs, vec!["selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_by_narrower_client_selector() {
    let (results, opened_blobs) =
        run_blob_filter_case(Some("*:root"), Some("*:root:selected_blob")).await;
    assert_eq!(opened_blobs, vec!["selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_by_narrower_static_allowlist() {
    let (results, opened_blobs) =
        run_blob_filter_case(Some("*:root:selected_blob"), Some("*:root")).await;
    assert_eq!(opened_blobs, vec!["selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
    });
}

#[fuchsia::test]
async fn reader_skips_all_blobs_when_selecting_only_non_blob_property() {
    let (results, opened_blobs) = run_blob_filter_case(Some("*:root"), Some("*:root:val")).await;
    assert!(opened_blobs.is_empty());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        val: 42i64,
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_by_disjoint_allowlists() {
    let (results, opened_blobs) =
        run_blob_filter_case(Some("*:root:selected_blob"), Some("*:root:unselected_blob")).await;
    assert!(opened_blobs.is_empty());
    assert!(results.is_empty());
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_for_unlisted_tree_name() {
    // Static allowlist matches the component moniker only on a different tree name
    // (`PrivacyExplicitOption::NotFound`), so `InspectArtifactsContainer::create_unpopulated`
    // skips the default `root` tree handle before snapshotting and `OpenBlobChild` is never
    // called.
    let (results, opened_blobs) = run_blob_filter_case(Some("*:[name=other]root"), None).await;
    assert!(opened_blobs.is_empty());
    assert!(results.is_empty());
}

#[fuchsia::test]
async fn reader_expands_selected_blob_for_named_tree() {
    let (results, opened_blobs) = run_blob_filter_case_with_tree_name(
        Some("custom"),
        Some("*:[name=custom]root:selected_blob"),
        None,
    )
    .await;
    assert_eq!(opened_blobs, vec!["selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.name, InspectHandleName::name("custom"));
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        selected_blob: vec![1u8, 2, 3, 4],
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_when_named_tree_excluded_by_default_allowlist() {
    // Handle is registered with explicit name `"custom"`, while the static allowlist only permits
    // the default `"root"` tree (`*:root:selected_blob` -> `PrivacyExplicitOption::NotFound` for
    // `"custom"`), so `InspectArtifactsContainer::create_unpopulated` skips the handle before
    // snapshotting.
    let (results, opened_blobs) =
        run_blob_filter_case_with_tree_name(Some("custom"), Some("*:root:selected_blob"), None)
            .await;
    assert!(opened_blobs.is_empty());
    assert!(results.is_empty());
}

#[fuchsia::test]
async fn reader_skips_statically_excluded_tree_without_reading() {
    for (tree_name, static_selector) in
        [(None, "*:[name=other]root"), (Some("custom"), "*:root:selected_blob")]
    {
        let (tree_proxy, mut requests) = create_proxy_and_stream::<TreeMarker>();
        let results =
            collect_reader_inspect_data(tree_proxy, tree_name, Some(static_selector), None).await;
        assert!(results.is_empty());
        // `collect_reader_inspect_data` drops the repository and proxy when it finishes; if any
        // `TreeRequest` (such as `GetContent`) had been sent, `requests.next().await` would yield
        // it instead of `None`.
        assert!(requests.next().await.is_none());
    }
}

#[fuchsia::test]
async fn snapshot_data_denies_blobs_when_allowlist_returns_not_found() {
    // Directly construct an `UnpopulatedInspectDataContainer` bypassing `create_unpopulated` to
    // verify the defense-in-depth `BlobFilter::DenyAll` arm in `SnapshotData::new`.
    let scope = fasync::Scope::new();
    let (tree_proxy, opened_blobs) =
        spawn_recording_tree_server(create_blob_test_inspector(), &scope);
    let handle = Arc::new(InspectHandle::tree(tree_proxy, None::<&str>));

    let moniker = ExtendedMoniker::parse_str("./test_component").unwrap();
    let identity = Arc::new(ComponentIdentity::new(moniker.clone(), TEST_URL));
    let mut static_allowlist = StaticHierarchyAllowlist::new(Some(vec![
        selectors::parse_selector::<VerboseError>("*:[name=other]root").unwrap(),
    ]));
    static_allowlist.add_component(moniker.clone()).unwrap();
    let component_allowlist = static_allowlist.get(&moniker);

    let unpopulated = UnpopulatedInspectDataContainer {
        identity,
        inspect_handles: vec![Arc::downgrade(&handle)],
        component_allowlist,
        dynamic_matcher: None,
    };

    let stats_inspector = Inspector::default();
    let accessor_stats = Arc::new(AccessorStats::new(
        stats_inspector.root().create_child("test_archive_accessor_node"),
    ));
    let stats = accessor_stats.new_inspect_batch_iterator();

    let populated: Vec<_> = unpopulated
        .populate(
            BATCH_RETRIEVAL_TIMEOUT_SECONDS,
            Arc::clone(stats.global_stats()),
            ftrace::Id::new(),
        )
        .collect()
        .await;

    assert!(opened_blobs.lock().is_empty());
    assert_eq!(populated.len(), 1);
    assert!(populated[0].snapshot.errors.is_empty());
    match populated[0].snapshot.snapshot.as_ref() {
        Some(ReadSnapshot::Tree(hierarchy)) => {
            assert_data_tree!(hierarchy, root: {
                val: 42i64,
            });
        }
        other => panic!("expected ReadSnapshot::Tree, got {other:?}"),
    }
}

#[fuchsia::test]
async fn reader_expands_unfiltered_blob_properties_in_lazy_children() {
    let (results, opened_blobs) = run_blob_filter_case_for_inspector(
        create_lazy_child_blob_test_inspector(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(
        opened_blobs,
        vec!["lazy_selected_blob-0", "lazy_unselected_blob-1", "nested_blob-0", "root_blob-0"]
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        root_blob: vec![1u8, 2, 3, 4],
        lazy_child: {
            lazy_selected_blob: vec![5u8, 6, 7, 8],
            lazy_unselected_blob: vec![9u8, 10, 11, 12],
            lazy_val: 7i64,
            nested_lazy: {
                nested_blob: vec![13u8, 14, 15, 16],
            },
        },
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_in_lazy_child() {
    let (results, opened_blobs) = run_blob_filter_case_for_inspector(
        create_lazy_child_blob_test_inspector(),
        None,
        Some("*:root/lazy_child"),
        Some("*:root/lazy_child:lazy_selected_blob"),
    )
    .await;
    assert_eq!(opened_blobs, vec!["lazy_selected_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        lazy_child: {
            lazy_selected_blob: vec![5u8, 6, 7, 8],
        },
    });
}

#[fuchsia::test]
async fn reader_prefilters_blob_properties_in_nested_lazy_child() {
    let (results, opened_blobs) = run_blob_filter_case_for_inspector(
        create_lazy_child_blob_test_inspector(),
        None,
        Some("*:root/lazy_child"),
        Some("*:root/lazy_child/nested_lazy:nested_blob"),
    )
    .await;
    assert_eq!(opened_blobs, vec!["nested_blob-0"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        lazy_child: {
            nested_lazy: {
                nested_blob: vec![13u8, 14, 15, 16],
            },
        },
    });
}

#[fuchsia::test]
async fn reader_skips_lazy_child_blobs_when_selecting_only_non_blob_property() {
    let (results, opened_blobs) = run_blob_filter_case_for_inspector(
        create_lazy_child_blob_test_inspector(),
        None,
        Some("*:root"),
        Some("*:root/lazy_child:lazy_val"),
    )
    .await;
    assert!(opened_blobs.is_empty());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].metadata.errors, None);
    assert_data_tree!(results[0].payload.as_ref().unwrap(), root: {
        lazy_child: {
            lazy_val: 7i64,
        },
    });
}
