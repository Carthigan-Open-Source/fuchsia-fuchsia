// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, anyhow};
use fidl_fuchsia_io::{self as fio, DirectoryProxy, PERM_READABLE};
use fuchsia_fs::directory::{DirEntry, DirentKind, open_directory, open_file, parse_dir_entries};
use fuchsia_inspect::{InspectorIntrospectionExt, Property as _};
use futures::{FutureExt, TryFutureExt};

/// Maximum directory nesting depth traversed when collecting tree size metrics.
/// Depth 0 is the root data directory; directories deeper than this limit are not descended into.
const MAX_TREE_DEPTH: usize = 64;

pub fn register_stats(root: &fuchsia_inspect::Node, data_dir: DirectoryProxy) {
    root.record_lazy_child("data_stats", move || {
        let data_dir = Clone::clone(&data_dir);
        async move {
            let inspector = fuchsia_inspect::Inspector::default();
            let root = inspector.root();

            // Filesystem info stats
            let stats_node = root.create_child("stats");
            record_filesystem_info(&stats_node, &data_dir).await?;
            root.record(stats_node);

            // Tree size stats
            let tree_size_node = root.create_child("data");
            record_tree_size(&inspector, &tree_size_node, &data_dir).await?;
            root.record(tree_size_node);

            Ok(inspector)
        }
        .or_else(|e: Error| async move {
            let inspector = fuchsia_inspect::Inspector::default();
            let root = inspector.root();
            root.record_string(
                "error",
                format!("Failed to collect fshost inspect metrics: {:?}", e),
            );
            Ok(inspector)
        })
        .boxed()
    });
}

/// Records filesystem information
async fn record_filesystem_info(
    stats_node: &fuchsia_inspect::Node,
    data_dir: &DirectoryProxy,
) -> Result<(), Error> {
    let (status, info_wrapped) =
        data_dir.query_filesystem().await.context("Transport error on query_filesystem")?;
    zx::Status::ok(status).context("query_filesystem failed")?;
    let info = info_wrapped.ok_or_else(|| anyhow!("failed to get filesystem info"))?;
    stats_node.record_uint("fvm_free_bytes", info.free_shared_pool_bytes);
    stats_node.record_uint("allocated_inodes", info.total_nodes);
    stats_node.record_uint("used_inodes", info.used_nodes);
    // Total bytes is the size of the partition plus the size it could conceivably grow into.
    // TODO(https://fxbug.dev/42165435): Remove this misleading metric.
    stats_node.record_uint("total_bytes", info.total_bytes + info.free_shared_pool_bytes);
    stats_node.record_uint("allocated_bytes", info.total_bytes);
    stats_node.record_uint("used_bytes", info.used_bytes);
    Ok(())
}

/// Reads the next non-empty batch of directory entries (excluding "." and ".."), returning
/// `Ok(None)` when the end of the directory stream is reached.
async fn read_next_dirents(dir_proxy: &DirectoryProxy) -> Result<Option<Vec<DirEntry>>, Error> {
    loop {
        let (status, buf) =
            dir_proxy.read_dirents(fio::MAX_BUF).await.context("read_dirents transport error")?;
        zx::Status::ok(status).context("read_dirents failed")?;
        if buf.is_empty() {
            return Ok(None);
        }
        let mut entries = Vec::new();
        for entry in parse_dir_entries(&buf) {
            let entry = entry.context("failed to decode dirent")?;
            if entry.name != "." && entry.name != ".." {
                entries.push(entry);
            }
        }
        if !entries.is_empty() {
            return Ok(Some(entries));
        }
    }
}

struct TreeSizeProperties {
    content_size: fuchsia_inspect::UintProperty,
    storage_size: fuchsia_inspect::UintProperty,
}

impl TreeSizeProperties {
    fn create(node: &fuchsia_inspect::Node) -> Self {
        Self {
            content_size: node.create_uint(TreeSize::CONTENT_SIZE_PROP_NAME, 0),
            storage_size: node.create_uint(TreeSize::STORAGE_SIZE_PROP_NAME, 0),
        }
    }

