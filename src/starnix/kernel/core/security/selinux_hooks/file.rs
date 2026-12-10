// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://github.com/rust-lang/rust/issues/39371): remove
#![allow(non_upper_case_globals)]

use super::bpf::{check_bpf_map_access, check_bpf_prog_access};
use super::{
    FileObjectOpenState, FileObjectState, FsNodeSidAndClass, NO_PERMISSIONS, NonPrivateFsNode,
    PermissionFlags, build_permission_check, check_permission, check_permissions,
    common_fs_node_permissions_from_flags, current_task_state, fs_node_effective_sid_and_class,
    has_file_ioctl_permission, has_file_permissions, is_internal_operation,
};
use crate::bpf::fs::BpfHandle;
use crate::mm::{Mapping, MappingNameRef, MappingOptions, MemoryManagerState, ProtectionFlags};
use crate::security::selinux_hooks::{
    ProcessPermission, check_self_permission, has_fs_node_permissions,
};
use crate::task::CurrentTask;
use crate::vfs::{FileHandle, FileObject};
use linux_uapi::{
    F_GETFL, F_GETSIG, F_SETFL, F_SETOWN, F_SETOWN_EX, F_SETSIG, FIBMAP, FIGETBSZ, FIOASYNC,
    FIOCLEX, FIONBIO, FIONCLEX, FIONREAD, FS_IOC_GETFLAGS, FS_IOC_GETVERSION, FS_IOC_SETFLAGS,
    FS_IOC_SETVERSION,
};
use selinux::{
    CommonFilePermission, CommonFilePermissionSet, CommonFsNodePermission, ForClass, FsNodeClass,
    MemProtectPermission, PolicyCap, SecurityId, SecurityServer,
};
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::restricted_aspace::RESTRICTED_ASPACE_BASE;
use starnix_uapi::user_address::UserAddress;
use std::ops::Range;
use std::sync::OnceLock;

/// Returns the security state for a new file object created by `current_task`.
pub(in crate::security) fn file_alloc_security(current_task: &CurrentTask) -> FileObjectState {
    FileObjectState {
        sid: current_task_state(current_task).current_sid,
        open_state: OnceLock::new(),
    }
}

/// Checks whether the `current_task` has the specified `permission_flags` to the `file`.
pub(in crate::security) fn file_permission(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: &FileObject,
    mut permission_flags: PermissionFlags,
) -> Result<(), Errno> {
    let current_sid = current_task_state(current_task).current_sid;
    let Some(fs_node) = NonPrivateFsNode::new(file.node()) else {
        // `file_open()` is not called for private nodes, so `open_state` is never populated and
        // no `FsNode` permissions apply. Only `fd { use }` is checked, which `has_file_permissions`
        // fast-paths when `current_sid` matches the `FileObject`'s SID.
        return has_file_permissions(
            &build_permission_check(current_task, security_server),
            current_task,
            current_sid,
            file,
            NO_PERMISSIONS,
            current_task.into(),
        );
    };

    let FsNodeSidAndClass { sid: node_sid, class } = fs_node_effective_sid_and_class(fs_node);

    // Fast-path: If the caller SID, `FsNode` SID, and policy sequence number all match the values
    // cached by `file_open()` (or lazily cached below for sockets) then access checks can be
    // skipped, because the caller's access to the `FsNode` has already been verified.
    let cached_open_state = file.security_state.state.open_state.get();
    if let Some(open_state) = cached_open_state {
        if file.security_state.state.sid == current_sid
            && open_state.node_sid == node_sid
            && open_state.policy_seqno == security_server.policy_seqno()
        {
            return Ok(());
        }
    }

    let file_flags = file.flags();
    // `WRITE` permission checks must distinguish between append-only and full write permissions.
    if permission_flags.contains(PermissionFlags::WRITE) && file_flags.contains(OpenFlags::APPEND) {
        permission_flags |= PermissionFlags::APPEND;
    }

    let permission_check = build_permission_check(current_task, security_server);
    has_file_permissions(
        &permission_check,
        current_task,
        current_sid,
        file,
        common_fs_node_permissions_from_flags(permission_flags),
        current_task.into(),
    )?;

    // Fast-path: Sockets are created without invoking `file_open()`, so `open_state` is initially
    // unset. On the first successful access by the creating domain, probe whether the socket's
    // open-flag permissions are cleanly granted (neither permissive nor `auditallow`) and populate
    // `open_state` so subsequent `read`/`write`/`writev` calls take the fast path above.
    if matches!(class, FsNodeClass::Socket(_))
        && file.security_state.state.sid == current_sid
        && cached_open_state.is_none()
        && !is_internal_operation(current_task)
    {
        // Capture the policy sequence number before validating access (alongside `node_sid` loaded
        // above), so a concurrent policy reload or node relabel fails safe (as in `file_open()`).
        let policy_seqno = security_server.policy_seqno();
        let permissions = common_fs_node_permissions_from_flags(file_flags.into()).for_class(class);
        let result = permission_check.has_permissions(current_sid, node_sid, permissions);
        if result.granted && result.audit_permissions(permissions.class()).is_none() {
            let _ = file
                .security_state
                .state
                .open_state
                .set(FileObjectOpenState { node_sid, policy_seqno });
        }
    }

    Ok(())
}

