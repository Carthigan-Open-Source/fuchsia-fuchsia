// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::RemoteFs;
use crate::security::PermissionFlags;
use crate::task::{CurrentTask, Kernel};
use crate::testing::spawn_kernel_and_run;
use crate::time::utc;
use crate::vfs::{
    CacheMode, CheckAccessReason, DirectoryMode, FileSystem, FileSystemHandle, FileSystemOptions,
    FsNodeAttributesUpdate, LookupContext, Namespace, NamespaceNode, PosixAcl, PosixAclEntry,
    PosixAclKind, PosixAclTag, RenameFlags, UnlinkKind, XattrOp,
};
use bstr::ByteSlice;
use fidl_fuchsia_fs::VfsType;
use fidl_fuchsia_io as fio;
use flyweights::FlyByteStr;
use fuchsia_runtime::UtcInstant;
use fuchsia_sync::Mutex;
use fxfs_testing::TestFixture;
use starnix_uapi::auth::Credentials;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode, mode};
use std::collections::{BTreeMap, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use storage_device::DeviceHolder;
use sync_io_client::{SyncIo, SyncIoDirectory};
use syncio::zxio_fsverity_descriptor_t;

const ACL_NONE: Access = Access::EXIST;
const ACL_RW: Access = Access::READ.union(Access::WRITE);
const ACL_RX: Access = Access::READ.union(Access::EXEC);
const ACL_RWX: Access = Access::READ.union(Access::WRITE).union(Access::EXEC);

fn make_remote_test_acl(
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

fn assert_check_access(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    flags: PermissionFlags,
    expected: Result<(), Errno>,
) {
    assert_eq!(
        node.entry.node.check_access(
            current_task,
            &node.mount,
            flags,
            CheckAccessReason::Access,
            node.entry.as_ref(),
        ),
        expected
    );
}

fn assert_posix_acl(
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

fn set_posix_acl(
    current_task: &CurrentTask,
    node: &NamespaceNode,
    kind: PosixAclKind,
    acl: &PosixAcl,
) -> Result<(), Errno> {
    node.entry.node.set_xattr(
        current_task,
        &node.mount,
        kind.xattr_name(),
        &acl.to_xattr(),
        XattrOp::Set,
    )
}

fn backing_access_acl(state: &AclTrackingFsState, id: u64) -> Option<Vec<u8>> {
    state
        .nodes
        .lock()
        .get(&id)
        .unwrap()
        .xattrs
        .get(PosixAclKind::Access.xattr_name().as_bytes())
        .cloned()
}

const WORK_PROFILE_OWNER_UID: u32 = 100000;
const WORK_PROFILE_WORK_UID: u32 = 100010;
const WORK_PROFILE_DENIED_UID: u32 = 100020;

fn work_profile_dir_access_acl() -> PosixAcl {
    make_remote_test_acl(ACL_RWX, WORK_PROFILE_WORK_UID, ACL_RWX, ACL_RX, ACL_RWX, ACL_NONE)
}

fn work_profile_dir_default_acl() -> PosixAcl {
    make_remote_test_acl(ACL_RWX, WORK_PROFILE_WORK_UID, ACL_RW, ACL_RX, ACL_RWX, ACL_NONE)
}

fn work_profile_file_acl() -> PosixAcl {
    make_remote_test_acl(ACL_RW, WORK_PROFILE_WORK_UID, ACL_RW, ACL_RX, ACL_RW, ACL_NONE)
}

fn work_profile_sub_access_acl() -> PosixAcl {
    make_remote_test_acl(ACL_RWX, WORK_PROFILE_WORK_UID, ACL_RW, ACL_RX, ACL_RWX, ACL_NONE)
}

fn work_profile_masked_file_acl(mask: Access) -> PosixAcl {
    make_remote_test_acl(ACL_RW, WORK_PROFILE_WORK_UID, ACL_RW, ACL_RX, mask, ACL_NONE)
}

async fn run_in_fxfs_mount<F>(device: Option<DeviceHolder>, f: F) -> DeviceHolder
where
    F: FnOnce(&CurrentTask, &NamespaceNode) + Send + Sync + 'static,
{
    let fixture = match device {
        Some(device) => TestFixture::new_with_device(device).await,
        None => TestFixture::new().await,
    };
    let (server, client) = zx::Channel::create();
    fixture.root().clone(server.into()).expect("clone fixture root failed");

    spawn_kernel_and_run(async move |current_task| {
        let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
        let fs = RemoteFs::new_fs(
            current_task.kernel(),
            client,
            FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
            rights,
        )
        .expect("RemoteFs::new_fs failed");
        assert!(fs.supports_posix_acl(), "Fxfs RemoteFs must support POSIX ACLs");
        let root = Namespace::new(fs).root();
        f(current_task, &root);
    })
    .await;

    fixture.close().await
}

/// Creates `/Downloads` owned by `WORK_PROFILE_OWNER_UID` with the Work Profile access and default
/// ACLs, then switches `current_task` to `WORK_PROFILE_OWNER_UID` with restrictive umask `0o077`.
fn setup_work_profile_downloads(current_task: &CurrentTask, root: &NamespaceNode) -> NamespaceNode {
    let downloads = root
        .create_node(current_task, "Downloads".into(), mode!(IFDIR, 0o700), DeviceId::NONE)
        .expect("mkdir Downloads");
    downloads
        .entry
        .node
        .chown(
            current_task,
            &downloads.mount,
            Some(WORK_PROFILE_OWNER_UID),
            Some(WORK_PROFILE_OWNER_UID),
        )
        .expect("chown Downloads");
    set_posix_acl(current_task, &downloads, PosixAclKind::Access, &work_profile_dir_access_acl())
        .expect("set Downloads access ACL");
    set_posix_acl(current_task, &downloads, PosixAclKind::Default, &work_profile_dir_default_acl())
        .expect("set Downloads default ACL");
    current_task.fs().set_umask(FileMode::from_bits(0o077));
    current_task.set_creds(Credentials::with_ids(WORK_PROFILE_OWNER_UID, WORK_PROFILE_OWNER_UID));
    downloads
}

#[::fuchsia::test]
async fn test_posix_acl_fxfs_work_profile_inheritance_and_cold_enforcement() {
    let device = run_in_fxfs_mount(None, |current_task, root| {
        let downloads = setup_work_profile_downloads(current_task, root);

        // Create regular file, subdirectory, and FIFO owned by `WORK_PROFILE_OWNER_UID` under
        // restrictive umask `0o077` so `WORK_PROFILE_WORK_UID` is a non-owner granted access
        // solely via the inherited ACL.
        let file = downloads
            .create_node(
                current_task,
                "pre_remount.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create pre_remount.bin");
        assert_eq!(file.entry.node.info().mode, mode!(IFREG, 0o660));
        let sub = downloads
            .create_node(
                current_task,
                "pre_remount_sub".into(),
                mode!(IFDIR, 0o777),
                DeviceId::NONE,
            )
            .expect("mkdir pre_remount_sub");
        assert_eq!(sub.entry.node.info().mode, mode!(IFDIR, 0o770));
        let fifo = downloads
            .create_node(
                current_task,
                "pre_remount_fifo".into(),
                mode!(IFIFO, 0o666),
                DeviceId::NONE,
            )
            .expect("mkfifo pre_remount_fifo");
        assert_eq!(fifo.entry.node.info().mode, mode!(IFIFO, 0o660));
    })
    .await;

    // Cold VFS cache remount: verify cold non-owner ACL enforcement BEFORE calling `get_posix_acl`,
    // persisted ACL contents, and cold-cache `Default` ACL inheritance on child creation.
    let _device = run_in_fxfs_mount(Some(device), |current_task, root| {
        let downloads = root
            .lookup_child(current_task, &mut LookupContext::default(), "Downloads".into())
            .expect("lookup Downloads");
        assert_eq!(downloads.entry.node.info().mode, mode!(IFDIR, 0o770));
        assert_eq!(downloads.entry.node.info().uid, WORK_PROFILE_OWNER_UID);
        assert_eq!(downloads.entry.node.info().gid, WORK_PROFILE_OWNER_UID);

        // Cold enforcement on `Downloads` BEFORE any child lookup or `get_posix_acl`.
        let rw = PermissionFlags::READ | PermissionFlags::WRITE;
        let rwx = rw | PermissionFlags::EXEC;
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &downloads, rwx, Ok(()));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &downloads, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &downloads, PermissionFlags::EXEC, error!(EACCES));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let file = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "pre_remount.bin".into())
            .expect("lookup pre_remount.bin");
        let fifo = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "pre_remount_fifo".into())
            .expect("lookup pre_remount_fifo");
        let sub = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "pre_remount_sub".into())
            .expect("lookup pre_remount_sub");
        assert_eq!(file.entry.node.info().mode, mode!(IFREG, 0o660));
        assert_eq!(fifo.entry.node.info().mode, mode!(IFIFO, 0o660));
        assert_eq!(sub.entry.node.info().mode, mode!(IFDIR, 0o770));

        // Cold enforcement BEFORE any `get_posix_acl`: non-owner `WORK_PROFILE_WORK_UID` is
        // granted RW on regular file, FIFO, and subdir (while denied EXEC on `sub`), and
        // `WORK_PROFILE_DENIED_UID` gets EACCES across all of them.
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &file, rw, Ok(()));
        assert_check_access(current_task, &fifo, rw, Ok(()));
        assert_check_access(current_task, &sub, rw, Ok(()));
        assert_check_access(current_task, &sub, PermissionFlags::EXEC, error!(EACCES));

        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &file, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &fifo, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &sub, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &sub, PermissionFlags::EXEC, error!(EACCES));

        let expected_file_acl = work_profile_file_acl();
        let expected_default_acl = work_profile_dir_default_acl();
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(
            current_task,
            &downloads,
            PosixAclKind::Access,
            Some(&work_profile_dir_access_acl()),
        );
        assert_posix_acl(
            current_task,
            &downloads,
            PosixAclKind::Default,
            Some(&expected_default_acl),
        );
        assert_posix_acl(current_task, &file, PosixAclKind::Access, Some(&expected_file_acl));
        assert_posix_acl(current_task, &fifo, PosixAclKind::Access, Some(&expected_file_acl));
        assert_posix_acl(
            current_task,
            &sub,
            PosixAclKind::Access,
            Some(&work_profile_sub_access_acl()),
        );

        // Post-remount child creation exercises cold-cache `Default` ACL loading from Fxfs on
        // `sub` BEFORE `get_posix_acl(..., Default)` warms that slot.
        current_task.fs().set_umask(FileMode::from_bits(0o077));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_OWNER_UID, WORK_PROFILE_OWNER_UID));
        let post_child = sub
            .create_node(
                current_task,
                "post_remount.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create post_remount.bin");
        assert_eq!(post_child.entry.node.info().mode, mode!(IFREG, 0o660));
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &post_child, rw, Ok(()));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &post_child, PermissionFlags::READ, error!(EACCES));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &sub, PosixAclKind::Default, Some(&expected_default_acl));
        assert_posix_acl(current_task, &post_child, PosixAclKind::Access, Some(&expected_file_acl));
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_fxfs_chmod_mask_persistence_including_cold_chmod() {
    let device = run_in_fxfs_mount(None, |current_task, root| {
        let downloads = setup_work_profile_downloads(current_task, root);

        // Warm-cache `chmod` targets (`0o600` clears mask on regular file & FIFO; `0o640` narrows
        // mask to read-only) plus cold-cache `chmod` targets (`cold_narrow.bin` stays `0o660`,
        // `cold_unmask.bin` is masked to `0o600` before unmount).
        let warm_file = downloads
            .create_node(
                current_task,
                "warm_masked.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create warm_masked.bin");
        let warm_fifo = downloads
            .create_node(
                current_task,
                "warm_masked_fifo".into(),
                mode!(IFIFO, 0o666),
                DeviceId::NONE,
            )
            .expect("mkfifo warm_masked_fifo");
        let warm_ro = downloads
            .create_node(current_task, "warm_ro.bin".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            .expect("create warm_ro.bin");
        let cold_narrow = downloads
            .create_node(
                current_task,
                "cold_narrow.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create cold_narrow.bin");
        let cold_unmask = downloads
            .create_node(
                current_task,
                "cold_unmask.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create cold_unmask.bin");
        assert_eq!(cold_narrow.entry.node.info().mode, mode!(IFREG, 0o660));

        warm_file
            .entry
            .node
            .chmod(current_task, &warm_file.mount, mode!(IFREG, 0o600))
            .expect("chmod warm_masked.bin");
        warm_fifo
            .entry
            .node
            .chmod(current_task, &warm_fifo.mount, mode!(IFIFO, 0o600))
            .expect("chmod warm_masked_fifo");
        warm_ro
            .entry
            .node
            .chmod(current_task, &warm_ro.mount, mode!(IFREG, 0o640))
            .expect("chmod warm_ro.bin");
        cold_unmask
            .entry
            .node
            .chmod(current_task, &cold_unmask.mount, mode!(IFREG, 0o600))
            .expect("chmod cold_unmask.bin");

        let masked_none = work_profile_masked_file_acl(ACL_NONE);
        let masked_ro = work_profile_masked_file_acl(Access::READ);
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &warm_file, PosixAclKind::Access, Some(&masked_none));
        assert_posix_acl(current_task, &warm_fifo, PosixAclKind::Access, Some(&masked_none));
        assert_posix_acl(current_task, &warm_ro, PosixAclKind::Access, Some(&masked_ro));
        assert_posix_acl(current_task, &cold_unmask, PosixAclKind::Access, Some(&masked_none));
    })
    .await;

    // First remount (cold cache): verify warm `chmod` persistence cold, then exercise `chmod` on
    // nodes whose `Access` ACL caches are still completely cold (before `check_access`,
    // `get_posix_acl`, or `set_posix_acl`).
    let device = run_in_fxfs_mount(Some(device), |current_task, root| {
        let downloads = root
            .lookup_child(current_task, &mut LookupContext::default(), "Downloads".into())
            .expect("lookup Downloads");

        let masked_none = work_profile_masked_file_acl(ACL_NONE);
        let masked_ro = work_profile_masked_file_acl(Access::READ);
        let expected_file_acl = work_profile_file_acl();
        let rw = PermissionFlags::READ | PermissionFlags::WRITE;

        for (name, expected_mode) in
            [("warm_masked.bin", mode!(IFREG, 0o600)), ("warm_masked_fifo", mode!(IFIFO, 0o600))]
        {
            let node = downloads
                .lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect("lookup warm masked node");
            assert_eq!(node.entry.node.info().mode, expected_mode);
            current_task
                .set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
            assert_check_access(current_task, &node, PermissionFlags::READ, error!(EACCES));
            current_task.set_creds(Credentials::clone(&Credentials::root()));
            assert_posix_acl(current_task, &node, PosixAclKind::Access, Some(&masked_none));
        }

        // With `0o640` group bits non-zero, cold-cache `check_access` must load the persisted
        // `chmod`-masked ACL from Fxfs.
        let warm_ro = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "warm_ro.bin".into())
            .expect("lookup warm_ro.bin");
        assert_eq!(warm_ro.entry.node.info().mode, mode!(IFREG, 0o640));
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &warm_ro, PermissionFlags::READ, Ok(()));
        assert_check_access(current_task, &warm_ro, PermissionFlags::WRITE, error!(EACCES));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &warm_ro, PermissionFlags::READ, error!(EACCES));
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &warm_ro, PosixAclKind::Access, Some(&masked_ro));

        // Cold-cache `chmod`: run as persisted non-root owner `WORK_PROFILE_OWNER_UID` BEFORE any
        // `check_access` or `get_posix_acl` warms either node's `Access` ACL cache.
        let cold_narrow = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "cold_narrow.bin".into())
            .expect("lookup cold_narrow.bin");
        let cold_unmask = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "cold_unmask.bin".into())
            .expect("lookup cold_unmask.bin");
        assert_eq!(cold_narrow.entry.node.info().mode, mode!(IFREG, 0o660));
        assert_eq!(cold_unmask.entry.node.info().mode, mode!(IFREG, 0o600));
        assert!(!cold_narrow.entry.node.has_no_access_acl());
        assert!(!cold_unmask.entry.node.has_no_access_acl());

        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_OWNER_UID, WORK_PROFILE_OWNER_UID));
        cold_narrow
            .entry
            .node
            .chmod(current_task, &cold_narrow.mount, mode!(IFREG, 0o640))
            .expect("cold chmod narrow 0o660 -> 0o640");
        cold_unmask
            .entry
            .node
            .chmod(current_task, &cold_unmask.mount, mode!(IFREG, 0o660))
            .expect("cold chmod unmask 0o600 -> 0o660");
        assert_eq!(cold_narrow.entry.node.info().mode, mode!(IFREG, 0o640));
        assert_eq!(cold_unmask.entry.node.info().mode, mode!(IFREG, 0o660));

        // Immediate enforcement reflects both cold-cache `chmod` mask updates before `get_posix_acl`.
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::READ, Ok(()));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::WRITE, error!(EACCES));
        assert_check_access(current_task, &cold_unmask, rw, Ok(()));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &cold_unmask, PermissionFlags::READ, error!(EACCES));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &cold_narrow, PosixAclKind::Access, Some(&masked_ro));
        assert_posix_acl(
            current_task,
            &cold_unmask,
            PosixAclKind::Access,
            Some(&expected_file_acl),
        );
    })
    .await;

    // Second remount (cold cache): confirm both cold-`chmod`-ed nodes persisted their updated
    // modes and ACL masks to Fxfs.
    let _device = run_in_fxfs_mount(Some(device), |current_task, root| {
        let downloads = root
            .lookup_child(current_task, &mut LookupContext::default(), "Downloads".into())
            .expect("lookup Downloads after second remount");
        let cold_narrow = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "cold_narrow.bin".into())
            .expect("lookup cold_narrow.bin after second remount");
        let cold_unmask = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "cold_unmask.bin".into())
            .expect("lookup cold_unmask.bin after second remount");
        assert_eq!(cold_narrow.entry.node.info().mode, mode!(IFREG, 0o640));
        assert_eq!(cold_unmask.entry.node.info().mode, mode!(IFREG, 0o660));

        let rw = PermissionFlags::READ | PermissionFlags::WRITE;
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::READ, Ok(()));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::WRITE, error!(EACCES));
        assert_check_access(current_task, &cold_unmask, rw, Ok(()));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_DENIED_UID, WORK_PROFILE_DENIED_UID));
        assert_check_access(current_task, &cold_narrow, PermissionFlags::READ, error!(EACCES));
        assert_check_access(current_task, &cold_unmask, PermissionFlags::READ, error!(EACCES));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(
            current_task,
            &cold_narrow,
            PosixAclKind::Access,
            Some(&work_profile_masked_file_acl(Access::READ)),
        );
        assert_posix_acl(
            current_task,
            &cold_unmask,
            PosixAclKind::Access,
            Some(&work_profile_file_acl()),
        );
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_fxfs_remove_xattr_persistence() {
    let device = run_in_fxfs_mount(None, |current_task, root| {
        let downloads = setup_work_profile_downloads(current_task, root);

        let sub = downloads
            .create_node(current_task, "sub".into(), mode!(IFDIR, 0o777), DeviceId::NONE)
            .expect("mkdir sub");
        assert_eq!(sub.entry.node.info().mode, mode!(IFDIR, 0o770));
        let removed_access = downloads
            .create_node(
                current_task,
                "removed_access.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create removed_access.bin");
        assert_eq!(removed_access.entry.node.info().mode, mode!(IFREG, 0o660));

        // Remove `Default` ACL on `sub` and `Access` ACL on `removed_access.bin` as non-root
        // owner `WORK_PROFILE_OWNER_UID` so the remount verifies both removals persisted to Fxfs
        // (not just in-memory `NO_*_ACL` flags).
        sub.entry
            .node
            .remove_xattr(current_task, &sub.mount, PosixAclKind::Default.xattr_name())
            .expect("remove sub default ACL");
        assert!(sub.entry.node.has_no_default_acl());
        removed_access
            .entry
            .node
            .remove_xattr(current_task, &removed_access.mount, PosixAclKind::Access.xattr_name())
            .expect("remove removed_access.bin access ACL");
        assert!(removed_access.entry.node.has_no_access_acl());
        assert_eq!(removed_access.entry.node.info().mode, mode!(IFREG, 0o660));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &sub, PosixAclKind::Default, None);
        assert_posix_acl(
            current_task,
            &sub,
            PosixAclKind::Access,
            Some(&work_profile_sub_access_acl()),
        );
        assert_posix_acl(current_task, &removed_access, PosixAclKind::Access, None);
    })
    .await;

    // Cold-cache remount: verify persisted `Access` and `Default` ACL removals latch `NO_*_ACL`
    // from Fxfs `ENODATA` on cold `check_access` / `create_node` BEFORE calling `get_posix_acl`.
    let _device = run_in_fxfs_mount(Some(device), |current_task, root| {
        let downloads = root
            .lookup_child(current_task, &mut LookupContext::default(), "Downloads".into())
            .expect("lookup Downloads");

        // `removed_access.bin` kept mode `0o660` (non-zero group bits), so cold-cache
        // `check_access` must read Fxfs, observe `ENODATA`, set `NO_ACCESS_ACL`, and deny
        // `WORK_PROFILE_WORK_UID`.
        let removed_access = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "removed_access.bin".into())
            .expect("lookup removed_access.bin");
        assert_eq!(removed_access.entry.node.info().mode, mode!(IFREG, 0o660));
        assert!(!removed_access.entry.node.has_no_access_acl());
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(current_task, &removed_access, PermissionFlags::READ, error!(EACCES));
        assert!(removed_access.entry.node.has_no_access_acl());
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &removed_access, PosixAclKind::Access, None);

        let sub = downloads
            .lookup_child(current_task, &mut LookupContext::default(), "sub".into())
            .expect("lookup sub");
        assert_eq!(sub.entry.node.info().mode, mode!(IFDIR, 0o770));
        assert!(!sub.entry.node.has_no_default_acl());

        // Cold-cache `create_node` in `sub` BEFORE `get_posix_acl(..., Default)` observes the
        // persisted `Default` ACL removal on Fxfs, latches `NO_DEFAULT_ACL`, and falls back to
        // `umask` (`0o666 & !0o027 == 0o640`) with no inherited ACL.
        current_task.fs().set_umask(FileMode::from_bits(0o027));
        current_task
            .set_creds(Credentials::with_ids(WORK_PROFILE_OWNER_UID, WORK_PROFILE_OWNER_UID));
        let post_remove_default = sub
            .create_node(
                current_task,
                "post_remove_default.bin".into(),
                mode!(IFREG, 0o666),
                DeviceId::NONE,
            )
            .expect("create post_remove_default.bin");
        assert!(sub.entry.node.has_no_default_acl());
        assert_eq!(post_remove_default.entry.node.info().mode, mode!(IFREG, 0o640));

        let rw = PermissionFlags::READ | PermissionFlags::WRITE;
        current_task.set_creds(Credentials::with_ids(WORK_PROFILE_WORK_UID, WORK_PROFILE_WORK_UID));
        assert_check_access(
            current_task,
            &post_remove_default,
            PermissionFlags::READ,
            error!(EACCES),
        );
        // `sub` still retains its `Access` ACL even after its `Default` ACL was removed.
        assert_check_access(current_task, &sub, rw, Ok(()));
        assert_check_access(current_task, &sub, PermissionFlags::EXEC, error!(EACCES));

        current_task.set_creds(Credentials::clone(&Credentials::root()));
        assert_posix_acl(current_task, &post_remove_default, PosixAclKind::Access, None);
        assert_posix_acl(current_task, &sub, PosixAclKind::Default, None);
        assert_posix_acl(
            current_task,
            &sub,
            PosixAclKind::Access,
            Some(&work_profile_sub_access_acl()),
        );
    })
    .await;
}

