// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::PAGE_SIZE;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::memory_directory::MemoryDirectoryFile;
use crate::vfs::pipe::Pipe;
use crate::vfs::{
    CacheMode, FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode,
    FsNodeAttrFlags, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, MemoryRegularNode,
    MemoryXattrStorage, PosixAclCachePolicy, RenameContext, SymlinkNode, XattrStorage as _,
    fs_node_impl_not_dir, fs_node_impl_xattr_delegate,
};
use starnix_logging::{log_warn, track_stub};
use starnix_sync::WriteProofToken;
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{FileMode, mode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::{TMPFS_MAGIC, errno, error, gid_t, statfs, uid_t};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Returns true if `data` matches a `utf8-<major>.<minor>.<rev>` encoding with three
/// dot-separated decimal components in `0..=255`.
fn is_utf8_casefold_encoding(data: &FsStr) -> bool {
    let Some(rest) = data.strip_prefix(b"utf8-") else {
        return false;
    };
    let mut parts = rest.split(|&b| b == b'.');
    for _ in 0..3 {
        let Some(part) = parts.next() else {
            return false;
        };
        if !part.iter().all(u8::is_ascii_digit) {
            return false;
        }
        if std::str::from_utf8(part).ok().and_then(|s| s.parse::<u8>().ok()).is_none() {
            return false;
        }
    }
    parts.next().is_none()
}

/// Validates the value of a `tmpfs` `size=` mount option.
///
/// See <https://man7.org/linux/man-pages/man5/tmpfs.5.html>.
///
/// Accepts a non-empty string consisting of zero or more unsigned integer digits (decimal,
/// `0`-prefixed octal, or `0x`/`0X`-prefixed hexadecimal when followed by a hex digit, without
/// rejecting large values), optionally followed by a binary unit suffix (`k`/`m`/`g`/`t`/`p`/`e`,
/// case-insensitive) and/or `%`.
fn validate_size_option(data: &FsStr) -> Result<(), Errno> {
    let input = std::str::from_utf8(data.as_ref()).map_err(|_| errno!(EINVAL))?;
    if input.is_empty() {
        return error!(EINVAL);
    }

    // `0x`/`0X` selects base 16 only when followed by a hex digit; otherwise a leading `0` selects
    // base 8 (leaving `x`/`X` unconsumed and rejected below).
    let (radix, rest) =
        if let Some(hex_rest) = input.strip_prefix("0x").or_else(|| input.strip_prefix("0X")) {
            if hex_rest.starts_with(|c: char| c.is_ascii_hexdigit()) {
                (16, hex_rest)
            } else {
                return error!(EINVAL);
            }
        } else if input.starts_with('0') {
            (8, input)
        } else {
            (10, input)
        };

    // Consume zero or more digits in `radix` (empty digit sequences before a valid suffix and
    // arbitrarily large values are accepted).
    let rest = rest.trim_start_matches(|c: char| c.is_digit(radix));

    // Consume an optional binary unit suffix, then an optional `%`.
    let rest = rest
        .strip_prefix(['k', 'K', 'm', 'M', 'g', 'G', 't', 'T', 'p', 'P', 'e', 'E'])
        .unwrap_or(rest);
    let rest = rest.strip_prefix('%').unwrap_or(rest);

    if rest.is_empty() { Ok(()) } else { error!(EINVAL) }
}

pub struct TmpFs {
    name: &'static FsStr,
    casefold: bool,
    noswap: bool,
}

impl FileSystemOps for Arc<TmpFs> {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(statfs {
            // Pretend we have a ton of free space.
            f_blocks: 0x100000000,
            f_bavail: 0x100000000,
            f_bfree: 0x100000000,
            ..default_statfs(TMPFS_MAGIC)
        })
    }
    fn name(&self) -> &'static FsStr {
        self.name
    }

    fn has_casefold_support(&self) -> bool {
        self.casefold
    }

    fn supports_posix_acl(&self) -> bool {
        self.name != "ramfs"
    }

    fn rename(
        &self,
        _fs: &FileSystem,
        _current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        _old_name: &FsStr,
        _new_name: &FsStr,
    ) -> Result<(), Errno> {
        fn child_count(node: &FsNodeHandle) -> &AtomicU32 {
            // The following cast are safe, unless something is seriously wrong:
            // - The filesystem should not be asked to rename node that it doesn't handle.
            // - Parents in a rename operation need to be directories.
            // - TmpFsDirectory is the ops for directories in this filesystem.
            &node.downcast_ops::<TmpFsDirectory>().unwrap().child_count
        }
        let replaced = context.replaced.map(|r| &r.node);
        let renamed_is_dir = context.renamed_is_dir();
        let replaced_is_dir = context.replaced_is_dir();

        if let Some(replaced) = replaced {
            if replaced_is_dir {
                // Ensures that replaces is empty.
                if child_count(replaced).load(Ordering::Acquire) != 0 {
                    return error!(ENOTEMPTY);
                }
            }
        }

        let has_replaced = replaced.is_some();

        // Update child counts without intermediate churn. We borrow parent nodes within a scoped
        // block before calling parent_infos_mut to avoid Arc::clone() overhead as well as borrow
        // checker conflicts with context methods.
        {
            let old_parent = &context.old_parent().node;
            let new_parent = &context.new_parent().node;
            let same_parent = Arc::ptr_eq(old_parent, new_parent);

            if same_parent {
                // Renaming within the same directory only changes the count if an entry was replaced.
                if has_replaced {
                    child_count(old_parent).fetch_sub(1, Ordering::Release);
                }
            } else {
                // Moving across directories removes one entry from old_parent, and only adds to
                // new_parent if we did not overwrite an existing entry.
                child_count(old_parent).fetch_sub(1, Ordering::Release);
                if !has_replaced {
                    child_count(new_parent).fetch_add(1, Ordering::Release);
                }
            }
        }

        // Update parent directory link counts for subdirectories (".." references).

        let (old_parent_info, mut new_parent_info) = context.parent_infos_mut();
        if let Some(new_info) = new_parent_info.as_deref_mut() {
            if renamed_is_dir {
                old_parent_info.link_count -= 1;
                new_info.link_count += 1;
            }
            if replaced_is_dir {
                new_info.link_count -= 1;
            }
        } else if replaced_is_dir {
            old_parent_info.link_count -= 1;
        }
        Ok(())
    }

    fn exchange(
        &self,
        _fs: &FileSystem,
        _current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        _name1: &FsStr,
        _name2: &FsStr,
    ) -> Result<(), Errno> {
        let is_dir1 = context.renamed_is_dir();
        let is_dir2 = context.replaced_is_dir();
        let (parent1_info, mut parent2_info) = context.parent_infos_mut();
        if let Some(parent2_info) = parent2_info.as_deref_mut() {
            if is_dir1 != is_dir2 {
                if is_dir1 {
                    parent1_info.link_count -= 1;
                    parent2_info.link_count += 1;
                } else {
                    parent1_info.link_count += 1;
                    parent2_info.link_count -= 1;
                }
            }
        }

        Ok(())
    }
}

