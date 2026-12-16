// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::test::{new_custom_overlay, new_fxfs, new_overlay, new_tmpfs_overlay};
use crate::{ActiveEntry, OverlayNode, OverlayStack};
use fs_args::MountParams;
use starnix_core::fs::tmpfs::TmpFs;
use starnix_core::security::PermissionFlags;
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::testing::spawn_kernel_and_run;
use starnix_core::time::utc;
use starnix_core::vfs::pseudo::simple_directory::SimpleDirectory;
use starnix_core::vfs::{
    CacheMode, CheckAccessReason, DirEntry, FileOps, FileSystem, FileSystemHandle, FileSystemOps,
    FileSystemOptions, FsLockDepType, FsNode, FsNodeAttrFlags, FsNodeInfo, FsNodeOps, FsStr,
    LookupContext, MemoryRegularNode, MountInfo, Namespace, NamespaceNode, PosixAcl, PosixAclEntry,
    PosixAclKind, PosixAclSetOp, PosixAclTag, RenameContext, StatxFlags, SymlinkMode,
    SymlinkTarget, TimeUpdateType, TimestampPolicy, ValueOrSize, XattrOp, fs_node_impl_not_dir,
};
use starnix_sync::{DynamicLockDepRwLock, LockDepReadGuard, Mutex, WriteProofToken};
use starnix_uapi::auth::{CAP_FOWNER, CAP_FSETID, Credentials, FsCred};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode, mode};
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{errno, error, statfs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const ACCESS_NONE: Access = Access::EXIST;
const ACCESS_RW: Access = Access::READ.union(Access::WRITE);
const ACCESS_RX: Access = Access::READ.union(Access::EXEC);
const ACCESS_RWX: Access = Access::READ.union(Access::WRITE).union(Access::EXEC);

fn new_no_acl_ramfs(kernel: &Kernel) -> FileSystemHandle {
    TmpFs::new_fs_with_name(kernel, "ramfs".into())
}

fn make_named_user_acl(
    user_obj: Access,
    uid: u32,
    user_perm: Access,
    group_obj: Access,
    mask: Access,
    other: Access,
) -> PosixAcl {
    PosixAcl::new(vec![
        PosixAclEntry { tag: PosixAclTag::UserObj, perm: user_obj },
        PosixAclEntry { tag: PosixAclTag::User(uid), perm: user_perm },
        PosixAclEntry { tag: PosixAclTag::GroupObj, perm: group_obj },
        PosixAclEntry { tag: PosixAclTag::Mask, perm: mask },
        PosixAclEntry { tag: PosixAclTag::Other, perm: other },
    ])
    .expect("valid POSIX ACL")
}

fn set_raw_acl_xattr(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
    value: &[u8],
) -> Result<(), Errno> {
    node.entry.node.set_xattr(current_task, &node.mount, kind.xattr_name(), value, XattrOp::Set)
}

fn set_acl(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
    acl: &PosixAcl,
) -> Result<(), Errno> {
    set_raw_acl_xattr(current_task, node, kind, &acl.to_xattr())
}

fn remove_acl(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
) -> Result<(), Errno> {
    node.entry.node.remove_xattr(current_task, &node.mount, kind.xattr_name())
}

fn assert_acl_eq(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
    expected: Option<&PosixAcl>,
) {
    assert_eq!(
        node.entry.node.get_posix_acl(current_task, kind).expect("get_posix_acl").as_deref(),
        expected
    );
}

fn has_upper(node: &NamespaceNode) -> bool {
    OverlayNode::from_fs_node(&node.entry.node).expect("overlay node").upper.get().is_some()
}

fn get_acl_xattr(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
    node.entry.node.get_xattr(current_task, &node.mount, kind.xattr_name(), usize::MAX)
}

fn new_acl_lower_tmpfs(kernel: &Kernel) -> (FileSystemHandle, NamespaceNode) {
    let lower = TmpFs::new_fs_with_options(
        kernel,
        FileSystemOptions {
            params: MountParams::parse(b"mode=0750,uid=42,gid=84".into()).expect("parse params"),
            ..Default::default()
        },
    )
    .expect("new_fs_with_options");
    let lower_root = Namespace::new(lower.clone()).root();
    (lower, lower_root)
}

/// Builds an unpromoted depth-2 `OverlayNode` over `overlay1_entry` via `init_fs_node_for_child`
/// (matching `test_overlay_file_get_memory_and_write_upgrade`) so tests can exercise depth-2
/// lower-only delegation and copy-up without re-entering `DirEntryChildrenRecursiveLevel` during
/// `DirEntry::lookup_child`.
fn make_depth2_lower_only(
    overlay2: &FileSystemHandle,
    overlay2_root: &NamespaceNode,
    overlay1_entry: &NamespaceNode,
    name: &str,
) -> NamespaceNode {
    let overlay2_root_node =
        OverlayNode::from_fs_node(&overlay2.root().node).expect("overlay2 root");
    let stacked_node = overlay2_root_node.init_fs_node_for_child(
        &overlay2.root().node,
        Some(ActiveEntry {
            entry: overlay1_entry.entry.clone(),
            mount: overlay1_entry.mount.to_passive(),
        }),
        None,
    );
    let stacked_entry = DirEntry::new(stacked_node, Some(overlay2.root().clone()), name.into());
    NamespaceNode { mount: overlay2_root.mount.clone(), entry: stacked_entry }
}

#[::fuchsia::test]
async fn test_posix_acl_wrap_fs_in_writable_layer_access_inheritance_and_noacl() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let (lower, lower_root) = new_acl_lower_tmpfs(kernel);

        let access_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RWX, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);
        let default_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RW, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);

        set_acl(current_task, &lower_root, PosixAclKind::Access, &access_acl)
            .expect("set root access ACL");
        set_acl(current_task, &lower_root, PosixAclKind::Default, &default_acl)
            .expect("set root default ACL");

        let overlay1 =
            OverlayStack::wrap_fs_in_writable_layer(current_task, lower).expect("wrap first layer");
        let overlay1_root = Namespace::new(overlay1.clone()).root();
        assert_acl_eq(current_task, &overlay1_root, PosixAclKind::Access, Some(&access_acl));
        assert_acl_eq(current_task, &overlay1_root, PosixAclKind::Default, Some(&default_acl));

        // Second writable layer over `overlay1` (depth 2) exercises stacked `copy_up_posix_acls`
        // reading through `overlay1`'s `OverlayNodeOps::get_posix_acl`, preserves both root
        // ACLs, enforces access, and syncs `chmod` mask without disturbing `overlay1`.
        let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1)
            .expect("wrap second layer");
        let overlay2_root = Namespace::new(overlay2).root();
        assert_acl_eq(current_task, &overlay2_root, PosixAclKind::Access, Some(&access_acl));
        assert_acl_eq(current_task, &overlay2_root, PosixAclKind::Default, Some(&default_acl));

        current_task.set_creds(Credentials::with_ids(2000, 2000));
        assert_eq!(
            overlay2_root.entry.node.check_access(
                current_task,
                &overlay2_root.mount,
                PermissionFlags::READ | PermissionFlags::EXEC,
                CheckAccessReason::Access,
                overlay2_root.entry.as_ref(),
            ),
            error!(EACCES)
        );
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        overlay2_root
            .entry
            .node
            .check_access(
                current_task,
                &overlay2_root.mount,
                PermissionFlags::READ | PermissionFlags::WRITE | PermissionFlags::EXEC,
                CheckAccessReason::Access,
                overlay2_root.entry.as_ref(),
            )
            .expect("uid 1000 allowed on depth-2 wrapped root");

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        overlay2_root
            .entry
            .node
            .chmod(current_task, &overlay2_root.mount, mode!(IFDIR, 0o700))
            .expect("chmod depth-2 wrapped root");
        let masked_root_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RWX, ACCESS_RX, ACCESS_NONE, ACCESS_NONE);
        assert_acl_eq(current_task, &overlay2_root, PosixAclKind::Access, Some(&masked_root_acl));
        assert_acl_eq(current_task, &overlay1_root, PosixAclKind::Access, Some(&access_acl));

        // Named user 1000 can create a child inside `overlay1` inheriting the wrapped root's
        // default ACL under a restrictive umask.
        current_task.fs().set_umask(FileMode::from_bits(0o077));
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        let child = overlay1_root
            .create_node(current_task, "child".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("uid 1000 creates child via wrapped root ACL");
        // Default ACL suppresses umask (0o077) and gives child mode 0o660 with named user 1000.
        assert_eq!(child.entry.node.info().mode, mode!(IFREG, 0o660));
        let expected_inherited_acl =
            make_named_user_acl(ACCESS_RW, 1000, ACCESS_RW, ACCESS_RX, ACCESS_RW, ACCESS_NONE);
        assert_acl_eq(current_task, &child, PosixAclKind::Access, Some(&expected_inherited_acl));

        // Wrapping a non-ACL lower filesystem succeeds with no ACLs.
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let no_acl_lower = new_no_acl_ramfs(kernel);
        let wrapped_no_acl = OverlayStack::wrap_fs_in_writable_layer(current_task, no_acl_lower)
            .expect("wrap non-ACL lower");
        let wrapped_no_acl_root = Namespace::new(wrapped_no_acl).root();
        assert_acl_eq(current_task, &wrapped_no_acl_root, PosixAclKind::Access, None);
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_depth2_lower_only_file_copy_up() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let (lower, lower_root) = new_acl_lower_tmpfs(kernel);

        let child_acl =
            make_named_user_acl(ACCESS_RW, 1000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);
        let lower_only_child = lower_root
            .create_node(
                current_task,
                "lower_only_child".into(),
                mode!(IFREG, 0o600),
                DeviceId::NONE,
            )
            .expect("create lower_only_child");
        set_acl(current_task, &lower_only_child, PosixAclKind::Access, &child_acl)
            .expect("set lower_only_child ACL");

        let overlay1 =
            OverlayStack::wrap_fs_in_writable_layer(current_task, lower).expect("wrap first layer");
        let overlay1_root = Namespace::new(overlay1.clone()).root();
        let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1)
            .expect("wrap second layer");
        let overlay2_root = Namespace::new(overlay2.clone()).root();

        let overlay1_child = overlay1_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_only_child".into())
            .expect("lookup lower_only_child in overlay1");
        let overlay2_child =
            make_depth2_lower_only(&overlay2, &overlay2_root, &overlay1_child, "lower_only_child");
        assert!(!has_upper(&overlay2_child));
        assert_acl_eq(current_task, &overlay2_child, PosixAclKind::Access, Some(&child_acl));
        // Exercise `FsNode::get_xattr` while depth-2 child is still unpromoted so the recursive
        // `overlay2 -> overlay1 -> lower` `get_posix_acl_for_xattr` delegation path runs without
        // copying up either layer.
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_child, PosixAclKind::Access),
            Ok(ValueOrSize::Value(child_acl.to_xattr().into()))
        );
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_child, PosixAclKind::Default),
            error!(ENODATA)
        );
        assert!(!has_upper(&overlay2_child), "get_xattr must not copy up overlay2 child");
        assert!(!has_upper(&overlay1_child), "get_xattr must not copy up overlay1 child");

        // Opening RDWR triggers `ensure_upper()` + `apply_copy_up_posix_acls()` through depth-2
        // stack without copying up `overlay1`.
        let _ = overlay2_child
            .open(current_task, OpenFlags::RDWR)
            .expect("open RDWR copies up lower-only child at depth 2");
        assert!(has_upper(&overlay2_child));
        assert!(!has_upper(&overlay1_child), "depth-2 copy-up must not copy up overlay1");
        assert_acl_eq(current_task, &overlay2_child, PosixAclKind::Access, Some(&child_acl));
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_child, PosixAclKind::Access),
            Ok(ValueOrSize::Value(child_acl.to_xattr().into()))
        );
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_child, PosixAclKind::Default),
            error!(ENODATA)
        );
        overlay2_child
            .entry
            .node
            .chmod(current_task, &overlay2_child.mount, mode!(IFREG, 0o600))
            .expect("chmod copied-up depth-2 child");
        let masked_child_acl =
            make_named_user_acl(ACCESS_RW, 1000, ACCESS_RW, Access::READ, ACCESS_NONE, ACCESS_NONE);
        assert_acl_eq(current_task, &overlay2_child, PosixAclKind::Access, Some(&masked_child_acl));
        assert_acl_eq(current_task, &overlay1_child, PosixAclKind::Access, Some(&child_acl));
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_depth2_lower_only_dir_copy_up() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let (lower, lower_root) = new_acl_lower_tmpfs(kernel);

        let access_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RWX, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);
        let default_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RW, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);
        let lower_only_dir = lower_root
            .create_node(current_task, "lower_only_dir".into(), mode!(IFDIR, 0o750), DeviceId::NONE)
            .expect("create lower_only_dir");
        set_acl(current_task, &lower_only_dir, PosixAclKind::Access, &access_acl)
            .expect("set lower_only_dir access ACL");
        set_acl(current_task, &lower_only_dir, PosixAclKind::Default, &default_acl)
            .expect("set lower_only_dir default ACL");

        let overlay1 =
            OverlayStack::wrap_fs_in_writable_layer(current_task, lower).expect("wrap first layer");
        let overlay1_root = Namespace::new(overlay1.clone()).root();
        let overlay2 = OverlayStack::wrap_fs_in_writable_layer(current_task, overlay1)
            .expect("wrap second layer");
        let overlay2_root = Namespace::new(overlay2.clone()).root();

        // `ensure_upper()` on a lower-only directory at depth 2 copies up both access and default
        // ACLs through `overlay1` without mutating `overlay1`.
        let overlay1_dir = overlay1_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_only_dir".into())
            .expect("lookup lower_only_dir in overlay1");
        let overlay2_dir =
            make_depth2_lower_only(&overlay2, &overlay2_root, &overlay1_dir, "lower_only_dir");
        let overlay2_dir_node =
            OverlayNode::from_fs_node(&overlay2_dir.entry.node).expect("overlay2 dir");
        assert!(!has_upper(&overlay2_dir));
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_dir, PosixAclKind::Access),
            Ok(ValueOrSize::Value(access_acl.to_xattr().into()))
        );
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_dir, PosixAclKind::Default),
            Ok(ValueOrSize::Value(default_acl.to_xattr().into()))
        );
        assert!(!has_upper(&overlay2_dir), "get_xattr must not copy up overlay2 dir");
        assert!(!has_upper(&overlay1_dir), "get_xattr must not copy up overlay1 dir");

        let upper_dir = overlay2_dir_node
            .ensure_upper(current_task, &overlay2)
            .expect("ensure_upper copies up lower-only dir at depth 2");
        assert!(!has_upper(&overlay1_dir), "depth-2 dir copy-up must not copy up overlay1");
        assert_eq!(
            upper_dir
                .entry()
                .node
                .get_posix_acl(current_task, PosixAclKind::Access)
                .expect("get copied-up depth-2 dir upper access ACL")
                .as_deref(),
            Some(&access_acl)
        );
        assert_eq!(
            upper_dir
                .entry()
                .node
                .get_posix_acl(current_task, PosixAclKind::Default)
                .expect("get copied-up depth-2 dir upper default ACL")
                .as_deref(),
            Some(&default_acl)
        );
        assert_acl_eq(current_task, &overlay2_dir, PosixAclKind::Access, Some(&access_acl));
        assert_acl_eq(current_task, &overlay2_dir, PosixAclKind::Default, Some(&default_acl));
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_dir, PosixAclKind::Access),
            Ok(ValueOrSize::Value(access_acl.to_xattr().into()))
        );
        assert_eq!(
            get_acl_xattr(current_task, &overlay2_dir, PosixAclKind::Default),
            Ok(ValueOrSize::Value(default_acl.to_xattr().into()))
        );
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_mode_preserving_mutations_advance_overlay_ctime() {
    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let (lower_root, upper_root, overlay_root) =
            new_tmpfs_overlay(current_task, Credentials::root());
        lower_root
            .create_node(current_task, "file".into(), mode!(IFREG, 0o660), DeviceId::NONE)
            .expect("create lower file");
        lower_root
            .create_node(current_task, "dir".into(), mode!(IFDIR, 0o750), DeviceId::NONE)
            .expect("create lower dir");

        let overlay_file = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup overlay file");
        let overlay_dir = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
            .expect("lookup overlay dir");

        let access_v1 = make_named_user_acl(
            ACCESS_RW,
            2000,
            Access::READ,
            Access::READ,
            ACCESS_RW,
            ACCESS_NONE,
        );
        let access_v2 =
            make_named_user_acl(ACCESS_RW, 2000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);
        let default_acl =
            make_named_user_acl(ACCESS_RWX, 2000, ACCESS_RX, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);

        // Initial set_xattr copies up the nodes.
        set_acl(current_task, &overlay_file, PosixAclKind::Access, &access_v1)
            .expect("initial set access ACL");
        let upper_file = upper_root
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup upper file");
        assert_eq!(overlay_file.entry.node.info().mode, mode!(IFREG, 0o660));

        let assert_ctime_advances =
            |label: &str, overlay: &NamespaceNode, upper: &NamespaceNode, op: &dyn Fn()| {
                let sentinel = Default::default();
                overlay.entry.node.update_info(|info| info.time_status_change = sentinel);
                upper.entry.node.update_info(|info| info.time_status_change = sentinel);
                op();
                let overlay_ctime = overlay.entry.node.info().time_status_change;
                let upper_ctime = upper.entry.node.info().time_status_change;
                assert!(overlay_ctime > sentinel, "{label}: overlay ctime did not advance");
                assert_eq!(
                    overlay_ctime, upper_ctime,
                    "{label}: overlay ctime did not sync with upper"
                );
            };

        // 1. Mode-preserving access ACL update (0o660 -> 0o660).
        assert_ctime_advances("mode-preserving access update", &overlay_file, &upper_file, &|| {
            set_acl(current_task, &overlay_file, PosixAclKind::Access, &access_v2)
                .expect("update access ACL");
        });
        assert_eq!(overlay_file.entry.node.info().mode, mode!(IFREG, 0o660));

        // 2. Access ACL removal (mode remains 0o660).
        assert_ctime_advances("access remove", &overlay_file, &upper_file, &|| {
            remove_acl(current_task, &overlay_file, PosixAclKind::Access)
                .expect("remove access ACL");
        });
        assert_eq!(overlay_file.entry.node.info().mode, mode!(IFREG, 0o660));

        // 3. Default ACL set on directory (first promotes dir to upper; mode remains 0o750).
        let sentinel = Default::default();
        overlay_dir.entry.node.update_info(|info| info.time_status_change = sentinel);
        set_acl(current_task, &overlay_dir, PosixAclKind::Default, &default_acl)
            .expect("set default ACL");
        let upper_dir = upper_root
            .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
            .expect("lookup upper dir");
        assert_eq!(overlay_dir.entry.node.info().mode, mode!(IFDIR, 0o750));
        assert!(overlay_dir.entry.node.info().time_status_change > sentinel);
        assert_eq!(
            overlay_dir.entry.node.info().time_status_change,
            upper_dir.entry.node.info().time_status_change
        );

        // 4. Default ACL removal on directory (mode remains 0o750).
        assert_ctime_advances("default remove", &overlay_dir, &upper_dir, &|| {
            remove_acl(current_task, &overlay_dir, PosixAclKind::Default)
                .expect("remove default ACL");
        });
        assert_eq!(overlay_dir.entry.node.info().mode, mode!(IFDIR, 0o750));

        // 5. Future-`ctime` copy-up (`utc_now() + 60s`) and existing-upper `ahead_ctime` lag for
        // both `set_acl` and `chmod` (`OverlayNodeOps::update_attributes`): copy-up through
        // `ensure_upper` seeds `upper` from `lower`'s `future_ctime` before `DirEntry::rename`
        // publishes it so both layers advance strictly past `future_ctime` without regressing on
        // `fetch_and_refresh_info()`, and existing-upper mutations with `ahead_ctime` advance both
        // layers to the exact same `+1ns` timestamp.
        let future_ctime = zx::Instant::from_nanos(
            starnix_core::time::utc::utc_now().into_nanos().saturating_add(60_000_000_000),
        );
        let ahead_ctime = zx::Instant::from_nanos(future_ctime.into_nanos() + 1_000);
        let expected_after_ahead = zx::Instant::from_nanos(ahead_ctime.into_nanos() + 1);
        let assert_future_and_ahead_ctime =
            |label: &str,
             name: &str,
             op_copy_up: &dyn Fn(&NamespaceNode),
             op_ahead: &dyn Fn(&NamespaceNode)| {
                let lower_node = lower_root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o660), DeviceId::NONE)
                    .expect("create lower node");
                lower_node.entry.node.update_info(|info| info.time_status_change = future_ctime);
                let overlay_node = overlay_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup overlay node");
                assert!(
                    !has_upper(&overlay_node),
                    "{label}: expected lower-only node before copy-up"
                );
                assert_eq!(overlay_node.entry.node.info().time_status_change, future_ctime);

                op_copy_up(&overlay_node);
                let upper_node = upper_root
                    .lookup_child(current_task, &mut LookupContext::default(), name.into())
                    .expect("lookup upper node");
                let overlay_after_copy_up = overlay_node.entry.node.info().time_status_change;
                let upper_after_copy_up = upper_node.entry.node.info().time_status_change;
                assert!(
                    overlay_after_copy_up > future_ctime,
                    "{label}: overlay ctime after copy-up must advance past lower future_ctime"
                );
                assert!(
                    upper_after_copy_up >= overlay_after_copy_up,
                    "{label}: upper ctime after copy-up must not lag overlay"
                );
                let refreshed_after_copy_up = overlay_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("refresh after copy-up")
                    .time_status_change;
                assert!(
                    refreshed_after_copy_up >= overlay_after_copy_up,
                    "{label}: refreshed ctime must not regress after copy-up"
                );
                assert_eq!(
                    refreshed_after_copy_up, upper_after_copy_up,
                    "{label}: refreshed ctime after copy-up"
                );

                overlay_node.entry.node.update_info(|info| info.time_status_change = ahead_ctime);
                op_ahead(&overlay_node);
                assert_eq!(
                    overlay_node.entry.node.info().time_status_change,
                    expected_after_ahead,
                    "{label}: overlay ctime with ahead overlay"
                );
                assert_eq!(
                    upper_node.entry.node.info().time_status_change,
                    expected_after_ahead,
                    "{label}: upper ctime with ahead overlay"
                );
                assert_eq!(
                    overlay_node
                        .entry
                        .node
                        .fetch_and_refresh_info(current_task)
                        .expect("refresh after ahead update")
                        .time_status_change,
                    expected_after_ahead,
                    "{label}: refreshed ctime with ahead overlay"
                );
            };

        assert_future_and_ahead_ctime(
            "set_acl",
            "future_lower",
            &|node| {
                set_acl(current_task, node, PosixAclKind::Access, &access_v1)
                    .expect("copy-up set_acl with future lower ctime");
            },
            &|node| {
                set_acl(current_task, node, PosixAclKind::Access, &access_v2)
                    .expect("set_acl with overlay ctime ahead of upper");
            },
        );
        assert_future_and_ahead_ctime(
            "chmod",
            "future_lower_chmod",
            &|node| {
                node.entry
                    .node
                    .chmod(current_task, &node.mount, mode!(IFREG, 0o600))
                    .expect("copy-up chmod with future lower ctime");
            },
            &|node| {
                node.entry
                    .node
                    .chmod(current_task, &node.mount, mode!(IFREG, 0o640))
                    .expect("chmod with overlay ctime ahead of upper");
            },
        );
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_fetch_and_refresh_info_does_not_regress_behind_upper() {
    struct HookFs;
    impl FileSystemOps for HookFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(statfs::default())
        }
        fn name(&self) -> &'static FsStr {
            "hook_fs".into()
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

    type FetchHook = Box<dyn FnOnce(&CurrentTask) + Send>;

    struct HookNode {
        inner: MemoryRegularNode,
        on_before_read: Mutex<Option<FetchHook>>,
        on_read_held: Mutex<Option<mpsc::Sender<()>>>,
    }
    impl HookNode {
        fn new(kernel: &Kernel) -> Self {
            Self {
                inner: MemoryRegularNode::new(kernel).expect("MemoryRegularNode::new"),
                on_before_read: Mutex::new(None),
                on_read_held: Mutex::new(None),
            }
        }
    }
    impl FsNodeOps for HookNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            node: &FsNode,
            current_task: &CurrentTask,
            flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            self.inner.create_file_ops(node, current_task, flags)
        }

        fn fetch_and_refresh_info<'a>(
            &self,
            _node: &FsNode,
            current_task: &CurrentTask,
            info: &'a DynamicLockDepRwLock<FsNodeInfo>,
            _flags: StatxFlags,
        ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
            let hook = self.on_before_read.lock().take();
            if let Some(hook) = hook {
                hook(current_task);
            }
            let guard = info.read();
            let tx = self.on_read_held.lock().take();
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
            Ok(guard)
        }
    }

    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let kernel = current_task.kernel();
        let acl =
            make_named_user_acl(ACCESS_RW, 2000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);
        let old_ctime = zx::Instant::from_nanos(1_000);

        // Case 1: Concurrent copy-up (`lower` -> `upper`) during `fetch_and_refresh_info`
        // causes `OverlayNodeOps::fetch_and_refresh_info` to retry against `upper` instead of
        // overwriting `overlay.info` with the stale pre-copy-up `lower` snapshot.
        let lower_fs =
            FileSystem::new(kernel, CacheMode::Permanent, HookFs, FileSystemOptions::default())
                .expect("create hook lower fs");
        let mut lower_info = FsNodeInfo::new(mode!(IFREG, 0o600), FsCred::root());
        lower_info.time_status_change = old_ctime;
        let lower_file =
            lower_fs.create_node_and_allocate_node_id(HookNode::new(kernel), lower_info);
        let lower_dir = SimpleDirectory::new();
        lower_dir.edit(&lower_fs, |dir| {
            dir.node("file".into(), lower_file.clone());
        });
        lower_fs.create_root(lower_fs.allocate_ino(), lower_dir);

        let (_lower_root, upper_root, _work_root, overlay_root) =
            new_custom_overlay(current_task, lower_fs, TmpFs::new_fs(kernel), Credentials::root());
        let overlay_file = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup lower-backed overlay file");
        assert!(!has_upper(&overlay_file));

        let overlay_for_hook = overlay_file.clone();
        let acl_for_hook = acl.clone();
        *lower_file.downcast_ops::<HookNode>().expect("HookNode").on_before_read.lock() =
            Some(Box::new(move |task| {
                set_acl(task, &overlay_for_hook, PosixAclKind::Access, &acl_for_hook)
                    .expect("concurrent copy-up set_acl");
            }));

        let refreshed = overlay_file
            .entry
            .node
            .fetch_and_refresh_info(current_task)
            .expect("fetch_and_refresh_info across concurrent copy-up");
        let upper_file = upper_root
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup copied-up upper file");
        let expected_ctime = upper_file.entry.node.info().time_status_change;
        assert_eq!(refreshed.mode, mode!(IFREG, 0o660));
        assert_eq!(refreshed.time_status_change, expected_ctime);
        assert!(expected_ctime > old_ctime);
        drop(refreshed);
        assert_eq!(overlay_file.entry.node.info().mode, mode!(IFREG, 0o660));
        assert_eq!(overlay_file.entry.node.info().time_status_change, expected_ctime);

        // Case 2: Already on `upper`, a concurrent update to `upper` and `overlay.info` after
        // `upper.fetch_and_refresh_info_with_flags` drops `upper`'s read guard and before
        // `overlay.info.write()` is acquired must not be overwritten with the stale snapshot.
        let upper_fs =
            FileSystem::new(kernel, CacheMode::Uncached, HookFs, FileSystemOptions::default())
                .expect("create hook upper fs");
        let mut upper_info = FsNodeInfo::new(mode!(IFREG, 0o600), FsCred::root());
        upper_info.time_status_change = old_ctime;
        let upper_node =
            upper_fs.create_node_and_allocate_node_id(HookNode::new(kernel), upper_info);
        let upper_root_dir = SimpleDirectory::new();
        upper_root_dir.edit(&upper_fs, |dir| {
            dir.node("file".into(), upper_node.clone());
        });
        upper_fs.create_root(upper_fs.allocate_ino(), upper_root_dir);

        let lower_root2 = Namespace::new(TmpFs::new_fs(kernel)).root();
        let upper_active =
            ActiveEntry { entry: upper_fs.root().clone(), mount: MountInfo::detached() };
        let overlay2_fs = OverlayStack::build_fs(
            kernel,
            ActiveEntry { entry: lower_root2.entry, mount: lower_root2.mount.to_passive() },
            upper_active.clone(),
            || Ok(upper_active),
            Credentials::root(),
            FileSystemOptions::default(),
        )
        .expect("build_fs");
        let overlay_upper_file = Namespace::new(overlay2_fs)
            .root()
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup upper-backed overlay file");
        assert!(has_upper(&overlay_upper_file));

        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        *upper_node.downcast_ops::<HookNode>().expect("HookNode").on_read_held.lock() =
            Some(entered_tx);

        let overlay_for_thread = overlay_upper_file.clone();
        let (refresh_done, req) = SpawnRequestBuilder::new()
            .with_sync_closure(move |task: &CurrentTask| {
                start_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("wait for overlay info write lock");
                let info = overlay_for_thread
                    .entry
                    .node
                    .fetch_and_refresh_info(task)
                    .expect("concurrent fetch_and_refresh_info on upper");
                (info.mode, info.time_status_change)
            })
            .build_with_sync_result();
        kernel.kthreads.spawner().spawn_from_request(req);

        let updated_ctime = zx::Instant::from_nanos(2_000_000_000);
        overlay_upper_file.entry.node.update_info(|overlay_info| {
            start_tx.send(()).expect("signal reader thread");
            entered_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("wait for upper fetch_and_refresh_info to hold read guard");
            // Blocks until the reader drops `upper`'s read guard from
            // `fetch_and_refresh_info_with_flags`, then updates `upper` and `overlay` while the
            // reader is waiting on `overlay`'s `info.write()`.
            upper_node.update_info(|u| {
                u.mode = mode!(IFREG, 0o660);
                u.time_status_change = updated_ctime;
            });
            overlay_info.mode = mode!(IFREG, 0o660);
            overlay_info.time_status_change = updated_ctime;
        });

        let (refreshed_mode, refreshed_ctime) = refresh_done().expect("join reader thread");
        assert_eq!(refreshed_mode, mode!(IFREG, 0o660));
        assert_eq!(refreshed_ctime, updated_ctime);
        assert_eq!(overlay_upper_file.entry.node.info().mode, mode!(IFREG, 0o660));
        assert_eq!(overlay_upper_file.entry.node.info().time_status_change, updated_ctime);
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_non_acl_upper_and_lower() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let acl =
            make_named_user_acl(ACCESS_RW, 1000, ACCESS_RW, ACCESS_NONE, ACCESS_RW, ACCESS_NONE);
        let dir_default_acl =
            make_named_user_acl(ACCESS_RWX, 1000, ACCESS_RWX, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);

        // Part 1: Non-ACL upper (`ramfs`) over ACL-capable lower (`TmpFs`).
        let (lower_root, upper_root, work_root, overlay_root) = new_custom_overlay(
            current_task,
            TmpFs::new_fs(kernel),
            new_no_acl_ramfs(kernel),
            Credentials::root(),
        );
        lower_root
            .create_node(current_task, "plain".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create lower plain");
        let lower_with_acl = lower_root
            .create_node(current_task, "with_acl".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower with_acl");
        set_acl(current_task, &lower_with_acl, PosixAclKind::Access, &acl)
            .expect("set lower access ACL");
        let lower_dir = lower_root
            .create_node(
                current_task,
                "dir_with_default".into(),
                mode!(IFDIR, 0o755),
                DeviceId::NONE,
            )
            .expect("create lower dir");
        set_acl(current_task, &lower_dir, PosixAclKind::Default, &dir_default_acl)
            .expect("set lower default ACL");

        // Reading and enforcing lower ACLs works even when upper does not support POSIX ACLs.
        let overlay_with_acl = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "with_acl".into())
            .expect("lookup with_acl");
        assert_acl_eq(current_task, &overlay_with_acl, PosixAclKind::Access, Some(&acl));
        assert_eq!(
            overlay_with_acl.entry.node.list_xattrs(current_task, usize::MAX).expect("list_xattrs"),
            ValueOrSize::Value(vec![PosixAclKind::Access.xattr_name().to_owned()])
        );
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        overlay_with_acl
            .entry
            .node
            .check_access(
                current_task,
                &overlay_with_acl.mount,
                PermissionFlags::READ,
                CheckAccessReason::Access,
                overlay_with_acl.entry.as_ref(),
            )
            .expect("uid 1000 allowed to read lower ACL file");
        current_task.set_creds(Credentials::clone(&Credentials::root()));

        // Setting or removing POSIX ACLs fails with `ENOTSUP` BEFORE triggering copy-up.
        let overlay_plain = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "plain".into())
            .expect("lookup plain");
        assert_eq!(
            set_acl(current_task, &overlay_plain, PosixAclKind::Access, &acl),
            error!(ENOTSUP)
        );
        assert_eq!(
            remove_acl(current_task, &overlay_with_acl, PosixAclKind::Access),
            error!(ENOTSUP)
        );
        assert_eq!(
            upper_root.lookup_child(current_task, &mut LookupContext::default(), "plain".into()),
            error!(ENOENT)
        );
        assert_eq!(
            upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "with_acl".into(),),
            error!(ENOENT)
        );

        // Copy-up of a lower file WITHOUT an ACL onto a non-ACL upper succeeds.
        let _ = overlay_plain
            .open(current_task, OpenFlags::RDWR)
            .expect("copy-up of non-ACL lower file onto non-ACL upper succeeds");
        assert!(
            upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "plain".into())
                .is_ok()
        );

        // Copy-up of a lower file WITH an ACL onto a non-ACL upper fails with `ENOTSUP` and
        // cleans up staged work entries.
        assert_eq!(
            overlay_with_acl.open(current_task, OpenFlags::RDWR).err(),
            Some(errno!(ENOTSUP))
        );
        assert_eq!(
            upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "with_acl".into(),),
            error!(ENOENT)
        );
        let work_entries =
            ActiveEntry { entry: work_root.entry.clone(), mount: work_root.mount.to_passive() }
                .read_dir_entries(current_task)
                .expect("read work dir");
        assert!(work_entries.is_empty(), "work dir must be empty after failed copy-up");

        // Copy-up of a lower directory WITH a default ACL onto a non-ACL upper also fails with
        // `ENOTSUP`.
        let overlay_dir = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "dir_with_default".into())
            .expect("lookup dir_with_default");
        assert_eq!(
            overlay_dir
                .create_node(current_task, "child".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .err(),
            Some(errno!(ENOTSUP))
        );
        assert_eq!(
            upper_root.lookup_child(
                current_task,
                &mut LookupContext::default(),
                "dir_with_default".into(),
            ),
            error!(ENOENT)
        );

        // Copy-up of a lower symlink (`IFLNK`) onto a non-ACL upper succeeds without `ENOTSUP`,
        // exercising the `mode.is_lnk()` bypass in `prepare_copy_up_posix_acls`.
        lower_root
            .create_symlink(current_task, "lower_link".into(), "target".into())
            .expect("create lower symlink");
        let overlay_link = overlay_root
            .lookup_child(
                current_task,
                &mut LookupContext::new(SymlinkMode::NoFollow),
                "lower_link".into(),
            )
            .expect("lookup lower_link");
        assert!(!has_upper(&overlay_link));
        overlay_link
            .entry
            .node
            .chown(current_task, &overlay_link.mount, Some(1000), None)
            .expect("copy-up symlink onto non-ACL upper succeeds");
        assert!(has_upper(&overlay_link));
        assert!(matches!(
            overlay_link.entry.node.readlink(current_task),
            Ok(SymlinkTarget::Path(target)) if target == "target"
        ));
        assert!(
            upper_root
                .lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    "lower_link".into(),
                )
                .is_ok()
        );

        // Copy-up of a lower special file (`IFIFO`) with an access ACL onto a non-ACL upper
        // fails with `ENOTSUP` and leaves `upper` and `work` clean.
        let lower_fifo = lower_root
            .create_node(current_task, "fifo_with_acl".into(), mode!(IFIFO, 0o600), DeviceId::NONE)
            .expect("create lower fifo_with_acl");
        set_acl(current_task, &lower_fifo, PosixAclKind::Access, &acl)
            .expect("set lower fifo access ACL");
        let overlay_fifo = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "fifo_with_acl".into())
            .expect("lookup fifo_with_acl");
        assert_acl_eq(current_task, &overlay_fifo, PosixAclKind::Access, Some(&acl));
        assert_eq!(
            overlay_fifo.entry.node.chown(current_task, &overlay_fifo.mount, Some(1000), None),
            error!(ENOTSUP)
        );
        assert!(!has_upper(&overlay_fifo));
        assert_eq!(
            upper_root.lookup_child(
                current_task,
                &mut LookupContext::default(),
                "fifo_with_acl".into(),
            ),
            error!(ENOENT)
        );
        let work_entries =
            ActiveEntry { entry: work_root.entry.clone(), mount: work_root.mount.to_passive() }
                .read_dir_entries(current_task)
                .expect("read work dir");
        assert!(work_entries.is_empty(), "work dir must be empty after failed fifo copy-up");

        // Part 2: ACL-capable upper (`TmpFs`) over non-ACL lower (`ramfs`).
        let (lower_root2, upper_root2, _work_root2, overlay_root2) = new_custom_overlay(
            current_task,
            new_no_acl_ramfs(kernel),
            TmpFs::new_fs(kernel),
            Credentials::root(),
        );
        lower_root2
            .create_node(current_task, "file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create non-ACL lower file");
        let overlay_file2 = overlay_root2
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup overlay_file2");
        assert_acl_eq(current_task, &overlay_file2, PosixAclKind::Access, None);
        assert_eq!(
            get_acl_xattr(current_task, &overlay_file2, PosixAclKind::Access),
            error!(ENODATA)
        );

        // Setting an ACL promotes to upper (`TmpFs`), persists the ACL, and updates mode.
        set_acl(current_task, &overlay_file2, PosixAclKind::Access, &acl)
            .expect("set ACL on non-ACL lower promotes to ACL upper");
        assert_eq!(overlay_file2.entry.node.info().mode, mode!(IFREG, 0o660));
        let upper_file2 = upper_root2
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup upper_file2");
        assert_eq!(upper_file2.entry.node.info().mode, mode!(IFREG, 0o660));
        assert_acl_eq(current_task, &overlay_file2, PosixAclKind::Access, Some(&acl));

        // Part 3: Neither lower nor upper supports POSIX ACLs (`ramfs` on both layers).
        // `OverlayFs::supports_posix_acl()` must return `false`, so POSIX ACL xattr syscalls fail
        // with `ENOTSUP` without copying up.
        let (lower_root3, upper_root3, _work_root3, overlay_root3) = new_custom_overlay(
            current_task,
            new_no_acl_ramfs(kernel),
            new_no_acl_ramfs(kernel),
            Credentials::root(),
        );
        assert!(!overlay_root3.entry.node.fs().supports_posix_acl());
        lower_root3
            .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create non-ACL file");
        lower_root3
            .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("create non-ACL dir");
        for name in ["file", "dir"] {
            let overlay_entry = overlay_root3
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lookup non-ACL overlay entry");
            for kind in [PosixAclKind::Access, PosixAclKind::Default] {
                assert_eq!(
                    get_acl_xattr(current_task, &overlay_entry, kind),
                    error!(ENOTSUP),
                    "{name} getxattr({kind:?})"
                );
                assert_eq!(
                    set_acl(current_task, &overlay_entry, kind, &acl),
                    error!(ENOTSUP),
                    "{name} setxattr({kind:?})"
                );
                assert_eq!(
                    remove_acl(current_task, &overlay_entry, kind),
                    error!(ENOTSUP),
                    "{name} removexattr({kind:?})"
                );
            }
            assert_eq!(
                upper_root3.lookup_child(current_task, &mut LookupContext::default(), name.into()),
                error!(ENOENT),
                "{name} must not copy up on ENOTSUP"
            );
        }
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_sgid_clearing_checks_caller_and_mounter_creds() {
    spawn_kernel_and_run(async move |current_task| {
        let acl = make_named_user_acl(
            ACCESS_RW,
            3000,
            Access::READ,
            Access::READ,
            Access::READ,
            ACCESS_NONE,
        );

        let mut mounter_no_fsetid = Credentials::clone(&Credentials::root());
        mounter_no_fsetid.cap_effective.remove(CAP_FSETID);
        let mounter_no_fsetid = Arc::new(mounter_no_fsetid);

        let mut mounter_no_fsetid_in_group = Credentials::clone(&Credentials::root());
        mounter_no_fsetid_in_group.cap_effective.remove(CAP_FSETID);
        mounter_no_fsetid_in_group.groups.push(2000);
        let mounter_no_fsetid_in_group = Arc::new(mounter_no_fsetid_in_group);

        let cases = [
            (
                "caller_not_in_group_clears_sgid",
                Credentials::root(),
                Credentials::with_ids(1000, 1000),
                mode!(IFREG, 0o640),
            ),
            (
                "mounter_no_fsetid_not_in_group_clears_sgid",
                mounter_no_fsetid,
                Credentials::with_ids(1000, 2000),
                mode!(IFREG, 0o640),
            ),
            (
                "caller_in_group_and_mounter_fsetid_keeps_sgid",
                Credentials::root(),
                Credentials::with_ids(1000, 2000),
                mode!(IFREG, 0o2640),
            ),
            (
                "caller_in_group_and_mounter_in_group_no_fsetid_keeps_sgid",
                mounter_no_fsetid_in_group,
                Credentials::with_ids(1000, 2000),
                mode!(IFREG, 0o2640),
            ),
        ];

        for (name, mounter_creds, caller_creds, expected_mode) in cases {
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            let (lower_root, upper_root, overlay_root) =
                new_tmpfs_overlay(current_task, mounter_creds);
            let lower_file = lower_root
                .create_node(current_task, name.into(), mode!(IFREG, 0o2640), DeviceId::NONE)
                .expect("create lower file");
            lower_file
                .entry
                .node
                .update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                    info.uid = 1000;
                    info.gid = 2000;
                    info.mode = mode!(IFREG, 0o2640);
                    Ok(())
                })
                .expect("set lower uid/gid/mode");

            current_task.set_creds(caller_creds);
            let overlay_file = overlay_root
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lookup overlay file");
            set_acl(current_task, &overlay_file, PosixAclKind::Access, &acl)
                .expect("owner sets ACL");
            let upper_file = upper_root
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lookup upper file");
            assert_eq!(overlay_file.entry.node.info().mode, expected_mode, "{name} overlay");
            assert_eq!(upper_file.entry.node.info().mode, expected_mode, "{name} upper");
        }
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_mounter_ro_upper_and_fowner_checks() {
    spawn_kernel_and_run(async move |current_task| {
        let acl = make_named_user_acl(
            ACCESS_RW,
            3000,
            Access::READ,
            Access::READ,
            ACCESS_RW,
            ACCESS_NONE,
        );
        let updated_acl =
            make_named_user_acl(ACCESS_RW, 3000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);

        // Part 1: Read-only upper mount returns `EROFS` before copy-up on writes, lower ACL
        // removals (matching Linux 6.6.30 `ovl_set_or_remove_acl`, which checks `ovl_want_write`
        // before checking for absent lower ACLs), and updates/removals on upper nodes (with or
        // without ACLs).
        let (lower_root, upper_root, overlay_root) =
            new_tmpfs_overlay(current_task, Credentials::root());
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let header_only = starnix_uapi::POSIX_ACL_XATTR_VERSION.to_le_bytes();
        lower_root
            .create_node(current_task, "lower_only".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower_only");
        let lower_with_acl = lower_root
            .create_node(current_task, "lower_with_acl".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower_with_acl");
        set_acl(current_task, &lower_with_acl, PosixAclKind::Access, &acl)
            .expect("set ACL on lower_with_acl");
        lower_root
            .create_node(current_task, "copied_up".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create copied_up");
        upper_root
            .create_node(current_task, "upper_no_acl".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create upper_no_acl");

        let overlay_copied = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "copied_up".into())
            .expect("lookup copied_up");
        set_acl(current_task, &overlay_copied, PosixAclKind::Access, &acl)
            .expect("copy up and set ACL while upper is RW");

        // Remount upper/work read-only while the overlay mount remains read-write.
        upper_root
            .mount
            .as_ref()
            .expect("upper mount")
            .update_flags(MountpointFlags::RDONLY)
            .expect("remount upper mount read-only");

        let overlay_lower = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_only".into())
            .expect("lookup lower_only");
        assert_eq!(
            set_acl(current_task, &overlay_lower, PosixAclKind::Access, &acl),
            error!(EROFS)
        );
        assert_eq!(remove_acl(current_task, &overlay_lower, PosixAclKind::Access), error!(EROFS));
        assert_eq!(
            set_raw_acl_xattr(current_task, &overlay_lower, PosixAclKind::Access, b""),
            error!(EROFS)
        );
        assert_eq!(
            set_raw_acl_xattr(current_task, &overlay_lower, PosixAclKind::Access, &header_only),
            error!(EROFS)
        );
        assert_eq!(
            upper_root.lookup_child(
                current_task,
                &mut LookupContext::default(),
                "lower_only".into(),
            ),
            error!(ENOENT),
            "read-only upper mount must fail before copy-up"
        );

        let overlay_lower_with_acl = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_with_acl".into())
            .expect("lookup lower_with_acl");
        assert_eq!(
            remove_acl(current_task, &overlay_lower_with_acl, PosixAclKind::Access),
            error!(EROFS)
        );
        assert_eq!(
            upper_root.lookup_child(
                current_task,
                &mut LookupContext::default(),
                "lower_with_acl".into(),
            ),
            error!(ENOENT),
            "removing present lower ACL on RO upper must fail with EROFS without copy-up"
        );
        assert_acl_eq(current_task, &overlay_lower_with_acl, PosixAclKind::Access, Some(&acl));

        let overlay_upper_no_acl = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "upper_no_acl".into())
            .expect("lookup upper_no_acl");
        assert_eq!(
            remove_acl(current_task, &overlay_upper_no_acl, PosixAclKind::Access),
            error!(EROFS)
        );
        assert_eq!(
            set_raw_acl_xattr(current_task, &overlay_upper_no_acl, PosixAclKind::Access, b""),
            error!(EROFS)
        );
        assert_eq!(
            set_raw_acl_xattr(
                current_task,
                &overlay_upper_no_acl,
                PosixAclKind::Access,
                &header_only,
            ),
            error!(EROFS)
        );

        assert_eq!(
            set_acl(current_task, &overlay_copied, PosixAclKind::Access, &updated_acl),
            error!(EROFS)
        );
        assert_eq!(remove_acl(current_task, &overlay_copied, PosixAclKind::Access), error!(EROFS));
        assert_acl_eq(current_task, &overlay_copied, PosixAclKind::Access, Some(&acl));

        // Part 1b: Read-only non-ACL upper mount returns `EROFS` ahead of `ENOTSUP` on both ACL
        // writes and writable opens of ACL-bearing lower files (exercising `ensure_upper()`'s
        // `try_add_writer()` guard ahead of `prepare_copy_up_posix_acls`).
        let (no_acl_lower, no_acl_upper, _no_acl_work, no_acl_overlay) = new_custom_overlay(
            current_task,
            TmpFs::new_fs(current_task.kernel()),
            new_no_acl_ramfs(current_task.kernel()),
            Credentials::root(),
        );
        let lower_ro_no_acl = no_acl_lower
            .create_node(current_task, "ro_no_acl".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create ro_no_acl");
        set_acl(current_task, &lower_ro_no_acl, PosixAclKind::Access, &acl)
            .expect("set ACL on ro_no_acl");
        no_acl_upper
            .mount
            .as_ref()
            .expect("no_acl upper mount")
            .update_flags(MountpointFlags::RDONLY)
            .expect("remount no_acl upper mount read-only");
        let overlay_ro_no_acl = no_acl_overlay
            .lookup_child(current_task, &mut LookupContext::default(), "ro_no_acl".into())
            .expect("lookup ro_no_acl");
        assert_eq!(
            set_acl(current_task, &overlay_ro_no_acl, PosixAclKind::Access, &acl),
            error!(EROFS)
        );
        assert_eq!(
            overlay_ro_no_acl.open(current_task, OpenFlags::RDWR).err(),
            Some(errno!(EROFS))
        );

        // Part 2: Match Linux `ovl_set_or_remove_acl`: a mounter lacking ownership and
        // `CAP_FOWNER` still returns `ENODATA` without copy-up when removing an absent ACL on a
        // lower-only node, promotes lower-only nodes (preserving owner, mode, and lower ACL) on
        // `set_acl` or present-ACL `remove_acl` before rejecting with `EPERM`, and rejects
        // mutations on already-copied-up nodes with `EPERM`.
        let mut mounter_no_fowner = Credentials::clone(&Credentials::root());
        mounter_no_fowner.cap_effective.remove(CAP_FOWNER);
        let (lower_root2, upper_root2, overlay_root2) =
            new_tmpfs_overlay(current_task, Arc::new(mounter_no_fowner));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let create_owned_file =
            |root: &NamespaceNode, name: &str, initial_acl: Option<&PosixAcl>| {
                let file = root
                    .create_node(current_task, name.into(), mode!(IFREG, 0o600), DeviceId::NONE)
                    .unwrap_or_else(|e| panic!("create {name}: {e:?}"));
                if let Some(initial_acl) = initial_acl {
                    set_acl(current_task, &file, PosixAclKind::Access, initial_acl)
                        .unwrap_or_else(|e| panic!("set ACL on {name}: {e:?}"));
                }
                file.entry
                    .node
                    .update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                        info.uid = 1000;
                        info.gid = 1000;
                        Ok(())
                    })
                    .unwrap_or_else(|e| panic!("chown {name}: {e:?}"));
            };
        create_owned_file(&lower_root2, "owned_lower_no_acl", None);
        create_owned_file(&lower_root2, "owned_lower", Some(&acl));
        create_owned_file(&lower_root2, "owned_lower_remove", Some(&acl));
        create_owned_file(&upper_root2, "owned_upper", Some(&acl));

        // Removing an absent ACL on a lower-only node returns `ENODATA` without promoting to
        // upper even when the mounter lacks `CAP_FOWNER`. Once promoted via `set_acl`, removing
        // the still-absent ACL on the upper-backed node returns `EPERM` instead of `ENODATA`.
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        let overlay_owned_lower_no_acl = overlay_root2
            .lookup_child(current_task, &mut LookupContext::default(), "owned_lower_no_acl".into())
            .expect("lookup owned_lower_no_acl");
        assert!(!has_upper(&overlay_owned_lower_no_acl));
        assert_eq!(
            remove_acl(current_task, &overlay_owned_lower_no_acl, PosixAclKind::Access),
            error!(ENODATA)
        );
        assert!(!has_upper(&overlay_owned_lower_no_acl));
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_eq!(
            upper_root2.lookup_child(
                current_task,
                &mut LookupContext::default(),
                "owned_lower_no_acl".into(),
            ),
            error!(ENOENT),
            "removing absent lower ACL must return ENODATA without copy-up"
        );
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        assert_eq!(
            set_acl(current_task, &overlay_owned_lower_no_acl, PosixAclKind::Access, &updated_acl),
            error!(EPERM)
        );
        assert!(has_upper(&overlay_owned_lower_no_acl));
        assert_eq!(
            remove_acl(current_task, &overlay_owned_lower_no_acl, PosixAclKind::Access),
            error!(EPERM)
        );
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let copied_upper_no_acl = upper_root2
            .lookup_child(current_task, &mut LookupContext::default(), "owned_lower_no_acl".into())
            .expect("lower-only file without ACL should be promoted to upper before mounter EPERM");
        let info = copied_upper_no_acl.entry.node.info();
        assert_eq!(info.uid, 1000);
        assert_eq!(info.gid, 1000);
        assert_eq!(info.mode, mode!(IFREG, 0o600));
        drop(info);
        assert_acl_eq(current_task, &copied_upper_no_acl, PosixAclKind::Access, None);
        assert_acl_eq(current_task, &overlay_owned_lower_no_acl, PosixAclKind::Access, None);

        // Caller is file owner (uid 1000), so outer ownership checks pass, while mounter
        // (uid 0 without `CAP_FOWNER`) copies up lower-only nodes (preserving lower ACL, owner,
        // and mode) before rejecting `set_acl` and present-ACL `remove_acl` with `EPERM`.
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        let overlay_owned_lower = overlay_root2
            .lookup_child(current_task, &mut LookupContext::default(), "owned_lower".into())
            .expect("lookup owned_lower");
        assert!(!has_upper(&overlay_owned_lower));
        assert_eq!(
            set_acl(current_task, &overlay_owned_lower, PosixAclKind::Access, &updated_acl),
            error!(EPERM)
        );
        assert!(has_upper(&overlay_owned_lower));
        assert_eq!(
            remove_acl(current_task, &overlay_owned_lower, PosixAclKind::Access),
            error!(EPERM)
        );
        let overlay_owned_lower_remove = overlay_root2
            .lookup_child(current_task, &mut LookupContext::default(), "owned_lower_remove".into())
            .expect("lookup owned_lower_remove");
        assert!(!has_upper(&overlay_owned_lower_remove));
        assert_eq!(
            remove_acl(current_task, &overlay_owned_lower_remove, PosixAclKind::Access),
            error!(EPERM)
        );
        assert!(has_upper(&overlay_owned_lower_remove));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        for name in ["owned_lower", "owned_lower_remove"] {
            let copied_upper = upper_root2
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lower-only file should be promoted to upper before mounter EPERM");
            let info = copied_upper.entry.node.info();
            assert_eq!(info.uid, 1000);
            assert_eq!(info.gid, 1000);
            assert_eq!(info.mode, mode!(IFREG, 0o660));
            drop(info);
            assert_acl_eq(current_task, &copied_upper, PosixAclKind::Access, Some(&acl));
        }
        assert_acl_eq(current_task, &overlay_owned_lower, PosixAclKind::Access, Some(&acl));
        assert_acl_eq(current_task, &overlay_owned_lower_remove, PosixAclKind::Access, Some(&acl));

        current_task.set_creds(Credentials::with_ids(1000, 1000));
        let overlay_owned_upper = overlay_root2
            .lookup_child(current_task, &mut LookupContext::default(), "owned_upper".into())
            .expect("lookup owned_upper");
        assert_eq!(
            set_acl(current_task, &overlay_owned_upper, PosixAclKind::Access, &updated_acl),
            error!(EPERM)
        );
        assert_eq!(
            remove_acl(current_task, &overlay_owned_upper, PosixAclKind::Access),
            error!(EPERM)
        );
        assert_acl_eq(current_task, &overlay_owned_upper, PosixAclKind::Access, Some(&acl));
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_fifo_copy_up_preserves_access_acl() {
    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let (lower_root, upper_root, overlay_root) =
            new_tmpfs_overlay(current_task, Credentials::root());
        let acl =
            make_named_user_acl(ACCESS_RW, 1000, ACCESS_RW, ACCESS_NONE, ACCESS_RW, ACCESS_NONE);

        let lower_fifo = lower_root
            .create_node(current_task, "lower_fifo".into(), mode!(IFIFO, 0o600), DeviceId::NONE)
            .expect("create lower_fifo");
        set_acl(current_task, &lower_fifo, PosixAclKind::Access, &acl)
            .expect("set lower_fifo access ACL");

        let overlay_fifo = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_fifo".into())
            .expect("lookup overlay_fifo");
        assert!(!has_upper(&overlay_fifo));
        assert_acl_eq(current_task, &overlay_fifo, PosixAclKind::Access, Some(&acl));

        // Copy up the FIFO via `chown` onto an ACL-capable upper and verify its access ACL and
        // mode are preserved on both `overlay` and `upper`.
        overlay_fifo
            .entry
            .node
            .chown(current_task, &overlay_fifo.mount, Some(1000), None)
            .expect("copy up FIFO onto ACL-capable upper");
        assert!(has_upper(&overlay_fifo));
        let upper_fifo = upper_root
            .lookup_child(current_task, &mut LookupContext::default(), "lower_fifo".into())
            .expect("lookup upper_fifo");
        assert_eq!(upper_fifo.entry.node.info().mode, mode!(IFIFO, 0o660));
        assert_eq!(overlay_fifo.entry.node.info().mode, mode!(IFIFO, 0o660));
        assert_acl_eq(current_task, &overlay_fifo, PosixAclKind::Access, Some(&acl));
        assert_acl_eq(current_task, &upper_fifo, PosixAclKind::Access, Some(&acl));
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_noacl_upper_fails_before_copy_file_content() {
    struct TrackingAclLowerFs;
    impl FileSystemOps for TrackingAclLowerFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(statfs::default())
        }
        fn name(&self) -> &'static FsStr {
            "tracking_acl_lower".into()
        }
        fn supports_posix_acl(&self) -> bool {
            true
        }
    }

    struct TrackingAclLowerNode {
        inner: MemoryRegularNode,
        acl: Option<Arc<PosixAcl>>,
        open_count: Arc<AtomicUsize>,
    }
    impl FsNodeOps for TrackingAclLowerNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            node: &FsNode,
            current_task: &CurrentTask,
            flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            self.open_count.fetch_add(1, Ordering::SeqCst);
            self.inner.create_file_ops(node, current_task, flags)
        }

        fn get_posix_acl(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            kind: PosixAclKind,
        ) -> Result<Option<Arc<PosixAcl>>, Errno> {
            match kind {
                PosixAclKind::Access => Ok(self.acl.clone()),
                PosixAclKind::Default => Ok(None),
            }
        }
    }

    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let kernel = current_task.kernel();
        let acl = Arc::new(make_named_user_acl(
            ACCESS_RW,
            1000,
            ACCESS_RW,
            ACCESS_NONE,
            ACCESS_RW,
            ACCESS_NONE,
        ));
        let lower_fs = FileSystem::new(
            kernel,
            CacheMode::Permanent,
            TrackingAclLowerFs,
            FileSystemOptions::default(),
        )
        .expect("create tracking lower fs");

        let with_acl_opens = Arc::new(AtomicUsize::new(0));
        let with_acl_node = lower_fs.create_node_and_allocate_node_id(
            TrackingAclLowerNode {
                inner: MemoryRegularNode::new(kernel).expect("MemoryRegularNode::new"),
                acl: Some(acl),
                open_count: with_acl_opens.clone(),
            },
            FsNodeInfo::new(mode!(IFREG, 0o660), FsCred::root()),
        );
        let plain_opens = Arc::new(AtomicUsize::new(0));
        let plain_node = lower_fs.create_node_and_allocate_node_id(
            TrackingAclLowerNode {
                inner: MemoryRegularNode::new(kernel).expect("MemoryRegularNode::new"),
                acl: None,
                open_count: plain_opens.clone(),
            },
            FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
        );
        let lower_dir = SimpleDirectory::new();
        lower_dir.edit(&lower_fs, |dir| {
            dir.node("with_acl".into(), with_acl_node);
            dir.node("plain".into(), plain_node);
        });
        lower_fs.create_root(lower_fs.allocate_ino(), lower_dir);

        let (_lower_root, upper_root, work_root, overlay_root) = new_custom_overlay(
            current_task,
            lower_fs,
            new_no_acl_ramfs(kernel),
            Credentials::root(),
        );

        let overlay_with_acl = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "with_acl".into())
            .expect("lookup with_acl");
        assert_eq!(
            overlay_with_acl.open(current_task, OpenFlags::RDWR).err(),
            Some(errno!(ENOTSUP))
        );
        assert_eq!(
            with_acl_opens.load(Ordering::SeqCst),
            0,
            "copy-up onto noacl upper must fail ENOTSUP before opening lower for copy_file_content"
        );
        assert!(!has_upper(&overlay_with_acl));
        assert_eq!(
            upper_root
                .lookup_child(current_task, &mut LookupContext::default(), "with_acl".into(),),
            error!(ENOENT)
        );
        let work_entries =
            ActiveEntry { entry: work_root.entry.clone(), mount: work_root.mount.to_passive() }
                .read_dir_entries(current_task)
                .expect("read work dir");
        assert!(work_entries.is_empty());

        // Control: a lower file without an ACL still opens lower to copy file content.
        let overlay_plain = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "plain".into())
            .expect("lookup plain");
        let _ = overlay_plain
            .open(current_task, OpenFlags::RDWR)
            .expect("plain file copies up onto noacl upper");
        assert_eq!(plain_opens.load(Ordering::SeqCst), 1);
        assert!(has_upper(&overlay_plain));
    })
    .await;
}