/// Checks whether `current_task` is allowed to open `file` backed by `fs_node`.
pub(in crate::security) fn file_open(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: &FileObject,
    fs_node: NonPrivateFsNode<'_>,
) -> Result<(), Errno> {
    if is_internal_operation(current_task) {
        return Ok(());
    }

    // Fast-path: To allow the fast-path optimization in `file_permission()` the caller's
    // access to the `file`'s underlying `FsNode` must be verified and the `FsNode` SID and policy
    // sequence number used for that verification stored in the `FileObjectState`.
    //
    // The `FsNode` SID and policy sequence number are captured before validating access, to
    // safeguard against concurrent re-labeling or policy re-loading:
    // - `FsNode` access is checked manually, rather than delegating to `has_fs_node_permissions()`,
    //   to ensure that the cached SID matches that for which access was validated.
    // - If the policy is re-loaded then subsequent `file_permission()` calls will observe the later
    //   sequence number and fail-safe by re-doing the check.
    let policy_version = security_server.policy_seqno();
    let FsNodeSidAndClass { sid: node_sid, class } = fs_node_effective_sid_and_class(fs_node);

    let current_sid = current_task_state(current_task).current_sid;
    // `file_alloc_security()` ws called by this task immediately before `file_open()`, so the
    // `FileObject` must be labeled with this task's SID.
    assert_eq!(current_sid, file.security_state.state.sid);

    let permission_check = build_permission_check(current_task, security_server);
    let audit_context = [current_task.into(), file.into()];

    // Fast-path: Verify that the caller currently has the required `FsNode` access, to allow the
    // fast-path in `file_permission()` to safely skip subsequent re-validation.
    let open_permissions = common_fs_node_permissions_from_flags(file.flags().into());
    let open_permissions = match class {
        FsNodeClass::File(file_class)
            if security_server.is_policycap_enabled(PolicyCap::OpenPerms) =>
        {
            (CommonFilePermissionSet::from(open_permissions) | CommonFilePermission::Open)
                .for_class(file_class)
        }
        _ => open_permissions.for_class(class),
    };
    if !open_permissions.is_empty() {
        check_permissions(
            &permission_check,
            current_task,
            current_sid,
            node_sid,
            open_permissions,
            (&audit_context).into(),
        )?;
    }

    // Fast-path: Cache the `FsNode` SID and policy sequence number for which access was validated.
    let open_state = FileObjectOpenState { node_sid, policy_seqno: policy_version };
    file.security_state.state.open_state.set(open_state).expect("file_open() called at most once");

    Ok(())
}