    fn record(self, total: &TreeSize, owner: &fuchsia_inspect::Node) {
        self.content_size.set(total.content_size);
        self.storage_size.set(total.storage_size);
        owner.record(self.content_size);
        owner.record(self.storage_size);
    }
}

struct DirFrame {
    node: fuchsia_inspect::Node,
    props: TreeSizeProperties,
    dir_proxy: DirectoryProxy,
    pending_entries: std::vec::IntoIter<DirEntry>,
    total: TreeSize,
}

impl DirFrame {
    fn new(
        node: fuchsia_inspect::Node,
        props: TreeSizeProperties,
        dir_proxy: DirectoryProxy,
    ) -> Self {
        Self {
            node,
            props,
            dir_proxy,
            pending_entries: Vec::new().into_iter(),
            total: TreeSize::default(),
        }
    }

    async fn next_entry(&mut self) -> Result<Option<DirEntry>, Error> {
        if let Some(entry) = self.pending_entries.next() {
            return Ok(Some(entry));
        }
        match read_next_dirents(&self.dir_proxy).await? {
            Some(entries) => {
                self.pending_entries = entries.into_iter();
                Ok(self.pending_entries.next())
            }
            None => Ok(None),
        }
    }
}

/// Records metrics for the size of each file/directory in the data filesystem's directory hierarchy
async fn record_tree_size(
    inspector: &fuchsia_inspect::Inspector,
    root_node: &fuchsia_inspect::Node,
    dir_proxy: &DirectoryProxy,
) -> Result<TreeSize, Error> {
    record_tree_size_with_max_depth(inspector, root_node, dir_proxy, MAX_TREE_DEPTH).await
}

