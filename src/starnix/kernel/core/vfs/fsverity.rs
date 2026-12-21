// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::MemoryAccessorExt;
use crate::task::CurrentTask;
use mundane::hash::{Digest, Hasher, Sha256, Sha512};
use num_derive::FromPrimitive;
use num_traits::FromPrimitive;
use starnix_logging::track_stub;
use starnix_uapi::errors::Errno;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    FS_VERITY_HASH_ALG_SHA256, FS_VERITY_HASH_ALG_SHA512, errno, error, fsverity_descriptor,
    fsverity_enable_arg, fsverity_read_metadata_arg,
};
use zerocopy::IntoBytes;

#[derive(Copy, Clone, Debug, Eq, FromPrimitive, PartialEq)]
enum HashAlgorithm {
    SHA256 = FS_VERITY_HASH_ALG_SHA256 as isize,
    SHA512 = FS_VERITY_HASH_ALG_SHA512 as isize,
}

/// Create a new fsverity_descriptor from the ioctl `enable_verity`.
/// Copies salt and signature from the given user tasks memory space.
fn fsverity_descriptor_from_enable_arg(
    current_task: &CurrentTask,
    filesystem_block_size: u32,
    src: &fsverity_enable_arg,
) -> Result<fsverity_descriptor, Errno> {
    if src.version != 1 {
        return error!(EINVAL);
    }
    // block_size must be a power of 2 in [1024,min(page_size, filesystem_block_size)].
    if src.block_size.count_ones() != 1
        || src.block_size < 1024
        || src.block_size > std::cmp::min(4096, filesystem_block_size)
    {
        return error!(EINVAL);
    }
    if src.hash_algorithm != FS_VERITY_HASH_ALG_SHA256
        && src.hash_algorithm != FS_VERITY_HASH_ALG_SHA512
    {
        return error!(ENOTSUP);
    }
    if src.salt_size > 32 {
        return error!(EINVAL);
    }
    if src.sig_size > 0 {
        // TODO(https://fxbug.dev/302620572) Under linux, signatures are supported up to 16128 bytes.
        // We don't support these currently.
        track_stub!(TODO("https://fxbug.dev/302620572"), "fsverity_enable signature");
        return error!(ENOTSUP);
    }
    let salt =
        current_task.read_memory_to_vec(UserAddress::from(src.salt_ptr), src.salt_size as usize)?;
    let mut desc = fsverity_descriptor {
        version: 1,
        hash_algorithm: HashAlgorithm::from_u32(src.hash_algorithm).ok_or_else(|| errno!(EINVAL))?
            as u8,
        salt_size: salt.len() as u8,
        log_blocksize: (u32::BITS - 1 - src.block_size.leading_zeros()) as u8,
        ..Default::default()
    };
    desc.salt[..src.salt_size as usize].clone_from_slice(salt.as_slice());
    Ok(desc)
}

/// An fsverity 'measurement' is a hash of a descriptor that contains the root hash.
/// This ensures that the result captures file size, hash type and other relevant parameters.
fn fsverity_measurement(descriptor: &fsverity_descriptor) -> Result<Box<[u8]>, Errno> {
    match descriptor.hash_algorithm.into() {
        FS_VERITY_HASH_ALG_SHA256 => {
            let mut hasher = Sha256::default();
            if descriptor.salt_size > 0 {
                hasher.update(&descriptor.salt[..descriptor.salt_size as usize]);
            }
            hasher.update(descriptor.as_bytes());
            Ok(Box::new(hasher.finish().bytes()))
        }
        FS_VERITY_HASH_ALG_SHA512 => {
            let mut hasher = Sha512::default();
            if descriptor.salt_size > 0 {
                hasher.update(&descriptor.salt[..descriptor.salt_size as usize]);
            }
            hasher.update(descriptor.as_bytes());
            Ok(Box::new(hasher.finish().bytes()))
        }
        _ => error!(EINVAL),
    }
}

#[derive(Debug, FromPrimitive)]
enum MetadataType {
    MerkleTree = 1,
    Descriptor = 2,
    Signature = 3,
}