#[derive(Clone, Default)]
struct AclTrackingSyncDirectory;

impl SyncIoDirectory for AclTrackingSyncDirectory {
    fn seek(&self, _new_index: u64) -> Result<u64, zx::Status> {
        Ok(0)
    }

    fn readdir<B, S: FnMut(u64, fio::DirentType, &[u8]) -> ControlFlow<B, ()>>(
        &self,
        _sink: S,
    ) -> Result<Option<B>, zx::Status> {
        Ok(None)
    }

    fn sync(&self) -> Result<(), zx::Status> {
        Ok(())
    }

    fn clone_proxy(&self) -> Result<Option<fio::DirectorySynchronousProxy>, zx::Status> {
        Ok(None)
    }
}

struct AclTrackingNodeState {
    mode: FileMode,
    is_dir: bool,
    change_time: u64,
    freeze_change_time: bool,
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
    xattr_get_err: Option<zx::Status>,
    attr_set_outcomes: VecDeque<Result<(), zx::Status>>,
}

struct AclTrackingFsState {
    vfs_type: VfsType,
    next_id: AtomicU64,
    nodes: Mutex<BTreeMap<u64, AclTrackingNodeState>>,
    xattr_get_count: AtomicUsize,
    xattr_set_count: AtomicUsize,
}

