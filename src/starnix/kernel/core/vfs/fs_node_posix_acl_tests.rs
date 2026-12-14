// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::security::Auditable;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::testing::{spawn_kernel_and_run, spawn_kernel_with_selinux_and_run};
use crate::time::utc;
use crate::vfs::socket::{Socket, SocketAddress, SocketDomain, SocketProtocol, SocketType};
use crate::vfs::{
    CacheMode, CheckAccessReason, DirEntry, FileOps, FileSystem, FileSystemHandle, FileSystemOps,
    FileSystemOptions, FsNodeAttrFlags, FsNodeHandle, FsNodeInfo, FsNodeLinkBehavior, FsNodeOps,
    FsString, MemoryXattrStorage, Mount, MountInfo, Namespace, PosixAclEntry, PosixAclTag,
    TimestampPolicy, WhatToMount, XattrStorage, fs_node_impl_not_dir, fs_node_impl_symlink,
};
use starnix_sync::{LockGuarded, Mutex};
use starnix_uapi::auth::{
    CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FSETID, Capabilities, Credentials, FsCred,
};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::file_mode::{Access, mode};
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::{errno, statfs};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Barrier;
use std::sync::atomic::AtomicUsize;

const RWX: Access = Access::ACCESS_MASK;
const RW: Access = Access::READ.union(Access::WRITE);
const RX: Access = Access::READ.union(Access::EXEC);
const R: Access = Access::READ;
const W: Access = Access::WRITE;
const X: Access = Access::EXEC;
const NONE: Access = Access::EXIST;

fn entry(tag: PosixAclTag, perm: Access) -> PosixAclEntry {
    PosixAclEntry { tag, perm }
}

fn from_xattr_op(acl: Option<Arc<PosixAcl>>, keep_sgid: bool) -> PosixAclSetOp {
    PosixAclSetOp::FromXattr {
        acl,
        owner_auth: PosixAclOwnerAuth::CapFowner,
        sgid_auth: if keep_sgid { PosixAclSgidAuth::CapFsetid } else { PosixAclSgidAuth::Clear },
    }
}

fn sample_extended_acl() -> PosixAcl {
    PosixAcl::new(vec![
        entry(PosixAclTag::UserObj, RWX),
        entry(PosixAclTag::User(2000), RX),
        entry(PosixAclTag::GroupObj, R),
        entry(PosixAclTag::Group(3000), RW),
        entry(PosixAclTag::Mask, RWX),
        entry(PosixAclTag::Other, NONE),
    ])
    .expect("valid extended ACL")
}

struct TestFsOps {
    supports_acl: bool,
    timestamp_policy: TimestampPolicy,
}

impl FileSystemOps for TestFsOps {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(Default::default())
    }

    fn name(&self) -> &'static FsStr {
        "test_posix_acl_fs".into()
    }

    fn supports_posix_acl(&self) -> bool {
        self.supports_acl
    }

    fn timestamp_policy(&self) -> TimestampPolicy {
        self.timestamp_policy
    }
}

fn create_test_fs_with_timestamps(
    current_task: &CurrentTask,
    supports_acl: bool,
    timestamp_policy: TimestampPolicy,
) -> FileSystemHandle {
    let fs = FileSystem::new(
        current_task.kernel(),
        CacheMode::Uncached,
        TestFsOps { supports_acl, timestamp_policy },
        FileSystemOptions::default(),
    )
    .expect("create test fs");
    fs.create_root(1, InMemoryNodeOps);
    fs
}

fn create_test_fs(current_task: &CurrentTask, supports_acl: bool) -> FileSystemHandle {
    create_test_fs_with_timestamps(current_task, supports_acl, TimestampPolicy::VfsManaged)
}

/// Node ops testing `PosixAclCachePolicy::InMemory`. Panics if VFS ever calls
/// `get_posix_acl` or `set_posix_acl`.
struct InMemoryNodeOps;

impl FsNodeOps for InMemoryNodeOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::InMemory
    }

    fn get_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        panic!("VFS must never call get_posix_acl on InMemory nodes")
    }

    fn set_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _kind: PosixAclKind,
        _op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        panic!("VFS must never call set_posix_acl on InMemory nodes")
    }
}

struct RejectAttrUpdateInMemoryNodeOps;

impl FsNodeOps for RejectAttrUpdateInMemoryNodeOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn validate_update_attributes(&self) -> Result<(), Errno> {
        error!(EIO)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::InMemory
    }
}

struct InMemorySymlinkOps;

impl FsNodeOps for InMemorySymlinkOps {
    fs_node_impl_symlink!();

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::InMemory
    }
}

struct MockCachedState {
    access: Mutex<Option<Arc<PosixAcl>>>,
    default: Mutex<Option<Arc<PosixAcl>>>,
    get_access_calls: AtomicUsize,
    get_default_calls: AtomicUsize,
    next_get_error: Mutex<Option<Errno>>,
    on_get_access_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
}

impl MockCachedState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            access: Mutex::new(None),
            default: Mutex::new(None),
            get_access_calls: AtomicUsize::new(0),
            get_default_calls: AtomicUsize::new(0),
            next_get_error: Mutex::new(None),
            on_get_access_barrier: Mutex::new(None),
        })
    }
}

struct MockCachedNodeOps {
    state: Arc<MockCachedState>,
}

impl MockCachedNodeOps {
    fn new(state: Arc<MockCachedState>) -> Self {
        Self { state }
    }
}

impl FsNodeOps for MockCachedNodeOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn get_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        match kind {
            PosixAclKind::Access => {
                self.state.get_access_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(err) = self.state.next_get_error.lock().take() {
                    return Err(err);
                }
                let result = self.state.access.lock().clone();
                let barrier = self.state.on_get_access_barrier.lock().take();
                if let Some((entered, proceed)) = barrier {
                    entered.wait();
                    proceed.wait();
                }
                Ok(result)
            }
            PosixAclKind::Default => {
                self.state.get_default_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(err) = self.state.next_get_error.lock().take() {
                    return Err(err);
                }
                Ok(self.state.default.lock().clone())
            }
        }
    }
}

struct UncachedState {
    access: Mutex<Option<Arc<PosixAcl>>>,
    default: Mutex<Option<Arc<PosixAcl>>>,
    get_access_calls: AtomicUsize,
    get_default_calls: AtomicUsize,
    set_calls: Mutex<Vec<(PosixAclKind, PosixAclSetOp)>>,
}

impl UncachedState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            access: Mutex::new(None),
            default: Mutex::new(None),
            get_access_calls: AtomicUsize::new(0),
            get_default_calls: AtomicUsize::new(0),
            set_calls: Mutex::new(Vec::new()),
        })
    }
}

struct UncachedNodeOps {
    state: Arc<UncachedState>,
}

impl UncachedNodeOps {
    fn new(state: Arc<UncachedState>) -> Self {
        Self { state }
    }
}

impl FsNodeOps for UncachedNodeOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::Uncached
    }

    fn get_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        match kind {
            PosixAclKind::Access => {
                self.state.get_access_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.state.access.lock().clone())
            }
            PosixAclKind::Default => {
                self.state.get_default_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.state.default.lock().clone())
            }
        }
    }

    fn set_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        self.state.set_calls.lock().push((kind, op.clone()));
        let stored =
            match op {
                PosixAclSetOp::FromXattr { acl, .. } => match kind {
                    PosixAclKind::Access => acl.filter(|a| !a.is_minimal()),
                    PosixAclKind::Default => acl,
                },
                PosixAclSetOp::OnCreate { acl } => {
                    if kind == PosixAclKind::Access && acl.is_minimal() { None } else { Some(acl) }
                }
            };
        match kind {
            PosixAclKind::Access => *self.state.access.lock() = stored,
            PosixAclKind::Default => *self.state.default.lock() = stored,
        }
        Ok(())
    }
}

fn make_node(
    fs: &FileSystemHandle,
    ops: impl FsNodeOps,
    file_mode: FileMode,
    owner: FsCred,
    flags: FsNodeFlags,
) -> FsNodeHandle {
    fs.create_node_with_flags(
        Some(fs.allocate_ino()),
        ops,
        FsNodeInfo::new(file_mode, owner),
        flags,
    )
}

#[::fuchsia::test]
async fn fs_node_flags_size_and_initial_state() {
    assert_eq!(std::mem::size_of::<FsNodeFlags>(), 1);
    assert_eq!(
        PosixAclKind::from_xattr_name(PosixAclKind::Access.xattr_name()),
        Some(PosixAclKind::Access)
    );
    assert_eq!(
        PosixAclKind::from_xattr_name(PosixAclKind::Default.xattr_name()),
        Some(PosixAclKind::Default)
    );
    assert_eq!(PosixAclKind::from_xattr_name("user.foo".into()), None);

    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let non_acl_fs = create_test_fs(&current_task, false);
        let acl_flag_mask = FsNodeFlags::NO_ACCESS_ACL
            | FsNodeFlags::NO_DEFAULT_ACL
            | FsNodeFlags::HAS_POSIX_ACL_CACHE
            | FsNodeFlags::DONT_CACHE_POSIX_ACL;

        // Non-ACL FS sets NO_ACCESS_ACL | NO_DEFAULT_ACL regardless of node policy and strips
        // caller-supplied VFS ACL flags.
        let non_acl_state = MockCachedState::new();
        let non_acl_dir = make_node(
            &non_acl_fs,
            MockCachedNodeOps::new(non_acl_state.clone()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(
            non_acl_dir.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );
        assert!(non_acl_dir.rare_data.get().is_none());
        assert_eq!(non_acl_dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(non_acl_dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(non_acl_state.get_access_calls.load(Ordering::SeqCst), 0);
        assert_eq!(non_acl_state.get_default_calls.load(Ordering::SeqCst), 0);

        // Private node on ACL FS sets NO_ACCESS_ACL | NO_DEFAULT_ACL.
        let private_state = MockCachedState::new();
        let private_dir = make_node(
            &acl_fs,
            MockCachedNodeOps::new(private_state.clone()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::IS_PRIVATE | acl_flag_mask,
        );
        assert_eq!(
            private_dir.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );
        assert_eq!(private_dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(private_dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(private_state.get_access_calls.load(Ordering::SeqCst), 0);
        assert_eq!(private_state.get_default_calls.load(Ordering::SeqCst), 0);

        // Symlink on ACL FS sets NO_ACCESS_ACL | NO_DEFAULT_ACL even with Uncached policy.
        let symlink_state = UncachedState::new();
        let symlink_node = make_node(
            &acl_fs,
            UncachedNodeOps::new(symlink_state.clone()),
            mode!(IFLNK, 0o777),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(
            symlink_node.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );
        assert_eq!(symlink_node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(symlink_node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(symlink_state.get_access_calls.load(Ordering::SeqCst), 0);
        assert_eq!(symlink_state.get_default_calls.load(Ordering::SeqCst), 0);

        // InMemory starts with NO_ACCESS_ACL | NO_DEFAULT_ACL.
        let in_memory_dir =
            make_node(&acl_fs, InMemoryNodeOps, mode!(IFDIR, 0o755), FsCred::root(), acl_flag_mask);
        assert_eq!(
            in_memory_dir.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );

        // Cached non-dir sets NO_DEFAULT_ACL only; Cached dir sets neither.
        let cached_file = make_node(
            &acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(
            cached_file.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::NO_DEFAULT_ACL
        );

        let cached_dir = make_node(
            &acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(cached_dir.flags.load(Ordering::Acquire) & acl_flag_mask, FsNodeFlags::empty());

        // Uncached dir sets DONT_CACHE_POSIX_ACL; Uncached non-dir also sets NO_DEFAULT_ACL.
        let uncached_dir = make_node(
            &acl_fs,
            UncachedNodeOps::new(UncachedState::new()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(
            uncached_dir.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::DONT_CACHE_POSIX_ACL
        );

        let uncached_file = make_node(
            &acl_fs,
            UncachedNodeOps::new(UncachedState::new()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            acl_flag_mask,
        );
        assert_eq!(
            uncached_file.flags.load(Ordering::Acquire) & acl_flag_mask,
            FsNodeFlags::DONT_CACHE_POSIX_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );
    })
    .await;
}

#[::fuchsia::test]
async fn negative_fast_path_zero_rare_data_allocation() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);

        // Cached regular file: cold negative read sets NO_ACCESS_ACL via CAS without
        // allocating FsNodeRareData; subsequent reads hit fast path with 0 backing calls.
        let file_state = MockCachedState::new();
        let file_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(file_state.clone()),
            mode!(IFREG, 0o644),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        assert_eq!(file_node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(file_state.get_default_calls.load(Ordering::SeqCst), 0);
        assert!(file_node.rare_data.get().is_none());

        assert_eq!(file_node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(file_state.get_access_calls.load(Ordering::SeqCst), 1);
        assert!(file_node.has_no_access_acl());
        assert!(file_node.rare_data.get().is_none());

        assert_eq!(file_node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(file_state.get_access_calls.load(Ordering::SeqCst), 1);
        assert!(file_node.rare_data.get().is_none());

        // Cached directory negative read for Default also avoids rare_data allocation.
        let dir_state = MockCachedState::new();
        let dir_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(dir_state.clone()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(dir_node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(dir_state.get_default_calls.load(Ordering::SeqCst), 1);
        assert!(dir_node.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL));
        assert!(dir_node.rare_data.get().is_none());
        assert_eq!(dir_node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(dir_state.get_default_calls.load(Ordering::SeqCst), 1);

        // InMemory node with minimal access ACL or removal never allocates rare_data.
        let mem_node = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        let minimal = Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o600)));
        mem_node
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(minimal), false),
            )
            .expect("apply minimal access acl");
        assert_eq!(mem_node.info().mode, mode!(IFREG, 0o600));
        assert!(mem_node.has_no_access_acl());
        assert!(mem_node.rare_data.get().is_none());

        mem_node
            .apply_posix_acl_op(&current_task, PosixAclKind::Access, from_xattr_op(None, false))
            .expect("remove absent access acl");
        assert!(mem_node.rare_data.get().is_none());
    })
    .await;
}

#[::fuchsia::test]
async fn in_memory_apply_posix_acl_op_lifecycle() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let non_acl_fs = create_test_fs(&current_task, false);

        let dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o2700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let sentinel_ctime = UtcInstant::from_nanos(1);
        dir.update_info(|info| info.time_status_change = sentinel_ctime);

        // Extended access ACL with keep_sgid=false updates mode, clears ISGID, advances ctime.
        let acl = Arc::new(sample_extended_acl());
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .expect("set extended access");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o770));
        assert_ne!(dir.info().time_status_change, sentinel_ctime);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));

        // Minimal default ACL IS stored on directories.
        let min_default = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Default,
            from_xattr_op(Some(min_default.clone()), false),
        )
        .expect("set minimal default");
        assert_eq!(
            dir.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(min_default.clone()))
        );

        // forget_cached_posix_acls is a no-op on InMemory nodes.
        dir.forget_cached_posix_acls();
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(Some(min_default)));

        // Minimizing a previously present Access ACL transitions Present -> Absent once
        // HAS_POSIX_ACL_CACHE is set, updates mode, and sets NO_ACCESS_ACL.
        assert!(dir.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_POSIX_ACL_CACHE));
        let minimal_dir = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o700)));
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(minimal_dir), false),
        )
        .expect("minimize present access acl");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o700));
        assert!(dir.has_no_access_acl());
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));

        // Removing previously present Access and Default ACLs transitions Present -> Absent.
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .expect("re-set extended access");
        dir.apply_posix_acl_op(&current_task, PosixAclKind::Access, from_xattr_op(None, false))
            .expect("remove present access acl");
        assert!(dir.has_no_access_acl());
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));

        dir.apply_posix_acl_op(&current_task, PosixAclKind::Default, from_xattr_op(None, false))
            .expect("remove present default acl");
        assert!(dir.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));

        // FromXattr with keep_sgid=true preserves S_ISGID while updating mode bits.
        let sgid_dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o2700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        sgid_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), true),
            )
            .expect("set extended access preserving sgid");
        assert_eq!(sgid_dir.info().mode, mode!(IFDIR, 0o2770));
        assert_eq!(
            sgid_dir.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl.clone()))
        );

        // On a regular file with S_ISGID and no S_IXGRP (mandatory locking), turning on
        // S_IXGRP with keep_sgid=true must clear HAS_NO_PRIVILEGES via
        // update_has_no_privileges.
        let sgid_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o2640),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::HAS_NO_PRIVILEGES,
        );
        assert!(sgid_file.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_NO_PRIVILEGES));
        sgid_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), true),
            )
            .expect("set extended access turning on S_IXGRP with keep_sgid");
        assert_eq!(sgid_file.info().mode, mode!(IFREG, 0o2770));
        assert!(!sgid_file.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_NO_PRIVILEGES));
        assert_eq!(
            sgid_file.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl.clone()))
        );

        // OnCreate populates cache without modifying mode or ctime.
        let file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o640),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        file.update_info(|info| info.time_status_change = sentinel_ctime);
        file.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::OnCreate { acl: acl.clone() },
        )
        .expect("on_create");
        assert_eq!(file.info().mode, mode!(IFREG, 0o640));
        assert_eq!(file.info().time_status_change, sentinel_ctime);
        assert_eq!(file.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));

        // OnCreate with a minimal Access ACL avoids rare_data allocation and keeps NO_ACCESS_ACL.
        let min_create_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o640),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        let minimal_file_acl = Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o640)));
        min_create_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl: minimal_file_acl },
            )
            .expect("on_create minimal access acl");
        assert!(min_create_file.rare_data.get().is_none());
        assert!(min_create_file.has_no_access_acl());
        assert_eq!(min_create_file.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));

        // Non-directory Default: Some/OnCreate -> EACCES, FromXattr(None) -> Ok(()).
        assert_eq!(
            file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                from_xattr_op(Some(acl.clone()), false),
            ),
            error!(EACCES)
        );
        assert_eq!(
            file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                PosixAclSetOp::OnCreate { acl: acl.clone() },
            ),
            error!(EACCES)
        );
        assert_eq!(
            file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                from_xattr_op(None, false),
            ),
            Ok(())
        );

        // F_SEAL_EXEC blocks changing execute bits via FromXattr, while permitting unchanged
        // execute bits.
        let sealed = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o640),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        sealed.write_guard_state.lock().enable_sealing(SealFlags::NO_EXEC);
        assert_eq!(
            sealed.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            ),
            error!(EPERM)
        );
        assert!(sealed.has_no_access_acl());

        let no_exec_extended = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RW),
                entry(PosixAclTag::User(2000), R),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Mask, R),
                entry(PosixAclTag::Other, R),
            ])
            .unwrap(),
        );
        sealed
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(no_exec_extended.clone()), false),
            )
            .expect("F_SEAL_EXEC permits unchanged execute bits");
        assert_eq!(sealed.info().mode, mode!(IFREG, 0o644));
        assert_eq!(
            sealed.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(no_exec_extended))
        );

        // ops().validate_update_attributes() errors propagate without mutating mode or cache.
        let reject_attr_file = make_node(
            &acl_fs,
            RejectAttrUpdateInMemoryNodeOps,
            mode!(IFREG, 0o600),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            reject_attr_file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            ),
            error!(EIO)
        );
        assert_eq!(reject_attr_file.info().mode, mode!(IFREG, 0o600));
        assert!(reject_attr_file.has_no_access_acl());

        // Non-ACL FS, IS_PRIVATE nodes, and symlinks return ENOTSUP.
        let non_acl_file = make_node(
            &non_acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            non_acl_file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(None, false),
            ),
            error!(ENOTSUP)
        );

        let private_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::IS_PRIVATE,
        );
        assert_eq!(
            private_file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(None, false),
            ),
            error!(ENOTSUP)
        );

        let symlink = make_node(
            &acl_fs,
            InMemorySymlinkOps,
            mode!(IFLNK, 0o777),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            symlink.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(None, false),
            ),
            error!(ENOTSUP)
        );
    })
    .await;
}

#[::fuchsia::test]
async fn cached_policy_reads_caching_and_forget() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let non_acl_fs = create_test_fs(&current_task, false);
        let state = MockCachedState::new();
        let acl_v1 = Arc::new(sample_extended_acl());
        let default_v1 = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        *state.access.lock() = Some(acl_v1.clone());
        *state.default.lock() = Some(default_v1.clone());

        let dir = make_node(
            &acl_fs,
            MockCachedNodeOps::new(state.clone()),
            mode!(IFDIR, 0o770),
            FsCred::root(),
            FsNodeFlags::empty(),
        );

        // ops().get_posix_acl() errors propagate without caching Absent or setting NO_*_ACL.
        *state.next_get_error.lock() = Some(errno!(EIO));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), error!(EIO));
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 1);
        assert!(!dir.has_no_access_acl());

        // Cold hit caches acl_v1; second read does not hit backing storage.
        assert_eq!(
            dir.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl_v1.clone()))
        );
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 2);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v1)));
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 2);

        // Default ACL error propagation and caching on directories.
        *state.next_get_error.lock() = Some(errno!(EIO));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Default), error!(EIO));
        assert_eq!(state.get_default_calls.load(Ordering::SeqCst), 1);
        assert!(!dir.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL));

        assert_eq!(
            dir.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(default_v1.clone()))
        );
        assert_eq!(state.get_default_calls.load(Ordering::SeqCst), 2);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(Some(default_v1)));
        assert_eq!(state.get_default_calls.load(Ordering::SeqCst), 2);

        // Out-of-band updates + forget_cached_posix_acls force reload of both Access & Default.
        let acl_v2 = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(4000), R),
                entry(PosixAclTag::GroupObj, NONE),
                entry(PosixAclTag::Mask, R),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );
        let default_v2 = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o700)));
        *state.access.lock() = Some(acl_v2.clone());
        *state.default.lock() = Some(default_v2.clone());
        dir.forget_cached_posix_acls();
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v2)));
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 3);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(Some(default_v2)));
        assert_eq!(state.get_default_calls.load(Ordering::SeqCst), 3);

        // On Cached non-directories, forget_cached_posix_acls clears NO_ACCESS_ACL while
        // keeping NO_DEFAULT_ACL set so Default lookups never query backing storage.
        let file_state = MockCachedState::new();
        let file = make_node(
            &acl_fs,
            MockCachedNodeOps::new(file_state.clone()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(file.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert!(file.has_no_access_acl());
        file.forget_cached_posix_acls();
        assert!(!file.has_no_access_acl());
        assert!(file.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL));
        assert_eq!(file.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(file_state.get_default_calls.load(Ordering::SeqCst), 0);

        // forget_cached_posix_acls skips rare_data allocation on non-ACL, IS_PRIVATE, and
        // symlink nodes.
        let non_acl_node = make_node(
            &non_acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        non_acl_node.forget_cached_posix_acls();
        assert!(non_acl_node.rare_data.get().is_none());

        let private_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::IS_PRIVATE,
        );
        private_node.forget_cached_posix_acls();
        assert!(private_node.rare_data.get().is_none());

        let symlink_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFLNK, 0o777),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        symlink_node.forget_cached_posix_acls();
        assert!(symlink_node.rare_data.get().is_none());
    })
    .await;
}