/// Per-file fsverity state stored in FsNode.
#[derive(Debug, Default)]
pub enum FsVerityState {
    /// This file does not use fsverity.
    #[default]
    None,
    /// The state when building the merkle-tree for this file.
    ///
    /// When in the building state, the file is not writable and further attempts to
    /// ENABLE_VERITY will fail with EBUSY. It is possible for merkle-tree building to fail
    /// (e.g. if the file is too large) but it is not possible to cancel this state manually.
    Building,
    /// This file uses fsverity.
    ///
    /// Files in this mode can never be opened as writable.
    /// There is no way to disable fsverity once enabled outside of deleting the file.
    FsVerity,
}

impl FsVerityState {
    /// Returns an appropriate error if state is not writable.
    pub fn check_writable(&self) -> Result<(), Errno> {
        match self {
            FsVerityState::None => Ok(()),
            FsVerityState::Building => error!(ETXTBSY),
            FsVerityState::FsVerity => error!(EACCES),
        }
    }
}

pub mod ioctl {

    use crate::mm::{MemoryAccessor, MemoryAccessorExt};
    use crate::task::CurrentTask;
    use crate::vfs::fsverity::{
        FsVerityState, HashAlgorithm, MetadataType, fsverity_descriptor_from_enable_arg,
        fsverity_enable_arg, fsverity_measurement, fsverity_read_metadata_arg,
    };
    use crate::vfs::{AccessCheck, FileObject, FileWriteGuardMode};
    use num_traits::FromPrimitive;

    use starnix_syscalls::{SUCCESS, SyscallResult};
    use starnix_uapi::errors::Errno;
    use starnix_uapi::file_mode::Access;
    use starnix_uapi::user_address::{UserAddress, UserRef};
    use starnix_uapi::{errno, error, uapi};
    use zerocopy::IntoBytes;

    /// ioctl handler for FS_IOC_ENABLE_VERITY.
    pub fn enable(
        task: &CurrentTask,
        arg: UserAddress,
        file: &FileObject,
    ) -> Result<SyscallResult, Errno> {
        // Per Linux `Documentation/filesystems/fsverity.rst`, `FS_IOC_ENABLE_VERITY` only applies
        // to regular files (`EISDIR` for directories, `EINVAL` for other non-regular files).
        if file.node().is_dir() {
            return error!(EISDIR);
        }
        if !file.node().is_reg() {
            return error!(EINVAL);
        }
        // Enabling fs-verity permanently makes the file read-only, so require a writable mount
        // (`EROFS`) and write access to the inode (`EACCES` for POSIX DAC and LSM checks), even
        // though the file descriptor itself must be opened read-only.
        file.name.check_access(task, AccessCheck::for_internal(Access::WRITE))?;
        if !file.can_read() {
            return error!(EBADF);
        }
        if file.can_write() {
            return error!(ETXTBSY);
        }
        let block_size = file.name.entry.node.fs().statfs(task)?.f_bsize as u32;
        // Nb: Lock order is important here.
        let args: fsverity_enable_arg = task.read_object(arg.into())?;
        let _mount_write_guard = file.name.mount.try_add_writer()?;
        let mut descriptor = fsverity_descriptor_from_enable_arg(task, block_size, &args)?;
        descriptor.data_size = file.node().fetch_and_refresh_info(task)?.size as u64;
        // The "Exec" writeguard mode means 'no writers'.
        let _mapping = file.to_mapping(Some(FileWriteGuardMode::ExecMapping))?;
        {
            let mut fsverity = file.node().fsverity.lock();
            match *fsverity {
                FsVerityState::Building => return error!(EBUSY),
                FsVerityState::FsVerity => return error!(EEXIST),
                FsVerityState::None => *fsverity = FsVerityState::Building,
            }
        }
        let result = file.node().enable_fsverity(task, &descriptor);
        *file.node().fsverity.lock() =
            if result.is_ok() { FsVerityState::FsVerity } else { FsVerityState::None };
        result.map(|()| SUCCESS)
    }

