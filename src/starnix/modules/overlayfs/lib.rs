// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use fs_args::MountParams;
use fuchsia_rcu::{RcuArc, RcuReadScope};
use once_cell::sync::OnceCell;
use rand::RngExt as _;
use starnix_core::fs::tmpfs::TmpFs;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::security::{self, PermissionFlags};
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::pipe::Pipe;
use starnix_core::vfs::rw_queue::{RwQueueReadGuard, RwQueueWriteGuard};
use starnix_core::vfs::{
    AppendLockWriteGuard, CacheMode, CheckAccessReason, DirEntry, DirEntryHandle,
    DirectoryEntryType, DirectoryMode, DirentSink, FILESYSTEM_MAX_STACK_DEPTH, FallocMode,
    FileHandle, FileObject, FileOps, FileReleaser, FileSystem, FileSystemHandle, FileSystemOps,
    FileSystemOptions, FsLockDepType, FsNode, FsNodeAttrFlags, FsNodeFlags, FsNodeHandle,
    FsNodeInfo, FsNodeOps, FsNodeReleaser, FsStr, FsString, InputBuffer, MountInfo, OutputBuffer,
    PosixAcl, PosixAclCachePolicy, PosixAclKind, PosixAclOwnerAuth, PosixAclSetOp,
    PosixAclSgidAuth, RenameContext, RenameFlags, SeekTarget, StatxFlags, SymlinkTarget,
    TimestampPolicy, UnlinkKind, ValueOrSize, VecInputBuffer, VecOutputBuffer, WeakFsNodeHandle,
    XattrOp, default_seek, emit_dotdot, fileops_impl_directory, fileops_impl_seekable,
};
use starnix_logging::{log_error, log_warn, track_stub};
use starnix_sync::{
    DynamicLockDepRwLock, LockDepMutex, LockDepReadGuard, LockDepRwLock, LockDepWriteGuard,
    LockGuarded, OverlayFsCopyUpParentLock, OverlayFsDirEntriesLock, OverlayFsNodeCacheLock,
    OverlayFsStateLock, WriteProofToken,
};
use starnix_uapi::arc_key::{PtrKey, WeakKey};
use starnix_uapi::auth::{Credentials, FsCred};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EEXIST, ENODATA, ENOENT, ENOSYS, ENOTEMPTY, ENOTSUP, Errno};
use starnix_uapi::file_mode::{FileMode, mode};
use starnix_uapi::mount_flags::{FileSystemFlags, MountFlags};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{XATTR_NAME_CAPS, errno, error, ino_t, off_t, statfs};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

// Name and value for the xattr used to mark opaque directories in the upper FS.
// See https://docs.kernel.org/filesystems/overlayfs.html#whiteouts-and-opaque-directories
const OPAQUE_DIR_XATTR: &str = "trusted.overlay.opaque";
const OPAQUE_DIR_XATTR_VALUE: &[u8] = b"y";

/// Clones an underlying node's [`FsNodeInfo`] for the outer overlay node, clearing
/// `pending_time_access_update` so the outer node does not retain a stale flag owned by the
/// underlying node.
fn clone_overlay_node_info(info: &FsNodeInfo) -> FsNodeInfo {
    let mut cloned = info.clone();
    cloned.pending_time_access_update = false;
    cloned
}

#[derive(Clone)]
struct DirEntryInfo {
    name: FsString,
    inode_num: ino_t,
    entry_type: DirectoryEntryType,
}

type DirEntries = Vec<DirEntryInfo>;

#[derive(Default)]
struct DirentSinkAdapter {
    items: Vec<DirEntryInfo>,
    offset: off_t,
    entry_count: usize,
}

impl DirentSink for DirentSinkAdapter {
    fn add(
        &mut self,
        inode_num: ino_t,
        offset: off_t,
        entry_type: DirectoryEntryType,
        name: &FsStr,
    ) -> Result<(), Errno> {
        if !DirEntry::is_reserved_name(name) {
            self.items.push(DirEntryInfo { name: name.to_owned(), inode_num, entry_type });
        }
        self.offset = offset;
        self.entry_count += 1;
        Ok(())
    }

    fn offset(&self) -> off_t {
        self.offset
    }
}

/// An `DirEntry` associated with the mount options. This is required because OverlayFs mostly
/// works at the `DirEntry` level (mounts on the lower, upper and work directories are ignored),
/// but operation must still depend on mount options.
#[derive(Clone)]
struct ActiveEntry {
    entry: DirEntryHandle,
    mount: MountInfo,
}

impl ActiveEntry {
    fn mapper<'a>(entry: &'a ActiveEntry) -> impl Fn(DirEntryHandle) -> ActiveEntry + 'a {
        |dir_entry| ActiveEntry { entry: dir_entry, mount: entry.mount.clone() }
    }

    fn entry(&self) -> &DirEntryHandle {
        &self.entry
    }

    fn mount(&self) -> &MountInfo {
        &self.mount
    }

    fn component_lookup(&self, current_task: &CurrentTask, name: &FsStr) -> Result<Self, Errno> {
        self.entry()
            .component_lookup(current_task, self.mount(), name)
            .map(ActiveEntry::mapper(self))
    }

    fn create_entry(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        create_node_fn: impl FnOnce(&FsNodeHandle, &MountInfo, &FsStr) -> Result<FsNodeHandle, Errno>,
    ) -> Result<Self, Errno> {
        self.entry()
            .create_entry(current_task, self.mount(), name, create_node_fn)
            .map(ActiveEntry::mapper(self))
    }

    /// Sets an xattr to mark the directory referenced by `entry` as opaque. Directories that are
    /// marked as opaque in the upper FS are not merged with the corresponding directories in the
    /// lower FS.
    fn set_opaque_xattr(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.entry().node.set_xattr(
            current_task,
            self.mount(),
            OPAQUE_DIR_XATTR.into(),
            OPAQUE_DIR_XATTR_VALUE,
            XattrOp::Set,
        )
    }

    /// Checks if the `entry` is marked as opaque.
    fn is_opaque_node(&self, current_task: &CurrentTask) -> bool {
        match self.entry().node.get_xattr(
            current_task,
            self.mount(),
            OPAQUE_DIR_XATTR.into(),
            OPAQUE_DIR_XATTR_VALUE.len(),
        ) {
            Ok(ValueOrSize::Value(v)) if &*v == OPAQUE_DIR_XATTR_VALUE => true,
            _ => false,
        }
    }

    /// Creates a "whiteout" entry in the directory called `name`. Whiteouts are created by
    /// overlayfs to denote files and directories that were removed and should not be listed in the
    /// directory. This is necessary because we cannot remove entries from the lower FS.
    fn create_whiteout(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<ActiveEntry, Errno> {
        self.create_entry(current_task, name, |dir, mount, name| {
            dir.create_node(current_task, mount, name, FileMode::IFCHR, DeviceId::NONE)
        })
    }

    /// Returns `true` if this is a "whiteout".
    fn is_whiteout(&self) -> bool {
        let info = self.entry().node.info();
        info.mode.is_chr() && info.rdev == DeviceId::NONE
    }

    /// Checks whether the child of this entry represented by `info` is a "whiteout".
    ///
    /// Only looks up the corresponding `DirEntry` when necessary.
    fn is_whiteout_child(
        &self,
        current_task: &CurrentTask,
        info: &DirEntryInfo,
    ) -> Result<bool, Errno> {
        // We need to lookup the node only if the file is a char device.
        if info.entry_type != DirectoryEntryType::CHR {
            return Ok(false);
        }
        let entry = self.component_lookup(current_task, info.name.as_ref())?;
        Ok(entry.is_whiteout())
    }

    fn require_no_mounts(&self) -> Result<(), Errno> {
        if self.entry().has_mounts()
            && self.mount().as_ref().is_some_and(|mount| mount.has_submount(self.entry()))
        {
            return error!(EBUSY);
        }
        Ok(())
    }

    fn read_dir_entries(&self, current_task: &CurrentTask) -> Result<Vec<DirEntryInfo>, Errno> {
        let mut sink = DirentSinkAdapter::default();
        let file = self.entry().open_anonymous(current_task, OpenFlags::DIRECTORY)?;
        loop {
            let prev_count = sink.entry_count;
            file.readdir(current_task, &mut sink)?;
            if sink.entry_count == prev_count {
                break;
            }
        }
        Ok(sink.items)
    }
}

struct OverlayNode {
    stack: Arc<OverlayStack>,

    // Corresponding `DirEntries` in the lower and the upper filesystems. At least one must be
    // set. Note that we don't care about `NamespaceNode`: overlayfs overlays filesystems
    // (i.e. not namespace subtrees). These directories may not be mounted anywhere.
    // `upper` may be created dynamically whenever write access is required.
    upper: OnceCell<ActiveEntry>,
    lower: Option<ActiveEntry>,

    // `prepare_to_unlink()` may mark `upper` as opaque. In that case we want to skip merging
    // with `lower` in `readdir()`.
    upper_is_opaque: OnceCell<()>,

    // Weak handle to the outer `FsNode` owning this `OverlayNode`, populated upon creation in
    // `init_fs_node_for_child()` so copy-up promotion and `forget()` can update `stack.node_cache`.
    fs_node: OnceCell<WeakFsNodeHandle>,

    // Serializes concurrent sibling copy-ups' `{ snapshot -> rename -> restore }` sequence on this
    // parent directory so one sibling does not snapshot another's transient post-rename timestamps.
    copy_up_parent_lock: LockDepMutex<(), OverlayFsCopyUpParentLock>,

    parent: Option<Arc<OverlayNode>>,
}

impl OverlayNode {
    fn new(
        stack: Arc<OverlayStack>,
        lower: Option<ActiveEntry>,
        upper: Option<ActiveEntry>,
        parent: Option<Arc<OverlayNode>>,
    ) -> Arc<Self> {
        assert!(upper.is_some() || parent.is_some());

        let upper = match upper {
            Some(entry) => OnceCell::with_value(entry),
            None => OnceCell::new(),
        };

        Arc::new(OverlayNode {
            stack,
            upper,
            lower,
            upper_is_opaque: OnceCell::new(),
            fs_node: OnceCell::new(),
            copy_up_parent_lock: LockDepMutex::new(()),
            parent,
        })
    }

    fn from_fs_node(node: &FsNodeHandle) -> Result<&Arc<Self>, Errno> {
        Ok(&node.downcast_ops::<OverlayNodeOps>().ok_or_else(|| errno!(EIO))?.node)
    }

    fn main_entry(&self) -> &ActiveEntry {
        self.upper.get().or(self.lower.as_ref()).expect("Expected either upper or lower node")
    }

    fn init_fs_node_for_child(
        self: &Arc<OverlayNode>,
        node: &FsNode,
        lower: Option<ActiveEntry>,
        upper: Option<ActiveEntry>,
    ) -> FsNodeHandle {
        let entry = upper.as_ref().or(lower.as_ref()).expect("expect either lower or upper node");
        let underlying_node = &entry.entry().node;
        let ino = underlying_node.ino;
        let info = clone_overlay_node_info(&underlying_node.info());
        let flags = if underlying_node.has_no_privileges() {
            FsNodeFlags::HAS_NO_PRIVILEGES
        } else {
            FsNodeFlags::empty()
        };

        // Deduplicate non-directory nodes backed by an upper inode or a single-link lower inode.
        // Directories cannot be hardlinked and may merge lower and upper state, while pre-existing
        // multi-link lower files follow Linux's default `index=off` behavior and break on copy-up.
        let cache_key_node = (!info.mode.is_dir() && (upper.is_some() || info.link_count == 1))
            .then(|| underlying_node.clone());

        let create_fs_node = || {
            // Parent may be needed to initialize `upper`. We don't need to pass it if we have
            // `upper`.
            let parent = if upper.is_some() { None } else { Some(self.clone()) };
            let overlay_node = OverlayNode::new(self.stack.clone(), lower, upper, parent);
            let fs_node = FsNode::new_uncached(
                ino,
                OverlayNodeOps { node: overlay_node.clone() },
                &node.fs(),
                info,
                flags,
            );
            let _ = overlay_node.fs_node.set(Arc::downgrade(&fs_node));
            fs_node
        };

        if let Some(key_node) = cache_key_node {
            self.stack.node_cache.get_or_create(&key_node, create_fs_node)
        } else {
            create_fs_node()
        }
    }

    /// If the file is currently in the lower FS, then promote it to the upper FS. No-op if the
    /// file is already in the upper FS.
    fn ensure_upper(
        &self,
        current_task: &CurrentTask,
        fs: &FileSystem,
    ) -> Result<&ActiveEntry, Errno> {
        self.upper.get_or_try_init(|| {
            let lower = self.lower.as_ref().expect("lower is expected when upper is missing");
            let parent = self.parent.as_ref().expect("Parent is expected when upper is missing");
            let parent_upper = parent.ensure_upper(current_task, fs)?;
            let name = lower.entry.local_name(&RcuReadScope::new()).to_owned();
            let info = self
                .as_mounter(current_task, || lower.entry.node.fetch_and_refresh_info(current_task))?
                .clone();
            let cred = info.cred();

            let link_path = if info.mode.is_lnk() {
                let link_target =
                    self.as_mounter(current_task, || lower.entry.node.readlink(current_task))?;
                match link_target {
                    SymlinkTarget::Node(_) => return error!(EIO),
                    SymlinkTarget::Path(path) => Some(path),
                }
            } else {
                None
            };

            let _upper_write_guard = self.stack.work.mount().try_add_writer()?;
            let copy_up_acls = if info.mode.is_lnk()
                || (lower.entry.node.has_no_access_acl()
                    && (!info.mode.is_dir() || lower.entry.node.has_no_default_acl()))
            {
                CopyUpPosixAcls::default()
            } else {
                self.as_mounter(current_task, || {
                    prepare_copy_up_posix_acls(
                        current_task,
                        &lower.entry.node,
                        &self.stack.upper_fs,
                        info.mode,
                    )
                })?
            };

            let mut copy_up_creds = self.mounter_creds_with_fscred(cred);
            security::fs_node_copy_up(current_task, &lower.entry.node, fs, &mut copy_up_creds);
            let copy_up_creds = Arc::new(copy_up_creds);
            let mut staged_upper_node = None;
            let res = self.as_mounter(current_task, || {
                self.stack.create_upper_entry_with_rename(
                    current_task,
                    parent_upper,
                    name.as_ref(),
                    |dir, temp_name| {
                        current_task.override_creds(copy_up_creds.clone(), || {
                            dir.create_entry(current_task, temp_name, |dir_node, mount, name| {
                                match &link_path {
                                    Some(target) => dir_node.create_symlink(
                                        current_task,
                                        mount,
                                        name,
                                        target.as_ref(),
                                    ),
                                    None => dir_node.create_node(
                                        current_task,
                                        mount,
                                        name,
                                        info.mode,
                                        info.rdev,
                                    ),
                                }
                            })
                        })
                    },
                    |entry| {
                        let mut copy_up_attr_flags =
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY;
                        if info.mode.is_reg() {
                            copy_file_content(current_task, lower, entry)?;
                            if info.mode.intersects(FileMode::ISUID | FileMode::ISGID) {
                                // Writing the copied payload can clear SUID/SGID on the backing
                                // filesystem even if cached metadata still carries them.
                                copy_up_attr_flags |= FsNodeAttrFlags::MODE;
                            }
                        }
                        entry.entry().node.update_attributes(
                            current_task,
                            copy_up_attr_flags,
                            |node_info| {
                                node_info.uid = cred.uid;
                                node_info.gid = cred.gid;
                                if link_path.is_none() {
                                    node_info.mode = info.mode;
                                }
                                node_info.time_access = info.time_access;
                                node_info.time_modify = info.time_modify;
                                Ok(())
                            },
                        )?;
                        if !self.stack.upper_manages_timestamps() {
                            // Seed `upper`'s `time_status_change` floor from `lower` so subsequent
                            // mutations (`XATTR_NAME_CAPS` copy, `set_xattr`, `chmod`, `rename`)
                            // strictly advance past `lower`'s `ctime`.
                            entry.entry().node.advance_ctime_to(info.time_status_change);
                        }
                        apply_copy_up_posix_acls(current_task, &entry.entry().node, copy_up_acls)?;
                        if info.mode.is_reg() {
                            match lower.entry.node.get_xattr(
                                current_task,
                                &lower.mount,
                                XATTR_NAME_CAPS.to_bytes().into(),
                                usize::MAX,
                            ) {
                                Ok(ValueOrSize::Value(caps)) => entry.entry().node.set_xattr(
                                    current_task,
                                    entry.mount(),
                                    XATTR_NAME_CAPS.to_bytes().into(),
                                    &caps,
                                    XattrOp::Set,
                                )?,
                                Ok(ValueOrSize::Size(_)) => return error!(EINVAL),
                                // Nothing to copy if the attribute is not set on the lower
                                // node, or if the lower filesystem does not support extended
                                // attributes.
                                Err(err) if matches!(err.code, ENODATA | ENOTSUP | ENOSYS) => {}
                                Err(err) => return Err(err),
                            }
                        }
                        if !info.mode.is_dir()
                            && let Some(outer) = self.fs_node.get()
                        {
                            // Register the upper node before `DirEntry::rename` publishes it in
                            // `upper`, preventing a concurrent `lookup()` from creating a second
                            // outer `FsNode`.
                            self.stack.node_cache.insert(&entry.entry().node, outer);
                            staged_upper_node = Some(entry.entry().node.clone());
                        }
                        Ok(())
                    },
                    |rename| {
                        // Serialize sibling copy-ups' `{ snapshot -> rename -> restore }` sequence
                        // on `parent` so concurrent sibling copy-ups cannot snapshot a sibling's
                        // transient post-rename `parent_upper` timestamps.
                        // TODO(https://fxbug.dev/591937934): Concurrent non-copy-up mutations
                        // directly modifying `parent_upper` can still interleave with this
                        // best-effort restore.
                        let _parent_copy_up_guard = parent.copy_up_parent_lock.lock();
                        let parent_upper_times = parent_upper
                            .entry()
                            .node
                            .fetch_and_refresh_info(current_task)
                            .ok()
                            .map(|parent_info| (parent_info.time_access, parent_info.time_modify));
                        rename()?;
                        if let Some((parent_atime, parent_mtime)) = parent_upper_times {
                            // Linking the staged entry into `parent_upper` advances
                            // `parent_upper`'s timestamps on the backing filesystem. Restore them
                            // on a best-effort basis to match Linux overlayfs, still enforcing the
                            // mounter's `dir { setattr }` check without failing copy-up if denied.
                            let _ = parent_upper.entry().node.update_attributes(
                                current_task,
                                FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                                |node_info| {
                                    node_info.time_access = parent_atime;
                                    node_info.time_modify = parent_mtime;
                                    Ok(())
                                },
                            );
                        }
                        Ok(())
                    },
                )
            });

            track_stub!(TODO("https://fxbug.dev/322874151"), "overlayfs copy xattrs");
            match res {
                Ok(entry) => {
                    if let Some(outer) = self.fs_node.get()
                        && !info.mode.is_dir()
                    {
                        self.stack.node_cache.remove_entry(&lower.entry.node, outer);
                    }
                    Ok(entry)
                }
                Err(err) => {
                    if let Some(upper_node) = staged_upper_node
                        && let Some(outer) = self.fs_node.get()
                    {
                        self.stack.node_cache.remove_entry(&upper_node, outer);
                    }
                    Err(err)
                }
            }
        })
    }

    /// Checks if this node exists in the lower FS.
    fn has_lower(&self) -> bool {
        self.lower.is_some()
    }

    /// Check that an item isn't present in the lower FS.
    fn lower_entry_exists(&self, current_task: &CurrentTask, name: &FsStr) -> Result<bool, Errno> {
        match &self.lower {
            Some(lower) => match lower.component_lookup(current_task, name) {
                Ok(entry) => Ok(!entry.is_whiteout()),
                Err(err) if err.code == ENOENT => Ok(false),
                Err(err) => Err(err),
            },
            None => Ok(false),
        }
    }

    /// Helper used to create a new entry in the directory. It first checks that the target node
    /// doesn't exist. Then `do_create` is called to create the new node in the work dir, which
    /// is then moved to the target dir in the upper file system.
    ///
    /// It's assumed that the calling `DirEntry` has the current directory locked, so it is not
    /// supposed to change while this method is executed. Note that OveralayFS doesn't handle
    /// the case when the underlying file systems are changed directly, but that restriction
    /// is not enforced.
    fn create_entry<FCreate, FInit>(
        self: &Arc<OverlayNode>,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        do_create: FCreate,
        do_init: FInit,
    ) -> Result<ActiveEntry, Errno>
    where
        FCreate: Fn(&ActiveEntry, &FsStr) -> Result<ActiveEntry, Errno>,
        FInit: FnOnce(&ActiveEntry) -> Result<(), Errno>,
    {
        let upper = self.ensure_upper(current_task, &node.fs())?;

        match upper.component_lookup(current_task, name) {
            Ok(existing) => {
                // If there is an entry in the upper dir, then it must be a whiteout.
                if !existing.is_whiteout() {
                    return error!(EEXIST);
                }
            }

            Err(e) if e.code == ENOENT => {
                // If we don't have the entry in the upper fs, then check lower.
                if self.lower_entry_exists(current_task, name)? {
                    return error!(EEXIST);
                }
            }
            Err(e) => return Err(e),
        };

        self.stack.create_upper_entry(current_task, upper, name, do_create, do_init)
    }

    /// An overlay directory may appear empty when the corresponding upper dir isn't empty:
    /// it may contain a number of whiteout entries. In that case the whiteouts need to be
    /// unlinked before the upper directory can be unlinked as well.
    /// `prepare_to_unlink()` checks that the directory doesn't contain anything other
    /// than whiteouts and if that is the case then it unlinks all of them.
    fn prepare_to_unlink(self: &Arc<OverlayNode>, current_task: &CurrentTask) -> Result<(), Errno> {
        if self.main_entry().entry().node.is_dir() {
            let mut lower_entries = BTreeSet::new();
            if let Some(dir) = &self.lower {
                for item in dir.read_dir_entries(current_task)?.drain(..) {
                    if !dir.is_whiteout_child(current_task, &item)? {
                        lower_entries.insert(item.name);
                    }
                }
            }

            if let Some(dir) = self.upper.get() {
                let mut to_remove = Vec::<FsString>::new();
                for item in dir.read_dir_entries(current_task)?.drain(..) {
                    if !dir.is_whiteout_child(current_task, &item)? {
                        return error!(ENOTEMPTY);
                    }
                    lower_entries.remove(&item.name);
                    to_remove.push(item.name);
                }

                if !lower_entries.is_empty() {
                    return error!(ENOTEMPTY);
                }

                // Mark the directory as opaque. Children can be removed after this.
                dir.set_opaque_xattr(current_task)?;
                let _ = self.upper_is_opaque.set(());

                // Finally, remove the children.
                for name in to_remove.iter() {
                    dir.entry().unlink(
                        current_task,
                        dir.mount(),
                        name.as_ref(),
                        UnlinkKind::NonDirectory,
                        DirectoryMode::AllowAny,
                    )?;
                }
            }
        }

        Ok(())
    }

    fn as_mounter<R, F: FnOnce() -> R>(&self, current_task: &CurrentTask, do_work: F) -> R {
        current_task.override_creds(self.stack.mounter.clone(), do_work)
    }

    fn mounter_creds_with_fscred(&self, fscred: FsCred) -> Credentials {
        let mut creds = Credentials::clone(&self.stack.mounter);
        creds.fsuid = fscred.uid;
        creds.fsgid = fscred.gid;
        creds
    }
}

struct OverlayNodeOps {
    node: Arc<OverlayNode>,
}

impl OverlayNodeOps {
    /// Creates and initializes a child entry staged through `work` using `owner` as the creator
    /// filesystem identity while keeping `mounter` permissions for upper lookup and rename.
    fn create_child_node<FCreate, FInit>(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        owner: FsCred,
        do_create: FCreate,
        do_init: FInit,
    ) -> Result<FsNodeHandle, Errno>
    where
        FCreate: Fn(&FsNodeHandle, &MountInfo, &FsStr) -> Result<FsNodeHandle, Errno>,
        FInit: FnOnce(&ActiveEntry) -> Result<(), Errno>,
    {
        let mut creds = self.node.mounter_creds_with_fscred(owner);
        security::dentry_create_files_as(current_task, node, mode, name, &mut creds)?;
        let creds = Arc::new(creds);
        self.node.as_mounter(current_task, || {
            let new_upper_node = self.node.create_entry(
                node,
                current_task,
                name,
                |dir, temp_name| {
                    current_task.override_creds(creds.clone(), || {
                        dir.create_entry(current_task, temp_name, |dir_node, mount, name| {
                            do_create(dir_node, mount, name)
                        })
                    })
                },
                do_init,
            )?;
            Ok(self.node.init_fs_node_for_child(node, None, Some(new_upper_node)))
        })
    }
}