#[::fuchsia::test]
async fn uncached_policy_delegates_every_call() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let state = UncachedState::new();
        let dir = make_node(
            &acl_fs,
            UncachedNodeOps::new(state.clone()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );

        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 2);
        assert!(dir.rare_data.get().is_none());

        let acl = Arc::new(sample_extended_acl());
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .expect("apply on uncached");
        assert_eq!(state.set_calls.lock().len(), 1);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
        assert_eq!(state.get_access_calls.load(Ordering::SeqCst), 4);

        // forget_cached_posix_acls is a no-op and never allocates rare_data on Uncached.
        dir.forget_cached_posix_acls();
        assert!(dir.rare_data.get().is_none());

        // Non-dir Default short-circuits to Ok(None) without calling ops.
        let file_state = UncachedState::new();
        let file = make_node(
            &acl_fs,
            UncachedNodeOps::new(file_state.clone()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(file.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert_eq!(file_state.get_default_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[::fuchsia::test]
async fn forget_fences_cold_read_before_and_after_cache_init() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2 = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(6000), RW),
                entry(PosixAclTag::GroupObj, NONE),
                entry(PosixAclTag::Mask, RW),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );

        let race_cold_access_read_against_forget =
            |node: &FsNodeHandle,
             state: &Arc<MockCachedState>,
             expected_stale: Option<Arc<PosixAcl>>,
             updated: Option<Arc<PosixAcl>>| {
                let entered = Arc::new(Barrier::new(2));
                let proceed = Arc::new(Barrier::new(2));
                *state.on_get_access_barrier.lock() = Some((entered.clone(), proceed.clone()));

                let node_bg = node.clone();
                let state_bg = state.clone();
                let updated_bg = updated.clone();
                let (done, req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |_task: &CurrentTask| {
                        entered.wait();
                        *state_bg.access.lock() = updated_bg;
                        node_bg.forget_cached_posix_acls();
                        proceed.wait();
                    })
                    .build_with_sync_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(req);

                assert_eq!(
                    node.get_posix_acl(&current_task, PosixAclKind::Access),
                    Ok(expected_stale)
                );
                done().expect("forget thread");
                assert!(!node.has_no_access_acl());
                assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(updated));
            };

        // Case 1: Cold negative read starts BEFORE HAS_POSIX_ACL_CACHE is set; concurrent
        // backing update + forget_cached_posix_acls() fences it so NO_ACCESS_ACL is NOT set.
        let state1 = MockCachedState::new();
        let node1 = make_node(
            &acl_fs,
            MockCachedNodeOps::new(state1.clone()),
            mode!(IFDIR, 0o700),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        race_cold_access_read_against_forget(&node1, &state1, None, Some(acl_v1.clone()));

        // Case 2: Cold positive read starts BEFORE HAS_POSIX_ACL_CACHE is set; concurrent
        // backing update + forget_cached_posix_acls() fences it so stale acl_v1 is NOT cached.
        let state2 = MockCachedState::new();
        *state2.access.lock() = Some(acl_v1.clone());
        let node2 = make_node(
            &acl_fs,
            MockCachedNodeOps::new(state2.clone()),
            mode!(IFDIR, 0o700),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        race_cold_access_read_against_forget(
            &node2,
            &state2,
            Some(acl_v1.clone()),
            Some(acl_v2.clone()),
        );

        // Case 3: Cold positive read after HAS_POSIX_ACL_CACHE is set raced against forget.
        node2.forget_cached_posix_acls();
        assert!(node2.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_POSIX_ACL_CACHE));
        race_cold_access_read_against_forget(&node2, &state2, Some(acl_v2), None);

        // Case 4: Cold negative read after HAS_POSIX_ACL_CACHE is set raced against forget
        // (None -> Some(acl_v1)) must neither set NO_ACCESS_ACL nor cache Absent.
        node2.forget_cached_posix_acls();
        assert!(node2.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_POSIX_ACL_CACHE));
        race_cold_access_read_against_forget(&node2, &state2, None, Some(acl_v1.clone()));

        // Case 5: Unconditional set_cached_posix_acl_absent(..., None) with
        // HAS_POSIX_ACL_CACHE set advances generation to fence a concurrent cold reader.
        node2.forget_cached_posix_acls();
        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state2.on_get_access_barrier.lock() = Some((entered.clone(), proceed.clone()));
        let node2_bg = node2.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |_task: &CurrentTask| {
                entered.wait();
                node2_bg.set_cached_posix_acl_absent(PosixAclKind::Access, None);
                proceed.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        assert_eq!(node2.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v1)));
        done().expect("unconditional absent thread");
        let calls_before = state2.get_access_calls.load(Ordering::SeqCst);
        assert!(node2.has_no_access_acl());
        assert_eq!(node2.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(state2.get_access_calls.load(Ordering::SeqCst), calls_before);
    })
    .await;
}

struct MockXattrState {
    xattrs: Mutex<HashMap<FsString, Vec<u8>>>,
    persisted_modes: Mutex<Vec<(FileMode, UtcInstant)>>,
    persisted_mode_changed: Mutex<Vec<bool>>,
    persist_attrs_proof_calls: LockGuarded<AtomicUsize, FsNodeInfo>,
    next_persist_ctime: Mutex<VecDeque<UtcInstant>>,
    get_xattr_calls: AtomicUsize,
    set_xattr_calls: AtomicUsize,
    remove_xattr_calls: AtomicUsize,
    last_get_xattr_max_size: AtomicUsize,
    fail_next_get_xattr: Mutex<Option<Errno>>,
    fail_next_persist_mode: Mutex<VecDeque<Result<(), Errno>>>,
    fail_next_set_xattr: Mutex<VecDeque<Result<(), Errno>>>,
    fail_next_remove_xattr: Mutex<Option<Errno>>,
    on_get_access_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
    on_set_access_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
    on_set_posix_acl_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
    on_persist_mode_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
}

impl MockXattrState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            xattrs: Mutex::new(HashMap::new()),
            persisted_modes: Mutex::new(Vec::new()),
            persisted_mode_changed: Mutex::new(Vec::new()),
            persist_attrs_proof_calls: LockGuarded::new(AtomicUsize::new(0)),
            next_persist_ctime: Mutex::new(VecDeque::new()),
            get_xattr_calls: AtomicUsize::new(0),
            set_xattr_calls: AtomicUsize::new(0),
            remove_xattr_calls: AtomicUsize::new(0),
            last_get_xattr_max_size: AtomicUsize::new(0),
            fail_next_get_xattr: Mutex::new(None),
            fail_next_persist_mode: Mutex::new(VecDeque::new()),
            fail_next_set_xattr: Mutex::new(VecDeque::new()),
            fail_next_remove_xattr: Mutex::new(None),
            on_get_access_barrier: Mutex::new(None),
            on_set_access_barrier: Mutex::new(None),
            on_set_posix_acl_barrier: Mutex::new(None),
            on_persist_mode_barrier: Mutex::new(None),
        })
    }
}

struct MockXattrNodeOps {
    state: Arc<MockXattrState>,
    cache_policy: PosixAclCachePolicy,
}

impl MockXattrNodeOps {
    fn new(state: Arc<MockXattrState>) -> Self {
        Self { state, cache_policy: PosixAclCachePolicy::Cached }
    }

    fn new_uncached(state: Arc<MockXattrState>) -> Self {
        Self { state, cache_policy: PosixAclCachePolicy::Uncached }
    }
}

impl FsNodeOps for MockXattrNodeOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        self.cache_policy
    }

    fn get_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        self.state.get_xattr_calls.fetch_add(1, Ordering::SeqCst);
        self.state.last_get_xattr_max_size.store(max_size, Ordering::SeqCst);
        // Mirror FuseNode::get_xattr's u32::try_from(max_size) check.
        if u32::try_from(max_size).is_err() {
            return error!(EINVAL);
        }
        if let Some(err) = self.state.fail_next_get_xattr.lock().take() {
            return Err(err);
        }
        let value = self.state.xattrs.lock().get(name).cloned();
        if name == PosixAclKind::Access.xattr_name() {
            let barrier = self.state.on_get_access_barrier.lock().take();
            if let Some((entered, proceed)) = barrier {
                entered.wait();
                proceed.wait();
            }
        }
        match value {
            Some(v) => Ok(ValueOrSize::Value(v.into_boxed_slice())),
            None => error!(ENODATA),
        }
    }

    fn set_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        value: &[u8],
        _op: XattrOp,
    ) -> Result<(), Errno> {
        self.state.set_xattr_calls.fetch_add(1, Ordering::SeqCst);
        if name == PosixAclKind::Access.xattr_name() {
            let barrier = self.state.on_set_access_barrier.lock().take();
            if let Some((entered, proceed)) = barrier {
                entered.wait();
                proceed.wait();
            }
        }
        let scripted = self.state.fail_next_set_xattr.lock().pop_front();
        if let Some(res) = scripted {
            res?;
        }
        self.state.xattrs.lock().insert(name.to_owned(), value.to_vec());
        Ok(())
    }

    fn remove_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<(), Errno> {
        self.state.remove_xattr_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = self.state.fail_next_remove_xattr.lock().take() {
            return Err(err);
        }
        match self.state.xattrs.lock().remove(name) {
            Some(_) => Ok(()),
            None => error!(ENODATA),
        }
    }

    fn get_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        node.xattr_get_posix_acl(current_task, kind)
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        let barrier = self.state.on_set_posix_acl_barrier.lock().take();
        if let Some((entered, proceed)) = barrier {
            entered.wait();
            proceed.wait();
        }
        node.xattr_set_posix_acl(current_task, kind, op, |info, mode_changed, info_write_proof| {
            let barrier = self.state.on_persist_mode_barrier.lock().take();
            if let Some((entered, proceed)) = barrier {
                entered.wait();
                proceed.wait();
            }
            let scripted = self.state.fail_next_persist_mode.lock().pop_front();
            if let Some(res) = scripted {
                res?;
            }
            self.state
                .persist_attrs_proof_calls
                .write(&info_write_proof)
                .fetch_add(1, Ordering::SeqCst);
            self.state.persisted_modes.lock().push((info.mode, info.time_status_change));
            self.state.persisted_mode_changed.lock().push(mode_changed);
            if let Some(next_ctime) = self.state.next_persist_ctime.lock().pop_front() {
                info.time_status_change = next_ctime;
            }
            Ok(())
        })
    }

    fn update_attributes(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        if has.contains(FsNodeAttrFlags::MODE) && node.fs().supports_posix_acl() {
            node.xattr_sync_posix_acl_on_chmod(current_task, info.mode, info_write_proof, || Ok(()))
        } else {
            Ok(())
        }
    }
}

fn make_xattr_node(fs: &FileSystemHandle, mode: FileMode) -> (FsNodeHandle, Arc<MockXattrState>) {
    let state = MockXattrState::new();
    let node = make_node(
        fs,
        MockXattrNodeOps::new(state.clone()),
        mode,
        FsCred::root(),
        FsNodeFlags::empty(),
    );
    (node, state)
}

fn make_uncached_xattr_node(
    fs: &FileSystemHandle,
    mode: FileMode,
) -> (FsNodeHandle, Arc<MockXattrState>) {
    let state = MockXattrState::new();
    let node = make_node(
        fs,
        MockXattrNodeOps::new_uncached(state.clone()),
        mode,
        FsCred::root(),
        FsNodeFlags::empty(),
    );
    (node, state)
}

fn sample_non_exec_extended_acl() -> PosixAcl {
    PosixAcl::new(vec![
        entry(PosixAclTag::UserObj, RW),
        entry(PosixAclTag::User(2000), R),
        entry(PosixAclTag::GroupObj, NONE),
        entry(PosixAclTag::Mask, R),
        entry(PosixAclTag::Other, NONE),
    ])
    .unwrap()
}

fn sample_alt_extended_acl() -> PosixAcl {
    PosixAcl::new(vec![
        entry(PosixAclTag::UserObj, RWX),
        entry(PosixAclTag::User(5000), R),
        entry(PosixAclTag::GroupObj, NONE),
        entry(PosixAclTag::Mask, R),
        entry(PosixAclTag::Other, NONE),
    ])
    .unwrap()
}