pub fn tmp_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    TmpFs::new_fs_with_options_and_cred(
        &current_task.kernel(),
        options,
        current_task.current_fscred(),
    )
}

/// Registers a `TmpFs`-backed `"ramfs"` filesystem for use by the SELinux test suite.
pub fn register_selinux_test_suite_ramfs(kernel: &Kernel) {
    let registry = kernel.expando.get::<crate::vfs::fs_registry::FsRegistry>();
    registry.register(
        b"ramfs".into(),
        starnix_uapi::fs_type::FileSystemTypeFlags::empty(),
        |current_task, options| {
            TmpFs::new_fs_with_options_and_name(current_task.kernel(), options, "ramfs".into())
        },
    );
}

impl TmpFs {
    pub fn new_fs(kernel: &Kernel) -> FileSystemHandle {
        Self::new_fs_with_options(kernel, Default::default()).expect("empty options cannot fail")
    }

    pub fn new_fs_with_name(kernel: &Kernel, name: &'static FsStr) -> FileSystemHandle {
        Self::new_fs_with_options_and_name(kernel, Default::default(), name)
            .expect("empty options cannot fail")
    }

    pub fn new_fs_with_options(
        kernel: &Kernel,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_with_options_and_cred(kernel, options, FsCred::root())
    }

    pub fn new_fs_with_options_and_cred(
        kernel: &Kernel,
        options: FileSystemOptions,
        default_cred: FsCred,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_with_options_name_and_cred(kernel, options, "tmpfs".into(), default_cred)
    }

    fn new_fs_with_options_and_name(
        kernel: &Kernel,
        options: FileSystemOptions,
        name: &'static FsStr,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_with_options_name_and_cred(kernel, options, name, FsCred::root())
    }

    fn new_fs_with_options_name_and_cred(
        kernel: &Kernel,
        mut options: FileSystemOptions,
        name: &'static FsStr,
        default_cred: FsCred,
    ) -> Result<FileSystemHandle, Errno> {
        let mut mount_options = options.params.clone();
        let mode = if let Some(mode) = mount_options.remove(b"mode") {
            FileMode::from_string(mode.as_ref())?
        } else {
            mode!(IFDIR, 0o1777)
        };
        let uid = if let Some(uid) = mount_options.remove(b"uid") {
            fs_args::parse::<uid_t>(uid.as_ref())?
        } else {
            default_cred.uid
        };
        let gid = if let Some(gid) = mount_options.remove(b"gid") {
            fs_args::parse::<gid_t>(gid.as_ref())?
        } else {
            default_cred.gid
        };
        let casefold = match mount_options.remove(b"casefold") {
            Some(val) if val.is_empty() => true,
            Some(val) if is_utf8_casefold_encoding(val.as_ref()) => {
                track_stub!(
                    TODO("https://fxbug.dev/598587773"),
                    "tmpfs casefold encoding parameter"
                );
                log_warn!(
                    "Rejecting tmpfs casefold encoding option (casefold={}): explicit UTF-8 encoding selection is not implemented",
                    val
                );
                return error!(EINVAL);
            }
            Some(_) => return error!(EINVAL),
            None => false,
        };
        let noswap = match mount_options.remove(b"noswap") {
            Some(val) if val.is_empty() => true,
            Some(_) => return error!(EINVAL),
            None => false,
        };
        if name != "ramfs" {
            // Linux `tmpfs(5)` enables POSIX ACLs unconditionally when `CONFIG_TMPFS_POSIX_ACL`
            // is enabled and rejects `-o acl` / `-o noacl` with `EINVAL`.
            if mount_options.remove(b"acl").is_some() || mount_options.remove(b"noacl").is_some() {
                return error!(EINVAL);
            }
        } else {
            // `ramfs` ignores unknown mount options and does not expose `,acl`/`,noacl` in
            // `/proc/mounts`.
            options.params.remove(b"acl");
            options.params.remove(b"noacl");
        }
        let size = mount_options.remove(b"size");
        if let Some(ref size) = size {
            validate_size_option(size.as_ref())?;
        }
        let fs = FileSystem::new(
            kernel,
            CacheMode::Permanent,
            Arc::new(TmpFs { name, casefold, noswap }),
            options,
        )?;
        let root_ino = fs.allocate_ino();
        let mut info = FsNodeInfo::new(mode!(IFDIR, 0o1777), FsCred { uid, gid });
        info.chmod(mode);
        fs.create_root_with_info(root_ino, TmpFsDirectory::new(), info);

        if let Some(size) = size {
            track_stub!(TODO("https://fxbug.dev/534918239"), "tmpfs size option quota enforcement");
            log_warn!(
                "Ignoring tmpfs size option (size={}): quota enforcement is not implemented",
                size
            );
        }

        if !mount_options.is_empty() {
            track_stub!(
                TODO("https://fxbug.dev/322873419"),
                "unknown tmpfs options, see logs for strings"
            );
            log_warn!("Unknown tmpfs options: {}", mount_options);
        }

        Ok(fs)
    }
}

