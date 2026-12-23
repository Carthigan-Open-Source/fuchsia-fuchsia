// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Linux DMA-BUF heaps (`/dev/dma_heap/<name>`) and the `dma-buf` file descriptors they allocate.
//!
//! Heaps are registered with [`dma_heap_device_register`], supplying an [`Alloc`] that provides
//! the backing memory. [`dma_heap_device_register_system`] registers the VMO-backed `system` heap
//! used by the opt-in `dma_heap` Starnix module, which conflicts with the `fastrpc` module because
//! both register a `system` heap.

// Required by rustc when proving `Send` for `FileSystemHandle` in `kernel.expando.get_or_init`.
#![recursion_limit = "256"]

use linux_uapi::dma_heap_allocation_data;
use starnix_core::device::DeviceOps;
use starnix_core::fs::sysfs::build_device_directory;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{DesiredAddress, MappingOptions, MemoryAccessorExt, ProtectionFlags};
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::{
    Anon, CacheMode, DEFAULT_BYTES_PER_BLOCK, DirEntry, FdFlags, FileHandle, FileObject, FileOps,
    FileSystem, FileSystemHandle, FileSystemOps, FsNodeFlags, FsNodeInfo, FsStr, FsString,
    MemoryRegularFile, NamespaceNode, SeekTarget, default_mmap,
};
use starnix_core::{
    fileops_impl_dataless, fileops_impl_noop_sync, fileops_impl_seekless, security,
};
use starnix_sync::{DmaBufNameLock, LockDepMutex};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::math::round_up_to_system_page_size;
use starnix_types::vfs::default_statfs;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{errno, error, from_status_like_fdio, off_t, statfs};
use std::sync::Arc;

struct DmaBufFs;

impl FileSystemOps for DmaBufFs {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(linux_uapi::DMA_BUF_MAGIC))
    }

    fn name(&self) -> &'static FsStr {
        "dmabuf".into()
    }

    fn format_unmounted_name(&self, local_name: &FsStr) -> Option<FsString> {
        Some(format!("/{local_name}:").into())
    }
}

fn dma_buf_fs(current_task: &CurrentTask) -> Result<FileSystemHandle, Errno> {
    struct DmaBufFsHandle(FileSystemHandle);

    let kernel = current_task.kernel();
    let fs = kernel
        .expando
        .get_or_init(|| {
            DmaBufFsHandle(
                FileSystem::new(kernel, CacheMode::Uncached, DmaBufFs, Default::default())
                    .expect("dmabuf fs constructed with valid options"),
            )
        })
        .0
        .clone();

    // The filesystem may be created after the SELinux policy is loaded, so label it here.
    security::file_system_resolve_security(current_task, &fs)?;
    Ok(fs)
}

/// Backing allocator for a `/dev/dma_heap/<name>` device.
pub trait Alloc: Send + Sync + 'static {
    /// Allocates a buffer of at least `len` bytes. Callers guarantee `len` is non-zero,
    /// page-aligned, and fits in `off_t`.
    ///
    /// The returned memory must carry `READ | WRITE | MAP | DUPLICATE | TRANSFER` rights. Without
    /// `DUPLICATE`, mapping or `get_memory` panics when the kernel derives a reduced-rights
    /// handle. `SET_PROPERTY` is optional; without it `DMA_BUF_SET_NAME` skips renaming the
    /// memory. The heap fails the allocation with `ENOMEM` if the returned memory is smaller than
    /// `len` or larger than `off_t::MAX`.
    fn alloc(&self, len: u64) -> Result<MemoryObject, Errno>;

    /// Returns whether CPU access to the buffers needs no cache maintenance.
    ///
    /// If so, `DMA_BUF_IOCTL_SYNC` validates its flags and succeeds without doing anything.
    /// Otherwise the ioctl is unsupported and fails with `ENOTTY`.
    fn is_cpu_coherent(&self) -> bool;
}