#[::fuchsia::test]
async fn test_overlay_build_fs_rejects_non_normal_upper_fs() {
    struct FuseLockDepFs;
    impl FileSystemOps for FuseLockDepFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(statfs::default())
        }
        fn name(&self) -> &'static FsStr {
            "fuse_lockdep_fs".into()
        }
        fn fs_lockdep_type(&self) -> FsLockDepType {
            FsLockDepType::Fuse
        }
    }

    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let lower_fs = TmpFs::new_fs(kernel);
        let lower = ActiveEntry { entry: lower_fs.root().clone(), mount: MountInfo::detached() };

        // Reject `FsLockDepType::Fuse` upper filesystem.
        let fuse_upper_fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            FuseLockDepFs,
            FileSystemOptions::default(),
        )
        .expect("create fuse lockdep fs");
        fuse_upper_fs.create_root(fuse_upper_fs.allocate_ino(), SimpleDirectory::new());
        let fuse_upper =
            ActiveEntry { entry: fuse_upper_fs.root().clone(), mount: MountInfo::detached() };
        assert_eq!(
            OverlayStack::build_fs(
                kernel,
                lower.clone(),
                fuse_upper.clone(),
                || Ok(fuse_upper),
                Credentials::root(),
                FileSystemOptions::default(),
            )
            .err(),
            Some(errno!(EINVAL))
        );

        // Reject `FsLockDepType::Recursive` (`OverlayFs`) upper filesystem.
        let recursive_upper_fs =
            OverlayStack::wrap_fs_in_writable_layer(current_task, TmpFs::new_fs(kernel))
                .expect("create recursive upper fs");
        let recursive_upper =
            ActiveEntry { entry: recursive_upper_fs.root().clone(), mount: MountInfo::detached() };
        assert_eq!(
            OverlayStack::build_fs(
                kernel,
                lower,
                recursive_upper.clone(),
                || Ok(recursive_upper),
                Credentials::root(),
                FileSystemOptions::default(),
            )
            .err(),
            Some(errno!(EINVAL))
        );
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_failed_upper_mutation_restores_seeded_ctime() {
    struct FailingUpperFs;
    impl FileSystemOps for FailingUpperFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(statfs::default())
        }
        fn name(&self) -> &'static FsStr {
            "failing_upper_fs".into()
        }
        fn supports_posix_acl(&self) -> bool {
            true
        }
    }

    struct FailingUpperNode {
        inner: MemoryRegularNode,
        concurrent_ctime_on_set_acl: Mutex<Option<i64>>,
    }
    impl FsNodeOps for FailingUpperNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            node: &FsNode,
            current_task: &CurrentTask,
            flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            self.inner.create_file_ops(node, current_task, flags)
        }

        fn update_attributes(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _info: &FsNodeInfo,
            _has: FsNodeAttrFlags,
            _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        ) -> Result<(), Errno> {
            error!(EPERM)
        }

        fn get_posix_acl(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _kind: PosixAclKind,
        ) -> Result<Option<Arc<PosixAcl>>, Errno> {
            Ok(None)
        }

        fn set_posix_acl(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            _kind: PosixAclKind,
            _op: PosixAclSetOp,
        ) -> Result<(), Errno> {
            if let Some(nanos) = *self.concurrent_ctime_on_set_acl.lock() {
                node.advance_ctime_to(zx::Instant::from_nanos(nanos));
            }
            error!(ENOSPC)
        }
    }

    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let kernel = current_task.kernel();
        let old_ctime = zx::Instant::from_nanos(1_000);
        let ahead_ctime = zx::Instant::from_nanos(
            starnix_core::time::utc::utc_now().into_nanos().saturating_add(60_000_000_000),
        );
        let acl =
            make_named_user_acl(ACCESS_RW, 2000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);

        let upper_fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            FailingUpperFs,
            FileSystemOptions::default(),
        )
        .expect("create failing upper fs");
        let mut upper_info = FsNodeInfo::new(mode!(IFREG, 0o600), FsCred::root());
        upper_info.time_status_change = old_ctime;
        let upper_node = upper_fs.create_node_and_allocate_node_id(
            FailingUpperNode {
                inner: MemoryRegularNode::new(kernel).expect("MemoryRegularNode::new"),
                concurrent_ctime_on_set_acl: Mutex::new(None),
            },
            upper_info,
        );
        let upper_root_dir = SimpleDirectory::new();
        upper_root_dir.edit(&upper_fs, |dir| {
            dir.node("file".into(), upper_node.clone());
        });
        upper_fs.create_root(upper_fs.allocate_ino(), upper_root_dir);

        let lower_root = Namespace::new(TmpFs::new_fs(kernel)).root();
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
        .expect("build_fs");
        let overlay_file = Namespace::new(overlay_fs)
            .root()
            .lookup_child(current_task, &mut LookupContext::default(), "file".into())
            .expect("lookup overlay file");
        assert!(has_upper(&overlay_file));
        overlay_file.entry.node.update_info(|info| info.time_status_change = ahead_ctime);

        // Failing `chmod` (`OverlayNodeOps::update_attributes`) must roll back the pre-seeded
        // `upper` `ctime` instead of leaving `upper` bumped near `ahead_ctime`.
        assert_eq!(
            overlay_file.entry.node.chmod(current_task, &overlay_file.mount, mode!(IFREG, 0o640)),
            error!(EPERM)
        );
        assert_eq!(upper_node.info().time_status_change, old_ctime);
        assert_eq!(overlay_file.entry.node.info().time_status_change, ahead_ctime);

        // Failing `set_acl` (`OverlayNodeOps::set_posix_acl`) must also roll back the pre-seeded
        // `upper` `ctime` and leave `overlay` metadata unchanged.
        assert_eq!(
            set_acl(current_task, &overlay_file, PosixAclKind::Access, &acl),
            error!(ENOSPC)
        );
        assert_eq!(upper_node.info().time_status_change, old_ctime);
        assert_eq!(overlay_file.entry.node.info().mode, mode!(IFREG, 0o600));
        assert_eq!(overlay_file.entry.node.info().time_status_change, ahead_ctime);

        // If `upper`'s `ctime` advances concurrently past the seed before the error returns,
        // rollback must preserve the concurrent `ctime` rather than regressing it.
        let concurrent_ctime = zx::Instant::from_nanos(ahead_ctime.into_nanos() + 5_000);
        *upper_node
            .downcast_ops::<FailingUpperNode>()
            .expect("FailingUpperNode")
            .concurrent_ctime_on_set_acl
            .lock() = Some(concurrent_ctime.into_nanos());
        assert_eq!(
            set_acl(current_task, &overlay_file, PosixAclKind::Access, &acl),
            error!(ENOSPC)
        );
        assert_eq!(upper_node.info().time_status_change, concurrent_ctime);
    })
    .await;
}