impl FsNodeOps for OverlayNodeOps {
    fn check_access(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        access: security::PermissionFlags,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        reason: CheckAccessReason,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        node.default_check_access_impl(current_task, access, reason, info.read(), audit_context)?;

        if let Some(entry) = self.node.upper.get() {
            return self.node.as_mounter(current_task, || {
                entry.entry.node.check_access(
                    current_task,
                    entry.mount(),
                    access,
                    reason,
                    audit_context,
                )
            });
        }

        if matches!(reason, CheckAccessReason::ChangeTimestamps { .. }) {
            // For lower-only nodes, defer mounter `setattr`/`write` enforcement to
            // `OverlayNodeOps::check_setattr_access` before copy-up.
            return Ok(());
        }

        self.node.as_mounter(current_task, || {
            let entry = self.node.lower.as_ref().expect("Either upper or lower node is set");
            let lower_node = &entry.entry.node;

            // If the lower node is a regular file, directory or symlink then opening it for
            // write access will cause it to be copied-up, so the mounter only requires read
            // access to the underlying node.
            //
            // If the lower node is "special" (i.e. a device, FIFO or socket) then writes will
            // affect the underlying resource, so to avoid privilege escalation via overlays,
            // the mounter is still required to have write access to the node. This works
            // even if the lower filesystem is readonly because special nodes remain writable
            // in that case (though they may not be modified or unlinked, which would require
            // actually writing to the filesystem).
            let mut access = access;
            if access.contains(PermissionFlags::WRITE) && !lower_node.info().mode.is_special() {
                // Verify that the mounter will be able to write to copy-up the node.
                // TODO: https://fxbug.dev/403260093 - Fix this to also verify discretionary
                // write access to the mounter, while correctly taking into account the
                // `context=` mount option (if any) for the mandatory write access check.
                security::fs_node_permission(
                    current_task,
                    node,
                    PermissionFlags::WRITE,
                    audit_context,
                )?;

                access |= PermissionFlags::READ;
                access &= !(PermissionFlags::WRITE | PermissionFlags::APPEND);
            }

            lower_node.check_access(current_task, &entry.mount, access, reason, audit_context)
        })
    }

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        if node.is_fifo() {
            return Pipe::open(current_task, node.fifo(current_task), flags);
        }
        self.node.as_mounter(current_task, || {
            if flags.can_write() {
                // Only upper FS can be writable.
                self.node.ensure_upper(current_task, &node.fs())?;
            }

            let ops: Box<dyn FileOps> = if node.is_dir() {
                Box::new(OverlayDirectory {
                    node: self.node.clone(),
                    dir_entries: Default::default(),
                })
            } else {
                let (layer, file) = match (self.node.upper.get(), &self.node.lower) {
                    (Some(upper), _) => (
                        OverlayFileLayer::Upper,
                        upper.entry().open_anonymous(current_task, flags)?,
                    ),
                    (None, Some(lower)) => (
                        OverlayFileLayer::Lower,
                        lower.entry().open_anonymous(current_task, flags)?,
                    ),
                    _ => panic!("Expected either upper or lower node"),
                };

                Box::new(OverlayFile::new(self.node.clone(), flags, layer, file))
            };

            Ok(ops)
        })
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        self.node.as_mounter(current_task, || {
            let resolve_child = |dir_opt: Option<&ActiveEntry>| {
                // TODO(sergeyu): lookup() checks access, but we don't need that here.
                dir_opt
                    .as_ref()
                    .map(|dir| match dir.component_lookup(current_task, name) {
                        Ok(entry) => Some(Ok(entry)),
                        Err(e) if e.code == ENOENT => None,
                        Err(e) => Some(Err(e)),
                    })
                    .flatten()
                    .transpose()
            };

            let upper: Option<ActiveEntry> = resolve_child(self.node.upper.get())?;

            let (upper_is_dir, upper_is_opaque) = match &upper {
                Some(upper) if upper.is_whiteout() => return error!(ENOENT),
                Some(upper) => {
                    let is_dir = upper.entry().node.is_dir();
                    let is_opaque = !is_dir || upper.is_opaque_node(current_task);
                    (is_dir, is_opaque)
                }
                None => (false, false),
            };

            let parent_upper_is_opaque = self.node.upper_is_opaque.get().is_some();

            // We don't need to resolve the lower node if we have an opaque node in the upper dir.
            let lookup_lower = !parent_upper_is_opaque && !upper_is_opaque;
            let lower: Option<ActiveEntry> = if lookup_lower {
                match resolve_child(self.node.lower.as_ref())? {
                    // If the upper node is a directory and the lower isn't then ignore the lower node.
                    Some(lower) if upper_is_dir && !lower.entry().node.is_dir() => None,
                    Some(lower) if lower.is_whiteout() => None,
                    result => result,
                }
            } else {
                None
            };

            if upper.is_none() && lower.is_none() {
                return error!(ENOENT);
            }

            Ok(self.node.init_fs_node_for_child(&entry.node, lower, upper))
        })
    }

    fn mknod(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        if mode.fmt() == FileMode::IFCHR && dev == DeviceId::NONE {
            // Callers are blocked from creating character device nodes with Id zero, which would
            // be indistuinguishable from those created to represent whiteouts.
            return error!(EPERM);
        }
        self.create_child_node(
            node,
            current_task,
            name,
            mode,
            owner,
            |dir_node, mount, name| dir_node.create_node(current_task, mount, name, mode, dev),
            |_entry| Ok(()),
        )
    }

    fn mkdir(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_child_node(
            node,
            current_task,
            name,
            mode,
            owner,
            |dir_node, mount, name| {
                dir_node.create_node(current_task, mount, name, mode, DeviceId::NONE)
            },
            |entry| {
                // Set opaque attribute to ensure the new directory is not merged with lower.
                entry.set_opaque_xattr(current_task)
            },
        )
    }

    fn create_symlink(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        target: &FsStr,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_child_node(
            node,
            current_task,
            name,
            FileMode::IFLNK,
            owner,
            |dir_node, mount, name| dir_node.create_symlink(current_task, mount, name, target),
            |_entry| Ok(()),
        )
    }

    fn readlink(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        self.node
            .as_mounter(current_task, || self.node.main_entry().entry().node.readlink(current_task))
    }

    fn link(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            let child_overlay = OverlayNode::from_fs_node(child)?;
            let upper_child = child_overlay.ensure_upper(current_task, &node.fs())?;
            self.node.create_entry(
                node,
                current_task,
                name,
                |dir, temp_name| {
                    dir.create_entry(current_task, temp_name, |dir_node, mount, name| {
                        dir_node.link(current_task, mount, name, &upper_child.entry().node)
                    })
                },
                |_entry| Ok(()),
            )?;
            Ok(())
        })
    }

    fn unlink(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            let upper = self.node.ensure_upper(current_task, &node.fs())?;
            let child_overlay = OverlayNode::from_fs_node(child)?;
            child_overlay.prepare_to_unlink(current_task)?;

            let need_whiteout = self.node.lower_entry_exists(current_task, name)?;
            if need_whiteout {
                self.node.stack.create_upper_entry(
                    current_task,
                    &upper,
                    &name,
                    |work, name| work.create_whiteout(current_task, name),
                    |_entry| Ok(()),
                )?;
            } else if let Some(child_upper) = child_overlay.upper.get() {
                let kind = if child_upper.entry().node.is_dir() {
                    UnlinkKind::Directory
                } else {
                    UnlinkKind::NonDirectory
                };
                upper.entry().unlink(
                    current_task,
                    upper.mount(),
                    name,
                    kind,
                    DirectoryMode::AllowAny,
                )?;
            }

            Ok(())
        })
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        self.node.as_mounter(current_task, || {
            loop {
                let (was_upper, underlying_node) = match self.node.upper.get() {
                    Some(upper) => (true, &upper.entry().node),
                    None => (
                        false,
                        &self
                            .node
                            .lower
                            .as_ref()
                            .expect("Expected either upper or lower node")
                            .entry()
                            .node,
                    ),
                };
                // Work-around to ensure that mounter `getattr` access is required when a caller tries
                // to `stat()` a file.
                security::check_fs_node_getattr_access(current_task, underlying_node)?;
                let refreshed =
                    underlying_node.fetch_and_refresh_info_with_flags(current_task, flags)?;
                let real_info = (!was_upper).then(|| clone_overlay_node_info(&refreshed));
                drop(refreshed);
                let mut lock = info.write();
                let real_info = if let Some(upper) = self.node.upper.get() {
                    if !was_upper {
                        // The node copied up concurrently while refreshing `lower`; retry on `upper`
                        // so mounter `getattr` checks and remote refreshes run against `upper`.
                        drop(lock);
                        continue;
                    }
                    // `OverlayStack::build_fs` restricts `upper_fs` to `FsLockDepType::Normal`
                    // (rejecting `Recursive` and `Fuse`), so reading `upper.info()` under
                    // `info.write()` obeys `FsNodeInfoRecursiveLevel -> FsNodeInfoLevel` and avoids
                    // regressing `overlay.info` behind concurrent `upper` updates (such as
                    // `set_posix_acl` or `chmod`).
                    clone_overlay_node_info(&upper.entry().node.info())
                } else {
                    real_info.expect("lower refresh populated real_info")
                };
                self.node.stack.store_node_info(&mut lock, real_info);
                return Ok(LockDepWriteGuard::downgrade(lock));
            }
        })
    }

    // Work-around to allow the append-only writes to proceed without `getattr` access checks,
    // which `fetch_and_refresh_info()`, above, would otherwise introduce.
    fn get_size(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<usize, Errno> {
        self.node
            .as_mounter(current_task, || self.node.main_entry().entry().node.get_size(current_task))
    }

    fn update_attributes(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        new_info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        // Outer `FsNode::update_attributes` already verified mounter access via
        // `OverlayNodeOps::check_setattr_access`; pass `FORCE` so we do not run the mounter's
        // SELinux check (and emit duplicate audit records) a second time on `upper`.
        const FORWARDED_ATTRS: FsNodeAttrFlags = FsNodeAttrFlags::TIME_MODIFY
            .union(FsNodeAttrFlags::TIME_ACCESS)
            .union(FsNodeAttrFlags::TIMES_NOW)
            .union(FsNodeAttrFlags::MODE)
            .union(FsNodeAttrFlags::UID)
            .union(FsNodeAttrFlags::GID)
            .union(FsNodeAttrFlags::RDEV)
            .union(FsNodeAttrFlags::TIME_CHANGE);
        let forwarded_attrs = has & FORWARDED_ATTRS;
        let forwarded = forwarded_attrs | FsNodeAttrFlags::FORCE;
        self.node.as_mounter(current_task, || {
            let upper = self.node.ensure_upper(current_task, &node.fs())?.entry();
            // When forwarding attributes and `upper`'s `ctime` lags `new_info.time_status_change`
            // (for example, copying up a lower node onto a backstop-clock upper filesystem), seed
            // `upper` so `upper.node.update_attributes(...)` advances `upper` (and any backing
            // monotonic floor) to match `overlay`'s resulting `ctime`, rolling back the pre-seed
            // on error. `FilesystemManaged` nodes already bumped `new_info.time_status_change`
            // before calling `update_attributes`, so seed `new_info.time_status_change - 1ns`;
            // unmanaged nodes call `update_ctime` afterward, so seed `new_info.time_status_change`.
            let seed_nanos = (!forwarded_attrs.is_empty()).then(|| {
                if self.node.stack.upper_manages_timestamps() {
                    new_info.time_status_change.into_nanos().saturating_sub(1)
                } else {
                    new_info.time_status_change.into_nanos()
                }
            });
            with_seeded_upper_ctime(&upper.node, seed_nanos, || {
                upper.node.update_attributes(current_task, forwarded, |info| {
                    if has.contains(FsNodeAttrFlags::TIME_MODIFY) {
                        info.time_modify = new_info.time_modify;
                    }
                    if has.contains(FsNodeAttrFlags::TIME_ACCESS) {
                        info.time_access = new_info.time_access;
                    }
                    if has.contains(FsNodeAttrFlags::MODE) {
                        info.mode = new_info.mode;
                    }
                    if has.contains(FsNodeAttrFlags::UID) {
                        info.uid = new_info.uid;
                    }
                    if has.contains(FsNodeAttrFlags::GID) {
                        info.gid = new_info.gid;
                    }
                    if has.contains(FsNodeAttrFlags::RDEV) {
                        info.rdev = new_info.rdev;
                    }
                    Ok(())
                })
            })
        })
    }

    fn update_atime(&self, _node: &FsNode) {
        // Check `upper` first so lower-only reads avoid mount/superblock checks. Skip forwarding
        // when either `upper`'s mount (e.g. a read-only bind mount) or `upper_fs`'s superblock is
        // read-only, while keeping Linux's behavior of not inheriting `upper`'s `NOATIME` (and
        // keeping `MountInfo::detached()` upper mounts working, since `detached()` only sets
        // `NOATIME`).
        if let Some(upper) = self.node.upper.get() {
            if upper.mount().flags().contains(MountFlags::RDONLY)
                || self
                    .node
                    .stack
                    .upper_fs
                    .options
                    .flags
                    .load(Ordering::Acquire)
                    .contains(FileSystemFlags::RDONLY)
            {
                return;
            }
            upper.entry().node.ops().update_atime(&upper.entry().node);
        }
    }

    fn update_ctime(&self, info: &mut FsNodeInfo) {
        // Mirror `upper`'s already-updated `time_status_change` when it moved forward, and still
        // advance `overlay` strictly past its prior `ctime` when `upper` lagged (for example after
        // `write` or `fallocate`). `OverlayStack::store_node_info` preserves that floor across
        // refreshes on unmanaged upper filesystems.
        if let Some(upper) = self.node.upper.get() {
            let upper_ctime = upper.entry().node.info().time_status_change;
            info.time_status_change =
                FsNode::clamp_ctime_past(upper_ctime, info.time_status_change);
        } else {
            info.time_status_change = FsNode::advance_ctime(info.time_status_change);
        }
    }

    fn append_lock_read<'a>(
        &'a self,
        node: &'a FsNode,
        current_task: &CurrentTask,
    ) -> Result<RwQueueReadGuard<'a>, Errno> {
        self.node.as_mounter(current_task, || {
            let upper_node = self.node.ensure_upper(current_task, &node.fs())?.entry.node.as_ref();
            upper_node.ops().append_lock_read(upper_node, current_task)
        })
    }

    fn append_lock_write<'a>(
        &'a self,
        node: &'a FsNode,
        current_task: &CurrentTask,
    ) -> Result<RwQueueWriteGuard<'a>, Errno> {
        self.node.as_mounter(current_task, || {
            let upper_node = self.node.ensure_upper(current_task, &node.fs())?.entry.node.as_ref();
            upper_node.ops().append_lock_write(upper_node, current_task)
        })
    }

    fn check_setattr_access(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        has: FsNodeAttrFlags,
        file: Option<&FileObject>,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            if let Some(upper) = self.node.upper.get() {
                upper.entry().node.check_setattr_access(current_task, has, file, audit_context)
            } else {
                // Verify mounter access against the overlay node without triggering copy-up on
                // denial; if allowed, the operation copies the file up before mutating it.
                security::check_fs_node_setattr_access(current_task, node, has, file, audit_context)
            }
        })
    }

    fn truncate(
        &self,
        guard: &AppendLockWriteGuard<'_>,
        node: &FsNode,
        current_task: &CurrentTask,
        file: Option<&FileObject>,
        length: u64,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            let upper = self.node.ensure_upper(current_task, &node.fs())?;
            let upper_file = file
                .and_then(|f| f.downcast_file::<OverlayFile>())
                .and_then(|f| f.upper_file().ok());
            let upper_file = upper_file.as_ref().map(|f| f as &FileObject);
            let upper_node = &upper.entry().node;
            upper_node.ops().truncate(guard, upper_node, current_task, upper_file, length)?;
            upper_node.update_ctime_mtime();
            Ok(())
        })
    }

    fn sync(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || match self.node.upper.get() {
            Some(upper) => upper.entry().node.ops().sync(&upper.entry().node, current_task),
            None => Ok(()),
        })
    }

    fn get_xattr(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        let entry = self
            .node
            .upper
            .get()
            .or(self.node.lower.as_ref())
            .expect("expect either lower or upper node");
        self.node.as_mounter(current_task, || {
            entry.entry().node.get_xattr(current_task, &entry.mount, name, max_size)
        })
    }

    fn set_xattr(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        value: &[u8],
        op: XattrOp,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            let upper = self.node.ensure_upper(current_task, &node.fs())?;
            upper.entry().node.set_xattr(current_task, &upper.mount, name, value, op)
        })
    }

    fn remove_xattr(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            let upper = self.node.ensure_upper(current_task, &node.fs())?;
            upper.entry().node.remove_xattr(current_task, &upper.mount, name)
        })
    }

    fn list_xattrs(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        self.node.as_mounter(current_task, || {
            let entry = self
                .node
                .upper
                .get()
                .or(self.node.lower.as_ref())
                .expect("expect either lower or upper node");
            entry.entry().node.list_xattrs(current_task, max_size)
        })
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::Uncached
    }

    fn get_posix_acl(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        let backing = &self.node.main_entry().entry().node;
        if backing.has_no_posix_acl(kind) {
            return Ok(None);
        }
        self.node.as_mounter(current_task, || backing.get_posix_acl(current_task, kind))
    }

    fn get_posix_acl_for_xattr(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        self.node.as_mounter(current_task, || {
            let backing = &self.node.main_entry().entry().node;
            security::check_fs_node_getxattr_access(current_task, backing, kind.xattr_name())?;
            backing.get_posix_acl_for_xattr(current_task, kind)
        })
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        // Match Linux 6.6.30 `ovl_set_or_remove_acl`: acquire upper write access (`EROFS`) before
        // checking upper ACL support (`ENOTSUP`), mounter credentials, or absent lower ACLs
        // (`ENODATA`).
        let _upper_write_guard = self.node.stack.work.mount().try_add_writer()?;
        if !self.node.stack.upper_fs.supports_posix_acl() {
            return error!(ENOTSUP);
        }
        match op {
            PosixAclSetOp::FromXattr { acl, owner_auth, sgid_auth } => {
                self.node.as_mounter(current_task, || {
                    // Verify mounter SELinux access before triggering copy-up, matching
                    // `OverlayNodeOps::check_setattr_access`.
                    let target: &FsNode =
                        self.node.upper.get().map_or(node, |upper| &upper.entry().node);
                    if acl.is_some() {
                        security::check_fs_node_setxattr_access(
                            current_task,
                            target,
                            kind.xattr_name(),
                            &[],
                            XattrOp::Set,
                        )?;
                    } else {
                        security::check_fs_node_removexattr_access(
                            current_task,
                            target,
                            kind.xattr_name(),
                        )?;
                    }
                    if acl.is_none() && self.node.upper.get().is_none() {
                        // Removing or clearing an absent ACL on a lower-only node returns
                        // `ENODATA` without triggering copy-up (after the upper write check above,
                        // matching Linux 6.6.30 `ovl_set_or_remove_acl`).
                        let has_lower_acl =
                            self.node.lower.as_ref().map_or(Ok(false), |lower| {
                                let lower_node = &lower.entry().node;
                                if lower_node.has_no_posix_acl(kind) {
                                    return Ok(false);
                                }
                                Ok(lower_node.get_posix_acl(current_task, kind)?.is_some())
                            })?;
                        if !has_lower_acl && self.node.upper.get().is_none() {
                            return error!(ENODATA);
                        }
                    }
                    // Match Linux `ovl_set_or_remove_acl`: copy up to `upper` before checking
                    // mounter ownership/`CAP_FOWNER` (`vfs_set_acl`/`vfs_remove_acl` runs on the
                    // promoted upper inode after `ovl_copy_up`).
                    let upper = self.node.ensure_upper(current_task, &node.fs())?;
                    let upper_node = &upper.entry().node;
                    let (upper_uid, upper_gid, has_sgid) = {
                        let upper_info = upper_node.info();
                        (
                            upper_info.uid,
                            upper_info.gid,
                            upper_info.mode.intersects(FileMode::ISGID),
                        )
                    };
                    let mounter_owner_auth = PosixAclOwnerAuth::check(current_task, upper_uid)?;
                    let owner_auth = owner_auth.intersect(mounter_owner_auth)?;
                    let sgid_auth = if kind == PosixAclKind::Access
                        && acl.is_some()
                        && sgid_auth != PosixAclSgidAuth::Clear
                    {
                        sgid_auth.intersect(PosixAclSgidAuth::check(
                            current_task,
                            upper_gid,
                            has_sgid,
                        ))
                    } else {
                        PosixAclSgidAuth::Clear
                    };
                    node.update_info(|info| {
                        with_seeded_upper_ctime(
                            upper_node,
                            Some(info.time_status_change.into_nanos()),
                            || {
                                upper_node.apply_posix_acl_op(
                                    current_task,
                                    kind,
                                    PosixAclSetOp::FromXattr { acl, owner_auth, sgid_auth },
                                )
                            },
                        )?;
                        let upper_info = upper_node.info();
                        info.mode = upper_info.mode;
                        info.time_status_change =
                            info.time_status_change.max(upper_info.time_status_change);
                        Ok(())
                    })
                })
            }
            on_create @ PosixAclSetOp::OnCreate { .. } => {
                self.node.as_mounter(current_task, || {
                    let upper = self.node.ensure_upper(current_task, &node.fs())?;
                    upper.entry().node.apply_posix_acl_op(current_task, kind, on_create)
                })
            }
        }
    }

    fn forget(self: Box<Self>, _current_task: &CurrentTask, info: FsNodeInfo) -> Result<(), Errno> {
        if !info.mode.is_dir() {
            self.node.stack.node_cache.remove(&self.node);
        }
        Ok(())
    }
}
struct OverlayDirectory {
    node: Arc<OverlayNode>,
    dir_entries: LockDepRwLock<DirEntries, OverlayFsDirEntriesLock>,
}

impl OverlayDirectory {
    fn refresh_dir_entries(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        let mut entries = DirEntries::new();

        let upper_is_opaque = self.node.upper_is_opaque.get().is_some();
        let merge_with_lower = self.node.lower.is_some() && !upper_is_opaque;

        // First enumerate entries in the upper dir. Then enumerate the lower dir and add only
        // items that are not present in the upper.
        let mut upper_set = BTreeSet::new();
        if let Some(dir) = self.node.upper.get() {
            for item in dir.read_dir_entries(current_task)?.drain(..) {
                // Fill `upper_set` only if we will need it later.
                if merge_with_lower {
                    upper_set.insert(item.name.clone());
                }
                if !dir.is_whiteout_child(current_task, &item)? {
                    entries.push(item);
                }
            }
        }

        if merge_with_lower {
            if let Some(dir) = &self.node.lower {
                for item in dir.read_dir_entries(current_task)?.drain(..) {
                    if !upper_set.contains(&item.name)
                        && !dir.is_whiteout_child(current_task, &item)?
                    {
                        entries.push(item);
                    }
                }
            }
        }

        *self.dir_entries.write() = entries;

        Ok(())
    }
}

impl FileOps for OverlayDirectory {
    fileops_impl_directory!();

    fn seek(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        self.node
            .as_mounter(current_task, || default_seek(current_offset, target, || error!(EINVAL)))
    }

    fn readdir(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            if sink.offset() == 0 {
                self.refresh_dir_entries(current_task)?;
            }

            emit_dotdot(file, sink)?;

            for item in self.dir_entries.read().iter().skip(sink.offset() as usize - 2) {
                sink.add(item.inode_num, sink.offset() + 1, item.entry_type, item.name.as_ref())?;
            }

            Ok(())
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayFileLayer {
    Lower,
    Upper,
}

struct OverlayFile {
    node: Arc<OverlayNode>,
    flags: OpenFlags,
    state: LockDepRwLock<OverlayFileLayer, OverlayFsStateLock>,
    /// Current backing file handle. Always populated and mutated only under `self.state.write()`,
    /// allowing lock-free reads from `can_map_executable()` (called under
    /// `MemoryManagerStateLock`), `supports_shared_mmap_write_upgrade()`, and `flush()`.
    file: LockGuarded<RcuArc<FileReleaser>, OverlayFileLayer>,
}

impl OverlayFile {
    fn new(
        node: Arc<OverlayNode>,
        flags: OpenFlags,
        layer: OverlayFileLayer,
        file: FileHandle,
    ) -> Self {
        Self {
            node,
            flags,
            state: LockDepRwLock::new(layer),
            file: LockGuarded::new(RcuArc::new(Some(file))),
        }
    }

    fn current_file(&self) -> FileHandle {
        self.file.upgrade().expect("OverlayFile always has a backing file")
    }

    /// Returns the upper file, or `EBADF` if this file was not opened for writing and promoted.
    fn upper_file(&self) -> Result<FileHandle, Errno> {
        let state = self.state.read();
        match *state {
            OverlayFileLayer::Upper => Ok(self.current_file()),
            OverlayFileLayer::Lower => error!(EBADF),
        }
    }

    /// Returns the current backing file handle, reopening from the upper layer if the node has
    /// been copied up since this file was opened.
    fn backing_file(&self, current_task: &CurrentTask) -> Result<FileHandle, Errno> {
        {
            let state = self.state.read();
            if *state == OverlayFileLayer::Upper || self.node.upper.get().is_none() {
                return Ok(self.current_file());
            }
        }

        // Reopen outside `self.state` so `OverlayFsStateLock` is not held across `open_anonymous`.
        let upper = self.node.upper.get().expect("upper OnceCell cannot be unset");
        let upper_file =
            upper.entry().open_anonymous(current_task, self.flags - OpenFlags::TRUNC)?;
        let mut write_state = self.state.write();
        let (result, replaced) = if *write_state == OverlayFileLayer::Lower {
            let replaced = self.file.write(&write_state).swap(Some(upper_file.clone()));
            *write_state = OverlayFileLayer::Upper;
            (upper_file, replaced)
        } else {
            (self.current_file(), Some(upper_file))
        };
        // Drop the lock before dropping any replaced/unused `FileHandle`.
        std::mem::drop(write_state);
        std::mem::drop(replaced);
        Ok(result)
    }

    /// Returns the backing `FileHandle` to sync, or `Ok(None)` if the file has not been promoted
    /// to the upper layer (skipping read-only lower layers, matching Linux overlayfs).
    fn file_for_sync(&self, current_task: &CurrentTask) -> Result<Option<FileHandle>, Errno> {
        if self.node.upper.get().is_none() {
            return Ok(None);
        }
        self.backing_file(current_task).map(Some)
    }
}

impl FileOps for OverlayFile {
    fileops_impl_seekable!();

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        self.node.as_mounter(current_task, || {
            let file = self.backing_file(current_task)?;
            security::file_permission(current_task, &file, security::PermissionFlags::READ)?;
            file.ops().read(&file, current_task, offset, data)
        })
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.node.as_mounter(current_task, || {
            // `write()` should be called only for files that were opened for write, and that
            // required the file to be promoted to the upper FS.
            let file = self.upper_file()?;
            security::file_permission(current_task, &file, security::PermissionFlags::WRITE)?;
            file.ops().write(&file, current_task, offset, data)
        })
    }

    fn fallocate(
        &self,
        guard: &AppendLockWriteGuard<'_>,
        file: &FileObject,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        let upper_file = self.upper_file()?;
        // Mirror Linux's overlayfs `fallocate` (see
        // https://docs.kernel.org/filesystems/overlayfs.html#permission-model for the
        // caller-vs-mounter credential model):
        // 1. Copy current upper attributes onto the overlay node and clear privileges on the
        //    overlay file under caller credentials (evaluating caller `CAP_FSETID`, while
        //    `OverlayNodeOps` switches to mounter credentials for upper attribute/xattr updates).
        // 2. Switch to mounter credentials and delegate to the upper file's `fallocate`, letting
        //    the upper filesystem perform its own `clear_privilege_bits` pass under mounter
        //    credentials.
        // 3. Copy updated upper attributes (including size and any upper mode changes) back onto
        //    the overlay node even if the upper `fallocate` returns an error.
        let copy_upper_attr = || {
            file.node().update_info(|info| {
                let real_info = clone_overlay_node_info(&upper_file.node().info());
                self.node.stack.store_node_info(info, real_info);
            });
            if upper_file.node().has_no_privileges() {
                file.node().set_has_no_privileges_if_not_suid_or_sgid();
            }
        };
        copy_upper_attr();
        file.node().clear_privilege_bits(current_task)?;
        let result = self.node.as_mounter(current_task, || {
            security::file_permission(current_task, &upper_file, security::PermissionFlags::WRITE)?;
            upper_file.ops().fallocate(guard, &upper_file, current_task, mode, offset, length)?;
            upper_file.node().update_ctime_mtime();
            Ok(())
        });
        copy_upper_attr();
        result
    }

    fn sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            if let Some(backing) = self.file_for_sync(current_task)? {
                backing.ops().sync(&backing, current_task)?;
            }
            Ok(())
        })
    }

    fn data_sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.node.as_mounter(current_task, || {
            if let Some(backing) = self.file_for_sync(current_task)? {
                backing.ops().data_sync(&backing, current_task)?;
            }
            Ok(())
        })
    }

    fn flush(&self, _file: &FileObject, current_task: &CurrentTask) {
        self.node.as_mounter(current_task, || {
            let file = self.current_file();
            file.ops().flush(&file, current_task)
        })
    }

    fn get_memory(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: starnix_core::mm::ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.node.as_mounter(current_task, || {
            let file = self.backing_file(current_task)?;
            // Note that the VMO returned here will not be updated if the file is promoted to upper
            // FS later. This is consistent with OverlayFS behavior on Linux, see
            // https://docs.kernel.org/filesystems/overlayfs.html#non-standard-behavior .
            file.get_memory(current_task, length, prot)
        })
    }

    fn can_map_executable(&self) -> bool {
        self.current_file().can_map_executable()
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.current_file().supports_shared_mmap_write_upgrade()
    }
}

pub fn new_overlay_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    OverlayStack::new_fs(current_task, options)
}

/// Cache that deduplicates live outer overlay `FsNode`s by underlying `FsNode` identity.
///
/// Keyed by `WeakKey<FsNodeReleaser>` rather than `ino` because `lower_fs` and `upper_fs` have
/// independent `ino` namespaces, and copy-up changes the underlying inode. `WeakKey` keeps the
/// underlying `Arc` allocation pinned until removal, preventing pointer-reuse ABA collisions.
#[derive(Default)]
struct OverlayNodeCache {
    nodes: LockDepMutex<HashMap<WeakKey<FsNodeReleaser>, WeakFsNodeHandle>, OverlayFsNodeCacheLock>,
}

impl OverlayNodeCache {
    fn get_or_create(
        &self,
        underlying: &FsNodeHandle,
        create_fn: impl FnOnce() -> FsNodeHandle,
    ) -> FsNodeHandle {
        let mut nodes = self.nodes.lock();
        if let Some(outer) = nodes.get(&PtrKey::from(underlying)).and_then(Weak::upgrade) {
            return outer;
        }
        let outer = create_fn();
        nodes.insert(WeakKey::from(underlying), Arc::downgrade(&outer));
        outer
    }

    fn remove_if_matches(
        nodes: &mut HashMap<WeakKey<FsNodeReleaser>, WeakFsNodeHandle>,
        underlying: &FsNodeHandle,
        outer: &WeakFsNodeHandle,
    ) {
        let key = PtrKey::from(underlying);
        if let Some(entry_outer) = nodes.get(&key)
            && (Weak::ptr_eq(entry_outer, outer) || entry_outer.strong_count() == 0)
        {
            nodes.remove(&key);
        }
    }

    fn insert(&self, underlying: &FsNodeHandle, outer: &WeakFsNodeHandle) {
        self.nodes.lock().insert(WeakKey::from(underlying), outer.clone());
    }

    fn remove_entry(&self, underlying: &FsNodeHandle, outer: &WeakFsNodeHandle) {
        let mut nodes = self.nodes.lock();
        Self::remove_if_matches(&mut nodes, underlying, outer);
    }

    fn remove(&self, node: &OverlayNode) {
        let Some(outer) = node.fs_node.get() else {
            return;
        };
        let mut nodes = self.nodes.lock();
        for underlying in [node.upper.get(), node.lower.as_ref()].into_iter().flatten() {
            Self::remove_if_matches(&mut nodes, &underlying.entry().node, outer);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.nodes.lock().len()
    }
}

pub struct OverlayStack {
    // Keep references to the underlying file systems to ensure they outlive `overlayfs` since
    // they may be unmounted before overlayfs.
    #[allow(unused)]
    lower_fs: FileSystemHandle,
    upper_fs: FileSystemHandle,

    work: ActiveEntry,

    // Used when interacting with the `upper_fs`, `lower_fs` or `work` directories.
    mounter: Arc<Credentials>,

    node_cache: OverlayNodeCache,
}

impl OverlayStack {
    fn compute_stack_depth(lower_fs: &FileSystemHandle, upper_fs: &FileSystemHandle) -> u32 {
        std::cmp::max(lower_fs.stack_depth(), upper_fs.stack_depth()).saturating_add(1)
    }

    fn stack_depth(&self) -> u32 {
        Self::compute_stack_depth(&self.lower_fs, &self.upper_fs)
    }

    fn upper_manages_timestamps(&self) -> bool {
        self.upper_fs.timestamp_policy() == TimestampPolicy::FilesystemManaged
    }

    /// Stores `real_info` cloned from a backing node into `overlay_info`, keeping
    /// `time_status_change` monotonic when `upper_fs` does not manage timestamps.
    fn store_node_info(&self, overlay_info: &mut FsNodeInfo, mut real_info: FsNodeInfo) {
        if !self.upper_manages_timestamps() {
            real_info.time_status_change =
                real_info.time_status_change.max(overlay_info.time_status_change);
        }
        *overlay_info = real_info;
    }

    fn build_fs(
        kernel: &Kernel,
        lower: ActiveEntry,
        upper: ActiveEntry,
        prepare_work: impl FnOnce() -> Result<ActiveEntry, Errno>,
        mounter: Arc<Credentials>,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let lower_fs = lower.entry().node.fs();
        let upper_fs = upper.entry().node.fs();

        if upper_fs.fs_lockdep_type() != FsLockDepType::Normal {
            // Non-normal filesystems (such as OverlayFS itself or FUSE) are not supported as upper
            // filesystems.
            return error!(EINVAL);
        }

        let stack_depth = Self::compute_stack_depth(&lower_fs, &upper_fs);
        if stack_depth > FILESYSTEM_MAX_STACK_DEPTH {
            log_warn!(
                "overlayfs: maximum fs stacking depth exceeded ({} > {})",
                stack_depth,
                FILESYSTEM_MAX_STACK_DEPTH
            );
            return error!(EINVAL);
        }

        let work = prepare_work()?;
        let stack = Arc::new(OverlayStack {
            lower_fs,
            upper_fs,
            work,
            mounter,
            node_cache: Default::default(),
        });

        let root_node = OverlayNode::new(stack.clone(), Some(lower), Some(upper), None);
        let root_info = clone_overlay_node_info(&root_node.main_entry().entry().node.info());
        let fs = FileSystem::new(kernel, CacheMode::Uncached, OverlayFs { stack }, options)?;
        let root_ino = fs.allocate_ino();
        fs.create_root_with_info(root_ino, OverlayNodeOps { node: root_node }, root_info);
        Ok(fs)
    }

    fn new_fs(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        match options.params.get("redirect_dir".as_bytes()) {
            None => (),
            Some(o) if o == "off" => (),
            Some(_) => {
                track_stub!(TODO("https://fxbug.dev/322874205"), "overlayfs redirect_dir");
                return error!(ENOTSUP);
            }
        }

        let lower = resolve_dir_param(current_task, &options.params, "lowerdir".into())?;
        let upper = resolve_dir_param(current_task, &options.params, "upperdir".into())?;
        let work_base = resolve_dir_param(current_task, &options.params, "workdir".into())?;

        if !Arc::ptr_eq(&upper.entry().node.fs(), &work_base.entry().node.fs())
            || upper.mount() != work_base.mount()
        {
            log_warn!("overlayfs: upperdir and workdir must be on the same mount");
            return error!(EINVAL);
        }
        if upper.entry().is_descendant_of(work_base.entry())
            || work_base.entry().is_descendant_of(upper.entry())
        {
            log_warn!("overlayfs: upperdir and workdir must not overlap");
            return error!(EINVAL);
        }
        if Arc::ptr_eq(&lower.entry().node.fs(), &work_base.entry().node.fs())
            && (lower.entry().is_descendant_of(work_base.entry())
                || work_base.entry().is_descendant_of(lower.entry()))
        {
            log_warn!("overlayfs: lowerdir and workdir must not overlap");
            return error!(EINVAL);
        }

        Self::build_fs(
            current_task.kernel(),
            lower,
            upper,
            || Self::prepare_work_dir(current_task, &work_base),
            current_task.current_creds().clone(),
            options,
        )
    }

    /// Given a filesystem, wraps it in a tmpfs-backed writable overlayfs.
    pub fn wrap_fs_in_writable_layer(
        current_task: &CurrentTask,
        rootfs: FileSystemHandle,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();
        let lower = ActiveEntry { entry: rootfs.root().clone(), mount: MountInfo::detached() };
        let lower_info = lower.entry().node.fetch_and_refresh_info(current_task)?.clone();

        // Create upper and work directories in an invisible tmpfs.
        let invisible_tmp = TmpFs::new_fs(kernel);
        let create_dir =
            |name: &FsStr, mode: FileMode, cred: FsCred| -> Result<ActiveEntry, Errno> {
                let mut creds = Credentials::clone(&Credentials::root());
                creds.fsuid = cred.uid;
                creds.fsgid = cred.gid;
                current_task.override_creds(Arc::new(creds), || {
                    let create_dir_node = |dir: &FsNodeHandle, mount: &MountInfo, name: &FsStr| {
                        dir.create_node(current_task, mount, name, mode, DeviceId::NONE)
                    };
                    let mount = MountInfo::detached();
                    let root = invisible_tmp.root();
                    let entry = root.create_entry(current_task, &mount, name, create_dir_node)?;
                    Ok(ActiveEntry { entry, mount })
                })
            };
        let upper = create_dir("upper".into(), lower_info.mode, lower_info.cred())?;
        current_task.override_creds(Credentials::root(), || {
            let copy_up_acls = prepare_copy_up_posix_acls(
                current_task,
                &lower.entry().node,
                &invisible_tmp,
                lower_info.mode,
            )?;
            apply_copy_up_posix_acls(current_task, &upper.entry().node, copy_up_acls)
        })?;

        Self::build_fs(
            kernel,
            lower,
            upper,
            || create_dir("work".into(), mode!(IFDIR, 0o700), FsCred::root()),
            Credentials::root(),
            FileSystemOptions::default(),
        )
    }