struct TmpFsDirectory {
    xattrs: MemoryXattrStorage,
    /// Live entry count, used for non-blocking directory emptiness checks.
    ///
    /// This atomic is only responsible for cross-thread visibility of the child count,
    /// with link/unlink of children in the directory being guarded via synchronization
    /// on the VFS `DirEntry`.
    child_count: AtomicU32,
}

impl TmpFsDirectory {
    fn new() -> Self {
        Self { xattrs: MemoryXattrStorage::default(), child_count: AtomicU32::new(0) }
    }
}

fn create_child_node(
    current_task: &CurrentTask,
    parent: &FsNode,
    mode: FileMode,
    dev: DeviceId,
    owner: FsCred,
    link_count: usize,
) -> Result<FsNodeHandle, Errno> {
    let ops: Box<dyn FsNodeOps> = match mode.fmt() {
        FileMode::IFREG => {
            let noswap = parent
                .fs()
                .downcast_ops::<Arc<TmpFs>>()
                .expect("TmpFs node must belong to TmpFs")
                .noswap;
            if noswap {
                Box::new(MemoryRegularNode::new_pinned(current_task.kernel())?)
            } else {
                Box::new(MemoryRegularNode::new(current_task.kernel())?)
            }
        }
        FileMode::IFIFO | FileMode::IFBLK | FileMode::IFCHR | FileMode::IFSOCK => {
            Box::new(TmpFsSpecialNode::new())
        }
        _ => return error!(EACCES),
    };
    let mut info = FsNodeInfo::new(mode, owner);
    info.rdev = dev;
    info.link_count = link_count;
    // blksize is PAGE_SIZE for in memory node.
    info.blksize = *PAGE_SIZE as usize;
    let child = parent.fs().create_node_and_allocate_node_id(ops, info);
    child.set_has_no_privileges_if_not_suid_or_sgid();
    if mode.fmt() == FileMode::IFREG {
        // For files created in tmpfs, forbid sealing, by sealing the seal operation.
        child.write_guard_state.lock().enable_sealing(SealFlags::SEAL);
    }
    Ok(child)
}

impl FsNodeOps for TmpFsDirectory {
    fs_node_impl_xattr_delegate!(self, self.xattrs);

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::InMemory
    }

    fn update_attributes(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        if has.contains(FsNodeAttrFlags::CASEFOLD) && self.child_count.load(Ordering::Acquire) != 0
        {
            return error!(ENOTEMPTY);
        }
        Ok(())
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(MemoryDirectoryFile::new()))
    }

    fn mkdir(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let casefold = node.update_info(|info| {
            info.link_count += 1;
            info.casefold
        });
        self.child_count.fetch_add(1, Ordering::Release);
        let mut info = FsNodeInfo::new(mode, owner);
        info.casefold = casefold;
        Ok(node.fs().create_node_and_allocate_node_id(TmpFsDirectory::new(), info))
    }

    fn mknod(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        _name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let child = create_child_node(current_task, node, mode, dev, owner, 1)?;
        self.child_count.fetch_add(1, Ordering::Release);
        Ok(child)
    }

    fn create_symlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        target: &FsStr,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        self.child_count.fetch_add(1, Ordering::Release);
        let (link, info) = SymlinkNode::new(target, owner);
        Ok(node.fs().create_node_and_allocate_node_id(link, info))
    }

    fn create_tmpfile(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        assert!(mode.is_reg());
        // Unnamed temporary files are not linked into any directory until linked explicitly.
        create_child_node(current_task, node, mode, DeviceId::NONE, owner, 0)
    }

    fn link(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        child.update_info(|info| {
            info.link_count += 1;
        });
        self.child_count.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn unlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        child_to_unlink: &FsNodeHandle,
    ) -> Result<(), Errno> {
        if child_to_unlink.is_dir() {
            // The following cast is safe, unless something is seriously wrong:
            // - The filesystem should not be asked to unlink a node that it doesn't handle.
            // - The child has already been determined to be a directory.
            // - TmpFsDirectory is the ops for directories in this filesystem.
            let child_count =
                &child_to_unlink.downcast_ops::<TmpFsDirectory>().unwrap().child_count;
            if child_count.load(Ordering::Acquire) != 0 {
                return error!(ENOTEMPTY);
            }

            node.update_info(|info| {
                info.link_count -= 1;
            });
        }
        child_to_unlink.update_info(|info| {
            info.link_count -= 1;
        });
        self.child_count.fetch_sub(1, Ordering::Release);
        Ok(())
    }
}

