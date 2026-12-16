// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::namespace::PassiveNode;
use crate::security;
use crate::task::{CurrentTask, MountsWriteToken};
use crate::vfs::{AccessCheck, Namespace, NamespaceNode};
use fuchsia_rcu::RcuArc;
use starnix_logging::log_trace;
use starnix_sync::LockDepRwLock;
use starnix_uapi::auth::CAP_SYS_CHROOT;
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The mutable state for an FsContext.
///
/// This state is cloned in FsContext::fork.
#[derive(Debug, Clone)]
struct FsContextState {
    /// The namespace tree for this FsContext.
    ///
    /// This field owns the mount table for this FsContext.
    namespace: Arc<Namespace>,

    /// The root of the namespace tree for this FsContext.
    ///
    /// Operations on the file system are typically either relative to this
    /// root or to the cwd().
    root: NamespaceNode,

    /// The current working directory.
    cwd: NamespaceNode,

    // See <https://man7.org/linux/man-pages/man2/umask.2.html>
    umask: FileMode,
}

impl FsContextState {
    fn set_namespace(
        &mut self,
        new_ns: &Arc<Namespace>,
        mounts_guard: &MountsWriteToken,
    ) -> Result<(NamespaceNode, NamespaceNode, Arc<Namespace>), Errno> {
        log_trace!("updating namespace");
        let new_root = mounts_guard.defer_drop(
            Namespace::translate_node(&self.root, new_ns, mounts_guard)
                .ok_or_else(|| errno!(EINVAL))?,
        );
        let new_cwd = Namespace::translate_node(&self.cwd, new_ns, mounts_guard)
            .ok_or_else(|| errno!(EINVAL))?;
        let new_root = scopeguard::ScopeGuard::into_inner(new_root).into_active();
        let new_cwd = new_cwd.into_active();

        // Only perform a mutation if the rebased nodes both exist in the target namespace.
        let old_root = std::mem::replace(&mut self.root, new_root);
        let old_cwd = std::mem::replace(&mut self.cwd, new_cwd);
        let old_ns = std::mem::replace(&mut self.namespace, Arc::clone(new_ns));
        log_trace!("namespace update succeeded");
        Ok((old_root, old_cwd, old_ns))
    }
}

/// The file system context associated with a task.
///
/// File system operations, such as opening a file or mounting a directory, are
/// performed using this context.
#[derive(Debug)]
pub struct FsContext {
    state: LockDepRwLock<FsContextState, starnix_sync::FsContextStateLock>,

    /// Number of running tasks that have this `FsContext` as their active filesystem context.
    ///
    /// Tracked separately from `Arc::strong_count` so that transient `Arc<FsContext>` references
    /// do not cause a task to appear to share its filesystem context.
    share_count: AtomicUsize,
}

/// Wrapper around [`RcuArc<FsContext>`] that maintains the [`FsContext`] share count.
#[derive(Debug)]
pub struct SharedFsContext(RcuArc<FsContext>);

impl SharedFsContext {
    /// Creates a [`SharedFsContext`] holding `fs` and increments its share count.
    pub fn new(fs: Arc<FsContext>) -> Self {
        fs.share_count.fetch_add(1, Ordering::Relaxed);
        Self(RcuArc::new(Some(fs)))
    }

    /// Returns a strong reference to the underlying [`FsContext`], or `None` if cleared on exit.
    pub fn upgrade(&self) -> Option<Arc<FsContext>> {
        self.0.upgrade()
    }

    /// Returns `true` if the [`FsContext`] has been cleared on exit.
    pub fn is_none(&self) -> bool {
        self.0.is_none()
    }

    /// Replaces the held [`FsContext`] for `current_task` and updates the old and new share counts.
    pub fn update(&self, current_task: &CurrentTask, fs: impl Into<Option<Arc<FsContext>>>) {
        // Requiring `&CurrentTask` (`!Sync`) and verifying that `self` belongs to `current_task`
        // serializes updates so `self.set()` cannot race with another writer on `self`.
        debug_assert!(std::ptr::eq(&current_task.running_state().fs, self));
        self.set(fs.into());
    }

    fn set(&self, fs: Option<Arc<FsContext>>) {
        if let Some(ref fs) = fs {
            fs.share_count.fetch_add(1, Ordering::Relaxed);
        }
        let old_fs = self.0.upgrade();
        self.0.update(fs);
        if let Some(old_fs) = old_fs {
            let previous = old_fs.share_count.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous >= 1);
        }
    }
}

impl Drop for SharedFsContext {
    fn drop(&mut self) {
        self.set(None);
    }
}

