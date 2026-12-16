// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::reader::blob_children_reader::{BlobFilter, PendingBlob, fetch_pending_blobs};
use crate::reader::error::ReaderError;
use crate::reader::{
    DiagnosticsHierarchy, MissingValueReason, PartialNodeHierarchy, Property, ReadableTree,
    Snapshot,
};
use crate::{NumericProperty, UintProperty};
use fuchsia_async::{DurationExt, TimeoutExt};
use fuchsia_sync::Mutex;
use futures::prelude::*;
use futures::stream::FuturesUnordered;
use inspect_format::LinkNodeDisposition;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Ten minutes, an absurdly long time to try and read Inspect
///
/// Note: do not replace with Duration::MAX. It will overflow in the
/// implementation of `DurationExt::after_now` used for timeouts.
const MAX_READ_TIME: std::time::Duration = std::time::Duration::from_secs(60 * 10);

/// Maximum node depth expanded when converting a tree into a [`DiagnosticsHierarchy`].
pub(super) const MAX_EXPAND_DEPTH: usize = 128;

/// Contains the snapshot of the hierarchy and snapshots of all the lazy nodes in the hierarchy.
///
/// Drops all [`ReadableTree`] handles before returning and does not scan snapshots or fetch
/// external [`LinkNodeDisposition::Blob`] payloads. To read a tree into a
/// [`DiagnosticsHierarchy`] with external blobs expanded, use [`read`], [`read_with_timeout`], or
/// [`read_with_timeout_and_blob_filter`].
pub struct SnapshotTree {
    // Held alive until dropped (for example, by reader snapshot benchmarks).
    #[cfg_attr(not(test), allow(dead_code))]
    snapshot: Snapshot,
    children: SnapshotTreeMap,
}

type SnapshotTreeMap = BTreeMap<String, Result<SnapshotTree, ReaderError>>;

impl fmt::Debug for SnapshotTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotTree").field("children", &self.children).finish_non_exhaustive()
    }
}

#[cfg(target_os = "fuchsia")]
impl SnapshotTree {
    /// Loads a handle-free snapshot tree from the given inspect tree.
    ///
    /// Lazy child proxies are closed before returning, snapshots are not scanned, and external
    /// [`LinkNodeDisposition::Blob`] links are not fetched. To expand a tree into a
    /// [`DiagnosticsHierarchy`], use [`read`], [`read_with_timeout`], or
    /// [`read_with_timeout_and_blob_filter`].
    pub async fn try_from_proxy(
        tree: &fidl_fuchsia_inspect::TreeProxy,
    ) -> Result<Self, ReaderError> {
        load_snapshot_tree(tree, MAX_READ_TIME, &Default::default()).await
    }
}

/// Internal handle-retaining snapshot tree used by [`read`], [`read_with_timeout`], and
/// [`read_with_timeout_and_blob_filter`] so external [`LinkNodeDisposition::Blob`] links can be
/// fetched asynchronously during single-pass hierarchy expansion, then all handles are dropped
/// before returning.
pub(super) struct ExpandableTree<T> {
    node: T,
    snapshot: Snapshot,
    children: ExpandableTreeMap<T>,
}

type ExpandableTreeMap<T> = BTreeMap<String, Result<ExpandableTree<T>, ReaderError>>;

impl<T: ReadableTree + Send + Sync + Clone> ExpandableTree<T> {
    pub(super) async fn load(
        tree: &T,
        timeout: Duration,
        timeout_counter: &UintProperty,
    ) -> Result<Self, ReaderError> {
        load_trees(tree, timeout, timeout_counter).await.and_then(Self::try_from)
    }

    pub(super) async fn expand(
        self,
        timeout: Duration,
        timeout_counter: &UintProperty,
        blob_filter: BlobFilter<'_, '_>,
    ) -> Result<DiagnosticsHierarchy, ReaderError> {
        let Self { node, snapshot, mut children } = self;
        let mut partial = PartialNodeHierarchy::try_from(snapshot)?;
        let root_name = std::mem::take(&mut partial.name);
        let mut context = ExpandContext::new(blob_filter);
        let mut hierarchy = DiagnosticsHierarchy::new(String::new(), vec![], vec![]);
        let root_path = NodePath::root(&root_name);
        let mut scope = TreeScope { node: &node, children: &mut children, seen_blobs: None };
        expand_partial_into(&mut hierarchy, partial, &mut scope, 0, &root_path, &mut context);
        hierarchy.name = root_name;
        drop(scope);
        drop((node, children));

        if context.pending_blobs.is_empty() {
            return Ok(hierarchy);
        }

        let resolved = fetch_pending_blobs(context.pending_blobs, timeout, timeout_counter).await;
        for (target_indices, name, outcome) in resolved {
            let mut target = &mut hierarchy;
            for index in target_indices {
                target = &mut target.children[index];
            }
            match outcome {
                Ok(bytes) => target.properties.push(Property::Bytes(name, bytes)),
                Err(reason) => target.add_missing(reason, name),
            }
        }
        Ok(hierarchy)
    }
}

