// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::testing::spawn_kernel_and_run;
use crate::time::utc;
use crate::vfs::{
    CacheMode, FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions,
    FsNodeHandle, FsNodeInfo, FsNodeOps, FsString, PosixAclEntry, PosixAclTag, TimestampPolicy,
    fs_node_impl_not_dir, fs_node_impl_symlink,
};
use fuchsia_runtime::UtcInstant;
use starnix_sync::Mutex;
use starnix_uapi::auth::FsCred;
use starnix_uapi::file_mode::{Access, mode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::{errno, statfs};
use std::collections::{HashMap, VecDeque};
use std::sync::Barrier;
use std::sync::atomic::AtomicUsize;

const RWX: Access = Access::ACCESS_MASK;
const RW: Access = Access::READ.union(Access::WRITE);
const RX: Access = Access::READ.union(Access::EXEC);
const R: Access = Access::READ;
const NONE: Access = Access::EXIST;

fn entry(tag: PosixAclTag, perm: Access) -> PosixAclEntry {
    PosixAclEntry { tag, perm }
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
                PosixAclSetOp::FromXattr { acl: Some(minimal), keep_sgid: false },
            )
            .expect("apply minimal access acl");
        assert_eq!(mem_node.info().mode, mode!(IFREG, 0o600));
        assert!(mem_node.has_no_access_acl());
        assert!(mem_node.rare_data.get().is_none());

        mem_node
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
            )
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(min_default.clone()), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(minimal_dir), keep_sgid: false },
        )
        .expect("minimize present access acl");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o700));
        assert!(dir.has_no_access_acl());
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));

        // Removing previously present Access and Default ACLs transitions Present -> Absent.
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
        )
        .expect("re-set extended access");
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
        )
        .expect("remove present access acl");
        assert!(dir.has_no_access_acl());
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(None));

        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Default,
            PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
        )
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: true },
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: true },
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(no_exec_extended.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
    on_persist_mode_barrier: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
}