impl FsContext {
    /// Create an FsContext for the given namespace.
    ///
    /// The root and cwd of the FsContext are initialized to the root of the
    /// namespace.
    pub fn new(namespace: Arc<Namespace>) -> Arc<FsContext> {
        let root = namespace.root();
        Arc::new(FsContext {
            state: FsContextState {
                namespace,
                root: root.clone(),
                cwd: root,
                umask: FileMode::DEFAULT_UMASK,
            }
            .into(),
            share_count: AtomicUsize::new(0),
        })
    }

    pub fn fork(&self) -> Arc<FsContext> {
        // A child process created via fork(2) inherits its parent's umask.
        // The umask is left unchanged by execve(2).
        //
        // See <https://man7.org/linux/man-pages/man2/umask.2.html>

        Arc::new(FsContext {
            state: self.state.read().clone().into(),
            share_count: AtomicUsize::new(0),
        })
    }

    /// Returns whether more than one running task shares this filesystem context.
    pub fn is_shared(&self) -> bool {
        self.share_count.load(Ordering::Acquire) > 1
    }

    /// Returns a reference to the current working directory.
    pub fn cwd(&self) -> NamespaceNode {
        let state = self.state.read();
        state.cwd.clone()
    }

    /// Returns the root.
    pub fn root(&self) -> NamespaceNode {
        let state = self.state.read();
        state.root.clone()
    }

    /// Returns the root passively without acquiring an active mount pin.
    pub(super) fn passive_root(&self) -> Option<PassiveNode> {
        let state = self.state.read();
        PassiveNode::from_node(&state.root)
    }

    /// Returns the root and mount namespace from a single lock acquisition so they remain
    /// consistent across concurrent `unshare(CLONE_NEWNS)` or `setns(2)` updates.
    pub(super) fn root_and_namespace(&self) -> (NamespaceNode, Arc<Namespace>) {
        let state = self.state.read();
        (state.root.clone(), state.namespace.clone())
    }

    /// Change the current working directory.
    pub fn chdir(&self, current_task: &CurrentTask, name: NamespaceNode) -> Result<(), Errno> {
        name.check_access(current_task, AccessCheck::for_chdir())?;
        // Declare `_old_cwd` before `state` so the replaced node (and any final `Mount` /
        // `FileSystem` reference it holds) drops after `FsContextStateLock` is released;
        // `FileSystem::drop` unregisters BDI devices under locks ordered before
        // `FsContextStateLock`. The same declaration ordering is used in `chroot`,
        // `set_namespace`, `unshare_namespace`, and `update_root_after_pivot` below.
        let _old_cwd;
        let mut state = self.state.write();
        _old_cwd = std::mem::replace(&mut state.cwd, name);
        Ok(())
    }

    /// Change the root.
    pub fn chroot(&self, current_task: &CurrentTask, name: NamespaceNode) -> Result<(), Errno> {
        name.check_access(current_task, AccessCheck::for_chroot()).map_err(|_| errno!(EACCES))?;
        security::check_task_capable(current_task, CAP_SYS_CHROOT)?;

        let _old_root;
        let mut state = self.state.write();
        _old_root = std::mem::replace(&mut state.root, name);
        Ok(())
    }

    pub fn umask(&self) -> FileMode {
        self.state.read().umask
    }

    pub fn apply_umask(&self, mode: FileMode) -> FileMode {
        let umask = self.state.read().umask;
        mode & !umask
    }

    pub fn set_umask(&self, umask: FileMode) -> FileMode {
        let mut state = self.state.write();
        let old_umask = state.umask;

        // umask() sets the calling process's file mode creation mask
        // (umask) to mask & 0o777 (i.e., only the file permission bits of
        // mask are used), and returns the previous value of the mask.
        //
        // See <https://man7.org/linux/man-pages/man2/umask.2.html>
        state.umask = umask & FileMode::from_bits(0o777);

        old_umask
    }

    pub fn set_namespace(&self, new_ns: Arc<Namespace>) -> Result<(), Errno> {
        // Declare `_mounts_guard` before `state` so `FsContextStateLock` is released before
        // `MountsWriteGuard::drop` runs deferred drops (which may acquire locks ordered before
        // `FsContextStateLock`).
        let _old_state;
        let _kernel;
        let _mounts_guard;
        let mut state = self.state.write();
        _kernel = state.namespace.kernel();
        _mounts_guard = _kernel.mounts_lock();
        _old_state = state.set_namespace(&new_ns, &_mounts_guard)?;
        Ok(())
    }

