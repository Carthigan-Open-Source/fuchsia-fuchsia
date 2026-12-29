// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementation of a cgroup directory.
//!
//! Contains core cgroup interface files, resource controller interface files, and directories for
//! sub-cgroups.
//!
//! Full details at https://docs.kernel.org/admin-guide/cgroup-v2.html

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use starnix_core::task::{Cgroup, CgroupOps, CgroupRoot, ControllerType, CurrentTask};
use starnix_core::vfs::pseudo::stub_bytes_file::StubBytesFile;
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    DirEntry, DirectoryEntryType, FileOps, FileSystemHandle, FsNode, FsNodeHandle, FsNodeInfo,
    FsNodeOps, FsStr, FsString,
};
use starnix_logging::bug_ref;
use starnix_sync::{CgroupDirectoryInterfaceFilesLock, LockDepMutex};
use starnix_uapi::auth::FsCred;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{errno, error, mode};

use crate::DirectoryNodes;
use crate::controllers::{ControllersFile, SubtreeControlFile};
use crate::cpuset::CpusetCpusFile;
use crate::events::EventsFile;
use crate::freeze::{FreezeFile, StatLocalFile};
use crate::fs::CgroupVersion;
use crate::kill::KillFile;
use crate::memory::{MemoryCurrentFile, MemoryEventFile, MemoryLimitFile};
use crate::procs::ControlGroupNode;

const CONTROLLERS_FILE: &str = "cgroup.controllers";
const PROCS_FILE: &str = "cgroup.procs";
const FREEZE_FILE: &str = "cgroup.freeze";
const EVENTS_FILE: &str = "cgroup.events";
const STAT_LOCAL_FILE: &str = "cgroup.stat.local";
const KILL_FILE: &str = "cgroup.kill";
const TYPE_FILE: &str = "cgroup.type";
const SUBTREE_CONTROL_FILE: &str = "cgroup.subtree_control";
const TASKS_FILE: &str = "tasks";
const CPUS_FILE: &str = "cpus";
const MEMORY_CURRENT_FILE: &str = "memory.current";
const MEMORY_MIN_FILE: &str = "memory.min";
const MEMORY_HIGH_FILE: &str = "memory.high";
const MEMORY_MAX_FILE: &str = "memory.max";
const MEMORY_SWAP_MAX_FILE: &str = "memory.swap.max";
const MEMORY_EVENTS_FILE: &str = "memory.events";
const MEMORY_EVENTS_LOCAL_FILE: &str = "memory.events.local";

/// Directory backing a cgroup (`CgroupRoot` or `Cgroup`).
#[derive(Debug)]
pub struct CgroupDirectory {
    /// The associated cgroup.
    cgroup: Weak<dyn CgroupOps>,

    /// Weak reference to all non-root directory nodes of the filesystem. Used to fetch
    /// subdirectories.
    dir_nodes: Weak<DirectoryNodes>,

    /// Interface files of the current cgroup directory.
    interface_files: InterfaceFiles,
}

impl CgroupDirectory {
    /// Creates a new root directory, along with its static core interface files.
    pub(crate) fn new_root(
        cgroup: Weak<CgroupRoot>,
        fs: &FileSystemHandle,
        dir_nodes: &Arc<DirectoryNodes>,
    ) -> Self {
        let cgroup: Weak<dyn CgroupOps> = cgroup;
        let interface_files = InterfaceFiles::new_root(cgroup.clone(), fs, &dir_nodes.version);
        Self { cgroup, dir_nodes: Arc::downgrade(dir_nodes), interface_files }
    }

    /// Creates a new non-root directory, along with its core interface files.
    pub(crate) fn new(
        cgroup: Weak<Cgroup>,
        fs: &FileSystemHandle,
        dir_nodes: &Arc<DirectoryNodes>,
        owner: FsCred,
    ) -> Self {
        let cgroup: Weak<dyn CgroupOps> = cgroup;
        let interface_files =
            InterfaceFiles::new_child(cgroup.clone(), fs, &dir_nodes.version, owner);
        Self { cgroup, dir_nodes: Arc::downgrade(dir_nodes), interface_files }
    }

    fn cgroup(&self) -> Result<Arc<dyn CgroupOps>, Errno> {
        self.cgroup.upgrade().ok_or_else(|| errno!(ENODEV))
    }

    fn dir_nodes(&self) -> Result<Arc<DirectoryNodes>, Errno> {
        self.dir_nodes.upgrade().ok_or_else(|| errno!(ENODEV))
    }