#[::fuchsia::test]
async fn xattr_helpers_cold_read_set_ctime_and_minimize() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);

        // Cold negative read passes XATTR_SIZE_MAX (fits u32 for FUSE) and maps ENODATA.
        let state = MockXattrState::new();
        let dir = make_node(
            &acl_fs,
            MockXattrNodeOps::new(state.clone()),
            mode!(IFDIR, 0o2700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.last_get_xattr_max_size.load(Ordering::SeqCst), XATTR_SIZE_MAX as usize);
        assert!(dir.has_no_access_acl());
        assert!(dir.rare_data.get().is_none());

        // FromXattr extended ACL advances ctime BEFORE calling persist_mode(&new_info).
        let sentinel_ctime = UtcInstant::from_nanos(1);
        dir.update_info(|info| info.time_status_change = sentinel_ctime);
        let acl = Arc::new(sample_extended_acl());
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .expect("xattr set extended access");

        assert_eq!(dir.info().mode, mode!(IFDIR, 0o770));
        let ctime = dir.info().time_status_change;
        assert_ne!(ctime, sentinel_ctime);
        {
            let persisted = state.persisted_modes.lock();
            assert_eq!(persisted.len(), 1);
            assert_eq!(persisted[0].0, mode!(IFDIR, 0o770));
            assert_eq!(persisted[0].1, ctime);
            assert_ne!(persisted[0].1, sentinel_ctime);
        }
        assert_eq!(state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));
        // Warm cache hit: no extra get_xattr call.
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), 1);

        // FromXattr minimal Access ACL removes backing xattr and sets NO_ACCESS_ACL.
        let minimal = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(minimal), true),
        )
        .expect("xattr set minimal access");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o750));
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 2);
        assert!(!state.xattrs.lock().contains_key(PosixAclKind::Access.xattr_name()));
        assert!(dir.has_no_access_acl());

        // Removing an already-absent xattr ignores ENODATA, does not invoke `persist_attrs`
        // when `mode_changed == false` and `!fs_manages_timestamps()`, and advances ctime strictly
        // past a future timestamp.
        let future_ctime =
            UtcInstant::from_nanos(utc::utc_now().into_nanos().saturating_add(60_000_000_000));
        dir.update_info(|info| info.time_status_change = future_ctime);
        dir.apply_posix_acl_op(&current_task, PosixAclKind::Access, from_xattr_op(None, false))
            .expect("remove absent xattr");
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), 2);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 2);
        assert!(dir.has_no_access_acl());
        assert_eq!(
            dir.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
        );

        // On a regular file with S_ISGID and no S_IXGRP (mandatory locking), turning on
        // S_IXGRP with keep_sgid=true preserves S_ISGID and clears HAS_NO_PRIVILEGES via
        // update_has_no_privileges.
        let sgid_state = MockXattrState::new();
        let sgid_file = make_node(
            &acl_fs,
            MockXattrNodeOps::new(sgid_state.clone()),
            mode!(IFREG, 0o2640),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::HAS_NO_PRIVILEGES,
        );
        assert!(sgid_file.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_NO_PRIVILEGES));
        sgid_file.update_info(|info| info.time_status_change = future_ctime);
        sgid_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), true),
            )
            .expect("xattr set extended access turning on S_IXGRP with keep_sgid");
        assert_eq!(sgid_file.info().mode, mode!(IFREG, 0o2770));
        assert!(!sgid_file.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_NO_PRIVILEGES));
        assert_eq!(
            sgid_file.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
        );
        assert_eq!(sgid_file.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_on_create_minimal_access_fast_path() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let sentinel_ctime = UtcInstant::from_nanos(1);
        let (new_file, min_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o640));
        new_file.update_info(|info| info.time_status_change = sentinel_ctime);

        let minimal_file = Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o640)));
        new_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl: minimal_file },
            )
            .expect("on_create minimal access");
        assert!(new_file.has_no_access_acl());
        assert!(new_file.rare_data.get().is_none());
        assert_eq!(min_state.set_xattr_calls.load(Ordering::SeqCst), 0);
        assert_eq!(min_state.remove_xattr_calls.load(Ordering::SeqCst), 0);
        assert!(min_state.persisted_modes.lock().is_empty());
        assert_eq!(new_file.info().time_status_change, sentinel_ctime);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_on_create_extended_access_and_default() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let sentinel_ctime = UtcInstant::from_nanos(1);
        let acl = Arc::new(sample_extended_acl());
        let (new_dir, ext_state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o770));
        new_dir.update_info(|info| info.time_status_change = sentinel_ctime);

        new_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl: acl.clone() },
            )
            .expect("on_create extended access");
        let min_default = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        new_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                PosixAclSetOp::OnCreate { acl: min_default.clone() },
            )
            .expect("on_create minimal default");
        assert!(ext_state.persisted_modes.lock().is_empty());
        assert_eq!(new_dir.info().time_status_change, sentinel_ctime);
        assert_eq!(ext_state.set_xattr_calls.load(Ordering::SeqCst), 2);
        assert_eq!(new_dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
        assert_eq!(
            new_dir.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(min_default))
        );
        assert_eq!(ext_state.get_xattr_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_fs_manages_timestamps() {
    spawn_kernel_and_run(async |current_task| {
        let managed_fs =
            create_test_fs_with_timestamps(&current_task, true, TimestampPolicy::FilesystemManaged);
        let sentinel_ctime = UtcInstant::from_nanos(1);
        let acl = Arc::new(sample_extended_acl());
        let same_mode_acl = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(4000), RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Mask, RWX),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );
        let (managed_file, managed_state) = make_xattr_node(&managed_fs, mode!(IFREG, 0o600));
        assert!(managed_file.fs_manages_timestamps());
        managed_file.update_info(|info| info.time_status_change = sentinel_ctime);

        // OnCreate never calls `persist_attrs` even when `fs_manages_timestamps()` is true.
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl: acl.clone() },
            )
            .expect("managed timestamps on-create");
        assert!(managed_state.persisted_modes.lock().is_empty());
        assert_eq!(managed_state.persist_attrs_proof_calls.load(Ordering::SeqCst), 0);
        assert_eq!(managed_file.info().time_status_change, sentinel_ctime);

        // Mode-changing `FromXattr`: callback sees `sentinel_ctime` (not `utc::utc_now()`) with
        // `mode_changed == true`; when the callback does not advance `ctime`, `xattr_set_posix_acl`
        // enforces monotonic `+1ns` advance atomically under `info.write()`.
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            )
            .expect("managed timestamps mode-changing xattr set");
        assert_eq!(managed_file.info().mode, mode!(IFREG, 0o770));
        assert_eq!(managed_file.info().time_status_change, UtcInstant::from_nanos(2));
        assert_eq!(
            managed_state.persisted_modes.lock().as_slice(),
            &[(mode!(IFREG, 0o770), sentinel_ctime)]
        );
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true]);
        assert_eq!(managed_state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);

        // Mode-preserving `FromXattr`: callback is invoked with `mode_changed == false` and its
        // refreshed `time_status_change` is committed atomically with the ACL cache.
        let backing_ctime = UtcInstant::from_nanos(500);
        managed_state.next_persist_ctime.lock().push_back(backing_ctime);
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(same_mode_acl.clone()), false),
            )
            .expect("managed timestamps mode-preserving xattr set");
        assert_eq!(managed_file.info().mode, mode!(IFREG, 0o770));
        assert_eq!(managed_file.info().time_status_change, backing_ctime);
        assert_eq!(
            managed_file.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(same_mode_acl))
        );
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true, false]);
        assert_eq!(managed_state.persist_attrs_proof_calls.load(Ordering::SeqCst), 2);

        // Mode-preserving removal (`acl: None`): callback runs with `mode_changed == false` and
        // advances `ctime` monotonically when the callback returns a non-advancing timestamp.
        managed_state.next_persist_ctime.lock().push_back(UtcInstant::from_nanos(100));
        managed_file
            .apply_posix_acl_op(&current_task, PosixAclKind::Access, from_xattr_op(None, false))
            .expect("managed timestamps mode-preserving xattr remove");
        assert_eq!(managed_file.info().time_status_change, UtcInstant::from_nanos(501));
        assert!(managed_file.has_no_access_acl());
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true, false, false]);
        assert_eq!(managed_state.persist_attrs_proof_calls.load(Ordering::SeqCst), 3);

        // Under `SkipWriteUpdates`, `fs_manages_timestamps()` is false, so mode-preserving
        // `FromXattr` updates advance `ctime` in VFS without invoking `persist_attrs`.
        let skip_write_fs =
            create_test_fs_with_timestamps(&current_task, true, TimestampPolicy::SkipWriteUpdates);
        let (skip_write_dir, skip_write_state) =
            make_xattr_node(&skip_write_fs, mode!(IFDIR, 0o755));
        assert!(!skip_write_dir.fs_manages_timestamps());
        skip_write_dir.update_info(|info| info.time_status_change = sentinel_ctime);
        skip_write_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                from_xattr_op(Some(acl), false),
            )
            .expect("skip write updates default xattr set");
        assert!(skip_write_state.persisted_modes.lock().is_empty());
        assert!(skip_write_dir.info().time_status_change > sentinel_ctime);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_fs_manages_timestamps_mode_preserving_rollback() {
    spawn_kernel_and_run(async |current_task| {
        let managed_fs =
            create_test_fs_with_timestamps(&current_task, true, TimestampPolicy::FilesystemManaged);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2_same_mode = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(4000), RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Mask, RWX),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );
        let (node, state) = make_xattr_node(&managed_fs, mode!(IFREG, 0o600));
        node.update_info(|info| info.time_status_change = UtcInstant::from_nanos(10));
        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl_v1.clone()), false),
        )
        .expect("seed acl_v1");
        let ctime_after_seed = node.info().time_status_change;
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);

        // 1. Mode-preserving `Some(acl)` failure in `persist_attrs(..., false)` rolls back xattr
        // and leaves cached ACL, `time_status_change`, and `LockGuarded` counter unchanged.
        state.fail_next_persist_mode.lock().push_back(error!(ENOSPC));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl_v2_same_mode), false),
            ),
            error!(ENOSPC)
        );
        assert_eq!(node.info().time_status_change, ctime_after_seed);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).cloned(),
            Some(acl_v1.to_xattr())
        );
        assert_eq!(
            node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl_v1.clone()))
        );

        // 2. Mode-preserving `None` (`removexattr`) failure in `persist_attrs(..., false)` aborts
        // before calling `remove_xattr`, keeping xattr, cache, `time_status_change`, and counter
        // intact.
        let removes_before = state.remove_xattr_calls.load(Ordering::SeqCst);
        state.fail_next_persist_mode.lock().push_back(error!(ENOSPC));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(None, false),
            ),
            error!(ENOSPC)
        );
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), removes_before);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);
        assert_eq!(node.info().time_status_change, ctime_after_seed);
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).cloned(),
            Some(acl_v1.to_xattr())
        );
        assert_eq!(
            node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl_v1.clone()))
        );

        // 3. Mode-preserving `None` (`removexattr`) where `persist_attrs(..., false)` succeeds
        // and `remove_xattr` fails does NOT re-invoke `persist_attrs` for rollback
        // (`mode_changed == false`), so the `LockGuarded` update remains applied once.
        *state.fail_next_remove_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(None, false),
            ),
            error!(EIO)
        );
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 2);
        assert_eq!(node.info().time_status_change, ctime_after_seed);
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).cloned(),
            Some(acl_v1.to_xattr())
        );
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v1)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_exec_seal() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (sealed_file, sealed_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        sealed_file.write_guard_state.lock().enable_sealing(SealFlags::NO_EXEC);

        assert_eq!(
            sealed_file.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl), false),
            ),
            error!(EPERM)
        );
        assert_eq!(sealed_file.info().mode, mode!(IFREG, 0o600));
        assert_eq!(sealed_state.set_xattr_calls.load(Ordering::SeqCst), 0);
        assert_eq!(sealed_state.remove_xattr_calls.load(Ordering::SeqCst), 0);
        assert!(sealed_state.persisted_modes.lock().is_empty());

        // Non-exec ACL change succeeds even under F_SEAL_EXEC.
        let non_exec_acl = Arc::new(sample_non_exec_extended_acl());
        sealed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(non_exec_acl), false),
            )
            .expect("non-exec ACL change allowed under F_SEAL_EXEC");
        assert_eq!(sealed_file.info().mode, mode!(IFREG, 0o640));
        assert_eq!(sealed_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sealed_state.persisted_modes.lock().len(), 1);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_uncached_policy() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let (uncached_file, uncached_state) =
            make_uncached_xattr_node(&acl_fs, mode!(IFREG, 0o640));
        assert!(
            uncached_file.flags.load(Ordering::Acquire).contains(FsNodeFlags::DONT_CACHE_POSIX_ACL)
        );

        uncached_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl: Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o640))) },
            )
            .expect("uncached on_create minimal");
        assert!(!uncached_file.has_no_access_acl());
        assert!(uncached_file.rare_data.get().is_none());
        assert_eq!(uncached_state.set_xattr_calls.load(Ordering::SeqCst), 0);
        assert_eq!(uncached_state.remove_xattr_calls.load(Ordering::SeqCst), 0);
        assert!(uncached_state.persisted_modes.lock().is_empty());

        let uncached_acl = Arc::new(sample_extended_acl());
        uncached_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(uncached_acl.clone()), false),
            )
            .expect("uncached from_xattr extended");
        assert_eq!(uncached_file.info().mode, mode!(IFREG, 0o770));
        assert!(!uncached_file.has_no_access_acl());
        assert!(uncached_file.rare_data.get().is_none());
        assert_eq!(uncached_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(uncached_state.persisted_modes.lock().len(), 1);
        assert_eq!(
            uncached_file.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(uncached_acl))
        );
        assert!(!uncached_file.has_no_access_acl());
        assert!(uncached_file.rare_data.get().is_none());
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_mode_preserving_set() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let sentinel_ctime = UtcInstant::from_nanos(1);
        let (mp_dir, mp_state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o770));

        let mode_preserving_access = Arc::new(sample_extended_acl());
        mp_dir.update_info(|info| info.time_status_change = sentinel_ctime);
        mp_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(mode_preserving_access.clone()), false),
            )
            .expect("mode-preserving extended access set");
        assert_eq!(mp_dir.info().mode, mode!(IFDIR, 0o770));
        assert_ne!(mp_dir.info().time_status_change, sentinel_ctime);
        assert!(mp_state.persisted_modes.lock().is_empty());
        assert_eq!(mp_state.get_xattr_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mp_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            mp_dir.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(mode_preserving_access))
        );
        assert_eq!(mp_state.get_xattr_calls.load(Ordering::SeqCst), 0);

        let default_acl = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        mp_dir.update_info(|info| info.time_status_change = sentinel_ctime);
        mp_dir
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Default,
                from_xattr_op(Some(default_acl.clone()), false),
            )
            .expect("default acl set");
        assert_ne!(mp_dir.info().time_status_change, sentinel_ctime);
        assert!(mp_state.persisted_modes.lock().is_empty());
        assert_eq!(mp_state.get_xattr_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mp_state.set_xattr_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            mp_dir.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(default_acl))
        );
        assert_eq!(mp_state.get_xattr_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_set_xattr_failure_skips_persist_mode() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));

        // Warm to Absent via the allocation-free cold `get_posix_acl` fast path.
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert!(node.has_no_access_acl());
        assert!(node.rare_data.get().is_none());

        // set_xattr runs BEFORE persist_mode, so ENOSPC skips persist_mode and restores
        // NO_ACCESS_ACL via guard Drop.
        state.fail_next_set_xattr.lock().push_back(error!(ENOSPC));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl), false),
            ),
            error!(ENOSPC)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        assert!(state.persisted_modes.lock().is_empty());
        assert!(node.has_no_access_acl());
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_persist_mode_failure_rolls_back_new_xattr() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert!(node.has_no_access_acl());

        // set_xattr succeeds, persist_mode fails, and remove_xattr rollback succeeds.
        let removes_before = state.remove_xattr_calls.load(Ordering::SeqCst);
        state.fail_next_persist_mode.lock().push_back(error!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl), false),
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), removes_before + 1);
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 0);
        assert!(!state.xattrs.lock().contains_key(PosixAclKind::Access.xattr_name()));
        assert!(node.has_no_access_acl());
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_persist_mode_failure_rollback_error_invalidates_cache() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert!(node.has_no_access_acl());

        // set_xattr succeeds, persist_mode fails, AND xattr rollback fails -> info.mode stays
        // unchanged and cache is invalidated so the next read reloads from backing storage.
        state.fail_next_persist_mode.lock().push_back(error!(EIO));
        *state.fail_next_remove_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        assert!(!node.has_no_access_acl());
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_persist_mode_failure_rolls_back_replaced_xattr() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let acl_alt = Arc::new(sample_non_exec_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));

        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .unwrap();
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));

        state.fail_next_persist_mode.lock().push_back(error!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl_alt), false),
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).map(|v| v.as_slice()),
            Some(acl.to_xattr().as_slice())
        );
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_minimize_remove_xattr_failure_rollback() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .unwrap();
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 1);

        // Minimization runs persist_mode FIRST (fail-closed), then remove_xattr.
        // Successful mode rollback on remove_xattr EIO invokes `persist_attrs` a second time,
        // restores mode, and keeps cache intact.
        let minimal_640 = Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o640)));
        state.persisted_modes.lock().clear();
        *state.fail_next_remove_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(minimal_640.clone()), false),
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 3);
        {
            let persisted = state.persisted_modes.lock();
            assert_eq!(persisted.len(), 2);
            assert_eq!(persisted[0].0, mode!(IFREG, 0o640));
            assert_eq!(persisted[1].0, mode!(IFREG, 0o770));
        }
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));

        // remove_xattr failure AND persist_mode rollback failure: in-memory info.mode adopts
        // persisted new_info, advances ctime strictly past prev_ctime even if `persist_attrs`
        // left it unadvanced, and invalidates the cache to force reload.
        let prev_ctime = UtcInstant::from_nanos(100);
        node.update_info(|info| info.time_status_change = prev_ctime);
        state.next_persist_ctime.lock().push_back(prev_ctime);
        state.fail_next_persist_mode.lock().extend([Ok(()), error!(EIO)]);
        *state.fail_next_remove_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(minimal_640), false),
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o640));
        assert_eq!(
            node.info().time_status_change,
            UtcInstant::from_nanos(prev_ctime.into_nanos() + 1)
        );
        assert_eq!(state.persist_attrs_proof_calls.load(Ordering::SeqCst), 4);
        assert!(!node.has_no_access_acl());
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_helpers_overwrite_corrupt_and_unsupported_xattr() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());

        // If persist_mode fails while overwriting an unsupported-version (ENOTSUP) xattr,
        // skip xattr rollback and invalidate cache so the next read observes the persisted ACL.
        let (bad_node, bad_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        bad_state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), vec![99, 0, 0, 0]);
        bad_state.fail_next_persist_mode.lock().push_back(error!(EIO));
        assert_eq!(
            bad_node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            ),
            error!(EIO)
        );
        assert_eq!(bad_node.info().mode, mode!(IFREG, 0o600));
        assert_eq!(bad_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(bad_state.remove_xattr_calls.load(Ordering::SeqCst), 0);
        let reads_before = bad_state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(
            bad_node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl.clone()))
        );
        assert_eq!(bad_state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);

        // Overwriting a malformed (EINVAL) xattr succeeds when persist_mode succeeds.
        let (corrupt_node, corrupt_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        corrupt_state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), vec![1, 2, 3]);
        corrupt_node
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl.clone()), false),
            )
            .expect("mode-changing setxattr overwrites malformed backing ACL");
        assert_eq!(corrupt_node.info().mode, mode!(IFREG, 0o770));
        assert_eq!(corrupt_node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_sync_posix_acl_on_chmod_noop_and_update() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());

        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o644));
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert!(node.has_no_access_acl());

        // No-op when `NO_ACCESS_ACL` is set.
        {
            let info = node.info.write();
            node.xattr_sync_posix_acl_on_chmod(
                &current_task,
                mode!(IFREG, 0o600),
                WriteProofToken::from(&info),
                || Ok(()),
            )
            .expect("chmod no-op on NO_ACCESS_ACL");
        }
        assert_eq!(state.set_xattr_calls.load(Ordering::SeqCst), 0);

        // Install extended ACL (mode 0o770: user=rwx, mask=rwx, other=---).
        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .unwrap();
        let sets_before = state.set_xattr_calls.load(Ordering::SeqCst);

        // Same permission bits -> no xattr write.
        {
            let info = node.info.write();
            node.xattr_sync_posix_acl_on_chmod(
                &current_task,
                mode!(IFREG, 0o770),
                WriteProofToken::from(&info),
                || Ok(()),
            )
            .expect("chmod unchanged");
        }
        assert_eq!(state.set_xattr_calls.load(Ordering::SeqCst), sets_before);

        // Successful chmod sync to 0o754 updates mask to r-x and other to r--.
        let mut expected_754 = (*acl).clone();
        expected_754.chmod(mode!(IFREG, 0o754));
        let expected_754 = Arc::new(expected_754);
        {
            let info = node.info.write();
            node.xattr_sync_posix_acl_on_chmod(
                &current_task,
                mode!(IFREG, 0o754),
                WriteProofToken::from(&info),
                || Ok(()),
            )
            .expect("chmod sync to 0o754");
        }
        assert_eq!(state.set_xattr_calls.load(Ordering::SeqCst), sets_before + 1);
        assert_eq!(
            node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(expected_754.clone()))
        );
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).map(|v| v.as_slice()),
            Some(expected_754.to_xattr().as_slice())
        );
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_sync_posix_acl_on_chmod_failure_and_rollback() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o644));
        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl.clone()), false),
        )
        .unwrap();

        // `set_xattr` fails before `persist_attrs` -> `persist_attrs` is not invoked and cache
        // retains the prior ACL.
        state.fail_next_set_xattr.lock().push_back(error!(ENOSPC));
        let mut persist_attrs_called = false;
        {
            let info = node.info.write();
            assert_eq!(
                node.xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o754),
                    WriteProofToken::from(&info),
                    || {
                        persist_attrs_called = true;
                        Ok(())
                    },
                ),
                error!(ENOSPC)
            );
        }
        assert!(!persist_attrs_called);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));

        // `persist_attrs` fails, xattr rollback succeeds: backing and cache stay at `acl`.
        {
            let info = node.info.write();
            assert_eq!(
                node.xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o700),
                    WriteProofToken::from(&info),
                    || error!(EIO),
                ),
                error!(EIO)
            );
        }
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).map(|v| v.as_slice()),
            Some(acl.to_xattr().as_slice())
        );

        // `persist_attrs` fails AND xattr rollback fails: cache invalidated so next read reloads
        // the persisted 0o700 xattr from backing storage.
        let mut expected_700 = (*acl).clone();
        expected_700.chmod(mode!(IFREG, 0o700));
        let expected_700 = Arc::new(expected_700);
        state.fail_next_set_xattr.lock().extend([Ok(()), error!(EIO)]);
        {
            let info = node.info.write();
            assert_eq!(
                node.xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o700),
                    WriteProofToken::from(&info),
                    || error!(EIO),
                ),
                error!(EIO)
            );
        }
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(expected_700)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_sync_posix_acl_on_chmod_cold_cached_and_uncached() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl = Arc::new(sample_extended_acl());
        let mut expected_754 = (*acl).clone();
        expected_754.chmod(mode!(IFREG, 0o754));
        let expected_754 = Arc::new(expected_754);

        // 1. Cold `Cached` node without any backing ACL (`ENODATA` -> `Ok(None)` fallthrough)
        // runs `persist_attrs` with 0 `set_xattr` calls and caches `NO_ACCESS_ACL`.
        let (absent_node, absent_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o644));
        assert!(!absent_node.has_no_access_acl());
        let mut persist_attrs_called = false;
        {
            let info = absent_node.info.write();
            absent_node
                .xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o600),
                    WriteProofToken::from(&info),
                    || {
                        persist_attrs_called = true;
                        Ok(())
                    },
                )
                .expect("cold absent chmod sync");
        }
        assert!(persist_attrs_called);
        assert_eq!(absent_state.get_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(absent_state.set_xattr_calls.load(Ordering::SeqCst), 0);
        assert!(absent_node.has_no_access_acl());

        // 2. Cold `Cached` node with a backing ACL fetches it, updates the backing xattr,
        // invokes `persist_attrs`, and warms the cache.
        let (cold_node, cold_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o770));
        cold_state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl.to_xattr().into());
        assert!(cold_node.rare_data.get().is_none());
        {
            let info = cold_node.info.write();
            cold_node
                .xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o754),
                    WriteProofToken::from(&info),
                    || Ok(()),
                )
                .expect("cold cached chmod sync");
        }
        assert_eq!(cold_state.get_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cold_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            cold_state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).map(|v| v.as_slice()),
            Some(expected_754.to_xattr().as_slice())
        );
        // Cache is now warm: no second `get_xattr` call.
        assert_eq!(
            cold_node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(expected_754.clone()))
        );
        assert_eq!(cold_state.get_xattr_calls.load(Ordering::SeqCst), 1);

        // 3. `Uncached` (`DONT_CACHE_POSIX_ACL`) xattr-backed node still reads and updates the
        // backing xattr without allocating `rare_data`.
        let (uncached_node, uncached_state) =
            make_uncached_xattr_node(&acl_fs, mode!(IFREG, 0o770));
        uncached_state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl.to_xattr().into());
        assert!(
            uncached_node.flags.load(Ordering::Acquire).contains(FsNodeFlags::DONT_CACHE_POSIX_ACL)
        );
        {
            let info = uncached_node.info.write();
            uncached_node
                .xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o754),
                    WriteProofToken::from(&info),
                    || Ok(()),
                )
                .expect("uncached chmod sync");
        }
        assert_eq!(uncached_state.get_xattr_calls.load(Ordering::SeqCst), 1);
        assert_eq!(uncached_state.set_xattr_calls.load(Ordering::SeqCst), 1);
        assert!(uncached_node.rare_data.get().is_none());
        assert_eq!(
            uncached_state
                .xattrs
                .lock()
                .get(PosixAclKind::Access.xattr_name())
                .map(|v| v.as_slice()),
            Some(expected_754.to_xattr().as_slice())
        );
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_get_xattr_error_passthrough_and_abort() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2 = Arc::new(sample_alt_extended_acl());

        // 1. `xattr_get_posix_acl` passes non-`ENODATA` (`EIO`) errors through without setting
        // `NO_ACCESS_ACL`.
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        *state.fail_next_get_xattr.lock() = Some(errno!(EIO));
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), error!(EIO));
        assert!(!node.has_no_access_acl());

        // 2. `xattr_set_posix_acl` aborts early when capturing `previous_acl` hits `EIO`,
        // without overwriting the backing xattr or invoking `persist_mode`.
        let (set_node, set_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o600));
        set_state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl_v1.to_xattr().into());
        *set_state.fail_next_get_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            set_node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl_v2), false),
            ),
            error!(EIO)
        );
        assert_eq!(set_state.set_xattr_calls.load(Ordering::SeqCst), 0);
        assert!(set_state.persisted_modes.lock().is_empty());
        assert_eq!(
            set_state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).map(|v| v.as_slice()),
            Some(acl_v1.to_xattr().as_slice())
        );

        // 3. `xattr_sync_posix_acl_on_chmod` propagates `get_posix_acl` `EIO` without calling
        // `persist_attrs` or `set_xattr`.
        let (chmod_node, chmod_state) = make_xattr_node(&acl_fs, mode!(IFREG, 0o770));
        *chmod_state.fail_next_get_xattr.lock() = Some(errno!(EIO));
        let mut persist_attrs_called = false;
        {
            let info = chmod_node.info.write();
            assert_eq!(
                chmod_node.xattr_sync_posix_acl_on_chmod(
                    &current_task,
                    mode!(IFREG, 0o754),
                    WriteProofToken::from(&info),
                    || {
                        persist_attrs_called = true;
                        Ok(())
                    },
                ),
                error!(EIO)
            );
        }
        assert!(!persist_attrs_called);
        assert_eq!(chmod_state.set_xattr_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

/// Releases a paired test barrier on drop so a background-thread panic does not leave the main
/// thread blocked inside `MockXattrNodeOps` until timeout.
struct BarrierReleaseGuard(Arc<Barrier>);

impl Drop for BarrierReleaseGuard {
    fn drop(&mut self) {
        self.0.wait();
    }
}

#[::fuchsia::test]
async fn xattr_concurrency_cold_negative_read_races_with_set() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o700));

        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state.on_get_access_barrier.lock() = Some((entered.clone(), proceed.clone()));

        let node_bg = node.clone();
        let acl_v1_bg = acl_v1.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                entered.wait();
                let _release = BarrierReleaseGuard(proceed);
                node_bg
                    .apply_posix_acl_op(
                        task,
                        PosixAclKind::Access,
                        from_xattr_op(Some(acl_v1_bg), false),
                    )
                    .expect("concurrent xattr set");
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        done().expect("writer thread");
        assert!(!node.has_no_access_acl());
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v1)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_concurrency_access_mutation_does_not_fence_default_read() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let min_default = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o700));
        state
            .xattrs
            .lock()
            .insert(PosixAclKind::Default.xattr_name().to_owned(), min_default.to_xattr().into());

        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state.on_set_access_barrier.lock() = Some((entered.clone(), proceed.clone()));

        let node_bg = node.clone();
        let min_default_bg = min_default.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                entered.wait();
                let _release = BarrierReleaseGuard(proceed);
                assert_eq!(
                    node_bg.get_posix_acl(task, PosixAclKind::Default),
                    Ok(Some(min_default_bg))
                );
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl_v1), false),
        )
        .expect("set access during default read");
        done().expect("default reader thread");

        // Default slot must be warm now (0 additional get_xattr calls).
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(Some(min_default)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_concurrency_forget_during_set_success_leaves_uncached() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2 = Arc::new(sample_alt_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o700));

        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state.on_set_access_barrier.lock() = Some((entered.clone(), proceed.clone()));

        let node_bg = node.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |_task: &CurrentTask| {
                entered.wait();
                let _release = BarrierReleaseGuard(proceed);
                node_bg.forget_cached_posix_acls();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            from_xattr_op(Some(acl_v1), false),
        )
        .expect("set access raced with forget");
        done().expect("forget thread");

        // Simulate out-of-band update to acl_v2; because commit() left the slot Uncached,
        // get_posix_acl must reload from backing storage and observe acl_v2.
        state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl_v2.to_xattr().into());
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v2)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_concurrency_forget_during_set_failure_drop_leaves_uncached() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2 = Arc::new(sample_alt_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o700));

        // Warm to Absent.
        node.apply_posix_acl_op(&current_task, PosixAclKind::Access, from_xattr_op(None, false))
            .unwrap();
        assert!(node.has_no_access_acl());

        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state.on_set_access_barrier.lock() = Some((entered.clone(), proceed.clone()));
        state.fail_next_set_xattr.lock().push_back(error!(EIO));

        let node_bg = node.clone();
        let state_bg = state.clone();
        let acl_v2_bg = acl_v2.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |_task: &CurrentTask| {
                entered.wait();
                let _release = BarrierReleaseGuard(proceed);
                state_bg.xattrs.lock().insert(
                    PosixAclKind::Access.xattr_name().to_owned(),
                    acl_v2_bg.to_xattr().into(),
                );
                node_bg.forget_cached_posix_acls();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl_v1), false),
            ),
            error!(EIO)
        );
        done().expect("forget thread");
        assert!(!node.has_no_access_acl());
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v2)));
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_concurrency_cold_read_during_in_flight_mutation_not_cached() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let acl_v1 = Arc::new(sample_extended_acl());
        let acl_v2 = Arc::new(sample_alt_extended_acl());
        let (node, state) = make_xattr_node(&acl_fs, mode!(IFDIR, 0o770));
        state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl_v1.to_xattr().into());

        let entered = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        *state.on_persist_mode_barrier.lock() = Some((entered.clone(), proceed.clone()));
        state.fail_next_persist_mode.lock().push_back(error!(EIO));

        let node_bg = node.clone();
        let acl_v1_bg = acl_v1.clone();
        let (done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                entered.wait();
                let _release = BarrierReleaseGuard(proceed);
                {
                    let cache = node_bg.posix_acl_cache().lock();
                    let slot = cache.slot(PosixAclKind::Access);
                    assert!(slot.is_mutation_in_flight());
                    assert!(matches!(slot.acl, CachedPosixAcl::Uncached));
                }
                assert_eq!(node_bg.get_posix_acl(task, PosixAclKind::Access), Ok(Some(acl_v1_bg)));
                {
                    let cache = node_bg.posix_acl_cache().lock();
                    let slot = cache.slot(PosixAclKind::Access);
                    assert!(slot.is_mutation_in_flight());
                    assert!(matches!(slot.acl, CachedPosixAcl::Uncached));
                }
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);

        let minimal_700 = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o700)));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(minimal_700), false),
            ),
            error!(EIO)
        );
        done().expect("in-flight cold reader thread");
        assert!(!node.has_no_access_acl());

        // Because the mid-mutation read was not cached, a subsequent read observes backing
        // storage (`acl_v2`) rather than stale `acl_v1`.
        state
            .xattrs
            .lock()
            .insert(PosixAclKind::Access.xattr_name().to_owned(), acl_v2.to_xattr().into());
        let reads_before = state.get_xattr_calls.load(Ordering::SeqCst);
        assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl_v2)));
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), reads_before + 1);
    })
    .await;
}