    /// ioctl handler for FS_IOC_MEASURE_VERITY.
    pub fn measure(
        task: &CurrentTask,
        arg: UserAddress,
        file: &FileObject,
    ) -> Result<SyscallResult, Errno> {
        let header_ref = UserRef::<uapi::fsverity_digest>::new(arg);
        let digest_addr = header_ref.next()?.addr();
        let header = task.read_object(header_ref.clone())?;
        if !matches!(*file.node().fsverity.lock(), FsVerityState::FsVerity) {
            return error!(ENODATA);
        }
        let block_size = file.name.entry.node.fs().statfs(task)?.f_bsize as u32;
        if !block_size.is_power_of_two() {
            return error!(EINVAL);
        }
        let descriptor = file.node().ops().get_fsverity_descriptor(block_size.ilog2() as u8)?;
        let digest_algorithm =
            HashAlgorithm::from_u8(descriptor.hash_algorithm).ok_or_else(|| errno!(EINVAL))?;
        let required_size = match digest_algorithm {
            HashAlgorithm::SHA256 => 32,
            HashAlgorithm::SHA512 => 64,
        };
        if (header.digest_size as usize) < required_size {
            return error!(EOVERFLOW);
        }
        let output_header = uapi::fsverity_digest {
            digest_algorithm: descriptor.hash_algorithm as u16,
            digest_size: required_size as u16,
            ..Default::default()
        };
        task.write_object(header_ref, &output_header)?;
        task.write_memory(digest_addr, &fsverity_measurement(&descriptor)?)?;
        Ok(SUCCESS)
    }

    /// ioctl handler for FS_IOC_READ_VERITY_METADATA.
    pub fn read_metadata(
        task: &CurrentTask,
        arg: UserAddress,
        file: &FileObject,
    ) -> Result<SyscallResult, Errno> {
        if !matches!(*file.node().fsverity.lock(), FsVerityState::FsVerity) {
            return error!(ENODATA);
        }
        let arg: fsverity_read_metadata_arg = task.read_object(arg.into())?;
        if arg.__reserved != 0 || arg.offset.checked_add(arg.length).is_none() {
            return error!(EINVAL);
        }
        match MetadataType::from_u64(arg.metadata_type).ok_or_else(|| errno!(EINVAL))? {
            MetadataType::MerkleTree => error!(EOPNOTSUPP),
            MetadataType::Descriptor => {
                // TODO(b/314182708): Remove hardcoding of blocksize
                let descriptor = file.node().ops().get_fsverity_descriptor(12)?;
                let bytes = descriptor.as_bytes();
                let Some(remaining) =
                    usize::try_from(arg.offset).ok().and_then(|offset| bytes.get(offset..))
                else {
                    return Ok(SUCCESS);
                };
                let len = usize::try_from(arg.length).unwrap_or(usize::MAX).min(remaining.len());
                if len == 0 {
                    return Ok(SUCCESS);
                }
                task.write_memory(UserAddress::from(arg.buf_ptr), &remaining[..len])?;
                Ok(len.into())
            }
            MetadataType::Signature => error!(EOPNOTSUPP),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::mem::DevNull;
    use crate::mm::MemoryAccessor;
    use crate::security;
    use crate::testing::{
        map_memory_anywhere, map_object_anywhere, spawn_kernel_and_run,
        spawn_kernel_with_selinux_and_run,
    };
    use crate::vfs::{
        DirEntry, FileHandle, FileObject, FileOps, FsNode, FsNodeFlags, FsNodeInfo, FsNodeOps,
        LookupContext, NamespaceNode, OpenAccessCheck, WhatToMount, fs_node_impl_not_dir,
    };
    use starnix_syscalls::{SUCCESS, SyscallResult};
    use starnix_uapi::auth::{Credentials, FsCred};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::{
        FS_IOC_ENABLE_VERITY, FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        FS_VERITY_METADATA_TYPE_MERKLE_TREE, FS_VERITY_METADATA_TYPE_SIGNATURE,
    };

    #[::fuchsia::test]
    async fn test_enable_verity_checks_file_type() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            root.create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            root.create_node(current_task, "fifo".into(), mode!(IFIFO, 0o644), DeviceId::NONE)
                .expect("create fifo");

            let dir_file =
                current_task.open_file("dir".into(), OpenFlags::RDONLY).expect("open dir");
            assert_eq!(
                dir_file.ioctl(current_task, FS_IOC_ENABLE_VERITY, UserAddress::NULL.into()),
                error!(EISDIR)
            );

            let fifo_file = current_task
                .open_file("fifo".into(), OpenFlags::RDONLY | OpenFlags::NONBLOCK)
                .expect("open fifo");
            assert_eq!(
                fifo_file.ioctl(current_task, FS_IOC_ENABLE_VERITY, UserAddress::NULL.into()),
                error!(ENOTTY)
            );
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &fifo_file), error!(EINVAL));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_enable_verity_checks_dac_and_write_handle_order() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let file_node = root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");

