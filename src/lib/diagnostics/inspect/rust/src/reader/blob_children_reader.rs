// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pre-fetch selector filtering and concurrent loading of external
//! [`LinkNodeDisposition::Blob`](inspect_format::LinkNodeDisposition::Blob) payloads during
//! hierarchy expansion in `tree_reader`.
//!
//! Blob links are discovered during the single
//! [`PartialNodeHierarchy`](crate::reader::PartialNodeHierarchy) parse and expansion pass in
//! `tree_reader`, avoiding both `fuchsia.inspect/Tree.ListBlobChildNames` IPCs and a separate
//! pre-expansion [`Snapshot::scan`] pass. Unselected blobs are omitted before calling
//! [`ReadableTree::read_blob`], and all selected `"BLOB"` VMOs are fetched concurrently.

use crate::reader::error::ReaderError;
use crate::reader::{MissingValueReason, ReadableTree, Snapshot};
use crate::{NumericProperty, UintProperty};
use diagnostics_hierarchy::HierarchyMatcher;
use fuchsia_async::{DurationExt, TimeoutExt};
use futures::prelude::*;
use std::time::Duration;

/// Pre-fetch allowlist wrapper around a [`HierarchyMatcher`] that applies **only** to external
/// [`LinkNodeDisposition::Blob`](inspect_format::LinkNodeDisposition::Blob) links during
/// [`read_with_timeout_and_blob_filter`](crate::reader::read_with_timeout_and_blob_filter).
///
/// Wrapping [`HierarchyMatcher`] makes it explicit at call sites that non-blob properties and
/// lazy `Child`/`Inline` trees are not filtered by this matcher during expansion.
#[derive(Clone, Copy, Debug)]
pub struct BlobMatcher<'a>(pub &'a HierarchyMatcher);

impl<'a> BlobMatcher<'a> {
    /// Returns whether the blob property `(node_path, property_name)` is selected by this matcher.
    pub fn matches_property<S: AsRef<str>>(&self, node_path: &[S], property_name: &str) -> bool {
        self.0.matches_property(node_path, property_name)
    }
}

impl<'a> From<&'a HierarchyMatcher> for BlobMatcher<'a> {
    fn from(matcher: &'a HierarchyMatcher) -> Self {
        Self(matcher)
    }
}

/// Pre-fetch selection policy for external
/// [`LinkNodeDisposition::Blob`](inspect_format::LinkNodeDisposition::Blob) links during
/// [`read_with_timeout_and_blob_filter`](crate::reader::read_with_timeout_and_blob_filter).
///
/// Applies **only** to external blob links; non-blob properties and lazy `Child`/`Inline` trees
/// are not filtered during expansion.
#[derive(Clone, Copy, Debug)]
pub enum BlobFilter<'a, 'm> {
    /// Fetch all reachable external blobs.
    AllowAll,
    /// Skip all external blobs without calling [`ReadableTree::read_blob`].
    DenyAll,
    /// Fetch an external blob only if its `(node_path, property_name)` satisfies *every* allowlist
    /// matcher in the slice. If the slice is empty (no allowlists), no blobs are fetched (matching
    /// [`Self::DenyAll`]).
    IntersectAllowLists(&'a [BlobMatcher<'m>]),
}

impl BlobFilter<'_, '_> {
    /// Returns whether the blob property `(node_path, property_name)` should be fetched.
    pub fn matches<S: AsRef<str>>(&self, node_path: &[S], property_name: &str) -> bool {
        match self {
            Self::AllowAll => true,
            Self::DenyAll => false,
            Self::IntersectAllowLists([]) => false,
            Self::IntersectAllowLists(matchers) => {
                matchers.iter().all(|matcher| matcher.matches_property(node_path, property_name))
            }
        }
    }
    /// Returns whether evaluating this filter depends on a blob's hierarchy node path.
    pub(super) fn needs_node_path(&self) -> bool {
        matches!(self, Self::IntersectAllowLists(matchers) if !matchers.is_empty())
    }
}

/// A selected external [`LinkNodeDisposition::Blob`](inspect_format::LinkNodeDisposition::Blob)
/// link queued during hierarchy expansion for concurrent fetching.
pub(super) struct PendingBlob<T> {
    /// Handle to the [`ReadableTree`] that owns this blob link.
    pub(super) node: T,
    /// Target `content` identifier in the owning tree (for example, `"events-0"`).
    pub(super) content: String,
    /// Property name of the `LINK_VALUE` block (for example, `"events"`).
    pub(super) name: String,
    /// Child-index path from the root `DiagnosticsHierarchy` to the parent node that receives the
    /// expanded `Property::Bytes` or `MissingValue`.
    pub(super) target_indices: Vec<usize>,
}