struct TmpFsSpecialNode {
    xattrs: MemoryXattrStorage,
}

impl TmpFsSpecialNode {
    pub fn new() -> Self {
        Self { xattrs: MemoryXattrStorage::default() }
    }
}

impl FsNodeOps for TmpFsSpecialNode {
    fs_node_impl_not_dir!();
    fs_node_impl_xattr_delegate!(self, self.xattrs);

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::InMemory
    }

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        assert!(node.is_fifo(), "Only FIFO special nodes can create file ops.");
        Pipe::open(current_task, node.fifo(current_task), flags)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::mm::{MlockShadowProcess, ProtectionFlags};
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::{
        DirectoryMode, FdNumber, LookupContext, Namespace, PosixAcl, PosixAclEntry, PosixAclTag,
        UnlinkKind, ValueOrSize, XattrOp,
    };
    use fs_args::MountParams;
    use fuchsia_inspect::reader;
    use linux_uapi::XATTR_NAME_POSIX_ACL_ACCESS;
    use starnix_logging::track_stub_lazy_node_callback;
    use starnix_uapi::errno;
    use starnix_uapi::file_mode::Access;
    use starnix_uapi::mount_flags::FileSystemFlags;
    use starnix_uapi::vfs::ResolveFlags;
    use zerocopy::IntoBytes;

    #[::fuchsia::test]
    async fn test_tmpfs() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            assert!(fs.supports_posix_acl());
            let root = fs.root();
            let usr = root.create_dir(&current_task, "usr".into()).unwrap();
            let _etc = root.create_dir(&current_task, "etc".into()).unwrap();
            let _usr_bin = usr.create_dir(&current_task, "bin".into()).unwrap();
            let mut names = root.copy_child_names();
            names.sort();
            assert!(names.iter().eq(["etc", "usr"].iter()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_write_read() {
        spawn_kernel_and_run(async |current_task| {
            let path = "test.bin";
            let _file = current_task
                .fs()
                .root()
                .create_node(&current_task, path.into(), mode!(IFREG, 0o777), DeviceId::NONE)
                .unwrap();

            let wr_file = current_task.open_file(path.into(), OpenFlags::RDWR).unwrap();

            let test_seq = 0..10000u16;
            let test_vec = test_seq.collect::<Vec<_>>();
            let test_bytes = test_vec.as_slice().as_bytes();

            let written =
                wr_file.write(&current_task, &mut VecInputBuffer::new(test_bytes)).unwrap();
            assert_eq!(written, test_bytes.len());

            let mut read_buffer = VecOutputBuffer::new(test_bytes.len() + 1);
            let read = wr_file.read_at(&current_task, 0, &mut read_buffer).unwrap();
            assert_eq!(read, test_bytes.len());
            assert_eq!(test_bytes, read_buffer.data());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_past_eof() {
        spawn_kernel_and_run(async |current_task| {
            // Open an empty file
            let path = "test.bin";
            let _file = current_task
                .fs()
                .root()
                .create_node(&current_task, path.into(), mode!(IFREG, 0o777), DeviceId::NONE)
                .unwrap();
            let rd_file = current_task.open_file(path.into(), OpenFlags::RDONLY).unwrap();

            // Verify that attempting to read past the EOF (i.e. at a non-zero offset) returns 0
            let buffer_size = 0x10000;
            let mut output_buffer = VecOutputBuffer::new(buffer_size);
            let test_offset = 100;
            let result = rd_file.read_at(&current_task, test_offset, &mut output_buffer).unwrap();
            assert_eq!(result, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_permissions() {
        spawn_kernel_and_run(async |current_task| {
            let path = "test.bin";
            let file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    path.into(),
                    OpenFlags::CREAT | OpenFlags::RDONLY,
                    FileMode::from_bits(0o777),
                    ResolveFlags::empty(),
                )
                .expect("failed to create file");
            assert_eq!(
                0,
                file.read(&current_task, &mut VecOutputBuffer::new(0)).expect("failed to read")
            );

            assert!(file.write(&current_task, &mut VecInputBuffer::new(&[])).is_err());

            let file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    path.into(),
                    OpenFlags::WRONLY,
                    FileMode::EMPTY,
                    ResolveFlags::empty(),
                )
                .expect("failed to open file WRONLY");

            assert!(file.read(&current_task, &mut VecOutputBuffer::new(0)).is_err());

            assert_eq!(
                0,
                file.write(&current_task, &mut VecInputBuffer::new(&[])).expect("failed to write")
            );

            let file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    path.into(),
                    OpenFlags::RDWR,
                    FileMode::EMPTY,
                    ResolveFlags::empty(),
                )
                .expect("failed to open file RDWR");

            assert_eq!(
                0,
                file.read(&current_task, &mut VecOutputBuffer::new(0)).expect("failed to read")
            );

            assert_eq!(
                0,
                file.write(&current_task, &mut VecInputBuffer::new(&[])).expect("failed to write")
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_persistence() {
        spawn_kernel_and_run(async |current_task| {
            {
                let root = &current_task.fs().root().entry;
                let usr =
                    root.create_dir(&current_task, "usr".into()).expect("failed to create usr");
                root.create_dir(&current_task, "etc".into()).expect("failed to create usr/etc");
                usr.create_dir(&current_task, "bin".into()).expect("failed to create usr/bin");
            }

            // At this point, all the nodes are dropped.

            current_task
                .open_file("/usr/bin".into(), OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("failed to open /usr/bin");
            assert_eq!(
                errno!(ENOENT),
                current_task.open_file("/usr/bin/test.txt".into(), OpenFlags::RDWR).unwrap_err()
            );
            current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "/usr/bin/test.txt".into(),
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    FileMode::from_bits(0o777),
                    ResolveFlags::empty(),
                )
                .expect("failed to create test.txt");
            let txt = current_task
                .open_file("/usr/bin/test.txt".into(), OpenFlags::RDWR)
                .expect("failed to open test.txt");

            let usr_bin = current_task
                .open_file("/usr/bin".into(), OpenFlags::RDONLY)
                .expect("failed to open /usr/bin");
            usr_bin
                .name
                .unlink(
                    &current_task,
                    "test.txt".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("failed to unlink test.text");
            assert_eq!(
                errno!(ENOENT),
                current_task.open_file("/usr/bin/test.txt".into(), OpenFlags::RDWR).unwrap_err()
            );
            assert_eq!(
                errno!(ENOENT),
                usr_bin
                    .name
                    .unlink(
                        &current_task,
                        "test.txt".into(),
                        UnlinkKind::NonDirectory,
                        DirectoryMode::AllowAny,
                    )
                    .unwrap_err()
            );

            assert_eq!(
                0,
                txt.read(&current_task, &mut VecOutputBuffer::new(0)).expect("failed to read")
            );
            std::mem::drop(txt);
            assert_eq!(
                errno!(ENOENT),
                current_task.open_file("/usr/bin/test.txt".into(), OpenFlags::RDWR).unwrap_err()
            );
            std::mem::drop(usr_bin);

            let usr = current_task
                .open_file("/usr".into(), OpenFlags::RDONLY)
                .expect("failed to open /usr");
            assert_eq!(
                errno!(ENOENT),
                current_task.open_file("/usr/foo".into(), OpenFlags::RDONLY).unwrap_err()
            );
            usr.name
                .unlink(&current_task, "bin".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("failed to unlink /usr/bin");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_data() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs_with_options(
                &kernel,
                FileSystemOptions {
                    source: Default::default(),
                    flags: FileSystemFlags::empty().into(),
                    params: MountParams::parse(b"mode=0123,uid=42,gid=84".into())
                        .expect("parsed correctly"),
                },
            )
            .expect("new_fs");
            let info = fs.root().node.info();
            assert_eq!(info.mode, mode!(IFDIR, 0o123));
            assert_eq!(info.uid, 42);
            assert_eq!(info.gid, 84);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_noswap_pins_vmo_until_unlinked() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // 1. Default tmpfs does not pin backing VMOs in the shadow process.
            let default_fs = TmpFs::new_fs(kernel);
            let default_ns = Namespace::new(default_fs);
            default_ns
                .root()
                .create_node(
                    current_task,
                    "regular.bin".into(),
                    mode!(IFREG, 0o600),
                    DeviceId::NONE,
                )
                .expect("create regular.bin");
            let mut context = LookupContext::default();
            let regular_node = default_ns
                .root()
                .lookup_child(current_task, &mut context, "regular.bin".into())
                .expect("lookup regular.bin");
            let regular_file =
                regular_node.open(current_task, OpenFlags::RDWR).expect("open regular.bin");
            let regular_koid = regular_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory regular.bin")
                .get_koid();
            assert!(!MlockShadowProcess::pinned_vmo_koids(kernel).contains(&regular_koid));

            // 2. Mounting tmpfs with `-o noswap` pins backing VMOs in the shadow process.
            let noswap_fs = tmp_fs(
                current_task,
                FileSystemOptions {
                    source: Default::default(),
                    flags: FileSystemFlags::empty().into(),
                    params: MountParams::parse(b"noswap".into()).expect("parsed noswap"),
                },
            )
            .expect("tmp_fs with noswap");
            let noswap_ns = Namespace::new(noswap_fs);
            noswap_ns
                .root()
                .create_node(current_task, "pinned.bin".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create pinned.bin");

            let pinned_koid = {
                let mut context = LookupContext::default();
                let pinned_node = noswap_ns
                    .root()
                    .lookup_child(current_task, &mut context, "pinned.bin".into())
                    .expect("lookup pinned.bin");
                let pinned_file =
                    pinned_node.open(current_task, OpenFlags::RDWR).expect("open pinned.bin");
                pinned_file
                    .write(current_task, &mut VecInputBuffer::new(b"hello noswap"))
                    .expect("write pinned.bin");
                let koid = pinned_file
                    .get_memory(current_task, None, ProtectionFlags::READ)
                    .expect("get_memory pinned.bin")
                    .get_koid();
                assert!(MlockShadowProcess::pinned_vmo_koids(kernel).contains(&koid));
                koid
            };

            // Closing the open `FileHandle` while the file remains linked in `tmpfs` keeps the
            // backing VMO pinned.
            current_task.trigger_delayed_releaser();
            assert!(MlockShadowProcess::pinned_vmo_koids(kernel).contains(&pinned_koid));

            // 3. Unlinking the file and releasing its `FsNode` drops the shadow-process pin.
            noswap_ns
                .root()
                .unlink(
                    current_task,
                    "pinned.bin".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink pinned.bin");
            current_task.trigger_delayed_releaser();
            assert!(!MlockShadowProcess::pinned_vmo_koids(kernel).contains(&pinned_koid));

            // 4. Creating an anonymous `O_TMPFILE` node on a `noswap` mount also pins its backing
            // VMO until the node is dropped.
            let tmpfile_koid = {
                let tmpfile_node = noswap_ns
                    .root()
                    .create_tmpfile(current_task, mode!(IFREG, 0o600), OpenFlags::RDWR)
                    .expect("create_tmpfile");
                let tmpfile =
                    tmpfile_node.open(current_task, OpenFlags::RDWR).expect("open tmpfile");
                let koid = tmpfile
                    .get_memory(current_task, None, ProtectionFlags::READ)
                    .expect("get_memory tmpfile")
                    .get_koid();
                assert!(MlockShadowProcess::pinned_vmo_koids(kernel).contains(&koid));
                koid
            };
            current_task.trigger_delayed_releaser();
            assert!(!MlockShadowProcess::pinned_vmo_koids(kernel).contains(&tmpfile_koid));
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_validate_size_option() {
        for valid in [
            "0",
            "4096",
            "18446744073709551615",
            "18446744073709551616",
            "00",
            "01000",
            "010k",
            "050%",
            "00k%",
            "0x0",
            "0xe",
            "0x1000",
            "0X1000",
            "0x10e",
            "0x10E",
            "0x10ee",
            "0x10g",
            "0x10eg",
            "0x50%",
            "0x10g%",
            "0x10k%",
            "64k",
            "64K",
            "16m",
            "16M",
            "9g",
            "9G",
            "1t",
            "1T",
            "1p",
            "1P",
            "1e",
            "1E",
            "15E",
            "16E",
            "0E",
            "0%",
            "50%",
            "100%",
            "G",
            "%",
            "k%",
            "10k%",
        ] {
            assert_eq!(validate_size_option(valid.into()), Ok(()), "expected valid: {valid}");
        }

        for invalid in [
            "", "0x", "0X", "0xk", "0x%", "0xg", "0xge", "0x10ge", "08", "09", "08k", "+100", "-1",
            " 100", "100 ", "invalid", "9z", "50%%", "10%k", "10kk", "100k1", "k1", "%1",
        ] {
            assert_eq!(
                validate_size_option(invalid.into()),
                error!(EINVAL),
                "expected EINVAL: {invalid}"
            );
        }
        assert_eq!(validate_size_option(b"\xff".into()), error!(EINVAL));
    }

    fn sample_posix_acl_bytes() -> Vec<u8> {
        PosixAcl::new(vec![
            PosixAclEntry { tag: PosixAclTag::UserObj, perm: Access::READ | Access::WRITE },
            PosixAclEntry { tag: PosixAclTag::User(2000), perm: Access::READ },
            PosixAclEntry { tag: PosixAclTag::GroupObj, perm: Access::READ },
            PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ },
            PosixAclEntry { tag: PosixAclTag::Other, perm: Access::EXIST },
        ])
        .expect("valid sample ACL")
        .to_xattr()
    }

    #[::fuchsia::test]
    async fn test_posix_acl_mount_options() {
        spawn_kernel_and_run(async |current_task| {
            let acl_name: &FsStr = XATTR_NAME_POSIX_ACL_ACCESS.to_bytes().into();
            let acl_bytes = sample_posix_acl_bytes();

            // Default `tmpfs` mount enables POSIX ACLs unconditionally.
            let fs = tmp_fs(
                current_task,
                FileSystemOptions {
                    source: Default::default(),
                    flags: FileSystemFlags::empty().into(),
                    params: MountParams::parse(b"".into()).expect("parse empty mount option"),
                },
            )
            .expect("tmp_fs should accept default mount options");
            assert!(fs.supports_posix_acl());
            let ns = Namespace::new(fs);
            let file = ns
                .root()
                .create_node(current_task, "file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create file");
            file.entry
                .node
                .set_xattr(current_task, &file.mount, acl_name, &acl_bytes, XattrOp::Set)
                .expect("set access ACL");
            let got = file
                .entry
                .node
                .get_xattr(current_task, &file.mount, acl_name, acl_bytes.len())
                .expect("get access ACL");
            assert_eq!(got, ValueOrSize::Value(acl_bytes.clone().into_boxed_slice()));

            // Matching Linux `tmpfs(5)`, `acl` and `noacl` mount options are rejected with EINVAL.
            for invalid in [
                "acl",
                "noacl",
                "acl=1",
                "noacl=1",
                "acl,noacl",
                "noacl,acl",
                "acl=1,acl",
                "acl=1,noacl",
                "acl,noacl=1",
            ] {
                let err = match tmp_fs(
                    current_task,
                    FileSystemOptions {
                        source: Default::default(),
                        flags: FileSystemFlags::empty().into(),
                        params: MountParams::parse(invalid.into()).expect("parse invalid option"),
                    },
                ) {
                    Ok(_) => panic!("expected EINVAL for {invalid}"),
                    Err(err) => err,
                };
                assert_eq!(err, errno!(EINVAL), "expected EINVAL for {invalid}");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ramfs_disables_posix_acl() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let acl_name: &FsStr = XATTR_NAME_POSIX_ACL_ACCESS.to_bytes().into();
            let acl_bytes = sample_posix_acl_bytes();

            let ramfs = TmpFs::new_fs_with_name(&kernel, "ramfs".into());
            assert!(!ramfs.supports_posix_acl());
            let ns = Namespace::new(ramfs);
            let file = ns
                .root()
                .create_node(current_task, "file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create file on ramfs");
            assert_eq!(
                file.entry.node.set_xattr(
                    current_task,
                    &file.mount,
                    acl_name,
                    &acl_bytes,
                    XattrOp::Set,
                ),
                error!(ENOTSUP)
            );
            assert_eq!(
                file.entry.node.get_xattr(current_task, &file.mount, acl_name, acl_bytes.len()),
                error!(ENOTSUP)
            );

            // `ramfs` ignores unknown `acl`/`noacl` options without failing, keeps POSIX ACLs
            // disabled, and does not report `,acl`/`,noacl` in `/proc/mounts`.
            for opt in ["acl", "noacl", "acl=1", "noacl=1", "acl,noacl"] {
                let ramfs_with_opt = TmpFs::new_fs_with_options_and_name(
                    &kernel,
                    FileSystemOptions {
                        source: Default::default(),
                        flags: FileSystemFlags::empty().into(),
                        params: MountParams::parse(opt.into()).expect("parse ramfs option"),
                    },
                    "ramfs".into(),
                )
                .unwrap_or_else(|err| panic!("ramfs should ignore {opt:?}, got {err:?}"));
                assert!(!ramfs_with_opt.supports_posix_acl(), "opt={opt:?}");
                assert_eq!(
                    ramfs_with_opt.show_options().expect("show_options"),
                    "",
                    "ramfs must not expose {opt:?} in mount options"
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_devtmpfs_supports_posix_acl_on_dir_and_special_node() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let acl_name: &FsStr = XATTR_NAME_POSIX_ACL_ACCESS.to_bytes().into();
            let acl_bytes = sample_posix_acl_bytes();

            let devtmpfs = TmpFs::new_fs_with_name(&kernel, "devtmpfs".into());
            assert!(devtmpfs.supports_posix_acl());
            let ns = Namespace::new(devtmpfs);

            let dir = ns
                .root()
                .create_node(current_task, "subdir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create devtmpfs dir");
            let special = ns
                .root()
                .create_node(
                    current_task,
                    "null_dev".into(),
                    mode!(IFCHR, 0o600),
                    DeviceId::new(1, 3),
                )
                .expect("create devtmpfs special node");

            for node in [&dir, &special] {
                node.entry
                    .node
                    .set_xattr(current_task, &node.mount, acl_name, &acl_bytes, XattrOp::Set)
                    .expect("set access ACL on devtmpfs node");
                let got = node
                    .entry
                    .node
                    .get_xattr(current_task, &node.mount, acl_name, acl_bytes.len())
                    .expect("get access ACL on devtmpfs node");
                assert_eq!(got, ValueOrSize::Value(acl_bytes.clone().into_boxed_slice()));
                assert_eq!(node.entry.node.info().mode.bits() & 0o777, 0o640);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_tmpfile_link_count() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let ns = Namespace::new(fs);
            let root = ns.root();

            let tmpfile = root
                .create_tmpfile(current_task, mode!(IFREG, 0o600), OpenFlags::RDWR)
                .expect("create_tmpfile");
            assert_eq!(tmpfile.entry.node.info().link_count, 0);

            root.link(current_task, "linked".into(), &tmpfile).expect("link tmpfile");
            assert_eq!(tmpfile.entry.node.info().link_count, 1);

            root.unlink(
                current_task,
                "linked".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink tmpfile");
            assert_eq!(tmpfile.entry.node.info().link_count, 0);

            let regular = root
                .create_node(current_task, "regular".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create_node");
            assert_eq!(regular.entry.node.info().link_count, 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_casefold_mount_option_validation() {
        spawn_kernel_and_run(async |current_task| {
            let default_fs =
                tmp_fs(current_task, FileSystemOptions::default()).expect("default tmpfs mount");
            assert!(!default_fs.has_casefold_support());

            let casefold_fs = tmp_fs(
                current_task,
                FileSystemOptions {
                    params: MountParams::parse(b"casefold".into()).expect("parsed casefold"),
                    ..Default::default()
                },
            )
            .expect("tmpfs mount with bare casefold");
            assert!(casefold_fs.has_casefold_support());

            const STUB_MESSAGE: &str = "tmpfs casefold encoding parameter";
            let stub_count = async || -> u64 {
                let inspector = track_stub_lazy_node_callback().await.expect("lazy node callback");
                let hierarchy = reader::read(&inspector).await.expect("read inspect");
                hierarchy
                    .get_child(STUB_MESSAGE)
                    .and_then(|node| node.get_property("count"))
                    .and_then(|prop| prop.uint())
                    .unwrap_or(0)
            };

            let assert_mount_einval = |opt: &[u8]| {
                let err = match tmp_fs(
                    current_task,
                    FileSystemOptions {
                        params: MountParams::parse(opt.into()).expect("parsed mount option"),
                        ..Default::default()
                    },
                ) {
                    Ok(_) => panic!("expected EINVAL for {}", String::from_utf8_lossy(opt)),
                    Err(e) => e,
                };
                assert_eq!(err, errno!(EINVAL));
            };

            let before_invalid = stub_count().await;
            for invalid in [
                b"casefold=0".as_slice(),
                b"casefold=1",
                b"casefold=invalid",
                b"casefold=utf8",
                b"casefold=utf8-",
                b"casefold=utf8-12.1",
                b"casefold=utf8-12.1.0.",
                b"casefold=utf8-12..0",
                b"casefold=utf8-.1.0",
                b"casefold=utf8-256.0.0",
                b"casefold=utf8-12.1.0.0",
                b"casefold=utf8-invalid",
                b"casefold=utf8-+1.0.0",
            ] {
                assert_mount_einval(invalid);
            }
            assert_eq!(stub_count().await, before_invalid);

            for (idx, encoding) in [
                b"casefold=utf8-0.0.0".as_slice(),
                b"casefold=utf8-12.1.0",
                b"casefold=utf8-255.255.255",
            ]
            .into_iter()
            .enumerate()
            {
                assert_mount_einval(encoding);
                assert_eq!(stub_count().await, before_invalid + idx as u64 + 1);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_casefold_requires_empty_directory() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs_with_options(
                current_task.kernel(),
                FileSystemOptions {
                    params: MountParams::parse(b"casefold".into()).expect("parsed casefold"),
                    ..Default::default()
                },
            )
            .expect("create casefold tmpfs");
            let ns = Namespace::new(fs);
            let root = ns.root();

            // Toggling casefold on an empty directory succeeds in both directions.
            let dir = root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            assert_eq!(dir.entry.set_casefold(current_task, true), Ok(()));
            assert!(dir.entry.node.info().casefold);
            assert_eq!(dir.entry.set_casefold(current_task, false), Ok(()));
            assert!(!dir.entry.node.info().casefold);

            // Regular file blocks enabling casefold via both `set_casefold` and
            // `FsNode::update_attributes`, without altering state or entries.
            let _file = dir
                .create_node(current_task, "Foo".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Foo");
            assert_eq!(dir.entry.set_casefold(current_task, true), error!(ENOTEMPTY));
            assert!(!dir.entry.node.info().casefold);
            assert_eq!(dir.entry.copy_child_names(), vec!["Foo"]);
            assert!(
                dir.lookup_child(current_task, &mut LookupContext::default(), "Foo".into()).is_ok()
            );

            assert_eq!(
                dir.entry.node.update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                    info.casefold = true;
                    Ok(())
                }),
                error!(ENOTEMPTY)
            );
            assert!(!dir.entry.node.info().casefold);

            // Unrelated attribute updates remain allowed on a non-empty directory.
            assert_eq!(
                dir.entry.node.update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                    info.chmod(mode!(IFDIR, 0o750));
                    Ok(())
                }),
                Ok(())
            );

            // Removing the file allows enabling casefold; adding a file then blocks disabling it.
            dir.unlink(
                current_task,
                "Foo".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink Foo");
            assert_eq!(dir.entry.set_casefold(current_task, true), Ok(()));
            assert!(dir.entry.node.info().casefold);

            let _file2 = dir
                .create_node(current_task, "Bar".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Bar");
            assert_eq!(dir.entry.set_casefold(current_task, false), error!(ENOTEMPTY));
            assert!(dir.entry.node.info().casefold);
            assert_eq!(dir.entry.copy_child_names(), vec!["Bar"]);
            assert!(
                dir.lookup_child(current_task, &mut LookupContext::default(), "bar".into()).is_ok()
            );

            assert_eq!(
                dir.entry.node.update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                    info.casefold = false;
                    Ok(())
                }),
                error!(ENOTEMPTY)
            );
            assert!(dir.entry.node.info().casefold);

            dir.unlink(
                current_task,
                "Bar".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink Bar");
            root.unlink(current_task, "dir".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("rmdir dir");

            // Subdirectory blocks both enabling and disabling casefold, while remaining removable.
            let parent = root
                .create_node(current_task, "parent".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create parent");
            let _sub = parent
                .create_node(current_task, "Sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create Sub");
            assert_eq!(parent.entry.set_casefold(current_task, true), error!(ENOTEMPTY));
            assert!(!parent.entry.node.info().casefold);
            assert_eq!(parent.entry.copy_child_names(), vec!["Sub"]);

            parent
                .unlink(current_task, "Sub".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("rmdir Sub");
            assert_eq!(parent.entry.set_casefold(current_task, true), Ok(()));
            assert!(parent.entry.node.info().casefold);

            let _sub2 = parent
                .create_node(current_task, "Sub2".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create Sub2");
            assert_eq!(parent.entry.set_casefold(current_task, false), error!(ENOTEMPTY));
            assert!(parent.entry.node.info().casefold);
            assert_eq!(parent.entry.copy_child_names(), vec!["Sub2"]);

            parent
                .unlink(current_task, "sub2".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("rmdir Sub2");
            root.unlink(
                current_task,
                "parent".into(),
                UnlinkKind::Directory,
                DirectoryMode::AllowAny,
            )
            .expect("rmdir parent");
        })
        .await;
    }
}
