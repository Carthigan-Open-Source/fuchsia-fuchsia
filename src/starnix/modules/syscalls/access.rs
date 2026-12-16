// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace_if};
use starnix_core::vfs::syscalls::{LookupFlags, lookup_at};
use starnix_core::vfs::{AccessCheck, FdNumber};
use starnix_uapi::auth::{Capabilities, Credentials, SecureBits};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode};
#[cfg(target_arch = "x86_64")]
use starnix_uapi::gid_t;
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::user_address::UserCString;
use starnix_uapi::{AT_EACCESS, AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, uid_t};

pub fn sys_faccessat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    mode: u32,
) -> Result<(), Errno> {
    sys_faccessat2(current_task, dir_fd, user_path, mode, 0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_access(
    current_task: &CurrentTask,
    user_path: UserCString,
    mode: u32,
) -> Result<(), Errno> {
    sys_faccessat(current_task, FdNumber::AT_FDCWD, user_path, mode)
}

/// Returns the credentials with which `access(2)`, and `faccessat(2)` without `AT_EACCESS`, look up
/// the path and check access, or `None` if they are equal to `creds` and need not be installed.
///
/// From <https://man7.org/linux/man-pages/man2/access.2.html>:
///
///   The check is done using the calling process's real UID and GID, rather than the effective
///   IDs as is done when actually attempting an operation (e.g., open(2)) on the file.
///   Similarly, for the root user, the check uses the set of permitted capabilities rather than
///   the set of effective capabilities; and for non-root users, the check uses an empty set of
///   capabilities.
///
/// As on Linux, the capabilities are left unchanged if `SECBIT_NO_SETUID_FIXUP` is set. Credentials
/// that already have these values are detected without cloning them.
fn access_check_creds(creds: &Credentials) -> Option<Credentials> {
    let (fsuid, fsgid) = (creds.uid, creds.gid);
    let cap_effective = if creds.securebits.contains(SecureBits::NO_SETUID_FIXUP) {
        creds.cap_effective
    } else if creds.uid == 0 {
        creds.cap_permitted
    } else {
        Capabilities::empty()
    };
    if (creds.fsuid, creds.fsgid, creds.cap_effective) == (fsuid, fsgid, cap_effective) {
        return None;
    }
    Some(Credentials { fsuid, fsgid, cap_effective, ..creds.clone() })
}

pub fn sys_faccessat2(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    mode: u32,
    flags: u32,
) -> Result<(), Errno> {
    let access_check = || {
        let mode = Access::try_from(mode)?;
        let lookup_flags = LookupFlags::from_bits(flags, AT_SYMLINK_NOFOLLOW | AT_EACCESS)?;
        let name = lookup_at(current_task, dir_fd, user_path, lookup_flags)?;
        name.check_access(current_task, AccessCheck::for_access(mode))
    };
    // Unless `AT_EACCESS` is set, look up and check access with the real UID & GID; see
    // `access_check_creds()`.
    let override_creds = if flags & AT_EACCESS == 0 {
        access_check_creds(&current_task.current_creds())
    } else {
        None
    };
    match override_creds {
        Some(creds) => current_task.override_creds(creds.into(), access_check),
        None => access_check(),
    }
}

pub fn sys_fchmod(current_task: &CurrentTask, fd: FdNumber, mode: FileMode) -> Result<(), Errno> {
    // Remove the filetype from the mode.
    let mode = mode & FileMode::PERMISSIONS;
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.name.entry.node.chmod(current_task, &file.name.mount, mode)?;
    file.name.entry.notify_ignoring_excl_unlink(InotifyMask::ATTRIB);
    Ok(())
}

pub fn sys_fchmodat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    mode: FileMode,
) -> Result<(), Errno> {
    // Remove the filetype from the mode.
    let mode = mode & FileMode::PERMISSIONS;
    let name = lookup_at(current_task, dir_fd, user_path, LookupFlags::default())?;
    name.entry.node.chmod(current_task, &name.mount, mode)?;
    name.entry.notify_ignoring_excl_unlink(InotifyMask::ATTRIB);
    Ok(())
}

#[cfg(target_arch = "x86_64")]
pub fn sys_chmod(
    current_task: &CurrentTask,
    user_path: UserCString,
    mode: FileMode,
) -> Result<(), Errno> {
    sys_fchmodat(current_task, FdNumber::AT_FDCWD, user_path, mode)
}

fn maybe_uid(id: u32) -> Option<uid_t> {
    if id == u32::MAX { None } else { Some(id) }
}

pub fn sys_fchown(
    current_task: &CurrentTask,
    fd: FdNumber,
    owner: u32,
    group: u32,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.name.entry.node.chown(
        current_task,
        &file.name.mount,
        maybe_uid(owner),
        maybe_uid(group),
    )?;
    file.name.entry.notify_ignoring_excl_unlink(InotifyMask::ATTRIB);
    Ok(())
}

pub fn sys_fchownat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    owner: u32,
    group: u32,
    flags: u32,
) -> Result<(), Errno> {
    let flags = LookupFlags::from_bits(flags, AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW)?;
    let name = lookup_at(current_task, dir_fd, user_path, flags)?;
    name.entry.node.chown(current_task, &name.mount, maybe_uid(owner), maybe_uid(group))?;
    name.entry.notify_ignoring_excl_unlink(InotifyMask::ATTRIB);
    Ok(())
}

