// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::security;
use starnix_core::task::{Cgroup, CgroupOps, CgroupRoot, CgroupV1Key, ControllerType, CurrentTask};
use starnix_core::vfs::{
    CacheMode, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsNodeHandle,
    FsNodeInfo, FsStr,
};
use starnix_logging::log_warn;
use starnix_sync::{CgroupDirectoryNodesLock, LockDepMutex};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::{CGROUP_SUPER_MAGIC, CGROUP2_SUPER_MAGIC, errno, error, mode, statfs};

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::directory::CgroupDirectory;

pub struct CgroupV1Fs {
    /// Root cgroup of this hierarchy, held to keep the hierarchy alive while mounted.
    _root: Arc<CgroupRoot>,

    /// All non-root directory nodes of the filesystem. Held to keep the [`DirectoryNodes`]
    /// allocation alive while [`CgroupDirectory`] nodes hold `Weak` references to it.
    _dir_nodes: Arc<DirectoryNodes>,

    /// Name of this filesystem, which is also the name of the cgroup v1 hierarchy.
    /// E.g., "cgroup" or "cpuset".
    name: &'static FsStr,
}

impl CgroupV1Fs {
    pub fn new_fs(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_inner(current_task, options, b"cgroup".into())
    }

    pub fn new_fs_cpuset(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_inner(current_task, options, b"cpuset".into())
    }

    fn new_fs_inner(
        current_task: &CurrentTask,
        options: FileSystemOptions,
        fs_name: &'static FsStr,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();

        let mut params = options.params.clone();
        // Eat LSM/SELinux options (like `context=`) before running validation. Android's
        // `libprocessgroup` mounts cgroups with these options. If they are not stripped
        // by an active LSM, they would be treated as invalid controllers and fail the
        // strict validation below.
        let _ = security::sb_eat_lsm_opts(kernel, &mut params)?;

        let name = params.get(b"name").map(|n| String::from_utf8_lossy(n.as_ref()).to_string());

        let mut controllers = BTreeSet::new();
        for key in params.keys() {
            let key_str = String::from_utf8_lossy(key.as_ref());
            if let Ok(controller) = key_str.parse::<ControllerType>() {
                controllers.insert(controller);
            } else {
                // Ignore common cgroup options that we don't support yet to avoid spamming warnings.
                // TODO(https://fxbug.dev/322255433): Support these options.
                if key_str != "name"
                    && key_str != "none"
                    && key_str != "noprefix"
                    && key_str != "cpuset_v2_mode"
                    && key_str != "clone_children"
                {
                    log_warn!("cgroup v1: invalid controller or option: {}", key_str);
                }
                continue;
            }
        }

        if params.get(b"none").is_some() && !controllers.is_empty() {
            return error!(EINVAL);
        }

        if fs_name == b"cpuset" {
            // cpuset filesystem only allows cpuset controller.
            if !controllers.is_empty()
                && (controllers.len() > 1 || !controllers.contains(&ControllerType::Cpuset))
            {
                return error!(EINVAL);
            }
            controllers.insert(ControllerType::Cpuset);
        }

        if controllers.is_empty() && name.is_none() {
            log_warn!("Mounting cgroup v1 without controllers or name is not supported");
            return error!(EINVAL);
        }

        let root = kernel.cgroups.get_or_create_cgroup1(&controllers, name.as_deref())?;

        let hierarchy_key = CgroupV1Key { controllers, name };

        let dir_nodes = DirectoryNodes::new(CgroupVersion::V1(hierarchy_key));
        let fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            CgroupV1Fs { _dir_nodes: dir_nodes.clone(), _root: root.clone(), name: fs_name },
            options,
        )?;
        let root_dir = CgroupDirectory::new_root(Arc::downgrade(&root), &fs, &dir_nodes);
        let root_ino = fs.allocate_ino();
        fs.create_root_with_info(
            root_ino,
            root_dir,
            FsNodeInfo::new(mode!(IFDIR, 0o555), FsCred::root()),
        );

        // Populate existing child cgroups if any (e.g. on remount).
        dir_nodes.populate_from_root(&fs, &root, FsCred::root())?;

        Ok(fs)
    }
}
impl FileSystemOps for CgroupV1Fs {
    fn name(&self) -> &'static FsStr {
        self.name
    }
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(CGROUP_SUPER_MAGIC))
    }
}

pub struct CgroupV2Fs {
    /// All non-root directory nodes of the filesystem. Held to keep the [`DirectoryNodes`]
    /// allocation alive while [`CgroupDirectory`] nodes hold `Weak` references to it.
    _dir_nodes: Arc<DirectoryNodes>,
}