impl MockXattrState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            xattrs: Mutex::new(HashMap::new()),
            persisted_modes: Mutex::new(Vec::new()),
            persisted_mode_changed: Mutex::new(Vec::new()),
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
        node.xattr_set_posix_acl(current_task, kind, op, |info, mode_changed| {
            let barrier = self.state.on_persist_mode_barrier.lock().take();
            if let Some((entered, proceed)) = barrier {
                entered.wait();
                proceed.wait();
            }
            let scripted = self.state.fail_next_persist_mode.lock().pop_front();
            if let Some(res) = scripted {
                res?;
            }
            self.state.persisted_modes.lock().push((info.mode, info.time_status_change));
            self.state.persisted_mode_changed.lock().push(mode_changed);
            if let Some(next_ctime) = self.state.next_persist_ctime.lock().pop_front() {
                info.time_status_change = next_ctime;
            }
            Ok(())
        })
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
        assert_eq!(dir.get_posix_acl(&current_task, PosixAclKind::Access), Ok(Some(acl.clone())));
        // Warm cache hit: no extra get_xattr call.
        assert_eq!(state.get_xattr_calls.load(Ordering::SeqCst), 1);

        // FromXattr minimal Access ACL removes backing xattr and sets NO_ACCESS_ACL.
        let minimal = Arc::new(PosixAcl::from_mode(mode!(IFDIR, 0o750)));
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::FromXattr { acl: Some(minimal), keep_sgid: true },
        )
        .expect("xattr set minimal access");
        assert_eq!(dir.info().mode, mode!(IFDIR, 0o750));
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), 1);
        assert!(!state.xattrs.lock().contains_key(PosixAclKind::Access.xattr_name()));
        assert!(dir.has_no_access_acl());

        // Removing an already-absent xattr ignores ENODATA and advances ctime strictly past
        // a future timestamp even when `!fs_manages_timestamps()`.
        let future_ctime =
            UtcInstant::from_nanos(utc::utc_now().into_nanos().saturating_add(60_000_000_000));
        dir.update_info(|info| info.time_status_change = future_ctime);
        dir.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
        )
        .expect("remove absent xattr");
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), 2);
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: true },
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
        assert_eq!(managed_file.info().time_status_change, sentinel_ctime);

        // Mode-changing `FromXattr`: callback sees `sentinel_ctime` (not `utc::utc_now()`) with
        // `mode_changed == true`; when the callback does not advance `ctime`, `xattr_set_posix_acl`
        // enforces monotonic `+1ns` advance atomically under `info.write()`.
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
            )
            .expect("managed timestamps mode-changing xattr set");
        assert_eq!(managed_file.info().mode, mode!(IFREG, 0o770));
        assert_eq!(managed_file.info().time_status_change, UtcInstant::from_nanos(2));
        assert_eq!(
            managed_state.persisted_modes.lock().as_slice(),
            &[(mode!(IFREG, 0o770), sentinel_ctime)]
        );
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true]);

        // Mode-preserving `FromXattr`: callback is invoked with `mode_changed == false` and its
        // refreshed `time_status_change` is committed atomically with the ACL cache.
        let backing_ctime = UtcInstant::from_nanos(500);
        managed_state.next_persist_ctime.lock().push_back(backing_ctime);
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: Some(same_mode_acl.clone()), keep_sgid: false },
            )
            .expect("managed timestamps mode-preserving xattr set");
        assert_eq!(managed_file.info().mode, mode!(IFREG, 0o770));
        assert_eq!(managed_file.info().time_status_change, backing_ctime);
        assert_eq!(
            managed_file.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(same_mode_acl))
        );
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true, false]);

        // Mode-preserving removal (`acl: None`): callback runs with `mode_changed == false` and
        // advances `ctime` monotonically when the callback returns a non-advancing timestamp.
        managed_state.next_persist_ctime.lock().push_back(UtcInstant::from_nanos(100));
        managed_file
            .apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
            )
            .expect("managed timestamps mode-preserving xattr remove");
        assert_eq!(managed_file.info().time_status_change, UtcInstant::from_nanos(501));
        assert!(managed_file.has_no_access_acl());
        assert_eq!(managed_state.persisted_mode_changed.lock().as_slice(), &[true, false, false]);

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
                PosixAclSetOp::FromXattr { acl: Some(acl), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl_v1.clone()), keep_sgid: false },
        )
        .expect("seed acl_v1");
        let ctime_after_seed = node.info().time_status_change;

        // 1. Mode-preserving `Some(acl)` failure in `persist_attrs(..., false)` rolls back xattr
        // and leaves cached ACL and `time_status_change` unchanged.
        state.fail_next_persist_mode.lock().push_back(error!(ENOSPC));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: Some(acl_v2_same_mode), keep_sgid: false },
            ),
            error!(ENOSPC)
        );
        assert_eq!(node.info().time_status_change, ctime_after_seed);
        assert_eq!(
            state.xattrs.lock().get(PosixAclKind::Access.xattr_name()).cloned(),
            Some(acl_v1.to_xattr())
        );
        assert_eq!(
            node.get_posix_acl(&current_task, PosixAclKind::Access),
            Ok(Some(acl_v1.clone()))
        );

        // 2. Mode-preserving `None` (`removexattr`) failure in `persist_attrs(..., false)` aborts
        // before calling `remove_xattr`, keeping xattr, cache, and `time_status_change` intact.
        let removes_before = state.remove_xattr_calls.load(Ordering::SeqCst);
        state.fail_next_persist_mode.lock().push_back(error!(ENOSPC));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
            ),
            error!(ENOSPC)
        );
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), removes_before);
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
                PosixAclSetOp::FromXattr { acl: Some(acl), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(non_exec_acl), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(uncached_acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr {
                    acl: Some(mode_preserving_access.clone()),
                    keep_sgid: false,
                },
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
                PosixAclSetOp::FromXattr { acl: Some(default_acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl), keep_sgid: false },
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        assert_eq!(state.remove_xattr_calls.load(Ordering::SeqCst), removes_before + 1);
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
        )
        .unwrap();
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));

        state.fail_next_persist_mode.lock().push_back(error!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: Some(acl_alt), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
        )
        .unwrap();
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));

        // Minimization runs persist_mode FIRST (fail-closed), then remove_xattr.
        // Successful mode rollback on remove_xattr EIO restores mode and keeps cache intact.
        let minimal_640 = Arc::new(PosixAcl::from_mode(mode!(IFREG, 0o640)));
        state.persisted_modes.lock().clear();
        *state.fail_next_remove_xattr.lock() = Some(errno!(EIO));
        assert_eq!(
            node.apply_posix_acl_op(
                &current_task,
                PosixAclKind::Access,
                PosixAclSetOp::FromXattr { acl: Some(minimal_640.clone()), keep_sgid: false },
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o770));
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
                PosixAclSetOp::FromXattr { acl: Some(minimal_640), keep_sgid: false },
            ),
            error!(EIO)
        );
        assert_eq!(node.info().mode, mode!(IFREG, 0o640));
        assert_eq!(
            node.info().time_status_change,
            UtcInstant::from_nanos(prev_ctime.into_nanos() + 1)
        );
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl.clone()), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl_v2), keep_sgid: false },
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
                        PosixAclSetOp::FromXattr { acl: Some(acl_v1_bg), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl_v1), keep_sgid: false },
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
            PosixAclSetOp::FromXattr { acl: Some(acl_v1), keep_sgid: false },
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
        node.apply_posix_acl_op(
            &current_task,
            PosixAclKind::Access,
            PosixAclSetOp::FromXattr { acl: None, keep_sgid: false },
        )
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
                PosixAclSetOp::FromXattr { acl: Some(acl_v1), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(minimal_700), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(Arc::clone(&acl)), keep_sgid: false },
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
                PosixAclSetOp::FromXattr { acl: Some(acl), keep_sgid: false },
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