/// Returns whether the `current_task` can receive `file` via a socket IPC.
pub(in crate::security) fn file_receive(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    receiving_sid: SecurityId,
    file: &FileObject,
) -> Result<(), Errno> {
    let permission_check = build_permission_check(current_task, security_server);
    let permission_flags = file.flags().into();

    // BPF resources are wrapped into file descriptors for interaction with userspace,
    // but have a distinct set of permissions associated with the underlying objects rather
    // than on the `FsNode`.
    if let Some(bpf_handle) = file.downcast_file::<BpfHandle>() {
        has_file_permissions(
            &permission_check,
            current_task,
            receiving_sid,
            file,
            NO_PERMISSIONS,
            current_task.into(),
        )?;
        match *bpf_handle {
            BpfHandle::Map(map) => check_bpf_map_access(
                security_server,
                current_task,
                receiving_sid,
                &map.security_state,
                permission_flags,
            )?,
            BpfHandle::Program(prog) => check_bpf_prog_access(
                security_server,
                current_task,
                receiving_sid,
                &prog.security_state,
            )?,
            _ => {}
        }
        return Ok(());
    }

    has_file_permissions(
        &permission_check,
        current_task,
        receiving_sid,
        file,
        common_fs_node_permissions_from_flags(permission_flags),
        current_task.into(),
    )
}

/// Returns whether `current_task` can issue an ioctl to `file`.
pub(in crate::security) fn check_file_ioctl_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: &FileObject,
    request: u32,
) -> Result<(), Errno> {
    let permission_check = build_permission_check(current_task, security_server);
    let subject_sid = current_task_state(current_task).current_sid;
    match request {
        FIBMAP | FIONREAD | FIGETBSZ | FS_IOC_GETFLAGS | FS_IOC_GETVERSION => has_file_permissions(
            &permission_check,
            current_task,
            subject_sid,
            file,
            CommonFsNodePermission::GetAttr,
            current_task.into(),
        ),
        FS_IOC_SETFLAGS | FS_IOC_SETVERSION => has_file_permissions(
            &permission_check,
            current_task,
            subject_sid,
            file,
            CommonFsNodePermission::SetAttr,
            current_task.into(),
        ),
        FIONBIO | FIOASYNC => has_file_permissions(
            &permission_check,
            current_task,
            subject_sid,
            file,
            NO_PERMISSIONS,
            current_task.into(),
        ),
        FIOCLEX | FIONCLEX if security_server.is_policycap_enabled(PolicyCap::IoctlSkipCloexec) => {
            return Ok(());
        }
        _ => {
            // The ioctl command is the 2 least-significant bytes of `request`.
            let ioctl = request as u16;
            has_file_ioctl_permission(
                &permission_check,
                current_task,
                subject_sid,
                file,
                ioctl,
                current_task.into(),
            )
        }
    }
}

/// Returns whether `current_task` can perform a lock operation on the given `file`.
pub(in crate::security) fn check_file_lock_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: &FileObject,
) -> Result<(), Errno> {
    let permission_check = build_permission_check(current_task, security_server);
    let subject_sid = current_task_state(current_task).current_sid;
    has_file_permissions(
        &permission_check,
        current_task,
        subject_sid,
        file,
        CommonFsNodePermission::Lock,
        current_task.into(),
    )
}

