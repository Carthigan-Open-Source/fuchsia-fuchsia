// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fs_args::MountParams;
use fuchsia_rcu::RcuReadScope;
use starnix_core::mm::MemoryAccessorExt;
use starnix_core::security;
use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace_if};
use starnix_core::vfs::syscalls::{LookupFlags, lookup_at};
use starnix_core::vfs::{
    FdNumber, FileSystemOptions, FsContext, Mount, NamespaceNode, WhatToMount,
};
use starnix_logging::{log_trace, track_stub};
use starnix_uapi::arc_key::PtrKey;
use starnix_uapi::auth::CAP_SYS_ADMIN;
use starnix_uapi::errors::Errno;
use starnix_uapi::mount_flags::MountFlags;
use starnix_uapi::unmount_flags::UnmountFlags;
use starnix_uapi::user_address::UserCString;
use starnix_uapi::{errno, error};
use std::collections::HashSet;
use std::sync::Arc;

pub fn sys_mount(
    current_task: &CurrentTask,
    source_addr: UserCString,
    target_addr: UserCString,
    filesystemtype_addr: UserCString,
    flags: u32,
    data_addr: UserCString,
) -> Result<(), Errno> {
    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    let flags = MountFlags::from_bits(flags).ok_or_else(|| {
        track_stub!(
            TODO("https://fxbug.dev/322875327"),
            "mount unknown flags",
            flags & !MountFlags::from_bits_truncate(flags).bits()
        );
        errno!(EINVAL)
    })?;

    let target = lookup_at(current_task, FdNumber::AT_FDCWD, target_addr, LookupFlags::default())?;

    security::sb_mount(current_task, &target, flags)?;

    if flags.contains(MountFlags::REMOUNT) {
        do_mount_remount(current_task, target, flags, data_addr)
    } else if flags.contains(MountFlags::BIND) {
        do_mount_bind(current_task, source_addr, target, flags)
    } else if flags.intersects(MountFlags::SHARED | MountFlags::PRIVATE | MountFlags::DOWNSTREAM) {
        do_mount_change_propagation_type(current_task, target, flags)
    } else if flags.contains(MountFlags::MOVE) {
        do_mount_move(current_task, source_addr, target)
    } else {
        do_mount_create(current_task, source_addr, target, filesystemtype_addr, data_addr, flags)
    }
}

fn do_mount_remount(
    current_task: &CurrentTask,
    target: NamespaceNode,
    flags: MountFlags,
    data_addr: UserCString,
) -> Result<(), Errno> {
    let mount = target.mount_if_root()?;
    // Prevent a detached mount from being modified via any lingering file descriptors to it.
    // Drop `mounts_lock()` immediately so the spinlock is not held across user-memory reads,
    // LSM hooks, or filesystem reconfiguration.
    if mount.is_detached(&current_task.kernel().mounts_lock()) {
        return error!(EINVAL);
    }

    let data = current_task.read_path_if_non_null(data_addr)?;
    let mut mount_params = MountParams::parse(data.as_ref())?;
    let mount_options = security::sb_eat_lsm_opts(current_task.kernel(), &mut mount_params)?;

    // From <https://man7.org/linux/man-pages/man2/mount.2.html>
    //
    //   Since Linux 2.6.26, the MS_REMOUNT flag can be used with MS_BIND
    //   to modify only the per-mount-point flags.  This is particularly
    //   useful for setting or clearing the "read-only" flag on a mount
    //   without changing the underlying filesystem.
    if flags.contains(MountFlags::BIND) {
        mount.update_flags(flags.mountpoint_flags())?;
    } else {
        // Non-bind remounts update both the underlying filesystem and this mount's flags.
        security::sb_remount(current_task, &mount, mount_options)?;
        mount.reconfigure(current_task, flags, &mount_params)?;
    }

    Ok(())
}

fn do_mount_bind(
    current_task: &CurrentTask,
    source_addr: UserCString,
    target: NamespaceNode,
    flags: MountFlags,
) -> Result<(), Errno> {
    let source = lookup_at(current_task, FdNumber::AT_FDCWD, source_addr, LookupFlags::default())?;
    log_trace!(
        source:% = source.path(&current_task.fs()),
        target:% = target.path(&current_task.fs()),
        flags:?;
        "do_mount_bind",
    );
    target.mount(WhatToMount::Bind(source), flags.mountpoint_flags())
}

fn do_mount_change_propagation_type(
    current_task: &CurrentTask,
    target: NamespaceNode,
    flags: MountFlags,
) -> Result<(), Errno> {
    log_trace!(
        target:% = target.path(&current_task.fs()),
        flags:?;
        "do_mount_change_propagation_type",
    );

    // Flag validation. Of the three propagation type flags, exactly one must be passed. The only
    // valid flags other than propagation type are MS_SILENT and MS_REC.
    //
    // Use if statements to find the first propagation type flag, then check for valid flags using
    // only the first propagation flag and MS_REC / MS_SILENT as valid flags.
    let propagation_flag = if flags.contains(MountFlags::SHARED) {
        MountFlags::SHARED
    } else if flags.contains(MountFlags::PRIVATE) {
        MountFlags::PRIVATE
    } else if flags.contains(MountFlags::DOWNSTREAM) {
        MountFlags::DOWNSTREAM
    } else {
        return error!(EINVAL);
    };
    if flags.intersects(!(propagation_flag | MountFlags::REC | MountFlags::SILENT)) {
        return error!(EINVAL);
    }

    let mount = target.mount_if_root()?;
    let mounts_guard = current_task.kernel().mounts_lock();
    mount.change_propagation(&mounts_guard, propagation_flag, flags.contains(MountFlags::REC));
    Ok(())
}