    #[cfg(test)]
    pub(crate) fn is_dynamic(&self) -> bool {
        matches!(self.interface_files, InterfaceFiles::Dynamic { .. })
    }
}

impl FsNodeOps for CgroupDirectory {
    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let children = self.cgroup()?.get_children()?;
        let nodes = self.dir_nodes()?.get_nodes(&children);
        assert_eq!(children.len(), nodes.len());

        let mut entries: Vec<VecDirectoryEntry> = children
            .into_iter()
            .zip(nodes.into_iter())
            .filter_map(|(cgroup, maybe_node)| {
                // Ignore cgroups that haven't been created or have been deleted from the hierarchy.
                let node = maybe_node?;
                Some(VecDirectoryEntry {
                    entry_type: DirectoryEntryType::DIR,
                    name: cgroup.name().into(),
                    inode: Some(node.ino),
                })
            })
            .collect();

        self.interface_files.extend_entries(&mut entries);
        Ok(VecDirectory::new_file(entries))
    }

    fn mkdir(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let dir_nodes = self.dir_nodes()?;
        let cgroup = self.cgroup()?.new_child(name)?;
        let child = dir_nodes.add_node(&cgroup, &node.fs(), mode, owner);

        node.update_info(|info| {
            info.link_count += 1;
        });

        Ok(child)
    }

    fn mknod(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _mode: FileMode,
        _dev: DeviceId,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        error!(EACCES)
    }

    fn unlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        // Only cgroup directories can be removed. Cgroup interface files cannot be removed.
        let Some(child_node) = child.downcast_ops::<CgroupDirectory>() else {
            return error!(EPERM);
        };

        let dir_nodes = self.dir_nodes()?;
        let child_cgroup = child_node.cgroup()?;
        let removed = self.cgroup()?.remove_child(name)?;
        assert!(Arc::ptr_eq(&(removed.clone() as Arc<dyn CgroupOps>), &child_cgroup));

        dir_nodes.remove_node(&removed)?;

        node.update_info(|info| {
            info.link_count -= 1;
        });

        Ok(())
    }

    fn create_symlink(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _target: &FsStr,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        error!(EPERM)
    }

    fn lookup(
        &self,
        _entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        if let Some(node) = self.interface_files.get(name) {
            Ok(node)
        } else {
            let cgroup = self.cgroup()?.get_child(name)?;
            self.dir_nodes()?.get_node(&cgroup)
        }
    }
}

/// Interface files of a [`CgroupDirectory`].
#[derive(Debug)]
enum InterfaceFiles {
    /// Root directories (v1 and v2) and non-root v1 directories: interface files are fixed for
    /// the lifetime of the directory and require no locking.
    Static(BTreeMap<FsString, FsNodeHandle>),

    /// Non-root cgroup v2 directories: core interface files are fixed for the lifetime of the
    /// directory and require no locking, while controller interface files can be added or removed
    /// when resource controllers are enabled or disabled on the cgroup.
    Dynamic {
        core: BTreeMap<FsString, FsNodeHandle>,
        controllers:
            LockDepMutex<BTreeMap<FsString, FsNodeHandle>, CgroupDirectoryInterfaceFilesLock>,
    },
}

impl InterfaceFiles {
    /// Creates the static core interface files for a root cgroup directory.
    fn new_root(
        cgroup: Weak<dyn CgroupOps>,
        fs: &FileSystemHandle,
        version: &CgroupVersion,
    ) -> Self {
        Self::Static(Self::create_shared(cgroup, fs, version, FsCred::root()))
    }