impl AclTrackingFsState {
    fn new(vfs_type: VfsType) -> Arc<Self> {
        let state = Arc::new(Self {
            vfs_type,
            next_id: AtomicU64::new(2),
            nodes: Mutex::new(BTreeMap::new()),
            xattr_get_count: AtomicUsize::new(0),
            xattr_set_count: AtomicUsize::new(0),
        });
        state.insert_node(1, mode!(IFDIR, 0o777), true);
        state
    }

    fn insert_node(&self, id: u64, mode: FileMode, is_dir: bool) {
        self.nodes.lock().insert(
            id,
            AclTrackingNodeState {
                mode,
                is_dir,
                change_time: 1_000,
                freeze_change_time: false,
                xattrs: BTreeMap::new(),
                xattr_get_err: None,
                attr_set_outcomes: VecDeque::new(),
            },
        );
    }

    fn reset_counts(&self) {
        self.xattr_get_count.store(0, Ordering::SeqCst);
        self.xattr_set_count.store(0, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct AclTrackingSyncIo {
    id: u64,
    state: Arc<AclTrackingFsState>,
}

impl SyncIo for AclTrackingSyncIo {
    type Directory = AclTrackingSyncDirectory;

    fn attr_get(
        &self,
        _query: fio::NodeAttributesQuery,
    ) -> Result<(fio::MutableNodeAttributes, fio::ImmutableNodeAttributes), zx::Status> {
        let nodes = self.state.nodes.lock();
        let node = nodes.get(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        let protocols = if node.is_dir {
            fio::NodeProtocolKinds::DIRECTORY
        } else {
            fio::NodeProtocolKinds::FILE
        };
        Ok((
            fio::MutableNodeAttributes { mode: Some(node.mode.bits()), ..Default::default() },
            fio::ImmutableNodeAttributes {
                id: Some(self.id),
                protocols: Some(protocols),
                change_time: Some(node.change_time),
                ..Default::default()
            },
        ))
    }

    fn attr_set(&self, attributes: fio::MutableNodeAttributes) -> Result<(), zx::Status> {
        let mut nodes = self.state.nodes.lock();
        let node = nodes.get_mut(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        if let Some(outcome) = node.attr_set_outcomes.pop_front() {
            outcome?;
        }
        if let Some(mode) = attributes.mode {
            node.mode = FileMode::from_bits(mode);
        }
        if !node.freeze_change_time {
            node.change_time += 100;
        }
        Ok(())
    }

    fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
        Ok(fio::FilesystemInfo {
            total_bytes: 1024 * 1024,
            used_bytes: 4096,
            total_nodes: 1000,
            used_nodes: 10,
            free_shared_pool_bytes: 0,
            fs_id: 99,
            block_size: 4096,
            max_filename_size: 255,
            fs_type: self.state.vfs_type.into_primitive(),
            padding: 0,
            name: [0; 32],
        })
    }

    fn open<F: sync_io_client::Factory<Self>>(
        &self,
        path: &str,
        flags: fio::Flags,
        attributes: Option<fio::MutableNodeAttributes>,
        _query: fio::NodeAttributesQuery,
        factory: F,
    ) -> Result<F::Result, zx::Status> {
        let (child_id, mode, is_dir, change_time) = if path == "." {
            let nodes = self.state.nodes.lock();
            let node = nodes.get(&self.id).ok_or(zx::Status::NOT_FOUND)?;
            (self.id, node.mode, node.is_dir, node.change_time)
        } else if flags.contains(fio::Flags::FLAG_MUST_CREATE) {
            let id = self.state.next_id.fetch_add(1, Ordering::SeqCst);
            let is_dir = flags.contains(fio::Flags::PROTOCOL_DIRECTORY);
            let mode =
                attributes.and_then(|a| a.mode).map(FileMode::from_bits).unwrap_or_else(|| {
                    if is_dir { mode!(IFDIR, 0o755) } else { mode!(IFREG, 0o644) }
                });
            self.state.insert_node(id, mode, is_dir);
            (id, mode, is_dir, 1_000)
        } else {
            let id = match path {
                "cold_file" => 100,
                "cold_dir" => 101,
                "cold_dir_rename" => 102,
                "error_dir" => 103,
                "rollback_file" => 104,
                "rollback_fifo" => 105,
                _ => return Err(zx::Status::NOT_FOUND),
            };
            let nodes = self.state.nodes.lock();
            let node = nodes.get(&id).ok_or(zx::Status::NOT_FOUND)?;
            (id, node.mode, node.is_dir, node.change_time)
        };

        let child_io = AclTrackingSyncIo { id: child_id, state: self.state.clone() };
        let attrs = fio::NodeAttributes2 {
            mutable_attributes: fio::MutableNodeAttributes {
                mode: Some(mode.bits()),
                uid: Some(0),
                gid: Some(0),
                ..Default::default()
            },
            immutable_attributes: fio::ImmutableNodeAttributes {
                id: Some(child_id),
                protocols: Some(if is_dir {
                    fio::NodeProtocolKinds::DIRECTORY
                } else {
                    fio::NodeProtocolKinds::FILE
                }),
                change_time: Some(change_time),
                ..Default::default()
            },
        };
        if is_dir {
            Ok(factory.create_directory(
                child_io,
                fio::DirectoryInfo { attributes: Some(attrs), ..Default::default() },
            ))
        } else {
            Ok(factory.create_file(
                child_io,
                fio::FileInfo { attributes: Some(attrs), ..Default::default() },
            ))
        }
    }

    fn open_pipelined<F: sync_io_client::Factory<Self>>(
        &self,
        _paths: &[&str],
        _flags: fio::Flags,
        _query: fio::NodeAttributesQuery,
        _create_factory: impl FnMut() -> F,
    ) -> impl Iterator<Item = Result<F::Result, zx::Status>> {
        std::iter::empty()
    }

    fn link_into(&self, _target_dir: &Self, _name: &str) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn unlink(&self, _name: &str, _flags: fio::UnlinkFlags) -> Result<(), zx::Status> {
        Ok(())
    }

    fn rename(&self, _old_path: &str, _new_dir: &Self, _new_path: &str) -> Result<(), zx::Status> {
        Ok(())
    }

    fn create_symlink(&self, _name: &str, _target: &[u8]) -> Result<Self, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn read_partial(&self, _offset: u64, _max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn write(&self, _offset: u64, _data: &[u8]) -> Result<usize, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn supports_vectored(&self) -> bool {
        false
    }

    unsafe fn readv(
        &self,
        _offset: u64,
        _iovecs: &mut [zx::sys::zx_iovec_t],
    ) -> Result<usize, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn writev(&self, _offset: u64, _iovecs: &[zx::sys::zx_iovec_t]) -> Result<usize, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
        Ok(())
    }

    fn vmo_get(&self, _flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn sync(&self) -> Result<(), zx::Status> {
        Ok(())
    }

    fn enable_verity(&self, _descriptor: &zxio_fsverity_descriptor_t) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn allocate(
        &self,
        _offset: u64,
        _length: u64,
        _mode: syncio::AllocateMode,
    ) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn xattr_get(&self, name: &[u8]) -> Result<Vec<u8>, zx::Status> {
        if PosixAclKind::from_xattr_name(name.into()).is_some() {
            self.state.xattr_get_count.fetch_add(1, Ordering::SeqCst);
        }
        let nodes = self.state.nodes.lock();
        let node = nodes.get(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        if let Some(err) = node.xattr_get_err {
            return Err(err);
        }
        node.xattrs.get(name).cloned().ok_or(zx::Status::NOT_FOUND)
    }

    fn xattr_set(
        &self,
        name: &[u8],
        value: &[u8],
        _mode: syncio::XattrSetMode,
    ) -> Result<(), zx::Status> {
        self.state.xattr_set_count.fetch_add(1, Ordering::SeqCst);
        let mut nodes = self.state.nodes.lock();
        let node = nodes.get_mut(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        node.xattrs.insert(name.to_vec(), value.to_vec());
        Ok(())
    }

    fn xattr_remove(&self, name: &[u8]) -> Result<(), zx::Status> {
        let mut nodes = self.state.nodes.lock();
        let node = nodes.get_mut(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        node.xattrs.remove(name).ok_or(zx::Status::NOT_FOUND)?;
        Ok(())
    }

    fn xattr_list(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
        let nodes = self.state.nodes.lock();
        let node = nodes.get(&self.id).ok_or(zx::Status::NOT_FOUND)?;
        Ok(node.xattrs.keys().cloned().collect())
    }

    fn open_directory(&self) -> Result<Self::Directory, zx::Status> {
        Ok(AclTrackingSyncDirectory)
    }
}

fn mount_acl_tracking_fs(
    kernel: &Kernel,
    state: Arc<AclTrackingFsState>,
) -> (FileSystemHandle, NamespaceNode) {
    let io = AclTrackingSyncIo { id: 1, state };
    let (remotefs, root_node, info, node_id) = RemoteFs::new_with_io(
        io,
        fio::PERM_READABLE | fio::PERM_WRITABLE,
        &FileSystemOptions::default(),
        "acl_tracking",
    )
    .expect("new_with_io failed");
    let use_remote_ids = remotefs.use_remote_ids();
    let fs = FileSystem::new(kernel, CacheMode::Uncached, remotefs, FileSystemOptions::default())
        .expect("FileSystem::new failed");
    let root_ino = if use_remote_ids { node_id } else { fs.allocate_ino() };
    fs.create_root_with_info(root_ino, root_node, info);
    let root = Namespace::new(fs.clone()).root();
    (fs, root)
}

#[::fuchsia::test]
async fn test_posix_acl_remote_zero_extra_ipcs_and_erofs() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let state = AclTrackingFsState::new(VfsType::Fxfs);
        state.insert_node(100, mode!(IFREG, 0o644), false);
        state.insert_node(101, mode!(IFDIR, 0o755), true);
        state.insert_node(102, mode!(IFDIR, 0o755), true);
        state.insert_node(103, mode!(IFDIR, 0o755), true);
        state.nodes.lock().get_mut(&103).unwrap().xattr_get_err = Some(zx::Status::ACCESS_DENIED);

        let (fs, root) = mount_acl_tracking_fs(kernel, state.clone());
        assert!(fs.supports_posix_acl());

        // 1. Newly created non-ACL files/dirs get negative fast-path flags immediately and incur
        // zero `xattr_get` IPCs on `check_access`, `chmod`, `rename`, and `unlink`.
        state.reset_counts();
        // Root starts cold so first create checks default ACL once (1 xattr_get -> ENODATA),
        // setting `NO_DEFAULT_ACL` on root.
        let fresh_file = root
            .create_node(&current_task, "fresh".into(), mode!(IFREG, 0o644), DeviceId::NONE)
            .expect("create fresh");
        assert_eq!(state.xattr_get_count.load(Ordering::SeqCst), 1);
        assert!(fresh_file.entry.node.has_no_access_acl());

        state.reset_counts();
        let fresh_dir = root
            .create_node(&current_task, "fresh_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
            .expect("mkdir fresh_dir");
        assert_eq!(
            state.xattr_get_count.load(Ordering::SeqCst),
            0,
            "root NO_DEFAULT_ACL must suppress xattr_get on subsequent creates"
        );
        assert!(fresh_dir.entry.node.has_no_access_acl());

        current_task.set_creds(Credentials::with_ids(1000, 1000));
        assert_check_access(&current_task, &fresh_file, PermissionFlags::READ, Ok(()));
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        fresh_file
            .entry
            .node
            .chmod(&current_task, &fresh_file.mount, mode!(IFREG, 0o640))
            .expect("chmod fresh file");
        NamespaceNode::rename(
            &current_task,
            &root,
            "fresh".into(),
            &root,
            "fresh_renamed".into(),
            RenameFlags::empty(),
        )
        .expect("rename fresh file");
        root.unlink(
            &current_task,
            "fresh_renamed".into(),
            UnlinkKind::NonDirectory,
            DirectoryMode::AllowAny,
        )
        .expect("unlink fresh file");
        assert_eq!(
            state.xattr_get_count.load(Ordering::SeqCst),
            0,
            "newly created non-ACL node must perform 0 xattr_get IPCs on check_access/chmod/rename/unlink"
        );

        // 2. Cold looked-up non-ACL node: 0 `xattr_get` IPCs on owner `check_access`, `chown`,
        // `rename`, and `unlink`; 1 `xattr_get` on first non-owner `check_access` sets
        // `NO_ACCESS_ACL` so subsequent `check_access` and `chmod` perform 0 `xattr_get` IPCs.
        state.reset_counts();
        let cold_file = root
            .lookup_child(&current_task, &mut LookupContext::default(), "cold_file".into())
            .expect("lookup cold_file");
        assert!(!cold_file.entry.node.has_no_access_acl());
        assert_check_access(&current_task, &cold_file, PermissionFlags::READ, Ok(()));
        cold_file
            .entry
            .node
            .chown(&current_task, &cold_file.mount, Some(0), Some(42))
            .expect("chown cold_file");
        assert_eq!(
            state.xattr_get_count.load(Ordering::SeqCst),
            0,
            "owner check_access and chown must perform 0 xattr_get IPCs on cold node"
        );

        // Cold directory unlink and rename must perform 0 `xattr_get` IPCs (no pre-delete warming).
        let _cold_dir = root
            .lookup_child(&current_task, &mut LookupContext::default(), "cold_dir".into())
            .expect("lookup cold_dir");
        root.unlink(
            &current_task,
            "cold_dir".into(),
            UnlinkKind::Directory,
            DirectoryMode::AllowAny,
        )
        .expect("unlink cold_dir");
        let _cold_dir_rename = root
            .lookup_child(&current_task, &mut LookupContext::default(), "cold_dir_rename".into())
            .expect("lookup cold_dir_rename");
        NamespaceNode::rename(
            &current_task,
            &root,
            "cold_dir_rename".into(),
            &root,
            "cold_dir_renamed".into(),
            RenameFlags::empty(),
        )
        .expect("rename cold_dir_rename");
        assert_eq!(
            state.xattr_get_count.load(Ordering::SeqCst),
            0,
            "unlink and rename on cold directories must perform 0 xattr_get IPCs"
        );

        current_task.set_creds(Credentials::with_ids(1000, 1000));
        assert_check_access(&current_task, &cold_file, PermissionFlags::READ, Ok(()));
        assert_eq!(state.xattr_get_count.load(Ordering::SeqCst), 1);
        assert!(cold_file.entry.node.has_no_access_acl());

        assert_check_access(&current_task, &cold_file, PermissionFlags::READ, Ok(()));
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        cold_file
            .entry
            .node
            .chmod(&current_task, &cold_file.mount, mode!(IFREG, 0o600))
            .expect("chmod after negative cache");
        assert_eq!(
            state.xattr_get_count.load(Ordering::SeqCst),
            1,
            "subsequent check_access and chmod must reuse NO_ACCESS_ACL with 0 extra xattr_get IPCs"
        );

        // 3. `ACCESS_DENIED` (`EACCES`) from backing `xattr_get` propagates fail-closed without
        // caching `NO_ACCESS_ACL`.
        let error_dir = root
            .lookup_child(&current_task, &mut LookupContext::default(), "error_dir".into())
            .expect("lookup error_dir");
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        assert_check_access(
            &current_task,
            &error_dir,
            PermissionFlags::READ | PermissionFlags::EXEC,
            error!(EACCES),
        );
        assert!(!error_dir.entry.node.has_no_access_acl());

        // 4. Non-Fxfs remote filesystems (`VfsType::Erofs` and the `_ => (false, false, false)`
        // fallback arm such as `VfsType::Memfs`) disable POSIX ACLs with 0 IPCs.
        current_task.set_creds(Credentials::clone(&Credentials::root()));
        let acl = make_remote_test_acl(ACL_RW, 1000, ACL_RW, ACL_NONE, ACL_RW, ACL_NONE);
        for vfs_type in [VfsType::Erofs, VfsType::Memfs] {
            let non_fxfs_state = AclTrackingFsState::new(vfs_type);
            non_fxfs_state.insert_node(100, mode!(IFREG, 0o644), false);
            let (non_fxfs_fs, non_fxfs_root) =
                mount_acl_tracking_fs(kernel, non_fxfs_state.clone());
            assert!(!non_fxfs_fs.supports_posix_acl(), "{vfs_type:?} must not support POSIX ACLs");
            let non_fxfs_file = non_fxfs_root
                .lookup_child(&current_task, &mut LookupContext::default(), "cold_file".into())
                .expect("lookup non-fxfs file");
            assert!(non_fxfs_file.entry.node.has_no_access_acl());
            assert_eq!(
                set_posix_acl(&current_task, &non_fxfs_file, PosixAclKind::Access, &acl),
                error!(ENOTSUP)
            );
            assert_eq!(non_fxfs_state.xattr_get_count.load(Ordering::SeqCst), 0);
            assert_eq!(non_fxfs_state.xattr_set_count.load(Ordering::SeqCst), 0);
        }
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_remote_rollback_wiring() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let state = AclTrackingFsState::new(VfsType::Fxfs);
        state.insert_node(104, mode!(IFREG, 0o600), false);
        state.insert_node(105, mode!(IFIFO, 0o600), false);
        let (_fs, root) = mount_acl_tracking_fs(kernel, state.clone());

        let acl_v1 = make_remote_test_acl(ACL_RW, 1000, ACL_RW, ACL_NONE, ACL_RW, ACL_NONE);
        let acl_v1_same_mode =
            make_remote_test_acl(ACL_RW, 2000, ACL_RW, ACL_NONE, ACL_RW, ACL_NONE);
        let acl_v2 =
            make_remote_test_acl(ACL_RW, 1000, Access::READ, ACL_NONE, Access::READ, ACL_NONE);

        for (id, name, file_type) in
            [(104u64, "rollback_file", FileMode::IFREG), (105u64, "rollback_fifo", FileMode::IFIFO)]
        {
            let node = root
                .lookup_child(&current_task, &mut LookupContext::default(), name.into())
                .expect("lookup test node");
            let ctime_initial = node.entry.node.info().time_status_change;

            // Seed initial ACL (`0o600` -> `0o660`, mode-changing) and verify cached
            // `time_status_change` advances immediately without a separate stat refresh.
            set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1)
                .expect("seed acl_v1");
            assert_eq!(node.entry.node.info().mode, file_type | FileMode::from_bits(0o660));
            let ctime_after_mode_change = node.entry.node.info().time_status_change;
            let backing_ctime_after_mode_change = state.nodes.lock().get(&id).unwrap().change_time;
            assert!(ctime_after_mode_change > ctime_initial);

            // Mode-preserving ACL update (`0o660` -> `0o660`) also advances both backing
            // `change_time` and cached `time_status_change` immediately.
            set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1_same_mode)
                .expect("set mode-preserving acl");
            assert_eq!(node.entry.node.info().mode, file_type | FileMode::from_bits(0o660));
            let ctime_after_same_mode = node.entry.node.info().time_status_change;
            let backing_ctime_after_same_mode = state.nodes.lock().get(&id).unwrap().change_time;
            assert!(backing_ctime_after_same_mode > backing_ctime_after_mode_change);
            assert!(ctime_after_same_mode > ctime_after_mode_change);

            // Restore `acl_v1` before testing rollback paths.
            set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1)
                .expect("restore acl_v1");
            let ctime_before_failures = node.entry.node.info().time_status_change;

            let fail_next_attr_set = |status: zx::Status| {
                state.nodes.lock().get_mut(&id).unwrap().attr_set_outcomes.push_back(Err(status));
            };
            let assert_rolled_back = |expected_acl: &PosixAcl| {
                assert_eq!(node.entry.node.info().mode, file_type | FileMode::from_bits(0o660));
                assert_eq!(node.entry.node.info().time_status_change, ctime_before_failures);
                assert_eq!(backing_access_acl(&state, id), Some(expected_acl.to_xattr()));
                state.reset_counts();
                assert_posix_acl(&current_task, &node, PosixAclKind::Access, Some(expected_acl));
                assert_eq!(state.xattr_get_count.load(Ordering::SeqCst), 0);
            };

            // Mode-preserving `set_xattr` failure (`ENOSPC` on `attr_set(MODE)`): propagates
            // `ENOSPC`, rolls back backing xattr to `acl_v1`, and leaves cached ACL + `ctime`
            // unchanged.
            fail_next_attr_set(zx::Status::NO_SPACE);
            assert_eq!(
                set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1_same_mode),
                error!(ENOSPC)
            );
            assert_rolled_back(&acl_v1);

            // Mode-preserving `remove_xattr` failure (`ENOSPC` on `attr_set(MODE)`): aborts
            // before removing backing xattr, leaving xattr, cache, and `ctime` intact.
            fail_next_attr_set(zx::Status::NO_SPACE);
            assert_eq!(
                node.entry.node.remove_xattr(
                    &current_task,
                    &node.mount,
                    PosixAclKind::Access.xattr_name(),
                ),
                error!(ENOSPC)
            );
            assert_rolled_back(&acl_v1);

            // `BaseNode::set_posix_acl` wiring (both `RemoteNode` and `RemoteSpecialNode`): when
            // `attr_set(0o640)` fails after `xattr_set(v2)` succeeds, `xattr_set_posix_acl` rolls
            // back backing xattr to `acl_v1` and keeps cache/mode consistent.
            fail_next_attr_set(zx::Status::IO);
            assert_eq!(
                set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v2),
                error!(EIO)
            );
            assert_rolled_back(&acl_v1);

            // `BaseNode::update_attributes_with_posix_acl` wiring: when `attr_set(0o600)` fails
            // after `xattr_set(masked)` succeeds, `xattr_sync_posix_acl_on_chmod` rolls back
            // backing xattr to `acl_v1` and preserves mode and cached ACL.
            fail_next_attr_set(zx::Status::IO);
            assert_eq!(
                node.entry.node.chmod(
                    &current_task,
                    &node.mount,
                    file_type | FileMode::from_bits(0o600)
                ),
                error!(EIO)
            );
            assert_rolled_back(&acl_v1);
        }
    })
    .await;
}

#[::fuchsia::test]
async fn test_posix_acl_remote_ctime_floor_prevents_regression_on_refresh() {
    spawn_kernel_and_run(async move |current_task| {
        let kernel = current_task.kernel();
        let state = AclTrackingFsState::new(VfsType::Fxfs);
        state.insert_node(104, mode!(IFREG, 0o600), false);
        // Seed backing `change_time` strictly ahead of `utc::utc_now()` so `chmod`/`utimensat`
        // and refreshes exercise the monotonic floor without regressing cached
        // `time_status_change`.
        let frozen_ctime_ns = utc::utc_now().into_nanos().saturating_add(3_600_000_000_000) as u64;
        {
            let mut nodes = state.nodes.lock();
            let node_state = nodes.get_mut(&104).unwrap();
            node_state.change_time = frozen_ctime_ns;
            node_state.freeze_change_time = true;
        }
        let (_fs, root) = mount_acl_tracking_fs(kernel, state.clone());

        let node = root
            .lookup_child(&current_task, &mut LookupContext::default(), "rollback_file".into())
            .expect("lookup test node");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64)
        );

        let acl_v1 = make_remote_test_acl(ACL_RW, 1000, ACL_RW, ACL_NONE, ACL_RW, ACL_NONE);
        let acl_v2 = make_remote_test_acl(ACL_RW, 2000, ACL_RW, ACL_NONE, ACL_RW, ACL_NONE);

        // Two back-to-back ACL writes while backing `change_time` stays frozen advance cached
        // `time_status_change` strictly monotonically without colliding.
        set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1).expect("set acl_v1");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 1)
        );

        set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v2).expect("set acl_v2");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 2)
        );

        // Refreshing node info from backing storage (`stat`) while backing `change_time` stays
        // frozen must not regress `time_status_change` below the monotonic floor (+2).
        let refreshed =
            node.entry.node.fetch_and_refresh_info(&current_task).expect("fetch_and_refresh_info");
        assert_eq!(
            refreshed.time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 2)
        );
        drop(refreshed);

        // A second `lookup_child` while `node` stays alive exercises `LookupFactory::get_node`'s
        // `clamp_ctime` path under `CacheMode::Uncached` and must preserve the floor (+2).
        let looked_up_again = root
            .lookup_child(&current_task, &mut LookupContext::default(), "rollback_file".into())
            .expect("second lookup test node");
        assert!(Arc::ptr_eq(&node.entry.node, &looked_up_again.entry.node));
        assert_eq!(
            looked_up_again.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 2)
        );
        drop(looked_up_again);

        let set_utimens = |node: &NamespaceNode, msg: &str| {
            node.entry
                .node
                .set_attributes(
                    &current_task,
                    &node.mount,
                    FsNodeAttributesUpdate {
                        atime: Some(UtcInstant::from_nanos(1234)),
                        mtime: Some(UtcInstant::from_nanos(5678)),
                        ..Default::default()
                    },
                )
                .expect(msg);
        };

        // Attribute updates (`chmod`, `utimensat`) must strictly advance cached
        // `time_status_change` above the monotonic floor (+2 -> +3 -> +4), preserve the raised
        // floor across `fetch_and_refresh_info`, and subsequent `set_xattr` / `remove_xattr`
        // mutations while `freeze_change_time` is still true must advance monotonically (+5 -> +6)
        // without regressing on refresh.
        node.entry
            .node
            .chmod(&current_task, &node.mount, mode!(IFREG, 0o640))
            .expect("chmod while change_time frozen");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 3)
        );
        assert_eq!(
            node.entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh after chmod while frozen")
                .time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 3)
        );
        set_utimens(&node, "utimens while change_time frozen");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 4)
        );
        set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v1)
            .expect("set acl_v1 after chmod/utimens while change_time frozen");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 5)
        );
        node.entry
            .node
            .remove_xattr(&current_task, &node.mount, PosixAclKind::Access.xattr_name())
            .expect("remove access acl while change_time frozen");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 6)
        );
        assert_eq!(
            node.entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh after remove_xattr while frozen")
                .time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 6)
        );
        assert_posix_acl(&current_task, &node, PosixAclKind::Access, None);

        // Once backing `change_time` advances past the floor, refresh observes the real timestamp.
        state.nodes.lock().get_mut(&104).unwrap().change_time = frozen_ctime_ns + 5_000;
        set_posix_acl(&current_task, &node, PosixAclKind::Access, &acl_v2)
            .expect("set acl_v2 after backing clock tick");
        assert_eq!(
            node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(frozen_ctime_ns as i64 + 5_000)
        );

        // Part 2: Backing clock behind `utc::utc_now()` (for example, Fuchsia backstop time or a
        // mock clock before real UTC starts). `chmod` and `utimensat` after `set_posix_acl` must
        // stay anchored in the backing clock domain (+1ns) instead of latching `utc::utc_now()`,
        // so subsequent real backing `change_time` updates remain immediately observable.
        let backstop_state = AclTrackingFsState::new(VfsType::Fxfs);
        backstop_state.insert_node(104, mode!(IFREG, 0o600), false);
        backstop_state.insert_node(105, mode!(IFIFO, 0o600), false);
        let backstop_ctime_ns: u64 = 1_000_000_000;
        {
            let mut nodes = backstop_state.nodes.lock();
            for id in [104u64, 105u64] {
                let node_state = nodes.get_mut(&id).unwrap();
                node_state.change_time = backstop_ctime_ns;
                node_state.freeze_change_time = true;
            }
        }
        let (_backstop_fs, backstop_root) = mount_acl_tracking_fs(kernel, backstop_state.clone());
        let backstop_node = backstop_root
            .lookup_child(&current_task, &mut LookupContext::default(), "rollback_file".into())
            .expect("lookup backstop file");
        set_posix_acl(&current_task, &backstop_node, PosixAclKind::Access, &acl_v1)
            .expect("set acl on backstop file");
        assert_eq!(
            backstop_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 1)
        );
        backstop_node
            .entry
            .node
            .chmod(&current_task, &backstop_node.mount, mode!(IFREG, 0o640))
            .expect("chmod on backstop file");
        assert_eq!(
            backstop_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 2)
        );
        set_utimens(&backstop_node, "utimens on backstop file");
        assert_eq!(
            backstop_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 3)
        );
        // Real Fxfs backing update (+5_000ns, still well behind `utc::utc_now()`) must not be
        // suppressed by a latched `utc::utc_now()` floor, and advances the floor so a subsequent
        // lagging unlocked refresh or backward backing clock step (+4_000ns) cannot regress it.
        backstop_state.nodes.lock().get_mut(&104).unwrap().change_time = backstop_ctime_ns + 5_000;
        assert_eq!(
            backstop_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh after backing update on backstop file")
                .time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 5_000)
        );
        backstop_state.nodes.lock().get_mut(&104).unwrap().change_time = backstop_ctime_ns + 4_000;
        backstop_node
            .entry
            .node
            .set_xattr(&current_task, &backstop_node.mount, "user.dirty".into(), b"1", XattrOp::Set)
            .expect("dirty info_state via non-ACL xattr");
        assert_eq!(
            backstop_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("lagging refresh must stay clamped at newer refreshed change_time")
                .time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 5_000)
        );

        // Part 3: Node with no prior `set_posix_acl` (e.g., cold lookup or `OnCreate` ACL):
        // `chmod` and `utimensat` while backing `change_time` stays frozen must still record the
        // monotonic floor so subsequent `fetch_and_refresh_info` calls cannot regress `ctime`.
        let cold_node = backstop_root
            .lookup_child(&current_task, &mut LookupContext::default(), "rollback_fifo".into())
            .expect("lookup cold backstop fifo");
        assert_eq!(
            cold_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64)
        );
        cold_node
            .entry
            .node
            .chmod(&current_task, &cold_node.mount, mode!(IFIFO, 0o640))
            .expect("chmod cold node without prior set_posix_acl");
        assert_eq!(
            cold_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 1)
        );
        assert_eq!(
            cold_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh cold node after chmod while frozen")
                .time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 1)
        );
        set_utimens(&cold_node, "utimens cold node without prior set_posix_acl");
        assert_eq!(
            cold_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 2)
        );
        assert_eq!(
            cold_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh cold node after utimens while frozen")
                .time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 2)
        );

        // Part 4: Newly created clean node from `Factory::create_file` seeds `ctime_floor` from
        // creation `immutable.change_time`, so a dirtying op + backward backing clock step without
        // any prior `stat()` or `set_posix_acl` cannot regress below creation `ctime`.
        let created_node = backstop_root
            .create_node(&current_task, "created_clean".into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create clean node");
        let created_id = created_node.entry.node.ino;
        assert_eq!(
            created_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("clean initial stat on created node")
                .time_status_change,
            UtcInstant::from_nanos(1_000)
        );
        backstop_state.nodes.lock().get_mut(&created_id).unwrap().change_time = 500;
        created_node
            .entry
            .node
            .set_xattr(&current_task, &created_node.mount, "user.dirty".into(), b"1", XattrOp::Set)
            .expect("dirty created node via non-ACL xattr");
        assert_eq!(
            created_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh created node after backward clock step")
                .time_status_change,
            UtcInstant::from_nanos(1_000)
        );

        // Part 5: Pre-seeded `info.time_status_change` (as used by `OverlayFs`'s
        // `with_seeded_upper_ctime`) is preserved across a concurrent `fetch_and_refresh_info`
        // when `ctime_floor != i64::MIN`, while `ctime_floor` itself only advances from refreshed
        // backing `change_time` (so rolling back the transient seed still observes real updates).
        created_node
            .entry
            .node
            .update_info(|info| info.time_status_change = UtcInstant::from_nanos(5_000));
        created_node
            .entry
            .node
            .set_xattr(&current_task, &created_node.mount, "user.seed".into(), b"1", XattrOp::Set)
            .expect("dirty pre-seeded node");
        assert_eq!(
            created_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh must preserve pre-seeded time_status_change")
                .time_status_change,
            UtcInstant::from_nanos(5_000)
        );
        created_node
            .entry
            .node
            .update_info(|info| info.time_status_change = UtcInstant::from_nanos(1_000));
        backstop_state.nodes.lock().get_mut(&created_id).unwrap().change_time = 1_500;
        created_node
            .entry
            .node
            .set_xattr(
                &current_task,
                &created_node.mount,
                "user.post_rollback".into(),
                b"1",
                XattrOp::Set,
            )
            .expect("dirty node after rolling back transient seed");
        assert_eq!(
            created_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh after rollback must reflect backing change_time, not seed")
                .time_status_change,
            UtcInstant::from_nanos(1_500)
        );

        // Part 6: Non-ACL writable `RemoteFs` mounts also update `ctime_floor` on attribute
        // mutations so same-tick `fetch_and_refresh_info` does not regress `+1ns` `ctime` bumps.
        let non_acl_state = AclTrackingFsState::new(VfsType::Memfs);
        non_acl_state.insert_node(104, mode!(IFREG, 0o600), false);
        {
            let mut nodes = non_acl_state.nodes.lock();
            let node_state = nodes.get_mut(&104).unwrap();
            node_state.change_time = backstop_ctime_ns;
            node_state.freeze_change_time = true;
        }
        let (non_acl_fs, non_acl_root) = mount_acl_tracking_fs(kernel, non_acl_state);
        assert!(!non_acl_fs.supports_posix_acl());
        let non_acl_node = non_acl_root
            .lookup_child(&current_task, &mut LookupContext::default(), "rollback_file".into())
            .expect("lookup non-ACL remote file");
        non_acl_node
            .entry
            .node
            .chmod(&current_task, &non_acl_node.mount, mode!(IFREG, 0o640))
            .expect("chmod on non-ACL remote file");
        assert_eq!(
            non_acl_node.entry.node.info().time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 1)
        );
        assert_eq!(
            non_acl_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("refresh non-ACL remote file after chmod while frozen")
                .time_status_change,
            UtcInstant::from_nanos(backstop_ctime_ns as i64 + 1)
        );
    })
    .await;
}