struct MockListXattrOps {
    policy: PosixAclCachePolicy,
    list_result: Mutex<Result<ValueOrSize<Vec<FsString>>, Errno>>,
}

impl FsNodeOps for MockListXattrOps {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        self.policy
    }

    fn list_xattrs(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        self.list_result.lock().clone()
    }
}

fn make_creds_with_caps(uid: uid_t, gid: gid_t, groups: &[u32], caps: Capabilities) -> Credentials {
    let mut creds = Credentials::with_ids(uid, gid);
    creds.groups = groups.to_vec();
    creds.cap_permitted = caps;
    creds.cap_effective = caps;
    creds
}

#[::fuchsia::test]
async fn in_memory_xattr_and_chmod_lifecycle() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let mount = MountInfo::detached();
        let dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o2700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        current_task.set_creds(Credentials::with_ids(1000, 2000));

        let access_name = PosixAclKind::Access.xattr_name();
        let default_name = PosixAclKind::Default.xattr_name();

        // Initially absent -> ENODATA.
        assert_eq!(dir.get_xattr(&current_task, &mount, access_name, 0), error!(ENODATA));
        assert_eq!(dir.get_xattr(&current_task, &mount, default_name, 0), error!(ENODATA));

        // Set extended access ACL via XattrOp::Create / Replace (both accepted/ignored).
        let acl = sample_extended_acl();
        let raw = acl.to_xattr();
        dir.set_xattr(&current_task, &mount, access_name, &raw, XattrOp::Replace)
            .expect("XATTR_REPLACE ignored on ACL set");
        // Owner not in group 1000 and no CAP_FSETID -> S_ISGID cleared.
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o770));
        assert_eq!(
            dir.get_xattr(&current_task, &mount, access_name, 0),
            Ok(ValueOrSize::Size(raw.len()))
        );
        assert_eq!(
            dir.get_xattr(&current_task, &mount, access_name, raw.len() - 1),
            error!(ERANGE)
        );
        assert_eq!(
            dir.get_xattr(&current_task, &mount, access_name, raw.len()),
            Ok(ValueOrSize::Value(raw.clone().into_boxed_slice()))
        );

        // Second set with XATTR_CREATE also succeeds (XATTR_CREATE ignored).
        dir.set_xattr(&current_task, &mount, access_name, &raw, XattrOp::Create)
            .expect("XATTR_CREATE ignored on ACL set");

        // chmod updates UserObj/Mask/Other in place while preserving GroupObj & named entries.
        dir.chmod(&current_task, &mount, mode!(IFDIR, 0o754)).expect("chmod");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o754));
        let mut expected = acl.clone();
        expected.chmod(mode!(IFDIR, 0o754));
        assert_eq!(
            dir.get_xattr(&current_task, &mount, access_name, 4096),
            Ok(ValueOrSize::Value(expected.to_xattr().into_boxed_slice()))
        );

        // Minimal access ACL updates mode and clears stored ACL (getxattr -> ENODATA).
        let minimal = PosixAcl::from_mode(mode!(IFDIR, 0o750));
        dir.set_xattr(&current_task, &mount, access_name, &minimal.to_xattr(), XattrOp::Set)
            .expect("set minimal access");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o750));
        assert!(dir.has_no_access_acl());
        assert_eq!(dir.get_xattr(&current_task, &mount, access_name, 4096), error!(ENODATA));

        // Minimal default ACL IS stored and readable via get_xattr, then removable.
        let min_default = PosixAcl::from_mode(mode!(IFDIR, 0o700));
        dir.set_xattr(&current_task, &mount, default_name, &min_default.to_xattr(), XattrOp::Set)
            .expect("set minimal default");
        assert_eq!(
            dir.get_xattr(&current_task, &mount, default_name, 4096),
            Ok(ValueOrSize::Value(min_default.to_xattr().into_boxed_slice()))
        );
        dir.remove_xattr(&current_task, &mount, default_name).expect("remove default");
        assert_eq!(dir.get_xattr(&current_task, &mount, default_name, 4096), error!(ENODATA));
        // Idempotent remove on absent ACL returns Ok(()).
        dir.remove_xattr(&current_task, &mount, default_name).expect("remove absent default");
        dir.remove_xattr(&current_task, &mount, access_name).expect("remove absent access");
    })
    .await;
}

#[::fuchsia::test]
async fn list_xattrs_in_memory_size_enotsup_and_non_acl_filtering() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let non_acl_fs = create_test_fs(&current_task, false);
        let mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();
        let default_name = PosixAclKind::Default.xattr_name();

        // 1. InMemory node whose ops().list_xattrs returns ENOTSUP synthesizes ACL names.
        let enotsup_dir = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::InMemory,
                list_result: Mutex::new(error!(ENOTSUP)),
            },
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(enotsup_dir.list_xattrs(&current_task, 4096), Ok(ValueOrSize::Value(vec![])));
        enotsup_dir
            .set_xattr(
                &current_task,
                &mount,
                access_name,
                &sample_extended_acl().to_xattr(),
                XattrOp::Set,
            )
            .unwrap();
        enotsup_dir
            .set_xattr(
                &current_task,
                &mount,
                default_name,
                &PosixAcl::from_mode(mode!(IFDIR, 0o750)).to_xattr(),
                XattrOp::Set,
            )
            .unwrap();
        assert_eq!(
            enotsup_dir.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec![access_name.to_owned(), default_name.to_owned()]))
        );

        // 2. InMemory node whose ops().list_xattrs returns Size(n) adds present ACL name sizes.
        let size_dir = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::InMemory,
                list_result: Mutex::new(Ok(ValueOrSize::Size(12))),
            },
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(size_dir.list_xattrs(&current_task, 0), Ok(ValueOrSize::Size(12)));
        size_dir
            .set_xattr(
                &current_task,
                &mount,
                access_name,
                &sample_extended_acl().to_xattr(),
                XattrOp::Set,
            )
            .unwrap();
        assert_eq!(
            size_dir.list_xattrs(&current_task, 0),
            Ok(ValueOrSize::Size(12 + access_name.len() + 1))
        );

        // 2b. InMemory node whose ops().list_xattrs returns Value containing stale
        // system.posix_acl_* names alongside non-ACL xattrs treats the in-memory cache as the sole
        // source of truth without leaking stale names or duplicating present ones.
        let value_in_memory_dir = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::InMemory,
                list_result: Mutex::new(Ok(ValueOrSize::Value(vec![
                    "user.keep".into(),
                    access_name.to_owned(),
                    default_name.to_owned(),
                ]))),
            },
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            value_in_memory_dir.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into()]))
        );
        value_in_memory_dir
            .set_xattr(
                &current_task,
                &mount,
                access_name,
                &sample_extended_acl().to_xattr(),
                XattrOp::Set,
            )
            .unwrap();
        assert_eq!(
            value_in_memory_dir.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into(), access_name.to_owned()]))
        );
        value_in_memory_dir
            .set_xattr(
                &current_task,
                &mount,
                default_name,
                &PosixAcl::from_mode(mode!(IFDIR, 0o750)).to_xattr(),
                XattrOp::Set,
            )
            .unwrap();
        assert_eq!(
            value_in_memory_dir.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec![
                "user.keep".into(),
                access_name.to_owned(),
                default_name.to_owned(),
            ]))
        );

        // 3. Non-ACL FS filters out raw system.posix_acl_* names from Value, keeping others.
        let non_acl_node = make_node(
            &non_acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::Cached,
                list_result: Mutex::new(Ok(ValueOrSize::Value(vec![
                    "user.keep".into(),
                    access_name.to_owned(),
                    default_name.to_owned(),
                ]))),
            },
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            non_acl_node.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into()]))
        );

        // Non-ACL FS Size(n) passes through upper bound unchanged.
        let non_acl_size_node = make_node(
            &non_acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::Cached,
                list_result: Mutex::new(Ok(ValueOrSize::Size(42))),
            },
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(non_acl_size_node.list_xattrs(&current_task, 0), Ok(ValueOrSize::Size(42)));

        // 4. Symlink and private node on ACL-capable FS filter out raw system.posix_acl_*,
        // and a regular file filters out raw system.posix_acl_default while keeping access.
        let acl_symlink = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::Cached,
                list_result: Mutex::new(Ok(ValueOrSize::Value(vec![
                    "user.keep".into(),
                    access_name.to_owned(),
                    default_name.to_owned(),
                ]))),
            },
            mode!(IFLNK, 0o777),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            acl_symlink.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into()]))
        );

        let acl_private = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::Cached,
                list_result: Mutex::new(Ok(ValueOrSize::Value(vec![
                    "user.keep".into(),
                    access_name.to_owned(),
                    default_name.to_owned(),
                ]))),
            },
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::IS_PRIVATE,
        );
        assert_eq!(
            acl_private.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into()]))
        );

        let acl_regular = make_node(
            &acl_fs,
            MockListXattrOps {
                policy: PosixAclCachePolicy::Cached,
                list_result: Mutex::new(Ok(ValueOrSize::Value(vec![
                    "user.keep".into(),
                    access_name.to_owned(),
                    default_name.to_owned(),
                ]))),
            },
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            acl_regular.list_xattrs(&current_task, 4096),
            Ok(ValueOrSize::Value(vec!["user.keep".into(), access_name.to_owned()]))
        );
    })
    .await;
}

#[::fuchsia::test]
async fn xattr_error_precedence_sgid_and_exec_seal() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let non_acl_fs = create_test_fs(&current_task, false);
        let rw_mount = MountInfo::detached();
        let ro_mount: MountInfo = {
            let mounts_guard = current_task.kernel().mounts_lock();
            Some(
                Mount::new(&mounts_guard, WhatToMount::Fs(acl_fs.clone()), MountpointFlags::RDONLY)
                    .expect("ro mount"),
            )
            .into()
        };
        let access_name = PosixAclKind::Access.xattr_name();
        let default_name = PosixAclKind::Default.xattr_name();
        let valid_raw = sample_extended_acl().to_xattr();
        let header_only: [u8; 4] = 2u32.to_le_bytes();
        let bad_version: [u8; 4] = 99u32.to_le_bytes();
        let malformed: [u8; 3] = [0, 0, 0];
        let encode_raw = |entries: &[(u32, u16, u32)]| {
            let mut buf = linux_uapi::POSIX_ACL_XATTR_VERSION.to_le_bytes().to_vec();
            for &(tag, perm, id) in entries {
                buf.extend_from_slice(&(tag as u16).to_le_bytes());
                buf.extend_from_slice(&perm.to_le_bytes());
                buf.extend_from_slice(&id.to_le_bytes());
            }
            buf
        };
        let undef = linux_uapi::ACL_UNDEFINED_ID as u32;
        let wire_invalid_payloads = [
            malformed.to_vec(),
            // Named user with ACL_UNDEFINED_ID fails during wire decoding before ENOTSUP/EACCES/EPERM.
            encode_raw(&[
                (linux_uapi::ACL_USER_OBJ, 7, undef),
                (linux_uapi::ACL_USER, 7, undef),
                (linux_uapi::ACL_GROUP_OBJ, 4, undef),
                (linux_uapi::ACL_MASK, 7, undef),
                (linux_uapi::ACL_OTHER, 4, undef),
            ]),
            // Named group with ACL_UNDEFINED_ID also fails during wire decoding.
            encode_raw(&[
                (linux_uapi::ACL_USER_OBJ, 7, undef),
                (linux_uapi::ACL_GROUP_OBJ, 4, undef),
                (linux_uapi::ACL_GROUP, 4, undef),
                (linux_uapi::ACL_MASK, 7, undef),
                (linux_uapi::ACL_OTHER, 4, undef),
            ]),
        ];
        let semantic_invalid_payloads = [
            // Named user without required Mask entry.
            encode_raw(&[
                (linux_uapi::ACL_USER_OBJ, 7, undef),
                (linux_uapi::ACL_USER, 4, 2000),
                (linux_uapi::ACL_GROUP_OBJ, 5, undef),
                (linux_uapi::ACL_OTHER, 0, undef),
            ]),
            // Invalid permission bit (0x08).
            encode_raw(&[
                (linux_uapi::ACL_USER_OBJ, 0x08, undef),
                (linux_uapi::ACL_GROUP_OBJ, 4, undef),
                (linux_uapi::ACL_OTHER, 4, undef),
            ]),
            // Out-of-order singleton tags.
            encode_raw(&[
                (linux_uapi::ACL_GROUP_OBJ, 4, undef),
                (linux_uapi::ACL_USER_OBJ, 7, undef),
                (linux_uapi::ACL_OTHER, 4, undef),
            ]),
        ];

        // 1. EROFS on read-only mount (even with malformed payload), while get_xattr works.
        let file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o2640),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o755),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        assert_eq!(
            file.set_xattr(&current_task, &ro_mount, access_name, &malformed, XattrOp::Set),
            error!(EROFS)
        );
        assert_eq!(file.remove_xattr(&current_task, &ro_mount, access_name), error!(EROFS));
        assert_eq!(file.get_xattr(&current_task, &ro_mount, access_name, 0), error!(ENODATA));

        // 2. Wire decoding (EINVAL) precedes ENOTSUP on non-ACL FS and symlinks, while
        // valid and wire-valid semantically invalid payloads fail with ENOTSUP before EPERM.
        current_task.set_creds(Credentials::with_ids(2000, 2000));
        let non_acl_file = make_node(
            &non_acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        for raw in &wire_invalid_payloads {
            assert_eq!(
                non_acl_file.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
        }
        assert_eq!(
            non_acl_file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set),
            error!(ENOTSUP)
        );
        for raw in &semantic_invalid_payloads {
            assert_eq!(
                non_acl_file.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(ENOTSUP)
            );
        }
        assert_eq!(
            non_acl_file.remove_xattr(&current_task, &rw_mount, access_name),
            error!(ENOTSUP)
        );
        assert_eq!(
            non_acl_file.get_xattr(&current_task, &rw_mount, access_name, 0),
            error!(ENOTSUP)
        );

        let symlink = make_node(
            &acl_fs,
            InMemorySymlinkOps,
            mode!(IFLNK, 0o777),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        for raw in &wire_invalid_payloads {
            assert_eq!(
                symlink.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
        }
        assert_eq!(
            symlink.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set),
            error!(ENOTSUP)
        );
        for raw in &semantic_invalid_payloads {
            assert_eq!(
                symlink.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(ENOTSUP)
            );
        }
        assert_eq!(symlink.get_xattr(&current_task, &rw_mount, access_name, 0), error!(ENOTSUP));

        // 3. Wire decoding (EINVAL / ENOTSUP) precedes EPERM and non-dir EACCES.
        for raw in &wire_invalid_payloads {
            assert_eq!(
                file.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
            assert_eq!(
                dir.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
        }
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, default_name, &bad_version, XattrOp::Set),
            error!(ENOTSUP)
        );

        // 4. Non-directory Default checks (EACCES for non-empty, Ok(()) for empty/remove) run
        // BEFORE owner/CAP_FOWNER EPERM and semantic validation; ownership EPERM on owned-by-
        // another nodes also precedes semantic validation (EINVAL).
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, default_name, &valid_raw, XattrOp::Set),
            error!(EACCES)
        );
        for raw in &semantic_invalid_payloads {
            assert_eq!(
                file.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EACCES)
            );
            assert_eq!(
                dir.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EPERM)
            );
            assert_eq!(
                dir.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(EPERM)
            );
        }
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, default_name, &header_only, XattrOp::Set),
            Ok(())
        );
        assert_eq!(file.remove_xattr(&current_task, &rw_mount, default_name), Ok(()));
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set),
            error!(EPERM)
        );
        assert_eq!(file.remove_xattr(&current_task, &rw_mount, access_name), error!(EPERM));

        // Non-owner WITH CAP_FOWNER succeeds on set_xattr and remove_xattr.
        current_task.set_creds(make_creds_with_caps(2000, 2000, &[], CAP_FOWNER | CAP_FSETID));
        file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set)
            .expect("non-owner with CAP_FOWNER can set access ACL");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));
        assert!(!file.has_no_access_acl());

        // Removing a present extended Access ACL via remove_xattr preserves info.mode
        // (including S_ISGID) while clearing the ACL.
        file.remove_xattr(&current_task, &rw_mount, access_name)
            .expect("non-owner with CAP_FOWNER can remove access ACL");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));
        assert!(file.has_no_access_acl());
        assert_eq!(file.get_xattr(&current_task, &rw_mount, access_name, 4096), error!(ENODATA));

        // Empty set_xattr(&[]) on a present extended Access ACL likewise preserves info.mode
        // (including S_ISGID) while clearing the ACL.
        file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set)
            .expect("re-install access ACL");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));
        file.set_xattr(&current_task, &rw_mount, access_name, &[], XattrOp::Set)
            .expect("empty set_xattr clears present access ACL");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));
        assert!(file.has_no_access_acl());
        assert_eq!(file.get_xattr(&current_task, &rw_mount, access_name, 4096), error!(ENODATA));

        // Owner on non-directory Default gets EACCES for non-empty (including wire-valid
        // semantically invalid payloads), Ok(()) for empty/remove, and ENODATA on get_xattr;
        // semantic validation triggers EINVAL on an owned directory or owned file Access ACL.
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, default_name, &valid_raw, XattrOp::Set),
            error!(EACCES)
        );
        for raw in &semantic_invalid_payloads {
            assert_eq!(
                file.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EACCES)
            );
            assert_eq!(
                dir.set_xattr(&current_task, &rw_mount, default_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
            assert_eq!(
                file.set_xattr(&current_task, &rw_mount, access_name, raw, XattrOp::Set),
                error!(EINVAL)
            );
        }
        assert_eq!(
            file.set_xattr(&current_task, &rw_mount, default_name, &header_only, XattrOp::Set),
            Ok(())
        );
        assert_eq!(file.remove_xattr(&current_task, &rw_mount, default_name), Ok(()));
        assert_eq!(file.get_xattr(&current_task, &rw_mount, default_name, 0), error!(ENODATA));

        // 5. S_ISGID retained when owner is in file's group (or holds CAP_FSETID).
        file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set)
            .expect("owner in group retains sgid");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));

        // Owner NOT in group with CAP_FSETID also retains S_ISGID.
        current_task.set_creds(make_creds_with_caps(1000, 2000, &[], CAP_FSETID));
        file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set)
            .expect("CAP_FSETID retains sgid");
        assert_eq!(file.info().mode, mode!(IFREG, 0o2770));

        // Owner NOT in group without CAP_FSETID clears S_ISGID.
        current_task.set_creds(Credentials::with_ids(1000, 2000));
        file.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set)
            .expect("non-member clears sgid");
        assert_eq!(file.info().mode, mode!(IFREG, 0o770));

        // 6. F_SEAL_EXEC rejects changing exec bits via set_xattr while permitting unchanged
        // exec bits.
        let sealed = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o640),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        sealed.write_guard_state.lock().enable_sealing(SealFlags::NO_EXEC);
        // sample_extended_acl changes mode to 0o770 (adds exec bits) -> EPERM.
        assert_eq!(
            sealed.set_xattr(&current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set),
            error!(EPERM)
        );
        // Extended ACL with mode 0o660 preserves all exec bits (none set) -> Ok(()).
        let no_exec_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RW),
            entry(PosixAclTag::User(2000), R),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Mask, RW),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        sealed
            .set_xattr(&current_task, &rw_mount, access_name, &no_exec_acl.to_xattr(), XattrOp::Set)
            .expect("preserving exec bits under F_SEAL_EXEC succeeds");
        assert_eq!(sealed.info().mode, mode!(IFREG, 0o660));
    })
    .await;
}