/// This hook is called by the `fcntl` syscall. Returns whether `current_task` can perform
/// `fcntl_cmd` on the given file.
pub(in crate::security) fn check_file_fcntl_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: &FileObject,
    fcntl_cmd: u32,
    fcntl_arg: u64,
) -> Result<(), Errno> {
    let permission_check = build_permission_check(current_task, security_server);
    let subject_sid = current_task_state(current_task).current_sid;

    match fcntl_cmd {
        F_SETFL
            if file.flags().contains(OpenFlags::APPEND)
                && !OpenFlags::from_bits_truncate(fcntl_arg as u32).contains(OpenFlags::APPEND) =>
        {
            // If `O_APPEND` is being cleared then check the "write" permission in addition to
            // "fd { use }". Although the flag only affects files opened with the writable bit
            // set, the SELinux Test Suite validates that it is not possible to clear the
            // `O_APPEND` bit from an `O_RDONLY` file.
            has_file_permissions(
                &permission_check,
                current_task,
                subject_sid,
                file,
                CommonFsNodePermission::Write,
                current_task.into(),
            )
        }
        F_SETFL | F_GETFL | F_SETSIG | F_GETSIG | F_SETOWN | F_SETOWN_EX => has_file_permissions(
            &permission_check,
            current_task,
            subject_sid,
            file,
            NO_PERMISSIONS,
            current_task.into(),
        ),

        _ => Ok(()),
    }
}

/// Checks if the requested protection changes `prot` can be applied to `mapping`.
pub(in crate::security) fn file_mprotect(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    mm_state: &MemoryManagerState,
    mapping_range: &Range<UserAddress>,
    mapping: &Mapping,
    prot: ProtectionFlags,
) -> Result<(), Errno> {
    let mapping_options = mapping.flags().options();
    // Mappings with anonymous memory may be named after a file (only `/dev/zero` does this). They
    // are checked as anonymous mappings, rather than against the file's node: `ANONYMOUS` on a
    // file mapping means that the memory is never the file's content.
    let file_mapping = match mapping.name() {
        MappingNameRef::File(file) if !mapping_options.contains(MappingOptions::ANONYMOUS) => {
            Some(file)
        }
        _ => None,
    };
    if !mapping.can_exec() && prot.contains(ProtectionFlags::EXEC) {
        // `execheap` is checked when making executable a mapping contained within `[start_brk, brk]`.
        let is_heap = mm_state
            .brk_range()
            .is_some_and(|brk| mapping_range.start >= brk.start && mapping_range.end <= brk.end);
        // `execstack` is checked when making executable an anonymous mapping that is either the
        // stack of the initial thread or contains the calling thread's stack pointer.
        let is_stack = file_mapping.is_none() && {
            let stack_pointer = UserAddress::const_from(
                current_task.thread_state.registers.stack_pointer_register(),
            );
            let vma_range = mapping_range.start..=mapping_range.end;
            vma_range.contains(&mm_state.stack_start) || vma_range.contains(&stack_pointer)
        };

        if is_heap || is_stack {
            let permission =
                if is_heap { ProcessPermission::ExecHeap } else { ProcessPermission::ExecStack };
            let subject_sid = current_task_state(current_task).current_sid;
            check_self_permission(
                &build_permission_check(current_task, security_server),
                current_task,
                subject_sid,
                permission,
                current_task.into(),
            )?;
        } else if mapping.has_cow_modifications()
            && let Some(file) = file_mapping
            && let Some(node) = NonPrivateFsNode::new(file.node())
        {
            // `execmod` is checked when a private file mapping whose pages were modified via
            // copy-on-write (e.g. by text relocations) is made executable, unless the mapping is
            // within the heap, in which case only `execheap` is checked (the `execheap`,
            // `execstack`, and `execmod` checks are mutually exclusive, and `is_stack` requires a
            // non-file mapping). From the SELinux Notebook, "execmod: Make executable a file
            // mapping that has been modified by copy-on-write. (Text relocation)".
            let FsNodeSidAndClass { sid: object_sid, class } =
                fs_node_effective_sid_and_class(node);
            if let FsNodeClass::File(file_class) = class {
                let subject_sid = current_task_state(current_task).current_sid;
                let file_object = file.file();
                let audit_context = [current_task.into(), file_object.into(), node.into()];
                check_permission(
                    &build_permission_check(current_task, security_server),
                    current_task,
                    subject_sid,
                    object_sid,
                    CommonFilePermission::ExecMod.for_class(file_class),
                    (&audit_context).into(),
                )?;
            }
        }
    }
    let fs_node = file_mapping.and_then(|file| NonPrivateFsNode::new(file.node()));
    file_map_prot_check(security_server, current_task, fs_node, prot, mapping_options)?;
    Ok(())
}