            // Root holding a writable FD gets ETXTBSY (after passing write access check).
            let rw_file = current_task.open_file("file".into(), OpenFlags::RDWR).expect("open rw");
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &rw_file), error!(ETXTBSY));

            // Unprivileged reader on root's 0644 file gets EACCES, even on an open RW handle.
            let ro_file =
                current_task.open_file("file".into(), OpenFlags::RDONLY).expect("open ro");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EACCES));
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &rw_file), error!(EACCES));

            // Owner without CAP_DAC_OVERRIDE on a 0444 file gets EACCES.
            file_node.entry.node.update_info(|info| {
                info.uid = 1000;
                info.gid = 1000;
                info.mode = mode!(IFREG, 0o444);
            });
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EACCES));

            // Group reader (uid=2000, gid=1000) on 0640 root:1000 file gets EACCES.
            file_node.entry.node.update_info(|info| {
                info.uid = 0;
                info.gid = 1000;
                info.mode = mode!(IFREG, 0o640);
            });
            current_task.set_creds(Credentials::with_ids(2000, 1000));
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EACCES));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_enable_verity_requires_readable_fd() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            root.create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");

            // O_WRONLY must return EBADF before ETXTBSY.
            let wo_file =
                current_task.open_file("file".into(), OpenFlags::WRONLY).expect("open wronly");
            assert_eq!(
                wo_file.ioctl(current_task, FS_IOC_ENABLE_VERITY, UserAddress::NULL.into()),
                error!(EBADF)
            );

            // Access mode 3 (O_ACCMODE) on a writable inode must also return EBADF.
            let mode3_file =
                current_task.open_file("file".into(), OpenFlags::ACCESS_MASK).expect("open mode 3");
            assert_eq!(
                mode3_file.ioctl(current_task, FS_IOC_ENABLE_VERITY, UserAddress::NULL.into()),
                error!(EBADF)
            );

            // An unprivileged caller lacking write access fails `check_access` with EACCES before
            // the readable-FD check returns EBADF.
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let unpriv_mode3_file = current_task
                .open_file("file".into(), OpenFlags::ACCESS_MASK)
                .expect("open mode 3 unprivileged");
            assert_eq!(
                unpriv_mode3_file.ioctl(
                    current_task,
                    FS_IOC_ENABLE_VERITY,
                    UserAddress::NULL.into()
                ),
                error!(EACCES)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_enable_verity_checks_readonly_mount() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let src_dir = root
                .create_node(current_task, "src".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create src dir");
            src_dir
                .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");
            let ro_dir = root
                .create_node(current_task, "ro".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create ro dir");

            ro_dir.mount(WhatToMount::Bind(src_dir), MountpointFlags::empty()).expect("bind mount");
            let ro_mount = root
                .lookup_child(current_task, &mut LookupContext::default(), "ro".into())
                .expect("lookup ro");
            ro_mount
                .mount
                .as_ref()
                .expect("ro mount")
                .update_flags(MountpointFlags::RDONLY)
                .expect("update_flags");

            let ro_file =
                current_task.open_file("ro/file".into(), OpenFlags::RDONLY).expect("open ro/file");

            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EROFS));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_enable_verity_checks_selinux_write_permission() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes = selinux_test_policies::HOOKS_TESTS_POLICY.to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            // Create a `0644` regular file owned by root (`kernel_t` -> `unlabeled_file_t`).
            // Under `hooks_tests_policy`, `kernel_t` has `file { create }` on `unlabeled_file_t`
            // but lacks `file { write }`.
            let root = current_task.fs().root();
            let file_node = root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");
            let ro_file = file_node
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
                .expect("open ro");

            // In permissive mode, root passes DAC write and SELinux checks and proceeds past
            // `check_access` to reading the user argument (`EFAULT` for `UserAddress::NULL`).
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EFAULT));

            // In enforcing mode, SELinux denies `file { write }` with `EACCES` even though root
            // satisfies POSIX DAC write permissions.
            security_server.set_enforcing(true);
            assert_eq!(ioctl::enable(current_task, UserAddress::NULL, &ro_file), error!(EACCES));
        })
        .await;
    }

    struct TestFsVerityNode {
        descriptor: fsverity_descriptor,
    }

    impl FsNodeOps for TestFsVerityNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(DevNull))
        }

        fn get_fsverity_descriptor(
            &self,
            _log_blocksize: u8,
        ) -> Result<fsverity_descriptor, Errno> {
            Ok(self.descriptor)
        }
    }

    fn make_test_descriptor() -> fsverity_descriptor {
        let mut descriptor = fsverity_descriptor {
            version: 1,
            hash_algorithm: FS_VERITY_HASH_ALG_SHA256 as u8,
            log_blocksize: 12,
            salt_size: 4,
            data_size: 1234,
            ..Default::default()
        };
        for (index, byte) in descriptor.root_hash.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(3).wrapping_add(1);
        }
        descriptor.salt[..4].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        descriptor
    }

    fn create_test_verity_file(
        current_task: &CurrentTask,
        descriptor: fsverity_descriptor,
        state: FsVerityState,
    ) -> FileHandle {
        let fs = current_task.fs().root().entry.node.fs();
        let node = FsNode::new_uncached(
            1,
            TestFsVerityNode { descriptor },
            &fs,
            FsNodeInfo::new(mode!(IFREG, 0o444), FsCred::root()),
            FsNodeFlags::empty(),
        );
        *node.fsverity.lock() = state;
        let name =
            NamespaceNode::new_anonymous(DirEntry::new_uncached(node, None, "verity_test".into()));
        FileObject::new(current_task, Box::new(DevNull), name, OpenFlags::RDONLY)
            .expect("create test file")
    }

    fn call_read_metadata(
        current_task: &CurrentTask,
        file: &FileObject,
        arg: &fsverity_read_metadata_arg,
    ) -> Result<SyscallResult, Errno> {
        let arg_addr = map_object_anywhere(current_task, arg);
        ioctl::read_metadata(current_task, arg_addr, file)
    }

    #[::fuchsia::test]
    async fn test_read_metadata_validation_and_state() {
        spawn_kernel_and_run(async |current_task| {
            let descriptor = make_test_descriptor();
            let verity_file =
                create_test_verity_file(current_task, descriptor, FsVerityState::FsVerity);
            let plain_file = create_test_verity_file(current_task, descriptor, FsVerityState::None);
            let building_file =
                create_test_verity_file(current_task, descriptor, FsVerityState::Building);
            let buf_addr = map_memory_anywhere(current_task, 4096);

            let valid_arg = fsverity_read_metadata_arg {
                metadata_type: u64::from(FS_VERITY_METADATA_TYPE_DESCRIPTOR),
                offset: 0,
                length: std::mem::size_of::<fsverity_descriptor>() as u64,
                buf_ptr: buf_addr.ptr() as u64,
                __reserved: 0,
            };

            // Files without completed fs-verity (None or Building) return ENODATA before reading
            // the user argument struct or validating __reserved.
            for non_verity_file in [&plain_file, &building_file] {
                assert_eq!(
                    ioctl::read_metadata(current_task, UserAddress::NULL, non_verity_file),
                    error!(ENODATA)
                );
                assert_eq!(
                    call_read_metadata(current_task, non_verity_file, &valid_arg),
                    error!(ENODATA)
                );
            }
            assert_eq!(
                ioctl::read_metadata(current_task, UserAddress::NULL, &verity_file),
                error!(EFAULT)
            );

            // Non-zero __reserved returns EINVAL on a verity file and ENODATA otherwise.
            for reserved in [1u64, 1u64 << 63, u64::MAX] {
                let arg = fsverity_read_metadata_arg { __reserved: reserved, ..valid_arg };
                assert_eq!(call_read_metadata(current_task, &verity_file, &arg), error!(EINVAL));
                for non_verity_file in [&plain_file, &building_file] {
                    assert_eq!(
                        call_read_metadata(current_task, non_verity_file, &arg),
                        error!(ENODATA)
                    );
                }
            }

            // Overflowing offset + length returns EINVAL before dispatching on metadata_type or
            // clamping.
            for (offset, length) in [(64u64, u64::MAX), (u64::MAX - 8, 16u64), (u64::MAX, u64::MAX)]
            {
                for metadata_type in [
                    u64::from(FS_VERITY_METADATA_TYPE_DESCRIPTOR),
                    u64::from(FS_VERITY_METADATA_TYPE_MERKLE_TREE),
                    u64::from(FS_VERITY_METADATA_TYPE_SIGNATURE),
                    99,
                ] {
                    let arg = fsverity_read_metadata_arg {
                        metadata_type,
                        offset,
                        length,
                        buf_ptr: UserAddress::NULL.ptr() as u64,
                        __reserved: 0,
                    };
                    assert_eq!(
                        call_read_metadata(current_task, &verity_file, &arg),
                        error!(EINVAL)
                    );
                }
            }

            // Unknown metadata type returns EINVAL; MerkleTree and Signature return EOPNOTSUPP.
            let unknown_arg = fsverity_read_metadata_arg { metadata_type: 99, ..valid_arg };
            assert_eq!(
                call_read_metadata(current_task, &verity_file, &unknown_arg),
                error!(EINVAL)
            );
            for unsupported in
                [FS_VERITY_METADATA_TYPE_MERKLE_TREE, FS_VERITY_METADATA_TYPE_SIGNATURE]
            {
                let arg = fsverity_read_metadata_arg {
                    metadata_type: u64::from(unsupported),
                    ..valid_arg
                };
                assert_eq!(
                    call_read_metadata(current_task, &verity_file, &arg),
                    error!(EOPNOTSUPP)
                );
            }

            // Invalid buf_ptr with non-zero copied length returns EFAULT.
            let fault_arg =
                fsverity_read_metadata_arg { buf_ptr: UserAddress::NULL.ptr() as u64, ..valid_arg };
            assert_eq!(call_read_metadata(current_task, &verity_file, &fault_arg), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_metadata_descriptor_reads() {
        spawn_kernel_and_run(async |current_task| {
            let descriptor = make_test_descriptor();
            let expected = descriptor.as_bytes();
            let desc_len = expected.len();
            assert_eq!(desc_len, 256);

            let file = create_test_verity_file(current_task, descriptor, FsVerityState::FsVerity);
            let buf_addr = map_memory_anywhere(current_task, 4096);
            let sentinel = vec![0x5a; 4096];

            for (offset, length, expected_len) in [
                (0u64, desc_len as u64, desc_len),
                (0u64, 4096u64, desc_len),
                (0u64, u64::MAX, desc_len),
                (16u64, 32u64, 32),
                ((desc_len - 12) as u64, 64u64, 12),
            ] {
                current_task.write_memory(buf_addr, &sentinel).expect("seed buffer");
                let arg = fsverity_read_metadata_arg {
                    metadata_type: u64::from(FS_VERITY_METADATA_TYPE_DESCRIPTOR),
                    offset,
                    length,
                    buf_ptr: buf_addr.ptr() as u64,
                    __reserved: 0,
                };
                let start = offset as usize;
                assert_eq!(call_read_metadata(current_task, &file, &arg), Ok(expected_len.into()));
                let actual =
                    current_task.read_memory_to_vec(buf_addr, sentinel.len()).expect("read buffer");
                assert_eq!(&actual[..expected_len], &expected[start..start + expected_len]);
                assert!(actual[expected_len..].iter().all(|&b| b == 0x5a));
            }

            // Zero-length and non-overflowing past-end reads return 0 without faulting on
            // UserAddress::NULL.
            for (offset, length) in [
                (0u64, 0u64),
                (16u64, 0u64),
                (desc_len as u64, 0u64),
                (desc_len as u64, 16u64),
                (desc_len as u64 + 100, 64u64),
                (u64::MAX, 0u64),
            ] {
                let arg = fsverity_read_metadata_arg {
                    metadata_type: u64::from(FS_VERITY_METADATA_TYPE_DESCRIPTOR),
                    offset,
                    length,
                    buf_ptr: UserAddress::NULL.ptr() as u64,
                    __reserved: 0,
                };
                assert_eq!(call_read_metadata(current_task, &file, &arg), Ok(SUCCESS));
            }
        })
        .await;
    }
}