impl CgroupV2Fs {
    pub fn new_fs(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();
        let dir_nodes = DirectoryNodes::new(CgroupVersion::V2);
        let fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            CgroupV2Fs { _dir_nodes: dir_nodes.clone() },
            options,
        )?;
        let root_dir =
            CgroupDirectory::new_root(Arc::downgrade(&kernel.cgroups.cgroup2), &fs, &dir_nodes);
        let root_ino = fs.allocate_ino();
        fs.create_root_with_info(
            root_ino,
            root_dir,
            FsNodeInfo::new(mode!(IFDIR, 0o555), FsCred::root()),
        );
        dir_nodes.populate_from_root(&fs, &kernel.cgroups.cgroup2, FsCred::root())?;
        Ok(fs)
    }
}

impl FileSystemOps for CgroupV2Fs {
    fn name(&self) -> &'static FsStr {
        b"cgroup2".into()
    }
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(CGROUP2_SUPER_MAGIC))
    }
}

/// Version of a cgroup hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CgroupVersion {
    V1(CgroupV1Key),
    V2,
}

/// All non-root directory nodes of a cgroup hierarchy.
pub(crate) struct DirectoryNodes {
    /// All non-root cgroup directories, keyed by cgroup's ID. Every non-root cgroup has a
    /// corresponding node.
    nodes: LockDepMutex<HashMap<u64, FsNodeHandle>, CgroupDirectoryNodesLock>,

    /// Version of cgroup for this hierarchy (v1 or v2).
    pub(crate) version: CgroupVersion,
}

impl DirectoryNodes {
    pub(crate) fn new(version: CgroupVersion) -> Arc<DirectoryNodes> {
        Arc::new(Self { nodes: Default::default(), version })
    }

    /// Looks for the corresponding node in the filesystem, errors if not found.
    pub(crate) fn get_node(&self, cgroup: &Arc<Cgroup>) -> Result<FsNodeHandle, Errno> {
        let nodes = self.nodes.lock();
        nodes.get(&cgroup.id()).cloned().ok_or_else(|| errno!(ENOENT))
    }

    /// Returns the corresponding nodes for a set of cgroups.
    pub(crate) fn get_nodes(&self, cgroups: &Vec<Arc<Cgroup>>) -> Vec<Option<FsNodeHandle>> {
        let nodes = self.nodes.lock();
        cgroups.iter().map(|cgroup| nodes.get(&cgroup.id()).cloned()).collect()
    }

    /// Creates a [`CgroupDirectory`] and [`FsNodeHandle`] for `cgroup` with `mode` ([`FileMode`])
    /// and `owner`, and stores the node in [`Self::nodes`].
    pub(crate) fn add_node(
        self: &Arc<Self>,
        cgroup: &Arc<Cgroup>,
        fs: &FileSystemHandle,
        mode: FileMode,
        owner: FsCred,
    ) -> FsNodeHandle {
        let directory = CgroupDirectory::new(Arc::downgrade(cgroup), fs, self, owner.clone());
        // Per `mkdir(2)`: "The argument mode specifies the file mode bits to be
        // applied when a new directory is created."
        let node = fs.create_node_and_allocate_node_id(
            directory,
            FsNodeInfo::new(mode.with_type(FileMode::IFDIR), owner),
        );
        self.nodes.lock().insert(cgroup.id(), node.clone());
        node
    }

    /// Removes an entry from [`Self::nodes`], errors if not found.
    pub(crate) fn remove_node(&self, cgroup: &Arc<Cgroup>) -> Result<FsNodeHandle, Errno> {
        let id = cgroup.id();
        let mut nodes = self.nodes.lock();
        nodes.remove(&id).ok_or_else(|| errno!(ENOENT))
    }

    fn populate_from_root(
        self: &Arc<Self>,
        fs: &FileSystemHandle,
        root: &Arc<CgroupRoot>,
        owner: FsCred,
    ) -> Result<(), Errno> {
        let children = root.get_children()?;
        if !children.is_empty() {
            fs.root().node.update_info(|info| {
                info.link_count += children.len();
            });
        }
        for child in children {
            self.populate_recursive(fs, &child, owner.clone())?;
        }
        Ok(())
    }