/// Checks if `current_task` can mmap `file` or anonymous memory with the given `protection_flags`
/// and `mapping_options`.
pub(in crate::security) fn mmap_file(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    file: Option<&FileHandle>,
    protection_flags: ProtectionFlags,
    mapping_options: MappingOptions,
) -> Result<(), Errno> {
    if let Some(file) = file {
        let current_sid = current_task_state(current_task).current_sid;
        has_file_permissions(
            &build_permission_check(current_task, security_server),
            &current_task,
            current_sid,
            file,
            CommonFsNodePermission::Map,
            current_task.into(),
        )?;
    }
    let fs_node = file.and_then(|file| NonPrivateFsNode::new(file.node()));
    file_map_prot_check(security_server, current_task, fs_node, protection_flags, mapping_options)
}

/// Checks whether `current_task` is allowed to mmap memory at `addr`.
pub(in crate::security) fn mmap_addr(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    addr: UserAddress,
) -> Result<(), Errno> {
    if addr < UserAddress::from_ptr(RESTRICTED_ASPACE_BASE) {
        let current_sid = current_task_state(current_task).current_sid;
        check_self_permission(
            &build_permission_check(current_task, security_server),
            current_task,
            current_sid,
            MemProtectPermission::MmapZero,
            current_task.into(),
        )?;
    }
    Ok(())
}

