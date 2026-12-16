// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::sysfs::sysfs_not_found_handler;
use crate::task::CurrentTask;
use crate::vfs::pseudo::simple_file::{BytesFile, BytesFileOps};
use crate::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use crate::vfs::{
    DirEntry, DirectoryEntryType, FileOps, FileSystemHandle, FsNode, FsNodeFlags, FsNodeHandle,
    FsNodeInfo, FsNodeOps, FsStr, fs_node_impl_dir_readonly,
};
use devicetree::{Entry, FileRange, NodeRange, RawDevicetree};
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{error, ino_t};
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DevicetreePath {
    Root,
    Chosen,
    ChosenPlat,
    Other,
}

impl DevicetreePath {
    fn child(self, name: &FsStr) -> Self {
        let bytes: &[u8] = name;
        match (self, bytes) {
            (Self::Root, b"chosen") => Self::Chosen,
            (Self::Chosen, b"plat") => Self::ChosenPlat,
            _ => Self::Other,
        }
    }
}

/// Lazy sysfs directory node backed by a [`NodeRange`] within a mapped [`RawDevicetree`].
///
/// Child directories and property files are instantiated on demand during VFS lookup and cached by
/// `sysfs`'s `DirEntry` LRU cache without pinning nodes in memory.
///
/// Runtime `chmod`/`chown`/`security.selinux` mutations are not currently persisted across
/// `DirEntry` LRU eviction (static `genfscon` labels and `security-*` defaults are re-applied on
/// every lookup); persisting them is a general concern for lazy `kernfs`-style pseudo-filesystems.
pub(super) struct DevicetreeDirectory {
    fdt: Arc<RawDevicetree>,
    ino_base: ino_t,
    node: NodeRange,
    path: DevicetreePath,
}

impl DevicetreeDirectory {
    pub(super) fn new_root(fs: &FileSystemHandle, fdt: Arc<RawDevicetree>) -> FsNodeHandle {
        let ino_base = fs.allocate_ino_range(fdt.ino_slots()).start;
        let root_node = fdt.root_node();
        let root_ino = ino_base + u64::from(root_node.ino_offset());
        fs.create_node(
            root_ino,
            Self { fdt, ino_base, node: root_node, path: DevicetreePath::Root },
            FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
        )
    }
}

impl FsNodeOps for DevicetreeDirectory {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let entries = self
            .fdt
            .list_entries(self.node)
            .into_iter()
            .map(|(name, entry)| VecDirectoryEntry {
                entry_type: match entry {
                    Entry::Directory(_) => DirectoryEntryType::DIR,
                    Entry::File { .. } => DirectoryEntryType::REG,
                },
                name: name.into(),
                inode: Some(self.ino_base + u64::from(entry.ino_offset())),
            })
            .collect();
        Ok(VecDirectory::new_file(entries))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let Some(found) = self.fdt.lookup_entry(self.node, name) else {
            return if current_task.kernel().features.log_sysfs_lookup_misses {
                Err(sysfs_not_found_handler(entry, name))
            } else {
                error!(ENOENT)
            };
        };

        let fs = entry.node.fs();
        let ino = self.ino_base + u64::from(found.ino_offset());
        fs.get_or_create_node(ino, || {
            let (ops, info): (Box<dyn FsNodeOps>, FsNodeInfo) = match found {
                Entry::Directory(node) => (
                    Box::new(Self {
                        fdt: self.fdt.clone(),
                        ino_base: self.ino_base,
                        node,
                        path: self.path.child(name),
                    }),
                    FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
                ),
                Entry::File { range, .. } => {
                    // Security-prefixed devicetree properties are root-only with zero reported
                    // size so unprivileged callers cannot infer secret lengths via `stat()`.
                    let is_security = name.starts_with(b"security-");
                    let pad_u32 = self.path == DevicetreePath::ChosenPlat
                        && name == b"product"
                        && range.size() < 4;
                    let file_mode =
                        if is_security { mode!(IFREG, 0o400) } else { mode!(IFREG, 0o444) };
                    let mut info = FsNodeInfo::new(file_mode, FsCred::root());
                    if !is_security {
                        info.size = if pad_u32 { 4 } else { range.size() };
                    }
                    let ops: Box<dyn FsNodeOps> = if pad_u32 {
                        let bytes = range.read(&self.fdt);
                        let mut padded = vec![0u8; 4];
                        padded[4 - bytes.len()..].copy_from_slice(&bytes);
                        Box::new(BytesFile::new_node(padded))
                    } else {
                        Box::new(BytesFile::new_node(DevicetreePropertyFile {
                            fdt: self.fdt.clone(),
                            range,
                        }))
                    };
                    (ops, info)
                }
            };
            Ok(FsNode::new_uncached(ino, ops, &fs, info, FsNodeFlags::empty()))
        })
    }
}

