// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::CurrentTask;
use crate::vfs::{
    CloseFreeSafe, DirEntry, DirEntryOps, DirectoryEntryType, DirentSink, FileObject, FileOps,
    FileSystemHandle, FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString,
    RevalidateResult, SymlinkNode, WeakFsNodeHandle, emit_dotdot, fileops_impl_directory,
    fileops_impl_noop_sync, fileops_impl_unbounded_seek, fs_node_impl_dir_readonly,
};
use starnix_logging::log_warn;
use starnix_rcu::RcuReadScope;
use starnix_sync::{LockDepMutex, SimpleDirectoryEntriesLock, allow_subclass};
use starnix_uapi::auth::{Credentials, FsCred};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{FileMode, mode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{errno, error};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

/// Helper used to populate a [`SimpleDirectory`] with nodes for a specific `FileSystem`.
pub struct SimpleDirectoryMutator {
    fs: FileSystemHandle,
    pub directory: Arc<SimpleDirectory>,
    creds: Arc<Credentials>,
    error: OnceLock<Errno>,
}

impl SimpleDirectoryMutator {
    /// Creates a mutator that will allocate nodes in `fs` and insert them into `directory`.
    pub fn new(fs: FileSystemHandle, directory: Arc<SimpleDirectory>) -> Self {
        Self { fs, directory, creds: Credentials::root(), error: OnceLock::new() }
    }

    fn run(&self, f: impl FnOnce() -> Result<(), Errno>) {
        if self.error.get().is_none()
            && let Err(err) = f()
        {
            let _ = self.error.set(err);
        }
    }

    pub fn node(&self, name: FsString, node: FsNodeHandle) {
        self.run(|| self.directory.insert_node(&self.creds, name, node));
    }

    pub fn entry(&self, name: &str, ops: impl Into<Box<dyn FsNodeOps>>, mode: FileMode) {
        let node =
            self.fs.create_node_and_allocate_node_id(ops, FsNodeInfo::new(mode, FsCred::root()));
        self.node(name.into(), node);
    }

    pub fn entry_etc(
        &self,
        name: FsString,
        ops: impl Into<Box<dyn FsNodeOps>>,
        mode: FileMode,
        dev: DeviceId,
        creds: FsCred,
    ) {
        let mut info = FsNodeInfo::new(mode, creds);
        info.rdev = dev;
        let node = self.fs.create_node_and_allocate_node_id(ops, info);
        self.node(name, node);
    }

    pub fn symlink(&self, name: &FsStr, target: &FsStr) {
        let (ops, info) = SymlinkNode::new(target, FsCred::root());
        let node = self.fs.create_node_and_allocate_node_id(ops, info);
        self.node(name.into(), node);
    }

    pub fn subdir(&self, name: &str, mode: u32, build_subdir: impl FnOnce(&Self)) {
        let name: &FsStr = name.into();
        self.subdir2(name, mode, build_subdir);
    }

    // TODO: Figure out a better way to overload this function for &str and &FsStr.
    pub fn subdir2(&self, name: &FsStr, mode: u32, build_subdir: impl FnOnce(&Self)) {
        self.run(|| {
            let (directory, created) =
                self.directory.get_or_create_subdir_inner(&self.creds, &self.fs, name, mode)?;
            let mutator = SimpleDirectoryMutator {
                fs: self.fs.clone(),
                directory: directory.clone(),
                creds: self.creds.clone(),
                error: OnceLock::new(),
            };
            build_subdir(&mutator);
            if let Some(err) = mutator.error.into_inner() {
                if created {
                    let removed = {
                        let mut state = self.directory.state.lock();
                        let matches = state
                            .entries
                            .get(name)
                            .and_then(|n| n.downcast_ops::<Arc<SimpleDirectory>>())
                            .is_some_and(|d| Arc::ptr_eq(d, &directory));
                        matches.then(|| state.entries.remove(name)).flatten()
                    };
                    if let Some(removed) = removed {
                        SimpleDirectory::mark_removed(removed);
                    }
                }
                return Err(err);
            }
            Ok(())
        });
    }

    pub fn remove(&self, name: &FsStr) {
        self.run(|| {
            self.directory.remove(name);
            Ok(())
        });
    }
}

/// Handler invoked by [`FsNodeOps::lookup`] when the requested child of a [`SimpleDirectory`] is
/// not present.
///
/// The handler receives the [`DirEntry`] of the directory that was searched, and the `name` of
/// the requested child, and returns the [`Errno`] to report to the caller.
///
/// Child [`SimpleDirectory`] nodes created via [`SimpleDirectory::subdir`] or attached via
/// [`SimpleDirectoryMutator`] inherit their parent directory's handler.
pub(crate) type NotFoundHandler = fn(&DirEntry, &FsStr) -> Errno;

struct SimpleDirectoryState {
    entries: BTreeMap<FsString, FsNodeHandle>,
    not_found_handler: Option<NotFoundHandler>,
    removed: bool,
}

impl SimpleDirectoryState {
    fn insert_node(
        &mut self,
        parent_node: Option<&FsNodeHandle>,
        creds: &Credentials,
        name: FsString,
        node: FsNodeHandle,
    ) -> Result<Option<(Arc<SimpleDirectory>, NotFoundHandler)>, Errno> {
        if self.removed {
            return error!(ENOENT);
        }
        if let Some(parent_node) = parent_node {
            security::kernfs_init_security(creds, &node, parent_node, name.as_ref())?;
        }
        let child_dir_and_handler = if let Some(dir) = node.downcast_ops::<Arc<SimpleDirectory>>() {
            if node.fs().is_kernfs() {
                let _ = dir.enclosing_node.set(Arc::downgrade(&node));
            }
            self.not_found_handler.map(|handler| (dir.clone(), handler))
        } else {
            None
        };
        self.entries.insert(name, node);
        Ok(child_dir_and_handler)
    }

    fn try_insert(
        &mut self,
        parent_node: Option<&FsNodeHandle>,
        creds: &Credentials,
        fs: &FileSystemHandle,
        name: &FsStr,
        ops: impl Into<Box<dyn FsNodeOps>>,
        info: FsNodeInfo,
    ) -> Result<(), Errno> {
        if self.removed {
            return error!(ENOENT);
        }
        if self.entries.contains_key(name) {
            return error!(EEXIST);
        }
        let node = fs.create_node_and_allocate_node_id(ops, info);
        self.insert_node(parent_node, creds, name.into(), node)?;
        Ok(())
    }

    fn create_subdir(
        &mut self,
        parent_node: Option<&FsNodeHandle>,
        creds: &Credentials,
        fs: &FileSystemHandle,
        name: &FsStr,
        mode: u32,
    ) -> Result<Arc<SimpleDirectory>, Errno> {
        let dir = Arc::new(SimpleDirectory {
            state: LockDepMutex::new(SimpleDirectoryState {
                entries: Default::default(),
                not_found_handler: self.not_found_handler,
                removed: false,
            }),
            enclosing_node: OnceLock::new(),
        });
        self.try_insert(
            parent_node,
            creds,
            fs,
            name,
            dir.clone(),
            FsNodeInfo::new(mode!(IFDIR, mode), FsCred::root()),
        )?;
        Ok(dir)
    }

    fn get_or_create_subdir(
        &mut self,
        parent_node: Option<&FsNodeHandle>,
        creds: &Credentials,
        fs: &FileSystemHandle,
        name: &FsStr,
        mode: u32,
    ) -> Result<(Arc<SimpleDirectory>, bool), Errno> {
        if self.removed {
            return error!(ENOENT);
        }
        if let Some(node) = self.entries.get(name) {
            let dir = node.downcast_ops::<Arc<SimpleDirectory>>().ok_or_else(|| errno!(EEXIST))?;
            debug_assert!(node.info().mode.is_dir());
            Ok((dir.clone(), false))
        } else {
            Ok((self.create_subdir(parent_node, creds, fs, name, mode)?, true))
        }
    }
}

/// Returns `ENOENT`, with context identifying the directory (via its [`DirEntry`] `Debug` form)
/// and the `name` that was looked up in it.
fn default_not_found_handler(entry: &DirEntry, name: &FsStr) -> Errno {
    errno!(ENOENT, format!("Looking for {name} in {entry:?}"))
}

/// Common implementation of a simple read-only directory `FsNodeOps`.
///
/// `SimpleDirectoryMutator` is used to populate the directory with child `FsNode`s allocated
/// in the desired (usually kernel-internal, e.g. "sysfs", "proc", etc) filesystem.
pub struct SimpleDirectory {
    state: LockDepMutex<SimpleDirectoryState, SimpleDirectoryEntriesLock>,
    enclosing_node: OnceLock<WeakFsNodeHandle>,
}

impl SimpleDirectory {
    /// Returns a new instance with a default handler that returns `ENOENT` and logs context
    /// when a child is not found.
    pub fn new() -> Arc<Self> {
        Arc::new(SimpleDirectory {
            state: LockDepMutex::new(SimpleDirectoryState {
                entries: Default::default(),
                not_found_handler: None,
                removed: false,
            }),
            enclosing_node: OnceLock::new(),
        })
    }

    fn enclosing_node(&self, fs: &FileSystemHandle) -> Option<FsNodeHandle> {
        if !fs.is_kernfs() {
            return None;
        }
        if let Some(weak) = self.enclosing_node.get() {
            return weak.upgrade();
        }
        let root_node = &fs.maybe_root()?.node;
        if root_node
            .downcast_ops::<Arc<SimpleDirectory>>()
            .is_some_and(|dir| std::ptr::eq(dir.as_ref(), self))
        {
            let _ = self.enclosing_node.set(Arc::downgrade(root_node));
            return Some(root_node.clone());
        }
        None
    }

    /// Installs `not_found_handler` on this directory and recursively across all existing
    /// and future [`SimpleDirectory`] descendants.
    pub(crate) fn set_not_found_handler(&self, not_found_handler: NotFoundHandler) {
        // Collect the child directories and release this directory's lock before recursing, so
        // that at most one `SimpleDirectoryEntriesLock` is held at a time.
        let child_dirs: Vec<Arc<SimpleDirectory>> = {
            let mut state = self.state.lock();
            state.not_found_handler = Some(not_found_handler);
            state
                .entries
                .values()
                .filter_map(|node| node.downcast_ops::<Arc<SimpleDirectory>>().cloned())
                .collect()
        };
        for child_dir in child_dirs {
            child_dir.set_not_found_handler(not_found_handler);
        }
    }

    /// Returns whether this directory has been removed from its parent directory.
    pub fn is_removed(&self) -> bool {
        self.state.lock().removed
    }

    fn mark_removed(node: FsNodeHandle) {
        let mut stack: Vec<Arc<SimpleDirectory>> =
            node.downcast_ops::<Arc<SimpleDirectory>>().cloned().into_iter().collect();
        while let Some(dir) = stack.pop() {
            let entries = {
                let mut state = dir.state.lock();
                state.removed = true;
                std::mem::take(&mut state.entries)
            };
            stack.extend(
                entries
                    .into_values()
                    .filter_map(|child| child.downcast_ops::<Arc<SimpleDirectory>>().cloned()),
            );
        }
    }

    pub fn remove(&self, name: &FsStr) {
        let removed = self.state.lock().entries.remove(name);
        if let Some(removed) = removed {
            Self::mark_removed(removed);
        }
    }

    fn walk<'a>(self: &Arc<Self>, path: &'a FsStr) -> Option<(Arc<Self>, &'a FsStr)> {
        fn check_component(component: &FsStr) {
            assert!(!component.is_empty());

            let dot: &FsStr = b".".into();
            assert_ne!(component, dot);

            let dotdot: &FsStr = b"..".into();
            assert_ne!(component, dotdot);
        }

        let mut components = path.split(|c| *c == b'/');
        let basename = components.next_back()?;
        let basename: &FsStr = basename.into();
        check_component(basename);
        let mut parent = self.clone();
        while let Some(component) = components.next() {
            let component: &FsStr = component.into();
            check_component(component);
            let Some(next) = parent.get_dir(component) else {
                return None;
            };
            parent = next;
        }
        Some((parent, basename))
    }

    fn edit_with_creds(
        self: &Arc<Self>,
        creds: Arc<Credentials>,
        fs: &FileSystemHandle,
        callback: impl FnOnce(&SimpleDirectoryMutator),
    ) -> Result<(), Errno> {
        if self.is_removed() {
            return error!(ENOENT);
        }
        let mutator = SimpleDirectoryMutator {
            fs: fs.clone(),
            directory: self.clone(),
            creds,
            error: OnceLock::new(),
        };
        callback(&mutator);
        mutator.error.into_inner().map_or(Ok(()), Err)
    }

    pub fn edit(
        self: &Arc<Self>,
        fs: &FileSystemHandle,
        callback: impl FnOnce(&SimpleDirectoryMutator),
    ) {
        if let Err(err) = self.edit_with_creds(Credentials::root(), fs, callback)
            && !self.is_removed()
        {
            log_warn!("SimpleDirectory::edit failed: {err:?}");
        }
    }

    pub(crate) fn try_edit(
        self: &Arc<Self>,
        fs: &FileSystemHandle,
        callback: impl FnOnce(&SimpleDirectoryMutator),
    ) -> Result<(), Errno> {
        self.edit_with_creds(Credentials::root(), fs, callback)
    }

    /// Populates the directory in the context of `current_task`, initializing child nodes'
    /// security state from this directory's `FsNode` via [`security::kernfs_init_security`].
    ///
    /// Returns `ENOENT` if this directory has been removed, or the first error returned by a
    /// mutator operation (such as `kernfs_init_security` or `EEXIST` if a `subdir` collides with a
    /// non-directory entry).
    pub fn edit_with_task(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        fs: &FileSystemHandle,
        callback: impl FnOnce(&SimpleDirectoryMutator),
    ) -> Result<(), Errno> {
        self.edit_with_creds(Arc::clone(&current_task.current_creds()), fs, callback)
    }

    fn insert_node(
        &self,
        creds: &Credentials,
        name: FsString,
        node: FsNodeHandle,
    ) -> Result<(), Errno> {
        let parent_node = self.enclosing_node(&node.fs());
        let child_dir_and_handler = {
            let mut state = self.state.lock();
            state.insert_node(parent_node.as_ref(), creds, name, node)?
        };
        // Propagate the parent's handler after releasing `self.state.lock()`, so that at most one
        // `SimpleDirectoryEntriesLock` is held at a time.
        if let Some((child_dir, handler)) = child_dir_and_handler {
            child_dir.set_not_found_handler(handler);
        }
        Ok(())
    }

    fn get_or_create_subdir_inner(
        &self,
        creds: &Credentials,
        fs: &FileSystemHandle,
        name: &FsStr,
        mode: u32,
    ) -> Result<(Arc<SimpleDirectory>, bool), Errno> {
        let parent_node = self.enclosing_node(fs);
        self.state.lock().get_or_create_subdir(parent_node.as_ref(), creds, fs, name, mode)
    }

    pub(crate) fn get_or_create_subdir(
        &self,
        fs: &FileSystemHandle,
        name: &FsStr,
        mode: u32,
    ) -> Result<Arc<SimpleDirectory>, Errno> {
        Ok(self.get_or_create_subdir_inner(&Credentials::root(), fs, name, mode)?.0)
    }

    pub fn subdir(&self, fs: &FileSystemHandle, name: &FsStr, mode: u32) -> Arc<SimpleDirectory> {
        self.get_or_create_subdir(fs, name, mode).expect("subdir is a SimpleDirectory")
    }

    /// Creates a new subdirectory named `name`, or returns `EEXIST` if an entry with `name`
    /// already exists or `ENOENT` if this directory has been removed.
    pub fn create_subdir(
        &self,
        fs: &FileSystemHandle,
        name: &FsStr,
        mode: u32,
    ) -> Result<Arc<SimpleDirectory>, Errno> {
        let parent_node = self.enclosing_node(fs);
        self.state.lock().create_subdir(parent_node.as_ref(), &Credentials::root(), fs, name, mode)
    }

    /// Creates or looks up `subdir_name`, and creates a new `child_name` subdirectory within it
    /// while holding this directory's lock so the intermediate subdirectory cannot be removed
    /// concurrently by [`Self::remove_from_subdir_if_empty`].
    ///
    /// Returns `EEXIST` if `child_name` already exists in `subdir_name` or if `subdir_name`
    /// exists and is not a [`SimpleDirectory`], or `ENOENT` if this directory has been removed.
    pub fn create_nested_subdir(
        &self,
        fs: &FileSystemHandle,
        subdir_name: &FsStr,
        subdir_mode: u32,
        child_name: &FsStr,
        child_mode: u32,
    ) -> Result<Arc<SimpleDirectory>, Errno> {
        let parent_node = self.enclosing_node(fs);
        let mut state = self.state.lock();
        let (subdir, was_created) = state.get_or_create_subdir(
            parent_node.as_ref(),
            &Credentials::root(),
            fs,
            subdir_name,
            subdir_mode,
        )?;
        // Safe because locking parent then child strictly follows the directory tree hierarchy.
        let _token = allow_subclass();
        subdir.create_subdir(fs, child_name, child_mode).inspect_err(|_| {
            if was_created && let Some(removed) = state.entries.remove(subdir_name) {
                Self::mark_removed(removed);
            }
        })
    }

    /// Creates a symlink named `name` pointing to `target`.
    ///
    /// Returns `EEXIST` if an entry with `name` already exists, or `ENOENT` if this directory has
    /// been removed.
    pub fn create_symlink(
        self: &Arc<Self>,
        fs: &FileSystemHandle,
        name: &FsStr,
        target: &FsStr,
    ) -> Result<(), Errno> {
        let (ops, info) = SymlinkNode::new(target, FsCred::root());
        let parent_node = self.enclosing_node(fs);
        self.state.lock().try_insert(
            parent_node.as_ref(),
            &Credentials::root(),
            fs,
            name,
            ops,
            info,
        )
    }

    /// Removes `child_name` from `subdir_name`, and removes `subdir_name` itself if it becomes
    /// empty, atomically with respect to [`Self::create_nested_subdir`].
    pub fn remove_from_subdir_if_empty(&self, subdir_name: &FsStr, child_name: &FsStr) {
        let mut state = self.state.lock();
        let Some(subdir) = state
            .entries
            .get(subdir_name)
            .and_then(|node| node.downcast_ops::<Arc<SimpleDirectory>>())
            .map(Arc::clone)
        else {
            return;
        };
        let (removed_child, is_empty) = {
            // Safe because locking parent then child strictly follows the directory tree hierarchy.
            let _token = allow_subclass();
            let mut subdir_state = subdir.state.lock();
            let removed_child = subdir_state.entries.remove(child_name);
            let is_empty = subdir_state.entries.is_empty();
            if is_empty {
                subdir_state.removed = true;
            }
            (removed_child, is_empty)
        };
        if is_empty {
            state.entries.remove(subdir_name);
        }
        std::mem::drop(state);
        if let Some(removed_child) = removed_child {
            Self::mark_removed(removed_child);
        }
    }

    fn get(&self, name: &FsStr) -> Option<FsNodeHandle> {
        let state = self.state.lock();
        state.entries.get(name).cloned()
    }

    pub fn get_dir(&self, name: &FsStr) -> Option<Arc<SimpleDirectory>> {
        let state = self.state.lock();
        state
            .entries
            .get(name)
            .and_then(|node| node.downcast_ops::<Arc<SimpleDirectory>>())
            .map(Arc::clone)
    }

    pub fn lookup(self: &Arc<Self>, path: &FsStr) -> Option<FsNodeHandle> {
        let (parent, basename) = self.walk(path)?;
        parent.get(basename)
    }

    pub fn into_node(self: Arc<Self>, fs: &FileSystemHandle, mode: u32) -> FsNodeHandle {
        let info = FsNodeInfo::new(mode!(IFDIR, mode), FsCred::root());
        let node = fs.create_node_and_allocate_node_id(self.clone(), info);
        if fs.is_kernfs() {
            let _ = self.enclosing_node.set(Arc::downgrade(&node));
        }
        node
    }
}