    /// Replaces the bootstrap `Namespace` backing this `FsContext`, resetting both `root` and
    /// `cwd` to the root of `new_ns`.
    ///
    /// # Panics
    ///
    /// Panics if the outgoing bootstrap `Namespace`, its root mount, or its underlying filesystem
    /// still have any other references or created entries.
    pub fn replace_bootstrap_namespace(&self, current_task: &CurrentTask, new_ns: Arc<Namespace>) {
        let mut state = self.state.write();
        let root = new_ns.root();
        let old_root = std::mem::replace(&mut state.root, root.clone());
        let old_cwd = std::mem::replace(&mut state.cwd, root);
        let old_ns = std::mem::replace(&mut state.namespace, new_ns);
        drop(state);
        drop((old_root, old_cwd));
        old_ns.destroy_bootstrap();
        current_task.trigger_delayed_releaser();
    }

    pub fn unshare_namespace(&self) {
        let _old_state;
        let _kernel;
        let _mounts_guard;
        let mut state = self.state.write();
        _kernel = state.namespace.kernel();
        _mounts_guard = _kernel.mounts_lock();

        let cloned = state.namespace.clone_namespace(&_mounts_guard);
        _old_state = state
            .set_namespace(&cloned, &_mounts_guard)
            .expect("nodes should exist in the cloned namespace");
    }

    pub fn namespace(&self) -> Arc<Namespace> {
        Arc::clone(&self.state.read().namespace)
    }

    pub fn update_root_after_pivot(&self, old_root: &NamespaceNode, new_root: &NamespaceNode) {
        let (_old_root, _old_cwd) = {
            let mut state = self.state.write();
            (
                (state.root == *old_root)
                    .then(|| std::mem::replace(&mut state.root, new_root.clone())),
                (state.cwd == *old_root)
                    .then(|| std::mem::replace(&mut state.cwd, new_root.clone())),
            )
        };
    }
}