    /// Creates the core interface files for a non-root cgroup directory.
    fn new_child(
        cgroup: Weak<dyn CgroupOps>,
        fs: &FileSystemHandle,
        version: &CgroupVersion,
        owner: FsCred,
    ) -> Self {
        let mut files = Self::create_shared(cgroup.clone(), fs, version, owner);
        match version {
            CgroupVersion::V2 => {
                files.extend([
                    (
                        FREEZE_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            FreezeFile::new_node(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    ),
                    (
                        EVENTS_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            EventsFile::new_node(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                        ),
                    ),
                    (
                        STAT_LOCAL_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            StatLocalFile::new_node(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                        ),
                    ),
                    (
                        KILL_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            KillFile::new_node(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o200), owner),
                        ),
                    ),
                    (
                        TYPE_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            StubBytesFile::new_node_with_data(
                                bug_ref!("https://fxbug.dev/489195565"),
                                b"domain".to_vec(),
                            ),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    ),
                    // TODO(https://fxbug.dev/568892309): Gate memory interface files on
                    // `cgroup.subtree_control` once dynamic controller activation is implemented.
                    // Other files such as `memory.reclaim` and `memory.stat` are omitted so
                    // callers do not treat stubs as functional reclaim or emit all-zero stats.
                    (
                        MEMORY_EVENTS_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            MemoryEventFile::new_node(
                                cgroup.clone(),
                                MEMORY_EVENTS_FILE,
                                "memory.events wait_async",
                            ),
                            FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                        ),
                    ),
                    (
                        MEMORY_EVENTS_LOCAL_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            MemoryEventFile::new_node(
                                cgroup.clone(),
                                MEMORY_EVENTS_LOCAL_FILE,
                                "memory.events.local wait_async",
                            ),
                            FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                        ),
                    ),
                    (
                        MEMORY_CURRENT_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            MemoryCurrentFile::new_node(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                        ),
                    ),
                ]);
                for (name, initial) in [
                    (MEMORY_MIN_FILE, 0),
                    (MEMORY_HIGH_FILE, u64::MAX),
                    (MEMORY_MAX_FILE, u64::MAX),
                    (MEMORY_SWAP_MAX_FILE, u64::MAX),
                ] {
                    files.insert(
                        name.into(),
                        fs.create_node_and_allocate_node_id(
                            MemoryLimitFile::new_node(cgroup.clone(), initial, name),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    );
                }
                Self::Dynamic { core: files, controllers: Default::default() }
            }
            CgroupVersion::V1(_) => Self::Static(files),
        }
    }

    /// Creates the core interface files shared between root and non-root cgroup directories for
    /// `version`.
    fn create_shared(
        cgroup: Weak<dyn CgroupOps>,
        fs: &FileSystemHandle,
        version: &CgroupVersion,
        owner: FsCred,
    ) -> BTreeMap<FsString, FsNodeHandle> {
        match version {
            CgroupVersion::V2 => BTreeMap::from([
                (
                    PROCS_FILE.into(),
                    fs.create_node_and_allocate_node_id(
                        ControlGroupNode::new(cgroup.clone()),
                        FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                    ),
                ),
                (
                    CONTROLLERS_FILE.into(),
                    fs.create_node_and_allocate_node_id(
                        ControllersFile::new_node(cgroup.clone()),
                        FsNodeInfo::new(mode!(IFREG, 0o444), owner),
                    ),
                ),
                (
                    SUBTREE_CONTROL_FILE.into(),
                    fs.create_node_and_allocate_node_id(
                        SubtreeControlFile::new_node(cgroup),
                        FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                    ),
                ),
            ]),
            CgroupVersion::V1(key) => {
                // TODO(https://fxbug.dev/401298305): Reading "tasks" should list task IDs (TIDs)
                // of all threads in the cgroup and track cgroup membership per thread rather than
                // per process.
                let mut interface_files = BTreeMap::from([
                    (
                        TASKS_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            ControlGroupNode::new_tasks(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    ),
                    (
                        PROCS_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            ControlGroupNode::new(cgroup.clone()),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    ),
                ]);
                if key.controllers.contains(&ControllerType::Cpuset) {
                    interface_files.insert(
                        CPUS_FILE.into(),
                        fs.create_node_and_allocate_node_id(
                            CpusetCpusFile::new_node(cgroup),
                            FsNodeInfo::new(mode!(IFREG, 0o644), owner),
                        ),
                    );
                }
                interface_files
            }
        }
    }

    fn get(&self, name: &FsStr) -> Option<FsNodeHandle> {
        match self {
            Self::Static(files) => files.get(name).cloned(),
            Self::Dynamic { core, controllers } => {
                core.get(name).cloned().or_else(|| controllers.lock().get(name).cloned())
            }
        }
    }

    fn extend_entries(&self, out: &mut Vec<VecDirectoryEntry>) {
        fn extend(out: &mut Vec<VecDirectoryEntry>, files: &BTreeMap<FsString, FsNodeHandle>) {
            out.reserve(files.len());
            out.extend(files.iter().map(|(name, child)| VecDirectoryEntry {
                entry_type: DirectoryEntryType::REG,
                name: name.clone(),
                inode: Some(child.ino),
            }));
        }
        match self {
            Self::Static(files) => extend(out, files),
            Self::Dynamic { core, controllers } => {
                extend(out, core);
                extend(out, &controllers.lock());
            }
        }
    }
}