/// Synchronously unwraps a populated [`Trees`] graph into an owned tree representation `N`
/// without performing any snapshot scanning or async I/O.
///
/// # Assumptions
///
/// Callers (specifically [`load_trees`]) must ensure the following steps have completed across
/// the entire hierarchy before invoking `unwrap_trees`:
/// 1. **Lazy child discovery (`enqueue_children`)**: All `Child` and `Inline` subtrees have
///    been opened and recorded in `trees.children` (or `trees.child_errors` on failure).
/// 2. **VMO snapshotting (`resolve_snapshot`)**: `trees.resolved_snapshot` is `Some(...)` on
///    every node in `trees` (panics if still `None`).
/// 3. **Unique `Arc` ownership**: Temporary `Arc<Trees<T>>` clones held during discovery (such
///    as `discovered`) have been dropped so `Arc::into_inner` succeeds on each child (returns
///    `Err(ReaderError::Internal)` otherwise).
fn unwrap_trees<T, N>(
    trees: Trees<T>,
    build: &impl Fn(T, Snapshot, BTreeMap<String, Result<N, ReaderError>>) -> N,
) -> Result<N, ReaderError> {
    let snapshot =
        trees.resolved_snapshot.into_inner().expect("lazy initialization must be performed")?;

    let mut children_map = BTreeMap::new();

    // Iterate through successfully discovered children Arc<Trees<T>>.
    for child_arc in trees.children.into_inner().into_iter() {
        // Get the child's name to use as the key in the map.
        if child_arc.name.is_some() {
            let Some(mut child) = Arc::into_inner(child_arc) else {
                return Err(ReaderError::Internal);
            };
            let name = child.name.take().unwrap_or_default();
            let child_result = unwrap_trees(child, build);

            children_map.insert(name, child_result);
        }
        // If a child has no name, it cannot be represented in the map; skip it.
    }

    for (name, error) in trees.child_errors.into_inner().into_iter() {
        children_map.insert(name, Err(error));
    }

    Ok(build(trees.node, snapshot, children_map))
}

#[cfg(any(target_os = "fuchsia", test))]
impl<T> TryFrom<Trees<T>> for SnapshotTree {
    type Error = ReaderError;

    fn try_from(trees: Trees<T>) -> Result<Self, Self::Error> {
        unwrap_trees(trees, &|_node, snapshot, children| SnapshotTree { snapshot, children })
    }
}

impl<T> TryFrom<Trees<T>> for ExpandableTree<T> {
    type Error = ReaderError;

    fn try_from(trees: Trees<T>) -> Result<Self, Self::Error> {
        unwrap_trees(trees, &|node, snapshot, children| ExpandableTree { node, snapshot, children })
    }
}

/// Per-tree state shared while expanding the [`PartialNodeHierarchy`] of a single
/// [`ExpandableTree`].
struct TreeScope<'a, T> {
    node: &'a T,
    children: &'a mut ExpandableTreeMap<T>,
    /// Blob `content` identifiers already queued from this tree, allocated lazily on the first
    /// selected `LinkNodeDisposition::Blob` link.
    seen_blobs: Option<HashSet<String>>,
}

/// Stack-linked borrowed hierarchy path from the root to the node currently being expanded.
///
/// Chaining borrowed segments on the call stack avoids per-node `String` allocations during
/// traversal; segments are collected into a temporary slice only when a
/// [`LinkNodeDisposition::Blob`] link is evaluated against a path-aware [`BlobFilter`].
struct NodePath<'a> {
    parent: Option<&'a NodePath<'a>>,
    name: &'a str,
}

impl<'a> NodePath<'a> {
    fn root(name: &'a str) -> Self {
        Self { parent: None, name }
    }

    fn child<'b>(&'b self, name: &'b str) -> NodePath<'b> {
        NodePath { parent: Some(self), name }
    }

    fn collect_segments(&self) -> Vec<&'a str> {
        let mut segments = Vec::new();
        let mut cursor = Some(self);
        while let Some(node) = cursor {
            segments.push(node.name);
            cursor = node.parent;
        }
        segments.reverse();
        segments
    }
}

/// Traversal state reused across an entire [`ExpandableTree::expand`] call.
///
/// A single instance is kept for the full traversal and passed through every recursive
/// [`expand_partial_into`] call. `target_indices` is updated in place as each child is evaluated
/// (pushed on entry, popped on return) so it always reflects the child-index path to the node
/// currently being expanded, while matching blob links accumulate in `pending_blobs`.
struct ExpandContext<'a, 'm, T> {
    blob_filter: BlobFilter<'a, 'm>,
    /// Child-index path from the root [`DiagnosticsHierarchy`] to the node being expanded.
    target_indices: Vec<usize>,
    /// Selected blob links queued for concurrent fetching once parsing completes.
    pending_blobs: Vec<PendingBlob<T>>,
}

impl<'a, 'm, T> ExpandContext<'a, 'm, T> {
    fn new(blob_filter: BlobFilter<'a, 'm>) -> Self {
        Self { blob_filter, target_indices: Vec::new(), pending_blobs: Vec::new() }
    }

    fn matches_blob(&self, node_path: &NodePath<'_>, property_name: &str) -> bool {
        if self.blob_filter.needs_node_path() {
            // Only collect the borrowed path segments when evaluating a blob link against a
            // path-aware filter, avoiding per-node allocations for trees without blob links.
            let segments = node_path.collect_segments();
            self.blob_filter.matches(&segments, property_name)
        } else {
            self.blob_filter.matches::<&str>(&[], property_name)
        }
    }
}