#[::fuchsia::test]
async fn test_overlayfs_remove_absent_acl_on_lower_only_returns_enodata_without_copy_up() {
    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let (lower_root, _upper_root, overlay_root) =
            new_tmpfs_overlay(current_task, Credentials::root());

        let header_only = starnix_uapi::POSIX_ACL_XATTR_VERSION.to_le_bytes();
        let access_acl =
            make_named_user_acl(ACCESS_RW, 2000, ACCESS_RW, Access::READ, ACCESS_RW, ACCESS_NONE);
        let default_acl =
            make_named_user_acl(ACCESS_RWX, 2000, ACCESS_RWX, ACCESS_RX, ACCESS_RWX, ACCESS_NONE);

        lower_root
            .create_node(current_task, "no_acl_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create lower no_acl_file");
        let lower_with_acl_file = lower_root
            .create_node(current_task, "with_acl_file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower with_acl_file");
        set_acl(current_task, &lower_with_acl_file, PosixAclKind::Access, &access_acl)
            .expect("set lower access ACL");

        let lower_access_only_dir = lower_root
            .create_node(
                current_task,
                "access_only_dir".into(),
                mode!(IFDIR, 0o700),
                DeviceId::NONE,
            )
            .expect("create lower access_only_dir");
        set_acl(current_task, &lower_access_only_dir, PosixAclKind::Access, &default_acl)
            .expect("set lower dir access ACL");

        let lower_with_default_dir = lower_root
            .create_node(
                current_task,
                "with_default_dir".into(),
                mode!(IFDIR, 0o700),
                DeviceId::NONE,
            )
            .expect("create lower with_default_dir");
        set_acl(current_task, &lower_with_default_dir, PosixAclKind::Default, &default_acl)
            .expect("set lower dir default ACL");

        let overlay_no_acl_file = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "no_acl_file".into())
            .expect("lookup overlay no_acl_file");
        let overlay_with_acl_file = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "with_acl_file".into())
            .expect("lookup overlay with_acl_file");
        let overlay_access_only_dir = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "access_only_dir".into())
            .expect("lookup overlay access_only_dir");
        let overlay_with_default_dir = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "with_default_dir".into())
            .expect("lookup overlay with_default_dir");

        // Non-owner caller fails with `EPERM` ahead of `ENODATA` and without copy-up.
        current_task.set_creds(Credentials::with_ids(2000, 2000));
        assert_eq!(
            remove_acl(current_task, &overlay_no_acl_file, PosixAclKind::Access),
            error!(EPERM)
        );
        assert_eq!(
            set_raw_acl_xattr(current_task, &overlay_no_acl_file, PosixAclKind::Access, &[]),
            error!(EPERM)
        );
        assert!(!has_upper(&overlay_no_acl_file));
        current_task.set_creds(Credentials::clone(&Credentials::root()));

        // Clearing an absent access ACL on a lower-only file via `removexattr`, empty `setxattr`,
        // or header-only `setxattr` returns `ENODATA` without triggering copy-up.
        assert_eq!(
            remove_acl(current_task, &overlay_no_acl_file, PosixAclKind::Access),
            error!(ENODATA)
        );
        for payload in [&[][..], &header_only[..]] {
            assert_eq!(
                set_raw_acl_xattr(
                    current_task,
                    &overlay_no_acl_file,
                    PosixAclKind::Access,
                    payload,
                ),
                error!(ENODATA)
            );
        }
        assert!(!has_upper(&overlay_no_acl_file));
        // Removing a default ACL on a non-directory remains a no-op without copy-up.
        remove_acl(current_task, &overlay_no_acl_file, PosixAclKind::Default)
            .expect("remove default ACL on non-dir");
        assert!(!has_upper(&overlay_no_acl_file));

        // Per-kind check on a lower-only directory that has an access ACL but no default ACL:
        // clearing the absent default ACL returns `ENODATA` without copy-up, while removing the
        // present access ACL promotes to `upper` and succeeds.
        assert_eq!(
            remove_acl(current_task, &overlay_access_only_dir, PosixAclKind::Default),
            error!(ENODATA)
        );
        for payload in [&[][..], &header_only[..]] {
            assert_eq!(
                set_raw_acl_xattr(
                    current_task,
                    &overlay_access_only_dir,
                    PosixAclKind::Default,
                    payload,
                ),
                error!(ENODATA)
            );
        }
        assert!(!has_upper(&overlay_access_only_dir));
        remove_acl(current_task, &overlay_access_only_dir, PosixAclKind::Access)
            .expect("remove present access ACL on lower dir");
        assert!(has_upper(&overlay_access_only_dir));
        assert_acl_eq(current_task, &overlay_access_only_dir, PosixAclKind::Access, None);
        assert_acl_eq(
            current_task,
            &lower_access_only_dir,
            PosixAclKind::Access,
            Some(&default_acl),
        );

        // Removing a present access ACL on a lower-only file copies up and removes it on `upper`,
        // leaving `lower` unchanged; repeating removal on the now-upper file succeeds idempotently.
        remove_acl(current_task, &overlay_with_acl_file, PosixAclKind::Access)
            .expect("remove present access ACL on lower file");
        assert!(has_upper(&overlay_with_acl_file));
        assert_acl_eq(current_task, &overlay_with_acl_file, PosixAclKind::Access, None);
        assert_acl_eq(current_task, &lower_with_acl_file, PosixAclKind::Access, Some(&access_acl));
        remove_acl(current_task, &overlay_with_acl_file, PosixAclKind::Access)
            .expect("idempotent remove on already-upper file");
        set_raw_acl_xattr(current_task, &overlay_with_acl_file, PosixAclKind::Access, &header_only)
            .expect("idempotent header-only clear on already-upper file");

        // Removing a present default ACL on a lower-only dir copies up and removes it on `upper`;
        // repeating removal on the now-upper dir succeeds idempotently.
        remove_acl(current_task, &overlay_with_default_dir, PosixAclKind::Default)
            .expect("remove present default ACL on lower dir");
        assert!(has_upper(&overlay_with_default_dir));
        assert_acl_eq(current_task, &overlay_with_default_dir, PosixAclKind::Default, None);
        assert_acl_eq(
            current_task,
            &lower_with_default_dir,
            PosixAclKind::Default,
            Some(&default_acl),
        );
        remove_acl(current_task, &overlay_with_default_dir, PosixAclKind::Default)
            .expect("idempotent default remove on already-upper dir");

        // Non-ACL lower with ACL-capable upper also returns `ENODATA` without copy-up.
        let kernel = current_task.kernel();
        let no_acl_lower = new_no_acl_ramfs(kernel);
        let acl_upper = TmpFs::new_fs(kernel);
        let (no_acl_lower_root, _acl_upper_root, _acl_work_root, mixed_overlay_root) =
            new_custom_overlay(current_task, no_acl_lower, acl_upper, Credentials::root());
        no_acl_lower_root
            .create_node(current_task, "plain".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create plain on noacl lower");
        let mixed_plain = mixed_overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "plain".into())
            .expect("lookup plain on mixed overlay");
        assert_eq!(remove_acl(current_task, &mixed_plain, PosixAclKind::Access), error!(ENODATA));
        assert!(!has_upper(&mixed_plain));
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_overlay_over_fxfs_remote_upper_ctime_monotonic() {
    let (fixture, remote, _commits, _hooks) = new_fxfs().await;
    spawn_kernel_and_run(async move |current_task| {
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let overlay = new_overlay(current_task, remote);
        assert_eq!(overlay.timestamp_policy(), TimestampPolicy::FilesystemManaged);
        assert!(overlay.supports_posix_acl());

        let root = current_task.fs().root();
        let lower_dir = root
            .lookup_child(current_task, &mut LookupContext::default(), "lower".into())
            .expect("lookup lower");
        let remote_dir = root
            .lookup_child(current_task, &mut LookupContext::default(), "remote".into())
            .expect("lookup remote");
        let upper_dir = remote_dir
            .lookup_child(current_task, &mut LookupContext::default(), "upper".into())
            .expect("lookup upper");
        let overlay_root = Namespace::new(overlay.clone()).root();

        let acl_v1 =
            make_named_user_acl(ACCESS_RW, 2001, ACCESS_RW, ACCESS_NONE, ACCESS_RW, ACCESS_NONE);
        let acl_v2 =
            make_named_user_acl(ACCESS_RW, 2002, ACCESS_RW, ACCESS_NONE, ACCESS_RW, ACCESS_NONE);

        // 1. Lower `tmpfs` nodes whose `ctime` is 60s ahead of Fxfs's real UTC clock (modeling a
        // backstop/lagging Fxfs upper): copy-up via `set_acl` followed by `utimensat` and direct
        // copy-up via `utimensat` must raise `RemoteFs`'s monotonic `ctime` floor so subsequent
        // `fetch_and_refresh_info` calls cannot regress `ctime`, while keeping ACLs enforced.
        let assert_read_access = |node: &NamespaceNode, uid: u32, expected: Result<(), Errno>| {
            let prev_creds = Credentials::clone(&current_task.current_creds());
            current_task.set_creds(Credentials::with_ids(uid, uid));
            let res = node.entry.node.check_access(
                current_task,
                &node.mount,
                PermissionFlags::READ,
                CheckAccessReason::Access,
                node.entry.as_ref(),
            );
            current_task.set_creds(prev_creds);
            assert_eq!(res, expected);
        };
        let touch_now = |node: &NamespaceNode, msg: &str| {
            node.entry
                .node
                .update_atime_mtime(
                    current_task,
                    &node.mount,
                    TimeUpdateType::Now,
                    TimeUpdateType::Now,
                )
                .expect(msg);
        };

        let future_ctime =
            zx::Instant::from_nanos(utc::utc_now().into_nanos().saturating_add(60_000_000_000));
        let lower_acl = lower_dir
            .create_node(current_task, "file_acl".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower file_acl");
        lower_acl.entry.node.update_info(|info| info.time_status_change = future_ctime);
        let lower_utimens = lower_dir
            .create_node(current_task, "file_utimens".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create lower file_utimens");
        lower_utimens.entry.node.update_info(|info| info.time_status_change = future_ctime);

        let ovl_acl = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "file_acl".into())
            .expect("lookup ovl file_acl");
        assert_eq!(ovl_acl.entry.node.info().time_status_change, future_ctime);

        set_acl(current_task, &ovl_acl, PosixAclKind::Access, &acl_v1)
            .expect("set acl_v1 copies up to Fxfs upper");
        let upper_acl = upper_dir
            .lookup_child(current_task, &mut LookupContext::default(), "file_acl".into())
            .expect("lookup upper file_acl");
        let after_acl_v1 = zx::Instant::from_nanos(future_ctime.into_nanos() + 1);
        assert_eq!(ovl_acl.entry.node.info().time_status_change, after_acl_v1);
        assert_eq!(upper_acl.entry.node.info().time_status_change, after_acl_v1);
        assert_eq!(
            ovl_acl
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("refresh after set_acl")
                .time_status_change,
            after_acl_v1
        );

        touch_now(&ovl_acl, "utimensat after set_acl");
        let after_utimens = zx::Instant::from_nanos(future_ctime.into_nanos() + 2);
        assert_eq!(ovl_acl.entry.node.info().time_status_change, after_utimens);
        assert_eq!(upper_acl.entry.node.info().time_status_change, after_utimens);
        assert_eq!(
            ovl_acl
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("refresh after utimensat must not regress ctime")
                .time_status_change,
            after_utimens
        );

        assert_read_access(&ovl_acl, 2001, Ok(()));
        assert_read_access(&ovl_acl, 2002, error!(EACCES));

        // Immediate mode-preserving ACL swap still advances monotonically and flips enforcement.
        set_acl(current_task, &ovl_acl, PosixAclKind::Access, &acl_v2)
            .expect("mode-preserving set acl_v2");
        let after_acl_v2 = zx::Instant::from_nanos(future_ctime.into_nanos() + 3);
        assert_eq!(ovl_acl.entry.node.info().time_status_change, after_acl_v2);
        assert_eq!(
            ovl_acl
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("refresh after acl_v2")
                .time_status_change,
            after_acl_v2
        );
        assert_read_access(&ovl_acl, 2001, error!(EACCES));
        assert_read_access(&ovl_acl, 2002, Ok(()));

        // Direct `utimensat` copy-up without a prior `set_acl` also prevents ctime regression on
        // subsequent `fetch_and_refresh_info`.
        let ovl_utimens = overlay_root
            .lookup_child(current_task, &mut LookupContext::default(), "file_utimens".into())
            .expect("lookup ovl file_utimens");
        touch_now(&ovl_utimens, "direct utimensat copy-up");
        let cached_after_copy_up = ovl_utimens.entry.node.info().time_status_change;
        assert_eq!(cached_after_copy_up, zx::Instant::from_nanos(future_ctime.into_nanos() + 1));
        let refreshed_after_copy_up = ovl_utimens
            .entry
            .node
            .fetch_and_refresh_info(current_task)
            .expect("refresh after direct utimensat copy-up")
            .time_status_change;
        assert_eq!(refreshed_after_copy_up, cached_after_copy_up);

        // 2. Upper-only Fxfs node anchored behind `utc::utc_now()` (backstop clock domain):
        // `utimensat` must bump both overlay and upper by `+1ns` rather than jumping `overlay` to
        // `utc::utc_now()`, and a later `fetch_and_refresh_info` observes Fxfs's real `change_time`.
        let ovl_anchored = overlay_root
            .create_node(current_task, "anchored".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create upper-only anchored file");
        let upper_anchored = upper_dir
            .lookup_child(current_task, &mut LookupContext::default(), "anchored".into())
            .expect("lookup upper anchored");
        let backstop_ctime = zx::Instant::from_nanos(1_000_000_000);
        upper_anchored.entry.node.update_info(|info| info.time_status_change = backstop_ctime);
        ovl_anchored.entry.node.update_info(|info| info.time_status_change = backstop_ctime);
        touch_now(&ovl_anchored, "utimensat on backstop-anchored overlay file");
        let anchored_next = zx::Instant::from_nanos(backstop_ctime.into_nanos() + 1);
        assert_eq!(ovl_anchored.entry.node.info().time_status_change, anchored_next);
        assert_eq!(upper_anchored.entry.node.info().time_status_change, anchored_next);
        let refreshed_anchored = ovl_anchored
            .entry
            .node
            .fetch_and_refresh_info(current_task)
            .expect("refresh anchored overlay file")
            .time_status_change;
        assert!(
            refreshed_anchored > anchored_next,
            "expected real Fxfs change_time > {anchored_next:?}, got {refreshed_anchored:?}"
        );
    })
    .await;
    fixture.close().await;
}