    // Helper used to create new entry called `name` in `target_dir` in the upper FS.
    // 1. Calls `try_create` to create a new entry in `work`. It is called repeateadly with a
    //    new name until it returns any result other than `EEXIST`.
    // 2. `do_init` is called to initilize the contents and the attributes of the new entry, etc.
    // 3. The new entry is moved to `target_dir`. If there is an existing entry called `name` in
    //    `target_dir` then it's replaced with the new entry.
    // The temp file is cleared from the work dir if either of the last two steps fails.
    fn create_upper_entry<FCreate, FInit>(
        &self,
        current_task: &CurrentTask,
        target_dir: &ActiveEntry,
        name: &FsStr,
        try_create: FCreate,
        do_init: FInit,
    ) -> Result<ActiveEntry, Errno>
    where
        FCreate: Fn(&ActiveEntry, &FsStr) -> Result<ActiveEntry, Errno>,
        FInit: FnOnce(&ActiveEntry) -> Result<(), Errno>,
    {
        self.create_upper_entry_with_rename(
            current_task,
            target_dir,
            name,
            try_create,
            do_init,
            |rename| rename(),
        )
    }

    fn create_upper_entry_with_rename<FCreate, FInit, FRename>(
        &self,
        current_task: &CurrentTask,
        target_dir: &ActiveEntry,
        name: &FsStr,
        try_create: FCreate,
        do_init: FInit,
        around_rename: FRename,
    ) -> Result<ActiveEntry, Errno>
    where
        FCreate: Fn(&ActiveEntry, &FsStr) -> Result<ActiveEntry, Errno>,
        FInit: FnOnce(&ActiveEntry) -> Result<(), Errno>,
        FRename: FnOnce(&mut dyn FnMut() -> Result<(), Errno>) -> Result<(), Errno>,
    {
        let mut rng = rand::rng();
        let (temp_name, entry) = loop {
            let x: u64 = rng.random();
            let temp_name = FsString::from(format!("tmp{:x}", x));
            match try_create(&self.work, temp_name.as_ref()) {
                Err(err) if err.code == EEXIST => continue,
                Err(err) => return Err(err),
                Ok(entry) => break (temp_name, entry),
            }
        };

        do_init(&entry)
            .and_then(|()| {
                let mut do_rename = || {
                    DirEntry::rename(
                        current_task,
                        self.work.entry(),
                        self.work.mount(),
                        temp_name.as_ref(),
                        target_dir.entry(),
                        target_dir.mount(),
                        name,
                        RenameFlags::REPLACE_ANY,
                    )
                };
                around_rename(&mut do_rename)
            })
            .map_err(|e| {
                // Remove the temp entry in case of a failure.
                let unlink_kind = if entry.entry().node.is_dir() {
                    UnlinkKind::Directory
                } else {
                    UnlinkKind::NonDirectory
                };
                self.work
                    .entry()
                    .unlink(
                        current_task,
                        self.work.mount(),
                        temp_name.as_ref(),
                        unlink_kind,
                        DirectoryMode::AllowAny,
                    )
                    .unwrap_or_else(|e| {
                        log_error!("Failed to cleanup work dir after an error: {}", e)
                    });
                e
            })?;

        Ok(entry)
    }

    fn scan_dir_for_remove(
        current_task: &CurrentTask,
        dir: &ActiveEntry,
    ) -> Result<(Vec<(FsString, ActiveEntry)>, Vec<FsString>), Errno> {
        dir.require_no_mounts()?;
        let mut subdirs = Vec::new();
        let mut non_dirs = Vec::new();
        for item in dir.read_dir_entries(current_task)? {
            let child = dir.component_lookup(current_task, item.name.as_ref())?;
            child.require_no_mounts()?;
            if child.entry().node.is_dir() {
                subdirs.push((item.name, child));
            } else {
                non_dirs.push(item.name);
            }
        }
        Ok((subdirs, non_dirs))
    }

    /// Recursively unlinks `dir` (named `name` under `parent`) and all of its contents.
    fn remove_dir_all(
        current_task: &CurrentTask,
        parent: &ActiveEntry,
        name: &FsStr,
        dir: ActiveEntry,
    ) -> Result<(), Errno> {
        // Attempt `rmdir` directly first so an already-empty directory can be removed without
        // opening or reading it.
        match parent.entry().unlink(
            current_task,
            parent.mount(),
            name,
            UnlinkKind::Directory,
            DirectoryMode::AllowAny,
        ) {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.code, ENOTEMPTY | EEXIST) => {}
            Err(err) => return Err(err),
        }

        // Walk the subtree before modifying anything so any nested submount aborts cleanly with
        // `EBUSY` before partial unlinking, recording directories in pre-order (unlinked bottom-up
        // via `.rev()`).
        let mut to_remove = Vec::new();
        let mut pending = vec![(parent.clone(), name.to_owned(), dir)];
        while let Some((parent, name, dir)) = pending.pop() {
            let (subdirs, non_dirs) = Self::scan_dir_for_remove(current_task, &dir)?;
            for (child_name, child) in subdirs {
                pending.push((dir.clone(), child_name, child));
            }
            to_remove.push((parent, name, dir, non_dirs));
        }

        for (parent, name, dir, non_dirs) in to_remove.into_iter().rev() {
            for child_name in non_dirs {
                dir.entry().unlink(
                    current_task,
                    dir.mount(),
                    child_name.as_ref(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )?;
            }
            parent.entry().unlink(
                current_task,
                parent.mount(),
                name.as_ref(),
                UnlinkKind::Directory,
                DirectoryMode::AllowAny,
            )?;
        }
        Ok(())
    }

    /// Prepares a private `work` subdirectory inside `work_base`, clearing any stale contents or
    /// inherited `S_ISGID` mode bits so staged nodes do not inherit `workdir` metadata.
    fn prepare_work_dir(
        current_task: &CurrentTask,
        work_base: &ActiveEntry,
    ) -> Result<ActiveEntry, Errno> {
        match work_base.component_lookup(current_task, "work".into()) {
            Ok(existing) => {
                if !existing.entry().node.is_dir() {
                    log_warn!("overlayfs: workdir/work is not a directory");
                    return error!(EINVAL);
                }
                Self::remove_dir_all(current_task, work_base, "work".into(), existing)?;
            }
            Err(e) if e.code == ENOENT => {}
            Err(e) => return Err(e),
        }

        let work = work_base.create_entry(current_task, "work".into(), |dir, mount, name| {
            dir.create_node(current_task, mount, name, mode!(IFDIR, 0o000), DeviceId::NONE)
        })?;
        // Strip any inherited `S_ISGID`/mode bits so `work` stays `0o000` and does not alter
        // staged children, then verify the mounter can still search and write `work` (e.g. holds
        // `CAP_DAC_OVERRIDE` / SELinux `write` + `search`).
        let init_result = (|| -> Result<(), Errno> {
            if work.entry().node.fetch_and_refresh_info(current_task)?.mode != mode!(IFDIR, 0o000) {
                work.entry().node.update_attributes(
                    current_task,
                    FsNodeAttrFlags::empty(),
                    |node_info| {
                        node_info.mode = mode!(IFDIR, 0o000);
                        Ok(())
                    },
                )?;
            }
            work.entry().node.check_access(
                current_task,
                work.mount(),
                PermissionFlags::WRITE | PermissionFlags::EXEC,
                CheckAccessReason::InternalPermissionChecks,
                work.entry(),
            )
        })();
        if let Err(err) = init_result {
            work_base
                .entry()
                .unlink(
                    current_task,
                    work_base.mount(),
                    "work".into(),
                    UnlinkKind::Directory,
                    DirectoryMode::AllowAny,
                )
                .unwrap_or_else(|e| log_error!("Failed to cleanup work dir after an error: {}", e));
            return Err(err);
        }
        Ok(work)
    }
}

struct OverlayFs {
    stack: Arc<OverlayStack>,
}

impl FileSystemOps for OverlayFs {
    fn fs_lockdep_type(&self) -> FsLockDepType {
        FsLockDepType::Recursive
    }

    fn stack_depth(&self) -> u32 {
        self.stack.stack_depth()
    }

    fn statfs(&self, _fs: &FileSystem, current_task: &CurrentTask) -> Result<statfs, Errno> {
        current_task
            .override_creds(self.stack.mounter.clone(), || self.stack.upper_fs.statfs(current_task))
    }

    fn sync(&self, _fs: &FileSystem, current_task: &CurrentTask) -> Result<(), Errno> {
        current_task
            .override_creds(self.stack.mounter.clone(), || self.stack.upper_fs.sync(current_task))
    }

    fn name(&self) -> &'static FsStr {
        "overlay".into()
    }

    fn timestamp_policy(&self) -> TimestampPolicy {
        self.stack.upper_fs.timestamp_policy()
    }

    fn is_storage_backed(&self) -> bool {
        self.stack.lower_fs.is_storage_backed() || self.stack.upper_fs.is_storage_backed()
    }

    fn supports_posix_acl(&self) -> bool {
        self.stack.lower_fs.supports_posix_acl() || self.stack.upper_fs.supports_posix_acl()
    }

    fn rename(
        &self,
        _fs: &FileSystem,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        let old_parent = &context.old_parent().node;
        let new_parent = &context.new_parent().node;
        let renamed = &context.renamed.node;
        current_task.override_creds(self.stack.mounter.clone(), || {
            let renamed_overlay = OverlayNode::from_fs_node(renamed)?;
            if renamed_overlay.has_lower() && renamed_overlay.main_entry().entry().node.is_dir() {
                // Return EXDEV for directory renames. Potentially they may be handled with the
                // `redirect_dir` feature, but it's not implemented here yet.
                // See https://docs.kernel.org/filesystems/overlayfs.html#renaming-directories
                return error!(EXDEV);
            }
            renamed_overlay.ensure_upper(current_task, &renamed.fs())?;

            let old_parent_overlay = OverlayNode::from_fs_node(old_parent)?;
            let old_parent_upper = old_parent_overlay.ensure_upper(current_task, &renamed.fs())?;

            let new_parent_overlay = OverlayNode::from_fs_node(new_parent)?;
            let new_parent_upper = new_parent_overlay.ensure_upper(current_task, &renamed.fs())?;

            let need_whiteout = old_parent_overlay.lower_entry_exists(current_task, old_name)?;

            DirEntry::rename(
                current_task,
                old_parent_upper.entry(),
                old_parent_upper.mount(),
                old_name,
                new_parent_upper.entry(),
                new_parent_upper.mount(),
                new_name,
                RenameFlags::REPLACE_ANY,
            )?;

            // If the old node existed in lower FS, then override it in the upper FS with a
            // whiteout.
            if need_whiteout {
                match old_parent_upper.create_whiteout(current_task, old_name) {
                    Err(e) => log_warn!("overlayfs: failed to create whiteout for {old_name}: {e}"),
                    Ok(_) => (),
                }
            }

            Ok(())
        })
    }

    fn unmount(&self) {}

    fn sub_filesystems(&self) -> Vec<Arc<FileSystem>> {
        vec![self.stack.lower_fs.clone(), self.stack.upper_fs.clone()]
    }
}

/// Helper used to resolve directories passed in mount options. The directory is resolved in the
/// namespace of the calling process, but only `DirEntry` is returned (detached from the
/// namespace). The corresponding file systems may be unmounted before overlayfs that uses them.
fn resolve_dir_param(
    current_task: &CurrentTask,
    params: &MountParams,
    name: &FsStr,
) -> Result<ActiveEntry, Errno> {
    let path = params.get(&**name).ok_or_else(|| {
        log_error!("overlayfs: {name} was not specified");
        errno!(EINVAL)
    })?;

    current_task
        .open_file(path.as_ref(), OpenFlags::RDONLY | OpenFlags::DIRECTORY)
        .map(|f| ActiveEntry { entry: f.name.entry.clone(), mount: f.name.mount.to_passive() })
        .map_err(|e| {
            log_error!("overlayfs: Failed to lookup {path}: {}", e);
            e
        })
}

/// Copies file content from one file to another.
fn copy_file_content(
    current_task: &CurrentTask,
    from: &ActiveEntry,
    to: &ActiveEntry,
) -> Result<(), Errno> {
    let from_file = from.entry().open_anonymous(current_task, OpenFlags::RDONLY)?;
    let to_file = to.entry().open_anonymous(current_task, OpenFlags::WRONLY)?;

    security::fs_node_permission(
        current_task,
        from_file.node().as_ref(),
        security::PermissionFlags::READ,
        (&**from_file).into(),
    )?;
    security::fs_node_permission(
        current_task,
        to_file.node().as_ref(),
        security::PermissionFlags::WRITE,
        (&**to_file).into(),
    )?;

    const BUFFER_SIZE: usize = 4096;

    let mut read_offset = 0;
    let mut write_offset = 0;
    loop {
        // TODO(sergeyu): Reuse buffer between iterations.

        let mut output_buffer = VecOutputBuffer::new(BUFFER_SIZE);
        let bytes_read =
            from_file.ops().read(&from_file, current_task, read_offset, &mut output_buffer)?;
        if bytes_read == 0 {
            break;
        }
        read_offset += bytes_read;

        let buffer: Vec<u8> = output_buffer.into();
        let mut input_buffer = VecInputBuffer::from(buffer);
        while input_buffer.available() > 0 {
            write_offset +=
                to_file.ops().write(&to_file, current_task, write_offset, &mut input_buffer)?;
        }
    }

    to_file.ops().data_sync(&to_file, current_task)?;

    Ok(())
}

/// Temporarily seeds `upper_node`'s cached `ctime` up to `seed_nanos` before running `f` so
/// upper mutations advance monotonically past an ahead overlay `ctime`, rolling the pre-seed back
/// if `f` returns an error and no concurrent update moved `upper_node`'s `ctime` past the seed.
fn with_seeded_upper_ctime<T>(
    upper_node: &FsNode,
    seed_nanos: Option<i64>,
    f: impl FnOnce() -> Result<T, Errno>,
) -> Result<T, Errno> {
    let seeded = seed_nanos.and_then(|nanos| {
        let seed = zx::Instant::from_nanos(nanos);
        if upper_node.info().time_status_change >= seed {
            return None;
        }
        let mut prev = None;
        upper_node.update_info(|upper_info| {
            if upper_info.time_status_change < seed {
                prev = Some(upper_info.time_status_change);
                upper_info.time_status_change = seed;
            }
        });
        prev.map(|prev_ctime| (prev_ctime, seed))
    });
    let result = f();
    if result.is_err()
        && let Some((prev_ctime, seed)) = seeded
    {
        upper_node.update_info(|upper_info| {
            if upper_info.time_status_change == seed {
                upper_info.time_status_change = prev_ctime;
            }
        });
    }
    result
}

#[derive(Default)]
struct CopyUpPosixAcls {
    access: Option<Arc<PosixAcl>>,
    default: Option<Arc<PosixAcl>>,
}

/// Reads any POSIX.1e access and (for directories) default ACLs from `lower` before copy-up
/// stages data in `upper_fs`, enforcing mounter `getxattr` checks and failing early with
/// `ENOTSUP` if a lower ACL cannot be persisted on a non-ACL `upper_fs`.
///
/// Must be called under mounter credentials (or root during `wrap_fs_in_writable_layer`).
fn prepare_copy_up_posix_acls(
    current_task: &CurrentTask,
    lower: &FsNode,
    upper_fs: &FileSystem,
    mode: FileMode,
) -> Result<CopyUpPosixAcls, Errno> {
    if mode.is_lnk() {
        return Ok(CopyUpPosixAcls::default());
    }
    let mut acls = CopyUpPosixAcls::default();
    let kinds: &[PosixAclKind] = if mode.is_dir() {
        &[PosixAclKind::Access, PosixAclKind::Default]
    } else {
        &[PosixAclKind::Access]
    };
    for &kind in kinds {
        if lower.has_no_posix_acl(kind) {
            continue;
        }
        if lower.get_posix_acl(current_task, kind)?.is_none() {
            continue;
        }
        security::check_fs_node_getxattr_access(current_task, lower, kind.xattr_name())?;
        // Re-fetch via `get_posix_acl_for_xattr` so stacked `OverlayFs` lowers also enforce
        // inner-mounter `getattr` checks on directories and special files without adding extra
        // audits on non-ACL copy-ups.
        let Some(acl) = lower.get_posix_acl_for_xattr(current_task, kind)? else {
            continue;
        };
        if !upper_fs.supports_posix_acl() {
            return error!(ENOTSUP);
        }
        match kind {
            PosixAclKind::Access => acls.access = Some(acl),
            PosixAclKind::Default => acls.default = Some(acl),
        }
    }
    Ok(acls)
}