/// File operations for an allocated `dma-buf` file descriptor.
#[derive(Debug)]
pub struct DmaBufFile {
    /// Backing memory object exposed to in-kernel importers (such as device drivers).
    pub memory: Arc<MemoryObject>,
    size: off_t,
    cpu_coherent: bool,
    /// Name of the heap that allocated the buffer, reported as `exp_name` in fdinfo.
    exp_name: Arc<str>,
    /// Name set by `DMA_BUF_SET_NAME`, reported as `name` in fdinfo.
    name: LockDepMutex<Option<FsString>, DmaBufNameLock>,
}

impl DmaBufFile {
    /// Creates a `dma-buf` file backed by `memory`, failing with `ENOMEM` if its size is outside
    /// `min_len..=off_t::MAX`.
    fn new_file(
        current_task: &CurrentTask,
        memory: MemoryObject,
        min_len: u64,
        open_flags: OpenFlags,
        cpu_coherent: bool,
        exp_name: Arc<str>,
    ) -> Result<FileHandle, Errno> {
        let actual_size = memory.get_size();
        if actual_size < min_len {
            return error!(ENOMEM);
        }
        let size = off_t::try_from(actual_size).map_err(|_| errno!(ENOMEM))?;
        let node_size = usize::try_from(actual_size).map_err(|_| errno!(ENOMEM))?;

        // The inode has mode 0600 with no file type, and `st_blocks` counts 512-byte units.
        let mut node_info =
            FsNodeInfo::new(FileMode::from_bits(0o600), current_task.current_fscred());
        node_info.size = node_size;
        node_info.blocks = node_size / DEFAULT_BYTES_PER_BLOCK;

        // Each buffer gets a unique private inode on the `dmabuf` pseudo-filesystem, while
        // `FileObject` still enforces SELinux `fd { use }` across security domains.
        let fs = dma_buf_fs(current_task)?;
        let node = fs.create_node_with_flags(None, Anon {}, node_info, FsNodeFlags::IS_PRIVATE);
        let name = NamespaceNode::new_anonymous(DirEntry::new(node, None, "dmabuf".into()));

        // `open_flags` enforces CPU access on `mmap`/`get_memory`; the memory keeps its full
        // rights so in-kernel importers retain access.
        let ops = Box::new(Self {
            memory: Arc::new(memory),
            size,
            cpu_coherent,
            exp_name,
            name: LockDepMutex::new(None),
        });
        FileObject::new(current_task, ops, name, open_flags)
    }
}

impl FileOps for DmaBufFile {
    fileops_impl_dataless!();
    fileops_impl_noop_sync!();

    fn is_seekable(&self) -> bool {
        true
    }