impl FsNodeOps for Arc<SimpleDirectory> {
    fs_node_impl_dir_readonly!();

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(self.clone()))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(self.clone()))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let not_found_handler = {
            let state = self.state.lock();
            if let Some(node) = state.entries.get(name) {
                return Ok(node.clone());
            }
            state.not_found_handler.unwrap_or(default_not_found_handler)
        };
        // Invoke the handler after releasing the directory lock, so that handlers which format
        // paths or log diagnostics do not extend the critical section.
        Err(not_found_handler(entry, name))
    }
}

impl DirEntryOps for Arc<SimpleDirectory> {
    fn revalidate(&self, _: &CurrentTask, child: &DirEntry) -> Result<RevalidateResult, Errno> {
        // Entries of a `SimpleDirectory` can be removed or replaced without going through the VFS
        // (e.g. when a device is removed from sysfs), which would otherwise leave stale
        // `DirEntry`s in the cache of the file system. Revalidation destroys a cached child
        // `DirEntry` once its node is no longer present under the same name in its parent
        // `SimpleDirectory`.
        let scope = RcuReadScope::new();
        if self
            .state
            .lock()
            .entries
            .get(child.local_name(&scope))
            .is_some_and(|node| Arc::ptr_eq(node, &child.node))
        {
            Ok(RevalidateResult::Valid)
        } else {
            Ok(RevalidateResult::Destroy)
        }
    }
}