/// Applies pre-fetched POSIX.1e ACLs onto a newly staged `upper` node during copy-up without an
/// xattr wire encode/decode round-trip.
///
/// Must be called under mounter credentials (or root during `wrap_fs_in_writable_layer`) after
/// `upper`'s mode has been initialized from `lower`.
fn apply_copy_up_posix_acls(
    current_task: &CurrentTask,
    upper: &FsNode,
    acls: CopyUpPosixAcls,
) -> Result<(), Errno> {
    for (kind, acl) in [(PosixAclKind::Access, acls.access), (PosixAclKind::Default, acls.default)]
    {
        let Some(acl) = acl else {
            continue;
        };
        security::check_fs_node_setxattr_access(
            current_task,
            upper,
            kind.xattr_name(),
            &[],
            XattrOp::Set,
        )?;
        upper.apply_posix_acl_op(current_task, kind, PosixAclSetOp::OnCreate { acl })?;
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use fidl_fuchsia_io as fio;
    use fxfs_testing::{Hooks, TestFixture, TestFixtureOptions};
    use starnix_core::fs::fuchsia::{RemoteFs, new_remotefs_in_root};
    use starnix_core::mm::syscalls::do_mmap;
    use starnix_core::mm::{PAGE_SIZE, ProcSmapsFile, ProtectionFlags, VMEX_RESOURCE};
    use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use starnix_core::task::{KernelFeatures, TaskContainer};
    use starnix_core::testing::{spawn_kernel_and_run, spawn_kernel_with_features_and_run};
    use starnix_core::vfs::pseudo::simple_directory::SimpleDirectory;
    use starnix_core::vfs::{
        Anon, FdFlags, FdNumber, FsNodeAttributesUpdate, LookupContext, Mount, Namespace,
        NamespaceNode, SymlinkMode, TimeUpdateType, WhatToMount, fileops_impl_dataless,
        fileops_impl_noop_sync, fileops_impl_seekless, fileops_impl_unbounded_seek,
        fs_node_impl_dir_readonly, fs_node_impl_not_dir,
    };
    use starnix_uapi::auth::{CAP_FSETID, CAP_NET_RAW, CAP_SETFCAP, Capabilities};
    use starnix_uapi::mount_flags::{FileSystemFlags, MountpointFlags};
    use starnix_uapi::personality::PersonalityFlags;
    use starnix_uapi::resource_limits::Resource;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::signals::SIGXFSZ;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{
        MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE,
        VFS_CAP_FLAGS_EFFECTIVE, VFS_CAP_REVISION_2, rlimit, uid_t,
    };
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    /// Returns an Fxfs fixture, a channel to its root and a count of its transaction commits.
    pub(super) async fn new_fxfs() -> (TestFixture, zx::Channel, Arc<AtomicUsize>, Hooks<'static>) {
        let commits = Arc::new(AtomicUsize::new(0));
        let commits_clone = commits.clone();
        let (mut hooks, fs_hooks) = Hooks::new();
        hooks.set_pre_commit(move |_transaction| {
            commits_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions { hooks: Some(fs_hooks), ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");
        (fixture, client, commits, hooks)
    }

    /// Mounts `remote` at /remote and returns an overlay whose upper layer is on it.
    pub(super) fn new_overlay(current_task: &CurrentTask, remote: zx::Channel) -> FileSystemHandle {
        let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
        let remote = RemoteFs::new_fs(current_task.kernel(), remote, Default::default(), rights)
            .expect("new_fs failed");
        remote.root().create_dir_for_testing(current_task, "upper".into()).expect("mkdir failed");
        remote.root().create_dir_for_testing(current_task, "work".into()).expect("mkdir failed");
        let root = current_task.fs().root();
        root.entry.create_dir_for_testing(current_task, "lower".into()).expect("mkdir failed");
        root.entry.create_dir_for_testing(current_task, "remote".into()).expect("mkdir failed");
        root.lookup_child(current_task, &mut LookupContext::default(), "remote".into())
            .expect("lookup failed")
            .mount(WhatToMount::Fs(remote), MountpointFlags::empty())
            .expect("mount failed");
        let params = "lowerdir=/lower,upperdir=/remote/upper,workdir=/remote/work";
        let params = MountParams::parse(params.into()).expect("parse failed");
        new_overlay_fs(current_task, FileSystemOptions { params, ..Default::default() })
            .expect("new_overlay_fs failed")
    }

    /// Creates and writes a file in `dir`, leaving unflushed data in Fxfs.
    fn write_new_file(current_task: &CurrentTask, dir: &NamespaceNode) -> FileHandle {
        let file = dir
            .create_node(current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("create_node failed")
            .open(current_task, OpenFlags::RDWR)
            .expect("open failed");
        file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write failed");
        file
    }

    struct FlushCountingFile {
        flushes: Arc<AtomicUsize>,
    }

    impl FileOps for FlushCountingFile {
        fileops_impl_dataless!();
        fileops_impl_noop_sync!();
        fileops_impl_seekless!();

        fn flush(&self, _file: &FileObject, current_task: &CurrentTask) {
            assert_eq!(current_task.current_creds().euid, 0);
            self.flushes.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct FlushCountingNode {
        flushes: Arc<AtomicUsize>,
    }

    impl FsNodeOps for FlushCountingNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(FlushCountingFile { flushes: self.flushes.clone() }))
        }
    }

    #[::fuchsia::test]
    async fn test_close_does_not_flush_upper_file_until_syncfs() {
        let (fixture, remote, commits, _hooks) = new_fxfs().await;
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let overlay = new_overlay(current_task, remote);
                let root = Namespace::new(overlay.clone()).root();
                let file = write_new_file(current_task, &root);
                let fd = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");

                let commits_before = commits.load(Ordering::SeqCst);
                current_task.files().close(fd).expect("close failed");
                current_task.trigger_delayed_releaser();
                assert_eq!(commits.load(Ordering::SeqCst), commits_before);

                overlay.sync(current_task).expect("syncfs failed");
                assert!(commits.load(Ordering::SeqCst) > commits_before);
            },
            // Keep the DirEntry and RemoteNode cached across close(fd) (as in production
            // containers) rather than immediately dropping the fuchsia.io/File channel and
            // triggering Fxfs's PreClose flush.
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_close_forwards_flush_to_backing_file() {
        spawn_kernel_and_run(async move |current_task| {
            let flushes = Arc::new(AtomicUsize::new(0));
            let lower = TmpFs::new_fs(current_task.kernel());
            lower
                .root()
                .create_entry(current_task, &MountInfo::detached(), "file".into(), |dir, _, _| {
                    Ok(dir.fs().create_node(
                        dir.fs().allocate_ino(),
                        FlushCountingNode { flushes: flushes.clone() },
                        FsNodeInfo::new(mode!(IFREG, 0o666), FsCred::root()),
                    ))
                })
                .expect("create_entry failed");

            let overlay = OverlayStack::wrap_fs_in_writable_layer(current_task, lower)
                .expect("wrap_fs_in_writable_layer");
            let root = Namespace::new(overlay).root();
            let file = root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup failed")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open failed");
            let fd1 =
                current_task.add_file(file.clone(), FdFlags::empty()).expect("add_file failed");
            let fd2 = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");

            // Switch to non-root credentials before closing to verify OverlayFile::flush forwards
            // under the mounter's credentials via as_mounter.
            current_task.set_creds(Credentials::with_ids(1000, 1000));

            assert_eq!(flushes.load(Ordering::SeqCst), 0);
            // Closing fd1 while fd2 stays open exercises per-fd flush before final release.
            current_task.files().close(fd1).expect("close fd1 failed");
            current_task.trigger_delayed_releaser();
            assert_eq!(flushes.load(Ordering::SeqCst), 1);

            current_task.files().close(fd2).expect("close fd2 failed");
            current_task.trigger_delayed_releaser();
            assert_eq!(flushes.load(Ordering::SeqCst), 2);
        })
        .await;
    }

    // These rely on Fxfs flushing all file data on directory sync.
    #[::fuchsia::test]
    async fn test_dir_fsync_syncs_upper_dir() {
        let (fixture, remote, commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let root = Namespace::new(new_overlay(current_task, remote)).root();
            let _file = write_new_file(current_task, &root);
            let dir = root.open(current_task, OpenFlags::RDONLY).expect("open failed");

            let commits_before = commits.load(Ordering::SeqCst);
            dir.sync(current_task).expect("fsync failed");
            assert!(commits.load(Ordering::SeqCst) > commits_before);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_syncfs_syncs_upper_fs() {
        let (fixture, remote, commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            let _file = write_new_file(current_task, &Namespace::new(overlay.clone()).root());

            let commits_before = commits.load(Ordering::SeqCst);
            overlay.sync(current_task).expect("syncfs failed");
            assert!(commits.load(Ordering::SeqCst) > commits_before);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_wrap_fs_in_writable_layer_preserves_root_mode() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let lower = TmpFs::new_fs_with_options(
                kernel,
                FileSystemOptions {
                    params: MountParams::parse(b"mode=0755,uid=42,gid=84".into())
                        .expect("parse params"),
                    ..Default::default()
                },
            )
            .expect("new_fs_with_options");
            let overlay = OverlayStack::wrap_fs_in_writable_layer(current_task, lower)
                .expect("wrap_fs_in_writable_layer");

            let info = overlay.root().node.info();
            assert_eq!(info.mode, mode!(IFDIR, 0o755));
            assert_eq!(info.uid, 42);
            assert_eq!(info.gid, 84);
            drop(info);

            let refreshed = overlay
                .root()
                .node
                .fetch_and_refresh_info(current_task)
                .expect("fetch_and_refresh_info");
            assert_eq!(refreshed.mode, mode!(IFDIR, 0o755));
            assert_eq!(refreshed.uid, 42);
            assert_eq!(refreshed.gid, 84);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_stack_depth() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let base = TmpFs::new_fs(kernel);
            assert_eq!(base.stack_depth(), 0);

            let overlay1 = OverlayStack::wrap_fs_in_writable_layer(current_task, base)
                .expect("wrap first layer");
            assert_eq!(overlay1.stack_depth(), 1);

            let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1)
                .expect("wrap second layer");
            assert_eq!(overlay2.stack_depth(), 2);

            assert_eq!(
                OverlayStack::wrap_fs_in_writable_layer(current_task, overlay2).err(),
                Some(errno!(EINVAL))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_dir_entries_loops_multiple_pages() {
        struct PagedDirFile {
            calls: Arc<AtomicUsize>,
        }
        impl FileOps for PagedDirFile {
            fileops_impl_directory!();
            fileops_impl_noop_sync!();
            fileops_impl_unbounded_seek!();

            fn readdir(
                &self,
                file: &FileObject,
                _current_task: &CurrentTask,
                sink: &mut dyn DirentSink,
            ) -> Result<(), Errno> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                match sink.offset() {
                    0 => emit_dotdot(file, sink),
                    2 => sink.add(10, 3, DirectoryEntryType::REG, "a".into()),
                    3 => sink.add(11, 4, DirectoryEntryType::REG, "b".into()),
                    4 => sink.add(12, 5, DirectoryEntryType::REG, "c".into()),
                    _ => Ok(()),
                }
            }
        }

        struct PagedDirNode {
            calls: Arc<AtomicUsize>,
        }
        impl FsNodeOps for PagedDirNode {
            fs_node_impl_dir_readonly!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                Ok(Box::new(PagedDirFile { calls: self.calls.clone() }))
            }

            fn lookup(
                &self,
                _entry: &DirEntry,
                _current_task: &CurrentTask,
                _name: &FsStr,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOENT)
            }
        }

        spawn_kernel_and_run(async move |current_task| {
            let calls = Arc::new(AtomicUsize::new(0));
            let fs = TmpFs::new_fs(current_task.kernel());
            let node = fs.create_node(
                fs.allocate_ino(),
                PagedDirNode { calls: calls.clone() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let dir = ActiveEntry {
                entry: DirEntry::new(node, None, "paged".into()),
                mount: MountInfo::detached(),
            };
            let names: Vec<FsString> = dir
                .read_dir_entries(current_task)
                .expect("read_dir_entries")
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(names, vec![FsString::from("a"), FsString::from("b"), FsString::from("c")]);
            assert_eq!(calls.load(Ordering::SeqCst), 5);
        })
        .await;
    }

    fn mount_tmpfs_overlay(
        current_task: &CurrentTask,
    ) -> (NamespaceNode, NamespaceNode, FileSystemHandle) {
        let lower_fs = TmpFs::new_fs(current_task.kernel());
        let stack_fs = OverlayStack::wrap_fs_in_writable_layer(current_task, lower_fs.clone())
            .expect("wrap_fs_in_writable_layer");
        let lower_root = Namespace::new(lower_fs).root();
        let overlay_root = Namespace::new(stack_fs.clone()).root();
        (lower_root, overlay_root, stack_fs)
    }

    #[::fuchsia::test]
    async fn test_node_cache_cleanup_and_stale_forget() {
        spawn_kernel_and_run(async move |current_task| {
            let (_lower_root, overlay_root, overlay_fs) = mount_tmpfs_overlay(current_task);
            let stack = &overlay_fs.downcast_ops::<OverlayFs>().expect("OverlayFs").stack;

            let first_link = overlay_root
                .create_node(current_task, "a".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create a");
            overlay_root.link(current_task, "b".into(), &first_link).expect("link b");
            // Look up `"b"` fresh through `OverlayNodeOps::lookup` to verify cache deduplication.
            let second_link = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "b".into())
                .expect("lookup b");
            assert_eq!(stack.node_cache.len(), 1);
            assert!(Arc::ptr_eq(&first_link.entry.node, &second_link.entry.node));

            drop(first_link);
            drop(second_link);
            current_task.trigger_delayed_releaser();
            assert_eq!(stack.node_cache.len(), 0);

            // Verify a stale `forget()` / `remove()` for an evicted outer `FsNode` does not evict
            // a newer replacement registered for the same underlying `FsNode`.
            let first_entry = overlay_root
                .create_node(current_task, "first".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create first");
            let second_entry = overlay_root
                .create_node(current_task, "second".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create second");
            let first_underlying = OverlayNode::from_fs_node(&first_entry.entry.node)
                .expect("overlay")
                .main_entry()
                .entry
                .node
                .clone();

            stack.node_cache.insert(&first_underlying, &Arc::downgrade(&second_entry.entry.node));
            drop(first_entry);
            current_task.trigger_delayed_releaser();

            let cached = stack
                .node_cache
                .get_or_create(&first_underlying, || panic!("replacement should remain cached"));
            assert!(Arc::ptr_eq(&cached, &second_entry.entry.node));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_node_cache_copy_up_promotion_and_exclusion() {
        spawn_kernel_and_run(async move |current_task| {
            let (lower_root, overlay_root, overlay_fs) = mount_tmpfs_overlay(current_task);
            let stack = &overlay_fs.downcast_ops::<OverlayFs>().expect("OverlayFs").stack;

            // Directories are not cached.
            lower_root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            let overlay_dir = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
                .expect("lookup dir");
            assert_eq!(stack.node_cache.len(), 0);
            drop(overlay_dir);

            // Pre-existing multi-link lower files (`link_count > 1`) are not cached.
            let lower_hardlink_a = lower_root
                .create_node(current_task, "hardlink_a".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create hardlink_a");
            lower_root
                .link(current_task, "hardlink_b".into(), &lower_hardlink_a)
                .expect("link hardlink_b");
            let overlay_hardlink_a = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "hardlink_a".into())
                .expect("lookup hardlink_a");
            let overlay_hardlink_b = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "hardlink_b".into())
                .expect("lookup hardlink_b");
            assert!(!Arc::ptr_eq(&overlay_hardlink_a.entry.node, &overlay_hardlink_b.entry.node));
            assert_eq!(stack.node_cache.len(), 0);
            drop(overlay_hardlink_a);
            drop(overlay_hardlink_b);

            // Single-link lower files are cached under `lower` and promoted to `upper` on `link()`.
            lower_root
                .create_node(current_task, "single".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create single");
            let overlay_single = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "single".into())
                .expect("lookup single");
            assert_eq!(stack.node_cache.len(), 1);

            overlay_root
                .link(current_task, "single_link".into(), &overlay_single)
                .expect("link single");
            let linked = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "single_link".into())
                .expect("lookup single_link");
            assert!(Arc::ptr_eq(&overlay_single.entry.node, &linked.entry.node));
            // Lower key was replaced by upper key rather than leaving two entries.
            assert_eq!(stack.node_cache.len(), 1);

            drop(overlay_single);
            drop(linked);
            current_task.trigger_delayed_releaser();
            assert_eq!(stack.node_cache.len(), 0);
        })
        .await;
    }

    fn cap_v2_bytes(permitted: Capabilities) -> Vec<u8> {
        let magic_etc = VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE;
        let (permitted_low, permitted_high) = permitted.as_abi_v3();
        [magic_etc, permitted_low, 0, permitted_high, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    pub(super) fn new_custom_overlay(
        current_task: &CurrentTask,
        lower_fs: FileSystemHandle,
        upper_fs: FileSystemHandle,
        mounter: Arc<Credentials>,
    ) -> (NamespaceNode, NamespaceNode, NamespaceNode, NamespaceNode) {
        let kernel = current_task.kernel();
        let upper_dir = upper_fs
            .root()
            .create_dir_for_testing(current_task, "upper".into())
            .expect("mkdir upper");
        let work_dir = upper_fs
            .root()
            .create_dir_for_testing(current_task, "work".into())
            .expect("mkdir work");
        let lower_root = Namespace::new(lower_fs).root();
        let upper_ns = Namespace::new(upper_fs).root();
        let upper_root = upper_ns
            .lookup_child(current_task, &mut LookupContext::default(), "upper".into())
            .expect("lookup upper");
        let work_root = upper_ns
            .lookup_child(current_task, &mut LookupContext::default(), "work".into())
            .expect("lookup work");
        let lower_active =
            ActiveEntry { entry: lower_root.entry.clone(), mount: lower_root.mount.to_passive() };
        let upper_active = ActiveEntry { entry: upper_dir, mount: upper_ns.mount.to_passive() };
        let work_active = ActiveEntry { entry: work_dir, mount: upper_ns.mount.to_passive() };
        let overlay_fs = OverlayStack::build_fs(
            kernel,
            lower_active,
            upper_active,
            || Ok(work_active),
            mounter,
            FileSystemOptions::default(),
        )
        .expect("build_fs");
        let overlay_root = Namespace::new(overlay_fs).root();
        (lower_root, upper_root, work_root, overlay_root)
    }

    pub(super) fn new_tmpfs_overlay(
        current_task: &CurrentTask,
        mounter: Arc<Credentials>,
    ) -> (NamespaceNode, NamespaceNode, NamespaceNode) {
        let kernel = current_task.kernel();
        let (lower_root, upper_root, _work_root, overlay_root) =
            new_custom_overlay(current_task, TmpFs::new_fs(kernel), TmpFs::new_fs(kernel), mounter);
        (lower_root, upper_root, overlay_root)
    }

    #[::fuchsia::test]
    async fn test_fallocate_privilege_clearing_checks_caller_and_mounter_cap_fsetid() {
        spawn_kernel_and_run(async move |current_task| {
            let cap_bytes = cap_v2_bytes(CAP_NET_RAW);
            let cases = [
                // (name, mounter_has_fsetid, caller_has_fsetid, expect_suid_preserved)
                ("mounter_lacks_fsetid", false, true, false),
                ("both_hold_fsetid", true, true, true),
                ("caller_lacks_fsetid", true, false, false),
            ];

            for (name, mounter_has_fsetid, caller_has_fsetid, expect_suid_preserved) in cases {
                let mut mounter = Credentials::clone(&Credentials::root());
                if !mounter_has_fsetid {
                    mounter.cap_effective.remove(CAP_FSETID);
                }
                let (lower_root, upper_root, overlay_root) =
                    new_tmpfs_overlay(current_task, Arc::new(mounter));

                current_task.set_creds(Credentials::clone(&Credentials::root()));
                let lower_node = lower_root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o6777), DeviceId::NONE)
                    .expect("create lower file");
                lower_node
                    .entry
                    .node
                    .set_xattr(
                        current_task,
                        &lower_node.mount,
                        XATTR_NAME_CAPS.to_bytes().into(),
                        &cap_bytes,
                        XattrOp::Set,
                    )
                    .expect("set security.capability");

                let mut caller = Credentials::clone(&Credentials::root());
                caller.cap_effective.remove(CAP_SETFCAP);
                if !caller_has_fsetid {
                    caller.cap_effective.remove(CAP_FSETID);
                }
                current_task.set_creds(caller);

                let overlay_node = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup overlay file");
                let file =
                    overlay_node.open(current_task, OpenFlags::RDWR).expect("open overlay file");
                file.fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 16)
                    .expect("fallocate");

                let upper_node = upper_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup upper file");
                for node in [&overlay_node, &upper_node] {
                    assert_eq!(node.entry.node.info().size, 16, "{name}");
                    if expect_suid_preserved {
                        assert!(
                            node.entry.node.info().mode.contains(FileMode::ISUID | FileMode::ISGID),
                            "{name}: S_ISUID | S_ISGID must be preserved when both caller and mounter hold CAP_FSETID"
                        );
                        assert!(!node.entry.node.has_no_privileges(), "{name}");
                    } else {
                        assert!(
                            !node.entry.node.info().has_suid_or_sgid_bits(),
                            "{name}: S_ISUID | S_ISGID must be cleared when either caller or mounter lacks CAP_FSETID"
                        );
                        assert!(node.entry.node.has_no_privileges(), "{name}");
                    }
                    assert_eq!(
                        node.entry.node.get_xattr(
                            current_task,
                            &node.mount,
                            XATTR_NAME_CAPS.to_bytes().into(),
                            usize::MAX,
                        ),
                        Err(errno!(ENODATA)),
                        "{name}"
                    );
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fallocate_clears_overlay_privileges_before_upper_validation() {
        spawn_kernel_and_run(async move |current_task| {
            let cap_bytes = cap_v2_bytes(CAP_NET_RAW);
            let (lower_root, upper_root, overlay_root) =
                new_tmpfs_overlay(current_task, Credentials::root());

            let create_privileged_lower = |name: &str| {
                current_task.set_creds(Credentials::clone(&Credentials::root()));
                let lower_node = lower_root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o6777), DeviceId::NONE)
                    .expect("create lower file");
                lower_node
                    .entry
                    .node
                    .set_xattr(
                        current_task,
                        &lower_node.mount,
                        XATTR_NAME_CAPS.to_bytes().into(),
                        &cap_bytes,
                        XattrOp::Set,
                    )
                    .expect("set security.capability");

                let mut caller = Credentials::clone(&Credentials::root());
                caller.cap_effective.remove(CAP_FSETID);
                caller.cap_effective.remove(CAP_SETFCAP);
                current_task.set_creds(caller);

                let overlay_node = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup overlay file");
                let file =
                    overlay_node.open(current_task, OpenFlags::RDWR).expect("open overlay file");
                let upper_node = upper_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup upper file");
                (overlay_node, upper_node, file)
            };

            let assert_privileges_cleared =
                |task: &CurrentTask, overlay_node: &NamespaceNode, upper_node: &NamespaceNode| {
                    for node in [overlay_node, upper_node] {
                        assert!(!node.entry.node.info().has_suid_or_sgid_bits());
                        assert!(node.entry.node.has_no_privileges());
                        assert_eq!(
                            node.entry.node.get_xattr(
                                task,
                                &node.mount,
                                XATTR_NAME_CAPS.to_bytes().into(),
                                usize::MAX,
                            ),
                            Err(errno!(ENODATA))
                        );
                    }
                };

            // Matching Linux overlayfs `fallocate`, clearing overlay privileges runs before
            // delegating to the upper filesystem's `fallocate`, so unsupported modes and
            // `RLIMIT_FSIZE` rejections still clear SUID/SGID and `security.capability`.
            let (overlay_zero, upper_zero, file_zero) = create_privileged_lower("zero");
            assert_eq!(
                file_zero.fallocate(current_task, FallocMode::Zero { keep_size: false }, 0, 16),
                error!(EOPNOTSUPP)
            );
            assert_privileges_cleared(current_task, &overlay_zero, &upper_zero);

            let (overlay_collapse, upper_collapse, file_collapse) =
                create_privileged_lower("collapse");
            assert_eq!(
                file_collapse.fallocate(current_task, FallocMode::Collapse, 0, 16),
                error!(EOPNOTSUPP)
            );
            assert_privileges_cleared(current_task, &overlay_collapse, &upper_collapse);

            let (overlay_rlimit, upper_rlimit, file_rlimit) = create_privileged_lower("rlimit");
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::FSIZE, rlimit { rlim_cur: 16, rlim_max: 16 });
            assert_eq!(
                file_rlimit.fallocate(
                    current_task,
                    FallocMode::Allocate { keep_size: false },
                    0,
                    64
                ),
                error!(EFBIG)
            );
            assert!(
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == SIGXFSZ)
                    .is_some()
            );
            assert_privileges_cleared(current_task, &overlay_rlimit, &upper_rlimit);

            // When the caller holds `CAP_FSETID` and the mounter lacks `CAP_FSETID`, an
            // unsupported mode fails before the upper pass runs: the overlay pass clears
            // `security.capability` while preserving SUID/SGID, and a subsequent valid
            // `fallocate` clears SUID/SGID during the upper pass under mounter credentials.
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            let mut mounter = Credentials::clone(&Credentials::root());
            mounter.cap_effective.remove(CAP_FSETID);
            let (lower_root2, upper_root2, overlay_root2) =
                new_tmpfs_overlay(current_task, Arc::new(mounter));
            let lower_node2 = lower_root2
                .create_node(current_task, "two_pass".into(), mode!(IFREG, 0o6777), DeviceId::NONE)
                .expect("create lower file");
            lower_node2
                .entry
                .node
                .set_xattr(
                    current_task,
                    &lower_node2.mount,
                    XATTR_NAME_CAPS.to_bytes().into(),
                    &cap_bytes,
                    XattrOp::Set,
                )
                .expect("set security.capability");

            let mut caller_with_fsetid = Credentials::clone(&Credentials::root());
            caller_with_fsetid.cap_effective.remove(CAP_SETFCAP);
            current_task.set_creds(caller_with_fsetid);

            let overlay_two_pass = overlay_root2
                .lookup_child(current_task, &mut LookupContext::default(), "two_pass".into())
                .expect("lookup overlay file");
            let file_two_pass =
                overlay_two_pass.open(current_task, OpenFlags::RDWR).expect("open overlay file");
            let upper_two_pass = upper_root2
                .lookup_child(current_task, &mut LookupContext::default(), "two_pass".into())
                .expect("lookup upper file");

            assert_eq!(
                file_two_pass.fallocate(current_task, FallocMode::Collapse, 0, 16),
                error!(EOPNOTSUPP)
            );
            for node in [&overlay_two_pass, &upper_two_pass] {
                assert!(node.entry.node.info().mode.contains(FileMode::ISUID | FileMode::ISGID));
                assert!(!node.entry.node.has_no_privileges());
                assert_eq!(
                    node.entry.node.get_xattr(
                        current_task,
                        &node.mount,
                        XATTR_NAME_CAPS.to_bytes().into(),
                        usize::MAX,
                    ),
                    Err(errno!(ENODATA))
                );
            }

            file_two_pass
                .fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 16)
                .expect("fallocate within limit");
            assert_eq!(overlay_two_pass.entry.node.info().size, 16);
            assert_eq!(upper_two_pass.entry.node.info().size, 16);
            assert_privileges_cleared(current_task, &overlay_two_pass, &upper_two_pass);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fallocate_failure_after_clearing_privileges_syncs_overlay_mode() {
        struct FailingUpperFile {
            backend_err: Errno,
        }

        impl FileOps for FailingUpperFile {
            fileops_impl_dataless!();
            fileops_impl_noop_sync!();
            fileops_impl_unbounded_seek!();

            fn is_seekable(&self) -> bool {
                true
            }

            fn fallocate(
                &self,
                _guard: &AppendLockWriteGuard<'_>,
                file: &FileObject,
                current_task: &CurrentTask,
                _mode: FallocMode,
                _offset: u64,
                _length: u64,
            ) -> Result<(), Errno> {
                file.node().clear_privilege_bits(current_task)?;
                Err(self.backend_err.clone())
            }
        }

        struct FailingUpperNode {
            fail_remove_xattr: bool,
            backend_err: Errno,
        }

        impl FsNodeOps for FailingUpperNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                Ok(Box::new(FailingUpperFile { backend_err: self.backend_err.clone() }))
            }

            fn get_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
                _max_size: usize,
            ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
                if self.fail_remove_xattr && name == XATTR_NAME_CAPS.to_bytes() {
                    Ok(cap_v2_bytes(CAP_NET_RAW).into_boxed_slice().into())
                } else {
                    error!(ENODATA)
                }
            }

            fn remove_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
            ) -> Result<(), Errno> {
                if self.fail_remove_xattr && name == XATTR_NAME_CAPS.to_bytes() {
                    error!(EIO)
                } else {
                    error!(ENODATA)
                }
            }
        }

        spawn_kernel_and_run(async move |current_task| {
            let (_lower_root, upper_root, overlay_root) =
                new_tmpfs_overlay(current_task, Credentials::root());

            upper_root
                .entry
                .create_entry(
                    current_task,
                    &upper_root.mount,
                    "fail_killpriv".into(),
                    |dir, _mount, _name| {
                        Ok(dir.fs().create_node_and_allocate_node_id(
                            FailingUpperNode {
                                fail_remove_xattr: true,
                                backend_err: errno!(ENOSPC),
                            },
                            FsNodeInfo::new(mode!(IFREG, 0o6777), FsCred::root()),
                        ))
                    },
                )
                .expect("create fail_killpriv");
            upper_root
                .entry
                .create_entry(
                    current_task,
                    &upper_root.mount,
                    "fail_backend".into(),
                    |dir, _mount, _name| {
                        Ok(dir.fs().create_node_and_allocate_node_id(
                            FailingUpperNode {
                                fail_remove_xattr: false,
                                backend_err: errno!(ENOSPC),
                            },
                            FsNodeInfo::new(mode!(IFREG, 0o6777), FsCred::root()),
                        ))
                    },
                )
                .expect("create fail_backend");

            let mut caller = Credentials::clone(&current_task.current_creds());
            caller.cap_effective.remove(CAP_FSETID);
            caller.cap_effective.remove(CAP_SETFCAP);
            current_task.set_creds(caller);

            // Case 1: `clear_privilege_bits` runs on the overlay node (updating the upper node via
            // `OverlayNodeOps` to strip `S_ISUID`/`S_ISGID`), then fails in `fs_node_killpriv`
            // (`remove_xattr` -> `EIO`) before updating `upper`'s `HAS_NO_PRIVILEGES`. Both nodes
            // must reflect the cleared mode without `HAS_NO_PRIVILEGES` set.
            let killpriv_overlay = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "fail_killpriv".into())
                .expect("lookup fail_killpriv");
            let killpriv_upper = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "fail_killpriv".into())
                .expect("lookup upper fail_killpriv");
            let killpriv_file =
                killpriv_overlay.open(current_task, OpenFlags::RDWR).expect("open fail_killpriv");
            assert_eq!(
                killpriv_file.fallocate(
                    current_task,
                    FallocMode::Allocate { keep_size: false },
                    0,
                    16
                ),
                error!(EIO)
            );
            for node in [&killpriv_overlay, &killpriv_upper] {
                assert!(!node.entry.node.info().has_suid_or_sgid_bits());
                assert!(!node.entry.node.has_no_privileges());
            }

            // Case 2: `clear_privilege_bits` succeeds on the overlay node, then upper `fallocate`
            // runs its own `clear_privilege_bits` (setting `HAS_NO_PRIVILEGES` on `upper`) before
            // failing with `ENOSPC`. Both nodes must reflect the cleared mode and
            // `HAS_NO_PRIVILEGES`.
            let backend_overlay = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "fail_backend".into())
                .expect("lookup fail_backend");
            let backend_upper = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "fail_backend".into())
                .expect("lookup upper fail_backend");
            let backend_file =
                backend_overlay.open(current_task, OpenFlags::RDWR).expect("open fail_backend");
            assert_eq!(
                backend_file.fallocate(
                    current_task,
                    FallocMode::Allocate { keep_size: false },
                    0,
                    16
                ),
                error!(ENOSPC)
            );
            for node in [&backend_overlay, &backend_upper] {
                assert!(!node.entry.node.info().has_suid_or_sgid_bits());
                assert!(node.entry.node.has_no_privileges());
            }

            // Case 3: Caller holds `CAP_FSETID` while mounter lacks `CAP_FSETID`. The overlay pass
            // preserves `S_ISUID`/`S_ISGID`, then the upper pass clears them under mounter
            // credentials before failing with `ENOSPC`. `OverlayFile::fallocate` must still sync
            // the cleared mode and `HAS_NO_PRIVILEGES` back onto the overlay node on error.
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            let mut mounter_no_fsetid = Credentials::clone(&Credentials::root());
            mounter_no_fsetid.cap_effective.remove(CAP_FSETID);
            let (_lower_root3, upper_root3, overlay_root3) =
                new_tmpfs_overlay(current_task, Arc::new(mounter_no_fsetid));
            upper_root3
                .entry
                .create_entry(
                    current_task,
                    &upper_root3.mount,
                    "fail_mounter_clear".into(),
                    |dir, _mount, _name| {
                        Ok(dir.fs().create_node_and_allocate_node_id(
                            FailingUpperNode {
                                fail_remove_xattr: false,
                                backend_err: errno!(ENOSPC),
                            },
                            FsNodeInfo::new(mode!(IFREG, 0o6777), FsCred::root()),
                        ))
                    },
                )
                .expect("create fail_mounter_clear");
            let mounter_clear_overlay = overlay_root3
                .lookup_child(
                    current_task,
                    &mut LookupContext::default(),
                    "fail_mounter_clear".into(),
                )
                .expect("lookup fail_mounter_clear");
            let mounter_clear_upper = upper_root3
                .lookup_child(
                    current_task,
                    &mut LookupContext::default(),
                    "fail_mounter_clear".into(),
                )
                .expect("lookup upper fail_mounter_clear");
            let mounter_clear_file = mounter_clear_overlay
                .open(current_task, OpenFlags::RDWR)
                .expect("open fail_mounter_clear");
            assert_eq!(
                mounter_clear_file.fallocate(
                    current_task,
                    FallocMode::Allocate { keep_size: false },
                    0,
                    16
                ),
                error!(ENOSPC)
            );
            for node in [&mounter_clear_overlay, &mounter_clear_upper] {
                assert!(!node.entry.node.info().has_suid_or_sgid_bits());
                assert!(node.entry.node.has_no_privileges());
            }
        })
        .await;
    }

    struct RecordingSyncCounts {
        sync_count: AtomicUsize,
        data_sync_count: AtomicUsize,
        fail_sync: AtomicBool,
        // Acquiring an OverlayFsStateLock inside sync/data_sync panics under LockDep if
        // OverlayFile still holds its own OverlayFsStateLock across delegation.
        state_lock_probe: LockDepMutex<(), OverlayFsStateLock>,
    }

    impl RecordingSyncCounts {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sync_count: AtomicUsize::new(0),
                data_sync_count: AtomicUsize::new(0),
                fail_sync: AtomicBool::new(false),
                state_lock_probe: LockDepMutex::new(()),
            })
        }

        fn record_sync(&self, count: &AtomicUsize) -> Result<(), Errno> {
            let _guard = self.state_lock_probe.lock();
            count.fetch_add(1, Ordering::SeqCst);
            if self.fail_sync.load(Ordering::SeqCst) {
                return error!(EIO);
            }
            Ok(())
        }
    }

    struct RecordingSyncFile {
        counts: Arc<RecordingSyncCounts>,
    }

    impl FileOps for RecordingSyncFile {
        fileops_impl_seekable!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            Ok(0)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            Ok(data.drain())
        }

        fn sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
            self.counts.record_sync(&self.counts.sync_count)
        }

        fn data_sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
            self.counts.record_sync(&self.counts.data_sync_count)
        }
    }

    struct RecordingSyncNode {
        counts: Arc<RecordingSyncCounts>,
    }

    impl FsNodeOps for RecordingSyncNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(RecordingSyncFile { counts: self.counts.clone() }))
        }
    }

    struct RecordingSyncFs;

    impl FileSystemOps for RecordingSyncFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(statfs::default())
        }

        fn name(&self) -> &'static FsStr {
            "recording_sync".into()
        }

        fn rename(
            &self,
            _fs: &FileSystem,
            _current_task: &CurrentTask,
            _context: &mut RenameContext<'_>,
            _old_name: &FsStr,
            _new_name: &FsStr,
        ) -> Result<(), Errno> {
            Ok(())
        }
    }

    struct RecordingSyncDir {
        file_name: Option<&'static str>,
        counts: Arc<RecordingSyncCounts>,
    }

    impl FsNodeOps for RecordingSyncDir {
        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            error!(ENOTSUP)
        }

        fn lookup(
            &self,
            entry: &DirEntry,
            _current_task: &CurrentTask,
            name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            if self.file_name.is_some_and(|file_name| name == file_name) {
                let fs = entry.node.fs();
                Ok(fs.create_node(
                    fs.allocate_ino(),
                    RecordingSyncNode { counts: self.counts.clone() },
                    FsNodeInfo::new(mode!(IFREG, 0o666), FsCred::root()),
                ))
            } else {
                error!(ENOENT)
            }
        }

        fn mknod(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            mode: FileMode,
            _dev: DeviceId,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let fs = node.fs();
            Ok(fs.create_node(
                fs.allocate_ino(),
                RecordingSyncNode { counts: self.counts.clone() },
                FsNodeInfo::new(mode, owner),
            ))
        }

        fn mkdir(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _mode: FileMode,
            _owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            error!(EROFS)
        }

        fn create_symlink(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _target: &FsStr,
            _owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            error!(EROFS)
        }

        fn unlink(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _child: &FsNodeHandle,
        ) -> Result<(), Errno> {
            Ok(())
        }
    }

    #[::fuchsia::test]
    async fn test_sync_and_data_sync_forward_and_skip_lower() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let lower_counts = RecordingSyncCounts::new();
            let counts = RecordingSyncCounts::new();
            let lower_fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                RecordingSyncFs,
                FileSystemOptions::default(),
            )
            .expect("lower_fs");
            let upper_fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                RecordingSyncFs,
                FileSystemOptions::default(),
            )
            .expect("upper_fs");
            let lower_node = lower_fs.create_node(
                lower_fs.allocate_ino(),
                RecordingSyncDir { file_name: Some("lower_file"), counts: lower_counts.clone() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let upper_node = upper_fs.create_node(
                upper_fs.allocate_ino(),
                RecordingSyncDir { file_name: Some("file"), counts: counts.clone() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let work_node = upper_fs.create_node(
                upper_fs.allocate_ino(),
                RecordingSyncDir { file_name: None, counts: counts.clone() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let lower = ActiveEntry {
                entry: DirEntry::new(lower_node, None, "lower".into()),
                mount: MountInfo::detached(),
            };
            let upper = ActiveEntry {
                entry: DirEntry::new(upper_node, None, "upper".into()),
                mount: MountInfo::detached(),
            };
            let work = ActiveEntry {
                entry: DirEntry::new(work_node, None, "work".into()),
                mount: MountInfo::detached(),
            };

            let overlay = OverlayStack::build_fs(
                kernel,
                lower,
                upper,
                || Ok(work),
                current_task.current_creds().clone(),
                FileSystemOptions::default(),
            )
            .expect("build_fs");
            let root = Namespace::new(overlay).root();

            // Unpromoted lower files skip syncing the lower layer even when it would fail.
            lower_counts.fail_sync.store(true, Ordering::SeqCst);
            let lower_entry = root
                .lookup_child(current_task, &mut LookupContext::default(), "lower_file".into())
                .expect("lookup lower_file");
            let lower_file_for_sync =
                lower_entry.open(current_task, OpenFlags::RDONLY).expect("open lower for sync");
            let lower_file_for_data_sync = lower_entry
                .open(current_task, OpenFlags::RDONLY)
                .expect("open lower for data_sync");
            lower_file_for_sync.sync(current_task).expect("sync lower");
            lower_file_for_data_sync.data_sync(current_task).expect("data_sync lower");
            assert_eq!(lower_counts.sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(lower_counts.data_sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 0);

            // Opening for write triggers copy-up (which calls data_sync on the new upper file).
            // Existing O_RDONLY handles promote on sync() and data_sync() and flush the upper file.
            let _writer = lower_entry.open(current_task, OpenFlags::WRONLY).expect("copy up");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 1);

            lower_file_for_sync.sync(current_task).expect("sync promoted");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 1);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 1);

            lower_file_for_data_sync.data_sync(current_task).expect("data_sync promoted");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 1);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(lower_counts.sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(lower_counts.data_sync_count.load(Ordering::SeqCst), 0);

            // Upper files forward sync and data_sync separately without holding OverlayFsStateLock.
            let entry = root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup_child");
            let file = entry.open(current_task, OpenFlags::RDWR).expect("open");
            file.sync(current_task).expect("sync");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 2);

            file.data_sync(current_task).expect("data_sync");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 3);

            // Verify upper sync/data_sync errors propagate back.
            counts.fail_sync.store(true, Ordering::SeqCst);
            assert_eq!(file.sync(current_task), error!(EIO));
            assert_eq!(file.data_sync(current_task), error!(EIO));
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 3);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 4);

            counts.fail_sync.store(false, Ordering::SeqCst);
            let sync_file =
                entry.open(current_task, OpenFlags::RDWR | OpenFlags::SYNC).expect("open O_SYNC");
            sync_file.write(current_task, &mut VecInputBuffer::new(b"hi")).expect("write O_SYNC");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 4);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 4);

            let dsync_file =
                entry.open(current_task, OpenFlags::RDWR | OpenFlags::DSYNC).expect("open O_DSYNC");
            dsync_file.write(current_task, &mut VecInputBuffer::new(b"hi")).expect("write O_DSYNC");
            assert_eq!(counts.sync_count.load(Ordering::SeqCst), 4);
            assert_eq!(counts.data_sync_count.load(Ordering::SeqCst), 5);
        })
        .await;
    }

    struct ManagedTimestampsFs;
    impl FileSystemOps for ManagedTimestampsFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(Default::default())
        }

        fn name(&self) -> &'static FsStr {
            "managed_timestamps".into()
        }

        fn timestamp_policy(&self) -> TimestampPolicy {
            TimestampPolicy::FilesystemManaged
        }
    }

    struct RecordingUpperNode {
        recorded: Arc<starnix_sync::Mutex<Vec<FsNodeAttrFlags>>>,
    }
    impl FsNodeOps for RecordingUpperNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            error!(EIO)
        }

        fn update_attributes(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _info: &FsNodeInfo,
            has: FsNodeAttrFlags,
            _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        ) -> Result<(), Errno> {
            self.recorded.lock().push(has);
            Ok(())
        }
    }

    fn mount_managed_upper_overlay(
        current_task: &CurrentTask,
        initial_info: FsNodeInfo,
    ) -> (
        FileSystemHandle,
        NamespaceNode,
        FsNodeHandle,
        Arc<starnix_sync::Mutex<Vec<FsNodeAttrFlags>>>,
    ) {
        let kernel = current_task.kernel();
        let upper_fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            ManagedTimestampsFs,
            FileSystemOptions::default(),
        )
        .expect("create managed upper fs");
        let recorded = Arc::new(starnix_sync::Mutex::new(Vec::new()));
        let upper_node = upper_fs.create_node_and_allocate_node_id(
            RecordingUpperNode { recorded: recorded.clone() },
            initial_info,
        );
        let upper_root_dir = SimpleDirectory::new();
        upper_root_dir.edit(&upper_fs, |dir| {
            dir.node("file".into(), upper_node.clone());
        });
        upper_fs.create_root(upper_fs.allocate_ino(), upper_root_dir);

        let lower_fs = TmpFs::new_fs(kernel);
        let lower_root = Namespace::new(lower_fs).root();
        let upper_active =
            ActiveEntry { entry: upper_fs.root().clone(), mount: MountInfo::detached() };
        let overlay_fs = OverlayStack::build_fs(
            kernel,
            ActiveEntry { entry: lower_root.entry, mount: lower_root.mount.to_passive() },
            upper_active.clone(),
            || Ok(upper_active),
            Credentials::root(),
            FileSystemOptions::default(),
        )
        .expect("build_fs with managed upper");
        let overlay_root = Namespace::new(overlay_fs.clone()).root();
        let overlay_file = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup file");
        (overlay_fs, overlay_file, upper_node, recorded)
    }

    #[::fuchsia::test]
    async fn test_overlay_timestamp_policy_delegates_to_upper() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let (_, _, tmpfs_overlay) = mount_tmpfs_overlay(current_task);
            assert_eq!(tmpfs_overlay.timestamp_policy(), TimestampPolicy::VfsManaged);

            // `OverlayFs::timestamp_policy()` follows `upper_fs`, not `lower_fs`: when
            // `lower_fs` manages timestamps but `upper_fs` is `TmpFs`, it remains `VfsManaged`.
            let managed_lower_fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                ManagedTimestampsFs,
                FileSystemOptions::default(),
            )
            .expect("create managed lower fs");
            managed_lower_fs.create_root(managed_lower_fs.allocate_ino(), SimpleDirectory::new());
            let managed_lower_overlay_fs =
                OverlayStack::wrap_fs_in_writable_layer(current_task, managed_lower_fs)
                    .expect("wrap managed lower fs");
            assert_eq!(managed_lower_overlay_fs.timestamp_policy(), TimestampPolicy::VfsManaged);

            // When `upper_fs` manages timestamps, `OverlayFs::timestamp_policy()` returns
            // `FilesystemManaged` and `overlay_node` skips local `ctime`/`mtime` updates, leaving
            // sentinel timestamps untouched.
            let (overlay_fs, overlay_file, _upper_node, _recorded) = mount_managed_upper_overlay(
                current_task,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred { uid: 1000, gid: 1000 }),
            );
            assert_eq!(overlay_fs.timestamp_policy(), TimestampPolicy::FilesystemManaged);
            let overlay_node = &overlay_file.entry.node;

            let sentinel_mtime = zx::Instant::from_nanos(11);
            let sentinel_ctime = zx::Instant::from_nanos(22);
            overlay_node.update_info(|info| {
                info.time_modify = sentinel_mtime;
                info.time_status_change = sentinel_ctime;
            });
            overlay_node.update_ctime_mtime();
            assert_eq!(overlay_node.info().time_modify, sentinel_mtime);
            assert_eq!(overlay_node.info().time_status_change, sentinel_ctime);
            overlay_node.update_ctime();
            assert_eq!(overlay_node.info().time_status_change, sentinel_ctime);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_update_attributes_forwards_flags_to_upper() {
        spawn_kernel_and_run(async move |current_task| {
            let target_atime = zx::Instant::from_nanos(200);
            let target_mtime = zx::Instant::from_nanos(300);
            let mut initial_info =
                FsNodeInfo::new(mode!(IFREG, 0o4755), FsCred { uid: 1000, gid: 1000 });
            initial_info.time_access = target_atime;
            initial_info.time_modify = target_mtime;
            let (_overlay_fs, overlay_file, upper_node, recorded) =
                mount_managed_upper_overlay(current_task, initial_info);
            let overlay_node = &overlay_file.entry.node;

            // Forwarding `uid` + matching SUID `mode` preserves `FsNodeAttrFlags::MODE` on upper.
            overlay_node
                .set_attributes(
                    current_task,
                    &overlay_file.mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2000),
                        mode: Some(FileMode::from_bits(0o4755)),
                        ..Default::default()
                    },
                )
                .expect("overlay uid + same mode update");
            assert_eq!(*recorded.lock(), vec![FsNodeAttrFlags::UID | FsNodeAttrFlags::MODE]);
            assert_eq!(upper_node.info().uid, 2000);
            assert_eq!(upper_node.info().mode, mode!(IFREG, 0o4755));

            // Timestamp updates matching the cached timestamps on both `overlay_node` and
            // `upper_node` still reach `upper_node.ops().update_attributes` end-to-end.
            recorded.lock().clear();
            assert_eq!(overlay_node.info().time_access, target_atime);
            assert_eq!(overlay_node.info().time_modify, target_mtime);
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper_node.info().pending_time_access_update);
            overlay_node
                .set_attributes(
                    current_task,
                    &overlay_file.mount,
                    FsNodeAttributesUpdate {
                        atime: Some(target_atime),
                        mtime: Some(target_mtime),
                        ..Default::default()
                    },
                )
                .expect("overlay managed cached timestamp update");
            assert_eq!(
                *recorded.lock(),
                vec![FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY]
            );

            // An `mtime`-only `set_attributes` leaves `pending_time_access_update` intact on both
            // `overlay_node` and `upper_node`.
            let mtime_after_set_attrs = zx::Instant::from_nanos(350);
            recorded.lock().clear();
            overlay_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            upper_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            overlay_node
                .set_attributes(
                    current_task,
                    &overlay_file.mount,
                    FsNodeAttributesUpdate {
                        mtime: Some(mtime_after_set_attrs),
                        ..Default::default()
                    },
                )
                .expect("overlay managed mtime-only set_attributes");
            assert_eq!(*recorded.lock(), vec![FsNodeAttrFlags::TIME_MODIFY]);
            assert_eq!(upper_node.info().time_modify, mtime_after_set_attrs);
            assert!(overlay_node.info().pending_time_access_update);
            assert!(upper_node.info().pending_time_access_update);

            // Explicit `atime` forwarded through overlayfs clears `pending_time_access_update` on
            // both `overlay_node` and `upper_node`.
            let atime_after_set_attrs = zx::Instant::from_nanos(400);
            recorded.lock().clear();
            overlay_node
                .set_attributes(
                    current_task,
                    &overlay_file.mount,
                    FsNodeAttributesUpdate {
                        atime: Some(atime_after_set_attrs),
                        ..Default::default()
                    },
                )
                .expect("overlay managed atime clears pending flag");
            assert_eq!(*recorded.lock(), vec![FsNodeAttrFlags::TIME_ACCESS]);
            assert_eq!(upper_node.info().time_access, atime_after_set_attrs);
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper_node.info().pending_time_access_update);

            // `utimensat(2)` (`update_atime_mtime`) with `Omit` for `atime` forwards only
            // `TIME_MODIFY` and leaves `pending_time_access_update` intact.
            let mtime_only_utimens = zx::Instant::from_nanos(450);
            recorded.lock().clear();
            overlay_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            upper_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &overlay_file.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(mtime_only_utimens),
                )
                .expect("overlay update_atime_mtime mtime only");
            assert_eq!(*recorded.lock(), vec![FsNodeAttrFlags::TIME_MODIFY]);
            assert_eq!(upper_node.info().time_modify, mtime_only_utimens);
            assert!(overlay_node.info().pending_time_access_update);
            assert!(upper_node.info().pending_time_access_update);

            // `utimensat(2)` (`update_atime_mtime`) with distinct explicit timestamps forwards both
            // flags, updates `upper_node`'s timestamps, and clears `pending_time_access_update`.
            let updated_atime = zx::Instant::from_nanos(500);
            let updated_mtime = zx::Instant::from_nanos(600);
            recorded.lock().clear();
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &overlay_file.mount,
                    TimeUpdateType::Time(updated_atime),
                    TimeUpdateType::Time(updated_mtime),
                )
                .expect("overlay update_atime_mtime explicit");
            assert_eq!(
                *recorded.lock(),
                vec![FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY]
            );
            assert_eq!(upper_node.info().time_access, updated_atime);
            assert_eq!(upper_node.info().time_modify, updated_mtime);
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper_node.info().pending_time_access_update);

            // Current-time `update_atime_mtime` preserves `TIMES_NOW` and clears
            // `pending_time_access_update` on both `overlay_node` and `upper_node`.
            recorded.lock().clear();
            overlay_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            upper_node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &overlay_file.mount,
                    TimeUpdateType::Now,
                    TimeUpdateType::Now,
                )
                .expect("overlay update_atime_mtime now");
            assert_eq!(
                *recorded.lock(),
                vec![
                    FsNodeAttrFlags::TIME_ACCESS
                        | FsNodeAttrFlags::TIME_MODIFY
                        | FsNodeAttrFlags::TIMES_NOW,
                ]
            );
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper_node.info().pending_time_access_update);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_fxfs_write_and_truncate_timestamps() {
        let (fixture, remote, _commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            assert_eq!(overlay.timestamp_policy(), TimestampPolicy::FilesystemManaged);
            let overlay_root = Namespace::new(overlay.clone()).root();

            let file_entry = overlay_root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create file");
            let overlay_node = &file_entry.entry.node;
            let upper_node = OverlayNode::from_fs_node(overlay_node)
                .expect("overlay")
                .upper
                .get()
                .expect("upper")
                .entry()
                .node
                .clone();
            let file = file_entry.open(current_task, OpenFlags::RDWR).expect("open file");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("initial write");

            // Writes and truncates surface Fxfs timestamps across `fetch_and_refresh_info()`.
            let old_atime = zx::Instant::from_nanos(1_000_000_000);
            let old_mtime = zx::Instant::from_nanos(2_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Time(old_atime),
                    TimeUpdateType::Time(old_mtime),
                )
                .expect("set old timestamps");
            let ctime_before_write = {
                let info = overlay_node.fetch_and_refresh_info(current_task).expect("refresh");
                assert_eq!(info.time_access, old_atime);
                assert_eq!(info.time_modify, old_mtime);
                info.time_status_change
            };

            file.write(current_task, &mut VecInputBuffer::new(b"world")).expect("second write");
            assert_eq!(overlay_node.info().time_modify, old_mtime);
            assert_eq!(overlay_node.info().time_status_change, ctime_before_write);
            {
                let info =
                    overlay_node.fetch_and_refresh_info(current_task).expect("refresh after write");
                let upper_info =
                    upper_node.fetch_and_refresh_info(current_task).expect("upper refresh");
                assert!(info.time_modify > old_mtime);
                assert_eq!(info.time_modify, upper_info.time_modify);
                assert_eq!(info.time_status_change, upper_info.time_status_change);
            }

            let old_mtime_2 = zx::Instant::from_nanos(3_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(old_mtime_2),
                )
                .expect("set old mtime before truncate");
            let ctime_before_truncate = {
                let info = overlay_node.fetch_and_refresh_info(current_task).expect("refresh");
                assert_eq!(info.time_modify, old_mtime_2);
                info.time_status_change
            };
            overlay_node.truncate(current_task, &file_entry.mount, 2).expect("truncate");
            assert_eq!(overlay_node.info().time_modify, old_mtime_2);
            assert_eq!(overlay_node.info().time_status_change, ctime_before_truncate);
            {
                let info = overlay_node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh after truncate");
                let upper_info =
                    upper_node.fetch_and_refresh_info(current_task).expect("upper refresh");
                assert!(info.time_modify > old_mtime_2);
                assert_eq!(info.time_modify, upper_info.time_modify);
                assert_eq!(info.time_status_change, upper_info.time_status_change);
            }

            // Reading through the overlay updates `upper_node`'s `pending_time_access_update`
            // directly, and an explicit `atime` update clears it so a subsequent refresh preserves
            // the explicit `atime` instead of flushing `PENDING_ACCESS_TIME_UPDATE` on Fxfs.
            file.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(upper_node.info().pending_time_access_update);

            let explicit_atime = zx::Instant::from_nanos(4_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Time(explicit_atime),
                    TimeUpdateType::Omit,
                )
                .expect("set explicit atime");
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper_node.info().pending_time_access_update);
            {
                let info = overlay_node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh after explicit atime");
                assert_eq!(info.time_access, explicit_atime);
                assert!(!info.pending_time_access_update);
            }
        })
        .await;
        fixture.close().await;
    }

    fn set_atime_mtime(
        current_task: &CurrentTask,
        node: &NamespaceNode,
        atime_nanos: i64,
        mtime_nanos: i64,
    ) {
        node.entry
            .node
            .update_atime_mtime(
                current_task,
                &node.mount,
                TimeUpdateType::Time(zx::Instant::from_nanos(atime_nanos)),
                TimeUpdateType::Time(zx::Instant::from_nanos(mtime_nanos)),
            )
            .expect("set atime/mtime");
    }

    fn assert_atime_mtime(
        current_task: &CurrentTask,
        node: &NamespaceNode,
        expected_atime_nanos: i64,
        expected_mtime_nanos: i64,
    ) {
        let info = node.entry.node.fetch_and_refresh_info(current_task).expect("refresh info");
        assert_eq!(info.time_access, zx::Instant::from_nanos(expected_atime_nanos));
        assert_eq!(info.time_modify, zx::Instant::from_nanos(expected_mtime_nanos));
    }

    #[::fuchsia::test]
    async fn test_overlay_copy_up_preserves_timestamps() {
        spawn_kernel_and_run(async move |current_task| {
            let (lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);

            const LOWER_ATIME: i64 = 1_000_000_000;
            const LOWER_MTIME: i64 = 2_000_000_000;
            const NEW_MTIME: i64 = 3_000_000_000;

            // Copy-up via `utimensat(UTIME_OMIT, ...)` preserves `lower`'s `atime`.
            let lower_utimens = lower_root
                .create_node(current_task, "utimens".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create lower utimens");
            set_atime_mtime(current_task, &lower_utimens, LOWER_ATIME, LOWER_MTIME);

            let overlay_utimens = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "utimens".into())
                .expect("lookup utimens");
            overlay_utimens
                .entry
                .node
                .update_atime_mtime(
                    current_task,
                    &overlay_utimens.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(zx::Instant::from_nanos(NEW_MTIME)),
                )
                .expect("copy-up utimensat");
            assert_atime_mtime(current_task, &overlay_utimens, LOWER_ATIME, NEW_MTIME);

            // Copy-up via `chmod()` preserves both `lower`'s `atime` and `mtime`.
            let lower_chmod = lower_root
                .create_node(current_task, "chmod".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create lower chmod");
            set_atime_mtime(current_task, &lower_chmod, LOWER_ATIME, LOWER_MTIME);

            let overlay_chmod = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "chmod".into())
                .expect("lookup chmod");
            overlay_chmod
                .entry
                .node
                .chmod(current_task, &overlay_chmod.mount, mode!(IFREG, 0o600))
                .expect("copy-up chmod");
            assert_atime_mtime(current_task, &overlay_chmod, LOWER_ATIME, LOWER_MTIME);

            // Copy-up of a symlink via `utimensat(UTIME_OMIT, ...)` preserves `lower`'s `atime`.
            let lower_symlink = lower_root
                .create_symlink(current_task, "symlink".into(), "target".into())
                .expect("create lower symlink");
            set_atime_mtime(current_task, &lower_symlink, LOWER_ATIME, LOWER_MTIME);

            let overlay_symlink = overlay_root
                .lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    "symlink".into(),
                )
                .expect("lookup symlink");
            overlay_symlink
                .entry
                .node
                .update_atime_mtime(
                    current_task,
                    &overlay_symlink.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(zx::Instant::from_nanos(NEW_MTIME)),
                )
                .expect("copy-up symlink utimensat");
            assert_atime_mtime(current_task, &overlay_symlink, LOWER_ATIME, NEW_MTIME);

            // Copy-up of children inside a lower directory preserves both the newly copied-up
            // parent directory's and an already-upper parent directory's `atime`/`mtime`.
            const PARENT_ATIME: i64 = 4_000_000_000;
            const PARENT_MTIME: i64 = 5_000_000_000;
            let lower_parent = lower_root
                .create_node(current_task, "parent_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create lower parent_dir");
            for child_name in ["child1", "child2"] {
                let lower_child = lower_parent
                    .create_node(
                        current_task,
                        child_name.into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create lower child");
                set_atime_mtime(current_task, &lower_child, LOWER_ATIME, LOWER_MTIME);
            }
            set_atime_mtime(current_task, &lower_parent, PARENT_ATIME, PARENT_MTIME);

            let overlay_parent = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "parent_dir".into())
                .expect("lookup parent_dir");
            for child_name in ["child1", "child2"] {
                let overlay_child = overlay_parent
                    .lookup_child(current_task, &mut LookupContext::default(), child_name.into())
                    .expect("lookup child");
                overlay_child
                    .entry
                    .node
                    .chmod(current_task, &overlay_child.mount, mode!(IFREG, 0o600))
                    .expect("copy-up child via chmod");
                assert_atime_mtime(current_task, &overlay_parent, PARENT_ATIME, PARENT_MTIME);
                assert_atime_mtime(current_task, &overlay_child, LOWER_ATIME, LOWER_MTIME);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_copy_up_refreshes_stale_lower_info() {
        spawn_kernel_and_run(async move |current_task| {
            struct StaleLowerFs;
            impl FileSystemOps for StaleLowerFs {
                fn statfs(
                    &self,
                    _fs: &FileSystem,
                    _current_task: &CurrentTask,
                ) -> Result<statfs, Errno> {
                    Ok(Default::default())
                }

                fn name(&self) -> &'static FsStr {
                    "stale_lower".into()
                }
            }

            struct StaleLowerFileOps;
            impl FileOps for StaleLowerFileOps {
                fileops_impl_seekless!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    Ok(0)
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    error!(EROFS)
                }
            }

            struct StaleLowerNode {
                refreshes: Arc<AtomicUsize>,
                refreshed_atime_nanos: i64,
                refreshed_mtime_nanos: i64,
            }
            impl FsNodeOps for StaleLowerNode {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(StaleLowerFileOps))
                }

                fn fetch_and_refresh_info<'a>(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    info: &'a DynamicLockDepRwLock<FsNodeInfo>,
                    _flags: StatxFlags,
                ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
                    self.refreshes.fetch_add(1, Ordering::SeqCst);
                    let mut lock = info.write();
                    lock.time_access = zx::Instant::from_nanos(self.refreshed_atime_nanos);
                    lock.time_modify = zx::Instant::from_nanos(self.refreshed_mtime_nanos);
                    Ok(LockDepWriteGuard::downgrade(lock))
                }
            }

            let kernel = current_task.kernel();
            const STALE_ATIME: i64 = 1_000_000_000;
            const STALE_MTIME: i64 = 2_000_000_000;
            const REFRESHED_ATIME: i64 = 11_000_000_000;
            const REFRESHED_MTIME: i64 = 22_000_000_000;
            let refreshes = Arc::new(AtomicUsize::new(0));

            let lower_fs = FileSystem::new(
                kernel,
                CacheMode::Permanent,
                StaleLowerFs,
                FileSystemOptions::default(),
            )
            .expect("create stale lower fs");
            let mut lower_info = FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root());
            lower_info.time_access = zx::Instant::from_nanos(STALE_ATIME);
            lower_info.time_modify = zx::Instant::from_nanos(STALE_MTIME);
            let lower_node = lower_fs.create_node_and_allocate_node_id(
                StaleLowerNode {
                    refreshes: refreshes.clone(),
                    refreshed_atime_nanos: REFRESHED_ATIME,
                    refreshed_mtime_nanos: REFRESHED_MTIME,
                },
                lower_info,
            );
            let lower_dir = SimpleDirectory::new();
            lower_dir.edit(&lower_fs, |dir| {
                dir.node("file".into(), lower_node.clone());
            });
            lower_fs.create_root(lower_fs.allocate_ino(), lower_dir);

            let overlay_fs = OverlayStack::wrap_fs_in_writable_layer(current_task, lower_fs)
                .expect("wrap stale lower fs");
            let overlay_root = Namespace::new(overlay_fs).root();
            let overlay_file = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup stale lower file");

            // Before copy-up, `lower_node` has stale cached timestamps and has not been refreshed.
            assert_eq!(refreshes.load(Ordering::SeqCst), 0);
            assert_eq!(lower_node.info().time_access, zx::Instant::from_nanos(STALE_ATIME));
            assert_eq!(lower_node.info().time_modify, zx::Instant::from_nanos(STALE_MTIME));

            // Copy-up via `chmod()` must refresh `lower_node` first and persist the refreshed
            // timestamps onto `upper`.
            overlay_file
                .entry
                .node
                .chmod(current_task, &overlay_file.mount, mode!(IFREG, 0o600))
                .expect("copy-up chmod");
            assert!(refreshes.load(Ordering::SeqCst) >= 1);
            assert_atime_mtime(current_task, &overlay_file, REFRESHED_ATIME, REFRESHED_MTIME);
        })
        .await;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum CopyUpEvent {
        Write(usize),
        RefreshChild,
        CheckChildSetattrAccess(FsNodeAttrFlags),
        UpdateAttributes(FsNodeAttrFlags),
        RefreshParent,
        Rename,
        CheckParentSetattrAccess(FsNodeAttrFlags),
        UpdateParentAttributes(FsNodeAttrFlags),
    }

    struct RecordingCopyUpState {
        events: starnix_sync::Mutex<Vec<CopyUpEvent>>,
        deny_parent_setattr: AtomicBool,
        initial_atime_nanos: i64,
        initial_mtime_nanos: i64,
        backing_mtime: Option<AtomicI64>,
        rename_transient_mtime: Option<i64>,
        on_child_update_attributes: Option<Box<dyn Fn() + Send + Sync>>,
        on_parent_check_setattr: Option<Box<dyn Fn() + Send + Sync>>,
    }

    struct SinkFileOps {
        state: Arc<RecordingCopyUpState>,
    }
    impl FileOps for SinkFileOps {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            Ok(0)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let written = data.drain();
            self.state.events.lock().push(CopyUpEvent::Write(written));
            Ok(written)
        }
    }

    struct RecordingCopyUpNode {
        state: Arc<RecordingCopyUpState>,
    }
    impl FsNodeOps for RecordingCopyUpNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(SinkFileOps { state: self.state.clone() }))
        }

        fn fetch_and_refresh_info<'a>(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            info: &'a DynamicLockDepRwLock<FsNodeInfo>,
            _flags: StatxFlags,
        ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
            self.state.events.lock().push(CopyUpEvent::RefreshChild);
            Ok(info.read())
        }

        fn check_setattr_access(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            has: FsNodeAttrFlags,
            _file: Option<&FileObject>,
            _audit_context: security::Auditable<'_>,
        ) -> Result<(), Errno> {
            self.state.events.lock().push(CopyUpEvent::CheckChildSetattrAccess(has));
            Ok(())
        }

        fn update_attributes(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _info: &FsNodeInfo,
            has: FsNodeAttrFlags,
            _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        ) -> Result<(), Errno> {
            self.state.events.lock().push(CopyUpEvent::UpdateAttributes(has));
            if let Some(hook) = &self.state.on_child_update_attributes {
                hook();
            }
            Ok(())
        }
    }

    struct RecordingCopyUpDir {
        state: Arc<RecordingCopyUpState>,
    }
    impl FsNodeOps for RecordingCopyUpDir {
        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            error!(EIO)
        }

        fn lookup(
            &self,
            _entry: &DirEntry,
            _current_task: &CurrentTask,
            _name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            error!(ENOENT)
        }

        fn fetch_and_refresh_info<'a>(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            info: &'a DynamicLockDepRwLock<FsNodeInfo>,
            _flags: StatxFlags,
        ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
            // Read simulated backing metadata and record `RefreshParent` before acquiring
            // `info.write()`, mirroring backing filesystems like `RemoteFs` that query metadata
            // before taking the node info write lock.
            let refreshed_mtime =
                self.state.backing_mtime.as_ref().map(|m| m.load(Ordering::SeqCst));
            self.state.events.lock().push(CopyUpEvent::RefreshParent);
            if let Some(mtime) = refreshed_mtime {
                let mut lock = info.write();
                lock.time_modify = zx::Instant::from_nanos(mtime);
                Ok(LockDepWriteGuard::downgrade(lock))
            } else {
                Ok(info.read())
            }
        }

        fn check_setattr_access(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            has: FsNodeAttrFlags,
            _file: Option<&FileObject>,
            _audit_context: security::Auditable<'_>,
        ) -> Result<(), Errno> {
            self.state.events.lock().push(CopyUpEvent::CheckParentSetattrAccess(has));
            if let Some(hook) = &self.state.on_parent_check_setattr {
                hook();
            }
            if self.state.deny_parent_setattr.load(Ordering::SeqCst) {
                return error!(EACCES);
            }
            Ok(())
        }

        fn update_attributes(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            info: &FsNodeInfo,
            has: FsNodeAttrFlags,
            _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        ) -> Result<(), Errno> {
            if has.contains(FsNodeAttrFlags::TIME_MODIFY)
                && let Some(backing_mtime) = &self.state.backing_mtime
            {
                backing_mtime.store(info.time_modify.into_nanos(), Ordering::SeqCst);
            }
            self.state.events.lock().push(CopyUpEvent::UpdateParentAttributes(has));
            Ok(())
        }

        fn mknod(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            mode: FileMode,
            dev: DeviceId,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let mut info = FsNodeInfo::new(mode, owner);
            info.rdev = dev;
            info.time_access = zx::Instant::from_nanos(self.state.initial_atime_nanos);
            info.time_modify = zx::Instant::from_nanos(self.state.initial_mtime_nanos);
            Ok(node.fs().create_node_and_allocate_node_id(
                RecordingCopyUpNode { state: self.state.clone() },
                info,
            ))
        }

        fn mkdir(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            mode: FileMode,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let mut info = FsNodeInfo::new(mode, owner);
            info.time_access = zx::Instant::from_nanos(self.state.initial_atime_nanos);
            info.time_modify = zx::Instant::from_nanos(self.state.initial_mtime_nanos);
            Ok(node.fs().create_node_and_allocate_node_id(
                RecordingCopyUpDir { state: self.state.clone() },
                info,
            ))
        }

        fn create_symlink(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _target: &FsStr,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let mut info = FsNodeInfo::new(FileMode::IFLNK | FileMode::ALLOW_ALL, owner);
            info.time_access = zx::Instant::from_nanos(self.state.initial_atime_nanos);
            info.time_modify = zx::Instant::from_nanos(self.state.initial_mtime_nanos);
            Ok(node.fs().create_node_and_allocate_node_id(
                RecordingCopyUpNode { state: self.state.clone() },
                info,
            ))
        }

        fn unlink(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _child: &FsNodeHandle,
        ) -> Result<(), Errno> {
            Ok(())
        }
    }

    struct RecordingCopyUpFs {
        state: Arc<RecordingCopyUpState>,
        timestamp_policy: TimestampPolicy,
    }
    impl FileSystemOps for RecordingCopyUpFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(Default::default())
        }

        fn name(&self) -> &'static FsStr {
            "recording_copy_up".into()
        }

        fn timestamp_policy(&self) -> TimestampPolicy {
            self.timestamp_policy
        }

        fn rename(
            &self,
            _fs: &FileSystem,
            _current_task: &CurrentTask,
            _context: &mut RenameContext<'_>,
            _old_name: &FsStr,
            _new_name: &FsStr,
        ) -> Result<(), Errno> {
            if let Some(transient_mtime) = self.state.rename_transient_mtime
                && let Some(backing_mtime) = &self.state.backing_mtime
            {
                backing_mtime.store(transient_mtime, Ordering::SeqCst);
            }
            self.state.events.lock().push(CopyUpEvent::Rename);
            Ok(())
        }
    }

    fn mount_recording_copy_up_overlay(
        current_task: &CurrentTask,
        state: Arc<RecordingCopyUpState>,
        timestamp_policy: TimestampPolicy,
        lower_root: NamespaceNode,
    ) -> NamespaceNode {
        let kernel = current_task.kernel();
        let upper_fs = FileSystem::new(
            kernel,
            CacheMode::Permanent,
            RecordingCopyUpFs { state: state.clone(), timestamp_policy },
            FileSystemOptions::default(),
        )
        .expect("create recording upper fs");
        upper_fs.create_root(upper_fs.allocate_ino(), RecordingCopyUpDir { state });
        let upper_ns_root = Namespace::new(upper_fs).root();
        let upper_dir = upper_ns_root
            .create_node(current_task, "upper".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create upper dir");
        let work_dir = upper_ns_root
            .create_node(current_task, "work".into(), mode!(IFDIR, 0o700), DeviceId::NONE)
            .expect("create work dir");
        let overlay_fs = OverlayStack::build_fs(
            kernel,
            ActiveEntry { entry: lower_root.entry, mount: lower_root.mount.to_passive() },
            ActiveEntry { entry: upper_dir.entry, mount: upper_dir.mount.to_passive() },
            || Ok(ActiveEntry { entry: work_dir.entry, mount: work_dir.mount.to_passive() }),
            Credentials::root(),
            FileSystemOptions::default(),
        )
        .expect("build recording overlay fs");
        Namespace::new(overlay_fs).root()
    }

    #[::fuchsia::test]
    async fn test_overlay_copy_up_forwards_timestamp_flags_when_cached_match() {
        spawn_kernel_and_run(async move |current_task| {
            const LOWER_PAYLOAD: &[u8] = b"lower_payload";
            const MATCHING_ATIME: i64 = 10_000_000_000;
            const MATCHING_MTIME: i64 = 20_000_000_000;
            let kernel = current_task.kernel();

            // Verify copy-up ordering, unconditional timestamp/SUID-SGID flag forwarding
            // regardless of `upper_fs.timestamp_policy()` even when cached attributes match,
            // non-`FORCE` `check_setattr_access` on both child and parent, and best-effort
            // `parent_upper` restoration.
            for timestamp_policy in
                [TimestampPolicy::VfsManaged, TimestampPolicy::FilesystemManaged]
            {
                let state = Arc::new(RecordingCopyUpState {
                    events: starnix_sync::Mutex::new(Vec::new()),
                    deny_parent_setattr: AtomicBool::new(false),
                    initial_atime_nanos: MATCHING_ATIME,
                    initial_mtime_nanos: MATCHING_MTIME,
                    backing_mtime: None,
                    rename_transient_mtime: None,
                    on_child_update_attributes: None,
                    on_parent_check_setattr: None,
                });
                let events = &state.events;
                let deny_parent_setattr = &state.deny_parent_setattr;

                let lower_fs = TmpFs::new_fs(kernel);
                let lower_root = Namespace::new(lower_fs).root();
                for (name, mode) in [
                    ("reg", mode!(IFREG, 0o644)),
                    ("suid_reg", mode!(IFREG, 0o6755)),
                    ("reg_parent_denied", mode!(IFREG, 0o644)),
                ] {
                    let lower_reg = lower_root
                        .create_node(current_task, name.into(), mode, DeviceId::NONE)
                        .expect("create lower reg");
                    let lower_reg_handle =
                        lower_reg.open(current_task, OpenFlags::RDWR).expect("open lower reg");
                    lower_reg_handle
                        .write(current_task, &mut VecInputBuffer::new(LOWER_PAYLOAD))
                        .expect("write lower reg payload");
                    drop(lower_reg_handle);
                    if mode.intersects(FileMode::ISUID | FileMode::ISGID) {
                        lower_reg
                            .entry
                            .node
                            .chmod(current_task, &lower_reg.mount, mode)
                            .expect("restore suid/sgid mode after lower write");
                    }
                    set_atime_mtime(current_task, &lower_reg, MATCHING_ATIME, MATCHING_MTIME);
                }

                let lower_lnk = lower_root
                    .create_symlink(current_task, "lnk".into(), "target".into())
                    .expect("create lower lnk");
                set_atime_mtime(current_task, &lower_lnk, MATCHING_ATIME, MATCHING_MTIME);

                let overlay_root = mount_recording_copy_up_overlay(
                    current_task,
                    state.clone(),
                    timestamp_policy,
                    lower_root,
                );

                events.lock().clear();
                let overlay_reg = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), "reg".into())
                    .expect("lookup reg");
                overlay_reg
                    .entry
                    .node
                    .chmod(current_task, &overlay_reg.mount, mode!(IFREG, 0o600))
                    .expect("copy-up reg via chmod");
                assert_eq!(
                    *events.lock(),
                    vec![
                        CopyUpEvent::Write(LOWER_PAYLOAD.len()),
                        CopyUpEvent::CheckChildSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::RefreshParent,
                        CopyUpEvent::Rename,
                        CopyUpEvent::CheckParentSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateParentAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::MODE | FsNodeAttrFlags::TIME_CHANGE,
                        ),
                    ],
                    "expected payload copy, child check+timestamps, parent refresh, rename, parent check+restore, and mode for reg (timestamp_policy={timestamp_policy:?})"
                );

                // SUID/SGID regular file copy-up forwards `MODE` alongside timestamps without an
                // extra child `fetch_and_refresh_info()` round-trip.
                events.lock().clear();
                let overlay_suid = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), "suid_reg".into())
                    .expect("lookup suid_reg");
                let new_mtime = zx::Instant::from_nanos(30_000_000_000);
                overlay_suid
                    .entry
                    .node
                    .update_atime_mtime(
                        current_task,
                        &overlay_suid.mount,
                        TimeUpdateType::Omit,
                        TimeUpdateType::Time(new_mtime),
                    )
                    .expect("copy-up suid_reg via utimensat");
                assert_eq!(
                    *events.lock(),
                    vec![
                        CopyUpEvent::Write(LOWER_PAYLOAD.len()),
                        CopyUpEvent::CheckChildSetattrAccess(
                            FsNodeAttrFlags::MODE
                                | FsNodeAttrFlags::TIME_ACCESS
                                | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::MODE
                                | FsNodeAttrFlags::TIME_ACCESS
                                | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::RefreshParent,
                        CopyUpEvent::Rename,
                        CopyUpEvent::CheckParentSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateParentAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(FsNodeAttrFlags::TIME_MODIFY),
                    ],
                    "expected MODE + timestamps check/update without child refresh for suid_reg (timestamp_policy={timestamp_policy:?})"
                );

                events.lock().clear();
                let overlay_lnk = overlay_root
                    .lookup_child(
                        current_task,
                        &mut LookupContext::new(SymlinkMode::NoFollow),
                        "lnk".into(),
                    )
                    .expect("lookup lnk");
                overlay_lnk
                    .entry
                    .node
                    .update_atime_mtime(
                        current_task,
                        &overlay_lnk.mount,
                        TimeUpdateType::Omit,
                        TimeUpdateType::Time(new_mtime),
                    )
                    .expect("copy-up lnk via utimensat");
                assert_eq!(
                    *events.lock(),
                    vec![
                        CopyUpEvent::CheckChildSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::RefreshParent,
                        CopyUpEvent::Rename,
                        CopyUpEvent::CheckParentSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateParentAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(FsNodeAttrFlags::TIME_MODIFY),
                    ],
                    "expected copy-up child check+timestamps, parent refresh, rename, and parent check+restore for lnk (timestamp_policy={timestamp_policy:?})"
                );

                // When `parent_upper`'s `check_setattr_access` denies the restore, copy-up still
                // succeeds on a best-effort basis without updating `parent_upper`.
                deny_parent_setattr.store(true, Ordering::SeqCst);
                events.lock().clear();
                let overlay_denied = overlay_root
                    .lookup_child(
                        current_task,
                        &mut LookupContext::default(),
                        "reg_parent_denied".into(),
                    )
                    .expect("lookup reg_parent_denied");
                overlay_denied
                    .entry
                    .node
                    .chmod(current_task, &overlay_denied.mount, mode!(IFREG, 0o600))
                    .expect("copy-up reg_parent_denied succeeds when parent setattr is denied");
                assert_eq!(
                    *events.lock(),
                    vec![
                        CopyUpEvent::Write(LOWER_PAYLOAD.len()),
                        CopyUpEvent::CheckChildSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::RefreshParent,
                        CopyUpEvent::Rename,
                        CopyUpEvent::CheckParentSetattrAccess(
                            FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY,
                        ),
                        CopyUpEvent::UpdateAttributes(
                            FsNodeAttrFlags::MODE | FsNodeAttrFlags::TIME_CHANGE,
                        ),
                    ],
                    "expected best-effort copy-up success when parent check_setattr_access returns EACCES (timestamp_policy={timestamp_policy:?})"
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_fxfs_copy_up_preserves_timestamps() {
        let (fixture, remote, _commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            assert_eq!(overlay.timestamp_policy(), TimestampPolicy::FilesystemManaged);
            let overlay_root = Namespace::new(overlay.clone()).root();

            // Copy-up onto Fxfs upper preserves `lower`'s `atime` and `mtime` even after
            // `copy_file_content()` writes non-empty data to Fxfs.
            let lower_dir = current_task
                .fs()
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
                .expect("lookup /lower");
            const LOWER_ATIME: i64 = 6_000_000_000;
            const LOWER_MTIME: i64 = 7_000_000_000;
            const COPY_NEW_MTIME: i64 = 8_000_000_000;
            for name in ["copy_utimens", "copy_chmod"] {
                let lower_entry = lower_dir
                    .create_node(current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create lower");
                let lower_handle =
                    lower_entry.open(current_task, OpenFlags::RDWR).expect("open lower");
                lower_handle
                    .write(current_task, &mut VecInputBuffer::new(b"lower_payload"))
                    .expect("write lower payload");
                drop(lower_handle);
                set_atime_mtime(current_task, &lower_entry, LOWER_ATIME, LOWER_MTIME);
            }

            let copy_utimens = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "copy_utimens".into())
                .expect("lookup copy_utimens");
            copy_utimens
                .entry
                .node
                .update_atime_mtime(
                    current_task,
                    &copy_utimens.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(zx::Instant::from_nanos(COPY_NEW_MTIME)),
                )
                .expect("copy-up utimens on fxfs");
            assert_atime_mtime(current_task, &copy_utimens, LOWER_ATIME, COPY_NEW_MTIME);

            let copy_chmod = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "copy_chmod".into())
                .expect("lookup copy_chmod");
            copy_chmod
                .entry
                .node
                .chmod(current_task, &copy_chmod.mount, mode!(IFREG, 0o600))
                .expect("copy-up chmod on fxfs");
            assert_atime_mtime(current_task, &copy_chmod, LOWER_ATIME, LOWER_MTIME);

            // Copying up children inside a lower directory onto Fxfs preserves `parent_dir`'s
            // `atime` and `mtime` across both the initial copy-up of `parent_dir` (`child1`) and
            // a subsequent copy-up into the already-upper Fxfs directory (`child2`), even though
            // linking each staged child advances `parent_upper`'s on-disk `mtime` on Fxfs.
            const PARENT_ATIME: i64 = 9_000_000_000;
            const PARENT_MTIME: i64 = 10_000_000_000;
            let lower_parent = lower_dir
                .create_node(current_task, "parent_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create lower parent_dir");
            for child_name in ["child1", "child2", "child3"] {
                let lower_child = lower_parent
                    .create_node(
                        current_task,
                        child_name.into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create lower child");
                let lower_child_handle =
                    lower_child.open(current_task, OpenFlags::RDWR).expect("open lower child");
                lower_child_handle
                    .write(current_task, &mut VecInputBuffer::new(b"nested_payload"))
                    .expect("write lower child payload");
                drop(lower_child_handle);
                set_atime_mtime(current_task, &lower_child, LOWER_ATIME, LOWER_MTIME);
            }
            set_atime_mtime(current_task, &lower_parent, PARENT_ATIME, PARENT_MTIME);

            let overlay_parent = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "parent_dir".into())
                .expect("lookup parent_dir on fxfs");
            for child_name in ["child1", "child2"] {
                let overlay_child = overlay_parent
                    .lookup_child(current_task, &mut LookupContext::default(), child_name.into())
                    .expect("lookup child on fxfs");
                overlay_child
                    .entry
                    .node
                    .chmod(current_task, &overlay_child.mount, mode!(IFREG, 0o600))
                    .expect("copy-up child on fxfs");
                assert_atime_mtime(current_task, &overlay_parent, PARENT_ATIME, PARENT_MTIME);
                assert_atime_mtime(current_task, &overlay_child, LOWER_ATIME, LOWER_MTIME);
            }

            // Creating a new upper sibling advances `parent_upper`'s on-disk `mtime` on Fxfs while
            // leaving `parent_upper`'s cached `info()` stale at `PARENT_MTIME` (because Fxfs
            // manages its own timestamps). Copying up `child3` must refresh `parent_upper` before
            // snapshotting so it preserves Fxfs's newer `mtime` instead of rolling back to the
            // stale cached `PARENT_MTIME`.
            overlay_parent
                .create_node(
                    current_task,
                    "upper_sibling".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("create upper_sibling in parent_dir");
            let parent_upper_node = OverlayNode::from_fs_node(&overlay_parent.entry.node)
                .expect("overlay parent")
                .upper
                .get()
                .expect("parent upper")
                .entry()
                .node
                .clone();
            assert_eq!(parent_upper_node.info().time_modify, zx::Instant::from_nanos(PARENT_MTIME));

            let overlay_child3 = overlay_parent
                .lookup_child(current_task, &mut LookupContext::default(), "child3".into())
                .expect("lookup child3 on fxfs");
            overlay_child3
                .entry
                .node
                .chmod(current_task, &overlay_child3.mount, mode!(IFREG, 0o600))
                .expect("copy-up child3 on fxfs");
            assert_atime_mtime(current_task, &overlay_child3, LOWER_ATIME, LOWER_MTIME);
            let refreshed_parent = overlay_parent
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("refresh parent_dir after child3 copy-up");
            assert!(
                refreshed_parent.time_modify > zx::Instant::from_nanos(PARENT_MTIME),
                "expected parent_dir mtime to reflect upper_sibling creation rather than stale cached PARENT_MTIME"
            );
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_overlay_concurrent_sibling_copy_up_preserves_parent_timestamps() {
        spawn_kernel_and_run(async move |current_task| {
            const PAYLOAD: &[u8] = b"sibling_payload";
            const PARENT_ATIME: i64 = 10_000_000_000;
            const PARENT_MTIME: i64 = 20_000_000_000;
            const TRANSIENT_MTIME: i64 = 99_000_000_000;
            const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

            let child_updates = Arc::new(AtomicUsize::new(0));
            let first_check = Arc::new(AtomicBool::new(true));
            let (child1_in_restore_tx, child1_in_restore_rx) = std::sync::mpsc::channel();
            let (child2_ready_tx, child2_ready_rx) = std::sync::mpsc::channel();
            let child1_in_restore_tx = starnix_sync::Mutex::new(Some(child1_in_restore_tx));
            let child2_ready_tx = starnix_sync::Mutex::new(Some(child2_ready_tx));
            let child2_ready_rx = starnix_sync::Mutex::new(Some(child2_ready_rx));

            let state = Arc::new(RecordingCopyUpState {
                events: starnix_sync::Mutex::new(Vec::new()),
                deny_parent_setattr: AtomicBool::new(false),
                initial_atime_nanos: PARENT_ATIME,
                initial_mtime_nanos: PARENT_MTIME,
                backing_mtime: Some(AtomicI64::new(PARENT_MTIME)),
                rename_transient_mtime: Some(TRANSIENT_MTIME),
                on_child_update_attributes: Some(Box::new(move || {
                    // Signal thread 1 on the second child's copy-up `update_attributes()`, right
                    // before thread 2 reaches `parent.copy_up_parent_lock`.
                    if child_updates.fetch_add(1, Ordering::SeqCst) == 1
                        && let Some(tx) = child2_ready_tx.lock().take()
                    {
                        let _ = tx.send(());
                    }
                })),
                on_parent_check_setattr: Some(Box::new(move || {
                    if first_check.swap(false, Ordering::SeqCst) {
                        if let Some(tx) = child1_in_restore_tx.lock().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = child2_ready_rx.lock().take() {
                            rx.recv_timeout(TIMEOUT)
                                .expect("child2 should reach pre-lock point before timeout");
                        }
                        // Give thread 2 time to reach `parent.copy_up_parent_lock` (or race into
                        // `fetch_and_refresh_info` if serialization regressed).
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                })),
            });

            let kernel = current_task.kernel();
            let lower_fs = TmpFs::new_fs(kernel);
            let lower_root = Namespace::new(lower_fs).root();
            for name in ["child1", "child2"] {
                let lower_child = lower_root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create lower child");
                let h = lower_child.open(current_task, OpenFlags::RDWR).expect("open lower child");
                h.write(current_task, &mut VecInputBuffer::new(PAYLOAD)).expect("write payload");
                drop(h);
            }

            let overlay_root = mount_recording_copy_up_overlay(
                current_task,
                state.clone(),
                TimestampPolicy::FilesystemManaged,
                lower_root,
            );
            let overlay_child1 = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "child1".into())
                .expect("lookup child1");
            let overlay_child2 = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "child2".into())
                .expect("lookup child2");

            state.events.lock().clear();
            state.backing_mtime.as_ref().unwrap().store(PARENT_MTIME, Ordering::SeqCst);

            let (child2_done, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |task: &CurrentTask| {
                    child1_in_restore_rx
                        .recv_timeout(TIMEOUT)
                        .expect("wait for child1 restore window");
                    overlay_child2.entry.node.chmod(
                        task,
                        &overlay_child2.mount,
                        mode!(IFREG, 0o600),
                    )
                })
                .build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);

            overlay_child1
                .entry
                .node
                .chmod(current_task, &overlay_child1.mount, mode!(IFREG, 0o600))
                .expect("copy-up child1");
            child2_done().expect("join child2 thread").expect("copy-up child2");

            assert_eq!(
                state.backing_mtime.as_ref().unwrap().load(Ordering::SeqCst),
                PARENT_MTIME,
                "concurrent sibling copy-up must not persist transient post-rename mtime"
            );
            let parent_events: Vec<_> = state
                .events
                .lock()
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        CopyUpEvent::RefreshParent
                            | CopyUpEvent::Rename
                            | CopyUpEvent::CheckParentSetattrAccess(_)
                            | CopyUpEvent::UpdateParentAttributes(_)
                    )
                })
                .cloned()
                .collect();
            let parent_flags = FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY;
            assert_eq!(
                parent_events,
                vec![
                    CopyUpEvent::RefreshParent,
                    CopyUpEvent::Rename,
                    CopyUpEvent::CheckParentSetattrAccess(parent_flags),
                    CopyUpEvent::UpdateParentAttributes(parent_flags),
                    CopyUpEvent::RefreshParent,
                    CopyUpEvent::Rename,
                    CopyUpEvent::CheckParentSetattrAccess(parent_flags),
                    CopyUpEvent::UpdateParentAttributes(parent_flags),
                ],
                "expected sibling copy-ups to serialize snapshot -> rename -> restore per parent"
            );
        })
        .await;
    }

    fn mmap_page(
        current_task: &CurrentTask,
        fd: FdNumber,
        prot: u32,
        flags: u32,
    ) -> Result<UserAddress, Errno> {
        do_mmap(current_task, UserAddress::default(), *PAGE_SIZE as usize, prot, flags, fd, 0)
    }

    fn protect_page(
        current_task: &CurrentTask,
        addr: UserAddress,
        prot: ProtectionFlags,
    ) -> Result<(), Errno> {
        current_task.mm().unwrap().protect(current_task, addr, *PAGE_SIZE as usize, prot)
    }

    fn unmap_page(current_task: &CurrentTask, addr: UserAddress) {
        current_task.mm().unwrap().unmap(addr, *PAGE_SIZE as usize).expect("unmap");
    }

    #[::fuchsia::test]
    async fn test_overlay_file_get_memory_and_write_upgrade() {
        spawn_kernel_and_run(async move |current_task| {
            // 1. An `O_RDWR` `OverlayFile` backed by an `O_RDONLY` lower file reports
            // `supports_shared_mmap_write_upgrade() == false`, rejects `get_memory(WRITE)` with
            // `EACCES`, drops `WriteMapping` on `MAP_SHARED | PROT_READ`, and disallows
            // `mprotect(PROT_WRITE)`.
            let (lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);
            let lower_node = lower_root
                .create_node(current_task, "ro_lower".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create ro_lower");
            let lower_rw = lower_node.open(current_task, OpenFlags::RDWR).expect("open lower RW");
            lower_rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            drop(lower_rw);
            let lower_ro = lower_node.open(current_task, OpenFlags::RDONLY).expect("open lower RO");

            let overlay_entry = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "ro_lower".into())
                .expect("lookup ro_lower");
            let overlay_node =
                OverlayNode::from_fs_node(&overlay_entry.entry.node).expect("OverlayNode").clone();
            let rw_over_ro = FileObject::new(
                current_task,
                Box::new(OverlayFile::new(
                    overlay_node.clone(),
                    OpenFlags::RDWR,
                    OverlayFileLayer::Lower,
                    lower_ro,
                )),
                overlay_entry.clone(),
                OpenFlags::RDWR,
            )
            .expect("FileObject::new rw_over_ro");
            rw_over_ro.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(!rw_over_ro.supports_shared_mmap_write_upgrade());
            assert_eq!(
                rw_over_ro.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            rw_over_ro
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("RO get_memory on overlay");

            let rw_over_ro_fd =
                current_task.add_file(rw_over_ro.clone(), FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, rw_over_ro_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );
            let addr = mmap_page(current_task, rw_over_ro_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED on overlay over RO lower");
            assert_eq!(
                rw_over_ro.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                protect_page(current_task, addr, ProtectionFlags::READ | ProtectionFlags::WRITE),
                error!(EACCES)
            );
            unmap_page(current_task, addr);

            // 2. An `O_RDWR` `OverlayFile` backed by an `O_WRONLY` lower file rejects
            // `MAP_SHARED` with `PROT_NONE`, `PROT_READ`, `PROT_WRITE`, and `PROT_EXEC` with
            // `EACCES`. Use a separate lower/overlay node so the `SealFlags::WRITE` check above
            // does not mask `EACCES` with `EPERM`.
            let wo_lower_node = lower_root
                .create_node(current_task, "wo_lower".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create wo_lower");
            let wo_lower_rw =
                wo_lower_node.open(current_task, OpenFlags::RDWR).expect("open wo_lower RW");
            wo_lower_rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            drop(wo_lower_rw);
            let lower_wo =
                wo_lower_node.open(current_task, OpenFlags::WRONLY).expect("open wo_lower WO");
            let wo_overlay_entry = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "wo_lower".into())
                .expect("lookup wo_lower");
            let wo_overlay_node = OverlayNode::from_fs_node(&wo_overlay_entry.entry.node)
                .expect("OverlayNode")
                .clone();
            let rw_over_wo = FileObject::new(
                current_task,
                Box::new(OverlayFile::new(
                    wo_overlay_node,
                    OpenFlags::RDWR,
                    OverlayFileLayer::Lower,
                    lower_wo,
                )),
                wo_overlay_entry,
                OpenFlags::RDWR,
            )
            .expect("FileObject::new rw_over_wo");
            assert!(!rw_over_wo.supports_shared_mmap_write_upgrade());
            let rw_over_wo_fd =
                current_task.add_file(rw_over_wo, FdFlags::empty()).expect("add_file");
            for prot in [PROT_NONE, PROT_READ, PROT_WRITE, PROT_EXEC] {
                assert_eq!(
                    mmap_page(current_task, rw_over_wo_fd, prot, MAP_SHARED),
                    error!(EACCES),
                    "expected overlay over O_WRONLY lower prot={prot:#x} to fail with EACCES"
                );
            }

            // 3. An `OverlayFile` on an exec-capable mount backed by a lower file opened from a
            // `MountpointFlags::NOEXEC` mount rejects `get_memory(READ | EXEC)` and
            // `MAP_SHARED | PROT_EXEC` with `EPERM`, and blocks `mprotect(PROT_READ | PROT_EXEC)`
            // with `EACCES`, proving `OverlayFile::get_memory()` routes through
            // `file.get_memory(...)`.
            let noexec_ns =
                Namespace::new_with_flags(lower_node.entry.node.fs(), MountpointFlags::NOEXEC);
            let lower_noexec = noexec_ns
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "ro_lower".into())
                .expect("lookup ro_lower on NOEXEC mount")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open lower on NOEXEC mount");
            assert!(!lower_noexec.can_exec());
            let over_noexec = FileObject::new(
                current_task,
                Box::new(OverlayFile::new(
                    overlay_node,
                    OpenFlags::RDONLY,
                    OverlayFileLayer::Lower,
                    lower_noexec,
                )),
                overlay_entry,
                OpenFlags::RDONLY,
            )
            .expect("FileObject::new over_noexec");
            assert!(over_noexec.can_exec());
            assert!(!over_noexec.can_map_executable());
            assert_eq!(
                over_noexec
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            over_noexec
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("RO get_memory on overlay over NOEXEC lower");
            let over_noexec_fd =
                current_task.add_file(over_noexec, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, over_noexec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            let noexec_addr = mmap_page(current_task, over_noexec_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED on overlay over NOEXEC lower");
            assert_eq!(
                protect_page(
                    current_task,
                    noexec_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, noexec_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_stacked_overlay_file_get_memory_and_write_upgrade() {
        spawn_kernel_and_run(async move |current_task| {
            // A 2-layer stacked `OverlayFs` delegates `get_memory()` and
            // `supports_shared_mmap_write_upgrade()` cleanly across both `OverlayFile` layers
            // without `OverlayFsStateLock` LockDep recursion. Resolve `"stacked"` on `overlay1`
            // and attach it directly to `overlay2` to avoid `DirEntry`'s pre-existing single
            // `DirEntryChildrenRecursiveLevel` lockdep level during stacked directory lookup.
            let base_fs = TmpFs::new_fs(current_task.kernel());
            let base_root = Namespace::new(base_fs.clone()).root();
            let base_file = base_root
                .create_node(current_task, "stacked".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create stacked")
                .open(current_task, OpenFlags::RDWR)
                .expect("open base RW");
            base_file.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            drop(base_file);

            let overlay1 = OverlayStack::wrap_fs_in_writable_layer(current_task, base_fs)
                .expect("wrap layer 1");
            let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1.clone())
                .expect("wrap layer 2");
            let overlay1_entry = Namespace::new(overlay1)
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "stacked".into())
                .expect("lookup stacked in layer 1");
            let overlay2_root_node =
                OverlayNode::from_fs_node(&overlay2.root().node).expect("overlay2 root").clone();
            let stacked_node = overlay2_root_node.init_fs_node_for_child(
                &overlay2.root().node,
                Some(ActiveEntry {
                    entry: overlay1_entry.entry.clone(),
                    mount: overlay1_entry.mount.to_passive(),
                }),
                None,
            );
            let stacked_dir_entry = DirEntry::new(
                stacked_node.clone(),
                Some(overlay2.root().clone()),
                "stacked".into(),
            );

            // 1. Read-only open spans two `OverlayFileLayer::Lower` layers.
            let stacked_ro = stacked_dir_entry
                .open_anonymous(current_task, OpenFlags::RDONLY)
                .expect("open stacked RO");
            assert!(!stacked_ro.supports_shared_mmap_write_upgrade());
            stacked_ro
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("stacked RO get_memory(READ)");
            assert_eq!(
                stacked_ro.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );

            // 2. An outer `O_RDWR` `OverlayFile` backed by an inner `O_RDWR` `OverlayFile`
            // verifies positive `supports_shared_mmap_write_upgrade()` and `get_memory(WRITE)`
            // delegation across both `OverlayFile` layers without `OverlayFsStateLock` recursion.
            let inner_rw =
                overlay1_entry.open(current_task, OpenFlags::RDWR).expect("open layer 1 RW");
            let stacked_overlay_node =
                OverlayNode::from_fs_node(&stacked_node).expect("stacked OverlayNode").clone();
            let stacked_rw_two_layer = FileObject::new(
                current_task,
                Box::new(OverlayFile::new(
                    stacked_overlay_node,
                    OpenFlags::RDWR,
                    OverlayFileLayer::Lower,
                    inner_rw,
                )),
                NamespaceNode::new_anonymous(stacked_dir_entry.clone()),
                OpenFlags::RDWR,
            )
            .expect("FileObject::new stacked_rw_two_layer");
            assert!(stacked_rw_two_layer.supports_shared_mmap_write_upgrade());
            let rw_two_layer_mem = stacked_rw_two_layer
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("stacked two-layer RW get_memory(READ|WRITE)");
            assert!(rw_two_layer_mem.get_rights().contains(zx::Rights::WRITE));

            // 3. Opening `O_RDWR` on the outer overlay copies up into layer 2's upper tmpfs.
            let stacked_rw = stacked_dir_entry
                .open_anonymous(current_task, OpenFlags::RDWR)
                .expect("open stacked RW");
            assert!(stacked_rw.supports_shared_mmap_write_upgrade());
            let rw_mem = stacked_rw
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("stacked RW get_memory(READ|WRITE)");
            assert!(rw_mem.get_rights().contains(zx::Rights::WRITE));
        })
        .await;
    }

    fn smaps_entry_for_addr(
        current_task: &CurrentTask,
        addr: UserAddress,
    ) -> (String, Vec<String>) {
        let mm = current_task.mm().expect("mm");
        let smaps_file = Anon::new_private_file(
            current_task,
            Box::new(ProcSmapsFile::new(
                Arc::downgrade(&mm),
                TaskContainer::from_task(&current_task.task),
            )),
            OpenFlags::RDONLY,
            "smaps",
        );
        let mut output = VecOutputBuffer::new(64 * 1024);
        smaps_file.read(current_task, &mut output).expect("read smaps");
        let smaps = String::from_utf8(output.into()).expect("utf8 smaps");

        let mut current_perms: Option<String> = None;
        for line in smaps.lines() {
            if let Some((range, rest)) = line.split_once(' ')
                && let Some((start_hex, end_hex)) = range.split_once('-')
                && let (Ok(start), Ok(end)) =
                    (usize::from_str_radix(start_hex, 16), usize::from_str_radix(end_hex, 16))
            {
                if addr.ptr() >= start && addr.ptr() < end {
                    current_perms = rest.split_whitespace().next().map(str::to_owned);
                } else {
                    current_perms = None;
                }
            } else if let Some(perms) = current_perms.as_ref()
                && let Some(flags_str) = line.strip_prefix("VmFlags:")
            {
                let flags = flags_str.split_whitespace().map(str::to_owned).collect();
                return (perms.clone(), flags);
            }
        }
        panic!("mapping at {addr:?} not found in smaps:\n{smaps}");
    }

    struct NonExecutableMemoryOps(Arc<MemoryObject>);
    impl FileOps for NonExecutableMemoryOps {
        fileops_impl_dataless!();
        fileops_impl_seekable!();
        fileops_impl_noop_sync!();

        fn can_map_executable(&self) -> bool {
            false
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.0))
        }
    }

    fn create_page_sized_exec_file(
        current_task: &CurrentTask,
        dir: &NamespaceNode,
        name: &str,
    ) -> NamespaceNode {
        let node = dir
            .create_node(current_task, name.into(), mode!(IFREG, 0o755), DeviceId::NONE)
            .expect("create exec file");
        let rw = node.open(current_task, OpenFlags::RDWR).expect("open RW");
        rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
        node
    }

    fn wrap_lower_overlay_file(
        current_task: &CurrentTask,
        overlay_entry: NamespaceNode,
        backing_file: FileHandle,
    ) -> FileHandle {
        let overlay_node =
            OverlayNode::from_fs_node(&overlay_entry.entry.node).expect("OverlayNode").clone();
        FileObject::new(
            current_task,
            Box::new(OverlayFile::new(
                overlay_node,
                OpenFlags::RDONLY,
                OverlayFileLayer::Lower,
                backing_file,
            )),
            overlay_entry,
            OpenFlags::RDONLY,
        )
        .expect("FileObject::new OverlayFile")
    }

    fn setup_overlay_with_backing_mount(
        current_task: &CurrentTask,
        name: &str,
        backing_flags: MountpointFlags,
    ) -> (Arc<Mount>, NamespaceNode, FileHandle, FileSystemHandle) {
        let (lower_root, overlay_root, overlay_fs) = mount_tmpfs_overlay(current_task);
        let lower_node = create_page_sized_exec_file(current_task, &lower_root, name);
        let overlay_entry = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), name.into())
            .expect("lookup overlay entry");
        let backing_root =
            Namespace::new_with_flags(lower_node.entry.node.fs(), backing_flags).root();
        let backing_mount = Arc::clone(backing_root.mount.as_ref().expect("backing mount"));
        let lower_file = backing_root
            .lookup_child(current_task, &mut LookupContext::default(), name.into())
            .expect("lookup lower on backing_mount")
            .open(current_task, OpenFlags::RDONLY)
            .expect("open lower on backing_mount");
        let overlay_file = wrap_lower_overlay_file(current_task, overlay_entry.clone(), lower_file);
        (backing_mount, overlay_entry, overlay_file, overlay_fs)
    }

    fn assert_read_implies_exec_mmap(
        current_task: &CurrentTask,
        fd: FdNumber,
        expected_perms: &str,
        expect_me: bool,
    ) {
        current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
        let addr = mmap_page(current_task, fd, PROT_READ, MAP_SHARED)
            .expect("READ_IMPLIES_EXEC mmap(PROT_READ)");
        let (perms, vm_flags) = smaps_entry_for_addr(current_task, addr);
        assert_eq!(perms, expected_perms);
        assert_eq!(
            vm_flags.iter().any(|f| f == "me"),
            expect_me,
            "unexpected me flag under READ_IMPLIES_EXEC: {vm_flags:?}"
        );
        unmap_page(current_task, addr);
        current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);
    }

    #[::fuchsia::test]
    async fn test_overlay_file_can_map_executable_dynamic_noexec_mount() {
        spawn_kernel_and_run(async move |current_task| {
            let (backing_mount, _overlay_entry, overlay_file, _overlay_fs) =
                setup_overlay_with_backing_mount(
                    current_task,
                    "exec_file",
                    MountpointFlags::NOEXEC,
                );
            assert!(overlay_file.can_exec());
            assert!(!overlay_file.can_map_executable());

            let overlay_fd =
                current_task.add_file(overlay_file.clone(), FdFlags::empty()).expect("add_file");
            for (flags, expected_perms) in [(MAP_SHARED, "r--s"), (MAP_PRIVATE, "r--p")] {
                let addr = mmap_page(current_task, overlay_fd, PROT_READ, flags)
                    .expect("PROT_READ mmap on overlay over NOEXEC backing");
                let (perms, vm_flags) = smaps_entry_for_addr(current_task, addr);
                assert_eq!(perms, expected_perms);
                assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me: {vm_flags:?}");
                assert_eq!(
                    protect_page(current_task, addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                    error!(EACCES)
                );
                unmap_page(current_task, addr);
            }
            assert_read_implies_exec_mmap(current_task, overlay_fd, "r--s", false);

            // Remounting the backing mount exec restores `can_map_executable()` and `me` live.
            backing_mount.update_flags(MountpointFlags::empty()).expect("update_flags empty");
            assert!(overlay_file.can_map_executable());
            let ro_addr = mmap_page(current_task, overlay_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap after remount exec");
            let active_exec_addr =
                mmap_page(current_task, overlay_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE)
                    .expect("PROT_READ | PROT_EXEC mmap after remount exec");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me after remount exec");
            assert_read_implies_exec_mmap(current_task, overlay_fd, "r-xs", true);

            // Remounting back to `NOEXEC` drops `me` on the non-exec mapping while preserving
            // `me` on the already-active executable mapping.
            backing_mount.update_flags(MountpointFlags::NOEXEC).expect("update_flags NOEXEC");
            assert!(!overlay_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, ro_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me after remount NOEXEC");
            assert_eq!(
                protect_page(current_task, ro_addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                error!(EACCES)
            );
            let (perms, vm_flags) = smaps_entry_for_addr(current_task, active_exec_addr);
            assert_eq!(perms, "r-xp");
            assert!(vm_flags.iter().any(|f| f == "me"), "active exec mapping must preserve me");
            protect_page(current_task, active_exec_addr, ProtectionFlags::READ)
                .expect("mprotect active exec down to PROT_READ");
            protect_page(
                current_task,
                active_exec_addr,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect active exec back to PROT_READ | PROT_EXEC");
            unmap_page(current_task, active_exec_addr);
            unmap_page(current_task, ro_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_file_can_map_executable_copy_up_promotion() {
        spawn_kernel_and_run(async move |current_task| {
            let (_backing_mount, overlay_entry, overlay_file, _overlay_fs) =
                setup_overlay_with_backing_mount(
                    current_task,
                    "copy_up_exec",
                    MountpointFlags::NOEXEC,
                );
            assert!(!overlay_file.can_map_executable());

            let overlay_fd =
                current_task.add_file(overlay_file.clone(), FdFlags::empty()).expect("add_file");
            let pre_addr = mmap_page(current_task, overlay_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap before copy-up");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, pre_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"), "expected no me before promotion");
            assert_eq!(
                protect_page(current_task, pre_addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                error!(EACCES)
            );
            unmap_page(current_task, pre_addr);
            assert_read_implies_exec_mmap(current_task, overlay_fd, "r--s", false);

            // Promoting `OverlayFile` from `Lower(noexec)` to `Upper(exec)` swaps `self.file`
            // under `OverlayFsStateLock` and flips `can_map_executable()` to `true` for subsequent
            // mappings of the promoted upper VMO.
            overlay_entry
                .entry
                .node
                .chmod(current_task, &overlay_entry.mount, mode!(IFREG, 0o700))
                .expect("copy-up chmod");
            overlay_file
                .read_at(current_task, 0, &mut VecOutputBuffer::new(16))
                .expect("read_at promotes OverlayFile from Lower to Upper");
            assert!(overlay_file.can_map_executable());
            let post_addr = mmap_page(current_task, overlay_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap after copy-up promotion");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, post_addr);
            assert!(vm_flags.iter().any(|f| f == "me"), "expected me after Lower->Upper promotion");
            protect_page(current_task, post_addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("mprotect(PROT_EXEC) after Lower->Upper promotion");
            unmap_page(current_task, post_addr);
            assert_read_implies_exec_mmap(current_task, overlay_fd, "r-xs", true);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_file_can_map_executable_non_exec_backing_ops() {
        spawn_kernel_and_run(async move |current_task| {
            let (lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);
            lower_root
                .create_node(
                    current_task,
                    "non_exec_ops_file".into(),
                    mode!(IFREG, 0o755),
                    DeviceId::NONE,
                )
                .expect("create non_exec_ops_file");
            let overlay_entry = overlay_root
                .lookup_child(
                    current_task,
                    &mut LookupContext::default(),
                    "non_exec_ops_file".into(),
                )
                .expect("lookup non_exec_ops_file");
            let non_exec_vmo = zx::Vmo::create(*PAGE_SIZE)
                .expect("create vmo")
                .replace_as_executable(&VMEX_RESOURCE)
                .expect("replace_as_executable");
            let non_exec_ops_backing = Anon::new_private_file(
                current_task,
                Box::new(NonExecutableMemoryOps(Arc::new(MemoryObject::from(non_exec_vmo)))),
                OpenFlags::RDONLY,
                "non_exec_ops",
            );
            assert!(non_exec_ops_backing.can_exec());
            assert!(!non_exec_ops_backing.ops().can_map_executable());

            let over_non_exec_ops =
                wrap_lower_overlay_file(current_task, overlay_entry, non_exec_ops_backing);
            assert!(!over_non_exec_ops.can_map_executable());
            let non_exec_ops_fd =
                current_task.add_file(over_non_exec_ops, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_exec_ops_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            assert_read_implies_exec_mmap(current_task, non_exec_ops_fd, "r--s", false);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_stacked_overlay_file_can_map_executable_lock_free() {
        spawn_kernel_and_run(async move |current_task| {
            let base_fs = TmpFs::new_fs(current_task.kernel());
            let base_root =
                Namespace::new_with_flags(base_fs.clone(), MountpointFlags::NOEXEC).root();
            let base_mount = Arc::clone(base_root.mount.as_ref().expect("base mount"));
            let base_entry = create_page_sized_exec_file(current_task, &base_root, "stacked_exec");
            let base_noexec =
                base_entry.open(current_task, OpenFlags::RDONLY).expect("open base RO");

            let overlay1 = OverlayStack::wrap_fs_in_writable_layer(current_task, base_fs)
                .expect("wrap layer 1");
            let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1.clone())
                .expect("wrap layer 2");
            let overlay1_entry = Namespace::new(overlay1)
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "stacked_exec".into())
                .expect("lookup stacked_exec in layer 1");
            let inner_overlay_file =
                wrap_lower_overlay_file(current_task, overlay1_entry.clone(), base_noexec);

            let overlay2_root_node =
                OverlayNode::from_fs_node(&overlay2.root().node).expect("overlay2 root").clone();
            let stacked_node = overlay2_root_node.init_fs_node_for_child(
                &overlay2.root().node,
                Some(ActiveEntry {
                    entry: overlay1_entry.entry.clone(),
                    mount: overlay1_entry.mount.to_passive(),
                }),
                None,
            );
            let stacked_dir_entry =
                DirEntry::new(stacked_node, Some(overlay2.root().clone()), "stacked_exec".into());
            let overlay2_ns = Namespace::new(overlay2);
            let outer_overlay_file = wrap_lower_overlay_file(
                current_task,
                NamespaceNode { mount: overlay2_ns.root().mount, entry: stacked_dir_entry },
                inner_overlay_file,
            );
            assert!(!outer_overlay_file.can_map_executable());

            let outer_fd =
                current_task.add_file(outer_overlay_file.clone(), FdFlags::empty()).expect("add");
            let stacked_addr = mmap_page(current_task, outer_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ mmap on 2-layer stacked overlay");
            let (_, vm_flags) = smaps_entry_for_addr(current_task, stacked_addr);
            assert!(!vm_flags.iter().any(|f| f == "me"));

            base_mount.update_flags(MountpointFlags::empty()).expect("update_flags empty");
            assert!(outer_overlay_file.can_map_executable());
            let (_, vm_flags) = smaps_entry_for_addr(current_task, stacked_addr);
            assert!(vm_flags.iter().any(|f| f == "me"));
            unmap_page(current_task, stacked_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_mount_noexec_vs_lowerdir_noexec() {
        spawn_kernel_and_run(async move |current_task| {
            // Opening through an exec-capable overlay over an `MS_NOEXEC` lowerdir uses
            // `open_anonymous()` and remains executable, whereas an `MS_NOEXEC` overlay mount
            // itself reports `can_map_executable() == false`.
            let noexec_lower_fs = TmpFs::new_fs(current_task.kernel());
            let noexec_lower_root =
                Namespace::new_with_flags(noexec_lower_fs.clone(), MountpointFlags::NOEXEC).root();
            create_page_sized_exec_file(current_task, &noexec_lower_root, "compat");

            let upper_fs = TmpFs::new_fs(current_task.kernel());
            let upper_dir = upper_fs
                .root()
                .create_dir_for_testing(current_task, "upper".into())
                .expect("mkdir upper");
            let work_dir = upper_fs
                .root()
                .create_dir_for_testing(current_task, "work".into())
                .expect("mkdir work");
            let compat_overlay_fs = OverlayStack::build_fs(
                current_task.kernel(),
                ActiveEntry {
                    entry: noexec_lower_fs.root().clone(),
                    mount: noexec_lower_root.mount.to_passive(),
                },
                ActiveEntry { entry: upper_dir, mount: MountInfo::detached() },
                || Ok(ActiveEntry { entry: work_dir, mount: MountInfo::detached() }),
                Credentials::root(),
                Default::default(),
            )
            .expect("build compat overlay");

            let exec_overlay_file = Namespace::new(compat_overlay_fs.clone())
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "compat".into())
                .expect("lookup compat on exec overlay")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open compat on exec overlay");
            assert!(exec_overlay_file.can_map_executable());

            let noexec_overlay_file =
                Namespace::new_with_flags(compat_overlay_fs, MountpointFlags::NOEXEC)
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "compat".into())
                    .expect("lookup compat on noexec overlay")
                    .open(current_task, OpenFlags::RDONLY)
                    .expect("open compat on noexec overlay");
            assert!(!noexec_overlay_file.can_map_executable());
        })
        .await;
    }

    fn upper_node(node: &FsNodeHandle) -> FsNodeHandle {
        OverlayNode::from_fs_node(node)
            .expect("overlay")
            .upper
            .get()
            .expect("upper")
            .entry()
            .node
            .clone()
    }

    #[::fuchsia::test]
    async fn test_overlay_upper_read_updates_upper_atime_directly() {
        spawn_kernel_and_run(async move |current_task| {
            let (_lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);

            let file_entry = overlay_root
                .create_node(current_task, "upper_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create upper_file");
            let overlay_node = &file_entry.entry.node;
            let upper = upper_node(overlay_node);

            let file = file_entry.open(current_task, OpenFlags::RDWR).expect("open upper_file");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");

            const OLD_ATIME: i64 = 1_000_000_000;
            const OLD_MTIME: i64 = 2_000_000_000;
            let old_atime = zx::Instant::from_nanos(OLD_ATIME);
            set_atime_mtime(current_task, &file_entry, OLD_ATIME, OLD_MTIME);
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(!upper.info().pending_time_access_update);

            // Reading updates `upper` directly while keeping `pending_time_access_update`
            // clear on the outer node.
            file.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            let read_atime = upper.info().time_access;
            assert!(read_atime > old_atime);
            assert!(upper.info().pending_time_access_update);
            assert!(!overlay_node.info().pending_time_access_update);

            // `AT_STATX_DONT_SYNC` observes the read-updated `atime` from `upper` without
            // copying `upper`'s pending flag onto the outer node.
            {
                let dont_sync = overlay_node
                    .fetch_and_refresh_info_with_flags(current_task, StatxFlags::AT_STATX_DONT_SYNC)
                    .expect("dont_sync refresh");
                assert_eq!(dont_sync.time_access, read_atime);
                assert!(!dont_sync.pending_time_access_update);
            }
            assert!(upper.info().pending_time_access_update);

            // `fallocate()` preserves the read-updated `atime` on both layers and keeps the outer
            // pending flag clear.
            file.fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 4096)
                .expect("fallocate");
            assert_eq!(overlay_node.info().time_access, read_atime);
            assert!(!overlay_node.info().pending_time_access_update);
            assert_eq!(upper.info().time_access, read_atime);
            assert!(upper.info().pending_time_access_update);

            // Syncing refresh preserves `read_atime` and keeps the outer pending flag clear.
            {
                let synced = overlay_node.fetch_and_refresh_info(current_task).expect("sync");
                assert_eq!(synced.time_access, read_atime);
                assert!(!synced.pending_time_access_update);
            }

            // Explicit `utimensat` clears `upper`'s pending flag and persists across refresh.
            let explicit_atime = zx::Instant::from_nanos(3_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Time(explicit_atime),
                    TimeUpdateType::Omit,
                )
                .expect("set explicit atime");
            assert!(!upper.info().pending_time_access_update);
            assert!(!overlay_node.info().pending_time_access_update);
            assert_eq!(
                overlay_node.fetch_and_refresh_info(current_task).expect("refresh").time_access,
                explicit_atime
            );

            // Close the writable handle before remounting `upper_fs` read-only (open writers keep
            // `upper_fs` busy), then verify that reading through the writable overlay mount skips
            // forwarding `atime` updates so `upper` neither mutates `atime` nor queues
            // `pending_time_access_update`.
            drop(file);
            current_task.trigger_delayed_releaser();
            let ro_file =
                file_entry.open(current_task, OpenFlags::RDONLY).expect("open upper_file RO");
            upper
                .fs()
                .reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default())
                .expect("remount upper_fs read-only");
            ro_file
                .read_at(current_task, 0, &mut VecOutputBuffer::new(16))
                .expect("read after upper_fs ro remount");
            assert_eq!(upper.info().time_access, explicit_atime);
            assert!(!upper.info().pending_time_access_update);
            assert!(!overlay_node.info().pending_time_access_update);
            assert_eq!(
                overlay_node.fetch_and_refresh_info(current_task).expect("refresh").time_access,
                explicit_atime
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_upper_mount_flags_noatime_and_rdonly_bind() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let lower_fs = TmpFs::new_fs(kernel);
            let upper_fs = TmpFs::new_fs(kernel);

            // Mount `upper_fs` with `MountpointFlags::NOATIME` and populate `upperdir/file`.
            let upper_noatime_ns =
                Namespace::new_with_flags(upper_fs.clone(), MountpointFlags::NOATIME);
            let upper_noatime_root = upper_noatime_ns.root();
            let upperdir = upper_noatime_root
                .create_node(current_task, "upper".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create upperdir");
            let workdir = upper_noatime_root
                .create_node(current_task, "work".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create workdir");
            let upper_file = upperdir
                .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create upper file");
            let handle = upper_file.open(current_task, OpenFlags::RDWR).expect("open upper file");
            handle.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");
            drop(handle);

            const OLD_ATIME: i64 = 1_000_000_000;
            const OLD_MTIME: i64 = 2_000_000_000;
            let old_atime = zx::Instant::from_nanos(OLD_ATIME);
            set_atime_mtime(current_task, &upper_file, OLD_ATIME, OLD_MTIME);

            // 1. Mounting `upperdir` with `MountpointFlags::NOATIME` does not suppress `atime`
            //    updates when reading through a writable overlay mount.
            assert!(upperdir.mount.flags().contains(MountFlags::NOATIME));
            assert!(!upperdir.mount.flags().contains(MountFlags::RDONLY));
            let noatime_overlay_fs = OverlayStack::build_fs(
                kernel,
                ActiveEntry { entry: lower_fs.root().clone(), mount: MountInfo::detached() },
                ActiveEntry { entry: upperdir.entry.clone(), mount: upperdir.mount.to_passive() },
                || {
                    Ok(ActiveEntry {
                        entry: workdir.entry.clone(),
                        mount: workdir.mount.to_passive(),
                    })
                },
                Arc::clone(&current_task.current_creds()),
                FileSystemOptions::default(),
            )
            .expect("build overlay over noatime upper");
            let noatime_overlay_root = Namespace::new(noatime_overlay_fs).root();
            let overlay_file = noatime_overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup overlay file");
            let f = overlay_file.open(current_task, OpenFlags::RDONLY).expect("open overlay file");
            f.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            assert!(
                upper_file.entry.node.info().time_access > old_atime,
                "upper NOATIME mount flag must not suppress overlay atime updates"
            );
            assert!(upper_file.entry.node.info().pending_time_access_update);
            assert!(!overlay_file.entry.node.info().pending_time_access_update);

            // 2. Mounting `upperdir` on a read-only bind mount (`MountpointFlags::RDONLY`) over a
            //    still-writable `upper_fs` superblock skips `atime` forwarding.
            set_atime_mtime(current_task, &upper_file, OLD_ATIME, OLD_MTIME);
            assert!(!upper_file.entry.node.info().pending_time_access_update);
            assert!(
                !upper_fs.options.flags.load(Ordering::Acquire).contains(FileSystemFlags::RDONLY)
            );
            let upper_ro_ns = Namespace::new_with_flags(upper_fs.clone(), MountpointFlags::RDONLY);
            let upper_ro_root = upper_ro_ns.root();
            let upperdir_ro = upper_ro_root
                .lookup_child(current_task, &mut LookupContext::default(), "upper".into())
                .expect("lookup ro upperdir");
            let workdir_ro = upper_ro_root
                .lookup_child(current_task, &mut LookupContext::default(), "work".into())
                .expect("lookup ro workdir");
            assert!(upperdir_ro.mount.flags().contains(MountFlags::RDONLY));
            let ro_bind_overlay_fs = OverlayStack::build_fs(
                kernel,
                ActiveEntry { entry: lower_fs.root().clone(), mount: MountInfo::detached() },
                ActiveEntry {
                    entry: upperdir_ro.entry.clone(),
                    mount: upperdir_ro.mount.to_passive(),
                },
                || {
                    Ok(ActiveEntry {
                        entry: workdir_ro.entry.clone(),
                        mount: workdir_ro.mount.to_passive(),
                    })
                },
                Arc::clone(&current_task.current_creds()),
                FileSystemOptions::default(),
            )
            .expect("build overlay over rdonly-bind upper");
            let ro_bind_overlay_root = Namespace::new(ro_bind_overlay_fs).root();
            let ro_overlay_file = ro_bind_overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup ro overlay file");
            let ro_f =
                ro_overlay_file.open(current_task, OpenFlags::RDONLY).expect("open ro overlay");
            ro_f.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            assert_eq!(
                upper_file.entry.node.info().time_access,
                old_atime,
                "read-only upper bind mount must suppress atime forwarding"
            );
            assert!(!upper_file.entry.node.info().pending_time_access_update);
            assert!(!ro_overlay_file.entry.node.info().pending_time_access_update);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_lower_read_leaves_atime_unchanged_until_upper() {
        spawn_kernel_and_run(async move |current_task| {
            let (lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);
            const OLD_ATIME: i64 = 1_000_000_000;
            const OLD_MTIME: i64 = 2_000_000_000;
            let old_atime = zx::Instant::from_nanos(OLD_ATIME);

            let lower_chmod_ref = lower_root
                .create_node(
                    current_task,
                    "lower_chmod".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("create lower_chmod");
            let h = lower_chmod_ref.open(current_task, OpenFlags::RDWR).expect("open lower");
            h.write(current_task, &mut VecInputBuffer::new(b"payload")).expect("write");
            drop(h);
            set_atime_mtime(current_task, &lower_chmod_ref, OLD_ATIME, OLD_MTIME);

            // Reading a lower-only file leaves `atime` unchanged across `AT_STATX_DONT_SYNC`,
            // syncing refresh, and `chmod()` copy-up (without copying up on read). Reading again
            // through the same already-open `O_RDONLY` handle after copy-up updates `upper`.
            let overlay_chmod = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "lower_chmod".into())
                .expect("lookup overlay lower_chmod");
            let read_handle =
                overlay_chmod.open(current_task, OpenFlags::RDONLY).expect("open lower_chmod");
            read_handle.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            assert_eq!(overlay_chmod.entry.node.info().time_access, old_atime);
            assert!(!overlay_chmod.entry.node.info().pending_time_access_update);
            assert_eq!(lower_chmod_ref.entry.node.info().time_access, old_atime);
            assert!(
                OverlayNode::from_fs_node(&overlay_chmod.entry.node)
                    .expect("overlay")
                    .upper
                    .get()
                    .is_none()
            );
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info_with_flags(current_task, StatxFlags::AT_STATX_DONT_SYNC)
                    .expect("dont_sync")
                    .time_access,
                old_atime
            );
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("sync")
                    .time_access,
                old_atime
            );
            overlay_chmod
                .entry
                .node
                .chmod(current_task, &overlay_chmod.mount, mode!(IFREG, 0o600))
                .expect("copy-up via chmod");
            let upper_chmod = upper_node(&overlay_chmod.entry.node);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh after chmod")
                    .time_access,
                old_atime
            );
            assert_eq!(upper_chmod.info().time_access, old_atime);
            assert!(!upper_chmod.info().pending_time_access_update);

            // Re-reading through the already-open `O_RDONLY` handle after copy-up now advances
            // `upper`'s `atime`.
            read_handle
                .read_at(current_task, 0, &mut VecOutputBuffer::new(16))
                .expect("read after copy-up");
            let post_copyup_atime = upper_chmod.info().time_access;
            assert!(post_copyup_atime > old_atime);
            assert!(upper_chmod.info().pending_time_access_update);
            assert!(!overlay_chmod.entry.node.info().pending_time_access_update);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh after post-copy-up read")
                    .time_access,
                post_copyup_atime
            );
            assert_eq!(lower_chmod_ref.entry.node.info().time_access, old_atime);
            drop(read_handle);

            // Lower-only directory `update_atime()` also leaves `atime` unchanged without copying
            // up.
            let lower_dir = lower_root
                .create_node(current_task, "lower_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create lower_dir");
            set_atime_mtime(current_task, &lower_dir, OLD_ATIME, OLD_MTIME);
            let overlay_dir = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "lower_dir".into())
                .expect("lookup overlay lower_dir");
            overlay_dir.update_atime();
            assert_eq!(overlay_dir.entry.node.info().time_access, old_atime);
            assert!(!overlay_dir.entry.node.info().pending_time_access_update);
            assert_eq!(lower_dir.entry.node.info().time_access, old_atime);
            assert!(
                OverlayNode::from_fs_node(&overlay_dir.entry.node)
                    .expect("overlay")
                    .upper
                    .get()
                    .is_none()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_concurrent_dir_handles_atime() {
        spawn_kernel_and_run(async move |current_task| {
            let (_lower_root, overlay_root, _overlay_fs) = mount_tmpfs_overlay(current_task);

            let dir_initial = overlay_root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            let _child = dir_initial
                .create_node(current_task, "child".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create child");
            let upper_dir = upper_node(&dir_initial.entry.node);

            let old_atime = zx::Instant::from_nanos(1_000_000_000);
            dir_initial
                .entry
                .node
                .update_atime_mtime(
                    current_task,
                    &dir_initial.mount,
                    TimeUpdateType::Time(old_atime),
                    TimeUpdateType::Omit,
                )
                .expect("set old dir atime");
            drop(dir_initial);
            current_task.trigger_delayed_releaser();

            // Open two concurrent distinct outer directory nodes sharing `upper_dir` (e.g.
            // bypassing `DirEntry` deduplication via `OverlayNodeOps::lookup` under
            // `CacheMode::Uncached`).
            let dir1 = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
                .expect("lookup dir1");
            let dir2_node = overlay_root
                .entry
                .node
                .ops()
                .lookup(&overlay_root.entry, current_task, "dir".into())
                .expect("lookup dir2_node");
            assert!(!Arc::ptr_eq(&dir1.entry.node, &dir2_node));

            // Updating `atime` via `dir1` writes directly to `upper_dir`.
            dir1.update_atime();
            let dir_read_atime = upper_dir.info().time_access;
            assert!(dir_read_atime > old_atime);
            assert!(upper_dir.info().pending_time_access_update);
            assert!(!dir1.entry.node.info().pending_time_access_update);

            // A transient lookup/traversal through `/dir/child` (creating and forgetting a third
            // distinct outer directory node) must not drop `upper_dir`'s pending `atime`.
            {
                let transient_dir = overlay_root
                    .entry
                    .node
                    .ops()
                    .lookup(&overlay_root.entry, current_task, "dir".into())
                    .expect("lookup transient dir");
                assert!(!Arc::ptr_eq(&dir1.entry.node, &transient_dir));
                let transient_dir_entry = DirEntry::new_unrooted(transient_dir);
                let _transient_child = transient_dir_entry
                    .node
                    .ops()
                    .lookup(&transient_dir_entry, current_task, "child".into())
                    .expect("lookup transient child");
            }
            current_task.trigger_delayed_releaser();
            assert_eq!(upper_dir.info().time_access, dir_read_atime);
            assert!(upper_dir.info().pending_time_access_update);

            // An explicit `atime` update on `dir2_node` clears `upper_dir`'s pending flag, and
            // later refreshing or forgetting `dir1` must not clobber `dir2_node`'s explicit
            // `atime`.
            let explicit_atime = zx::Instant::from_nanos(4_000_000_000);
            dir2_node
                .update_atime_mtime(
                    current_task,
                    &overlay_root.mount,
                    TimeUpdateType::Time(explicit_atime),
                    TimeUpdateType::Omit,
                )
                .expect("set explicit dir2 atime");
            assert_eq!(upper_dir.info().time_access, explicit_atime);
            assert!(!upper_dir.info().pending_time_access_update);

            assert_eq!(
                dir1.entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh dir1")
                    .time_access,
                explicit_atime
            );
            drop(dir1);
            current_task.trigger_delayed_releaser();
            assert_eq!(upper_dir.info().time_access, explicit_atime);
            assert!(!upper_dir.info().pending_time_access_update);
            assert_eq!(
                dir2_node.fetch_and_refresh_info(current_task).expect("refresh dir2").time_access,
                explicit_atime
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_fxfs_lower_pending_atime_not_copied_on_copy_up() {
        let (fixture, remote, _commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            let overlay_root = Namespace::new(overlay.clone()).root();
            let lower_dir = current_task
                .fs()
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
                .expect("lookup /lower");

            // Create lower `TmpFs` files whose `pending_time_access_update` is already `true`
            // (e.g. from being read before overlay lookup), with explicit past timestamps.
            const LOWER_ATIME: i64 = 6_000_000_000;
            const LOWER_MTIME: i64 = 7_000_000_000;
            let lower_atime = zx::Instant::from_nanos(LOWER_ATIME);
            let lower_mtime = zx::Instant::from_nanos(LOWER_MTIME);
            for name in ["pending_chmod", "pending_utimens"] {
                let lower = lower_dir
                    .create_node(current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create lower");
                set_atime_mtime(current_task, &lower, LOWER_ATIME, LOWER_MTIME);
                lower.entry.node.update_info(|info| {
                    info.pending_time_access_update = true;
                });
                assert!(lower.entry.node.info().pending_time_access_update);
            }

            // Copy-up without reading through the overlay must not propagate `lower`'s
            // `pending_time_access_update` onto Fxfs and overwrite `lower_atime`.
            let overlay_chmod = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "pending_chmod".into())
                .expect("lookup pending_chmod");
            assert!(!overlay_chmod.entry.node.info().pending_time_access_update);
            overlay_chmod
                .entry
                .node
                .chmod(current_task, &overlay_chmod.mount, mode!(IFREG, 0o600))
                .expect("copy-up chmod");
            {
                assert!(!upper_node(&overlay_chmod.entry.node).info().pending_time_access_update);
                let info = overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh pending_chmod");
                assert_eq!(info.time_access, lower_atime);
                assert_eq!(info.time_modify, lower_mtime);
                assert!(!info.pending_time_access_update);
            }

            let overlay_utimens = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "pending_utimens".into())
                .expect("lookup pending_utimens");
            assert!(!overlay_utimens.entry.node.info().pending_time_access_update);
            let new_mtime = zx::Instant::from_nanos(8_000_000_000);
            overlay_utimens
                .entry
                .node
                .update_atime_mtime(
                    current_task,
                    &overlay_utimens.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(new_mtime),
                )
                .expect("copy-up utimens");
            {
                assert!(!upper_node(&overlay_utimens.entry.node).info().pending_time_access_update);
                let info = overlay_utimens
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh pending_utimens");
                assert_eq!(info.time_access, lower_atime);
                assert_eq!(info.time_modify, new_mtime);
                assert!(!info.pending_time_access_update);
            }
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_overlay_fxfs_pending_atime() {
        let (fixture, remote, _commits, _hooks) = new_fxfs().await;
        let (server2, client2) = zx::Channel::create();
        fixture.root().clone(server2.into()).expect("clone fxfs root");
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            assert_eq!(overlay.timestamp_policy(), TimestampPolicy::FilesystemManaged);
            let overlay_root = Namespace::new(overlay.clone()).root();

            // 1. Reading updates `upper`'s pending `atime` directly; dirtying `upper` with an
            // `mtime`-only update keeps `upper.pending_time_access_update` set, and syncing
            // `fetch_and_refresh_info()` flushes `PENDING_ACCESS_TIME_UPDATE` to Fxfs.
            let file_entry = overlay_root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create file");
            let overlay_node = &file_entry.entry.node;
            let upper = upper_node(overlay_node);
            let file = file_entry.open(current_task, OpenFlags::RDWR).expect("open file");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");

            let explicit_atime = zx::Instant::from_nanos(4_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Time(explicit_atime),
                    TimeUpdateType::Omit,
                )
                .expect("set explicit atime");

            file.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(upper.info().pending_time_access_update);

            let mtime_only = zx::Instant::from_nanos(5_000_000_000);
            overlay_node
                .update_atime_mtime(
                    current_task,
                    &file_entry.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(mtime_only),
                )
                .expect("mtime-only update to dirty upper");
            assert!(!overlay_node.info().pending_time_access_update);
            assert!(upper.info().pending_time_access_update);
            {
                let info = overlay_node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh flushes pending atime");
                assert!(info.time_access > explicit_atime);
                assert_eq!(info.time_modify, mtime_only);
                assert!(!info.pending_time_access_update);
            }
            assert!(!upper.info().pending_time_access_update);

            // 2. Forgetting an upper-backed overlay node after `read_at()` (without an intervening
            // `stat()`) drops `upper`'s `RemoteNode`, flushing `PENDING_ACCESS_TIME_UPDATE` to Fxfs.
            let forget_past_atime = zx::Instant::from_nanos(9_000_000_000);
            {
                let forget_entry = overlay_root
                    .create_node(
                        current_task,
                        "forget_file".into(),
                        mode!(IFREG, 0o666),
                        DeviceId::NONE,
                    )
                    .expect("create forget_file");
                let forget_handle =
                    forget_entry.open(current_task, OpenFlags::RDWR).expect("open forget_file");
                forget_handle
                    .write(current_task, &mut VecInputBuffer::new(b"x"))
                    .expect("write forget_file");
                forget_entry
                    .entry
                    .node
                    .update_atime_mtime(
                        current_task,
                        &forget_entry.mount,
                        TimeUpdateType::Time(forget_past_atime),
                        TimeUpdateType::Omit,
                    )
                    .expect("set past atime on forget_file");
                assert_eq!(
                    forget_entry
                        .entry
                        .node
                        .fetch_and_refresh_info(current_task)
                        .expect("refresh forget_file")
                        .time_access,
                    forget_past_atime
                );
                let forget_upper = upper_node(&forget_entry.entry.node);
                assert!(!forget_upper.info().pending_time_access_update);
                forget_handle
                    .read_at(current_task, 0, &mut VecOutputBuffer::new(16))
                    .expect("read forget_file");
                assert!(!forget_entry.entry.node.info().pending_time_access_update);
                assert!(forget_upper.info().pending_time_access_update);
            }
            // First pass forgets the overlay node (dropping the upper entry); second pass forgets
            // the upper `RemoteNode` (flushing `PENDING_ACCESS_TIME_UPDATE` to Fxfs).
            current_task.trigger_delayed_releaser();
            current_task.trigger_delayed_releaser();

            // 3. Reading a lower-only file leaves `atime` unchanged across `chmod()` copy-up;
            // reading again through the same already-open `O_RDONLY` handle after copy-up updates
            // `upper` and persists across eviction on Fxfs.
            let lower_dir = current_task
                .fs()
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
                .expect("lookup /lower");
            const LOWER_PAST_ATIME: i64 = 3_000_000_000;
            let lower_past_atime = zx::Instant::from_nanos(LOWER_PAST_ATIME);
            let lower_entry = lower_dir
                .create_node(
                    current_task,
                    "lower_read_copyup".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("create lower_read_copyup");
            let lower_h = lower_entry.open(current_task, OpenFlags::RDWR).expect("open lower");
            lower_h.write(current_task, &mut VecInputBuffer::new(b"lower_data")).expect("write");
            drop(lower_h);
            set_atime_mtime(current_task, &lower_entry, LOWER_PAST_ATIME, LOWER_PAST_ATIME);

            {
                let copyup_entry = overlay_root
                    .lookup_child(
                        current_task,
                        &mut LookupContext::default(),
                        "lower_read_copyup".into(),
                    )
                    .expect("lookup lower_read_copyup");
                let ro = copyup_entry.open(current_task, OpenFlags::RDONLY).expect("open ro");
                ro.read_at(current_task, 0, &mut VecOutputBuffer::new(16)).expect("read");
                assert_eq!(copyup_entry.entry.node.info().time_access, lower_past_atime);
                copyup_entry
                    .entry
                    .node
                    .chmod(current_task, &copyup_entry.mount, mode!(IFREG, 0o600))
                    .expect("copy-up chmod");
                assert_eq!(
                    copyup_entry
                        .entry
                        .node
                        .fetch_and_refresh_info(current_task)
                        .expect("refresh after chmod")
                        .time_access,
                    lower_past_atime
                );
                let copyup_upper = upper_node(&copyup_entry.entry.node);
                assert!(!copyup_upper.info().pending_time_access_update);

                // Re-reading through the same already-open `O_RDONLY` handle after copy-up marks
                // `upper` pending; dropping and forgetting flushes `PENDING_ACCESS_TIME_UPDATE` to
                // Fxfs.
                ro.read_at(current_task, 0, &mut VecOutputBuffer::new(16))
                    .expect("read after copy-up");
                assert!(!copyup_entry.entry.node.info().pending_time_access_update);
                assert!(copyup_upper.info().pending_time_access_update);
            }
            current_task.trigger_delayed_releaser();
            current_task.trigger_delayed_releaser();

            let remote2 = RemoteFs::new_fs(
                current_task.kernel(),
                client2,
                Default::default(),
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("open fresh remote2");
            let remote2_upper = Namespace::new(remote2)
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "upper".into())
                .expect("lookup upper");
            let persisted_forget = remote2_upper
                .lookup_child(current_task, &mut LookupContext::default(), "forget_file".into())
                .expect("lookup forget_file");
            assert!(
                persisted_forget
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh persisted forget_file")
                    .time_access
                    > forget_past_atime
            );
            let persisted_copyup = remote2_upper
                .lookup_child(
                    current_task,
                    &mut LookupContext::default(),
                    "lower_read_copyup".into(),
                )
                .expect("lookup lower_read_copyup");
            assert!(
                persisted_copyup
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh persisted lower_read_copyup")
                    .time_access
                    > lower_past_atime
            );
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_overlay_noop_chown_killpriv_ctime_persists_across_refresh() {
        spawn_kernel_and_run(async move |current_task| {
            let (lower_root, upper_root, overlay_root) =
                new_tmpfs_overlay(current_task, Credentials::root());
            let overlay_file = overlay_root
                .create_node(current_task, "cap_file".into(), mode!(IFREG, 0o755), DeviceId::NONE)
                .expect("create overlay file");
            let upper_file = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "cap_file".into())
                .expect("lookup upper file");
            let overlay_node = &overlay_file.entry.node;
            let upper_node = &upper_file.entry.node;
            let cap_name: &FsStr = XATTR_NAME_CAPS.to_bytes().into();
            let cap_bytes = cap_v2_bytes(CAP_NET_RAW);
            let sentinel_ctime = zx::Instant::from_nanos(1);
            let uid = overlay_node.info().uid;

            let assert_upper_op_updates_ctime =
                |label: &str, op: &dyn Fn() -> Result<(), Errno>| {
                    overlay_node.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                    });
                    upper_node.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                    });

                    op().expect(label);
                    let upper_ctime = upper_node.info().time_status_change;
                    assert_ne!(upper_ctime, sentinel_ctime, "{label}: upper ctime");
                    assert_eq!(
                        overlay_node.info().time_status_change,
                        upper_ctime,
                        "{label}: overlay ctime before refresh"
                    );
                    assert_eq!(
                        overlay_node
                            .fetch_and_refresh_info(current_task)
                            .expect(label)
                            .time_status_change,
                        upper_ctime,
                        "{label}: overlay ctime after refresh"
                    );
                };

            let assert_upper_noop_killpriv_updates_ctime =
                |label: &str, op: &dyn Fn() -> Result<(), Errno>| {
                    assert_upper_op_updates_ctime(
                        &format!("{label}: set security.capability"),
                        &|| {
                            overlay_node.set_xattr(
                                current_task,
                                &overlay_file.mount,
                                cap_name,
                                &cap_bytes,
                                XattrOp::Create,
                            )
                        },
                    );
                    assert_upper_op_updates_ctime(label, op);
                    assert_eq!(
                        overlay_node.get_xattr(current_task, &overlay_file.mount, cap_name, 4096),
                        error!(ENODATA),
                        "{label}"
                    );
                };

            // No-op `set_attributes`, `chown`, `clear_privilege_bits`, and direct `remove_xattr`
            // on an existing upper file (as well as setting `security.capability`) bump `ctime` on
            // both the overlay node (before refresh) and the unmanaged `TmpFs` upper node so
            // `fetch_and_refresh_info()` does not revert `ctime`.
            assert_upper_noop_killpriv_updates_ctime("noop uid set_attributes on overlay", &|| {
                overlay_node.set_attributes(
                    current_task,
                    &overlay_file.mount,
                    FsNodeAttributesUpdate { owner: Some(uid), ..Default::default() },
                )
            });
            assert_upper_noop_killpriv_updates_ctime("noop chown on overlay", &|| {
                overlay_node.chown(current_task, &overlay_file.mount, Some(uid), None)
            });
            assert_upper_noop_killpriv_updates_ctime("direct remove_xattr on overlay", &|| {
                overlay_node.remove_xattr(current_task, &overlay_file.mount, cap_name)
            });
            assert_upper_noop_killpriv_updates_ctime("clear_privilege_bits on overlay", &|| {
                overlay_node.clear_privilege_bits(current_task)
            });

            // Direct `set_xattr` and `remove_xattr` on a user.* attribute also update `ctime` on
            // both `overlay_node` (immediately before refresh) and `upper_node`.
            let user_xattr: &FsStr = "user.overlay_ctime".into();
            assert_upper_op_updates_ctime("overlay set_xattr user.*", &|| {
                overlay_node.set_xattr(
                    current_task,
                    &overlay_file.mount,
                    user_xattr,
                    b"v1",
                    XattrOp::Create,
                )
            });
            assert_upper_op_updates_ctime("overlay remove_xattr user.*", &|| {
                overlay_node.remove_xattr(current_task, &overlay_file.mount, user_xattr)
            });

            // Starting from a `lower_root` file carrying `security.capability` (with no `upper`
            // entry yet), both no-op `chown` and no-op `set_attributes` copy up the file, strip
            // `security.capability` from upper while leaving lower intact, and persist the updated
            // `ctime` across `fetch_and_refresh_info()`.
            let lower_cases: [(
                &str,
                fn(&FsNode, &CurrentTask, &MountInfo, uid_t) -> Result<(), Errno>,
            ); 2] = [
                ("lower_cap_file_chown", |node, task, mount, owner_uid| {
                    node.chown(task, mount, Some(owner_uid), None)
                }),
                ("lower_cap_file_set_attrs", |node, task, mount, owner_uid| {
                    node.set_attributes(
                        task,
                        mount,
                        FsNodeAttributesUpdate { owner: Some(owner_uid), ..Default::default() },
                    )
                }),
            ];
            for (name, op) in lower_cases {
                let lower_file = lower_root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o755), DeviceId::NONE)
                    .expect(name);
                lower_file
                    .entry
                    .node
                    .set_xattr(
                        current_task,
                        &lower_file.mount,
                        cap_name,
                        &cap_bytes,
                        XattrOp::Create,
                    )
                    .expect(name);
                assert_eq!(
                    upper_root
                        .lookup_child(current_task, &mut LookupContext::default(), name.into())
                        .err(),
                    Some(errno!(ENOENT)),
                    "{name}: should start without upper entry"
                );

                let lower_overlay_file = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect(name);
                let lower_overlay_node = &lower_overlay_file.entry.node;
                let owner_uid = lower_overlay_node.info().uid;
                lower_file.entry.node.update_info(|info| {
                    info.time_status_change = sentinel_ctime;
                });
                lower_overlay_node.update_info(|info| {
                    info.time_status_change = sentinel_ctime;
                });

                op(lower_overlay_node, current_task, &lower_overlay_file.mount, owner_uid)
                    .expect(name);

                let copied_upper = upper_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect(name);
                assert_eq!(
                    lower_overlay_node.get_xattr(
                        current_task,
                        &lower_overlay_file.mount,
                        cap_name,
                        4096,
                    ),
                    error!(ENODATA),
                    "{name}"
                );
                assert_eq!(
                    lower_file.entry.node.get_xattr(
                        current_task,
                        &lower_file.mount,
                        cap_name,
                        4096,
                    ),
                    Ok(ValueOrSize::Value(cap_bytes.clone().into())),
                    "{name}: lower xattr should remain intact"
                );
                let copied_upper_ctime = copied_upper.entry.node.info().time_status_change;
                assert_ne!(copied_upper_ctime, sentinel_ctime, "{name}");
                assert_eq!(
                    lower_overlay_node.info().time_status_change,
                    copied_upper_ctime,
                    "{name}: overlay ctime before refresh"
                );
                let refreshed =
                    lower_overlay_node.fetch_and_refresh_info(current_task).expect(name);
                assert_eq!(refreshed.time_status_change, copied_upper_ctime, "{name}");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlay_fxfs_xattr_and_killpriv_ctime() {
        let (fixture, remote, _commits, _hooks) = new_fxfs().await;
        spawn_kernel_and_run(async move |current_task| {
            let overlay = new_overlay(current_task, remote);
            assert_eq!(overlay.timestamp_policy(), TimestampPolicy::FilesystemManaged);
            let overlay_root = Namespace::new(overlay.clone()).root();

            let file_entry = overlay_root
                .create_node(current_task, "fxfs_xattr".into(), mode!(IFREG, 0o755), DeviceId::NONE)
                .expect("create fxfs_xattr");
            let overlay_node = &file_entry.entry.node;
            let upper = upper_node(overlay_node);
            let uid = overlay_node.info().uid;
            let cap_name: &FsStr = XATTR_NAME_CAPS.to_bytes().into();
            let cap_bytes = cap_v2_bytes(CAP_NET_RAW);
            let user_xattr: &FsStr = "user.fxfs_ctime".into();
            let sentinel_ctime = zx::Instant::from_nanos(1);

            let initial_ctime = overlay_node
                .fetch_and_refresh_info(current_task)
                .expect("initial refresh")
                .time_status_change;
            assert_ne!(initial_ctime, sentinel_ctime);

            // With `upper_fs.timestamp_policy() == TimestampPolicy::FilesystemManaged`, Starnix's
            // VFS `FsNode::update_ctime()` must not overwrite cached `ctime` locally on either
            // `overlay_node` or `upper`.
            let assert_fxfs_op =
                |label: &str, expect_ctime_advance: bool, op: &dyn Fn() -> Result<(), Errno>| {
                    overlay_node.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                    });
                    upper.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                    });

                    op().expect(label);
                    let expected_local_ctime = if expect_ctime_advance {
                        // `FilesystemManaged` attribute updates bump cached `ctime` by `+1ns` for
                        // monotonicity rather than jumping to `utc::utc_now()`.
                        zx::Instant::from_nanos(sentinel_ctime.into_nanos() + 1)
                    } else {
                        sentinel_ctime
                    };
                    assert_eq!(
                        overlay_node.info().time_status_change,
                        expected_local_ctime,
                        "{label}: VFS must keep overlay ctime anchored when upper manages timestamps"
                    );
                    assert_eq!(
                        upper.info().time_status_change,
                        expected_local_ctime,
                        "{label}: VFS must keep upper ctime anchored when upper manages timestamps"
                    );
                    let refreshed = overlay_node
                        .fetch_and_refresh_info(current_task)
                        .expect(label)
                        .time_status_change;
                    if expect_ctime_advance {
                        assert!(
                            refreshed > initial_ctime,
                            "{label}: expected Fxfs UpdateAttributes to advance change_time"
                        );
                    } else {
                        // TODO(https://fxbug.dev/595543696): Once Fxfs updates `change_time` on
                        // `SetExtendedAttribute`/`RemoveExtendedAttribute`, flip this to assert
                        // advancement instead of equality with `initial_ctime`.
                        assert_eq!(
                            refreshed, initial_ctime,
                            "{label}: Fxfs currently leaves change_time unchanged on xattr operations"
                        );
                    }
                };

            assert_fxfs_op("fxfs set_xattr user.*", false, &|| {
                overlay_node.set_xattr(
                    current_task,
                    &file_entry.mount,
                    user_xattr,
                    b"v1",
                    XattrOp::Create,
                )
            });
            assert_fxfs_op("fxfs remove_xattr user.*", false, &|| {
                overlay_node.remove_xattr(current_task, &file_entry.mount, user_xattr)
            });

            // Setting and stripping `security.capability` via `clear_privilege_bits` follow the
            // same VFS gating on Fxfs-backed OverlayFs; no-op `chown` with a UID also forwards
            // `UpdateAttributes` to Fxfs, advancing `change_time` on refresh.
            assert_fxfs_op(
                "fxfs set security.capability for clear_privilege_bits",
                false,
                &|| {
                    overlay_node.set_xattr(
                        current_task,
                        &file_entry.mount,
                        cap_name,
                        &cap_bytes,
                        XattrOp::Create,
                    )
                },
            );
            assert_fxfs_op("fxfs clear_privilege_bits", false, &|| {
                overlay_node.clear_privilege_bits(current_task)
            });
            assert_eq!(
                overlay_node.get_xattr(current_task, &file_entry.mount, cap_name, 4096),
                error!(ENODATA)
            );

            assert_fxfs_op("fxfs set security.capability for noop chown", false, &|| {
                overlay_node.set_xattr(
                    current_task,
                    &file_entry.mount,
                    cap_name,
                    &cap_bytes,
                    XattrOp::Create,
                )
            });
            assert_fxfs_op("fxfs noop chown killpriv", true, &|| {
                overlay_node.chown(current_task, &file_entry.mount, Some(uid), None)
            });
            assert_eq!(
                overlay_node.get_xattr(current_task, &file_entry.mount, cap_name, 4096),
                error!(ENODATA)
            );
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_overlayfs_monotonic_ctime_across_copy_up_and_refresh() {
        spawn_kernel_and_run(async move |current_task| {
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            let (lower_root, upper_root, overlay_root) =
                new_tmpfs_overlay(current_task, Credentials::root());
            assert_eq!(upper_root.entry.node.fs().timestamp_policy(), TimestampPolicy::VfsManaged);

            let future_ctime = zx::Instant::from_nanos(
                starnix_core::time::utc::utc_now().into_nanos().saturating_add(60_000_000_000),
            );

            // 1. `set_xattr` copy-up from a lower node with a future `ctime` onto an unmanaged
            // `upper` seeds `upper` with at least `future_ctime`, advances strictly on `set_xattr`,
            // and does not regress on `fetch_and_refresh_info`.
            let lower_xattr = lower_root
                .create_node(current_task, "xattr_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create lower xattr_file");
            lower_xattr.entry.node.update_info(|info| info.time_status_change = future_ctime);
            let overlay_xattr = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "xattr_file".into())
                .expect("lookup overlay xattr_file");
            assert_eq!(overlay_xattr.entry.node.info().time_status_change, future_ctime);

            overlay_xattr
                .entry
                .node
                .set_xattr(
                    current_task,
                    &overlay_xattr.mount,
                    "user.test".into(),
                    b"v",
                    XattrOp::Set,
                )
                .expect("set_xattr copy-up");
            let upper_xattr = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "xattr_file".into())
                .expect("lookup upper xattr_file");
            let upper_xattr_ctime = upper_xattr.entry.node.info().time_status_change;
            assert!(upper_xattr_ctime > future_ctime);
            assert_eq!(overlay_xattr.entry.node.info().time_status_change, upper_xattr_ctime);
            assert_eq!(
                overlay_xattr
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay xattr_file")
                    .time_status_change,
                upper_xattr_ctime
            );

            // 2. `chmod` copy-up from a lower node with a future `ctime` onto an unmanaged `upper`
            // also inherits the floor, advances strictly, and stays monotonic across refresh.
            let lower_chmod = lower_root
                .create_node(current_task, "chmod_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create lower chmod_file");
            lower_chmod.entry.node.update_info(|info| info.time_status_change = future_ctime);
            let overlay_chmod = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "chmod_file".into())
                .expect("lookup overlay chmod_file");
            assert_eq!(overlay_chmod.entry.node.info().time_status_change, future_ctime);

            overlay_chmod
                .entry
                .node
                .chmod(current_task, &overlay_chmod.mount, mode!(IFREG, 0o600))
                .expect("chmod copy-up");
            let upper_chmod = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "chmod_file".into())
                .expect("lookup upper chmod_file");
            let upper_chmod_ctime = upper_chmod.entry.node.info().time_status_change;
            let overlay_chmod_ctime = overlay_chmod.entry.node.info().time_status_change;
            assert!(upper_chmod_ctime > future_ctime);
            assert!(overlay_chmod_ctime > future_ctime);
            assert!(upper_chmod_ctime >= overlay_chmod_ctime);
            let refreshed_chmod_ctime = overlay_chmod
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("refresh overlay chmod_file")
                .time_status_change;
            assert!(refreshed_chmod_ctime >= overlay_chmod_ctime);
            assert_eq!(refreshed_chmod_ctime, upper_chmod_ctime);

            // 3. `OverlayNodeOps::update_ctime`, `fetch_and_refresh_info`, and
            // `OverlayFile::fallocate` never step `overlay`'s `ctime` backwards when
            // `upper_ctime <= overlay_ctime`, and `update_ctime` / `set_xattr` strictly advance
            // `overlay`'s `ctime` even when `upper` lags (while still mirroring forward `upper`
            // timestamps).
            let ahead_ctime = zx::Instant::from_nanos(future_ctime.into_nanos() + 5_000);
            overlay_chmod.entry.node.advance_ctime_to(ahead_ctime);
            assert!(upper_chmod.entry.node.info().time_status_change < ahead_ctime);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay chmod_file when upper lags")
                    .time_status_change,
                ahead_ctime
            );

            let overlay_file =
                overlay_chmod.open(current_task, OpenFlags::RDWR).expect("open overlay chmod_file");
            assert_eq!(
                overlay_file.fallocate(current_task, FallocMode::Collapse, 0, 16),
                error!(EOPNOTSUPP)
            );
            assert_eq!(overlay_chmod.entry.node.info().time_status_change, ahead_ctime);

            overlay_chmod.entry.node.update_ctime();
            let after_lagging_update = zx::Instant::from_nanos(ahead_ctime.into_nanos() + 1);
            assert_eq!(overlay_chmod.entry.node.info().time_status_change, after_lagging_update);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay chmod_file after lagging update_ctime")
                    .time_status_change,
                after_lagging_update
            );

            overlay_file
                .fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 16)
                .expect("fallocate overlay chmod_file");
            let after_fallocate_ctime = overlay_chmod.entry.node.info().time_status_change;
            assert!(after_fallocate_ctime > after_lagging_update);
            assert!(upper_chmod.entry.node.info().time_status_change < after_fallocate_ctime);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay chmod_file after fallocate")
                    .time_status_change,
                after_fallocate_ctime
            );

            overlay_chmod
                .entry
                .node
                .set_xattr(
                    current_task,
                    &overlay_chmod.mount,
                    "user.after_fallocate".into(),
                    b"1",
                    XattrOp::Set,
                )
                .expect("set_xattr after fallocate");
            let after_xattr_ctime = overlay_chmod.entry.node.info().time_status_change;
            assert_eq!(
                after_xattr_ctime,
                zx::Instant::from_nanos(after_fallocate_ctime.into_nanos() + 1)
            );
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay chmod_file after set_xattr")
                    .time_status_change,
                after_xattr_ctime
            );

            // Equal `upper_ctime` still advances strictly by `+1ns`, while a strictly forward
            // `upper_ctime` is mirrored directly without stepping backwards on refresh.
            upper_chmod.entry.node.advance_ctime_to(after_xattr_ctime);
            overlay_chmod.entry.node.update_ctime();
            let after_equal_update = zx::Instant::from_nanos(after_xattr_ctime.into_nanos() + 1);
            assert_eq!(overlay_chmod.entry.node.info().time_status_change, after_equal_update);

            let forward_upper_ctime =
                zx::Instant::from_nanos(after_equal_update.into_nanos() + 10_000);
            upper_chmod.entry.node.advance_ctime_to(forward_upper_ctime);
            overlay_chmod.entry.node.update_ctime();
            assert_eq!(overlay_chmod.entry.node.info().time_status_change, forward_upper_ctime);
            assert_eq!(
                overlay_chmod
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay chmod_file after forward upper ctime")
                    .time_status_change,
                forward_upper_ctime
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_overlayfs_managed_upper_does_not_clamp_ctime() {
        spawn_kernel_and_run(async move |current_task| {
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            let kernel = current_task.kernel();
            let lower_fs = TmpFs::new_fs(kernel);
            let lower_root = Namespace::new(lower_fs).root();
            let future_ctime = zx::Instant::from_nanos(
                starnix_core::time::utc::utc_now().into_nanos().saturating_add(60_000_000_000),
            );
            let lower_file = lower_root
                .create_node(
                    current_task,
                    "managed_file".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("create lower managed_file");
            lower_file.entry.node.update_info(|info| info.time_status_change = future_ctime);

            let state = Arc::new(RecordingCopyUpState {
                events: starnix_sync::Mutex::new(Vec::new()),
                deny_parent_setattr: AtomicBool::new(false),
                initial_atime_nanos: 10_000_000_000,
                initial_mtime_nanos: 20_000_000_000,
                backing_mtime: None,
                rename_transient_mtime: None,
                on_child_update_attributes: None,
                on_parent_check_setattr: None,
            });
            let overlay_root = mount_recording_copy_up_overlay(
                current_task,
                state,
                TimestampPolicy::FilesystemManaged,
                lower_root,
            );
            assert_eq!(
                overlay_root.entry.node.fs().timestamp_policy(),
                TimestampPolicy::FilesystemManaged
            );

            let overlay_file = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), "managed_file".into())
                .expect("lookup overlay managed_file");
            assert_eq!(overlay_file.entry.node.info().time_status_change, future_ctime);

            // 1. Copy-up (`open(O_RDWR)` -> `ensure_upper`) onto a
            // `TimestampPolicy::FilesystemManaged` upper must NOT seed `upper`'s `ctime` floor
            // from an ahead `lower` node (`ensure_upper` guard).
            let overlay_fd = overlay_file
                .open(current_task, OpenFlags::RDWR)
                .expect("open copy-up on managed upper");
            let upper_node = overlay_file
                .entry
                .node
                .downcast_ops::<OverlayNodeOps>()
                .expect("overlay ops")
                .node
                .upper
                .get()
                .expect("upper created on copy-up")
                .entry()
                .node
                .clone();
            let upper_ctime = upper_node.info().time_status_change;
            assert!(
                upper_ctime < future_ctime,
                "managed upper ctime ({upper_ctime:?}) must not be seeded from ahead lower ({future_ctime:?})"
            );

            // 2. Refreshing `overlay` from a managed `upper` mirrors `upper`'s authoritative
            // `ctime` instead of clamping to an ahead cached `overlay` `ctime` (`store_node_info`
            // guard on `fetch_and_refresh_info`).
            let ahead_ctime = zx::Instant::from_nanos(future_ctime.into_nanos() + 5_000);
            overlay_file.entry.node.advance_ctime_to(ahead_ctime);
            assert_eq!(overlay_file.entry.node.info().time_status_change, ahead_ctime);
            assert_eq!(
                overlay_file
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh overlay managed_file")
                    .time_status_change,
                upper_ctime
            );

            // 3. `OverlayFile::fallocate`'s `copy_upper_attr` also mirrors `upper`'s authoritative
            // `ctime` without clamping to stale `overlay` `ctime` (`store_node_info` guard on
            // `fallocate`).
            overlay_file.entry.node.advance_ctime_to(ahead_ctime);
            assert_eq!(
                overlay_fd.fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 16),
                error!(EOPNOTSUPP)
            );
            assert_eq!(overlay_file.entry.node.info().time_status_change, upper_ctime);
        })
        .await;
    }

    struct NegativeCachingOverlayEnv {
        root: NamespaceNode,
        tracked_nodes: Vec<(String, WeakFsNodeHandle)>,
    }

    impl NegativeCachingOverlayEnv {
        fn track_overlay_node(&mut self, label: impl Into<String>, node: &FsNodeHandle) {
            let label = label.into();
            let overlay = OverlayNode::from_fs_node(node).expect("overlay");
            if let Some(upper) = overlay.upper.get() {
                self.tracked_nodes
                    .push((format!("{label} upper"), Arc::downgrade(&upper.entry().node)));
            }
            if let Some(lower) = overlay.lower.as_ref() {
                self.tracked_nodes
                    .push((format!("{label} lower"), Arc::downgrade(&lower.entry().node)));
            }
        }

        fn lookup_enoent(&self, current_task: &CurrentTask, name: &str) {
            current_task.trigger_delayed_releaser();
            assert_eq!(
                self.root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect_err("expected ENOENT"),
                errno!(ENOENT)
            );
        }

        fn read_file(&mut self, current_task: &CurrentTask, name: &str) -> Vec<u8> {
            // Drain pending file/node releases so the uncached overlay directory does not reuse a
            // pinned weak child entry and genuinely re-runs overlay and upper-layer lookup.
            current_task.trigger_delayed_releaser();
            let entry = self
                .root
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lookup");
            self.track_overlay_node(name, &entry.entry.node);
            let f = entry.open(current_task, OpenFlags::RDONLY).expect("open read");
            let mut out = VecOutputBuffer::new(32);
            let n = f.read(current_task, &mut out).expect("read");
            out.data()[..n].to_vec()
        }
    }

    async fn run_overlayfs_over_negative_caching_remote_fs_test<F>(f: F)
    where
        F: FnOnce(&mut CurrentTask, &mut NegativeCachingOverlayEnv) + Send + Sync + 'static,
    {
        let (upper_fixture, upper_client, _, _upper_hooks) = new_fxfs().await;
        let (lower_fixture, lower_seed_client, _, _lower_hooks) = new_fxfs().await;
        let (lower_ro_server, lower_ro_client) = zx::Channel::create();
        lower_fixture.root().clone(lower_ro_server.into()).expect("clone lower root");

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let kernel = current_task.kernel();

                // Seed a file in the lower Fxfs volume and tear down the writable seed filesystem
                // before mounting the lower layer read-only, so the lower root is immutable when
                // `new_remotefs_in_root` opens it.
                let seed_fs_weak = {
                    let seed_fs = RemoteFs::new_fs(
                        kernel,
                        lower_seed_client,
                        FileSystemOptions::default(),
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                    )
                    .expect("mount lower seed fs");
                    let seed_fs_weak = Arc::downgrade(&seed_fs);
                    let seed_file = Namespace::new(seed_fs)
                        .root()
                        .create_node(
                            current_task,
                            "lower_only".into(),
                            mode!(IFREG, 0o644),
                            DeviceId::NONE,
                        )
                        .expect("create lower_only")
                        .open(current_task, OpenFlags::WRONLY)
                        .expect("open lower_only");
                    seed_file
                        .write(current_task, &mut VecInputBuffer::new(b"from_lower"))
                        .expect("write lower_only");
                    seed_fs_weak
                };
                current_task.trigger_delayed_releaser();
                assert!(seed_fs_weak.upgrade().is_none(), "seed RemoteFs still alive");

                // Mount the lower layer through `new_remotefs_in_root` with read-only rights so
                // write rights are dropped on the channel, `RDONLY` is set, and negative caching
                // is enabled automatically.
                let lower_root_proxy = fio::DirectorySynchronousProxy::new(lower_ro_client);
                let lower_fs = new_remotefs_in_root(
                    kernel,
                    &lower_root_proxy,
                    FileSystemOptions { source: ".".into(), ..Default::default() },
                    fio::PERM_READABLE,
                )
                .expect("new_remotefs_in_root failed");
                drop(lower_root_proxy);
                assert!(
                    lower_fs
                        .options
                        .flags
                        .load(Ordering::Acquire)
                        .contains(FileSystemFlags::RDONLY)
                );
                let lower_fs_weak = Arc::downgrade(&lower_fs);

                // The upper layer is writable and unleased, so enable negative caching explicitly.
                let upper_fs = {
                    let options = FileSystemOptions::default();
                    let (mut remotefs, root_node, info, node_id) = RemoteFs::new(
                        upper_client,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        &options,
                        "remotefs",
                    )
                    .expect("RemoteFs::new failed");
                    remotefs.set_cache_negative_dentries(true);
                    let fs = FileSystem::new(
                        kernel,
                        CacheMode::Cached(kernel.fs_cache_config()),
                        remotefs,
                        options,
                    )
                    .expect("FileSystem::new failed");
                    fs.create_root_with_info(node_id, root_node, info);
                    fs
                };
                let upper_fs_weak = Arc::downgrade(&upper_fs);
                upper_fs
                    .root()
                    .create_dir_for_testing(current_task, "upper".into())
                    .expect("mkdir upper");
                upper_fs
                    .root()
                    .create_dir_for_testing(current_task, "work".into())
                    .expect("mkdir work");

                let task_root = current_task.fs().root();
                task_root.entry.create_dir_for_testing(current_task, "lower".into()).unwrap();
                task_root.entry.create_dir_for_testing(current_task, "remote".into()).unwrap();
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
                    .unwrap()
                    .mount(WhatToMount::Fs(lower_fs), MountpointFlags::RDONLY)
                    .unwrap();
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "remote".into())
                    .unwrap()
                    .mount(WhatToMount::Fs(upper_fs), MountpointFlags::empty())
                    .unwrap();

                let tracked_nodes = {
                    let params = MountParams::parse(
                        "lowerdir=/lower,upperdir=/remote/upper,workdir=/remote/work".into(),
                    )
                    .unwrap();
                    let overlay = new_overlay_fs(
                        current_task,
                        FileSystemOptions { params, ..Default::default() },
                    )
                    .expect("new_overlay_fs failed");
                    let mut env = NegativeCachingOverlayEnv {
                        root: Namespace::new(overlay).root(),
                        tracked_nodes: Vec::new(),
                    };
                    f(current_task, &mut env);
                    env.tracked_nodes
                };

                // Reading upper files marks `pending_time_access_update`, which
                // `RemoteNode::forget` flushes via FIDL, so every RemoteFs and tracked backing
                // node must be gone before `fixture.close()`. The first drain releases files still
                // pending release (the directories `new_overlay_fs` opened keep both mounts busy
                // until then), the unmounts drop both filesystems, and the second drain runs
                // `forget`.
                current_task.trigger_delayed_releaser();
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
                    .expect("lookup /lower")
                    .unmount(UnmountFlags::empty())
                    .expect("unmount /lower");
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "remote".into())
                    .expect("lookup /remote")
                    .unmount(UnmountFlags::empty())
                    .expect("unmount /remote");
                current_task.trigger_delayed_releaser();
                for (label, weak) in tracked_nodes {
                    assert!(weak.upgrade().is_none(), "{label} node still alive");
                }
                assert!(upper_fs_weak.upgrade().is_none(), "upper RemoteFs still alive");
                assert!(lower_fs_weak.upgrade().is_none(), "lower RemoteFs still alive");
            },
            // Small capacity forces NegativePurgeGuard FIFO eviction under OverlayFs LockDep.
            KernelFeatures { dirent_cache_size: 4, ..Default::default() },
        )
        .await;

        upper_fixture.close().await;
        lower_fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_overlayfs_negative_caching_remote_fs_eviction() {
        run_overlayfs_over_negative_caching_remote_fs_test(|current_task, env| {
            // Exceed `dirent_cache_size` (4) so FIFO negative eviction runs inside OverlayFs
            // lookup under `DirEntryChildrenRecursiveLevel` LockDep.
            for i in 0..8 {
                env.lookup_enoent(current_task, &format!("missing_{i}"));
            }
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_overlayfs_negative_caching_remote_fs_copy_up() {
        run_overlayfs_over_negative_caching_remote_fs_test(|current_task, env| {
            // Looking up a lower-only file primes a negative entry in the upper layer; opening it
            // for write copies it up into upper and invalidates that negative entry.
            let lower_entry = env
                .root
                .lookup_child(current_task, &mut LookupContext::default(), "lower_only".into())
                .expect("lookup lower_only");
            let writer =
                lower_entry.open(current_task, OpenFlags::WRONLY).expect("open for copy-up");
            env.track_overlay_node("copied_up", &lower_entry.entry.node);
            writer
                .node()
                .truncate(current_task, &lower_entry.mount, 0)
                .expect("truncate copied up");
            writer
                .write(current_task, &mut VecInputBuffer::new(b"copied_up"))
                .expect("write copied up");
            drop(writer);
            drop(lower_entry);

            assert_eq!(env.read_file(current_task, "lower_only"), b"copied_up");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_overlayfs_negative_caching_remote_fs_whiteout_and_recreate() {
        run_overlayfs_over_negative_caching_remote_fs_test(|current_task, env| {
            // Unlinking a lower-backed file installs an upper whiteout; recreating it replaces the
            // whiteout with a fresh upper file.
            env.root
                .unlink(
                    current_task,
                    "lower_only".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink lower_only");
            env.lookup_enoent(current_task, "lower_only");

            let recreated = env
                .root
                .create_node(current_task, "lower_only".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("recreate over whiteout");
            env.track_overlay_node("recreated_whiteout", &recreated.entry.node);
            let f = recreated.open(current_task, OpenFlags::WRONLY).expect("open recreated");
            f.write(current_task, &mut VecInputBuffer::new(b"fresh")).expect("write fresh");
            drop(f);
            drop(recreated);

            assert_eq!(env.read_file(current_task, "lower_only"), b"fresh");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_overlayfs_negative_caching_remote_fs_upper_only_create_unlink_recreate() {
        run_overlayfs_over_negative_caching_remote_fs_test(|current_task, env| {
            // Prime a cached negative in upper, create an upper-only file over it, unlink it
            // (seeding an upper negative without a whiteout), and recreate it over that negative.
            env.lookup_enoent(current_task, "upper_only");

            let created = env
                .root
                .create_node(current_task, "upper_only".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create over cached negative");
            env.track_overlay_node("upper_only_first", &created.entry.node);
            let f = created.open(current_task, OpenFlags::WRONLY).expect("open upper_only");
            f.write(current_task, &mut VecInputBuffer::new(b"first")).expect("write first");
            drop(f);
            drop(created);
            assert_eq!(env.read_file(current_task, "upper_only"), b"first");

            env.root
                .unlink(
                    current_task,
                    "upper_only".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink upper_only");
            env.lookup_enoent(current_task, "upper_only");

            let recreated = env
                .root
                .create_node(current_task, "upper_only".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("recreate over cached negative");
            env.track_overlay_node("upper_only_second", &recreated.entry.node);
            let f = recreated.open(current_task, OpenFlags::WRONLY).expect("open recreated");
            f.write(current_task, &mut VecInputBuffer::new(b"second")).expect("write second");
            drop(f);
            drop(recreated);
            assert_eq!(env.read_file(current_task, "upper_only"), b"second");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_overlayfs_negative_caching_remote_fs_rename() {
        run_overlayfs_over_negative_caching_remote_fs_test(|current_task, env| {
            // Prime a negative entry at the destination, then rename a lower-backed file onto it.
            env.lookup_enoent(current_task, "renamed_dst");
            NamespaceNode::rename(
                current_task,
                &env.root,
                "lower_only".into(),
                &env.root,
                "renamed_dst".into(),
                RenameFlags::empty(),
            )
            .expect("rename over negative");
            env.lookup_enoent(current_task, "lower_only");
            assert_eq!(env.read_file(current_task, "renamed_dst"), b"from_lower");
        })
        .await;
    }
}

#[cfg(test)]
mod posix_acl_tests;