    fn has_persistent_offsets(&self) -> bool {
        // `SEEK_END(0)` reports the buffer size without updating the file offset.
        false
    }

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        match target {
            SeekTarget::End(0) => Ok(self.size),
            SeekTarget::Set(0) => Ok(0),
            _ => error!(EINVAL),
        }
    }

    fn can_map_executable(&self) -> bool {
        // Shared DMA buffers are data-only and may be backed by device VMOs that cannot be made
        // executable; disallow `PROT_EXEC` and prevent `READ_IMPLIES_EXEC` promotion.
        false
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        // Backed by a local `MemoryObject`, so `mprotect` can upgrade a `PROT_READ` `MAP_SHARED`
        // mapping on an `O_RDWR` fd.
        true
    }

    fn get_memory(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        // `mmap` and `FileObject::get_memory` call this before checking `can_map_executable`.
        // Reject `EXEC` first so `MemoryRegularFile::get_memory` never tries to make device
        // memory executable, which panics if the memory refuses.
        if prot.contains(ProtectionFlags::EXEC) {
            return error!(EPERM);
        }
        MemoryRegularFile::get_memory(&self.memory, file, current_task, prot)
    }

    fn mmap(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        let aligned_len = round_up_to_system_page_size(length)?;
        let end = memory_offset.checked_add(aligned_len as u64).ok_or_else(|| errno!(EINVAL))?;

        // `new_file` guarantees `self.size` is non-negative.
        if end > self.size as u64 {
            return error!(EINVAL);
        }
        default_mmap(
            file,
            current_task,
            addr,
            memory_offset,
            length,
            prot_flags,
            options | MappingOptions::DONT_EXPAND,
        )
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        match request {
            // Accept both the 32-bit (`_A`) and 64-bit (`_B`) pointer-size ioctl encodings.
            linux_uapi::DMA_BUF_SET_NAME_A | linux_uapi::DMA_BUF_SET_NAME_B => {
                // Overlong names fail with `EINVAL` rather than `ENAMETOOLONG`.
                let name = current_task
                    .read_c_string_to_vec(
                        UserCString::from(arg),
                        linux_uapi::DMA_BUF_NAME_LEN as usize,
                    )
                    .map_err(|e| if e == errno!(ENAMETOOLONG) { errno!(EINVAL) } else { e })?;

                // Rename under the lock so concurrent renames leave the memory and fdinfo names
                // in agreement.
                let mut stored_name = self.name.lock();

                // VMO naming is best-effort diagnostics; skip it when `SET_PROPERTY` is absent
                // rather than failing the ioctl or panicking in `set_zx_name` on `ACCESS_DENIED`.
                if self.memory.get_rights().contains(zx::Rights::SET_PROPERTY) {
                    self.memory.set_zx_name(&name);
                }
                *stored_name = Some(name);
                Ok(SUCCESS)
            }
            linux_uapi::DMA_BUF_IOCTL_SYNC if self.cpu_coherent => {
                let sync =
                    current_task.read_object(UserRef::<linux_uapi::dma_buf_sync>::from(arg))?;
                let valid_mask = u64::from(linux_uapi::DMA_BUF_SYNC_VALID_FLAGS_MASK);
                let rw_mask = u64::from(linux_uapi::DMA_BUF_SYNC_RW);
                if (sync.flags & !valid_mask) != 0 || (sync.flags & rw_mask) == 0 {
                    return error!(EINVAL);
                }
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }

    fn extra_fdinfo(&self, file: &FileObject, _current_task: &CurrentTask) -> Option<FsString> {
        // Leave out the reader's own reference.
        let count = file.weak_handle().strong_count().saturating_sub(1);
        let mut info =
            format!("size:\t{}\ncount:\t{count}\nexp_name:\t{}\n", self.size, self.exp_name)
                .into_bytes();
        if let Some(name) = self.name.lock().as_ref() {
            info.extend_from_slice(b"name:\t");
            info.extend_from_slice(name.as_slice());
            info.push(b'\n');
        }
        Some(info.into())
    }
}

#[derive(Clone)]
struct DmaHeapFile {
    name: Arc<str>,
    allocator: Arc<dyn Alloc>,
}

impl FileOps for DmaHeapFile {
    fileops_impl_seekless!();
    fileops_impl_dataless!();
    fileops_impl_noop_sync!();

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        match request {
            linux_uapi::DMA_HEAP_IOCTL_ALLOC => {
                let user_info = UserRef::<dma_heap_allocation_data>::from(arg);
                let info = current_task.read_object(user_info)?;

                // `linux_uapi` does not export `DMA_HEAP_VALID_FD_FLAGS`.
                let valid_fd_flags = linux_uapi::O_CLOEXEC | linux_uapi::O_ACCMODE;
                if info.fd != 0
                    || (info.fd_flags & !valid_fd_flags) != 0
                    || (info.heap_flags & !u64::from(linux_uapi::DMA_HEAP_VALID_HEAP_FLAGS)) != 0
                    || info.len == 0
                {
                    return error!(EINVAL);
                }

                // An access mode of `O_ACCMODE` yields a descriptor that can neither read nor
                // write.
                let open_flags =
                    OpenFlags::from_bits_truncate(info.fd_flags) & OpenFlags::ACCESS_MASK;
                let fd_flags = if (info.fd_flags & linux_uapi::O_CLOEXEC) != 0 {
                    FdFlags::CLOEXEC
                } else {
                    FdFlags::empty()
                };
                let aligned_len = round_up_to_system_page_size(info.len)?;
                if aligned_len > off_t::MAX as u64 {
                    return error!(ENOMEM);
                }

                let memory = self.allocator.alloc(aligned_len)?;
                let file = DmaBufFile::new_file(
                    current_task,
                    memory,
                    aligned_len,
                    open_flags,
                    self.allocator.is_cpu_coherent(),
                    self.name.clone(),
                )?;
                let fd = current_task.add_file(file, fd_flags)?;
                let to_user = dma_heap_allocation_data { fd: fd.raw() as u32, ..info };

                // Leave `fd` installed on copy-out failure (matching `sys_pipe2`) to avoid racing
                // with another thread reusing `fd` in a shared fd table.
                current_task.write_object(user_info, &to_user)?;
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }
}

impl DeviceOps for DmaHeapFile {
    fn open(
        &self,
        _current_task: &CurrentTask,
        _id: DeviceId,
        _node: &NamespaceNode,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(self.clone()))
    }
}

struct SystemVmoHeap;

impl Alloc for SystemVmoHeap {
    fn alloc(&self, len: u64) -> Result<MemoryObject, Errno> {
        let vmo = zx::Vmo::create(len).map_err(|status| match status {
            zx::Status::NO_MEMORY | zx::Status::OUT_OF_RANGE => errno!(ENOMEM),
            _ => from_status_like_fdio!(status),
        })?;
        Ok(MemoryObject::from(vmo).with_zx_name(b"starnix:dma_heap:system"))
    }

    fn is_cpu_coherent(&self) -> bool {
        true
    }
}

/// Registers a character device at `/dev/dma_heap/<name>` backed by `allocator`.
///
/// Fails with `EEXIST` if a heap with the same `name` is already registered.
pub fn dma_heap_device_register<A: Alloc>(
    kernel: &Kernel,
    name: &str,
    allocator: A,
) -> Result<(), Errno> {
    let heap = DmaHeapFile { name: Arc::from(name), allocator: Arc::new(allocator) };
    let registry = &kernel.device_registry;
    registry.add_dyn_device_with_devname(
        kernel,
        name.into(),
        format!("dma_heap/{name}").as_str().into(),
        registry.objects.dma_heap_class(),
        build_device_directory,
        heap,
    )?;
    Ok(())
}

/// Registers the VMO-backed `/dev/dma_heap/system` device.
///
/// Fails with `EEXIST` if a `system` heap is already registered.
pub fn dma_heap_device_register_system(kernel: &Kernel) -> Result<(), Errno> {
    dma_heap_device_register(kernel, "system", SystemVmoHeap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux_uapi::{
        DMA_BUF_IOCTL_SYNC, DMA_BUF_NAME_LEN, DMA_BUF_SET_NAME_B, DMA_BUF_SYNC_RW,
        DMA_HEAP_IOCTL_ALLOC, O_CLOEXEC, O_RDONLY, O_RDWR, dma_buf_sync,
    };
    use starnix_core::mm::{MemoryAccessor, PAGE_SIZE};
    use starnix_core::testing::{
        anon_test_file, map_memory, map_object_anywhere, spawn_kernel_and_run,
        spawn_kernel_with_selinux_and_run,
    };
    use starnix_core::vfs::FdNumber;

    const RW_CLOEXEC: u32 = O_RDWR | O_CLOEXEC;

    /// Returns a VMO of `size` bytes with `rights`, ignoring the requested length.
    struct FixedSizeAlloc {
        size: u64,
        rights: zx::Rights,
        cpu_coherent: bool,
    }

    impl FixedSizeAlloc {
        fn new(size: u64) -> Self {
            Self { size, rights: zx::Rights::SAME_RIGHTS, cpu_coherent: true }
        }
    }

    impl Alloc for FixedSizeAlloc {
        fn alloc(&self, _len: u64) -> Result<MemoryObject, Errno> {
            let vmo = zx::Vmo::create(self.size)
                .and_then(|vmo| vmo.replace_handle(self.rights))
                .map_err(|_| errno!(ENOMEM))?;
            Ok(MemoryObject::from(vmo))
        }

        fn is_cpu_coherent(&self) -> bool {
            self.cpu_coherent
        }
    }

    /// Fails the test if the heap calls the allocator at all.
    struct UnreachableAlloc;

    impl Alloc for UnreachableAlloc {
        fn alloc(&self, len: u64) -> Result<MemoryObject, Errno> {
            panic!("allocator called with {len} bytes");
        }

        fn is_cpu_coherent(&self) -> bool {
            true
        }
    }

    fn make_heap(task: &CurrentTask, allocator: impl Alloc) -> FileHandle {
        let heap = DmaHeapFile { name: "test".into(), allocator: Arc::new(allocator) };
        anon_test_file(task, Box::new(heap), OpenFlags::RDONLY)
    }

    fn try_alloc(
        task: &CurrentTask,
        heap: &FileHandle,
        len: u64,
        fd_flags: u32,
    ) -> Result<FileHandle, Errno> {
        let req = dma_heap_allocation_data { len, fd: 0, fd_flags, heap_flags: 0 };
        let mem = map_object_anywhere(task, &req);
        heap.ioctl(task, DMA_HEAP_IOCTL_ALLOC, mem.into())?;
        let out: dma_heap_allocation_data = task.read_object(UserRef::new(mem)).expect("read");
        Ok(task.files().get(FdNumber::from_raw(out.fd as i32)).expect("get dmabuf fd"))
    }

    fn set_name(task: &CurrentTask, file: &FileHandle, name: &[u8]) -> Result<(), Errno> {
        let addr = map_memory(task, UserAddress::default(), *PAGE_SIZE);
        task.write_memory(addr, name).expect("write name");
        file.ioctl(task, DMA_BUF_SET_NAME_B, addr.into()).map(|_| ())
    }

    fn vmo_name(file: &FileHandle) -> zx::Name {
        let dmabuf = file.downcast_file::<DmaBufFile>().expect("downcast");
        dmabuf.memory.as_vmo().expect("vmo").get_name().expect("get_name")
    }

    /// Returns the `name:` line of the buffer's fdinfo, if any.
    fn fdinfo_name(task: &CurrentTask, file: &FileHandle) -> Option<String> {
        let info = file.extra_fdinfo(task).expect("fdinfo");
        let info = String::from_utf8(info.into()).expect("utf8");
        info.lines().find_map(|line| line.strip_prefix("name:\t")).map(str::to_owned)
    }

    #[::fuchsia::test]
    async fn alloc_rejects_len_beyond_off_t_before_calling_allocator() {
        spawn_kernel_and_run(async move |current_task| {
            let heap = make_heap(current_task, UnreachableAlloc);
            let len = (off_t::MAX as u64) + 1;
            assert_eq!(try_alloc(current_task, &heap, len, RW_CLOEXEC).err(), Some(errno!(ENOMEM)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn alloc_uses_actual_allocator_size() {
        spawn_kernel_and_run(async move |current_task| {
            let tiny = make_heap(current_task, FixedSizeAlloc::new(0));
            assert_eq!(
                try_alloc(current_task, &tiny, *PAGE_SIZE, RW_CLOEXEC).err(),
                Some(errno!(ENOMEM))
            );

            let two_pages = *PAGE_SIZE * 2;
            let heap = make_heap(current_task, FixedSizeAlloc::new(two_pages));
            let file = try_alloc(current_task, &heap, 100, RW_CLOEXEC).expect("alloc");
            let info = file.node().info();
            assert_eq!(info.size, two_pages as usize);
            assert_eq!(info.blocks, two_pages as usize / DEFAULT_BYTES_PER_BLOCK);
            assert_eq!(file.seek(current_task, SeekTarget::End(0)), Ok(two_pages as off_t));
            let dmabuf = file.downcast_file::<DmaBufFile>().expect("downcast");
            assert_eq!(dmabuf.memory.get_size(), two_pages);
            assert_eq!(
                file.extra_fdinfo(current_task),
                Some(format!("size:\t{two_pages}\ncount:\t1\nexp_name:\ttest\n").into()),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn read_only_fd_keeps_full_importer_rights() {
        spawn_kernel_and_run(async move |current_task| {
            let heap = make_heap(current_task, SystemVmoHeap);
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, O_RDONLY).expect("alloc");
            let cpu_memory =
                file.get_memory(current_task, None, ProtectionFlags::READ).expect("get_memory");
            assert!(!cpu_memory.get_rights().contains(zx::Rights::WRITE));
            let dmabuf = file.downcast_file::<DmaBufFile>().expect("downcast");
            assert!(dmabuf.memory.get_rights().contains(zx::Rights::READ | zx::Rights::WRITE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_memory_rejects_exec_before_making_memory_executable() {
        spawn_kernel_and_run(async move |current_task| {
            let heap = make_heap(current_task, SystemVmoHeap);
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, RW_CLOEXEC).expect("alloc");
            let prot = ProtectionFlags::READ | ProtectionFlags::EXEC;
            assert_eq!(file.ops().get_memory(&file, current_task, None, prot), error!(EPERM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn set_name_renames_memory() {
        spawn_kernel_and_run(async move |current_task| {
            let heap = make_heap(current_task, SystemVmoHeap);
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, RW_CLOEXEC).expect("alloc");
            assert_eq!(fdinfo_name(current_task, &file), None);
            assert_eq!(set_name(current_task, &file, b"cam_buf\0"), Ok(()));
            assert_eq!(vmo_name(&file), zx::Name::new_lossy("cam_buf"));
            assert_eq!(fdinfo_name(current_task, &file).as_deref(), Some("cam_buf"));

            // An overlong name fails and keeps the previous name.
            assert_eq!(
                set_name(current_task, &file, &[b'x'; DMA_BUF_NAME_LEN as usize]),
                error!(EINVAL)
            );
            assert_eq!(vmo_name(&file), zx::Name::new_lossy("cam_buf"));
            assert_eq!(fdinfo_name(current_task, &file).as_deref(), Some("cam_buf"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn sync_is_unsupported_without_cpu_coherence() {
        spawn_kernel_and_run(async move |current_task| {
            let alloc = FixedSizeAlloc { cpu_coherent: false, ..FixedSizeAlloc::new(*PAGE_SIZE) };
            let heap = make_heap(current_task, alloc);
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, RW_CLOEXEC).expect("alloc");
            let sync = dma_buf_sync { flags: u64::from(DMA_BUF_SYNC_RW) };
            let addr = map_object_anywhere(current_task, &sync);
            assert_eq!(file.ioctl(current_task, DMA_BUF_IOCTL_SYNC, addr.into()), error!(ENOTTY));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn set_name_without_set_property_skips_rename() {
        spawn_kernel_and_run(async move |current_task| {
            let rights = zx::Rights::READ
                | zx::Rights::WRITE
                | zx::Rights::MAP
                | zx::Rights::DUPLICATE
                | zx::Rights::TRANSFER;
            let heap = make_heap(
                current_task,
                FixedSizeAlloc { rights, ..FixedSizeAlloc::new(*PAGE_SIZE) },
            );
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, RW_CLOEXEC).expect("alloc");
            assert_eq!(set_name(current_task, &file, b"no_prop\0"), Ok(()));
            assert_eq!(fdinfo_name(current_task, &file).as_deref(), Some("no_prop"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn dmabuf_fs_is_labeled_when_created_after_policy_load() {
        spawn_kernel_with_selinux_and_run(async move |current_task, security_server| {
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(
                current_task,
                selinux_test_policies::HOOKS_TESTS_POLICY.to_vec(),
            )
            .expect("load policy");
            let heap = make_heap(current_task, SystemVmoHeap);
            let file = try_alloc(current_task, &heap, *PAGE_SIZE, RW_CLOEXEC).expect("alloc");
            let stat = file.fs.statfs(current_task).expect("statfs");
            assert_eq!(stat.f_type as u32, linux_uapi::DMA_BUF_MAGIC);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn device_register_system_rejects_duplicate() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            dma_heap_device_register_system(kernel).expect("register system dma_heap");
            assert_eq!(dma_heap_device_register_system(kernel), error!(EEXIST));
        })
        .await;
    }
}