fn expand_partial_into<T: Clone>(
    hierarchy: &mut DiagnosticsHierarchy,
    partial: PartialNodeHierarchy,
    scope: &mut TreeScope<'_, T>,
    depth: usize,
    path: &NodePath<'_>,
    context: &mut ExpandContext<'_, '_, T>,
) {
    if hierarchy.properties.is_empty() {
        hierarchy.properties = partial.properties;
    } else {
        hierarchy.properties.extend(partial.properties);
    }
    if depth < MAX_EXPAND_DEPTH {
        hierarchy.children.reserve(partial.children.len());
        for mut child in partial.children {
            let child_name = std::mem::take(&mut child.name);
            let child_index = hierarchy.children.len();
            let mut child_hierarchy = DiagnosticsHierarchy::new(String::new(), vec![], vec![]);
            let child_path = path.child(&child_name);
            context.target_indices.push(child_index);
            expand_partial_into(
                &mut child_hierarchy,
                child,
                scope,
                depth + 1,
                &child_path,
                context,
            );
            context.target_indices.pop();
            child_hierarchy.name = child_name;
            hierarchy.children.push(child_hierarchy);
        }
    }
    for link_value in partial.links {
        // Check depth before inspecting links so every link at `depth >= MAX_EXPAND_DEPTH` reports
        // `MaxDepthExceeded` without queueing blob fetches or expanding lazy subtrees.
        if depth >= MAX_EXPAND_DEPTH {
            hierarchy.add_missing(MissingValueReason::MaxDepthExceeded, link_value.name);
            continue;
        }
        match link_value.disposition {
            LinkNodeDisposition::Blob => {
                if !context.matches_blob(path, &link_value.name) {
                    continue;
                }
                let is_first = scope
                    .seen_blobs
                    .get_or_insert_with(HashSet::new)
                    .insert(link_value.content.clone());
                if !is_first {
                    hierarchy.add_missing(MissingValueReason::LinkNotFound, link_value.name);
                    continue;
                }
                context.pending_blobs.push(PendingBlob {
                    node: scope.node.clone(),
                    content: link_value.content,
                    name: link_value.name,
                    target_indices: context.target_indices.clone(),
                });
            }
            LinkNodeDisposition::Child | LinkNodeDisposition::Inline => {
                let Some(result) = scope.children.remove(&link_value.content) else {
                    hierarchy.add_missing(MissingValueReason::LinkNotFound, link_value.name);
                    continue;
                };

                let parsed = result.and_then(|child_tree| {
                    let child_partial = PartialNodeHierarchy::try_from(child_tree.snapshot)?;
                    Ok((child_tree.node, child_partial, child_tree.children))
                });
                match parsed {
                    Err(ReaderError::TreeTimedOut) => {
                        hierarchy.add_missing(MissingValueReason::Timeout, link_value.name);
                    }
                    Err(_) => {
                        hierarchy
                            .add_missing(MissingValueReason::LinkParseFailure, link_value.name);
                    }
                    Ok((child_node, child_partial, mut child_children)) => {
                        let mut child_scope = TreeScope {
                            node: &child_node,
                            children: &mut child_children,
                            seen_blobs: None,
                        };
                        if link_value.disposition == LinkNodeDisposition::Child {
                            let child_index = hierarchy.children.len();
                            let mut child_hierarchy =
                                DiagnosticsHierarchy::new(String::new(), vec![], vec![]);
                            let child_path = path.child(&link_value.name);
                            context.target_indices.push(child_index);
                            expand_partial_into(
                                &mut child_hierarchy,
                                child_partial,
                                &mut child_scope,
                                0,
                                &child_path,
                                context,
                            );
                            context.target_indices.pop();
                            child_hierarchy.name = link_value.name;
                            hierarchy.children.push(child_hierarchy);
                        } else {
                            // Inline: expand directly into `hierarchy` so child indices and
                            // `path` remain aligned with the parent node.
                            expand_partial_into(
                                hierarchy,
                                child_partial,
                                &mut child_scope,
                                0,
                                path,
                                context,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Reads the given `ReadableTree` into a DiagnosticsHierarchy.
/// This reads versions 1 and 2 of the Inspect Format.
pub async fn read<T>(tree: &T) -> Result<DiagnosticsHierarchy, ReaderError>
where
    T: ReadableTree + Send + Sync + Clone,
{
    read_with_timeout_and_blob_filter(
        tree,
        MAX_READ_TIME,
        &Default::default(),
        BlobFilter::AllowAll,
    )
    .await
}

/// Reads the given `ReadableTree` into a DiagnosticsHierarchy with Lazy Node timeout.
/// This reads versions 1 and 2 of the Inspect Format.
pub async fn read_with_timeout<T>(
    tree: &T,
    lazy_node_timeout: Duration,
    timeout_counter: &UintProperty,
) -> Result<DiagnosticsHierarchy, ReaderError>
where
    T: ReadableTree + Send + Sync + Clone,
{
    read_with_timeout_and_blob_filter(
        tree,
        lazy_node_timeout,
        timeout_counter,
        BlobFilter::AllowAll,
    )
    .await
}

/// Reads the given [`ReadableTree`] into a [`DiagnosticsHierarchy`] with a timeout on lazy node
/// and blob operations while applying a pre-fetch `blob_filter` to external
/// [`LinkNodeDisposition::Blob`] links.
///
/// Non-blob properties and lazy `Child`/`Inline` trees are not filtered by `blob_filter`.
///
/// # Errors
///
/// Returns an error if loading or parsing the root tree fails (for example, if listing the root
/// lazy tree names times out, reading or snapshotting the root VMO fails or times out, or
/// parsing the root [`Snapshot`] fails). Failures or timeouts on lazy child subtrees or external
/// blobs are recorded as missing values in the returned [`DiagnosticsHierarchy`] rather than
/// returning `Err`.
pub async fn read_with_timeout_and_blob_filter<T>(
    tree: &T,
    lazy_node_timeout: Duration,
    timeout_counter: &UintProperty,
    blob_filter: BlobFilter<'_, '_>,
) -> Result<DiagnosticsHierarchy, ReaderError>
where
    T: ReadableTree + Send + Sync + Clone,
{
    ExpandableTree::load(tree, lazy_node_timeout, timeout_counter)
        .await?
        .expand(lazy_node_timeout, timeout_counter, blob_filter)
        .await
}

/// Intermediate type for representing the tree structure of a proxy/Inspector while
/// inflating nodes in an online-manner. A `Trees` only exists for nodes whose lazy child names
/// were read successfully; failures are recorded in the parent's `child_errors`.
struct Trees<T> {
    node: T,
    name: Option<String>,
    resolved_snapshot: Mutex<Option<Result<Snapshot, ReaderError>>>,
    // TODO: b/431224266 - Explore using bumpalo rather than Arc for these allocations
    children: Mutex<Vec<Arc<Trees<T>>>>,
    child_errors: Mutex<BTreeMap<String, ReaderError>>,
}

impl<T> Trees<T> {
    fn new(node: T, name: Option<String>) -> Self {
        Self {
            node,
            name,
            resolved_snapshot: Mutex::new(None),
            children: Mutex::new(vec![]),
            child_errors: Mutex::new(BTreeMap::new()),
        }
    }
}

async fn load_trees<T>(
    tree: &T,
    timeout: Duration,
    timeout_counter: &UintProperty,
) -> Result<Trees<T>, ReaderError>
where
    T: ReadableTree + Send + Sync + Clone,
{
    let names = match tree
        .tree_names()
        .on_timeout(timeout.after_now(), || {
            timeout_counter.add(1);
            Err(ReaderError::TreeTimedOut)
        })
        .await
    {
        Err(ReaderError::TreeTimedOut) => return Err(ReaderError::TreeTimedOut),
        // If the root's child names can't be read, we still return the root snapshot.
        names => names.unwrap_or_default(),
    };

    let root = Arc::new(Trees::new(tree.clone(), None));
    let mut discovered = vec![Arc::clone(&root)];

    // Every lazy child is read as soon as its parent's child names are known, so that
    // hanging children time out concurrently rather than one after the other.
    let mut pending = FuturesUnordered::new();
    enqueue_children(&mut pending, &root, names, timeout, timeout_counter);

    while let Some(resolved) = pending.next().await {
        let Some((node, child_names)) = resolved else {
            continue;
        };
        enqueue_children(&mut pending, &node, child_names, timeout, timeout_counter);
        discovered.push(node);
    }

    // Snapshots are only read once every lazy node has been discovered, so that lazy callbacks
    // which modify their parent's data are reflected in the parent's snapshot.
    future::join_all(
        discovered.iter().map(|node| resolve_snapshot(node, timeout, timeout_counter)),
    )
    .await;
    drop(discovered);

    Arc::into_inner(root).ok_or(ReaderError::Internal)
}

#[cfg(any(target_os = "fuchsia", test))]
pub(super) async fn load_snapshot_tree<T>(
    tree: &T,
    timeout: Duration,
    timeout_counter: &UintProperty,
) -> Result<SnapshotTree, ReaderError>
where
    T: ReadableTree + Send + Sync + Clone,
{
    load_trees(tree, timeout, timeout_counter).await.and_then(SnapshotTree::try_from)
}

/// Reads the VMO of `node` and records the resulting snapshot (or error) on it.
async fn resolve_snapshot<T: ReadableTree + Send + Sync>(
    node: &Trees<T>,
    timeout: Duration,
    timeout_counter: &UintProperty,
) {
    let resolution = async {
        let data = node.node.vmo().await?;
        Snapshot::try_from(&data)
    }
    .on_timeout(timeout.after_now(), || {
        timeout_counter.add(1);
        Err(ReaderError::TreeTimedOut)
    })
    .await;
    let _ = node.resolved_snapshot.lock().insert(resolution);
}

type PendingChildren<'f, T> = FuturesUnordered<
    Pin<Box<dyn Future<Output = Option<(Arc<Trees<T>>, Vec<String>)>> + Send + 'f>>,
>;

/// Pushes a future onto `pending` for each lazy child in `names` of `parent`. Each future opens
/// the child and reads its lazy child names under a single timeout, and registers the child (or
/// the error) with `parent`.
fn enqueue_children<'f, T>(
    pending: &mut PendingChildren<'f, T>,
    parent: &Arc<Trees<T>>,
    names: Vec<String>,
    timeout: Duration,
    timeout_counter: &'f UintProperty,
) where
    T: ReadableTree + Send + Sync + Clone + 'f,
{
    for name in names {
        let parent = Arc::clone(parent);
        pending.push(
            async move {
                let result = async {
                    let node = parent.node.read_tree(&name).await?;
                    let child_names = node.tree_names().await?;
                    Ok::<_, ReaderError>((node, child_names))
                }
                .on_timeout(timeout.after_now(), || {
                    timeout_counter.add(1);
                    Err(ReaderError::TreeTimedOut)
                })
                .await;
                match result {
                    Ok((node, child_names)) => {
                        let child = Arc::new(Trees::new(node, Some(name)));
                        parent.children.lock().push(Arc::clone(&child));
                        Some((child, child_names))
                    }
                    Err(e) => {
                        parent.child_errors.lock().insert(name, e);
                        None
                    }
                }
            }
            .boxed(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::readable_tree::SnapshotSource;
    use crate::{Inspector, InspectorConfig, reader};
    use assert_matches::assert_matches;
    use diagnostics_assertions::{assert_data_tree, assert_json_diff};
    use inspect_format::constants;

    #[fuchsia::test]
    async fn test_read() -> Result<(), anyhow::Error> {
        let inspector = test_inspector();
        let hierarchy = read(&inspector).await?;
        assert_data_tree!(hierarchy, root: {
            int: 3i64,
            "lazy-node": {
                a: "test",
                child: {
                    double: 3.25,
                },
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_load_snapshot_tree() -> Result<(), anyhow::Error> {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let inspector = test_inspector();
        let mut snapshot_tree = load_snapshot_tree(&inspector, MAX_READ_TIME, &counter).await?;

        assert_data_tree!(instrumentation, root: { counter: 0u64 });

        let root_hierarchy: DiagnosticsHierarchy =
            PartialNodeHierarchy::try_from(snapshot_tree.snapshot)?.into();
        assert_eq!(snapshot_tree.children.keys().collect::<Vec<&String>>(), vec!["lazy-node-0"]);
        assert_data_tree!(root_hierarchy, root: {
            int: 3i64,
        });

        let mut lazy_node = snapshot_tree.children.remove("lazy-node-0").unwrap().unwrap();
        let lazy_node_hierarchy: DiagnosticsHierarchy =
            PartialNodeHierarchy::try_from(lazy_node.snapshot)?.into();
        assert_eq!(lazy_node.children.keys().collect::<Vec<&String>>(), vec!["lazy-values-0"]);
        assert_data_tree!(lazy_node_hierarchy, root: {
            a: "test",
            child: {},
        });

        let lazy_values = lazy_node.children.remove("lazy-values-0").unwrap().unwrap();
        let lazy_values_hierarchy = PartialNodeHierarchy::try_from(lazy_values.snapshot)?;
        assert_eq!(lazy_values.children.keys().len(), 0);
        assert_data_tree!(lazy_values_hierarchy, root: {
            double: 3.25,
        });

        Ok(())
    }

    #[fuchsia::test]
    async fn read_with_hanging_lazy_node() -> Result<(), anyhow::Error> {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let inspector = Inspector::default();
        let root = inspector.root();
        root.record_string("child", "value");

        root.record_lazy_values("lazy-node-always-hangs", || {
            async move {
                fuchsia_async::Timer::new(Duration::from_secs(30 * 60).after_now()).await;
                Ok(Inspector::default())
            }
            .boxed()
        });

        root.record_int("int", 3);

        let hierarchy = read_with_timeout(&inspector, Duration::from_secs(2), &counter).await?;

        assert_data_tree!(instrumentation, root: { counter: 1u64 });

        assert_json_diff!(hierarchy, root: {
            child: "value",
            int: 3i64,
        });

        Ok(())
    }

    #[fuchsia::test]
    async fn read_too_big_string() {
        // magic size is the amount of data that can be written. Basically it is the size of the
        // VMO minus all of the header and bookkeeping data stored in the VMO
        let magic_size_found_by_experiment = 259076;
        let inspector =
            Inspector::new(InspectorConfig::default().size(constants::DEFAULT_VMO_SIZE_BYTES));
        let string_head = "X".repeat(magic_size_found_by_experiment);
        let string_tail =
            "Y".repeat((constants::DEFAULT_VMO_SIZE_BYTES * 2) - magic_size_found_by_experiment);
        let full_string = format!("{string_head}{string_tail}");

        inspector.root().record_int(full_string, 5);
        let hierarchy = reader::read(&inspector).await.unwrap();
        // somewhat redundant to check both things, but checking the size makes fencepost errors
        // obvious, while checking the contents make real problems obvious
        assert_eq!(hierarchy.properties[0].key().len(), string_head.len());
        assert_eq!(hierarchy.properties[0].key(), &string_head);
    }

    #[fuchsia::test]
    async fn missing_value_parse_failure() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        let _lazy_child = inspector.root().create_lazy_child("lazy", || {
            async move {
                // For the sake of the test, force an invalid vmo.
                Ok(Inspector::new(InspectorConfig::default().no_op()))
            }
            .boxed()
        });
        let hierarchy = reader::read(&inspector).await?;
        assert_eq!(hierarchy.missing.len(), 1);
        assert_eq!(hierarchy.missing[0].reason, MissingValueReason::LinkParseFailure);
        assert_data_tree!(hierarchy, root: {});
        Ok(())
    }

    #[fuchsia::test]
    async fn missing_value_not_found() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        if let Some(state) = inspector.state() {
            let mut state = state.try_lock().expect("lock state");
            state
                .allocate_link("missing", "missing-404", LinkNodeDisposition::Child, 0.into())
                .unwrap();
        }
        let hierarchy = reader::read(&inspector).await?;
        assert_eq!(hierarchy.missing.len(), 1);
        assert_eq!(hierarchy.missing[0].reason, MissingValueReason::LinkNotFound);
        assert_eq!(hierarchy.missing[0].name, "missing");
        assert_data_tree!(hierarchy, root: {});
        Ok(())
    }

    #[fuchsia::test]
    async fn missing_value_max_depth_exceeded() {
        // Simulate a node reached at `MAX_EXPAND_DEPTH` with each link disposition.
        let partial = PartialNodeHierarchy {
            name: "root".to_string(),
            properties: vec![],
            children: vec![],
            links: vec![
                // Resolved `Child` link present in `snapshot_children`.
                crate::reader::LinkValue {
                    name: "link".to_string(),
                    content: "link-content".to_string(),
                    disposition: LinkNodeDisposition::Child,
                },
                // Dangling `Child` and `Inline` links absent from `snapshot_children`.
                crate::reader::LinkValue {
                    name: "dangling-child-link".to_string(),
                    content: "missing-child-content".to_string(),
                    disposition: LinkNodeDisposition::Child,
                },
                crate::reader::LinkValue {
                    name: "dangling-inline-link".to_string(),
                    content: "missing-inline-content".to_string(),
                    disposition: LinkNodeDisposition::Inline,
                },
                // `Blob` link at `MAX_EXPAND_DEPTH` must not be queued for fetching.
                crate::reader::LinkValue {
                    name: "blob-link".to_string(),
                    content: "blob-content".to_string(),
                    disposition: LinkNodeDisposition::Blob,
                },
            ],
        };
        let root_inspector = Inspector::default();
        let child_inspector = Inspector::default();
        let mut snapshot_children = ExpandableTreeMap::new();
        snapshot_children.insert(
            "link-content".to_string(),
            Ok(ExpandableTree {
                snapshot: Snapshot::try_from(&child_inspector.vmo().await.unwrap()).unwrap(),
                node: child_inspector,
                children: BTreeMap::new(),
            }),
        );
        let mut hierarchy = DiagnosticsHierarchy::new("root", vec![], vec![]);
        let mut scope =
            TreeScope { node: &root_inspector, children: &mut snapshot_children, seen_blobs: None };
        let mut context = ExpandContext::new(BlobFilter::AllowAll);
        let root_path = NodePath::root("root");
        // At `MAX_EXPAND_DEPTH`, every link must report `MaxDepthExceeded` without expanding,
        // queueing blob reads, or falling through to `LinkNotFound`.
        expand_partial_into(
            &mut hierarchy,
            partial,
            &mut scope,
            MAX_EXPAND_DEPTH,
            &root_path,
            &mut context,
        );
        assert!(context.pending_blobs.is_empty());
        assert_eq!(
            hierarchy
                .missing
                .iter()
                .map(|missing| (missing.name.as_str(), missing.reason.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("link", MissingValueReason::MaxDepthExceeded),
                ("dangling-child-link", MissingValueReason::MaxDepthExceeded),
                ("dangling-inline-link", MissingValueReason::MaxDepthExceeded),
                ("blob-link", MissingValueReason::MaxDepthExceeded),
            ]
        );
    }

    fn test_inspector() -> Inspector {
        let inspector = Inspector::default();
        let root = inspector.root();
        root.record_int("int", 3);
        root.record_lazy_child("lazy-node", || {
            async move {
                let inspector = Inspector::default();
                inspector.root().record_string("a", "test");
                let child = inspector.root().create_child("child");
                child.record_lazy_values("lazy-values", || {
                    async move {
                        let inspector = Inspector::default();
                        inspector.root().record_double("double", 3.25);
                        Ok(inspector)
                    }
                    .boxed()
                });
                inspector.root().record(child);
                Ok(inspector)
            }
            .boxed()
        });
        inspector
    }

    #[fuchsia::test]
    async fn test_does_not_deadlock() {
        let inspector = Inspector::default();
        let parent = inspector.root();
        let parent_clone = parent.clone_weak();
        parent.record_lazy_child("test", move || {
            let child = Inspector::default();
            parent_clone.record_int("testing", 0);
            child.root().record_int("test_2", 0);
            futures::future::ok(child).boxed()
        });
        assert_data_tree!(inspector, root: {
            test:{
                test_2: 0i64,
            },
            testing:0i64,
        });
    }

    #[fuchsia::test]
    async fn try_from_trees_for_snapshot_tree() {
        // 1. Set up the data
        let inspector_root = Inspector::default();
        inspector_root.root().record_int("val", 1);
        let vmo_root = inspector_root.vmo().await.unwrap();
        let snapshot_root = Snapshot::try_from(&vmo_root).unwrap();

        let inspector_child1 = Inspector::default();
        inspector_child1.root().record_int("val", 2);
        let vmo_child1 = inspector_child1.vmo().await.unwrap();
        let snapshot_child1 = Snapshot::try_from(&vmo_child1).unwrap();

        let child1 = Arc::new(Trees::<Inspector> {
            node: inspector_child1,
            name: Some("child1".to_string()),
            resolved_snapshot: Mutex::new(Some(Ok(snapshot_child1))),
            children: Mutex::new(vec![]),
            child_errors: Mutex::new(BTreeMap::new()),
        });

        let mut child_errors = BTreeMap::new();
        child_errors.insert("child2".to_string(), ReaderError::TreeTimedOut);

        let root_trees = Trees::<Inspector> {
            node: inspector_root,
            name: Some("root".to_string()),
            resolved_snapshot: Mutex::new(Some(Ok(snapshot_root))),
            children: Mutex::new(vec![child1]),
            child_errors: Mutex::new(child_errors),
        };

        // 2. Call the function to be tested
        let mut snapshot_tree = SnapshotTree::try_from(root_trees).unwrap();

        // 3. Assert the results
        let root_hierarchy: DiagnosticsHierarchy =
            PartialNodeHierarchy::try_from(snapshot_tree.snapshot).unwrap().into();
        assert_data_tree!(root_hierarchy, root: {
            val: 1i64,
        });

        assert_eq!(snapshot_tree.children.len(), 2);

        // Check the successful child
        let child1_tree = snapshot_tree.children.remove("child1").unwrap().unwrap();
        let child1_hierarchy: DiagnosticsHierarchy =
            PartialNodeHierarchy::try_from(child1_tree.snapshot).unwrap().into();
        assert_data_tree!(child1_hierarchy, root: {
            val: 2i64,
        });
        assert!(child1_tree.children.is_empty());

        // Check the error child
        let child2_error = snapshot_tree.children.remove("child2").unwrap().unwrap_err();
        assert!(matches!(child2_error, ReaderError::TreeTimedOut));
    }

    #[fuchsia::test]
    async fn try_from_trees_for_snapshot_tree_child_with_no_name() {
        // 1. Set up the data
        let inspector_root = Inspector::default();
        inspector_root.root().record_int("val", 1);
        let vmo_root = inspector_root.vmo().await.unwrap();
        let snapshot_root = Snapshot::try_from(&vmo_root).unwrap();

        let inspector_child1 = Inspector::default();
        inspector_child1.root().record_int("val", 2);
        let vmo_child1 = inspector_child1.vmo().await.unwrap();
        let snapshot_child1 = Snapshot::try_from(&vmo_child1).unwrap();

        let child1 = Arc::new(Trees::<Inspector> {
            node: inspector_child1,
            name: None, // No name
            resolved_snapshot: Mutex::new(Some(Ok(snapshot_child1))),
            children: Mutex::new(vec![]),
            child_errors: Mutex::new(BTreeMap::new()),
        });

        let root_trees = Trees::<Inspector> {
            node: inspector_root,
            name: Some("root".to_string()),
            resolved_snapshot: Mutex::new(Some(Ok(snapshot_root))),
            children: Mutex::new(vec![child1]),
            child_errors: Mutex::new(BTreeMap::new()),
        };

        // 2. Call the function to be tested
        let snapshot_tree = SnapshotTree::try_from(root_trees).unwrap();

        // 3. Assert the results
        // The child with no name should be skipped.
        assert!(snapshot_tree.children.is_empty());
    }

    /// Behavior of a `FakeTree` node when it is read.
    #[derive(Clone, Copy, PartialEq)]
    enum FakeBehavior {
        /// The node's VMO and child names are returned immediately.
        Healthy,
        /// Reading the node's VMO and child names never completes, as is the case for a lazy node
        /// whose callback never resolves when it is served over `fuchsia.inspect.Tree`.
        Hangs,
        /// Reading the node's VMO fails immediately.
        VmoError,
    }

    /// A `ReadableTree` whose nodes can be configured to hang or fail.
    #[derive(Clone)]
    struct FakeTree {
        inspector: Inspector,
        behavior: FakeBehavior,
        children: Arc<BTreeMap<String, FakeTree>>,
    }

    impl FakeTree {
        fn new(behavior: FakeBehavior) -> Self {
            Self { inspector: Inspector::default(), behavior, children: Arc::new(BTreeMap::new()) }
        }

        fn with_child(mut self, name: &str, child: FakeTree) -> Self {
            Arc::make_mut(&mut self.children).insert(name.to_string(), child);
            self
        }
    }

    #[async_trait::async_trait]
    impl ReadableTree for FakeTree {
        async fn tree_names(&self) -> Result<Vec<String>, ReaderError> {
            if self.behavior == FakeBehavior::Hangs {
                future::pending::<()>().await;
            }
            Ok(self.children.keys().cloned().collect())
        }

        async fn vmo(&self) -> Result<SnapshotSource, ReaderError> {
            match self.behavior {
                FakeBehavior::Hangs => future::pending().await,
                FakeBehavior::VmoError => Err(ReaderError::FetchVmo),
                FakeBehavior::Healthy => ReadableTree::vmo(&self.inspector).await,
            }
        }

        async fn read_tree(&self, name: &str) -> Result<Self, ReaderError> {
            self.children.get(name).cloned().ok_or(ReaderError::FailedToLoadTree(name.to_string()))
        }

        async fn blob_names(&self) -> Result<Vec<String>, ReaderError> {
            ReadableTree::blob_names(&self.inspector).await
        }

        async fn read_blob(&self, name: &str) -> Result<SnapshotSource, ReaderError> {
            ReadableTree::read_blob(&self.inspector, name).await
        }
    }

    const FAKE_TIMEOUT: Duration = Duration::from_secs(2);

    #[fuchsia::test]
    async fn pipelined_hanging_children_time_out_concurrently() {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let tree = FakeTree::new(FakeBehavior::Healthy)
            .with_child("hang-0", FakeTree::new(FakeBehavior::Hangs))
            .with_child("hang-1", FakeTree::new(FakeBehavior::Hangs))
            .with_child("hang-2", FakeTree::new(FakeBehavior::Hangs))
            .with_child("healthy", FakeTree::new(FakeBehavior::Healthy));

        let start = std::time::Instant::now();
        let mut snapshot_tree = load_snapshot_tree(&tree, FAKE_TIMEOUT, &counter).await.unwrap();
        let elapsed = start.elapsed();

        // Reading the hanging children serially would take at least 3 * FAKE_TIMEOUT.
        assert!(elapsed < 3 * FAKE_TIMEOUT, "took {elapsed:?}");
        assert_data_tree!(instrumentation, root: { counter: 3u64 });

        assert_eq!(snapshot_tree.children.len(), 4);
        for name in ["hang-0", "hang-1", "hang-2"] {
            assert_matches!(
                snapshot_tree.children.remove(name),
                Some(Err(ReaderError::TreeTimedOut))
            );
        }
        assert_matches!(snapshot_tree.children.remove("healthy"), Some(Ok(_)));
    }

    #[fuchsia::test]
    async fn hanging_child_times_out_once_per_level() {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let tree = FakeTree::new(FakeBehavior::Healthy)
            .with_child(
                "healthy",
                FakeTree::new(FakeBehavior::Healthy)
                    .with_child("nested-hang", FakeTree::new(FakeBehavior::Hangs)),
            )
            .with_child("hang", FakeTree::new(FakeBehavior::Hangs));

        let start = std::time::Instant::now();
        let mut snapshot_tree = load_snapshot_tree(&tree, FAKE_TIMEOUT, &counter).await.unwrap();
        let elapsed = start.elapsed();

        // The nested hanging child is read as soon as its parent resolves, so it times out
        // concurrently with its hanging uncle rather than after it.
        assert!(elapsed < 2 * FAKE_TIMEOUT, "took {elapsed:?}");
        // Each hanging node increments the counter exactly once.
        assert_data_tree!(instrumentation, root: { counter: 2u64 });

        assert_eq!(snapshot_tree.children.len(), 2);
        assert_matches!(
            snapshot_tree.children.remove("hang"),
            Some(Err(ReaderError::TreeTimedOut))
        );
        let mut healthy = snapshot_tree.children.remove("healthy").unwrap().unwrap();
        assert_eq!(healthy.children.len(), 1);
        assert_matches!(
            healthy.children.remove("nested-hang"),
            Some(Err(ReaderError::TreeTimedOut))
        );
    }

    #[fuchsia::test]
    async fn root_timeout_counts_once_and_errors() {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let tree = FakeTree::new(FakeBehavior::Hangs)
            .with_child("healthy", FakeTree::new(FakeBehavior::Healthy));

        let result = load_snapshot_tree(&tree, FAKE_TIMEOUT, &counter).await;

        assert_matches!(result, Err(ReaderError::TreeTimedOut));
        assert_data_tree!(instrumentation, root: { counter: 1u64 });
    }

    #[fuchsia::test]
    async fn child_vmo_error_does_not_increment_counter() {
        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);

        let tree = FakeTree::new(FakeBehavior::Healthy)
            .with_child("broken", FakeTree::new(FakeBehavior::VmoError))
            .with_child("healthy", FakeTree::new(FakeBehavior::Healthy));

        let mut snapshot_tree = load_snapshot_tree(&tree, FAKE_TIMEOUT, &counter).await.unwrap();

        assert_data_tree!(instrumentation, root: { counter: 0u64 });
        assert_eq!(snapshot_tree.children.len(), 2);
        assert_matches!(snapshot_tree.children.remove("broken"), Some(Err(ReaderError::FetchVmo)));
        assert_matches!(snapshot_tree.children.remove("healthy"), Some(Ok(_)));
    }

    #[fuchsia::test]
    async fn snapshot_tree_drops_lazy_child_handles() {
        #[derive(Clone)]
        struct TokenTree {
            inspector: Inspector,
            _token: Arc<()>,
            children: Arc<BTreeMap<String, TokenTree>>,
        }

        #[async_trait::async_trait]
        impl ReadableTree for TokenTree {
            async fn tree_names(&self) -> Result<Vec<String>, ReaderError> {
                Ok(self.children.keys().cloned().collect())
            }

            async fn vmo(&self) -> Result<SnapshotSource, ReaderError> {
                ReadableTree::vmo(&self.inspector).await
            }

            async fn read_tree(&self, name: &str) -> Result<Self, ReaderError> {
                self.children
                    .get(name)
                    .cloned()
                    .ok_or(ReaderError::FailedToLoadTree(name.to_string()))
            }

            async fn blob_names(&self) -> Result<Vec<String>, ReaderError> {
                ReadableTree::blob_names(&self.inspector).await
            }

            async fn read_blob(&self, name: &str) -> Result<SnapshotSource, ReaderError> {
                ReadableTree::read_blob(&self.inspector, name).await
            }
        }

        let child_token = Arc::new(());
        let child = TokenTree {
            inspector: Inspector::default(),
            _token: Arc::clone(&child_token),
            children: Arc::new(BTreeMap::new()),
        };
        let root_token = Arc::new(());
        let root = TokenTree {
            inspector: Inspector::default(),
            _token: Arc::clone(&root_token),
            children: Arc::new(BTreeMap::from([("child".to_string(), child)])),
        };
        assert_eq!(Arc::strong_count(&root_token), 2);
        assert_eq!(Arc::strong_count(&child_token), 2);

        let counter = UintProperty::default();
        let snapshot_tree = load_snapshot_tree(&root, FAKE_TIMEOUT, &counter).await.unwrap();
        assert_eq!(snapshot_tree.children.len(), 1);
        // `SnapshotTree` must drop all root and lazy child handles before returning.
        assert_eq!(Arc::strong_count(&root_token), 2);
        assert_eq!(Arc::strong_count(&child_token), 2);
        drop(snapshot_tree);

        // Internal `ExpandableTree` retains handles only until async expansion completes.
        let expandable = ExpandableTree::load(&root, FAKE_TIMEOUT, &counter).await.unwrap();
        assert_eq!(Arc::strong_count(&root_token), 3);
        assert_eq!(Arc::strong_count(&child_token), 3);
        let _hierarchy =
            expandable.expand(FAKE_TIMEOUT, &counter, BlobFilter::AllowAll).await.unwrap();
        assert_eq!(Arc::strong_count(&root_token), 2);
        assert_eq!(Arc::strong_count(&child_token), 2);
    }
}