    fn populate_recursive(
        self: &Arc<Self>,
        fs: &FileSystemHandle,
        cgroup: &Arc<Cgroup>,
        owner: FsCred,
    ) -> Result<(), Errno> {
        let node = self.add_node(cgroup, fs, mode!(IFDIR, 0o755), owner.clone());

        let children = cgroup.get_children()?;
        if !children.is_empty() {
            node.update_info(|info| {
                info.link_count += children.len();
            });
        }
        for child in children {
            self.populate_recursive(fs, &child, owner.clone())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fs_args::MountParams;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::FsNodeOps;
    use starnix_core::vfs::fs_registry::FsRegistry;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::fs_type::FileSystemTypeFlags;

    #[::fuchsia::test]
    async fn test_filesystem_creates_nodes() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let registry = kernel.expando.get::<FsRegistry>();
            registry.register_singleton(
                b"cgroup2".into(),
                FileSystemTypeFlags::empty(),
                CgroupV2Fs::new_fs,
            );

            let fs = current_task
                .create_filesystem(b"cgroup2".into(), Default::default())
                .expect("create_filesystem");

            let cgroupfs = fs.downcast_ops::<CgroupV2Fs>().expect("downcast_ops");
            let dir_nodes = cgroupfs._dir_nodes.clone();
            assert!(dir_nodes.nodes.lock().is_empty(), "new filesystem does not contain nodes");

            let root_node = fs.root();
            let root_dir = root_node.node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");
            assert!(
                root_dir.lookup(root_node, current_task, "cgroup.procs".into()).is_ok(),
                "root directory has core interface files"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_interface_files_static_vs_dynamic() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let registry = kernel.expando.get::<FsRegistry>();
            registry.register_singleton(
                b"cgroup2".into(),
                FileSystemTypeFlags::empty(),
                CgroupV2Fs::new_fs,
            );
            registry.register(b"cgroup".into(), FileSystemTypeFlags::empty(), CgroupV1Fs::new_fs);

            let v2_fs = current_task
                .create_filesystem(b"cgroup2".into(), Default::default())
                .expect("create_filesystem v2");
            let v2_root_node = v2_fs.root();
            let v2_root_dir =
                v2_root_node.node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");
            assert!(!v2_root_dir.is_dynamic(), "v2 root should use static interface files");

            let v2_child_node = v2_root_dir
                .mkdir(
                    &v2_root_node.node,
                    current_task,
                    "v2_child".into(),
                    FileMode::default(),
                    FsCred::root(),
                )
                .expect("mkdir v2 child");
            let v2_child_dir =
                v2_child_node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");
            assert!(v2_child_dir.is_dynamic(), "v2 non-root should use dynamic interface files");

            let v1_options = FileSystemOptions {
                params: MountParams::parse(b"memory".into()).unwrap(),
                ..Default::default()
            };
            let v1_fs = current_task
                .create_filesystem(b"cgroup".into(), v1_options)
                .expect("create_filesystem v1");
            let v1_root_node = v1_fs.root();
            let v1_root_dir =
                v1_root_node.node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");
            assert!(!v1_root_dir.is_dynamic(), "v1 root should use static interface files");

            let v1_child_node = v1_root_dir
                .mkdir(
                    &v1_root_node.node,
                    current_task,
                    "v1_child".into(),
                    FileMode::default(),
                    FsCred::root(),
                )
                .expect("mkdir v1 child");
            let v1_child_dir =
                v1_child_node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");
            assert!(!v1_child_dir.is_dynamic(), "v1 non-root should use static interface files");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_cgroup_v1_remount_preserves_tree() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let registry = kernel.expando.get::<FsRegistry>();
            registry.register(b"cgroup".into(), FileSystemTypeFlags::empty(), CgroupV1Fs::new_fs);

            let options = FileSystemOptions {
                params: MountParams::parse(b"memory".into()).unwrap(),
                ..Default::default()
            };

            {
                let fs1 = current_task
                    .create_filesystem(b"cgroup".into(), options.clone())
                    .expect("create_filesystem");
                let root_node1 = fs1.root();
                let root_dir1 =
                    root_node1.node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");

                root_dir1
                    .mkdir(
                        &root_node1.node,
                        current_task,
                        "test_child".into(),
                        FileMode::default(),
                        FsCred::root(),
                    )
                    .expect("mkdir");

                let lookup_result1 =
                    root_dir1.lookup(root_node1, current_task, "test_child".into());
                assert!(lookup_result1.is_ok());
            }

            let fs2 = current_task
                .create_filesystem(b"cgroup".into(), options)
                .expect("create_filesystem");
            let root_node2 = fs2.root();
            let root_dir2 =
                root_node2.node.downcast_ops::<CgroupDirectory>().expect("downcast_ops");

            let lookup_result2 = root_dir2.lookup(root_node2, current_task, "test_child".into());
            assert!(lookup_result2.is_ok(), "child cgroup should be preserved on remount");
        })
        .await;
    }
}