#[::fuchsia::test]
async fn check_access_and_apply_suid_and_sgid_enforcement() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();
        let check = |node: &FsNodeHandle, access: Access| {
            node.check_access(
                &current_task,
                &mount,
                access,
                CheckAccessReason::InternalPermissionChecks,
                security::Auditable::Location(std::panic::Location::caller()),
            )
        };

        // 1. Extended ACL enforcement, chmod mask restriction, and 0o707 explicit-deny-by-mask.
        let file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o600),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), RW),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        file.set_xattr(&current_task, &mount, access_name, &acl.to_xattr(), XattrOp::Set).unwrap();

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        assert_eq!(check(&file, RW), Ok(()));
        assert_eq!(check(&file, X), error!(EACCES));

        // Restrict Mask to --- while granting Other rwx (mode 0o707): UID 2000 matches
        // User(2000) masked to --- and MUST NOT fall through to Other!
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        file.chmod(&current_task, &mount, mode!(IFREG, 0o707)).unwrap();
        assert_eq!(file.info().mode, mode!(IFREG, 0o707));

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        assert_eq!(check(&file, R), error!(EACCES));
        current_task.set_creds(Credentials::with_ids(3333, 9999));
        assert_eq!(check(&file, RWX), Ok(()));

        // 2. Linux `generic_permission()` capability semantics: when ACL/mode DAC fails,
        // CAP_DAC_READ_SEARCH and CAP_DAC_OVERRIDE are evaluated against the FULL requested
        // access mask (never combining with partial ACL/mode grants).
        let partial_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o600),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let partial_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RW),
            entry(PosixAclTag::User(2000), W),
            entry(PosixAclTag::User(2001), R),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Group(3000), W),
            entry(PosixAclTag::Mask, RW),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        partial_file
            .set_xattr(&current_task, &mount, access_name, &partial_acl.to_xattr(), XattrOp::Set)
            .unwrap();

        // UID 2000 has WRITE via ACL: read-only R passes with CAP_DAC_READ_SEARCH, but RW
        // fails EACCES because CAP_DAC_READ_SEARCH only bypasses read-only file requests.
        current_task.set_creds(make_creds_with_caps(2000, 9999, &[], CAP_DAC_READ_SEARCH));
        assert_eq!(check(&partial_file, R), Ok(()));
        assert_eq!(check(&partial_file, RW), error!(EACCES));
        // UID 2001 has READ via ACL; CAP_DAC_READ_SEARCH cannot bypass RW either.
        current_task.set_creds(make_creds_with_caps(2001, 9999, &[], CAP_DAC_READ_SEARCH));
        assert_eq!(check(&partial_file, RW), error!(EACCES));
        // With CAP_DAC_OVERRIDE, both UID 2000 and UID 2001 succeed on RW.
        current_task.set_creds(make_creds_with_caps(2000, 9999, &[], CAP_DAC_OVERRIDE));
        assert_eq!(check(&partial_file, RW), Ok(()));
        current_task.set_creds(make_creds_with_caps(2001, 9999, &[], CAP_DAC_OVERRIDE));
        assert_eq!(check(&partial_file, RW), Ok(()));

        // Multi-group caller (GroupObj=r--, Group(3000)=-w-) fails RW without caps (no union)
        // and with CAP_DAC_READ_SEARCH alone, and succeeds with CAP_DAC_OVERRIDE.
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], Capabilities::empty()));
        assert_eq!(check(&partial_file, RW), error!(EACCES));
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_READ_SEARCH));
        assert_eq!(check(&partial_file, RW), error!(EACCES));
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_OVERRIDE));
        assert_eq!(check(&partial_file, RW), Ok(()));

        // Directory with CAP_DAC_READ_SEARCH: bypasses R, X, and RX, but denies RWX (contains
        // WRITE) even when a matching group grants W; CAP_DAC_OVERRIDE bypasses RWX.
        let partial_dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let dir_rwx_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::GroupObj, NONE),
            entry(PosixAclTag::Group(3000), W),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        partial_dir
            .set_xattr(&current_task, &mount, access_name, &dir_rwx_acl.to_xattr(), XattrOp::Set)
            .unwrap();
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_READ_SEARCH));
        assert_eq!(check(&partial_dir, R), Ok(()));
        assert_eq!(check(&partial_dir, X), Ok(()));
        assert_eq!(check(&partial_dir, RX), Ok(()));
        assert_eq!(check(&partial_dir, RWX), error!(EACCES));
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_OVERRIDE));
        assert_eq!(check(&partial_dir, RWX), Ok(()));

        // Regular file RX: CAP_DAC_READ_SEARCH denies RX (not read-only), while
        // CAP_DAC_OVERRIDE allows RX only when at least one execute bit is set in mode.
        let rx_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let file_rx_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Group(3000), X),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        rx_file
            .set_xattr(&current_task, &mount, access_name, &file_rx_acl.to_xattr(), XattrOp::Set)
            .unwrap();
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_READ_SEARCH));
        assert_eq!(check(&rx_file, RX), error!(EACCES));
        current_task.set_creds(make_creds_with_caps(4000, 1000, &[3000], CAP_DAC_OVERRIDE));
        assert_eq!(check(&rx_file, RX), Ok(()));
        // Without any execute bit in mode, CAP_DAC_OVERRIDE denies RX on a regular file.
        assert_eq!(check(&partial_file, RX), error!(EACCES));

        // 3. Cold-miss vs fast-path caching in default_check_access_impl, plus
        // ChangeTimestamps { now: true / false }.
        let cold_state = MockCachedState::new();
        *cold_state.access.lock() = Some(Arc::new(acl.clone()));
        let cold_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(cold_state.clone()),
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        current_task.set_creds(Credentials::with_ids(2000, 9999));
        // ChangeTimestamps { now: false } requires owner/CAP_FOWNER -> EPERM and skips cold
        // ACL fetch completely.
        assert_eq!(
            cold_node.check_access(
                &current_task,
                &mount,
                Access::WRITE,
                CheckAccessReason::ChangeTimestamps { now: false },
                security::Auditable::Location(std::panic::Location::caller()),
            ),
            error!(EPERM)
        );
        assert_eq!(cold_state.get_access_calls.load(Ordering::SeqCst), 0);

        // ChangeTimestamps { now: true } succeeds via POSIX ACL WRITE grant (fetching once).
        assert_eq!(
            cold_node.check_access(
                &current_task,
                &mount,
                Access::WRITE,
                CheckAccessReason::ChangeTimestamps { now: true },
                security::Auditable::Location(std::panic::Location::caller()),
            ),
            Ok(())
        );
        assert_eq!(cold_state.get_access_calls.load(Ordering::SeqCst), 1);

        // Subsequent check hits warm cache (0 extra backing calls).
        assert_eq!(check(&cold_node, RW), Ok(()));
        assert_eq!(cold_state.get_access_calls.load(Ordering::SeqCst), 1);

        // Mode 0o700 skips ACL lookup completely even when cold.
        let zero_other_state = MockCachedState::new();
        let zero_other_node = make_node(
            &acl_fs,
            MockCachedNodeOps::new(zero_other_state.clone()),
            mode!(IFREG, 0o700),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        assert_eq!(check(&zero_other_node, R), error!(EACCES));
        assert_eq!(zero_other_state.get_access_calls.load(Ordering::SeqCst), 0);

        // 4. apply_suid_and_sgid enforces extended ACL for execute permission.
        let suid_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o6750),
            FsCred { uid: 0, gid: 0 },
            FsNodeFlags::empty(),
        );
        let exec_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), R),
            entry(PosixAclTag::User(2001), RX),
            entry(PosixAclTag::GroupObj, RX),
            entry(PosixAclTag::Mask, RX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        current_task.set_creds(Credentials::with_ids(0, 0));
        suid_file
            .set_xattr(&current_task, &mount, access_name, &exec_acl.to_xattr(), XattrOp::Set)
            .unwrap();
        assert_eq!(suid_file.info().mode, mode!(IFREG, 0o6750));

        // UID 2000 lacks EXEC via ACL -> apply_suid_and_sgid fails EACCES without escalating.
        let mut creds_2000 = Credentials::with_ids(2000, 2000);
        current_task.set_creds(creds_2000.clone());
        assert_eq!(suid_file.apply_suid_and_sgid(&current_task, &mut creds_2000), error!(EACCES));
        assert_eq!(creds_2000.euid, 2000);
        assert_eq!(creds_2000.egid, 2000);

        // UID 2001 has EXEC via ACL -> apply_suid_and_sgid succeeds and sets euid/egid to 0.
        let mut creds_2001 = Credentials::with_ids(2001, 2001);
        current_task.set_creds(creds_2001.clone());
        suid_file
            .apply_suid_and_sgid(&current_task, &mut creds_2001)
            .expect("apply_suid_and_sgid for allowed user");
        assert_eq!(creds_2001.euid, 0);
        assert_eq!(creds_2001.egid, 0);
    })
    .await;
}

#[::fuchsia::test]
async fn cold_access_and_suid_check_race_with_set_xattr_and_chmod() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();

        let allow_2000_acl = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(2000), RWX),
                entry(PosixAclTag::GroupObj, RX),
                entry(PosixAclTag::Mask, RWX),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );
        let deny_2000_acl = Arc::new(
            PosixAcl::new(vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(2000), NONE),
                entry(PosixAclTag::GroupObj, RX),
                entry(PosixAclTag::Mask, RX),
                entry(PosixAclTag::Other, NONE),
            ])
            .unwrap(),
        );

        // 1. Cached node: cold check_access races with concurrent chmod(0o700) that revokes
        // Mask/group/other bits. The stale cold fetch result (allow_2000_acl) must not grant
        // access after refreshing info + re-peeking under self.info.read().
        let state1 = MockXattrState::new();
        state1.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node1 = make_node(
            &acl_fs,
            MockXattrNodeOps::new(state1.clone()),
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let entered1 = Arc::new(Barrier::new(2));
        let proceed1 = Arc::new(Barrier::new(2));
        *state1.on_get_access_barrier.lock() = Some((entered1.clone(), proceed1.clone()));

        let node1_bg = node1.clone();
        let mount_bg1 = mount.clone();
        let (done1, req1) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(1000, 1000));
                entered1.wait();
                node1_bg.chmod(task, &mount_bg1, mode!(IFREG, 0o700)).expect("concurrent chmod");
                proceed1.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req1);

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        let res1 = node1.check_access(
            &current_task,
            &mount,
            Access::READ,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        );
        done1().expect("chmod thread");
        assert_eq!(res1, error!(EACCES));
        assert_eq!(state1.get_xattr_calls.load(Ordering::SeqCst), 2);

        // 1b. Cached node: cold check_access races with concurrent set_xattr that revokes
        // UID 2000 while keeping IRWXG bits set (0o770 -> 0o750). After the cold fetch
        // unblocks, re-peeking under self.info.read() observes the newly committed
        // deny_2000_acl with zero extra get_xattr calls and denies access.
        let state1b = MockXattrState::new();
        state1b.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node1b = make_node(
            &acl_fs,
            MockXattrNodeOps::new(state1b.clone()),
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let entered1b = Arc::new(Barrier::new(2));
        let proceed1b = Arc::new(Barrier::new(2));
        *state1b.on_get_access_barrier.lock() = Some((entered1b.clone(), proceed1b.clone()));

        let node1b_bg = node1b.clone();
        let mount_bg1b = mount.clone();
        let deny_raw_1b = deny_2000_acl.to_xattr();
        let (done1b, req1b) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(1000, 1000));
                entered1b.wait();
                node1b_bg
                    .set_xattr(task, &mount_bg1b, access_name, &deny_raw_1b, XattrOp::Set)
                    .expect("concurrent set_xattr");
                proceed1b.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req1b);

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        let res1b = node1b.check_access(
            &current_task,
            &mount,
            Access::READ,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        );
        done1b().expect("set_xattr thread 1b");
        assert_eq!(res1b, error!(EACCES));
        // 1 cold fetch from check_access + 1 cold read inside xattr_set_posix_acl to capture
        // previous_acl for rollback; 0 extra reads after waking because re-peek hit warm cache.
        assert_eq!(state1b.get_xattr_calls.load(Ordering::SeqCst), 2);

        // 2. Uncached node (DONT_CACHE_POSIX_ACL): cold apply_suid_and_sgid races with
        // concurrent set_xattr revoking UID 2000's execute permission (changing mode 0o6770 ->
        // 0o6750). Because (uid, gid, mode, ctime) changed during the fetch,
        // resolve_access_posix_acl retries and observes the new ACL instead of elevating euid.
        let state2 = MockXattrState::new();
        state2.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node2 = make_node(
            &acl_fs,
            MockXattrNodeOps::new_uncached(state2.clone()),
            mode!(IFREG, 0o6770),
            FsCred { uid: 0, gid: 0 },
            FsNodeFlags::empty(),
        );
        let entered2 = Arc::new(Barrier::new(2));
        let proceed2 = Arc::new(Barrier::new(2));
        *state2.on_get_access_barrier.lock() = Some((entered2.clone(), proceed2.clone()));

        let node2_bg = node2.clone();
        let mount_bg2 = mount.clone();
        let deny_raw = deny_2000_acl.to_xattr();
        let (done2, req2) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(0, 0));
                entered2.wait();
                node2_bg
                    .set_xattr(task, &mount_bg2, access_name, &deny_raw, XattrOp::Set)
                    .expect("concurrent set_xattr");
                proceed2.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req2);

        let mut creds_2000 = Credentials::with_ids(2000, 2000);
        current_task.set_creds(creds_2000.clone());
        let res2 = node2.apply_suid_and_sgid(&current_task, &mut creds_2000);
        done2().expect("set_xattr thread");
        assert_eq!(res2, error!(EACCES));
        assert_eq!(creds_2000.euid, 2000);
        assert_eq!(creds_2000.egid, 2000);

        // 2b. Uncached node (DONT_CACHE_POSIX_ACL) ABA race: concurrent `chmod(0o6700)` +
        // `set_xattr` restores the exact original `(uid, gid, mode = 0o6770)` while revoking
        // UID 2000's permissions. Only `AccessCheckSnapshot::time_status_change` differs
        // before vs after the fetch, which must still trigger the retry in
        // `resolve_access_posix_acl` and deny SUID/SGID elevation.
        let deny_2000_same_mode_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), NONE),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        let sentinel_ctime = UtcInstant::from_nanos(1);

        let state2b = MockXattrState::new();
        state2b.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node2b = make_node(
            &acl_fs,
            MockXattrNodeOps::new_uncached(state2b.clone()),
            mode!(IFREG, 0o6770),
            FsCred { uid: 0, gid: 0 },
            FsNodeFlags::empty(),
        );
        node2b.update_info(|info| info.time_status_change = sentinel_ctime);
        let entered2b = Arc::new(Barrier::new(2));
        let proceed2b = Arc::new(Barrier::new(2));
        *state2b.on_get_access_barrier.lock() = Some((entered2b.clone(), proceed2b.clone()));

        let node2b_bg = node2b.clone();
        let mount_bg2b = mount.clone();
        let deny_same_mode_raw_2b = deny_2000_same_mode_acl.to_xattr();
        let (done2b, req2b) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(0, 0));
                entered2b.wait();
                node2b_bg.chmod(task, &mount_bg2b, mode!(IFREG, 0o6700)).expect("ABA chmod 0o6700");
                node2b_bg
                    .set_xattr(task, &mount_bg2b, access_name, &deny_same_mode_raw_2b, XattrOp::Set)
                    .expect("ABA set_xattr restoring 0o6770");
                proceed2b.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req2b);

        let mut creds_2000_2b = Credentials::with_ids(2000, 2000);
        current_task.set_creds(creds_2000_2b.clone());
        let res2b = node2b.apply_suid_and_sgid(&current_task, &mut creds_2000_2b);
        done2b().expect("ABA thread");
        assert_eq!(res2b, error!(EACCES));
        assert_eq!(creds_2000_2b.euid, 2000);
        assert_eq!(creds_2000_2b.egid, 2000);
        {
            let info = node2b.info();
            assert_eq!(info.uid, 0);
            assert_eq!(info.gid, 0);
            assert_eq!(info.mode, mode!(IFREG, 0o6770));
            assert_ne!(info.time_status_change, sentinel_ctime);
        }

        // 2c. Uncached node (DONT_CACHE_POSIX_ACL) `check_access` race: mode-preserving
        // `set_xattr` keeps `(uid, gid, mode = 0o770)` identical while revoking UID 2000 and
        // advancing `time_status_change`, forcing `check_access` to retry and deny access.
        let state2c = MockXattrState::new();
        state2c.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node2c = make_node(
            &acl_fs,
            MockXattrNodeOps::new_uncached(state2c.clone()),
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        node2c.update_info(|info| info.time_status_change = sentinel_ctime);
        let entered2c = Arc::new(Barrier::new(2));
        let proceed2c = Arc::new(Barrier::new(2));
        *state2c.on_get_access_barrier.lock() = Some((entered2c.clone(), proceed2c.clone()));

        let node2c_bg = node2c.clone();
        let mount_bg2c = mount.clone();
        let deny_same_mode_raw_2c = deny_2000_same_mode_acl.to_xattr();
        let (done2c, req2c) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(1000, 1000));
                entered2c.wait();
                node2c_bg
                    .set_xattr(task, &mount_bg2c, access_name, &deny_same_mode_raw_2c, XattrOp::Set)
                    .expect("mode-preserving set_xattr");
                proceed2c.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req2c);

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        let res2c = node2c.check_access(
            &current_task,
            &mount,
            Access::READ,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        );
        done2c().expect("check_access race thread");
        assert_eq!(res2c, error!(EACCES));
        assert_eq!(node2c.info().mode, mode!(IFREG, 0o770));
        assert_ne!(node2c.info().time_status_change, sentinel_ctime);
        // 1 stale fetch + 1 retry fetch (mode-preserving set_xattr skips get_posix_acl).
        assert_eq!(state2c.get_xattr_calls.load(Ordering::SeqCst), 2);

        // 2d. Post-refresh `ChangeTimestamps { now: true } && fsuid == snapshot.uid`: a read-only
        // `0o444` cold cached or uncached node concurrently `chown`ed to the caller during the ACL
        // lookup must succeed without falling through to `check_access(..., Access::WRITE)`.
        let ro_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, R),
            entry(PosixAclTag::User(2000), R),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Mask, R),
            entry(PosixAclTag::Other, R),
        ])
        .unwrap();
        for uncached in [false, true] {
            let state2d = MockXattrState::new();
            state2d.xattrs.lock().insert(access_name.to_owned(), ro_acl.to_xattr().into());
            let ops2d = if uncached {
                MockXattrNodeOps::new_uncached(state2d.clone())
            } else {
                MockXattrNodeOps::new(state2d.clone())
            };
            let node2d = make_node(
                &acl_fs,
                ops2d,
                mode!(IFREG, 0o444),
                FsCred { uid: 1000, gid: 1000 },
                FsNodeFlags::empty(),
            );
            let entered2d = Arc::new(Barrier::new(2));
            let proceed2d = Arc::new(Barrier::new(2));
            *state2d.on_get_access_barrier.lock() = Some((entered2d.clone(), proceed2d.clone()));

            let node2d_bg = node2d.clone();
            let mount_bg2d = mount.clone();
            let (done2d, req2d) = SpawnRequestBuilder::new()
                .with_sync_closure(move |task: &CurrentTask| {
                    task.set_creds(Credentials::with_ids(0, 0));
                    entered2d.wait();
                    node2d_bg.chown(task, &mount_bg2d, Some(2000), None).expect("concurrent chown");
                    proceed2d.wait();
                })
                .build_with_sync_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req2d);

            current_task.set_creds(Credentials::with_ids(2000, 9999));
            let res2d = node2d.check_access(
                &current_task,
                &mount,
                Access::WRITE,
                CheckAccessReason::ChangeTimestamps { now: true },
                security::Auditable::Location(std::panic::Location::caller()),
            );
            done2d().expect("chown race thread");
            assert_eq!(res2d, Ok(()), "uncached={uncached}");
            assert_eq!(node2d.info().uid, 2000, "uncached={uncached}");
        }

        // 2e. Strict `advance_ctime` even when `info.time_status_change` is ahead of
        // `utc::utc_now()` (simulating same-tick mutations, UTC step-back, or a future floor):
        // - Uncached mode-preserving `xattr_set_posix_acl` and ABA `chmod` strictly advance
        //   `time_status_change` and force `resolve_access_posix_acl` to retry.
        // - In-memory `simple_set_posix_acl` also strictly advances `time_status_change`.
        let future_ctime =
            UtcInstant::from_nanos(utc::utc_now().into_nanos().saturating_add(60_000_000_000));
        let state2e = MockXattrState::new();
        state2e.xattrs.lock().insert(access_name.to_owned(), allow_2000_acl.to_xattr().into());
        let node2e = make_node(
            &acl_fs,
            MockXattrNodeOps::new_uncached(state2e.clone()),
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        node2e.update_info(|info| info.time_status_change = future_ctime);
        let entered2e = Arc::new(Barrier::new(2));
        let proceed2e = Arc::new(Barrier::new(2));
        *state2e.on_get_access_barrier.lock() = Some((entered2e.clone(), proceed2e.clone()));

        let node2e_bg = node2e.clone();
        let mount_bg2e = mount.clone();
        let deny_same_mode_raw_2e = deny_2000_same_mode_acl.to_xattr();
        let (done2e, req2e) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::with_ids(1000, 1000));
                entered2e.wait();
                node2e_bg
                    .set_xattr(task, &mount_bg2e, access_name, &deny_same_mode_raw_2e, XattrOp::Set)
                    .expect("future-ctime mode-preserving set_xattr");
                proceed2e.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req2e);

        current_task.set_creds(Credentials::with_ids(2000, 9999));
        let res2e = node2e.check_access(
            &current_task,
            &mount,
            Access::READ,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        );
        done2e().expect("future-ctime set_xattr thread");
        assert_eq!(res2e, error!(EACCES));
        assert_eq!(
            node2e.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
        );
        assert_eq!(state2e.get_xattr_calls.load(Ordering::SeqCst), 2);

        // ABA `chmod(0o700)` -> `chmod(0o770)` against a future ctime also advances strictly.
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        node2e.chmod(&current_task, &mount, mode!(IFREG, 0o700)).expect("future-ctime chmod 1");
        assert_eq!(
            node2e.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 2)
        );
        node2e.chmod(&current_task, &mount, mode!(IFREG, 0o770)).expect("future-ctime chmod 2");
        assert_eq!(
            node2e.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 3)
        );
        let mode_changing_acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), R),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Mask, RX),
            entry(PosixAclTag::Other, NONE),
        ])
        .unwrap();
        node2e
            .set_xattr(
                &current_task,
                &mount,
                access_name,
                &mode_changing_acl.to_xattr(),
                XattrOp::Set,
            )
            .expect("future-ctime mode-changing set_xattr");
        assert_eq!(node2e.info().mode, mode!(IFREG, 0o750));
        assert_eq!(
            node2e.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 4)
        );

        // In-memory `simple_set_posix_acl` strictly advances past a future ctime as well.
        let in_mem_node = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        in_mem_node.update_info(|info| info.time_status_change = future_ctime);
        in_mem_node
            .set_xattr(&current_task, &mount, access_name, &allow_2000_acl.to_xattr(), XattrOp::Set)
            .expect("in-memory future-ctime set_xattr");
        assert_eq!(
            in_mem_node.info().time_status_change,
            UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
        );
    })
    .await;
}