/// Concurrently fetches and snapshots all selected `"BLOB"` VMOs in `pending`.
///
/// Each [`ReadableTree::read_blob`] call runs under `timeout`, incrementing `timeout_counter` and
/// returning `Err(MissingValueReason::Timeout)` if it does not complete in time.
pub(super) async fn fetch_pending_blobs<T>(
    pending: Vec<PendingBlob<T>>,
    timeout: Duration,
    timeout_counter: &UintProperty,
) -> Vec<(Vec<usize>, String, Result<Vec<u8>, MissingValueReason>)>
where
    T: ReadableTree + Send + Sync,
{
    future::join_all(pending.into_iter().map(|blob| async move {
        let result = blob
            .node
            .read_blob(&blob.content)
            .on_timeout(timeout.after_now(), || {
                timeout_counter.add(1);
                Err(ReaderError::TreeTimedOut)
            })
            .await
            .and_then(|source| {
                Snapshot::try_from_blob_vmo(&source).and_then(Snapshot::into_blob_payload)
            });
        let outcome = match result {
            Ok(bytes) => Ok(bytes),
            Err(ReaderError::FailedToLoadBlob(_)) => Err(MissingValueReason::LinkNotFound),
            Err(ReaderError::TreeTimedOut) => Err(MissingValueReason::Timeout),
            Err(_) => Err(MissingValueReason::LinkParseFailure),
        };
        (blob.target_indices, blob.name, outcome)
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Inspector;
    use crate::reader::readable_tree::SnapshotSource;
    use crate::reader::tree_reader::{ExpandableTree, MAX_EXPAND_DEPTH, load_snapshot_tree};
    use crate::reader::{Property, read, read_with_timeout, read_with_timeout_and_blob_filter};
    use diagnostics_assertions::assert_data_tree;
    use diagnostics_hierarchy::filter_hierarchy;
    use fuchsia_sync::Mutex;
    use inspect_format::LinkNodeDisposition;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const FAKE_TIMEOUT: Duration = Duration::from_secs(2);

    /// Behavior of a specific blob link when `FakeBlobTree::read_blob` is called.
    #[derive(Clone, Copy, PartialEq)]
    enum FakeBlobBehavior {
        Hangs,
        NotFound,
        CorruptHeader,
        PanicsIfRead,
    }

    /// A `ReadableTree` wrapper around `Inspector` whose blob reads can be configured to hang,
    /// fail, or record calls, while asserting `blob_names()` is never invoked.
    #[derive(Clone)]
    struct FakeBlobTree {
        inspector: Inspector,
        blob_behaviors: Arc<BTreeMap<String, FakeBlobBehavior>>,
        read_blob_calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeBlobTree {
        fn new(inspector: Inspector) -> Self {
            Self {
                inspector,
                blob_behaviors: Arc::new(BTreeMap::new()),
                read_blob_calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_blob_behavior(mut self, content_name: &str, behavior: FakeBlobBehavior) -> Self {
            Arc::make_mut(&mut self.blob_behaviors).insert(content_name.to_string(), behavior);
            self
        }
    }

    #[async_trait::async_trait]
    impl ReadableTree for FakeBlobTree {
        async fn tree_names(&self) -> Result<Vec<String>, ReaderError> {
            ReadableTree::tree_names(&self.inspector).await
        }

        async fn vmo(&self) -> Result<SnapshotSource, ReaderError> {
            ReadableTree::vmo(&self.inspector).await
        }

        async fn read_tree(&self, name: &str) -> Result<Self, ReaderError> {
            let child_inspector = ReadableTree::read_tree(&self.inspector, name).await?;
            Ok(Self {
                inspector: child_inspector,
                blob_behaviors: Arc::clone(&self.blob_behaviors),
                read_blob_calls: Arc::clone(&self.read_blob_calls),
            })
        }

        async fn blob_names(&self) -> Result<Vec<String>, ReaderError> {
            panic!(
                "blob expansion must discover blob links from parsed snapshots without calling blob_names()"
            );
        }

        async fn read_blob(&self, name: &str) -> Result<SnapshotSource, ReaderError> {
            self.read_blob_calls.lock().push(name.to_string());
            match self.blob_behaviors.get(name).copied() {
                Some(FakeBlobBehavior::Hangs) => future::pending().await,
                Some(FakeBlobBehavior::NotFound) => {
                    Err(ReaderError::FailedToLoadBlob(name.to_string()))
                }
                Some(FakeBlobBehavior::CorruptHeader) => {
                    // Return a regular "INSP" VMO instead of a "BLOB" VMO so header parsing fails.
                    ReadableTree::vmo(&Inspector::default()).await
                }
                Some(FakeBlobBehavior::PanicsIfRead) => {
                    panic!("unselected blob {name} should not have been fetched");
                }
                None => ReadableTree::read_blob(&self.inspector, name).await,
            }
        }
    }

    #[fuchsia::test]
    fn blob_matcher_matches_property() -> Result<(), anyhow::Error> {
        let matcher = HierarchyMatcher::from_selector_strs(["*:root:exact", "*:root/sub"])?;
        let direct = BlobMatcher(&matcher);
        let converted = BlobMatcher::from(&matcher);

        for blob_matcher in [direct, converted] {
            assert!(blob_matcher.matches_property(&["root"], "exact"));
            assert!(blob_matcher.matches_property(&["root".to_string(), "sub".to_string()], "any"));
            assert!(!blob_matcher.matches_property(&["root"], "other"));
            assert!(!blob_matcher.matches_property(&["other"], "exact"));
            assert!(!blob_matcher.matches_property(&[] as &[&str], "exact"));
        }
        Ok(())
    }

    #[fuchsia::test]
    fn blob_filter_allow_all_matches_everything() {
        assert!(BlobFilter::AllowAll.matches(&["root"], "any"));
        assert!(BlobFilter::AllowAll.matches(&["root", "sub"], "other"));
    }

    #[fuchsia::test]
    fn blob_filter_deny_all_matches_nothing() {
        assert!(!BlobFilter::DenyAll.matches(&["root"], "any"));
        assert!(!BlobFilter::DenyAll.matches(&["root", "sub"], "other"));
    }

    #[fuchsia::test]
    fn blob_filter_intersect_allow_lists_empty_matches_nothing() {
        let filter = BlobFilter::IntersectAllowLists(&[]);
        assert!(!filter.matches(&["root"], "any"));
        assert!(!filter.matches(&["root", "sub"], "other"));
    }

    #[fuchsia::test]
    fn blob_filter_intersect_allow_lists_single_matcher() -> Result<(), anyhow::Error> {
        let matcher = HierarchyMatcher::from_selector_strs(["*:root:only_a"])?;
        let blob_a = BlobMatcher(&matcher);
        let filter = BlobFilter::IntersectAllowLists(&[blob_a]);
        assert!(filter.matches(&["root"], "only_a"));
        assert!(!filter.matches(&["root"], "only_b"));
        Ok(())
    }

    #[fuchsia::test]
    fn blob_filter_intersect_allow_lists_multiple_matchers() -> Result<(), anyhow::Error> {
        let matcher_a =
            HierarchyMatcher::from_selector_strs(["*:root:both", "*:root:only_a", "*:root/sub"])?;
        let matcher_b = HierarchyMatcher::from_selector_strs([
            "*:root:both",
            "*:root:only_b",
            "*:root/sub:allowed",
        ])?;
        let blob_a = BlobMatcher(&matcher_a);
        let blob_b = BlobMatcher::from(&matcher_b);
        let filter = BlobFilter::IntersectAllowLists(&[blob_a, blob_b]);

        // Allowed by both `blob_a` and `blob_b`:
        assert!(filter.matches(&["root"], "both"));
        assert!(filter.matches(&["root", "sub"], "allowed"));
        // Allowed by `blob_a`, denied by `blob_b`:
        assert!(!filter.matches(&["root"], "only_a"));
        assert!(!filter.matches(&["root", "sub"], "denied_by_b"));
        // Denied by `blob_a`, allowed by `blob_b`:
        assert!(!filter.matches(&["root"], "only_b"));
        // Denied by both:
        assert!(!filter.matches(&["root"], "neither"));

        Ok(())
    }

    #[fuchsia::test]
    async fn snapshot_tree_defers_blob_reads_until_async_expansion() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        inspector.root().record_blob_property("keep", 4, |writer| {
            writer.write_at(0, b"data").unwrap();
        });
        inspector.root().record_blob_property("skip", 4, |writer| {
            writer.write_at(0, b"nope").unwrap();
        });
        inspector.root().record_blob_property("fail", 4, |_| {});
        inspector.root().record_blob_property("corrupt", 4, |_| {});

        let tree = FakeBlobTree::new(inspector)
            .with_blob_behavior("skip-1", FakeBlobBehavior::PanicsIfRead)
            .with_blob_behavior("fail-2", FakeBlobBehavior::NotFound)
            .with_blob_behavior("corrupt-3", FakeBlobBehavior::CorruptHeader);

        let counter = UintProperty::default();
        let _snapshot_tree = load_snapshot_tree(&tree, FAKE_TIMEOUT, &counter).await?;
        assert!(
            tree.read_blob_calls.lock().is_empty(),
            "SnapshotTree construction must not fetch blobs"
        );

        let expandable = ExpandableTree::load(&tree, FAKE_TIMEOUT, &counter).await?;
        assert!(
            tree.read_blob_calls.lock().is_empty(),
            "ExpandableTree::load must not fetch blobs eagerly"
        );

        let matcher =
            HierarchyMatcher::from_selector_strs(["*:root:keep", "*:root:fail", "*:root:corrupt"])?;
        let mut hierarchy = expandable
            .expand(
                FAKE_TIMEOUT,
                &counter,
                BlobFilter::IntersectAllowLists(&[BlobMatcher(&matcher)]),
            )
            .await?;

        assert_data_tree!(hierarchy, root: {
            keep: b"data".to_vec(),
        });
        hierarchy.missing.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            hierarchy
                .missing
                .iter()
                .map(|missing| (missing.name.as_str(), missing.reason.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("corrupt", MissingValueReason::LinkParseFailure),
                ("fail", MissingValueReason::LinkNotFound),
            ]
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn read_blob_properties_across_hierarchy() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        let root_blob = inspector.root().create_blob_property("root_blob", 19);
        root_blob.write_at(0, b"root_payload_19byte").unwrap();

        let child = inspector.root().create_child("child");
        let empty_blob = child.create_blob_property("empty_blob", 0);
        let large_payload: Vec<u8> = (0..4100).map(|i| (i % 251) as u8).collect();
        let large_blob = child.create_blob_property("large_blob", large_payload.len());
        large_blob.write_at(0, &large_payload).unwrap();

        inspector.root().record_lazy_child("lazy_child", || {
            async move {
                let lazy = Inspector::default();
                lazy.root().record_blob_property("lazy_blob", 7, |writer| {
                    writer.write_at(0, b"lazy123").unwrap();
                });
                Ok(lazy)
            }
            .boxed()
        });

        child.record_lazy_values("lazy_vals", || {
            async move {
                let inline = Inspector::default();
                inline.root().record_blob_property("inline_blob", 6, |writer| {
                    writer.write_at(0, b"inline").unwrap();
                });
                let sub = inline.root().create_child("inline_sub");
                sub.record_blob_property("sub_blob", 4, |writer| {
                    writer.write_at(0, b"deep").unwrap();
                });
                inline.root().record(sub);
                Ok(inline)
            }
            .boxed()
        });

        let hierarchy = read(&inspector).await?;
        assert!(hierarchy.missing.is_empty());
        assert_data_tree!(hierarchy, root: {
            root_blob: b"root_payload_19byte".to_vec(),
            child: {
                empty_blob: Vec::<u8>::new(),
                large_blob: large_payload,
                inline_blob: b"inline".to_vec(),
                inline_sub: {
                    sub_blob: b"deep".to_vec(),
                },
            },
            lazy_child: {
                lazy_blob: b"lazy123".to_vec(),
            },
        });

        drop((root_blob, empty_blob, large_blob, child));
        Ok(())
    }

    fn pre_fetch_filter_test_inspector() -> Inspector {
        let inspector = Inspector::default();
        inspector.root().record_int("unselected_int", 42);
        inspector.root().record_blob_property("unselected_root", 8, |writer| {
            writer.write_at(0, b"skip_roo").unwrap();
        });
        inspector.root().record_blob_property("selected_root", 8, |writer| {
            writer.write_at(0, b"keep_roo").unwrap();
        });

        let power = inspector.root().create_child("power");
        power.record_blob_property("events", 6, |writer| {
            writer.write_at(0, b"events").unwrap();
        });
        power.record_blob_property("debug_trace", 6, |writer| {
            writer.write_at(0, b"secret").unwrap();
        });
        inspector.root().record(power);

        inspector.root().record_lazy_child("lazy_node", || {
            async move {
                let lazy = Inspector::default();
                lazy.root().record_blob_property("wanted", 4, |writer| {
                    writer.write_at(0, b"want").unwrap();
                });
                lazy.root().record_blob_property("unwanted", 4, |writer| {
                    writer.write_at(0, b"nope").unwrap();
                });
                lazy.root().record_lazy_values("inline_sub_vals", || {
                    async move {
                        let sub_inline = Inspector::default();
                        let nested_child = sub_inline.root().create_child("nested_child");
                        nested_child.record_blob_property("nested_wanted", 5, |writer| {
                            writer.write_at(0, b"nwant").unwrap();
                        });
                        nested_child.record_blob_property("nested_unwanted", 5, |writer| {
                            writer.write_at(0, b"nnope").unwrap();
                        });
                        sub_inline.root().record(nested_child);
                        Ok(sub_inline)
                    }
                    .boxed()
                });
                Ok(lazy)
            }
            .boxed()
        });

        inspector.root().record_lazy_values("inline_vals", || {
            async move {
                let inline = Inspector::default();
                inline.root().record_blob_property("inline_wanted", 5, |writer| {
                    writer.write_at(0, b"iwant").unwrap();
                });
                inline.root().record_blob_property("inline_unwanted", 5, |writer| {
                    writer.write_at(0, b"inope").unwrap();
                });
                Ok(inline)
            }
            .boxed()
        });

        inspector
    }

    /// Wraps [`pre_fetch_filter_test_inspector`] so every unselected blob panics if `read_blob` is
    /// invoked on it.
    ///
    /// Note: in the main inspector, blob link IDs are 0..3; in each fresh lazy `Inspector`, blob
    /// link IDs start at 0 (`wanted-0`, `unwanted-1`, `nested_wanted-0`, `nested_unwanted-1`,
    /// `inline_wanted-0`, `inline_unwanted-1`).
    fn pre_fetch_filter_panicking_tree() -> FakeBlobTree {
        FakeBlobTree::new(pre_fetch_filter_test_inspector())
            .with_blob_behavior("unselected_root-0", FakeBlobBehavior::PanicsIfRead)
            .with_blob_behavior("debug_trace-3", FakeBlobBehavior::PanicsIfRead)
            .with_blob_behavior("unwanted-1", FakeBlobBehavior::PanicsIfRead)
            .with_blob_behavior("nested_unwanted-1", FakeBlobBehavior::PanicsIfRead)
            .with_blob_behavior("inline_unwanted-1", FakeBlobBehavior::PanicsIfRead)
    }

    #[fuchsia::test]
    async fn pre_fetch_blob_filter_allow_all_fetches_all_blobs() -> Result<(), anyhow::Error> {
        let tree = FakeBlobTree::new(pre_fetch_filter_test_inspector());
        let hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &UintProperty::default(),
            BlobFilter::AllowAll,
        )
        .await?;
        assert!(hierarchy.missing.is_empty());
        assert_eq!(tree.read_blob_calls.lock().len(), 10);
        Ok(())
    }

    #[fuchsia::test]
    async fn pre_fetch_blob_filter_intersect_allow_lists_empty_skips_all_blobs()
    -> Result<(), anyhow::Error> {
        let tree = pre_fetch_filter_panicking_tree();
        let hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &UintProperty::default(),
            BlobFilter::IntersectAllowLists(&[]),
        )
        .await?;
        assert!(hierarchy.missing.is_empty());
        assert!(tree.read_blob_calls.lock().is_empty());
        assert_data_tree!(hierarchy, root: {
            unselected_int: 42i64,
            power: {},
            lazy_node: {
                nested_child: {},
            },
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn pre_fetch_blob_filter_deny_all_skips_all_blobs() -> Result<(), anyhow::Error> {
        let tree = pre_fetch_filter_panicking_tree();
        let hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &UintProperty::default(),
            BlobFilter::DenyAll,
        )
        .await?;
        assert!(hierarchy.missing.is_empty());
        assert!(tree.read_blob_calls.lock().is_empty());
        assert_data_tree!(hierarchy, root: {
            unselected_int: 42i64,
            power: {},
            lazy_node: {
                nested_child: {},
            },
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn pre_fetch_blob_filter_intersect_allow_lists_single_matcher()
    -> Result<(), anyhow::Error> {
        let tree = pre_fetch_filter_panicking_tree();
        let counter = UintProperty::default();

        let single_matcher = HierarchyMatcher::from_selector_strs([
            "*:root/power:events",
            "*:root/lazy_node:wanted",
            "*:root/lazy_node/nested_child:nested_wanted",
        ])?;
        let single_hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &counter,
            BlobFilter::IntersectAllowLists(&[BlobMatcher(&single_matcher)]),
        )
        .await?;
        let filtered = filter_hierarchy(single_hierarchy, &single_matcher).expect("non-empty");
        assert!(filtered.missing.is_empty());
        assert_data_tree!(filtered, root: {
            power: {
                events: b"events".to_vec(),
            },
            lazy_node: {
                wanted: b"want".to_vec(),
                nested_child: {
                    nested_wanted: b"nwant".to_vec(),
                },
            },
        });
        let mut single_calls = tree.read_blob_calls.lock().clone();
        single_calls.sort();
        assert_eq!(single_calls, vec!["events-2", "nested_wanted-0", "wanted-0"]);

        // Non-matching selector skips all blobs and filters to `None`.
        tree.read_blob_calls.lock().clear();
        let empty_matcher = HierarchyMatcher::from_selector_strs(["*:root:does_not_exist"])?;
        let empty_hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &counter,
            BlobFilter::IntersectAllowLists(&[BlobMatcher(&empty_matcher)]),
        )
        .await?;
        assert_eq!(filter_hierarchy(empty_hierarchy, &empty_matcher), None);
        assert!(tree.read_blob_calls.lock().is_empty());

        Ok(())
    }

    #[fuchsia::test]
    async fn pre_fetch_blob_filter_intersect_allow_lists_multiple_matchers()
    -> Result<(), anyhow::Error> {
        let tree = pre_fetch_filter_panicking_tree();

        // Multi-matcher intersection (matching Archivist's static allowlist + dynamic client
        // selector pipeline):
        // - Allowed by BOTH (`allowlist` && `client_matcher`):
        //   `selected_root`, `inline_wanted`, `power/events`, `lazy_node/wanted`,
        //   `lazy_node/nested_child/nested_wanted` -> fetched and expanded.
        // - Allowed by `allowlist` (`*:root/power`), denied by `client_matcher`:
        //   `power/debug_trace` -> skipped pre-fetch.
        // - Denied by `allowlist`, allowed by `client_matcher`:
        //   `unselected_root`, `lazy_node/unwanted`, `lazy_node/nested_child/nested_unwanted` ->
        //   skipped pre-fetch.
        // - Denied by BOTH:
        //   `inline_unwanted` -> skipped pre-fetch.
        let allowlist = HierarchyMatcher::from_selector_strs([
            "*:root:selected_root",
            "*:root:inline_wanted",
            "*:root/power",
            "*:root/lazy_node:wanted",
            "*:root/lazy_node/nested_child:nested_wanted",
        ])?;
        let client_matcher = HierarchyMatcher::from_selector_strs([
            "*:root:selected_root",
            "*:root:unselected_root",
            "*:root:inline_wanted",
            "*:root/power:events",
            "*:root/lazy_node",
        ])?;

        let unfiltered_regular_hierarchy = read_with_timeout_and_blob_filter(
            &tree,
            FAKE_TIMEOUT,
            &UintProperty::default(),
            BlobFilter::IntersectAllowLists(&[
                BlobMatcher::from(&allowlist),
                BlobMatcher::from(&client_matcher),
            ]),
        )
        .await?;
        assert!(unfiltered_regular_hierarchy.missing.is_empty());
        assert_data_tree!(unfiltered_regular_hierarchy, root: {
            unselected_int: 42i64,
            selected_root: b"keep_roo".to_vec(),
            inline_wanted: b"iwant".to_vec(),
            power: {
                events: b"events".to_vec(),
            },
            lazy_node: {
                wanted: b"want".to_vec(),
                nested_child: {
                    nested_wanted: b"nwant".to_vec(),
                },
            },
        });

        let mut calls = tree.read_blob_calls.lock().clone();
        calls.sort();
        assert_eq!(
            calls,
            vec!["events-2", "inline_wanted-0", "nested_wanted-0", "selected_root-1", "wanted-0"]
        );

        Ok(())
    }

    #[fuchsia::test]
    async fn blob_missing_values_not_found_and_parse_failure() -> Result<(), anyhow::Error> {
        // 1. Dangling `LinkNodeDisposition::Blob` link with no backing blob entry.
        let dangling_inspector = Inspector::default();
        dangling_inspector.root().record_int("other", 1);
        if let Some(state) = dangling_inspector.state() {
            let mut state = state.try_lock().expect("lock state");
            state
                .allocate_link("dangling_blob", "dangling-404", LinkNodeDisposition::Blob, 0.into())
                .unwrap();
        }
        let dangling_hierarchy = read(&dangling_inspector).await?;
        assert_eq!(dangling_hierarchy.missing.len(), 1);
        assert_eq!(dangling_hierarchy.missing[0].reason, MissingValueReason::LinkNotFound);
        assert_eq!(dangling_hierarchy.missing[0].name, "dangling_blob");
        assert_data_tree!(dangling_hierarchy, root: {
            other: 1i64,
        });

        // When an unselected dangling blob link is filtered out pre-fetch, it does not leak into
        // `hierarchy.missing` as `MissingValueReason::LinkNotFound`.
        let other_matcher = HierarchyMatcher::from_selector_strs(["*:root:other"])?;
        let filtered_dangling = read_with_timeout_and_blob_filter(
            &dangling_inspector,
            FAKE_TIMEOUT,
            &UintProperty::default(),
            BlobFilter::IntersectAllowLists(&[BlobMatcher(&other_matcher)]),
        )
        .await?;
        let filtered_dangling =
            filter_hierarchy(filtered_dangling, &other_matcher).expect("other matched");
        assert!(filtered_dangling.missing.is_empty());
        assert_data_tree!(filtered_dangling, root: {
            other: 1i64,
        });

        // 2. `read_blob` returning `FailedToLoadBlob` (`LinkNotFound`) and corrupt header
        // (`LinkParseFailure`) without incrementing `timeout_counter`.
        let inspector = Inspector::default();
        inspector.root().record_blob_property("vanished", 8, |_| {});
        inspector.root().record_blob_property("corrupt", 8, |_| {});
        inspector.root().record_blob_property("healthy", 4, |writer| {
            writer.write_at(0, b"good").unwrap();
        });

        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);
        let tree = FakeBlobTree::new(inspector)
            .with_blob_behavior("vanished-0", FakeBlobBehavior::NotFound)
            .with_blob_behavior("corrupt-1", FakeBlobBehavior::CorruptHeader);

        let mut hierarchy = read_with_timeout(&tree, FAKE_TIMEOUT, &counter).await?;
        assert_data_tree!(instrumentation, root: { counter: 0u64 });

        hierarchy.missing.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(hierarchy.missing.len(), 2);
        assert_eq!(hierarchy.missing[0].name, "corrupt");
        assert_eq!(hierarchy.missing[0].reason, MissingValueReason::LinkParseFailure);
        assert_eq!(hierarchy.missing[1].name, "vanished");
        assert_eq!(hierarchy.missing[1].reason, MissingValueReason::LinkNotFound);
        assert_data_tree!(hierarchy, root: {
            healthy: b"good".to_vec(),
        });

        Ok(())
    }

    #[fuchsia::test]
    async fn hanging_blobs_time_out_concurrently() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        inspector.root().record_blob_property("hang_a", 8, |_| {});
        inspector.root().record_blob_property("hang_b", 8, |_| {});
        inspector.root().record_blob_property("ok_blob", 4, |writer| {
            writer.write_at(0, b"fine").unwrap();
        });

        let instrumentation = Inspector::default();
        let counter = instrumentation.root().create_uint("counter", 0);
        let tree = FakeBlobTree::new(inspector)
            .with_blob_behavior("hang_a-0", FakeBlobBehavior::Hangs)
            .with_blob_behavior("hang_b-1", FakeBlobBehavior::Hangs);

        let start = std::time::Instant::now();
        let mut hierarchy = read_with_timeout(&tree, FAKE_TIMEOUT, &counter).await?;
        let elapsed = start.elapsed();

        assert!(elapsed < 2 * FAKE_TIMEOUT, "took {elapsed:?}");
        assert_data_tree!(instrumentation, root: { counter: 2u64 });

        hierarchy.missing.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(hierarchy.missing.len(), 2);
        assert_eq!(hierarchy.missing[0].name, "hang_a");
        assert_eq!(hierarchy.missing[0].reason, MissingValueReason::Timeout);
        assert_eq!(hierarchy.missing[1].name, "hang_b");
        assert_eq!(hierarchy.missing[1].reason, MissingValueReason::Timeout);
        assert_data_tree!(hierarchy, root: {
            ok_blob: b"fine".to_vec(),
        });

        Ok(())
    }

    #[fuchsia::test]
    async fn tombstoned_ancestor_skips_blob_fetch() -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        inspector.root().record_int("alive", 7);

        let outer = inspector.root().create_child("outer");
        let inner = outer.create_child("inner");
        let orphaned_blob = inner.create_blob_property("orphaned", 8);
        orphaned_blob.write_at(0, b"deadbeef").unwrap();

        // Drop `outer` out of order while `inner` and `orphaned_blob` are still alive so `outer`'s
        // NODE_VALUE block becomes a TOMBSTONE while `orphaned_blob`'s LINK_VALUE block remains in
        // the VMO.
        drop(outer);

        let tree = FakeBlobTree::new(inspector)
            .with_blob_behavior("orphaned-0", FakeBlobBehavior::PanicsIfRead);

        let hierarchy = read(&tree).await?;
        assert!(hierarchy.missing.is_empty());
        assert!(tree.read_blob_calls.lock().is_empty());
        assert_data_tree!(hierarchy, root: {
            alive: 7i64,
        });

        drop((orphaned_blob, inner));
        Ok(())
    }

    #[fuchsia::test]
    async fn max_depth_boundary_skips_blob_fetch() -> Result<(), anyhow::Error> {
        // Verify end-to-end `read()` across the `MAX_EXPAND_DEPTH` boundary (depth 127 vs depth
        // 128) in a real `Inspector` VMO: depth 127 fetches and expands, while depth 128 skips
        // fetching the blob and reports `MaxDepthExceeded` for both blob and lazy child links.
        let inspector = Inspector::default();
        let mut nodes = Vec::with_capacity(MAX_EXPAND_DEPTH);
        for index in 1..MAX_EXPAND_DEPTH {
            let child =
                nodes.last().unwrap_or_else(|| inspector.root()).create_child(format!("n{index}"));
            nodes.push(child);
        }
        let node_at_127 = nodes.last().unwrap();
        node_at_127.record_blob_property("ok_at_127", 2, |writer| {
            writer.write_at(0, b"ok").unwrap();
        });

        let node_at_128 = node_at_127.create_child("n128");
        node_at_128.record_blob_property("exceeded_blob", 4, |writer| {
            writer.write_at(0, b"skip").unwrap();
        });
        node_at_128
            .record_lazy_child("exceeded_lazy", || async move { Ok(Inspector::default()) }.boxed());

        let tree = FakeBlobTree::new(inspector)
            .with_blob_behavior("exceeded_blob-1", FakeBlobBehavior::PanicsIfRead);
        let full_hierarchy = read(&tree).await?;
        assert_eq!(*tree.read_blob_calls.lock(), vec!["ok_at_127-0".to_string()]);

        let mut cursor = &full_hierarchy;
        for index in 1..MAX_EXPAND_DEPTH {
            let expected_name = format!("n{index}");
            cursor = cursor.children.iter().find(|c| c.name == expected_name).unwrap();
        }
        assert_eq!(cursor.properties, vec![Property::Bytes("ok_at_127".to_string(), b"ok".into())]);
        let leaf_128 = cursor.children.iter().find(|c| c.name == "n128").unwrap();
        let mut leaf_missing: Vec<_> =
            leaf_128.missing.iter().map(|m| (m.name.as_str(), m.reason.clone())).collect();
        leaf_missing.sort_by_key(|(name, _)| *name);
        assert_eq!(
            leaf_missing,
            vec![
                ("exceeded_blob", MissingValueReason::MaxDepthExceeded),
                ("exceeded_lazy", MissingValueReason::MaxDepthExceeded),
            ]
        );

        drop((node_at_128, nodes));
        Ok(())
    }

    #[fuchsia::test]
    async fn duplicate_blob_content_in_single_tree_records_link_not_found()
    -> Result<(), anyhow::Error> {
        let inspector = Inspector::default();
        inspector.root().record_blob_property("first", 5, |writer| {
            writer.write_at(0, b"hello").unwrap();
        });
        // Add a second blob link in the same tree pointing to the same content (`first-0`).
        if let Some(state) = inspector.state() {
            let mut state = state.try_lock().expect("lock state");
            state
                .allocate_link("duplicate", "first-0", LinkNodeDisposition::Blob, 0.into())
                .unwrap();
        }

        let tree = FakeBlobTree::new(inspector);
        let hierarchy = read(&tree).await?;

        assert_eq!(*tree.read_blob_calls.lock(), vec!["first-0".to_string()]);
        assert_eq!(hierarchy.missing.len(), 1);
        assert_eq!(hierarchy.missing[0].name, "duplicate");
        assert_eq!(hierarchy.missing[0].reason, MissingValueReason::LinkNotFound);
        assert_data_tree!(hierarchy, root: {
            first: b"hello".to_vec(),
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn identical_blob_content_across_lazy_trees_are_not_deduplicated()
    -> Result<(), anyhow::Error> {
        // Each fresh `Inspector` starts link IDs at 0, so the root tree, lazy child trees, and
        // inline lazy values all generate the same blob content identifier (`events-0`).
        let inspector = Inspector::default();
        inspector.root().record_blob_property("events", 6, |writer| {
            writer.write_at(0, b"parent").unwrap();
        });

        inspector.root().record_lazy_child("lazy_child", || {
            async move {
                let lazy = Inspector::default();
                lazy.root().record_blob_property("events", 5, |writer| {
                    writer.write_at(0, b"child").unwrap();
                });
                Ok(lazy)
            }
            .boxed()
        });

        inspector.root().record_lazy_child("lazy_sibling", || {
            async move {
                let sibling = Inspector::default();
                sibling.root().record_blob_property("events", 7, |writer| {
                    writer.write_at(0, b"sibling").unwrap();
                });
                Ok(sibling)
            }
            .boxed()
        });

        let inline_holder = inspector.root().create_child("inline_holder");
        inline_holder.record_lazy_values("lazy_vals", || {
            async move {
                let inline = Inspector::default();
                inline.root().record_blob_property("events", 6, |writer| {
                    writer.write_at(0, b"inline").unwrap();
                });
                Ok(inline)
            }
            .boxed()
        });
        inspector.root().record(inline_holder);

        let tree = FakeBlobTree::new(inspector);
        let hierarchy = read(&tree).await?;

        assert!(hierarchy.missing.is_empty());
        assert_eq!(
            *tree.read_blob_calls.lock(),
            vec![
                "events-0".to_string(),
                "events-0".to_string(),
                "events-0".to_string(),
                "events-0".to_string(),
            ]
        );
        assert_data_tree!(hierarchy, root: {
            events: b"parent".to_vec(),
            lazy_child: {
                events: b"child".to_vec(),
            },
            lazy_sibling: {
                events: b"sibling".to_vec(),
            },
            inline_holder: {
                events: b"inline".to_vec(),
            },
        });
        Ok(())
    }
}