/// `SimpleDirectory` doesn't implement the `close` method.
impl CloseFreeSafe for SimpleDirectory {}
impl FileOps for SimpleDirectory {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();
    fileops_impl_unbounded_seek!();

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        emit_dotdot(file, sink)?;

        // Skip through the entries until the current offset is reached.
        // Subtract 2 from the offset to account for `.` and `..`.
        let state = self.state.lock();
        for (name, node) in state.entries.iter().skip(sink.offset() as usize - 2) {
            let mode = node.info().mode;
            sink.add(
                node.ino,
                sink.offset() + 1,
                DirectoryEntryType::from_mode(mode),
                name.as_ref(),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::sysfs::get_sysfs;
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_with_selinux_and_run};
    use crate::vfs::pseudo::simple_file::BytesFile;
    use crate::vfs::{
        CacheMode, DirEntryHandle, FileSystem, FileSystemOps, FileSystemOptions, FsNodeOps,
        MountInfo, ValueOrSize, XattrOp,
    };
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::{XATTR_NAME_SELINUX, errno, statfs};

    #[fuchsia::test]
    async fn test_default_not_found_handler() {
        spawn_kernel_and_run(async |current_task| {
            let dir = SimpleDirectory::new();
            let node = dir.clone().into_node(&current_task.fs().root().entry.node.fs(), 0o777);
            let entry = DirEntry::new_unrooted(node);
            let result = FsNodeOps::lookup(&dir, &entry, &current_task, "nonexistent".into());
            assert_eq!(result.unwrap_err(), errno!(ENOENT));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_set_not_found_handler() {
        #[track_caller]
        fn check_lookup(
            current_task: &CurrentTask,
            root: &DirEntryHandle,
            path: &str,
            expected_error: Errno,
        ) {
            let mount = MountInfo::detached();
            let mut dir = root.clone();
            for component in path.split('/').filter(|s| !s.is_empty()) {
                dir = dir.component_lookup(current_task, &mount, component.into()).unwrap();
            }
            let res = dir.component_lookup(current_task, &mount, "expected_error".into());
            assert_eq!(res.unwrap_err(), expected_error);
        }

        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let root_dir = SimpleDirectory::new();
            root_dir.subdir(&fs, "existing".into(), 0o755).subdir(&fs, "nested".into(), 0o755);

            root_dir.set_not_found_handler(|entry, name| {
                if name == "expected_error" && entry.parent().is_some() {
                    errno!(EACCES)
                } else {
                    errno!(ENOENT)
                }
            });

            root_dir.subdir(&fs, "future".into(), 0o755);

            let attached = SimpleDirectory::new();
            attached.subdir(&fs, "nested".into(), 0o755);
            root_dir.edit(&fs, |dir| {
                dir.entry("attached", attached, mode!(IFDIR, 0o755));
            });

            let root = DirEntry::new_unrooted(root_dir.into_node(&fs, 0o755));
            check_lookup(&current_task, &root, "", errno!(ENOENT));
            for path in ["existing", "existing/nested", "future", "attached", "attached/nested"] {
                check_lookup(&current_task, &root, path, errno!(EACCES));
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_simple_directory_lookups() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let dir = SimpleDirectory::new();
            let mutator = SimpleDirectoryMutator::new(fs.clone(), dir.clone());

            // Add a symlink
            mutator.symlink("link".into(), "target".into());

            // Add a subdir
            mutator.subdir("subdir", 0o755, |sub_mutator| {
                sub_mutator.symlink("sublink".into(), "subtarget".into());
            });

            let node = dir.clone().into_node(&fs, 0o777);
            let entry = DirEntry::new_unrooted(node);

            // Verify that lookup returns the same FsNodeHandle for multiple calls.
            let node1 =
                FsNodeOps::lookup(&dir, &entry, &current_task, "link".into()).expect("lookup link");
            let node2 = FsNodeOps::lookup(&dir, &entry, &current_task, "link".into())
                .expect("lookup link again");

            assert!(Arc::ptr_eq(&node1, &node2));
            assert!(node1.info().mode.is_lnk());

            // Verify that lookup returns the same FsNodeHandle for subdirectories.
            let subdir1 = FsNodeOps::lookup(&dir, &entry, &current_task, "subdir".into())
                .expect("lookup subdir");
            let subdir2 = FsNodeOps::lookup(&dir, &entry, &current_task, "subdir".into())
                .expect("lookup subdir again");

            assert!(Arc::ptr_eq(&subdir1, &subdir2));
            assert!(subdir1.info().mode.is_dir());

            // Verify that the SimpleDirectory::lookup helper works for nested paths.
            let sublink = dir.lookup("subdir/sublink".into()).expect("lookup subdir/sublink");
            assert!(sublink.info().mode.is_lnk());

            // Verify that removing an entry works and evicts any cached DirEntry.
            let mount = MountInfo::detached();
            let cached_link = entry
                .component_lookup(&current_task, &mount, "link".into())
                .expect("component_lookup link");
            assert!(Arc::ptr_eq(&cached_link.node, &node1));
            let cached_link_again = entry
                .component_lookup(&current_task, &mount, "link".into())
                .expect("component_lookup link again");
            assert!(Arc::ptr_eq(&cached_link, &cached_link_again));

            mutator.remove("link".into());
            let result = FsNodeOps::lookup(&dir, &entry, &current_task, "link".into());
            assert_eq!(result.unwrap_err(), errno!(ENOENT));
            assert_eq!(
                entry.component_lookup(&current_task, &mount, "link".into()).unwrap_err(),
                errno!(ENOENT)
            );
            assert!(cached_link.is_dead());

            let cached_subdir = entry
                .component_lookup(&current_task, &mount, "subdir".into())
                .expect("component_lookup subdir");
            assert!(Arc::ptr_eq(&cached_subdir.node, &subdir1));
            let cached_subdir_again = entry
                .component_lookup(&current_task, &mount, "subdir".into())
                .expect("component_lookup subdir again");
            assert!(Arc::ptr_eq(&cached_subdir, &cached_subdir_again));

            // Replacing the subdirectory without an intervening lookup should evict the old
            // cached DirEntry via the `Arc::ptr_eq` check in
            // `<Arc<SimpleDirectory> as DirEntryOps>::revalidate`.
            mutator.remove("subdir".into());
            mutator.subdir("subdir", 0o755, |_| {});
            let replaced_subdir = entry
                .component_lookup(&current_task, &mount, "subdir".into())
                .expect("component_lookup replaced subdir");
            assert!(cached_subdir.is_dead());
            assert!(!Arc::ptr_eq(&replaced_subdir, &cached_subdir));
            assert!(!Arc::ptr_eq(&replaced_subdir.node, &subdir1));

            // Removing the subdirectory should evict the cached DirEntry and return ENOENT.
            mutator.remove("subdir".into());
            assert_eq!(
                entry.component_lookup(&current_task, &mount, "subdir".into()).unwrap_err(),
                errno!(ENOENT)
            );
            assert!(replaced_subdir.is_dead());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_simple_directory_create_rejects_duplicates() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let dir = SimpleDirectory::new();

            dir.create_subdir(&fs, "sub".into(), 0o755).expect("create_subdir");
            assert_eq!(dir.create_subdir(&fs, "sub".into(), 0o755).err(), Some(errno!(EEXIST)));
            assert_eq!(
                dir.create_symlink(&fs, "sub".into(), "target".into()).err(),
                Some(errno!(EEXIST))
            );

            dir.create_symlink(&fs, "link".into(), "target".into()).expect("create_symlink");
            assert_eq!(
                dir.create_symlink(&fs, "link".into(), "target2".into()).err(),
                Some(errno!(EEXIST))
            );
            assert_eq!(dir.create_subdir(&fs, "link".into(), 0o755).err(), Some(errno!(EEXIST)));
            assert_eq!(
                dir.create_nested_subdir(&fs, "link".into(), 0o755, "child".into(), 0o755).err(),
                Some(errno!(EEXIST))
            );

            dir.create_nested_subdir(&fs, "nested".into(), 0o755, "child".into(), 0o755)
                .expect("create_nested_subdir");
            assert_eq!(
                dir.create_nested_subdir(&fs, "nested".into(), 0o755, "child".into(), 0o755).err(),
                Some(errno!(EEXIST))
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_simple_directory_create_under_removed_dir_returns_enoent() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let dir = SimpleDirectory::new();

            let sub = dir.create_subdir(&fs, "sub".into(), 0o755).expect("create_subdir");
            let child = sub.create_subdir(&fs, "child".into(), 0o755).expect("create child");
            dir.remove("sub".into());
            assert!(sub.is_removed());
            assert!(child.is_removed());
            assert_eq!(
                sub.create_subdir(&fs, "grandchild".into(), 0o755).err(),
                Some(errno!(ENOENT))
            );
            assert_eq!(
                sub.create_nested_subdir(&fs, "glue".into(), 0o755, "grandchild".into(), 0o755)
                    .err(),
                Some(errno!(ENOENT))
            );
            assert_eq!(
                sub.create_symlink(&fs, "link".into(), "target".into()).err(),
                Some(errno!(ENOENT))
            );

            let nested_child = dir
                .create_nested_subdir(&fs, "nested".into(), 0o755, "child".into(), 0o755)
                .expect("create_nested_subdir");
            dir.remove_from_subdir_if_empty("nested".into(), "child".into());
            assert!(dir.lookup("nested".into()).is_none());
            assert!(nested_child.is_removed());
            assert_eq!(
                nested_child.create_subdir(&fs, "grandchild".into(), 0o755).err(),
                Some(errno!(ENOENT))
            );
            dir.create_nested_subdir(&fs, "nested".into(), 0o755, "child".into(), 0o755)
                .expect("create_nested_subdir after removal");
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_simple_directory_edit_on_removed_dir_is_noop() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let dir = SimpleDirectory::new();

            let sub = dir.create_subdir(&fs, "sub".into(), 0o755).expect("create_subdir");
            dir.remove("sub".into());
            assert!(sub.is_removed());

            sub.edit(&fs, |mutator| {
                mutator.subdir("child", 0o755, |_| {});
                mutator.symlink("link".into(), "target".into());
            });
            assert!(sub.lookup("child".into()).is_none());
            assert!(sub.lookup("link".into()).is_none());

            // Also verify direct mutator operations after removal act as no-ops without panicking.
            let mutator = SimpleDirectoryMutator::new(fs.clone(), sub.clone());
            mutator.subdir("child2", 0o755, |_| {});
            mutator.symlink("link2".into(), "target".into());
            assert!(sub.lookup("child2".into()).is_none());
            assert!(sub.lookup("link2".into()).is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_simple_directory_create_nested_subdir_preserves_existing_parent() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let dir = SimpleDirectory::new();

            let existing = dir.create_subdir(&fs, "existing".into(), 0o755).expect("create_subdir");
            existing.create_subdir(&fs, "child".into(), 0o755).expect("create child");

            assert_eq!(
                dir.create_nested_subdir(&fs, "existing".into(), 0o755, "child".into(), 0o755)
                    .err(),
                Some(errno!(EEXIST))
            );
            assert!(dir.lookup("existing".into()).is_some());
            assert!(!existing.is_removed());

            dir.create_symlink(&fs, "link".into(), "target".into()).expect("create_symlink");
            assert_eq!(
                dir.create_nested_subdir(&fs, "link".into(), 0o755, "child".into(), 0o755).err(),
                Some(errno!(EEXIST))
            );
            assert!(dir.lookup("link".into()).is_some());
        })
        .await;
    }

    fn set_selinux_label(task: &CurrentTask, node: &FsNodeHandle, ctx: &[u8]) {
        let name = XATTR_NAME_SELINUX.to_bytes().into();
        security::fs_node_setsecurity(task, node, name, ctx, XattrOp::Set).unwrap();
    }

    fn assert_selinux_label(task: &CurrentTask, node: &FsNodeHandle, expected: &[u8]) {
        let name = XATTR_NAME_SELINUX.to_bytes().into();
        let ValueOrSize::Value(got) = security::fs_node_getsecurity(task, node, name, 256).unwrap()
        else {
            panic!("unexpected Size");
        };
        assert_eq!(got.strip_suffix(b"\0"), Some(expected));
    }

    #[fuchsia::test]
    async fn test_kernfs_init_security_labeling_and_errors() {
        const POLICY: &[u8] =
            include_bytes!("../../../../lib/selinux/testdata/micro_policies/hooks_tests_policy");
        spawn_kernel_with_selinux_and_run(async |task, security_server| {
            security::selinuxfs_load_policy(task, POLICY.to_vec()).unwrap();
            let fs = get_sysfs(task.kernel());
            let empty = || BytesFile::new_node(vec![]);
            let parent_context = b"u:object_r:test_valid_t:s0";
            let fscreate_context = b"u:object_r:test_different_valid_t:s0";

            let mut creds = Credentials::clone(&task.current_creds());
            creds.security_state.fscreate_sid =
                Some(security_server.security_context_to_sid(fscreate_context.into()).unwrap());
            let fscreate_creds = Arc::new(creds);

            // Unlabeled parent leaves children unlabeled even with `fscreate_sid`.
            let unlabeled_dir = SimpleDirectory::new();
            let unlabeled_root =
                DirEntry::new_unrooted(unlabeled_dir.clone().into_node(&fs, 0o755));
            security::fs_node_init_with_dentry(task, &unlabeled_root).unwrap();
            task.override_creds(fscreate_creds.clone(), || {
                unlabeled_dir
                    .edit_with_task(task, &fs, |dir| {
                        dir.entry("f", empty(), mode!(IFREG, 0o644));
                    })
                    .unwrap();
            });
            let file =
                unlabeled_root.component_lookup(task, &MountInfo::detached(), "f".into()).unwrap();
            assert_selinux_label(task, &file.node, b"u:object_r:unlabeled_t:s0");

            // Explicitly labeled parent: kernel creds inherit parent label, task creds use fscreate.
            let dir = SimpleDirectory::new();
            let dir_node = dir.clone().into_node(&fs, 0o755);
            set_selinux_label(task, &dir_node, parent_context);

            dir.create_subdir(&fs, "sub".into(), 0o755).unwrap();
            dir.create_nested_subdir(&fs, "g".into(), 0o755, "n".into(), 0o755).unwrap();
            dir.create_symlink(&fs, "link".into(), "sub".into()).unwrap();
            dir.edit(&fs, |dir| dir.entry("f", empty(), mode!(IFREG, 0o644)));
            task.override_creds(fscreate_creds, || {
                dir.edit_with_task(task, &fs, |dir| {
                    dir.subdir("t", 0o755, |subdir| {
                        subdir.entry("f", empty(), mode!(IFREG, 0o644));
                    });
                })
                .unwrap();
            });
            for (path, expected_context) in [
                ("sub", parent_context.as_slice()),
                ("g", parent_context),
                ("g/n", parent_context),
                ("link", parent_context),
                ("f", parent_context),
                ("t", fscreate_context),
                ("t/f", fscreate_context),
            ] {
                assert_selinux_label(task, &dir.lookup(path.into()).unwrap(), expected_context);
            }

            // A mutator error aborts, skips remaining entries, rolls back new subdirs, and
            // preserves pre-existing subdirs.
            let err = dir.try_edit(&fs, |dir| {
                dir.subdir("new", 0o755, |subdir| {
                    subdir.entry("bad", empty(), mode!(IFREG, 0o644));
                    subdir.subdir("bad", 0o755, |_| {});
                    subdir.entry("skip", empty(), mode!(IFREG, 0o644));
                });
                dir.entry("skip2", empty(), mode!(IFREG, 0o644));
            });
            assert_eq!(err.unwrap_err(), errno!(EEXIST));
            assert!(dir.lookup("new".into()).is_none() && dir.lookup("skip2".into()).is_none());

            let existing_subdir = dir.get_or_create_subdir(&fs, "sub".into(), 0o755).unwrap();
            existing_subdir.edit(&fs, |subdir| {
                subdir.entry("existing", empty(), mode!(IFREG, 0o644));
            });
            let err = dir.try_edit(&fs, |dir| {
                dir.subdir("sub", 0o755, |subdir| {
                    subdir.subdir("existing", 0o755, |_| {});
                    subdir.entry("bad", empty(), mode!(IFREG, 0o644));
                });
            });
            assert_eq!(err.unwrap_err(), errno!(EEXIST));
            assert!(
                !existing_subdir.is_removed() && existing_subdir.lookup("bad".into()).is_none()
            );
            assert_eq!(
                dir.get_or_create_subdir(&fs, "link".into(), 0o755).err(),
                Some(errno!(EEXIST))
            );

            // Non-kernfs filesystems do not invoke `kernfs_init_security()` even when explicitly
            // labeled.
            struct NonKernFs;
            impl FileSystemOps for NonKernFs {
                fn statfs(&self, _: &FileSystem, _: &CurrentTask) -> Result<statfs, Errno> {
                    Ok(default_statfs(0))
                }
                fn name(&self) -> &'static FsStr {
                    "tracefs".into()
                }
            }
            let non_kernfs_dir = SimpleDirectory::new();
            let non_kernfs_fs = FileSystem::new(
                task.kernel(),
                CacheMode::Uncached,
                NonKernFs,
                FileSystemOptions::default(),
            )
            .unwrap();
            non_kernfs_fs.create_root(non_kernfs_fs.allocate_ino(), non_kernfs_dir.clone());
            security::file_system_resolve_security(task, &non_kernfs_fs).unwrap();
            assert!(!non_kernfs_fs.is_kernfs());
            set_selinux_label(task, &non_kernfs_fs.root().node, parent_context);
            non_kernfs_dir
                .try_edit(&non_kernfs_fs, |dir| dir.entry("f", empty(), mode!(IFREG, 0o644)))
                .unwrap();
            let non_kernfs_file = non_kernfs_fs
                .root()
                .component_lookup(task, &MountInfo::detached(), "f".into())
                .unwrap();
            assert_selinux_label(task, &non_kernfs_file.node, b"u:object_r:unlabeled_t:s0");
        })
        .await;
    }
}