#[::fuchsia::test]
async fn uncached_get_xattr_dispatches_get_posix_acl_for_xattr() {
    spawn_kernel_and_run(async |current_task| {
        struct XattrHookNodeOps {
            acl: Arc<PosixAcl>,
            get_acl_calls: Arc<AtomicUsize>,
            get_acl_for_xattr_calls: Arc<AtomicUsize>,
        }

        impl FsNodeOps for XattrHookNodeOps {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOTSUP)
            }

            fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
                PosixAclCachePolicy::Uncached
            }

            fn get_posix_acl(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                kind: PosixAclKind,
            ) -> Result<Option<Arc<PosixAcl>>, Errno> {
                self.get_acl_calls.fetch_add(1, Ordering::SeqCst);
                Ok((kind == PosixAclKind::Access).then(|| Arc::clone(&self.acl)))
            }

            fn get_posix_acl_for_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                kind: PosixAclKind,
            ) -> Result<Option<Arc<PosixAcl>>, Errno> {
                self.get_acl_for_xattr_calls.fetch_add(1, Ordering::SeqCst);
                Ok((kind == PosixAclKind::Access).then(|| Arc::clone(&self.acl)))
            }
        }

        let acl_fs = create_test_fs(&current_task, true);
        let mount = MountInfo::detached();
        let acl = Arc::new(sample_extended_acl());
        let get_acl_calls = Arc::new(AtomicUsize::new(0));
        let get_acl_for_xattr_calls = Arc::new(AtomicUsize::new(0));
        let node = make_node(
            &acl_fs,
            XattrHookNodeOps {
                acl: acl.clone(),
                get_acl_calls: get_acl_calls.clone(),
                get_acl_for_xattr_calls: get_acl_for_xattr_calls.clone(),
            },
            mode!(IFREG, 0o770),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );

        // Internal access check calls get_posix_acl (not get_posix_acl_for_xattr).
        current_task.set_creds(Credentials::with_ids(2000, 9999));
        node.check_access(
            &current_task,
            &mount,
            Access::READ,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        )
        .expect("check_access");
        assert_eq!(get_acl_calls.load(Ordering::SeqCst), 1);
        assert_eq!(get_acl_for_xattr_calls.load(Ordering::SeqCst), 0);

        // User-facing get_xattr calls get_posix_acl_for_xattr (not get_posix_acl).
        assert_eq!(
            node.get_xattr(&current_task, &mount, PosixAclKind::Access.xattr_name(), 4096),
            Ok(ValueOrSize::Value(acl.to_xattr().into_boxed_slice()))
        );
        assert_eq!(get_acl_calls.load(Ordering::SeqCst), 1);
        assert_eq!(get_acl_for_xattr_calls.load(Ordering::SeqCst), 1);

        // Default `FsNodeOps::get_posix_acl_for_xattr` on a non-directory `Uncached` node
        // short-circuits `PosixAclKind::Default` to `Ok(None)` (`ENODATA`) without invoking
        // `get_posix_acl`.
        struct DefaultUncachedOps {
            acl: Arc<PosixAcl>,
            get_acl_calls: Arc<AtomicUsize>,
        }

        impl FsNodeOps for DefaultUncachedOps {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOTSUP)
            }

            fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
                PosixAclCachePolicy::Uncached
            }

            fn get_posix_acl(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _kind: PosixAclKind,
            ) -> Result<Option<Arc<PosixAcl>>, Errno> {
                self.get_acl_calls.fetch_add(1, Ordering::SeqCst);
                // Even if backing storage returned a stray ACL, non-dir Default must never
                // call `get_posix_acl`.
                Ok(Some(Arc::clone(&self.acl)))
            }
        }

        let default_calls = Arc::new(AtomicUsize::new(0));
        let default_uncached = make_node(
            &acl_fs,
            DefaultUncachedOps { acl: acl.clone(), get_acl_calls: default_calls.clone() },
            mode!(IFREG, 0o644),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        assert_eq!(
            default_uncached.get_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                4096
            ),
            error!(ENODATA)
        );
        assert_eq!(default_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            default_uncached.get_xattr(
                &current_task,
                &mount,
                PosixAclKind::Access.xattr_name(),
                4096
            ),
            Ok(ValueOrSize::Value(acl.to_xattr().into_boxed_slice()))
        );
        assert_eq!(default_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[::fuchsia::test]
async fn set_and_remove_xattr_reverify_ownership_and_sgid_under_lock() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();
        let acl = Arc::new(sample_extended_acl());

        // 1. Direct `apply_posix_acl_op` re-verification on `InMemory` node:
        // `Owner(1000)` fails with `EPERM` if `info.uid` changed to 0, while `CapFowner`
        // succeeds; `IfInGroup(1000)` clears `S_ISGID` if `info.gid` changed to 0.
        let mem_node = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o2640),
            FsCred { uid: 0, gid: 0 },
            FsNodeFlags::empty(),
        );
        assert_eq!(
            mem_node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr {
                    acl: Some(acl.clone()),
                    owner_auth: PosixAclOwnerAuth::Owner(1000),
                    sgid_auth: PosixAclSgidAuth::IfInGroup(1000),
                },
            ),
            error!(EPERM)
        );
        assert_eq!(mem_node.info().mode, mode!(IFREG, 0o2640));
        assert!(mem_node.has_no_access_acl());

        assert_eq!(
            mem_node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr {
                    acl: None,
                    owner_auth: PosixAclOwnerAuth::Owner(1000),
                    sgid_auth: PosixAclSgidAuth::Clear,
                },
            ),
            error!(EPERM)
        );

        // `CapFowner` succeeds even when `uid == 0`, but stale `IfInGroup(1000)` clears
        // `S_ISGID` because `info.gid` is now `0`.
        mem_node
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr {
                    acl: Some(acl.clone()),
                    owner_auth: PosixAclOwnerAuth::CapFowner,
                    sgid_auth: PosixAclSgidAuth::IfInGroup(1000),
                },
            )
            .expect("CapFowner allowed; stale IfInGroup clears S_ISGID");
        assert_eq!(mem_node.info().mode, mode!(IFREG, 0o770));

        // 2. Concurrent `chown` racing between unlocked owner check in `set_posix_acl_xattr`
        // and `self.info.write()` inside `xattr_set_posix_acl`: former owner (1000:1000, no
        // CAP_FOWNER) fails closed with `EPERM` instead of mutating the now-root-owned node.
        let state_chown = MockXattrState::new();
        let entered_chown = Arc::new(Barrier::new(2));
        let proceed_chown = Arc::new(Barrier::new(2));
        *state_chown.on_set_posix_acl_barrier.lock() =
            Some((entered_chown.clone(), proceed_chown.clone()));
        let node_chown = make_node(
            &acl_fs,
            MockXattrNodeOps::new(state_chown.clone()),
            mode!(IFREG, 0o2640),
            FsCred { uid: 1000, gid: 1000 },
            FsNodeFlags::empty(),
        );
        let node_chown_bg = node_chown.clone();
        let mount_chown_bg = mount.clone();
        let (done_chown, req_chown) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                task.set_creds(Credentials::clone(&Credentials::root()));
                entered_chown.wait();
                node_chown_bg
                    .chown(task, &mount_chown_bg, Some(0), Some(0))
                    .expect("concurrent root chown");
                proceed_chown.wait();
            })
            .build_with_sync_result();
        current_task.kernel().kthreads.spawner().spawn_from_request(req_chown);

        current_task.set_creds(Credentials::with_ids(1000, 1000));
        let res_chown =
            node_chown.set_xattr(&current_task, &mount, access_name, &acl.to_xattr(), XattrOp::Set);
        done_chown().expect("chown thread");
        assert_eq!(res_chown, error!(EPERM));
        assert_eq!(node_chown.info().uid, 0);
        assert_eq!(node_chown.info().gid, 0);
        assert_eq!(node_chown.info().mode, mode!(IFREG, 0o2640));
        assert_eq!(state_chown.set_xattr_calls.load(Ordering::SeqCst), 0);

        // 3. Concurrent `chmod +s` racing between unlocked snapshot (when S_ISGID was clear)
        // and `self.info.write()`:
        // - owner in file's group (1000:1000) preserves newly-set S_ISGID (`IfInGroup`);
        // - owner outside file's group holding CAP_FSETID (1000:2000) exercises the
        //   `has_sgid == false` `is_task_capable_noaudit(..., CAP_FSETID)` branch and
        //   preserves newly-set S_ISGID;
        // - owner outside file's group without CAP_FSETID (1000:2000) clears newly-set S_ISGID.
        let sgid_cases = [
            ("owner_in_group", Credentials::with_ids(1000, 1000), mode!(IFREG, 0o2770)),
            (
                "out_of_group_with_cap_fsetid",
                make_creds_with_caps(1000, 2000, &[], CAP_FSETID),
                mode!(IFREG, 0o2770),
            ),
            ("out_of_group_no_cap", Credentials::with_ids(1000, 2000), mode!(IFREG, 0o770)),
        ];
        for (label, caller_creds, expected_mode) in sgid_cases {
            let state_sgid = MockXattrState::new();
            let entered_sgid = Arc::new(Barrier::new(2));
            let proceed_sgid = Arc::new(Barrier::new(2));
            *state_sgid.on_set_posix_acl_barrier.lock() =
                Some((entered_sgid.clone(), proceed_sgid.clone()));
            let node_sgid = make_node(
                &acl_fs,
                MockXattrNodeOps::new(state_sgid.clone()),
                mode!(IFREG, 0o640),
                FsCred { uid: 1000, gid: 1000 },
                FsNodeFlags::empty(),
            );
            let node_sgid_bg = node_sgid.clone();
            let mount_sgid_bg = mount.clone();
            let (done_sgid, req_sgid) = SpawnRequestBuilder::new()
                .with_sync_closure(move |task: &CurrentTask| {
                    task.set_creds(Credentials::with_ids(1000, 1000));
                    entered_sgid.wait();
                    node_sgid_bg
                        .chmod(task, &mount_sgid_bg, mode!(IFREG, 0o2640))
                        .expect("concurrent chmod +s");
                    proceed_sgid.wait();
                })
                .build_with_sync_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req_sgid);

            current_task.set_creds(caller_creds);
            node_sgid
                .set_xattr(&current_task, &mount, access_name, &acl.to_xattr(), XattrOp::Set)
                .unwrap_or_else(|e| panic!("{label}: set_xattr failed: {e:?}"));
            done_sgid().expect("chmod +s thread");
            assert_eq!(node_sgid.info().mode, expected_mode, "{label}");
        }
    })
    .await;
}

// TODO(https://fxbug.dev/594238623): Remove once Fxfs enables full POSIX ACL support.
struct TempPassthroughFsOps;

impl FileSystemOps for TempPassthroughFsOps {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(Default::default())
    }

    fn name(&self) -> &'static FsStr {
        "temp_passthrough_acl_fs".into()
    }

    fn allow_raw_posix_acl_xattr_passthrough(&self) -> bool {
        true
    }
}

struct TempPassthroughNodeOps {
    xattrs: crate::vfs::MemoryXattrStorage,
}

impl FsNodeOps for TempPassthroughNodeOps {
    fs_node_impl_not_dir!();
    crate::vfs::fs_node_impl_xattr_delegate!(self, self.xattrs);

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }
}

#[::fuchsia::test]
async fn temp_posix_acl_xattr_passthrough_preserves_raw_xattrs() {
    spawn_kernel_and_run(async |current_task| {
        let passthrough_fs = FileSystem::new(
            current_task.kernel(),
            CacheMode::Uncached,
            TempPassthroughFsOps,
            FileSystemOptions::default(),
        )
        .expect("create passthrough fs");
        passthrough_fs.create_root(1, InMemoryNodeOps);
        assert!(!passthrough_fs.supports_posix_acl());
        assert!(passthrough_fs.allow_raw_posix_acl_xattr_passthrough());

        let non_acl_fs = create_test_fs(&current_task, false);
        assert!(!non_acl_fs.supports_posix_acl());
        assert!(!non_acl_fs.allow_raw_posix_acl_xattr_passthrough());

        let mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();
        let default_name = PosixAclKind::Default.xattr_name();
        let raw_acl = sample_extended_acl().to_xattr();

        let passthrough_node = make_node(
            &passthrough_fs,
            TempPassthroughNodeOps { xattrs: Default::default() },
            mode!(IFDIR, 0o750),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        for name in [access_name, default_name] {
            passthrough_node
                .set_xattr(&current_task, &mount, name, &raw_acl, XattrOp::Set)
                .expect("raw passthrough set_xattr");
            assert_eq!(
                passthrough_node.get_xattr(&current_task, &mount, name, 1024),
                Ok(ValueOrSize::Value(raw_acl.clone().into_boxed_slice()))
            );
        }
        let listed = passthrough_node
            .list_xattrs(&current_task, 1024)
            .expect("raw passthrough list_xattrs")
            .unwrap();
        assert!(listed.contains(&access_name.to_owned()));
        assert!(listed.contains(&default_name.to_owned()));

        // An unprivileged task (without `CAP_SYS_ADMIN`) is governed by standard `system.*` xattr
        // policy (`EPERM` on write/remove, `ENODATA` on read instead of `ENOTSUP`) and
        // `check_access` ignores the raw `system.posix_acl_access` xattr even though `raw_acl`
        // grants UID 2000 `RX`.
        current_task.set_creds(Credentials::with_ids(2000, 2000));
        assert_eq!(
            passthrough_node.set_xattr(&current_task, &mount, access_name, &raw_acl, XattrOp::Set),
            error!(EPERM)
        );
        assert_eq!(
            passthrough_node.remove_xattr(&current_task, &mount, access_name),
            error!(EPERM)
        );
        assert_eq!(
            passthrough_node.get_xattr(&current_task, &mount, access_name, 1024),
            error!(ENODATA)
        );
        assert_eq!(
            passthrough_node.check_access(
                &current_task,
                &mount,
                Access::READ,
                CheckAccessReason::InternalPermissionChecks,
                security::Auditable::Location(std::panic::Location::caller()),
            ),
            error!(EACCES)
        );
        current_task.set_creds(Credentials::clone(&Credentials::root()));

        for name in [access_name, default_name] {
            passthrough_node
                .remove_xattr(&current_task, &mount, name)
                .expect("raw passthrough remove_xattr");
            assert_eq!(
                passthrough_node.get_xattr(&current_task, &mount, name, 1024),
                error!(ENODATA)
            );
        }

        // Standard non-ACL filesystems without passthrough still reject with ENOTSUP and hide
        // POSIX ACL xattrs in list_xattrs.
        let non_acl_xattrs = crate::vfs::MemoryXattrStorage::default();
        non_acl_xattrs.set_xattr(access_name, &raw_acl, XattrOp::Set).expect("seed raw xattr");
        let non_acl_node = make_node(
            &non_acl_fs,
            TempPassthroughNodeOps { xattrs: non_acl_xattrs },
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert_eq!(
            non_acl_node.get_xattr(&current_task, &mount, access_name, 1024),
            error!(ENOTSUP)
        );
        assert_eq!(
            non_acl_node.set_xattr(&current_task, &mount, access_name, &raw_acl, XattrOp::Set),
            error!(ENOTSUP)
        );
        assert_eq!(non_acl_node.remove_xattr(&current_task, &mount, access_name), error!(ENOTSUP));
        let non_acl_listed =
            non_acl_node.list_xattrs(&current_task, 1024).expect("non-acl list_xattrs").unwrap();
        assert!(non_acl_listed.is_empty());
    })
    .await;
}

#[::fuchsia::test]
fn auth_basis_intersect_and_allows() {
    // PosixAclOwnerAuth::allows_uid & intersect
    assert!(PosixAclOwnerAuth::Owner(1000).allows_uid(1000));
    assert!(!PosixAclOwnerAuth::Owner(1000).allows_uid(2000));
    assert!(PosixAclOwnerAuth::CapFowner.allows_uid(1000));
    assert!(PosixAclOwnerAuth::CapFowner.allows_uid(2000));

    assert_eq!(
        PosixAclOwnerAuth::Owner(1000).intersect(PosixAclOwnerAuth::Owner(1000)),
        Ok(PosixAclOwnerAuth::Owner(1000))
    );
    assert_eq!(
        PosixAclOwnerAuth::Owner(1000).intersect(PosixAclOwnerAuth::Owner(2000)),
        error!(EPERM)
    );
    assert_eq!(
        PosixAclOwnerAuth::CapFowner.intersect(PosixAclOwnerAuth::Owner(1000)),
        Ok(PosixAclOwnerAuth::Owner(1000))
    );
    assert_eq!(
        PosixAclOwnerAuth::Owner(1000).intersect(PosixAclOwnerAuth::CapFowner),
        Ok(PosixAclOwnerAuth::Owner(1000))
    );
    assert_eq!(
        PosixAclOwnerAuth::CapFowner.intersect(PosixAclOwnerAuth::CapFowner),
        Ok(PosixAclOwnerAuth::CapFowner)
    );

    // PosixAclSgidAuth::allows_retain & intersect
    assert!(!PosixAclSgidAuth::Clear.allows_retain(1000));
    assert!(PosixAclSgidAuth::IfInGroup(1000).allows_retain(1000));
    assert!(!PosixAclSgidAuth::IfInGroup(1000).allows_retain(2000));
    assert!(PosixAclSgidAuth::CapFsetid.allows_retain(1000));
    assert!(PosixAclSgidAuth::CapFsetid.allows_retain(2000));

    for other in
        [PosixAclSgidAuth::Clear, PosixAclSgidAuth::IfInGroup(1000), PosixAclSgidAuth::CapFsetid]
    {
        assert_eq!(PosixAclSgidAuth::Clear.intersect(other), PosixAclSgidAuth::Clear);
        assert_eq!(other.intersect(PosixAclSgidAuth::Clear), PosixAclSgidAuth::Clear);
        assert_eq!(PosixAclSgidAuth::CapFsetid.intersect(other), other);
        assert_eq!(other.intersect(PosixAclSgidAuth::CapFsetid), other);
    }
    assert_eq!(
        PosixAclSgidAuth::IfInGroup(1000).intersect(PosixAclSgidAuth::IfInGroup(1000)),
        PosixAclSgidAuth::IfInGroup(1000)
    );
    assert_eq!(
        PosixAclSgidAuth::IfInGroup(1000).intersect(PosixAclSgidAuth::IfInGroup(2000)),
        PosixAclSgidAuth::Clear
    );
}

#[::fuchsia::test]
async fn xattr_selinux_denials_precede_support_and_non_dir_default() {
    spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
        let policy_bytes =
            include_bytes!("../../../lib/selinux/testdata/micro_policies/hooks_tests_policy")
                .to_vec();
        security_server.set_enforcing(false);
        security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

        let acl_fs = create_test_fs(current_task, true);
        let non_acl_fs = create_test_fs(current_task, false);
        security::file_system_resolve_security(current_task, &acl_fs).expect("resolve acl_fs");
        security::file_system_resolve_security(current_task, &non_acl_fs)
            .expect("resolve non_acl_fs");

        let rw_mount = MountInfo::detached();
        let access_name = PosixAclKind::Access.xattr_name();
        let default_name = PosixAclKind::Default.xattr_name();
        let valid_raw = sample_extended_acl().to_xattr();
        let header_only: [u8; 4] = 2u32.to_le_bytes();
        let malformed: [u8; 3] = [0, 0, 0];

        let init_label = |node: &FsNodeHandle| {
            let entry = DirEntry::new_unrooted(node.clone());
            security::fs_node_init_with_dentry_no_xattr(current_task, &entry)
                .expect("init node label");
        };

        // Under `hooks_tests_policy`, `kernel_t` lacks both `getattr` and `setattr` on
        // unlabeled files and symlinks.
        let non_acl_file = make_node(
            &non_acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        init_label(&non_acl_file);

        let symlink = make_node(
            &acl_fs,
            InMemorySymlinkOps,
            mode!(IFLNK, 0o777),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        init_label(&symlink);

        let acl_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        init_label(&acl_file);

        let private_file = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::IS_PRIVATE,
        );

        // In permissive mode, non-ACL FS / symlink / IS_PRIVATE nodes return ENOTSUP and
        // non-directory Default xattrs take their early-return paths.
        assert_eq!(
            non_acl_file.get_xattr(current_task, &rw_mount, access_name, 0),
            error!(ENOTSUP)
        );
        assert_eq!(symlink.get_xattr(current_task, &rw_mount, access_name, 0), error!(ENOTSUP));
        assert_eq!(
            acl_file.set_xattr(current_task, &rw_mount, default_name, &[], XattrOp::Set),
            Ok(())
        );
        assert_eq!(acl_file.remove_xattr(current_task, &rw_mount, default_name), Ok(()));
        assert_eq!(
            acl_file.set_xattr(current_task, &rw_mount, default_name, &valid_raw, XattrOp::Set),
            error!(EACCES)
        );
        assert_eq!(
            private_file.get_xattr(current_task, &rw_mount, access_name, 0),
            error!(ENOTSUP)
        );

        // In enforcing mode, SELinux `getattr`/`setattr` denials return EACCES ahead of
        // `check_posix_acl_supported()` (ENOTSUP) and ahead of non-directory Default early
        // returns (`Ok(())` / `EACCES`).
        security_server.set_enforcing(true);
        for unsupported in [&non_acl_file, &symlink] {
            assert_eq!(
                unsupported.get_xattr(current_task, &rw_mount, access_name, 0),
                error!(EACCES)
            );
            assert_eq!(
                unsupported.set_xattr(
                    current_task,
                    &rw_mount,
                    access_name,
                    &valid_raw,
                    XattrOp::Set,
                ),
                error!(EACCES)
            );
            assert_eq!(
                unsupported.set_xattr(
                    current_task,
                    &rw_mount,
                    access_name,
                    &malformed,
                    XattrOp::Set,
                ),
                error!(EACCES)
            );
            assert_eq!(
                unsupported.remove_xattr(current_task, &rw_mount, access_name),
                error!(EACCES)
            );
        }

        assert_eq!(acl_file.get_xattr(current_task, &rw_mount, default_name, 0), error!(EACCES));
        assert_eq!(
            acl_file.set_xattr(current_task, &rw_mount, default_name, &[], XattrOp::Set),
            error!(EACCES)
        );
        assert_eq!(
            acl_file.set_xattr(current_task, &rw_mount, default_name, &header_only, XattrOp::Set),
            error!(EACCES)
        );
        assert_eq!(
            acl_file.set_xattr(current_task, &rw_mount, default_name, &valid_raw, XattrOp::Set),
            error!(EACCES)
        );
        assert_eq!(acl_file.remove_xattr(current_task, &rw_mount, default_name), error!(EACCES));

        // `FsNodeFlags::IS_PRIVATE` nodes bypass SELinux checks and still return ENOTSUP.
        assert_eq!(
            private_file.get_xattr(current_task, &rw_mount, access_name, 0),
            error!(ENOTSUP)
        );
        assert_eq!(
            private_file.set_xattr(current_task, &rw_mount, access_name, &valid_raw, XattrOp::Set,),
            error!(ENOTSUP)
        );
        assert_eq!(
            private_file.remove_xattr(current_task, &rw_mount, access_name),
            error!(ENOTSUP)
        );
    })
    .await;
}

#[::fuchsia::test]
async fn simple_set_posix_acl_keeps_ctime_monotonic() {
    spawn_kernel_and_run(async |current_task| {
        for timestamp_policy in [
            TimestampPolicy::VfsManaged,
            TimestampPolicy::SkipWriteUpdates,
            TimestampPolicy::FilesystemManaged,
        ] {
            let fs_manages_timestamps = timestamp_policy == TimestampPolicy::FilesystemManaged;
            let fs = create_test_fs_with_timestamps(&current_task, true, timestamp_policy);
            let node = make_node(
                &fs,
                InMemoryNodeOps,
                mode!(IFREG, 0o644),
                FsCred::root(),
                FsNodeFlags::empty(),
            );
            let acl = Arc::new(sample_extended_acl());

            // Past timestamp relative to UTC: `FilesystemManaged` nodes bump by `+1ns` to stay
            // anchored in the backing clock domain, while `VfsManaged` and `SkipWriteUpdates`
            // nodes advance to at least `utc_now()`.
            let now_before = utc::utc_now();
            let past_ctime = UtcInstant::from_nanos(now_before.into_nanos() - 60_000_000_000);
            node.update_info(|info| {
                info.time_status_change = past_ctime;
            });
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(Arc::clone(&acl)), false),
            )
            .expect("simple_set_posix_acl with past ctime");
            if fs_manages_timestamps {
                assert_eq!(
                    node.info().time_status_change,
                    UtcInstant::from_nanos(past_ctime.into_nanos() + 1)
                );
            } else {
                assert!(node.info().time_status_change >= now_before);
            }

            // Future timestamp relative to UTC: all policies bump strictly by `+1ns`.
            let future_ctime =
                UtcInstant::from_nanos(utc::utc_now().into_nanos().saturating_add(60_000_000_000));
            node.update_info(|info| {
                info.time_status_change = future_ctime;
            });
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                from_xattr_op(Some(acl), false),
            )
            .expect("simple_set_posix_acl with future ctime");
            assert_eq!(
                node.info().time_status_change,
                UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
            );
        }
    })
    .await;
}