#[cfg(target_arch = "x86_64")]
pub fn sys_chown(
    current_task: &CurrentTask,
    user_path: UserCString,
    owner: uid_t,
    group: gid_t,
) -> Result<(), Errno> {
    sys_fchownat(current_task, FdNumber::AT_FDCWD, user_path, owner, group, 0)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_lchown(
    current_task: &CurrentTask,
    user_path: UserCString,
    owner: uid_t,
    group: gid_t,
) -> Result<(), Errno> {
    sys_fchownat(current_task, FdNumber::AT_FDCWD, user_path, owner, group, AT_SYMLINK_NOFOLLOW)
}

pub fn sys_umask(current_task: &CurrentTask, umask: FileMode) -> Result<FileMode, Errno> {
    Ok(current_task.fs().set_umask(umask))
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_uapi::auth::CAP_DAC_OVERRIDE;

    #[::fuchsia::test]
    fn test_access_check_creds_skips_noop_override() {
        // A non-root task whose filesystem IDs are its real IDs needs no override if it has no
        // effective capabilities, even if it has permitted ones. Neither does root whose effective
        // capabilities are its permitted capabilities, even if those are reduced.
        assert!(access_check_creds(&Credentials::with_ids(1000, 1001)).is_none());
        let creds =
            Credentials { cap_permitted: CAP_DAC_OVERRIDE, ..Credentials::with_ids(1000, 1001) };
        assert!(access_check_creds(&creds).is_none());
        assert!(access_check_creds(&Credentials::with_ids(0, 0)).is_none());
        let creds = Credentials {
            cap_permitted: CAP_DAC_OVERRIDE,
            cap_effective: CAP_DAC_OVERRIDE,
            ..Credentials::with_ids(0, 0)
        };
        assert!(access_check_creds(&creds).is_none());
    }

    #[::fuchsia::test]
    fn test_access_check_creds_uses_real_ids() {
        // Other filesystem IDs are replaced with the real IDs, also if only one of them differs.
        let creds = Credentials { fsuid: 2000, fsgid: 2001, ..Credentials::with_ids(1000, 1001) };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.uid, access_creds.gid), (1000, 1001));
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
        assert_eq!(access_creds.cap_effective, Capabilities::empty());
        let creds = Credentials { fsuid: 2000, ..Credentials::with_ids(1000, 1001) };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
        let creds = Credentials { fsgid: 2001, ..Credentials::with_ids(1000, 1001) };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
    }

    #[::fuchsia::test]
    fn test_access_check_creds_adjusts_capabilities() {
        // A non-root task checks access without its effective capabilities.
        let creds = Credentials {
            cap_permitted: CAP_DAC_OVERRIDE,
            cap_effective: CAP_DAC_OVERRIDE,
            ..Credentials::with_ids(1000, 1001)
        };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
        assert_eq!(access_creds.cap_effective, Capabilities::empty());
        assert_eq!(access_creds.cap_permitted, CAP_DAC_OVERRIDE);

        // Root checks access with its permitted capabilities.
        let creds =
            Credentials { cap_effective: Capabilities::empty(), ..Credentials::with_ids(0, 0) };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!(access_creds.cap_effective, creds.cap_permitted);
    }

    #[::fuchsia::test]
    fn test_access_check_creds_keeps_capabilities_with_no_setuid_fixup() {
        // With `SECBIT_NO_SETUID_FIXUP`, the effective capabilities are kept, so a non-root task
        // with effective capabilities and root without them need no override...
        let creds = Credentials {
            cap_permitted: CAP_DAC_OVERRIDE,
            cap_effective: CAP_DAC_OVERRIDE,
            securebits: SecureBits::NO_SETUID_FIXUP,
            ..Credentials::with_ids(1000, 1001)
        };
        assert!(access_check_creds(&creds).is_none());
        let creds = Credentials {
            cap_effective: Capabilities::empty(),
            securebits: SecureBits::NO_SETUID_FIXUP,
            ..Credentials::with_ids(0, 0)
        };
        assert!(access_check_creds(&creds).is_none());

        // ... and only the filesystem IDs are replaced.
        let creds = Credentials {
            fsuid: 2000,
            cap_permitted: CAP_DAC_OVERRIDE,
            cap_effective: CAP_DAC_OVERRIDE,
            securebits: SecureBits::NO_SETUID_FIXUP,
            ..Credentials::with_ids(1000, 1001)
        };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
        assert_eq!(access_creds.cap_effective, CAP_DAC_OVERRIDE);
    }

    #[::fuchsia::test]
    fn test_access_check_creds_setuid_root_program() {
        // A set-user-ID-root program checks access as its real user, without capabilities. Its
        // other IDs, capability sets and supplementary groups are kept.
        let creds = Credentials {
            euid: 0,
            saved_uid: 0,
            fsuid: 0,
            cap_permitted: Capabilities::all(),
            cap_effective: Capabilities::all(),
            groups: vec![3003],
            ..Credentials::with_ids(1000, 1001)
        };
        let access_creds = access_check_creds(&creds).expect("override needed");
        assert_eq!((access_creds.fsuid, access_creds.fsgid), (1000, 1001));
        assert_eq!(access_creds.cap_effective, Capabilities::empty());
        assert_eq!((access_creds.uid, access_creds.gid), (1000, 1001));
        assert_eq!((access_creds.euid, access_creds.egid), (0, 1001));
        assert_eq!((access_creds.saved_uid, access_creds.saved_gid), (0, 1001));
        assert_eq!(access_creds.cap_permitted, Capabilities::all());
        assert_eq!(access_creds.groups, vec![3003]);
    }
}
