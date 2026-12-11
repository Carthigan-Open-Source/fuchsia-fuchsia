// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::testing::spawn_kernel_and_run;
use crate::vfs::{
    CacheMode, FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions,
    FsNodeHandle, FsNodeInfo, FsNodeOps, PosixAclEntry, PosixAclTag, fs_node_impl_not_dir,
    fs_node_impl_symlink,
};
use fuchsia_runtime::UtcInstant;
use starnix_sync::Mutex;
use starnix_uapi::auth::FsCred;
use starnix_uapi::file_mode::{Access, mode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::{errno, statfs};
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
}

fn create_test_fs(current_task: &CurrentTask, supports_acl: bool) -> FileSystemHandle {
    let fs = FileSystem::new(
        current_task.kernel(),
        CacheMode::Uncached,
        TestFsOps { supports_acl },
        FileSystemOptions::default(),
    )
    .expect("create test fs");
    fs.create_root(1, InMemoryNodeOps);
    fs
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