struct CreationDirState {
    policy: PosixAclCachePolicy,
    children: Mutex<BTreeMap<FsString, FsNodeHandle>>,
    unlinked_names: Mutex<Vec<FsString>>,
    child_get_access_calls: AtomicUsize,
    child_get_default_calls: AtomicUsize,
    child_on_create_calls: Mutex<Vec<(PosixAclKind, PosixAcl)>>,
    fail_get_default: Mutex<Option<Errno>>,
    fail_on_create_access: Mutex<Option<Errno>>,
    fail_on_create_default: Mutex<Option<Errno>>,
    fail_security_xattr: Mutex<Option<Errno>>,
}

impl CreationDirState {
    fn new(policy: PosixAclCachePolicy) -> Arc<Self> {
        Arc::new(Self {
            policy,
            children: Mutex::new(BTreeMap::new()),
            unlinked_names: Mutex::new(Vec::new()),
            child_get_access_calls: AtomicUsize::new(0),
            child_get_default_calls: AtomicUsize::new(0),
            child_on_create_calls: Mutex::new(Vec::new()),
            fail_get_default: Mutex::new(None),
            fail_on_create_access: Mutex::new(None),
            fail_on_create_default: Mutex::new(None),
            fail_security_xattr: Mutex::new(None),
        })
    }
}

struct CreationChildOps {
    dir_state: Arc<CreationDirState>,
    xattrs: MemoryXattrStorage,
    uncached_access: Mutex<Option<Arc<PosixAcl>>>,
    uncached_default: Mutex<Option<Arc<PosixAcl>>>,
}

impl CreationChildOps {
    fn new(dir_state: Arc<CreationDirState>) -> Self {
        Self {
            dir_state,
            xattrs: MemoryXattrStorage::default(),
            uncached_access: Mutex::new(None),
            uncached_default: Mutex::new(None),
        }
    }
}

impl FsNodeOps for CreationChildOps {
    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        error!(ENOTSUP)
    }

    fn mknod(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        _dev: DeviceId,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let child = node.fs().create_node_and_allocate_node_id(
            CreationChildOps::new(self.dir_state.clone()),
            FsNodeInfo::new(mode, owner),
        );
        self.dir_state.children.lock().insert(name.to_owned(), child.clone());
        Ok(child)
    }

    fn mkdir(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let child = node.fs().create_node_and_allocate_node_id(
            CreationChildOps::new(self.dir_state.clone()),
            FsNodeInfo::new(mode, owner),
        );
        self.dir_state.children.lock().insert(name.to_owned(), child.clone());
        Ok(child)
    }

    fn create_symlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _target: &FsStr,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let child = node.fs().create_node_and_allocate_node_id(
            InMemorySymlinkOps,
            FsNodeInfo::new(mode!(IFLNK, 0o777), owner),
        );
        self.dir_state.children.lock().insert(name.to_owned(), child.clone());
        Ok(child)
    }

    fn create_tmpfile(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        Ok(node.fs().create_node_and_allocate_node_id(
            CreationChildOps::new(self.dir_state.clone()),
            FsNodeInfo::new(mode, owner),
        ))
    }

    fn unlink(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        self.dir_state.children.lock().remove(name);
        self.dir_state.unlinked_names.lock().push(name.to_owned());
        Ok(())
    }

    fn get_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        Ok(ValueOrSize::Value(self.xattrs.get_xattr(name)?))
    }

    fn set_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        value: &[u8],
        op: XattrOp,
    ) -> Result<(), Errno> {
        if name.starts_with(b"security.") {
            if let Some(err) = self.dir_state.fail_security_xattr.lock().clone() {
                return Err(err);
            }
        }
        self.xattrs.set_xattr(name, value, op)
    }

    fn remove_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<(), Errno> {
        self.xattrs.remove_xattr(name)
    }

    fn list_xattrs(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        Ok(ValueOrSize::Value(self.xattrs.list_xattrs()?))
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        self.dir_state.policy
    }

    fn get_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        let record_call = || match kind {
            PosixAclKind::Access => {
                self.dir_state.child_get_access_calls.fetch_add(1, Ordering::SeqCst);
            }
            PosixAclKind::Default => {
                self.dir_state.child_get_default_calls.fetch_add(1, Ordering::SeqCst);
            }
        };
        match self.dir_state.policy {
            PosixAclCachePolicy::InMemory => {
                panic!("VFS must never call get_posix_acl on InMemory nodes")
            }
            PosixAclCachePolicy::Cached => {
                record_call();
                if kind == PosixAclKind::Default {
                    if let Some(err) = self.dir_state.fail_get_default.lock().clone() {
                        return Err(err);
                    }
                }
                node.xattr_get_posix_acl(current_task, kind)
            }
            PosixAclCachePolicy::Uncached => {
                record_call();
                if kind == PosixAclKind::Default {
                    if let Some(err) = self.dir_state.fail_get_default.lock().clone() {
                        return Err(err);
                    }
                }
                match kind {
                    PosixAclKind::Access => Ok(self.uncached_access.lock().clone()),
                    PosixAclKind::Default => Ok(self.uncached_default.lock().clone()),
                }
            }
        }
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        if let PosixAclSetOp::OnCreate { ref acl } = op {
            match kind {
                PosixAclKind::Access => {
                    if let Some(err) = self.dir_state.fail_on_create_access.lock().clone() {
                        return Err(err);
                    }
                }
                PosixAclKind::Default => {
                    if let Some(err) = self.dir_state.fail_on_create_default.lock().clone() {
                        return Err(err);
                    }
                }
            }
            self.dir_state.child_on_create_calls.lock().push((kind, (**acl).clone()));
        }
        match self.dir_state.policy {
            PosixAclCachePolicy::InMemory => {
                panic!("VFS must never call set_posix_acl on InMemory nodes")
            }
            PosixAclCachePolicy::Cached => node.xattr_set_posix_acl(
                current_task,
                kind,
                op,
                |_info, _mode_changed, _info_write_proof| Ok(()),
            ),
            PosixAclCachePolicy::Uncached => {
                let stored = match op {
                    PosixAclSetOp::FromXattr { acl, .. } => match kind {
                        PosixAclKind::Access => acl.filter(|acl| !acl.is_minimal()),
                        PosixAclKind::Default => acl,
                    },
                    PosixAclSetOp::OnCreate { acl } => {
                        if kind == PosixAclKind::Access && acl.is_minimal() {
                            None
                        } else {
                            Some(acl)
                        }
                    }
                };
                match kind {
                    PosixAclKind::Access => *self.uncached_access.lock() = stored,
                    PosixAclKind::Default => *self.uncached_default.lock() = stored,
                }
                Ok(())
            }
        }
    }
}

struct NamedTestFsOps {
    name: &'static str,
    supports_acl: bool,
}

impl FileSystemOps for NamedTestFsOps {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(Default::default())
    }

    fn name(&self) -> &'static FsStr {
        self.name.into()
    }

    fn supports_posix_acl(&self) -> bool {
        self.supports_acl
    }
}

fn create_creation_test_ns(
    current_task: &CurrentTask,
    fs_name: &'static str,
    supports_acl: bool,
    policy: PosixAclCachePolicy,
) -> (Arc<Namespace>, Arc<CreationDirState>) {
    let dir_state = CreationDirState::new(policy);
    let fs = FileSystem::new(
        current_task.kernel(),
        CacheMode::Permanent,
        NamedTestFsOps { name: fs_name, supports_acl },
        FileSystemOptions::default(),
    )
    .expect("create test fs");
    fs.create_root(1, CreationChildOps::new(dir_state.clone()));
    (Namespace::new(fs), dir_state)
}