struct DevicetreePropertyFile {
    fdt: Arc<RawDevicetree>,
    range: FileRange,
}

impl BytesFileOps for DevicetreePropertyFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(self.range.read(&self.fdt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::sysfs::get_sysfs;
    use crate::task::KernelFeatures;
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_with_features_and_run};
    use crate::vfs::buffers::VecOutputBuffer;
    use crate::vfs::{LookupContext, NamespaceNode};
    use starnix_uapi::errno;
    use starnix_uapi::open_flags::OpenFlags;

    fn mount_devicetree(current_task: &CurrentTask, fdt: Arc<RawDevicetree>) -> NamespaceNode {
        let kernel = current_task.kernel();
        let sysfs = get_sysfs(kernel);
        kernel.device_registry.objects.root.edit(&sysfs, |dir| {
            dir.subdir("firmware", 0o755, |dir| {
                dir.subdir("devicetree", 0o755, |dir| {
                    dir.node("base".into(), DevicetreeDirectory::new_root(&sysfs, fdt.clone()));
                });
            });
        });
        NamespaceNode::new_anonymous(sysfs.root().clone())
    }

    /// Mounts a minimal empty-root FDT at `/sys/firmware/devicetree/base` (which exposes the
    /// synthesized `name` file) and returns sysfs's root.
    fn mount_empty_devicetree(current_task: &CurrentTask) -> NamespaceNode {
        // Minimal valid v17 FDT: 40-byte header + 16-byte empty mem_rsvmap + 16-byte empty root.
        let words: [u32; 18] = [
            0xd00dfeed, 72, 56, 72, 40, 17, 16, 0, 0, 16, // header
            0, 0, 0, 0, // mem_rsvmap terminator
            1, 0, 2, 9, // FDT_BEGIN_NODE, "", FDT_END_NODE, FDT_END
        ];
        let image: Vec<u8> = words.into_iter().flat_map(u32::to_be_bytes).collect();
        let vmo = zx::Vmo::create(image.len() as u64).expect("create minimal DTB VMO");
        vmo.write(&image, 0).expect("write minimal DTB VMO");
        let fdt = Arc::new(RawDevicetree::from_vmo(&vmo, image.len()).expect("parse minimal DTB"));
        mount_devicetree(current_task, fdt)
    }

    fn lookup_sysfs(
        current_task: &CurrentTask,
        sysfs_root: &NamespaceNode,
        path: &str,
    ) -> Result<NamespaceNode, Errno> {
        current_task.lookup_path(&mut LookupContext::default(), sysfs_root.clone(), path.into())
    }

    /// Lazy devicetree nodes must not be pinned in memory: with dcache disabled, dropping all
    /// handles frees the `FsNode`, and re-looking it up recreates it with the same `ino`.
    #[::fuchsia::test]
    async fn evicts_unreferenced_nodes_and_preserves_ino() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let sysfs_root = mount_empty_devicetree(current_task);
                let (first_ino, weak_node) = {
                    let node =
                        lookup_sysfs(current_task, &sysfs_root, "firmware/devicetree/base/name")
                            .expect("initial lookup");
                    (node.entry.node.ino, Arc::downgrade(&node.entry.node))
                };

                current_task.trigger_delayed_releaser();
                assert!(weak_node.upgrade().is_none(), "FsNode should drop when evicted");

                let recreated =
                    lookup_sysfs(current_task, &sysfs_root, "firmware/devicetree/base/name")
                        .expect("re-lookup after eviction");
                assert_eq!(recreated.entry.node.ino, first_ino);
            },
            KernelFeatures { dirent_cache_size: 0, ..Default::default() },
        )
        .await;
    }

    /// With sysfs's LRU dcache enabled, looked-up devicetree `FsNode`s stay cached across lookups.
    #[::fuchsia::test]
    async fn retains_looked_up_nodes_in_dcache_lru() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let sysfs_root = mount_empty_devicetree(current_task);
                let weak_cached = {
                    let node =
                        lookup_sysfs(current_task, &sysfs_root, "firmware/devicetree/base/name")
                            .expect("initial lookup");
                    Arc::downgrade(&node.entry.node)
                };

                current_task.trigger_delayed_releaser();
                let cached =
                    weak_cached.upgrade().expect("LRU dcache should retain looked-up FsNode");
                let repeated =
                    lookup_sysfs(current_task, &sysfs_root, "firmware/devicetree/base/name")
                        .expect("cached re-lookup");
                assert!(Arc::ptr_eq(&cached, &repeated.entry.node));
            },
            KernelFeatures { dirent_cache_size: 32, ..Default::default() },
        )
        .await;
    }

    /// Missing lookups under `/sys/firmware/devicetree/base` are recorded in Inspect only when
    /// `log_sysfs_lookup_misses` is enabled.
    #[::fuchsia::test]
    async fn logs_missing_devicetree_lookups_to_inspect() {
        for (log_sysfs_lookup_misses, name) in
            [(false, "missing_dt_when_disabled"), (true, "missing_dt_when_enabled")]
        {
            spawn_kernel_with_features_and_run(
                async move |current_task| {
                    let sysfs_root = mount_empty_devicetree(current_task);
                    let path = format!("firmware/devicetree/base/{name}");
                    let res = lookup_sysfs(current_task, &sysfs_root, &path);
                    assert_eq!(res.err(), Some(errno!(ENOENT)));
                },
                KernelFeatures { log_sysfs_lookup_misses, ..Default::default() },
            )
            .await;

            let inspector =
                starnix_logging::track_stub_lazy_node_callback().await.expect("lazy node callback");
            let hierarchy = fuchsia_inspect::reader::read(&inspector).await.expect("read inspect");
            let expected = format!(
                r#"Looking for {name} in DirEntry {{ fs: "sysfs", path: "/firmware/devicetree/base" }}"#
            );
            assert_eq!(hierarchy.get_child(&expected).is_some(), log_sysfs_lookup_misses);
        }
    }

    /// Short `/chosen/plat/product` values (e.g. 0..3 bytes from FDT or bootloader files) are
    /// zero-left-padded to 4 bytes, whereas longer values are preserved untouched.
    #[::fuchsia::test]
    async fn pads_short_chosen_plat_product_to_u32_cell() {
        for (raw, expected) in [
            (vec![0x80], vec![0, 0, 0, 0x80]),
            (vec![], vec![0, 0, 0, 0]),
            (vec![0, 0, 0, 0x80], vec![0, 0, 0, 0x80]),
            (vec![1, 2, 3, 4, 5], vec![1, 2, 3, 4, 5]),
        ] {
            spawn_kernel_and_run(async move |current_task| {
                let fdt = Arc::new(RawDevicetree::from_overlay(
                    &["chosen", "plat"],
                    vec![("product".to_string(), raw)],
                ));
                let sysfs_root = mount_devicetree(current_task, fdt);
                let node = lookup_sysfs(
                    current_task,
                    &sysfs_root,
                    "firmware/devicetree/base/chosen/plat/product",
                )
                .expect("lookup /chosen/plat/product");
                assert_eq!(node.entry.node.info().size, expected.len());
                let file = node.open(current_task, OpenFlags::RDONLY).expect("open product");
                let mut buf = VecOutputBuffer::new(16);
                let n = file.read(current_task, &mut buf).expect("read product");
                let mut bytes: Vec<u8> = buf.into();
                bytes.truncate(n);
                assert_eq!(bytes, expected);
            })
            .await;
        }
    }
}