async fn record_tree_size_with_max_depth(
    inspector: &fuchsia_inspect::Inspector,
    root_node: &fuchsia_inspect::Node,
    root_dir: &DirectoryProxy,
    max_depth: usize,
) -> Result<TreeSize, Error> {
    // Open an independent connection so concurrent Inspect snapshots do not share a seek cursor.
    let root_dir = fuchsia_fs::directory::clone(root_dir).context("clone root_dir failed")?;
    let initial_failed_allocations = inspector.stats().map_or(0, |stats| stats.failed_allocations);
    let vmo_exhausted = || {
        inspector.stats().is_none_or(|stats| stats.failed_allocations > initial_failed_allocations)
    };

    // Reserve root properties up front so `size`, `storage_size`, and `truncated` remain
    // populated even if the Inspect VMO fills up during traversal.
    let truncated_prop = root_node.create_bool("truncated", true);
    let root_props = TreeSizeProperties::create(root_node);
    if vmo_exhausted() {
        root_props.record(&TreeSize::default(), root_node);
        root_node.record(truncated_prop);
        return Ok(TreeSize::default());
    }

    let mut stack = vec![DirFrame::new(root_node.clone_weak(), root_props, root_dir)];
    let mut truncated = false;
    let mut root_total = TreeSize::default();

    let mut finish_frame = |stack: &mut Vec<DirFrame>| {
        if let Some(finished) = stack.pop() {
            finished.props.record(&finished.total, &finished.node);
            if let Some(parent) = stack.last_mut() {
                parent.total += finished.total;
                // Record child nodes directly on `root_node` rather than nesting them inside
                // `parent.node`'s ValueList so dropping the temporary Inspector is iterative
                // rather than recursive in tree depth.
                root_node.record(finished.node);
            } else {
                root_total = finished.total;
            }
        }
    };

    while let Some(frame) = stack.last_mut() {
        let Some(dir_entry) = frame.next_entry().await? else {
            finish_frame(&mut stack);
            continue;
        };

        match dir_entry.kind {
            DirentKind::File => {
                let child = frame.node.create_child(&dir_entry.name);
                let props = TreeSizeProperties::create(&child);
                if vmo_exhausted() {
                    drop(props);
                    drop(child);
                    truncated = true;
                    break;
                }
                let file_proxy =
                    open_file(&frame.dir_proxy, &dir_entry.name, PERM_READABLE).await?;
                let (_, immutable_attributes) = file_proxy
                    .get_attributes(
                        fio::NodeAttributesQuery::CONTENT_SIZE
                            | fio::NodeAttributesQuery::STORAGE_SIZE,
                    )
                    .await?
                    .map_err(zx::Status::err_from_raw)?;
                let size: TreeSize = immutable_attributes.into();
                props.record(&size, &child);
                root_node.record(child);
                frame.total += size;
            }
            DirentKind::Directory => {
                if stack.len() > max_depth {
                    truncated = true;
                    continue;
                }
                let frame = stack.last().expect("stack is non-empty");
                let child = frame.node.create_child(&dir_entry.name);
                let props = TreeSizeProperties::create(&child);
                if vmo_exhausted() {
                    drop(props);
                    drop(child);
                    truncated = true;
                    break;
                }
                let directory_proxy =
                    open_directory(&frame.dir_proxy, &dir_entry.name, PERM_READABLE)
                        .await
                        .context("open_directory failed")?;
                stack.push(DirFrame::new(child, props, directory_proxy));
            }
            _ => continue,
        }
    }

    while !stack.is_empty() {
        finish_frame(&mut stack);
    }
    if truncated {
        root_node.record(truncated_prop);
    } else {
        drop(truncated_prop);
    }
    Ok(root_total)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TreeSize {
    content_size: u64,
    storage_size: u64,
}

impl TreeSize {
    // NOTE: Use caution when changing the names of these Inspect properties, there may be out of
    // tree users depending on these values.
    const CONTENT_SIZE_PROP_NAME: &'static str = "size";
    const STORAGE_SIZE_PROP_NAME: &'static str = "storage_size";
}

impl From<fio::ImmutableNodeAttributes> for TreeSize {
    fn from(value: fio::ImmutableNodeAttributes) -> Self {
        Self {
            content_size: value.content_size.unwrap_or_default(),
            storage_size: value.storage_size.unwrap_or_default(),
        }
    }
}

impl std::ops::AddAssign for TreeSize {
    fn add_assign(&mut self, rhs: Self) {
        self.content_size = self.content_size.saturating_add(rhs.content_size);
        self.storage_size = self.storage_size.saturating_add(rhs.storage_size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_inspect::InspectorConfig;
    use fuchsia_inspect::reader::{Property, read};
    use std::sync::Arc;
    use vfs::ExecutionScope;
    use vfs::directory::helper::DirectlyMutable;
    use vfs::directory::immutable::Simple;

    async fn collect_tree_size_with_inspector(
        dir: Arc<Simple>,
        inspector: fuchsia_inspect::Inspector,
        max_depth: usize,
    ) -> (TreeSize, fuchsia_inspect::Inspector) {
        let scope = ExecutionScope::new();
        let proxy = vfs::directory::serve_read_only(dir, scope.clone());
        let data_node = inspector.root().create_child("data");
        let total = record_tree_size_with_max_depth(&inspector, &data_node, &proxy, max_depth)
            .await
            .expect("record_tree_size_with_max_depth failed");
        inspector.root().record(data_node);
        drop(proxy);
        scope.shutdown();
        scope.wait().await;
        (total, inspector)
    }

    #[fuchsia::test]
    async fn record_tree_size_nested_hierarchy() {
        let dir = vfs::pseudo_directory! {
            "root_file" => vfs::file::read_only("hello"),
            "sub" => vfs::pseudo_directory! {
                "nested_file" => vfs::file::read_only("world!"),
                "empty_dir" => vfs::pseudo_directory! {},
            },
            "ignored_service" => vfs::service::endpoint(|_, _| {}),
        };
        let scope = ExecutionScope::new();
        let proxy = vfs::directory::serve_read_only(dir, scope.clone());

        let inspector = fuchsia_inspect::Inspector::default();
        let data_node = inspector.root().create_child("data");
        let total = record_tree_size(&inspector, &data_node, &proxy)
            .await
            .expect("record_tree_size failed");
        inspector.root().record(data_node);

        assert_eq!(total, TreeSize { content_size: 11, storage_size: 11 });

        let hierarchy = read(&inspector).await.expect("read inspect hierarchy");
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "size"]),
            Some(&Property::Uint("size".to_string(), 11)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "storage_size"]),
            Some(&Property::Uint("storage_size".to_string(), 11)),
        );
        assert_eq!(hierarchy.get_property_by_path(&["data", "truncated"]), None);
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "root_file", "size"]),
            Some(&Property::Uint("size".to_string(), 5)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sub", "size"]),
            Some(&Property::Uint("size".to_string(), 6)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sub", "nested_file", "size"]),
            Some(&Property::Uint("size".to_string(), 6)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sub", "empty_dir", "size"]),
            Some(&Property::Uint("size".to_string(), 0)),
        );
        assert!(hierarchy.get_child_by_path(&["data", "ignored_service"]).is_none());

        drop(proxy);
        scope.shutdown();
        scope.wait().await;
    }

    #[fuchsia::test]
    async fn record_tree_size_deep_chain_no_stack_overflow() {
        const DEPTH: usize = 2_000;
        let mut dirs = Vec::with_capacity(DEPTH + 1);
        dirs.push(vfs::pseudo_directory! {});
        for _ in 0..DEPTH {
            let child = vfs::pseudo_directory! {};
            dirs.last().unwrap().add_entry("d", child.clone()).unwrap();
            dirs.push(child);
        }
        dirs.last().unwrap().add_entry("leaf", vfs::file::read_only("abcde")).unwrap();

        let inspector =
            fuchsia_inspect::Inspector::new(InspectorConfig::default().size(1024 * 1024));
        let (total, inspector) =
            collect_tree_size_with_inspector(dirs[0].clone(), inspector, DEPTH + 1).await;

        assert_eq!(total, TreeSize { content_size: 5, storage_size: 5 });

        // Dropping the inspector with a 2,000-deep node hierarchy must not overflow the stack.
        drop(inspector);

        // Break nested Arc links iteratively so tearing down the test fixture does not recurse.
        for dir in dirs.into_iter().rev() {
            let _ = dir.remove_entry("d", true);
        }
    }

    #[fuchsia::test]
    async fn record_tree_size_depth_limit() {
        let dir = vfs::pseudo_directory! {
            "deep" => vfs::pseudo_directory! {
                "level2" => vfs::pseudo_directory! {
                    "level2_file" => vfs::file::read_only("1234"),
                    "too_deep" => vfs::pseudo_directory! {
                        "hidden_file" => vfs::file::read_only("999999"),
                    },
                },
            },
            "sibling" => vfs::pseudo_directory! {
                "ok_file" => vfs::file::read_only("ab"),
            },
        };
        let (total, inspector) =
            collect_tree_size_with_inspector(dir, fuchsia_inspect::Inspector::default(), 2).await;

        assert_eq!(total, TreeSize { content_size: 6, storage_size: 6 });

        let hierarchy = read(&inspector).await.expect("read inspect hierarchy");
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "truncated"]),
            Some(&Property::Bool("truncated".to_string(), true)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "deep", "level2", "level2_file", "size"]),
            Some(&Property::Uint("size".to_string(), 4)),
        );
        assert!(hierarchy.get_child_by_path(&["data", "deep", "level2", "too_deep"]).is_none());
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sibling", "ok_file", "size"]),
            Some(&Property::Uint("size".to_string(), 2)),
        );
    }

    #[fuchsia::test]
    async fn record_tree_size_vmo_full() {
        const FILE_COUNT: usize = 100;
        let sub = vfs::pseudo_directory! {};
        for i in 0..FILE_COUNT {
            sub.add_entry(format!("file_{i:03}"), vfs::file::read_only("abcd")).unwrap();
        }
        let dir = vfs::pseudo_directory! {
            "sub" => sub,
        };

        // Use a minimal 4 KiB Inspect VMO so the 100 uniquely-named files exhaust the VMO
        // mid-traversal while `"sub"` is still open on the stack.
        let inspector = fuchsia_inspect::Inspector::new(InspectorConfig::default().size(4096));
        let (total, inspector) =
            collect_tree_size_with_inspector(dir, inspector, MAX_TREE_DEPTH).await;

        assert!(total.content_size > 0);
        assert!(total.content_size < (FILE_COUNT as u64) * 4);
        assert_eq!(total.content_size, total.storage_size);

        let hierarchy = read(&inspector).await.expect("read inspect hierarchy");
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "truncated"]),
            Some(&Property::Bool("truncated".to_string(), true)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "size"]),
            Some(&Property::Uint("size".to_string(), total.content_size)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "storage_size"]),
            Some(&Property::Uint("storage_size".to_string(), total.storage_size)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sub", "size"]),
            Some(&Property::Uint("size".to_string(), total.content_size)),
        );
        assert_eq!(
            hierarchy.get_property_by_path(&["data", "sub", "storage_size"]),
            Some(&Property::Uint("storage_size".to_string(), total.storage_size)),
        );

        let sub_node = hierarchy.get_child_by_path(&["data", "sub"]).expect("sub node present");
        assert!(!sub_node.children.is_empty());
        for file_node in &sub_node.children {
            assert_eq!(
                file_node.get_property("size"),
                Some(&Property::Uint("size".to_string(), 4)),
            );
            assert_eq!(
                file_node.get_property("storage_size"),
                Some(&Property::Uint("storage_size".to_string(), 4)),
            );
        }
    }

    #[fuchsia::test]
    async fn record_tree_size_sequential_and_concurrent_snapshots() {
        let dir = vfs::pseudo_directory! {
            "a" => vfs::pseudo_directory! {
                "f1" => vfs::file::read_only("hello"),
                "f2" => vfs::file::read_only("world!"),
            },
            "b" => vfs::pseudo_directory! {
                "f3" => vfs::file::read_only("1234"),
            },
            "root_file" => vfs::file::read_only("xy"),
        };
        let scope = ExecutionScope::new();
        let proxy = vfs::directory::serve_read_only(dir, scope.clone());

        async fn snapshot(
            proxy: &DirectoryProxy,
        ) -> (TreeSize, fuchsia_inspect::reader::DiagnosticsHierarchy) {
            let inspector = fuchsia_inspect::Inspector::default();
            let data_node = inspector.root().create_child("data");
            let total = record_tree_size(&inspector, &data_node, proxy)
                .await
                .expect("record_tree_size failed");
            inspector.root().record(data_node);
            let mut hierarchy = read(&inspector).await.expect("read inspect hierarchy");
            hierarchy.sort();
            (total, hierarchy)
        }

        let expected_total = TreeSize { content_size: 17, storage_size: 17 };

        // Sequential snapshots on the same DirectoryProxy must not exhaust each other's cursor.
        let (total_1, hierarchy_1) = snapshot(&proxy).await;
        let (total_2, hierarchy_2) = snapshot(&proxy).await;
        assert_eq!(total_1, expected_total);
        assert_eq!(total_2, expected_total);
        assert_eq!(hierarchy_1, hierarchy_2);

        // Concurrent snapshots on the same DirectoryProxy must return identical results.
        let ((total_c1, hierarchy_c1), (total_c2, hierarchy_c2), (total_c3, hierarchy_c3)) =
            futures::join!(snapshot(&proxy), snapshot(&proxy), snapshot(&proxy));
        assert_eq!(total_c1, expected_total);
        assert_eq!(total_c2, expected_total);
        assert_eq!(total_c3, expected_total);
        assert_eq!(hierarchy_c1, hierarchy_1);
        assert_eq!(hierarchy_c2, hierarchy_1);
        assert_eq!(hierarchy_c3, hierarchy_1);

        drop(proxy);
        scope.shutdown();
        scope.wait().await;
    }
}