fn do_mount_move(
    current_task: &CurrentTask,
    source_addr: UserCString,
    target: NamespaceNode,
) -> Result<(), Errno> {
    let source = lookup_at(current_task, FdNumber::AT_FDCWD, source_addr, LookupFlags::default())?;
    let source_mount = source.mount_if_root()?;
    // A target node may not have a mount point if it's an anonymous node. Modern Linux (6.15+)
    // returns ENOENT in this case, rather than the more intuitive EINVAL.
    let target_mount = target.mount.as_ref().ok_or_else(|| errno!(ENOENT))?;
    Mount::move_mount(source_mount, target_mount, &target.entry)
}

fn do_mount_create(
    current_task: &CurrentTask,
    source_addr: UserCString,
    target: NamespaceNode,
    filesystemtype_addr: UserCString,
    data_addr: UserCString,
    flags: MountFlags,
) -> Result<(), Errno> {
    let source = current_task.read_path_if_non_null(source_addr)?;
    let fs_type = current_task.read_path(filesystemtype_addr)?;
    let data = current_task.read_path_if_non_null(data_addr)?;
    log_trace!(
        source:%,
        target:% = target.path(&current_task.fs()),
        fs_type:%,
        data:%;
        "do_mount_create",
    );

    let options = FileSystemOptions {
        source: source.into(),
        flags: flags.file_system_flags().into(),
        params: MountParams::parse(data.as_ref())?,
    };

    let fs = current_task.create_filesystem(fs_type.as_ref(), options)?;
    confirm_fs_syscall_trace_if(|| fs.is_storage_backed());

    security::sb_kern_mount(current_task, &fs)?;
    target.mount(WhatToMount::Fs(fs), flags.mountpoint_flags())
}

pub fn sys_umount2(
    current_task: &CurrentTask,
    target_addr: UserCString,
    flags: u32,
) -> Result<(), Errno> {
    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    let unmount_flags = UnmountFlags::from_bits(flags).ok_or_else(|| {
        track_stub!(
            TODO("https://fxbug.dev/322875327"),
            "unmount unknown flags",
            flags & !UnmountFlags::from_bits_truncate(flags).bits()
        );
        errno!(EINVAL)
    })?;

    if unmount_flags.contains(UnmountFlags::EXPIRE)
        && (unmount_flags.contains(UnmountFlags::FORCE)
            || unmount_flags.contains(UnmountFlags::DETACH))
    {
        return error!(EINVAL);
    }

    let lookup_flags = if unmount_flags.contains(UnmountFlags::NOFOLLOW) {
        LookupFlags::no_follow()
    } else {
        LookupFlags::default()
    };
    // Enter any stacked mounts on `target` before resolving the concrete `Mount` and evaluating
    // `sb_umount`, because components such as `.`, `..`, and `/` do not enter overmounts during
    // `lookup_at()`. `NamespaceNode::unmount()` then unmounts that exact `Mount` without
    // re-entering any mount stacked concurrently after the LSM check.
    let target =
        lookup_at(current_task, FdNumber::AT_FDCWD, target_addr, lookup_flags)?.enter_mount();
    let mount = target.mount_if_root()?;

    security::sb_umount(current_task, mount, unmount_flags)?;

    target.unmount(unmount_flags)
}

pub fn sys_pivot_root(
    current_task: &CurrentTask,
    new_root_addr: UserCString,
    put_old_addr: UserCString,
) -> Result<(), Errno> {
    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    let new_root =
        lookup_at(current_task, FdNumber::AT_FDCWD, new_root_addr, LookupFlags::directory())?;
    let put_old =
        lookup_at(current_task, FdNumber::AT_FDCWD, put_old_addr, LookupFlags::directory())?;

    let old_root = current_task.fs().root();
    let namespace = current_task.fs().namespace();

    namespace.pivot_root(&old_root, &new_root, &put_old)?;

    let mut seen_fs = HashSet::<PtrKey<FsContext>>::new();
    let current_fs = current_task.fs();
    current_fs.update_root_after_pivot(&old_root, &new_root);
    seen_fs.insert(PtrKey::from(&*current_fs));

    let mut target_fs = Vec::new();
    let scope = RcuReadScope::new();
    let thread_groups = current_task.kernel().pids.get_thread_groups(&scope);
    // Note: There is a race condition here if another task forks without CLONE_FS
    // concurrently with pivot_root. The child's FsContext may be initialized with
    // `old_root` before being registered in `pids`, and if this loop does not observe
    // the new task, its root will not be updated. Linux has a similar race condition
    // when tasks are created concurrently with pivot_root.
    for tg in thread_groups {
        for task in tg.read().tasks() {
            if let Ok(task_fs) = task.fs() {
                if Arc::ptr_eq(&task_fs.namespace(), &namespace) {
                    if seen_fs.insert(PtrKey::from(&*task_fs)) {
                        target_fs.push(task_fs);
                    }
                }
            }
        }
    }

    for fs in target_fs {
        fs.update_root_after_pivot(&old_root, &new_root);
    }

    Ok(())
}