/// Checks if `current_task` has the permission to set `prot` on a mapping
/// described by `mapping_options` potentially associated with `fs_node`.
fn file_map_prot_check(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    fs_node: Option<NonPrivateFsNode<'_>>,
    prot: ProtectionFlags,
    mapping_options: MappingOptions,
) -> Result<(), Errno> {
    // This function checks:
    // * `execmem` when mapping with `PROT_EXEC` without a non-private `fs_node` (anonymous
    //   mappings, private inodes, and non-file mappings such as ashmem).
    //   TODO(https://fxbug.dev/593123067): Track backing ashmem mappings with a labeled `FsNode` so
    //   `mmap_file()` and `file_mprotect()` enforce device/file checks (`chr_file`/`tmpfs` `execute`,
    //   `write`, and `execmod`) matching Linux instead of relying solely on `execmem`.
    // * `execmem` when mapping with `PROT_EXEC` a writable private mapping.
    // * `read` when mapping a file.
    // * `write` when mapping a shared file with `PROT_WRITE`.
    // * `execute` when mapping a file with `PROT_EXEC`.
    if prot.contains(ProtectionFlags::EXEC) {
        let anonymous_or_private_node = fs_node.is_none();
        let private_writable_mapping = !mapping_options.contains(MappingOptions::SHARED)
            && prot.contains(ProtectionFlags::WRITE);
        if anonymous_or_private_node || private_writable_mapping {
            let current_sid = current_task_state(current_task).current_sid;
            check_permission(
                &build_permission_check(current_task, security_server),
                current_task,
                current_sid,
                current_sid,
                ProcessPermission::ExecMem,
                current_task.into(),
            )?;
        }
    }

    if let Some(fs_node) = fs_node {
        let flags = {
            let mut flags: PermissionFlags = prot.into();
            // After mapping a file into memory you can read its content, so
            // the read permission needs to be checked.
            flags |= PermissionFlags::READ;
            if !mapping_options.contains(MappingOptions::SHARED) {
                // When mapping a file privately, the writes to the mapping
                // aren't propagated to the file, so there's no need to
                // check for the write permission.
                flags.remove(PermissionFlags::WRITE);
            }
            flags
        };
        let current_sid = current_task_state(current_task).current_sid;
        has_fs_node_permissions(
            &build_permission_check(current_task, security_server),
            current_task,
            current_sid,
            fs_node,
            flags,
            current_task.into(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::memory::MemoryObject;
    use crate::mm::{
        MappingBacking, MappingBackingMemory, MappingFlags, MappingMode, MappingName, PAGE_SIZE,
    };
    use crate::security::selinux_hooks::set_cached_sid;
    use crate::security::selinux_hooks::testing::{
        mutate_attrs_for_test, spawn_kernel_with_selinux_hooks_test_policy_and_run,
    };
    use crate::vfs::MemoryRegularFile;
    use crate::vfs::socket::{SocketDomain, SocketFile, SocketProtocol, SocketType};
    use starnix_uapi::error;
    use std::future::Future;
    use std::sync::Arc;

    const BINARY_POLICY: &[u8] = include_bytes!(
        "../../../../lib/selinux/testdata/policies/prebuilt/bounded_transition_policy"
    );
    const NO_EXECMEM_CONTEXT: &[u8] = b"test_u:test_r:bounded_t:s0";
    const UNCONFINED_CONTEXT: &[u8] = b"system_u:unconfined_r:unconfined_t:s0";

    fn spawn_kernel_with_bounded_transition_policy_and_run<F>(
        callback: F,
    ) -> impl Future<Output = ()>
    where
        F: FnOnce(&mut CurrentTask, &SecurityServer) + Send + Sync + 'static,
    {
        crate::testing::spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            security_server.set_enforcing(true);
            crate::security::selinuxfs_load_policy(current_task, BINARY_POLICY.to_vec())
                .expect("load policy");
            callback(current_task, security_server);
        })
    }

    fn set_current_sid(
        current_task: &CurrentTask,
        security_server: &SecurityServer,
        context: &[u8],
    ) -> SecurityId {
        let sid = security_server.security_context_to_sid(context.into()).unwrap();
        mutate_attrs_for_test(current_task, |attrs| {
            attrs.current_sid = sid;
        });
        sid
    }

    fn make_test_mapping(
        base: UserAddress,
        memory: Arc<MemoryObject>,
        options: MappingOptions,
        name: MappingName,
    ) -> Mapping {
        Mapping::with_name(
            MappingBacking::Memory(MappingBackingMemory::new(base, memory, 0)),
            MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                options,
            ),
            name,
            MappingMode::Eager,
        )
    }

    #[fuchsia::test]
    async fn file_mprotect_ashmem_requires_execmem() {
        spawn_kernel_with_bounded_transition_policy_and_run(|current_task, security_server| {
            let page_size = *PAGE_SIZE as usize;
            let base = UserAddress::from(0x10000);
            let range = base..(base + page_size).unwrap();
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap()));

            for options in [MappingOptions::SHARED, MappingOptions::empty()] {
                let mapping = make_test_mapping(
                    base,
                    memory.clone(),
                    options,
                    MappingName::Ashmem("region".into()),
                );

                // Without `execmem`, making an ashmem mapping executable via `mprotect()` is
                // denied even when `PROT_WRITE` is dropped and `ANONYMOUS` is not set.
                set_current_sid(current_task, security_server, NO_EXECMEM_CONTEXT);
                assert_eq!(
                    file_mprotect(
                        security_server,
                        current_task,
                        &mm.state.read(),
                        &range,
                        &mapping,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    ),
                    error!(EACCES),
                );
                assert_eq!(
                    file_mprotect(
                        security_server,
                        current_task,
                        &mm.state.read(),
                        &range,
                        &mapping,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                    ),
                    Ok(()),
                );

                // With `execmem`, making the same ashmem mapping executable succeeds.
                set_current_sid(current_task, security_server, UNCONFINED_CONTEXT);
                assert_eq!(
                    file_mprotect(
                        security_server,
                        current_task,
                        &mm.state.read(),
                        &range,
                        &mapping,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    ),
                    Ok(()),
                );
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn private_fs_node_mmap_and_mprotect_require_execmem() {
        spawn_kernel_with_bounded_transition_policy_and_run(|current_task, security_server| {
            let page_size = *PAGE_SIZE as usize;
            let base = UserAddress::from(0x10000);
            let range = base..(base + page_size).unwrap();
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap()));

            set_current_sid(current_task, security_server, NO_EXECMEM_CONTEXT);
            let private_file = MemoryRegularFile::new_private_file(
                current_task,
                memory.clone(),
                OpenFlags::RDWR,
                "[test_private]",
            );
            assert!(NonPrivateFsNode::new(private_file.node()).is_none());

            for options in [MappingOptions::SHARED, MappingOptions::empty()] {
                assert_eq!(
                    mmap_file(
                        security_server,
                        current_task,
                        Some(&private_file),
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                        options,
                    ),
                    error!(EACCES),
                );
                assert_eq!(
                    mmap_file(
                        security_server,
                        current_task,
                        Some(&private_file),
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        options,
                    ),
                    Ok(()),
                );

                let mapping = make_test_mapping(
                    base,
                    memory.clone(),
                    options,
                    MappingName::File(private_file.to_mapping(None).unwrap()),
                );
                assert_eq!(
                    file_mprotect(
                        security_server,
                        current_task,
                        &mm.state.read(),
                        &range,
                        &mapping,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    ),
                    error!(EACCES),
                );
            }

            set_current_sid(current_task, security_server, UNCONFINED_CONTEXT);
            // Create a fresh file under `UNCONFINED_CONTEXT` so `FileObjectState::sid` matches
            // `UNCONFINED_CONTEXT` and `mmap_file()` does not fail the `fd { use }` check against
            // `bounded_t`, which lacks `file_like_a` in `bounded_transition_policy`.
            let unconfined_private_file = MemoryRegularFile::new_private_file(
                current_task,
                memory.clone(),
                OpenFlags::RDWR,
                "[test_private_unconfined]",
            );
            for options in [MappingOptions::SHARED, MappingOptions::empty()] {
                assert_eq!(
                    mmap_file(
                        security_server,
                        current_task,
                        Some(&unconfined_private_file),
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                        options,
                    ),
                    Ok(()),
                );
                let mapping = make_test_mapping(
                    base,
                    memory.clone(),
                    options,
                    MappingName::File(unconfined_private_file.to_mapping(None).unwrap()),
                );
                assert_eq!(
                    file_mprotect(
                        security_server,
                        current_task,
                        &mm.state.read(),
                        &range,
                        &mapping,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    ),
                    Ok(()),
                );
            }
        })
        .await;
    }

    fn create_test_socket(current_task: &CurrentTask, open_flags: OpenFlags) -> FileHandle {
        SocketFile::new_socket(
            current_task,
            SocketDomain::Unix,
            SocketType::Stream,
            open_flags,
            SocketProtocol::IP,
            /* kernel_private = */ false,
        )
        .expect("failed to create socket")
    }

    #[fuchsia::test]
    async fn file_permission_caches_open_state_for_creator_socket() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|current_task, security_server| {
            let check = |file: &FileHandle, flags| {
                file_permission(security_server, current_task, file, flags)
            };
            let policy_seqno = security_server.policy_seqno();

            // `test_socket_rw_t` grants `{ create read write }` (without `append`), which matches
            // `OpenFlags::RDWR` and populates `open_state` on first access.
            let rw_sid =
                set_current_sid(current_task, security_server, b"u:object_r:test_socket_rw_t:s0");
            let denied_sid = security_server
                .security_context_to_sid(b"u:object_r:test_socket_create_yes_t:s0".into())
                .unwrap();

            let socket_file = create_test_socket(current_task, OpenFlags::RDWR);
            assert_eq!(socket_file.security_state.state.open_state.get(), None);
            assert_eq!(check(&socket_file, PermissionFlags::WRITE), Ok(()));
            assert_eq!(
                socket_file.security_state.state.open_state.get(),
                Some(&FileObjectOpenState { node_sid: rw_sid, policy_seqno })
            );

            // Subsequent checks by the creator hit the cached fast path; relabeling invalidates it.
            assert_eq!(check(&socket_file, PermissionFlags::READ), Ok(()));
            set_cached_sid(NonPrivateFsNode::new(socket_file.node()).unwrap(), denied_sid);
            assert_eq!(check(&socket_file, PermissionFlags::WRITE), error!(EACCES));

            // A `WRONLY` socket only requires `write` to cache `open_state`.
            let write_only_sid = set_current_sid(
                current_task,
                security_server,
                b"u:object_r:test_socket_write_only_t:s0",
            );
            let wronly_socket = create_test_socket(current_task, OpenFlags::WRONLY);
            assert_eq!(check(&wronly_socket, PermissionFlags::WRITE), Ok(()));
            assert_eq!(
                wronly_socket.security_state.state.open_state.get(),
                Some(&FileObjectOpenState { node_sid: write_only_sid, policy_seqno })
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn file_permission_does_not_cache_ineligible_socket() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|current_task, security_server| {
            let check = |file: &FileHandle, flags| {
                file_permission(security_server, current_task, file, flags)
            };

            // Partial permissions: `test_socket_write_only_t` lacks `read`, so an `RDWR` socket
            // must not cache `open_state` on `WRITE`.
            set_current_sid(
                current_task,
                security_server,
                b"u:object_r:test_socket_write_only_t:s0",
            );
            let partial_socket = create_test_socket(current_task, OpenFlags::RDWR);
            assert_eq!(check(&partial_socket, PermissionFlags::WRITE), Ok(()));
            assert_eq!(partial_socket.security_state.state.open_state.get(), None);
            assert_eq!(check(&partial_socket, PermissionFlags::READ), error!(EACCES));

            // `auditallow`: `test_socket_auditallow_t` audits `read`, so an unaudited `WRITE` on an
            // `RDWR` socket must still decline to cache `open_state`.
            set_current_sid(
                current_task,
                security_server,
                b"u:object_r:test_socket_auditallow_t:s0",
            );
            let auditallow_socket = create_test_socket(current_task, OpenFlags::RDWR);
            assert_eq!(check(&auditallow_socket, PermissionFlags::WRITE), Ok(()));
            assert_eq!(auditallow_socket.security_state.state.open_state.get(), None);

            // Permissive denial: access granted only because SELinux is permissive must not cache
            // `open_state`, so switching back to enforcing denies subsequent access.
            security_server.set_enforcing(false);
            set_current_sid(
                current_task,
                security_server,
                b"u:object_r:test_socket_create_yes_t:s0",
            );
            let permissive_socket = create_test_socket(current_task, OpenFlags::RDWR);
            assert_eq!(check(&permissive_socket, PermissionFlags::WRITE), Ok(()));
            assert_eq!(permissive_socket.security_state.state.open_state.get(), None);
            security_server.set_enforcing(true);
            assert_eq!(check(&permissive_socket, PermissionFlags::WRITE), error!(EACCES));

            // Cross-domain caller: a peer with `read`/`write` access must not populate `open_state`
            // for a socket created by a domain that lacks `read`/`write`.
            let cross_domain_socket = create_test_socket(current_task, OpenFlags::RDWR);
            set_current_sid(current_task, security_server, b"u:object_r:test_socket_peer_rw_t:s0");
            assert_eq!(check(&cross_domain_socket, PermissionFlags::WRITE), Ok(()));
            assert_eq!(cross_domain_socket.security_state.state.open_state.get(), None);
            set_current_sid(
                current_task,
                security_server,
                b"u:object_r:test_socket_create_yes_t:s0",
            );
            assert_eq!(check(&cross_domain_socket, PermissionFlags::WRITE), error!(EACCES));
        })
        .await;
    }
}