#[::fuchsia::test]
async fn create_node_default_acl_inheritance_in_memory() {
    spawn_kernel_and_run(async |current_task| {
        let (ns, _dir_state) = create_creation_test_ns(
            &current_task,
            "test_posix_acl_fs",
            true,
            PosixAclCachePolicy::InMemory,
        );
        let root = ns.root();
        let root_node = &root.entry.node;
        let mount = MountInfo::detached();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        root_node.update_info(|info| {
            info.uid = 1000;
            info.gid = 1000;
            info.mode = mode!(IFDIR, 0o777);
        });

        // 1. Without a default ACL, UmaskOrDefaultAcl applies umask and allocates no rare_data.
        current_task.fs().set_umask(FileMode::from_bits(0o027));
        let plain_file = root
            .create_node(&current_task, "plain_file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("create plain_file");
        assert_eq!(plain_file.entry.node.info().mode, mode!(IFREG, 0o640));
        assert!(plain_file.entry.node.rare_data.get().is_none());
        assert_eq!(
            plain_file.entry.node.flags.load(Ordering::Acquire)
                & (FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL),
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );

        // bind_socket without a default ACL applies umask once.
        let plain_sock = Socket::new(
            &current_task,
            SocketDomain::Unix,
            SocketType::Stream,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )
        .expect("create plain_sock");
        let plain_sock_node = root
            .bind_socket(
                &current_task,
                "plain_sock".into(),
                plain_sock.clone(),
                SocketAddress::Unix("plain_sock".into()),
                mode!(IFSOCK, 0o777),
            )
            .expect("bind plain_sock");
        assert_eq!(plain_sock_node.entry.node.info().mode, mode!(IFSOCK, 0o750));
        assert!(plain_sock_node.entry.node.has_no_access_acl());
        plain_sock.close(&current_task);

        // 2. Extended default ACL with restrictive umask (0o077):
        //    - UmaskOrDefaultAcl suppresses umask and inherits access (+ default on dirs).
        //    - Verbatim skips both umask and default ACL inheritance.
        //    - UmaskThenDefaultAcl (bind_socket) applies umask FIRST, then inherits default ACL.
        let ext_default = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), RW),
            entry(PosixAclTag::GroupObj, RX),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, R),
        ])
        .expect("valid ext_default");
        root_node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &ext_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set ext_default");
        current_task.fs().set_umask(FileMode::from_bits(0o077));

        // User-facing file creation: umask suppressed; mode = 0o666 & 0o774 = 0o664.
        let acl_file = root
            .create_node(&current_task, "acl_file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("create acl_file");
        assert_eq!(acl_file.entry.node.info().mode, mode!(IFREG, 0o664));
        let expected_file_acl = ext_default.inherit_for_child(mode!(IFREG, 0o666));
        assert_eq!(
            acl_file.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            expected_file_acl.access.map(Arc::new)
        );
        assert_eq!(
            acl_file.entry.node.get_posix_acl(&current_task, PosixAclKind::Default).unwrap(),
            None
        );
        assert!(
            acl_file.entry.node.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL)
        );
        // Enforce inherited ACL: uid 2000 gets RW via named User(2000) & Mask(rw-).
        current_task.set_creds(Credentials::with_ids(2000, 2000));
        assert_eq!(
            acl_file.entry.node.check_access(
                &current_task,
                &mount,
                RW,
                CheckAccessReason::InternalPermissionChecks,
                Auditable::None,
            ),
            Ok(())
        );
        current_task.set_creds(Credentials::with_ids(1000, 1000));

        // User-facing subdirectory creation: umask suppressed; inherits both Access & Default.
        let acl_dir = root
            .create_node(&current_task, "acl_dir".into(), mode!(IFDIR, 0o750), DeviceId::NONE)
            .expect("create acl_dir");
        assert_eq!(acl_dir.entry.node.info().mode, mode!(IFDIR, 0o750));
        let expected_dir_acl = ext_default.inherit_for_child(mode!(IFDIR, 0o750));
        assert_eq!(
            acl_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            expected_dir_acl.access.map(Arc::new)
        );
        assert_eq!(
            acl_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default).unwrap(),
            Some(Arc::new(ext_default.clone()))
        );

        // Symlinks never inherit default ACLs.
        let sym = root
            .create_symlink(&current_task, "sym".into(), "target".into())
            .expect("create symlink");
        assert_eq!(
            sym.entry.node.flags.load(Ordering::Acquire)
                & (FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL),
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );

        // Verbatim FsNode::create_node skips both umask and parent default ACL.
        let verbatim_node = root_node
            .create_node(
                &current_task,
                &mount,
                "verbatim".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create verbatim");
        assert_eq!(verbatim_node.info().mode, mode!(IFREG, 0o666));
        assert!(verbatim_node.has_no_access_acl());
        assert!(verbatim_node.rare_data.get().is_none());

        // O_TMPFILE (NamespaceNode::create_tmpfile -> UmaskOrDefaultAcl) suppresses umask and
        // inherits the parent's default ACL; create_tmpfile and create_tmpfile_internal
        // (Verbatim) skip both umask and default ACL.
        let user_tmp = root
            .create_tmpfile(&current_task, mode!(IFREG, 0o666), OpenFlags::RDWR)
            .expect("create user tmpfile");
        assert_eq!(user_tmp.entry.node.info().mode, mode!(IFREG, 0o664));
        assert_eq!(
            user_tmp.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            ext_default.inherit_for_child(mode!(IFREG, 0o666)).access.map(Arc::new)
        );

        let verbatim_tmp = root_node
            .create_tmpfile(&current_task, &mount, mode!(IFREG, 0o666), FsNodeLinkBehavior::Allowed)
            .expect("create verbatim tmpfile");
        assert_eq!(verbatim_tmp.info().mode, mode!(IFREG, 0o666));
        assert!(verbatim_tmp.has_no_access_acl());
        assert!(verbatim_tmp.rare_data.get().is_none());

        let internal_tmp = root_node
            .create_tmpfile_internal(
                &current_task,
                mode!(IFREG, 0o666),
                FsNodeLinkBehavior::Disallowed,
            )
            .expect("create internal tmpfile");
        assert_eq!(internal_tmp.info().mode, mode!(IFREG, 0o666));
        assert!(internal_tmp.has_no_access_acl());

        // UmaskThenDefaultAcl (bind_socket): with umask 0o022 on IFSOCK|0o777, umask produces
        // 0o755 FIRST, and then ext_default (u::rwx, u:2000:rw-, g::r-x, m::rwx, o::r--)
        // intersects to 0o754 with Mask=r-x and Other=r--.
        current_task.fs().set_umask(FileMode::from_bits(0o022));
        let acl_sock = Socket::new(
            &current_task,
            SocketDomain::Unix,
            SocketType::Stream,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )
        .expect("create acl_sock");
        let acl_sock_node = root
            .bind_socket(
                &current_task,
                "acl_sock".into(),
                acl_sock.clone(),
                SocketAddress::Unix("acl_sock".into()),
                mode!(IFSOCK, 0o777),
            )
            .expect("bind acl_sock");
        assert_eq!(acl_sock_node.entry.node.info().mode, mode!(IFSOCK, 0o754));
        let expected_sock_acl = ext_default.inherit_for_child(mode!(IFSOCK, 0o755));
        assert_eq!(
            acl_sock_node.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            expected_sock_acl.access.map(Arc::new)
        );
        acl_sock.close(&current_task);

        // 3. Minimal default ACL: suppresses umask; files inherit no access ACL (zero
        //    rare_data), while subdirs inherit no access ACL + the minimal default ACL.
        let min_default = PosixAcl::from_mode(mode!(IFDIR, 0o750));
        root_node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &min_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set min_default");
        current_task.fs().set_umask(FileMode::from_bits(0o077));

        let min_file = root
            .create_node(&current_task, "min_file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("create min_file");
        assert_eq!(min_file.entry.node.info().mode, mode!(IFREG, 0o640));
        assert!(min_file.entry.node.has_no_access_acl());
        assert!(min_file.entry.node.rare_data.get().is_none());

        let min_subdir = root
            .create_node(&current_task, "min_subdir".into(), mode!(IFDIR, 0o777), DeviceId::NONE)
            .expect("create min_subdir");
        assert_eq!(min_subdir.entry.node.info().mode, mode!(IFDIR, 0o750));
        assert!(min_subdir.entry.node.has_no_access_acl());
        assert_eq!(
            min_subdir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default).unwrap(),
            Some(Arc::new(min_default))
        );
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_cached_and_uncached_on_create_and_negative_flags() {
    spawn_kernel_and_run(async |current_task| {
        let mount = MountInfo::detached();
        current_task.set_creds(Credentials::with_ids(1000, 1000));

        // Part A: Cached policy.
        let (cached_ns, cached_state) = create_creation_test_ns(
            &current_task,
            "test_posix_acl_fs",
            true,
            PosixAclCachePolicy::Cached,
        );
        let cached_root = cached_ns.root();
        cached_root.entry.node.update_info(|info| {
            info.uid = 1000;
            info.gid = 1000;
            info.mode = mode!(IFDIR, 0o777);
        });

        // A1. Parent has no default ACL: new file, new dir, and O_TMPFILE all get
        //     NO_ACCESS_ACL | NO_DEFAULT_ACL immediately, zero rare_data allocation, and
        //     zero OnCreate / child get_posix_acl calls.
        let no_acl_file = cached_root
            .create_node(&current_task, "f0".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create f0");
        let no_acl_dir = cached_root
            .create_node(&current_task, "d0".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create d0");
        let no_acl_tmp = cached_root
            .create_tmpfile(&current_task, mode!(IFREG, 0o600), OpenFlags::RDWR)
            .expect("create tmp0");
        assert!(cached_state.child_on_create_calls.lock().is_empty());
        let prev_access_gets = cached_state.child_get_access_calls.load(Ordering::SeqCst);
        let prev_default_gets = cached_state.child_get_default_calls.load(Ordering::SeqCst);
        for node in [&no_acl_file.entry.node, &no_acl_dir.entry.node, &no_acl_tmp.entry.node] {
            assert_eq!(
                node.flags.load(Ordering::Acquire)
                    & (FsNodeFlags::NO_ACCESS_ACL
                        | FsNodeFlags::NO_DEFAULT_ACL
                        | FsNodeFlags::HAS_POSIX_ACL_CACHE),
                FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
            );
            assert!(node.rare_data.get().is_none());
            assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
            assert_eq!(node.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        }
        assert_eq!(cached_state.child_get_access_calls.load(Ordering::SeqCst), prev_access_gets);
        assert_eq!(cached_state.child_get_default_calls.load(Ordering::SeqCst), prev_default_gets);

        // A2. Parent has minimal default ACL: new subdir invokes OnCreate(Default) only and
        //     marks Access absent (both flag and cache slot).
        let min_default = PosixAcl::from_mode(mode!(IFDIR, 0o750));
        cached_root
            .entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &min_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set min_default on cached_root");
        let min_dir = cached_root
            .create_node(&current_task, "d_min".into(), mode!(IFDIR, 0o777), DeviceId::NONE)
            .expect("create d_min");
        assert_eq!(
            *cached_state.child_on_create_calls.lock(),
            vec![(PosixAclKind::Default, min_default.clone())]
        );
        let min_dir_flags = min_dir.entry.node.flags.load(Ordering::Acquire);
        assert!(min_dir_flags.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE));
        assert!(min_dir_flags.contains(FsNodeFlags::NO_ACCESS_ACL));
        assert!(!min_dir_flags.contains(FsNodeFlags::NO_DEFAULT_ACL));
        let gets_before = (
            cached_state.child_get_access_calls.load(Ordering::SeqCst),
            cached_state.child_get_default_calls.load(Ordering::SeqCst),
        );
        assert_eq!(min_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(
            min_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(Arc::new(min_default)))
        );
        assert_eq!(
            (
                cached_state.child_get_access_calls.load(Ordering::SeqCst),
                cached_state.child_get_default_calls.load(Ordering::SeqCst),
            ),
            gets_before
        );

        // A3. Parent has extended default ACL: file invokes OnCreate(Access) and marks Default
        //     absent; subdir invokes OnCreate(Access) and OnCreate(Default).
        cached_state.child_on_create_calls.lock().clear();
        let ext_default = sample_extended_acl();
        cached_root
            .entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &ext_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set ext_default on cached_root");

        let ext_file = cached_root
            .create_node(&current_task, "f_ext".into(), mode!(IFREG, 0o660), DeviceId::NONE)
            .expect("create f_ext");
        let expected_ext_file_acl =
            ext_default.inherit_for_child(mode!(IFREG, 0o660)).access.unwrap();
        assert_eq!(
            *cached_state.child_on_create_calls.lock(),
            vec![(PosixAclKind::Access, expected_ext_file_acl.clone())]
        );
        assert!(
            ext_file.entry.node.flags.load(Ordering::Acquire).contains(FsNodeFlags::NO_DEFAULT_ACL)
        );
        assert!(!ext_file.entry.node.has_no_access_acl());

        let gets_before_ext_file = (
            cached_state.child_get_access_calls.load(Ordering::SeqCst),
            cached_state.child_get_default_calls.load(Ordering::SeqCst),
        );
        assert_eq!(
            ext_file.entry.node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(Arc::new(expected_ext_file_acl)))
        );
        assert_eq!(
            ext_file.entry.node.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(None)
        );
        assert_eq!(
            (
                cached_state.child_get_access_calls.load(Ordering::SeqCst),
                cached_state.child_get_default_calls.load(Ordering::SeqCst),
            ),
            gets_before_ext_file
        );

        cached_state.child_on_create_calls.lock().clear();
        let ext_dir = cached_root
            .create_node(&current_task, "d_ext".into(), mode!(IFDIR, 0o770), DeviceId::NONE)
            .expect("create d_ext");
        let expected_ext_dir_acl =
            ext_default.inherit_for_child(mode!(IFDIR, 0o770)).access.unwrap();
        assert_eq!(
            *cached_state.child_on_create_calls.lock(),
            vec![
                (PosixAclKind::Access, expected_ext_dir_acl.clone()),
                (PosixAclKind::Default, ext_default.clone()),
            ]
        );
        let gets_before_ext_dir = (
            cached_state.child_get_access_calls.load(Ordering::SeqCst),
            cached_state.child_get_default_calls.load(Ordering::SeqCst),
        );
        assert_eq!(
            ext_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(Arc::new(expected_ext_dir_acl)))
        );
        assert_eq!(
            ext_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(Arc::new(ext_default.clone())))
        );
        assert_eq!(
            (
                cached_state.child_get_access_calls.load(Ordering::SeqCst),
                cached_state.child_get_default_calls.load(Ordering::SeqCst),
            ),
            gets_before_ext_dir
        );

        // Part B: Uncached policy (e.g., OverlayFs) never sets NO_*_ACL or HAS_POSIX_ACL_CACHE.
        let (uncached_ns, uncached_state) = create_creation_test_ns(
            &current_task,
            "test_posix_acl_fs",
            true,
            PosixAclCachePolicy::Uncached,
        );
        let uncached_root = uncached_ns.root();
        uncached_root.entry.node.update_info(|info| {
            info.uid = 1000;
            info.gid = 1000;
            info.mode = mode!(IFDIR, 0o777);
        });

        let u_plain = uncached_root
            .create_node(&current_task, "u0".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create u0");
        assert_eq!(
            u_plain.entry.node.flags.load(Ordering::Acquire)
                & (FsNodeFlags::NO_ACCESS_ACL
                    | FsNodeFlags::NO_DEFAULT_ACL
                    | FsNodeFlags::HAS_POSIX_ACL_CACHE
                    | FsNodeFlags::DONT_CACHE_POSIX_ACL),
            FsNodeFlags::DONT_CACHE_POSIX_ACL | FsNodeFlags::NO_DEFAULT_ACL
        );
        assert!(uncached_state.child_on_create_calls.lock().is_empty());

        uncached_root
            .entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &ext_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set ext_default on uncached_root");
        let u_dir = uncached_root
            .create_node(&current_task, "ud".into(), mode!(IFDIR, 0o770), DeviceId::NONE)
            .expect("create ud");
        assert_eq!(
            u_dir.entry.node.flags.load(Ordering::Acquire)
                & (FsNodeFlags::NO_ACCESS_ACL
                    | FsNodeFlags::NO_DEFAULT_ACL
                    | FsNodeFlags::HAS_POSIX_ACL_CACHE
                    | FsNodeFlags::DONT_CACHE_POSIX_ACL),
            FsNodeFlags::DONT_CACHE_POSIX_ACL
        );
        assert_eq!(uncached_state.child_on_create_calls.lock().len(), 2);
        assert_eq!(
            u_dir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default),
            Ok(Some(Arc::new(ext_default)))
        );
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_unlinks_child_on_posix_acl_init_failure() {
    spawn_kernel_and_run(async |current_task| {
        let (ns, dir_state) = create_creation_test_ns(
            &current_task,
            "test_posix_acl_fs",
            true,
            PosixAclCachePolicy::Cached,
        );
        let root = ns.root();
        let mount = MountInfo::detached();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        root.entry.node.update_info(|info| {
            info.uid = 1000;
            info.gid = 1000;
            info.mode = mode!(IFDIR, 0o777);
        });

        let ext_default = sample_extended_acl();
        root.entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &ext_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set ext_default");

        // Case 1: OnCreate(Access) fails with ENOSPC -> child file is unlinked.
        *dir_state.fail_on_create_access.lock() = Some(errno!(ENOSPC));
        assert_eq!(
            root.create_node(
                &current_task,
                "fail_access".into(),
                mode!(IFREG, 0o660),
                DeviceId::NONE,
            )
            .err(),
            Some(errno!(ENOSPC))
        );
        assert!(dir_state.children.lock().is_empty());
        assert_eq!(*dir_state.unlinked_names.lock(), vec![FsString::from("fail_access")]);

        // Case 2: OnCreate(Access) succeeds, OnCreate(Default) fails with EIO -> child dir is
        // unlinked.
        *dir_state.fail_on_create_access.lock() = None;
        *dir_state.fail_on_create_default.lock() = Some(errno!(EIO));
        dir_state.unlinked_names.lock().clear();
        assert_eq!(
            root.create_node(
                &current_task,
                "fail_default".into(),
                mode!(IFDIR, 0o770),
                DeviceId::NONE,
            )
            .err(),
            Some(errno!(EIO))
        );
        assert!(dir_state.children.lock().is_empty());
        assert_eq!(*dir_state.unlinked_names.lock(), vec![FsString::from("fail_default")]);
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_unlinks_child_on_security_init_failure() {
    spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
        let policy_bytes =
            include_bytes!("../../../lib/selinux/testdata/micro_policies/hooks_tests_policy")
                .to_vec();
        security_server.set_enforcing(false);
        security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

        // "tmpfs" has `fs_use_xattr` in `hooks_tests_policy`, so `init_new_node_security_on_create`
        // persists `security.selinux` via `new_node.ops().set_xattr(...)`.
        let (ns, dir_state) =
            create_creation_test_ns(current_task, "tmpfs", true, PosixAclCachePolicy::Cached);
        security::file_system_resolve_security(current_task, &ns.root().entry.node.fs())
            .expect("resolve fs security");
        let root = ns.root();
        root.entry.node.update_info(|info| {
            info.mode = mode!(IFDIR, 0o777);
        });

        *dir_state.fail_security_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            root.create_node(
                current_task,
                "fail_selinux".into(),
                mode!(IFREG, 0o644),
                DeviceId::NONE,
            )
            .err(),
            Some(errno!(EIO))
        );
        assert!(dir_state.children.lock().is_empty());
        assert_eq!(*dir_state.unlinked_names.lock(), vec![FsString::from("fail_selinux")]);
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_denied_mknod_skips_parent_default_acl_lookup() {
    spawn_kernel_and_run(async |current_task| {
        for policy in [PosixAclCachePolicy::Cached, PosixAclCachePolicy::Uncached] {
            let (ns, dir_state) =
                create_creation_test_ns(&current_task, "test_posix_acl_fs", true, policy);
            let root = ns.root();
            root.entry.node.update_info(|info| {
                info.uid = 1000;
                info.gid = 1000;
                info.mode = mode!(IFDIR, 0o777);
            });

            // Unprivileged caller lacks CAP_MKNOD, so creating a character device fails with
            // EPERM before `prepare_child_posix_acl` queries the parent's default ACL.
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(
                root.create_node(
                    &current_task,
                    "denied_chr".into(),
                    mode!(IFCHR, 0o660),
                    DeviceId::new(1, 3),
                )
                .err(),
                Some(errno!(EPERM))
            );
            assert_eq!(dir_state.child_get_default_calls.load(Ordering::SeqCst), 0);

            // A permitted regular file creation reaches `prepare_child_posix_acl` and queries
            // the cold/uncached parent directory's default ACL once.
            root.create_node(
                &current_task,
                "allowed_reg".into(),
                mode!(IFREG, 0o660),
                DeviceId::NONE,
            )
            .expect("regular file creation succeeds");
            assert_eq!(dir_state.child_get_default_calls.load(Ordering::SeqCst), 1);
        }
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_sgid_with_default_acl_inheritance() {
    spawn_kernel_and_run(async |current_task| {
        const PARENT_GID: gid_t = 4000;
        let (ns, _dir_state) = create_creation_test_ns(
            &current_task,
            "test_posix_acl_fs",
            true,
            PosixAclCachePolicy::InMemory,
        );
        let root = ns.root();
        let mount = MountInfo::detached();
        root.entry.node.update_info(|info| {
            info.uid = 1000;
            info.gid = PARENT_GID;
            info.mode = FileMode::IFDIR | FileMode::ISGID | FileMode::from_bits(0o777);
        });

        // Default ACL whose Mask preserves IXGRP (`RWX`).
        let rwx_default = sample_extended_acl();
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        root.entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &rwx_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set rwx_default");

        // Subdirectory inherits S_ISGID and parent GID alongside both access and default ACLs.
        let subdir = root
            .create_node(&current_task, "sgid_sub".into(), mode!(IFDIR, 0o777), DeviceId::NONE)
            .expect("create sgid_sub");
        assert_eq!(subdir.entry.node.info().gid, PARENT_GID);
        assert_eq!(
            subdir.entry.node.info().mode,
            FileMode::IFDIR | FileMode::ISGID | FileMode::from_bits(0o770)
        );
        assert_eq!(
            subdir.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            Some(Arc::new(rwx_default.inherit_for_child(mode!(IFDIR, 0o777)).access.unwrap()))
        );
        assert_eq!(
            subdir.entry.node.get_posix_acl(&current_task, PosixAclKind::Default).unwrap(),
            Some(Arc::new(rwx_default.clone()))
        );

        // Non-directory with S_ISGID when default ACL preserves IXGRP:
        // - Caller outside PARENT_GID without CAP_FSETID clears S_ISGID.
        let cleared = root
            .create_node(
                &current_task,
                "sgid_cleared".into(),
                FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o777),
                DeviceId::NONE,
            )
            .expect("create sgid_cleared");
        assert_eq!(cleared.entry.node.info().gid, PARENT_GID);
        assert_eq!(cleared.entry.node.info().mode, mode!(IFREG, 0o770));
        assert_eq!(
            cleared.entry.node.get_posix_acl(&current_task, PosixAclKind::Access).unwrap(),
            Some(Arc::new(rwx_default.inherit_for_child(mode!(IFREG, 0o777)).access.unwrap()))
        );

        // - Caller in PARENT_GID retains S_ISGID.
        current_task.set_creds(Credentials::with_ids(1000, PARENT_GID));
        let kept_gid = root
            .create_node(
                &current_task,
                "sgid_kept_gid".into(),
                FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o777),
                DeviceId::NONE,
            )
            .expect("create sgid_kept_gid");
        assert_eq!(
            kept_gid.entry.node.info().mode,
            FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o770)
        );

        // - Caller outside PARENT_GID with CAP_FSETID retains S_ISGID.
        let mut fsetid_creds = Credentials::with_ids(1000, 1000);
        fsetid_creds.cap_effective = CAP_FSETID;
        current_task.set_creds(fsetid_creds);
        let kept_cap = root
            .create_node(
                &current_task,
                "sgid_kept_cap".into(),
                FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o777),
                DeviceId::NONE,
            )
            .expect("create sgid_kept_cap");
        assert_eq!(
            kept_cap.entry.node.info().mode,
            FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o770)
        );

        // Default ACL whose Mask strips IXGRP (`RW`): unprivileged caller outside PARENT_GID
        // retains S_ISGID because default ACL inheritance clears IXGRP before `can_retain_sgid`.
        let rw_mask_default = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), RW),
            entry(PosixAclTag::GroupObj, RW),
            entry(PosixAclTag::Mask, RW),
            entry(PosixAclTag::Other, NONE),
        ])
        .expect("valid rw_mask_default");
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        root.entry
            .node
            .set_xattr(
                &current_task,
                &mount,
                PosixAclKind::Default.xattr_name(),
                &rw_mask_default.to_xattr(),
                XattrOp::Set,
            )
            .expect("set rw_mask_default");
        let kept_no_ixgrp = root
            .create_node(
                &current_task,
                "sgid_kept_no_ixgrp".into(),
                FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o777),
                DeviceId::NONE,
            )
            .expect("create sgid_kept_no_ixgrp");
        assert_eq!(kept_no_ixgrp.entry.node.info().gid, PARENT_GID);
        assert_eq!(
            kept_no_ixgrp.entry.node.info().mode,
            FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o760)
        );
    })
    .await;
}

#[::fuchsia::test]
async fn create_node_parent_default_acl_lookup_error_aborts_before_create() {
    spawn_kernel_and_run(async |current_task| {
        for policy in [PosixAclCachePolicy::Cached, PosixAclCachePolicy::Uncached] {
            let (ns, dir_state) =
                create_creation_test_ns(&current_task, "test_posix_acl_fs", true, policy);
            let root = ns.root();
            root.entry.node.update_info(|info| {
                info.uid = 1000;
                info.gid = 1000;
                info.mode = mode!(IFDIR, 0o777);
            });
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            *dir_state.fail_get_default.lock() = Some(errno!(EIO));

            assert_eq!(
                root.create_node(
                    &current_task,
                    "err_file".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .err(),
                Some(errno!(EIO))
            );
            assert_eq!(
                root.create_node(
                    &current_task,
                    "err_dir".into(),
                    mode!(IFDIR, 0o755),
                    DeviceId::NONE,
                )
                .err(),
                Some(errno!(EIO))
            );
            assert!(dir_state.children.lock().is_empty());
            assert!(dir_state.unlinked_names.lock().is_empty());
        }
    })
    .await;
}

#[::fuchsia::test]
async fn has_no_posix_acl_tracks_access_and_default_flags() {
    spawn_kernel_and_run(async |current_task| {
        let acl_fs = create_test_fs(&current_task, true);
        let dir = make_node(
            &acl_fs,
            InMemoryNodeOps,
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        let mount = MountInfo::detached();
        assert!(dir.has_no_access_acl());
        assert!(dir.has_no_default_acl());
        assert!(dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(dir.has_no_posix_acl(PosixAclKind::Default));

        let acl = sample_extended_acl();

        dir.set_xattr(
            &current_task,
            &mount,
            PosixAclKind::Default.xattr_name(),
            &acl.to_xattr(),
            XattrOp::Set,
        )
        .expect("set default ACL");
        assert!(dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(!dir.has_no_default_acl());

        dir.remove_xattr(&current_task, &mount, PosixAclKind::Default.xattr_name())
            .expect("remove default ACL");
        assert!(dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(dir.has_no_default_acl());

        // Setting and removing `PosixAclKind::Access` toggles `NO_ACCESS_ACL` while leaving
        // `NO_DEFAULT_ACL` unaffected.
        dir.set_xattr(
            &current_task,
            &mount,
            PosixAclKind::Access.xattr_name(),
            &acl.to_xattr(),
            XattrOp::Set,
        )
        .expect("set access ACL");
        assert!(!dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!dir.has_no_access_acl());
        assert!(dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(dir.has_no_default_acl());

        dir.remove_xattr(&current_task, &mount, PosixAclKind::Access.xattr_name())
            .expect("remove access ACL");
        assert!(dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(dir.has_no_access_acl());
        assert!(dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(dir.has_no_default_acl());

        // Cached directory starts uncached (false), sets `NO_DEFAULT_ACL` after a cold negative
        // lookup without affecting `NO_ACCESS_ACL`, and clears it on `forget_cached_posix_acls()`.
        let cached_state = MockCachedState::new();
        let cached_dir = make_node(
            &acl_fs,
            MockCachedNodeOps::new(cached_state),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert!(!cached_dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!cached_dir.has_no_posix_acl(PosixAclKind::Default));
        assert_eq!(cached_dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert!(!cached_dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(cached_dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(cached_dir.has_no_default_acl());

        cached_dir.forget_cached_posix_acls();
        assert!(!cached_dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!cached_dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(!cached_dir.has_no_default_acl());

        // Non-directory always reports `has_no_default_acl() == true`.
        let cached_file = make_node(
            &acl_fs,
            MockCachedNodeOps::new(MockCachedState::new()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert!(!cached_file.has_no_posix_acl(PosixAclKind::Access));
        assert!(cached_file.has_no_posix_acl(PosixAclKind::Default));
        assert!(cached_file.has_no_default_acl());

        // `Uncached` (`DONT_CACHE_POSIX_ACL`) directory never sets negative fast-path flags even
        // after `get_posix_acl` returns `Ok(None)`; non-directory keeps `NO_DEFAULT_ACL == true`.
        let uncached_dir = make_node(
            &acl_fs,
            UncachedNodeOps::new(UncachedState::new()),
            mode!(IFDIR, 0o755),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert!(!uncached_dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!uncached_dir.has_no_posix_acl(PosixAclKind::Default));
        assert_eq!(uncached_dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(uncached_dir.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert!(!uncached_dir.has_no_posix_acl(PosixAclKind::Access));
        assert!(!uncached_dir.has_no_access_acl());
        assert!(!uncached_dir.has_no_posix_acl(PosixAclKind::Default));
        assert!(!uncached_dir.has_no_default_acl());

        let uncached_file = make_node(
            &acl_fs,
            UncachedNodeOps::new(UncachedState::new()),
            mode!(IFREG, 0o644),
            FsCred::root(),
            FsNodeFlags::empty(),
        );
        assert!(!uncached_file.has_no_posix_acl(PosixAclKind::Access));
        assert!(uncached_file.has_no_posix_acl(PosixAclKind::Default));
        assert_eq!(uncached_file.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));
        assert_eq!(uncached_file.get_posix_acl(&current_task, PosixAclKind::Default), Ok(None));
        assert!(!uncached_file.has_no_posix_acl(PosixAclKind::Access));
        assert!(!uncached_file.has_no_access_acl());
        assert!(uncached_file.has_no_posix_acl(PosixAclKind::Default));
        assert!(uncached_file.has_no_default_acl());
    })
    .await;
}