#[cfg(test)]
mod test {
    use crate::fs::tmpfs::TmpFs;
    use crate::task::{CurrentTask, Kernel};
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_and_run_with_pkgfs};
    use crate::vfs::pseudo::simple_directory::SimpleDirectory;
    use crate::vfs::{
        CacheMode, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsContext,
        FsStr, LookupContext, Namespace, WhatToMount,
    };
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::errors::Errno;
    use starnix_uapi::file_mode::{FileMode, mode};
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::statfs;
    use starnix_uapi::unmount_flags::UnmountFlags;

    struct TestBdiFs;

    impl FileSystemOps for TestBdiFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }

        fn name(&self) -> &'static FsStr {
            "test_bdi".into()
        }

        fn has_bdi(&self) -> bool {
            true
        }
    }

    fn new_test_bdi_fs(kernel: &Kernel) -> FileSystemHandle {
        let fs =
            FileSystem::new(kernel, CacheMode::Uncached, TestBdiFs, FileSystemOptions::default())
                .expect("create test_bdi fs");
        fs.create_root(fs.allocate_ino(), SimpleDirectory::new());
        fs
    }

    #[::fuchsia::test]
    async fn test_umask() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = FsContext::new(Namespace::new(TmpFs::new_fs(&kernel)));

            assert_eq!(FileMode::from_bits(0o22), fs.set_umask(FileMode::from_bits(0o3020)));
            assert_eq!(FileMode::from_bits(0o646), fs.apply_umask(FileMode::from_bits(0o666)));
            assert_eq!(FileMode::from_bits(0o3646), fs.apply_umask(FileMode::from_bits(0o3666)));
            assert_eq!(FileMode::from_bits(0o20), fs.set_umask(FileMode::from_bits(0o11)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_chdir() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            assert_eq!("/", current_task.fs().cwd().path_escaping_chroot());

            let bin = current_task
                .open_file("bin".into(), OpenFlags::RDONLY)
                .expect("missing bin directory");
            current_task.fs().chdir(&current_task, bin.name.clone()).expect("Failed to chdir");
            assert_eq!("/bin", current_task.fs().cwd().path_escaping_chroot());

            // Now that we have changed directories to bin, we're opening a file
            // relative to that directory, which doesn't exist.
            assert!(current_task.open_file("bin".into(), OpenFlags::RDONLY).is_err());

            // However, bin still exists in the root directory.
            assert!(current_task.open_file("/bin".into(), OpenFlags::RDONLY).is_ok());

            let previous_directory = current_task
                .open_file("..".into(), OpenFlags::RDONLY)
                .expect("failed to open ..")
                .name
                .clone();
            current_task.fs().chdir(&current_task, previous_directory).expect("Failed to chdir");
            assert_eq!("/", current_task.fs().cwd().path_escaping_chroot());

            // Now bin exists again because we've gone back to the root.
            assert!(current_task.open_file("bin".into(), OpenFlags::RDONLY).is_ok());

            // Repeating the .. doesn't do anything because we're already at the root.
            let previous_directory = current_task
                .open_file("..".into(), OpenFlags::RDONLY)
                .expect("failed to open ..")
                .name
                .clone();
            current_task.fs().chdir(&current_task, previous_directory).expect("Failed to chdir");
            assert_eq!("/", current_task.fs().cwd().path_escaping_chroot());
            assert!(current_task.open_file("bin".into(), OpenFlags::RDONLY).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dropping_bdi_filesystem_outside_state_lock() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let sysfs_root = &kernel.device_registry.objects.root;
            let base_ns = Namespace::new(TmpFs::new_fs(kernel));
            base_ns
                .root()
                .create_node(current_task, "mnt".into(), mode!(IFDIR, 0o755), Default::default())
                .expect("mkdir /mnt");
            let lookup_mnt = |ns: &Namespace| {
                current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "mnt".into())
                    .expect("lookup /mnt")
            };

            // 1. `chdir` dropping the last reference to a detached BDI-backed mount.
            let fs_ctx = FsContext::new(base_ns.clone());
            let bdi_fs = new_test_bdi_fs(kernel);
            let bdi_path = format!("class/bdi/{}", bdi_fs.dev_id);
            lookup_mnt(&base_ns)
                .mount(WhatToMount::Fs(bdi_fs), MountpointFlags::empty())
                .expect("mount test_bdi");
            let mounted = lookup_mnt(&base_ns);
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_some());
            fs_ctx.chdir(current_task, mounted.clone()).expect("chdir into bdi mount");
            mounted.unmount(UnmountFlags::DETACH).expect("detach bdi mount");
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_some());
            fs_ctx.chdir(current_task, base_ns.root()).expect("chdir out of detached mount");
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_none());

            // 2. `chroot` dropping the last reference to a detached BDI-backed mount.
            let bdi_fs = new_test_bdi_fs(kernel);
            let bdi_path = format!("class/bdi/{}", bdi_fs.dev_id);
            lookup_mnt(&base_ns)
                .mount(WhatToMount::Fs(bdi_fs), MountpointFlags::empty())
                .expect("mount test_bdi");
            let mounted = lookup_mnt(&base_ns);
            fs_ctx.chroot(current_task, mounted.clone()).expect("chroot into bdi mount");
            mounted.unmount(UnmountFlags::DETACH).expect("detach bdi mount");
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_some());
            fs_ctx.chroot(current_task, base_ns.root()).expect("chroot out of detached mount");
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_none());

            // 3. `set_namespace` and `unshare_namespace` dropping a namespace with a BDI mount.
            let ns1 = base_ns.clone_namespace(&kernel.mounts_lock());
            let ns2 = ns1.clone_namespace(&kernel.mounts_lock());
            let bdi_fs = new_test_bdi_fs(kernel);
            let bdi_path = format!("class/bdi/{}", bdi_fs.dev_id);
            lookup_mnt(&ns1)
                .mount(WhatToMount::Fs(bdi_fs), MountpointFlags::empty())
                .expect("mount test_bdi in ns1");
            let fs_ctx = FsContext::new(ns1);
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_some());
            fs_ctx.set_namespace(ns2).expect("set_namespace to ns2");
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_none());
            fs_ctx.unshare_namespace();

            // 4. `update_root_after_pivot` replacing root and cwd on a detached BDI mount.
            let bdi_fs = new_test_bdi_fs(kernel);
            let bdi_path = format!("class/bdi/{}", bdi_fs.dev_id);
            lookup_mnt(&base_ns)
                .mount(WhatToMount::Fs(bdi_fs), MountpointFlags::empty())
                .expect("mount test_bdi");
            let mounted = lookup_mnt(&base_ns);
            let fs_ctx = FsContext::new(base_ns.clone());
            fs_ctx.chdir(current_task, mounted.clone()).expect("chdir into bdi mount");
            fs_ctx.chroot(current_task, mounted.clone()).expect("chroot into bdi mount");
            mounted.clone().unmount(UnmountFlags::DETACH).expect("detach bdi mount");
            fs_ctx.update_root_after_pivot(&mounted, &base_ns.root());
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_some());
            drop(mounted);
            assert!(sysfs_root.lookup(bdi_path.as_str().into()).is_none());
        })
        .await;
    }
}
