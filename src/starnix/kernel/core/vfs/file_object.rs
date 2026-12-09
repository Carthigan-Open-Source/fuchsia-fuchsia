// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::memory::MemoryObject;
use crate::mm::{
    DesiredAddress, MappingName, MappingOptions, MemoryAccessorExt, MemoryManager, ProtectionFlags,
};
use crate::power::OnWakeOps;
use crate::security;
use crate::task::{
    CurrentTask, EventHandler, Pid, WaitCallback, WaitCanceler, Waiter, register_delayed_release,
};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::file_server::serve_file;
use crate::vfs::fsverity::{
    FsVerityState, {self},
};
pub use crate::vfs::pipe::{SpliceInputBuffer, SpliceOutputBuffer};
use crate::vfs::{
    ActiveNamespaceNode, AppendLockWriteGuard, DirentSink, EpollFileObject, EpollKey, FallocMode,
    FdTableId, FileMapping, FileSystemHandle, FileWriteGuardMode, FileWriteGuardRef,
    FsNodeAttrFlags, FsNodeHandle, FsString, FscryptPolicyFlags, NamespaceNode, RecordLockCommand,
    RecordLockOwner,
};
use starnix_crypt::EncryptionKeyId;
use starnix_lifecycle::{ObjectReleaser, ReleaserAction};
use starnix_rcu::RcuAtomic;
use starnix_types::ownership::ReleaseGuard;
use starnix_uapi::mount_flags::MountFlags;

use fidl::endpoints::ProtocolMarker as _;
use fuchsia_rcu::rcu_drop;
use linux_uapi::{
    __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED, FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR, FSCRYPT_MAX_KEY_SIZE,
    FSCRYPT_MODE_AES_256_CTS, FSCRYPT_MODE_AES_256_XTS,
};
use starnix_logging::{CATEGORY_STARNIX_MM, impossible_error, log_error, track_stub};
use starnix_sync::{
    FileAsyncOwnerLock, FileEpollFilesLock, FileLeaseLock, FileObjectOffset, LockDepMutex,
};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::math::round_up_to_system_page_size;
use starnix_types::ownership::Releasable;
use starnix_uapi::arc_key::WeakKey;
use starnix_uapi::as_any::AsAny;
use starnix_uapi::auth::{CAP_FOWNER, CAP_SYS_RAWIO};
use starnix_uapi::errors::{EACCES, EAGAIN, EPERM, EROFS, ETIMEDOUT, Errno};
use starnix_uapi::file_lease::FileLeaseType;
use starnix_uapi::file_mode::Access;
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::open_flags::{AtomicOpenFlags, OpenFlags};
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    F_OWNER_PGRP, F_OWNER_PID, F_OWNER_TID, FIBMAP, FIGETBSZ, FIONBIO, FIONREAD, FIOQSIZE,
    FS_CASEFOLD_FL, FS_IOC_ADD_ENCRYPTION_KEY, FS_IOC_ENABLE_VERITY, FS_IOC_FSGETXATTR,
    FS_IOC_FSSETXATTR, FS_IOC_GET_ENCRYPTION_POLICY, FS_IOC_GET_ENCRYPTION_POLICY_EX,
    FS_IOC_MEASURE_VERITY, FS_IOC_READ_VERITY_METADATA, FS_IOC_REMOVE_ENCRYPTION_KEY,
    FS_IOC_SET_ENCRYPTION_POLICY, FS_VERITY_FL, FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
    FSCRYPT_POLICY_V2, SEEK_CUR, SEEK_DATA, SEEK_END, SEEK_HOLE, SEEK_SET, errno, error,
    fscrypt_add_key_arg, fscrypt_identifier, fsxattr, off_t, pid_t, uapi,
};
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use zerocopy::IntoBytes;

pub const MAX_LFS_FILESIZE: usize = 0x7fff_ffff_ffff_ffff;

pub fn checked_add_offset_and_length(offset: usize, length: usize) -> Result<usize, Errno> {
    let end = offset.checked_add(length).ok_or_else(|| errno!(EINVAL))?;
    if end > MAX_LFS_FILESIZE {
        return error!(EINVAL);
    }
    Ok(end)
}

#[derive(Debug)]
pub enum SeekTarget {
    /// Seek to the given offset relative to the start of the file.
    Set(off_t),
    /// Seek to the given offset relative to the current position.
    Cur(off_t),
    /// Seek to the given offset relative to the end of the file.
    End(off_t),
    /// Seek for the first data after the given offset,
    Data(off_t),
    /// Seek for the first hole after the given offset,
    Hole(off_t),
}

impl SeekTarget {
    pub fn from_raw(whence: u32, offset: off_t) -> Result<SeekTarget, Errno> {
        match whence {
            SEEK_SET => Ok(SeekTarget::Set(offset)),
            SEEK_CUR => Ok(SeekTarget::Cur(offset)),
            SEEK_END => Ok(SeekTarget::End(offset)),
            SEEK_DATA => Ok(SeekTarget::Data(offset)),
            SEEK_HOLE => Ok(SeekTarget::Hole(offset)),
            _ => error!(EINVAL),
        }
    }

    pub fn whence(&self) -> u32 {
        match self {
            Self::Set(_) => SEEK_SET,
            Self::Cur(_) => SEEK_CUR,
            Self::End(_) => SEEK_END,
            Self::Data(_) => SEEK_DATA,
            Self::Hole(_) => SEEK_HOLE,
        }
    }

    pub fn offset(&self) -> off_t {
        match self {
            Self::Set(off)
            | Self::Cur(off)
            | Self::End(off)
            | Self::Data(off)
            | Self::Hole(off) => *off,
        }
    }
}

/// Corresponds to struct file_operations in Linux, plus any filesystem-specific data.
pub trait FileOps: Send + Sync + AsAny + 'static {
    /// Called when the FileObject is opened/created
    fn open(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        Ok(())
    }

    /// Called when the FileObject is destroyed.
    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {}

    /// Called every time close() is called on this file, even if the file is not ready to be
    /// released.
    fn flush(&self, _file: &FileObject, _current_task: &CurrentTask) {}

    /// Returns whether the file has meaningful seek offsets. Returning `false` ensures
    /// `FileObject` never holds the offset or append lock when calling `read` and `write`.
    fn has_persistent_offsets(&self) -> bool {
        self.is_seekable()
    }

    /// Returns whether the file is seekable.
    fn is_seekable(&self) -> bool;

    /// Returns true if `write()` operations on the file will update the seek offset.
    fn writes_update_seek_offset(&self) -> bool {
        self.has_persistent_offsets()
    }

    /// Read from the file at an offset. If the file does not have persistent offsets (either
    /// directly, or because it is not seekable), `offset` is 0 for non-positioned operations;
    /// positioned operations on seekable files pass the caller-supplied offset.
    /// Returns the number of bytes read.
    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno>;

    /// Write to the file with an offset. If the file does not have persistent offsets (either
    /// directly, or because it is not seekable), `offset` is 0 for non-positioned operations;
    /// positioned operations on seekable files pass the caller-supplied offset.
    /// Returns the number of bytes written.
    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno>;

    /// Read from the file at an offset into a pipe during a `splice()` operation. If the file does
    /// not have persistent offsets (either directly, or because it is not seekable), `offset` is 0
    /// for non-positioned operations; positioned operations on seekable files pass the
    /// caller-supplied offset.
    /// Returns the number of bytes read.
    fn splice_read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceOutputBuffer<'_>,
        _non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.read(file, current_task, offset, data)
    }

    /// Write to the file with an offset from a pipe during a `splice()` operation. If the file
    /// does not have persistent offsets (either directly, or because it is not seekable), `offset`
    /// is 0 for non-positioned operations; positioned operations on seekable files pass the
    /// caller-supplied offset.
    /// Returns the number of bytes written.
    fn splice_write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceInputBuffer<'_>,
        _non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.write(file, current_task, offset, data)
    }

    /// Adjust the `current_offset` if the file is seekable.
    fn seek(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno>;

    /// Returns the EOF offset used for non-positioned `O_APPEND` writes (`write`/`writev` on files
    /// with persistent offsets).
    ///
    /// Positioned `O_APPEND` writes (`write_at`/`pwrite`/`pwritev`) on files with persistent
    /// offsets continue to resolve EOF via [`default_eof_offset`]. Defaults to
    /// `self.seek(file, current_task, 0, SeekTarget::End(0))`.
    fn append_eof_offset(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<off_t, Errno> {
        self.seek(file, current_task, 0, SeekTarget::End(0))
    }

    /// Syncs cached state associated with the file descriptor to persistent storage.
    ///
    /// The method blocks until the synchronization is complete.
    fn sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        file.node().ops().sync(file.node(), current_task)
    }

    /// Syncs cached data, and only enough metadata to retrieve said data, to persistent storage.
    ///
    /// The method blocks until the synchronization is complete.
    fn data_sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        // TODO(https://fxbug.dev/297305634) make a default macro once data can be done separately
        self.sync(file, current_task)
    }

    /// Returns a VMO representing this file. At least the requested protection flags must
    /// be set on the VMO. Reading or writing the VMO must read or write the file. If this is not
    /// possible given the requested protection, an error must be returned.
    /// The `length` is a hint for the desired size of the VMO. The returned VMO may be larger or
    /// smaller than the requested length.
    /// This method is typically called by [`Self::mmap`].
    fn get_memory(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        _prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        error!(ENODEV)
    }

    /// Whether `default_mmap` should speculatively request `ProtectionFlags::WRITE` when creating
    /// a `MAP_SHARED` mapping on a writable file whose requested `prot_flags` omit `WRITE`, so a
    /// subsequent `mprotect(PROT_WRITE)` can upgrade the mapping.
    ///
    /// Defaults to `false` so remote files (which cache only read-only and read-exec handles) and
    /// special objects (such as BPF maps) do not pay uncached `WRITE` fetches or receive
    /// unexpected writable handles on `PROT_READ` mmaps.
    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        false
    }

    /// Responds to an mmap call. The default implementation calls [`Self::get_memory`] to get a VMO
    /// and then maps it with [`crate::mm::MemoryManager::map`].
    /// Only implement this trait method if your file needs to control mapping, or record where
    /// a VMO gets mapped.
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
        default_mmap(file, current_task, addr, memory_offset, length, prot_flags, options)
    }

    /// Returns whether [`Self::mmap`] can map the file with `PROT_EXEC`, if the file can otherwise
    /// be executed (see [`FileObject::can_exec`]).
    ///
    /// Files whose `mmap()` maps memory that can't be executable, e.g. memory shared with Starnix,
    /// must return `false`, so that `PROT_EXEC` isn't implied when mapping them (e.g. by the
    /// `READ_IMPLIES_EXEC` personality) and `me` isn't reported in `/proc/[pid]/smaps`.
    fn can_map_executable(&self) -> bool {
        true
    }

    /// Respond to a `getdents` or `getdents64` calls.
    ///
    /// The `file.offset` lock will be held while entering this method. The implementation must look
    /// at `sink.offset()` to read the current offset into the file.
    fn readdir(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        error!(ENOTDIR)
    }

    /// Establish a one-shot, edge-triggered, asynchronous wait for the given FdEvents for the
    /// given file and task. Returns `None` if this file does not support blocking waits.
    ///
    /// Active events are not considered. This is similar to the semantics of the
    /// ZX_WAIT_ASYNC_EDGE flag on zx_wait_async. To avoid missing events, the caller must call
    /// query_events after calling this.
    ///
    /// If your file does not support blocking waits, leave this as the default implementation.
    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _waiter: &Waiter,
        _events: FdEvents,
        _handler: EventHandler,
    ) -> Option<WaitCanceler> {
        None
    }

    /// The events currently active on this file.
    ///
    /// If this function returns `POLLIN` or `POLLOUT`, then FileObject will
    /// add `POLLRDNORM` and `POLLWRNORM`, respective, which are equivalent in
    /// the Linux UAPI.
    ///
    /// See https://linux.die.net/man/2/poll
    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(FdEvents::POLLIN | FdEvents::POLLOUT)
    }

    /// Returns whether `query_events` alone reports the current readiness of this file.
    ///
    /// poll(2) and select(2) use this to skip `wait_async`, and the waiter it requires, when they
    /// do not block: when a file is already ready or the timeout has expired. Only return `true`
    /// if `wait_async` merely arms a notification for future events and has no side effect that
    /// `query_events` depends on.
    fn can_query_events_without_wait(&self) -> bool {
        false
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _request: u32,
        _arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        error!(ENOTTY)
    }

    fn fcntl(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        cmd: u32,
        _arg: u64,
    ) -> Result<SyscallResult, Errno> {
        default_fcntl(cmd)
    }

    /// Manipulates allocated disk space for this open file.
    ///
    /// Callers should use [`FileObject::fallocate`], which validates the byte range, acquires the
    /// append lock, and updates timestamps. Implementations that modify the file must validate
    /// `mode`, size limits ([`FsNode::check_size_limit`]), and seals, then invoke
    /// [`FsNode::clear_privilege_bits`] before mutating the file.
    fn fallocate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _mode: FallocMode,
        _offset: u64,
        _length: u64,
    ) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    /// Return a handle that allows access to this file descritor through the zxio protocols.
    ///
    /// If None is returned, the file will act as if it was a fd to `/dev/null`.
    fn to_handle(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        serve_file(current_task, file, current_task.current_creds().clone())
            .map(|c| Some(c.0.into_channel().into()))
    }

    // Return a vector of handles. This is used in situations where there is more than one handle
    // associated with this file descriptor.
    //
    // In Fuchsia, there is an expectation that there is a 1:1 mapping between a file descriptor and
    // a handle. In general, we do not want to violate that rule. This function is intended to used
    // in very limited circumstances (compatibility with Linux and Binder), where we need to violate
    // rule.
    //
    // Specifically, we are using this to implement SyncFiles correctly, where a single SyncFile can
    // represent multiple SyncPoints. Each SyncPoint contains a zx::Counter.
    //
    // If you chose to implement this function, to_handle() should return an error. You must also be
    // aware that if these handles are passed to Fuchsia over Binder, they will be represented as
    // single file descriptor, and you should use the composite_fd library to manage that file
    // descriptor.
    fn get_handles(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<Vec<zx::NullableHandle>, Errno> {
        error!(ENOTSUP)
    }

    /// Returns the associated Pid.
    ///
    /// Used by pidfd and `/proc/<pid>`. Unlikely to be used by other files.
    fn as_pid(&self, _file: &FileObject) -> Result<Pid, Errno> {
        error!(EBADF)
    }

    fn readahead(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _length: usize,
    ) -> Result<(), Errno> {
        error!(EINVAL)
    }

    /// Extra information that is included in the /proc/<pid>/fdfino/<fd> entry.
    fn extra_fdinfo(&self, _file: &FileHandle, _current_task: &CurrentTask) -> Option<FsString> {
        None
    }

    /// Returns a token for the underlying Fuchsia file and the byte offset within that file, if
    /// supported.
    fn get_file_token(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FileToken, Errno> {
        error!(ENOTSUP)
    }
}

/// Holds a `fuchsia.io/Node.GetToken` token for an underlying Fuchsia file, its byte offset within
/// that file, and the temporary `fidl_fuchsia_io::FileSynchronousProxy` keeping the token
/// registered until the caller finishes using it.
pub struct FileToken {
    pub token: zx::Event,
    pub offset: u64,
    pub keep_alive: fidl_fuchsia_io::FileSynchronousProxy,
}

impl FileToken {
    pub fn add_offset(mut self, delta: u64) -> Result<Self, Errno> {
        self.offset = self.offset.checked_add(delta).ok_or_else(|| errno!(EINVAL))?;
        Ok(self)
    }
}

/// Marker trait for implementation of FileOps that do not need to implement `close` and can
/// then pass a wrapper object as the `FileOps` implementation.
pub trait CloseFreeSafe {}
impl<T: FileOps + CloseFreeSafe, P: Deref<Target = T> + Send + Sync + 'static> FileOps for P {
    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        // This method cannot be delegated. T being `CloseFreeSafe` this is fine.
    }

    fn flush(&self, file: &FileObject, current_task: &CurrentTask) {
        self.deref().flush(file, current_task)
    }

    fn has_persistent_offsets(&self) -> bool {
        self.deref().has_persistent_offsets()
    }

    fn writes_update_seek_offset(&self) -> bool {
        self.deref().writes_update_seek_offset()
    }

    fn is_seekable(&self) -> bool {
        self.deref().is_seekable()
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        self.deref().read(file, current_task, offset, data)
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.deref().write(file, current_task, offset, data)
    }

    fn splice_read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceOutputBuffer<'_>,
        non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.deref().splice_read(file, current_task, offset, data, non_blocking)
    }

    fn splice_write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceInputBuffer<'_>,
        non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.deref().splice_write(file, current_task, offset, data, non_blocking)
    }

    fn seek(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        self.deref().seek(file, current_task, current_offset, target)
    }

    fn append_eof_offset(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<off_t, Errno> {
        self.deref().append_eof_offset(file, current_task)
    }

    fn sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.deref().sync(file, current_task)
    }

    fn data_sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.deref().data_sync(file, current_task)
    }

    fn get_memory(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.deref().get_memory(file, current_task, length, prot)
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.deref().supports_shared_mmap_write_upgrade()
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
        self.deref().mmap(file, current_task, addr, memory_offset, length, prot_flags, options)
    }

    fn can_map_executable(&self) -> bool {
        self.deref().can_map_executable()
    }

    fn readdir(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        self.deref().readdir(file, current_task, sink)
    }

    fn wait_async(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        self.deref().wait_async(file, current_task, waiter, events, handler)
    }

    fn query_events(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        self.deref().query_events(file, current_task)
    }

    fn can_query_events_without_wait(&self) -> bool {
        self.deref().can_query_events_without_wait()
    }

    fn ioctl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        self.deref().ioctl(file, current_task, request, arg)
    }

    fn fcntl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        cmd: u32,
        arg: u64,
    ) -> Result<SyscallResult, Errno> {
        self.deref().fcntl(file, current_task, cmd, arg)
    }

    fn fallocate(
        &self,
        guard: &AppendLockWriteGuard<'_>,
        file: &FileObject,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        self.deref().fallocate(guard, file, current_task, mode, offset, length)
    }

    fn to_handle(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        self.deref().to_handle(file, current_task)
    }

    fn get_handles(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Vec<zx::NullableHandle>, Errno> {
        self.deref().get_handles(file, current_task)
    }

    fn as_pid(&self, file: &FileObject) -> Result<Pid, Errno> {
        self.deref().as_pid(file)
    }

    fn readahead(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        length: usize,
    ) -> Result<(), Errno> {
        self.deref().readahead(file, current_task, offset, length)
    }

    fn extra_fdinfo(&self, file: &FileHandle, current_task: &CurrentTask) -> Option<FsString> {
        self.deref().extra_fdinfo(file, current_task)
    }

    fn get_file_token(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FileToken, Errno> {
        self.deref().get_file_token(file, current_task)
    }
}

pub fn default_eof_offset(file: &FileObject, current_task: &CurrentTask) -> Result<off_t, Errno> {
    Ok(file.node().get_size(current_task)? as off_t)
}

/// Implement the seek method for a file. The computation from the end of the file must be provided
/// through a callback.
///
/// Errors if the calculated offset is invalid.
///
/// - `current_offset`: The current position
/// - `target`: The location to seek to.
/// - `compute_end`: Compute the new offset from the end. Return an error if the operation is not
///    supported.
pub fn default_seek<F>(
    current_offset: off_t,
    target: SeekTarget,
    compute_end: F,
) -> Result<off_t, Errno>
where
    F: FnOnce() -> Result<off_t, Errno>,
{
    let new_offset = match target {
        SeekTarget::Set(offset) => Some(offset),
        SeekTarget::Cur(offset) => current_offset.checked_add(offset),
        SeekTarget::End(offset) => compute_end()?.checked_add(offset),
        SeekTarget::Data(offset) => {
            let eof = compute_end().unwrap_or(off_t::MAX);
            if offset >= eof {
                return error!(ENXIO);
            }
            Some(offset)
        }
        SeekTarget::Hole(offset) => {
            let eof = compute_end()?;
            if offset >= eof {
                return error!(ENXIO);
            }
            Some(eof)
        }
    }
    .ok_or_else(|| errno!(EINVAL))?;

    if new_offset < 0 {
        return error!(EINVAL);
    }

    Ok(new_offset)
}

/// Implement the seek method for a file without an upper bound on the resulting offset.
///
/// This is useful for files without a defined size.
///
/// Errors if the calculated offset is invalid.
///
/// - `current_offset`: The current position
/// - `target`: The location to seek to.
pub fn unbounded_seek(current_offset: off_t, target: SeekTarget) -> Result<off_t, Errno> {
    default_seek(current_offset, target, || Ok(MAX_LFS_FILESIZE as off_t))
}

#[macro_export]
macro_rules! fileops_impl_delegate_read_write_and_seek {
    ($self:ident, $delegate:expr) => {
        fn is_seekable(&self) -> bool {
            true
        }

        fn read(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            data: &mut dyn $crate::vfs::buffers::OutputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            $delegate.read(file, current_task, offset, data)
        }

        fn write(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            data: &mut dyn $crate::vfs::buffers::InputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            $delegate.write(file, current_task, offset, data)
        }

        fn splice_read(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            data: &mut $crate::vfs::SpliceOutputBuffer<'_>,
            non_blocking: bool,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            $delegate.splice_read(file, current_task, offset, data, non_blocking)
        }

        fn splice_write(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            data: &mut $crate::vfs::SpliceInputBuffer<'_>,
            non_blocking: bool,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            $delegate.splice_write(file, current_task, offset, data, non_blocking)
        }

        fn seek(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            current_offset: starnix_uapi::off_t,
            target: $crate::vfs::SeekTarget,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            $delegate.seek(file, current_task, current_offset, target)
        }

        fn append_eof_offset(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            $delegate.append_eof_offset(file, current_task)
        }
    };
}

/// Implements [`FileOps::seek`] in a way that makes sense for seekable files.
#[macro_export]
macro_rules! fileops_impl_seekable {
    () => {
        fn is_seekable(&self) -> bool {
            true
        }

        fn seek(
            &self,
            file: &$crate::vfs::FileObject,
            current_task: &$crate::task::CurrentTask,
            current_offset: starnix_uapi::off_t,
            target: $crate::vfs::SeekTarget,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            $crate::vfs::default_seek(current_offset, target, || {
                $crate::vfs::default_eof_offset(file, current_task)
            })
        }
    };
}

/// Implements [`FileOps`] methods in a way that makes sense for non-seekable files.
#[macro_export]
macro_rules! fileops_impl_nonseekable {
    () => {
        fn is_seekable(&self) -> bool {
            false
        }

        fn seek(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _current_offset: starnix_uapi::off_t,
            _target: $crate::vfs::SeekTarget,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ESPIPE)
        }
    };
}

/// Implements [`FileOps::seek`] methods in a way that makes sense for files that ignore
/// seeking operations and always read/write at offset 0.
#[macro_export]
macro_rules! fileops_impl_seekless {
    () => {
        fn has_persistent_offsets(&self) -> bool {
            false
        }

        fn is_seekable(&self) -> bool {
            true
        }

        fn seek(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _current_offset: starnix_uapi::off_t,
            _target: $crate::vfs::SeekTarget,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            Ok(0)
        }
    };
}

#[macro_export]
macro_rules! fileops_impl_dataless {
    () => {
        fn write(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _offset: usize,
            _data: &mut dyn $crate::vfs::buffers::InputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EINVAL)
        }

        fn read(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _offset: usize,
            _data: &mut dyn $crate::vfs::buffers::OutputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EINVAL)
        }
    };
}

/// Implements [`FileOps`] methods in a way that makes sense for directories. You must implement
/// [`FileOps::seek`] and [`FileOps::readdir`].
#[macro_export]
macro_rules! fileops_impl_directory {
    () => {
        fn is_seekable(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _offset: usize,
            _data: &mut dyn $crate::vfs::buffers::OutputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EISDIR)
        }

        fn write(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            _offset: usize,
            _data: &mut dyn $crate::vfs::buffers::InputBuffer,
        ) -> Result<usize, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EISDIR)
        }
    };
}

#[macro_export]
macro_rules! fileops_impl_unbounded_seek {
    () => {
        fn seek(
            &self,
            _file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
            current_offset: starnix_uapi::off_t,
            target: $crate::vfs::SeekTarget,
        ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
            $crate::vfs::unbounded_seek(current_offset, target)
        }
    };
}

#[macro_export]
macro_rules! fileops_impl_noop_sync {
    () => {
        fn sync(
            &self,
            file: &$crate::vfs::FileObject,
            _current_task: &$crate::task::CurrentTask,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            if !file.node().is_reg() && !file.node().is_dir() && !file.node().is_blk() {
                return starnix_uapi::error!(EINVAL);
            }
            Ok(())
        }
    };
}

// Public re-export of macros allows them to be used like regular rust items.

pub use fileops_impl_dataless;
pub use fileops_impl_delegate_read_write_and_seek;
pub use fileops_impl_directory;
pub use fileops_impl_nonseekable;
pub use fileops_impl_noop_sync;
pub use fileops_impl_seekable;
pub use fileops_impl_seekless;
pub use fileops_impl_unbounded_seek;
pub const AES256_KEY_SIZE: usize = 32;

/// Minimum raw wrapping key size accepted by `FS_IOC_ADD_ENCRYPTION_KEY`, per Linux
/// `Documentation/filesystems/fscrypt.rst`.
const FSCRYPT_MIN_KEY_SIZE: u32 = 16;

/// Maximum hardware-wrapped key size accepted by `FS_IOC_ADD_ENCRYPTION_KEY` when
/// `__FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED` is set on a mount supporting hardware-wrapped keys.
const FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE: u32 = 128;

fn fscrypt_add_encryption_key(
    file: &FileObject,
    current_task: &CurrentTask,
    arg: SyscallArg,
) -> Result<SyscallResult, Errno> {
    let fs = file.node().fs();
    let crypt_service = fs.crypt_service().ok_or_else(|| errno!(ENOTSUP))?;
    let fscrypt_add_key_ref = UserRef::<fscrypt_add_key_arg>::from(arg);
    let mut fscrypt_add_key_arg = current_task.read_object(fscrypt_add_key_ref)?;
    if fscrypt_add_key_arg.__reserved != [0; 7] || fscrypt_add_key_arg.key_spec.__reserved != 0 {
        return error!(EINVAL);
    }
    let (max_key_size, hw_wrapped) = match fscrypt_add_key_arg.__flags {
        0 => (FSCRYPT_MAX_KEY_SIZE, false),
        __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED => (FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE, true),
        _ => return error!(EINVAL),
    };
    match fscrypt_add_key_arg.key_spec.type_ {
        FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER => {
            if fscrypt_add_key_arg.key_spec.u.as_bytes().iter().any(|&b| b != 0) {
                return error!(EINVAL);
            }
        }
        FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR => {
            if hw_wrapped {
                return error!(EINVAL);
            }
        }
        _ => return error!(EINVAL),
    }
    if fscrypt_add_key_arg.key_id != 0 {
        if fscrypt_add_key_arg.raw_size != 0 {
            return error!(EINVAL);
        }
    } else if fscrypt_add_key_arg.raw_size < FSCRYPT_MIN_KEY_SIZE
        || fscrypt_add_key_arg.raw_size > max_key_size
    {
        return error!(EINVAL);
    }

    if hw_wrapped && !fs.supports_hw_wrapped_keys() {
        return error!(ENOTSUP);
    }
    if fscrypt_add_key_arg.key_id != 0 {
        track_stub!(TODO("https://fxbug.dev/375649227"), "non-zero key ids");
        return error!(ENOTSUP);
    }
    if fscrypt_add_key_arg.key_spec.type_ == FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR {
        track_stub!(TODO("https://fxbug.dev/375648306"), "fscrypt descriptor type");
        return error!(ENOTSUP);
    }

    let key_ref_addr = fscrypt_add_key_ref.next()?.addr();
    let mut key_buf = [0u8; FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE as usize];
    let mut key_buf = scopeguard::guard(&mut key_buf, |buf| {
        buf.fill(0);
        std::hint::black_box(buf);
    });
    let key = &mut key_buf[..fscrypt_add_key_arg.raw_size as usize];
    current_task.read_memory_to_slice(key_ref_addr, key)?;
    let user_id = current_task.current_creds().uid;

    let key_identifier = crypt_service.add_wrapping_key(key, user_id)?;
    fscrypt_add_key_arg.key_spec.u.identifier =
        fscrypt_identifier { value: key_identifier, ..Default::default() };
    current_task.write_object(fscrypt_add_key_ref, &fscrypt_add_key_arg)?;
    Ok(SUCCESS)
}

fn fscrypt_remove_encryption_key(
    file: &FileObject,
    current_task: &CurrentTask,
    arg: SyscallArg,
) -> Result<SyscallResult, Errno> {
    let fs = file.node().fs();
    let crypt_service = fs.crypt_service().ok_or_else(|| errno!(ENOTSUP))?;
    let fscrypt_remove_key_arg_ref = UserRef::<uapi::fscrypt_remove_key_arg>::from(arg);
    let fscrypt_remove_key_arg = current_task.read_object(fscrypt_remove_key_arg_ref)?;
    if fscrypt_remove_key_arg.__reserved != [0; 5]
        || fscrypt_remove_key_arg.key_spec.__reserved != 0
    {
        return error!(EINVAL);
    }
    let identifier = match fscrypt_remove_key_arg.key_spec.type_ {
        FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER => {
            // SAFETY: `key_spec.type_` is `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`, and `read_object`
            // initialized all bytes of the `[u8; N]` union.
            unsafe { fscrypt_remove_key_arg.key_spec.u.identifier.value }
        }
        FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR => {
            track_stub!(TODO("https://fxbug.dev/375648306"), "fscrypt descriptor type");
            return error!(ENOTSUP);
        }
        _ => return error!(EINVAL),
    };
    let user_id = current_task.current_creds().uid;
    crypt_service.forget_wrapping_key(identifier, user_id)?;
    // Directories that use the key can be locked now. Uses of cached entries in locked
    // directories are not recorded, so drop the uses recorded while they were unlocked.
    // A lookup that checked its directory before the key was removed can still record a
    // use after this, which only keeps that entry cached for one more pass.
    fs.forget_dir_entry_uses();
    let status_flags_addr = (fscrypt_remove_key_arg_ref.addr()
        + std::mem::offset_of!(uapi::fscrypt_remove_key_arg, removal_status_flags))?;
    // TODO(https://fxbug.dev/358420498): `removal_status_flags` is currently cleared to `0` to
    // avoid stale values and does not yet populate `FSCRYPT_KEY_REMOVAL_STATUS_FLAG_OTHER_USERS`
    // or `FSCRYPT_KEY_REMOVAL_STATUS_FLAG_FILES_BUSY`.
    current_task.write_object(status_flags_addr.into(), &0u32)?;
    Ok(SUCCESS)
}

/// Universal VFS ioctl dispatcher for [`FileObject`].
///
/// Handles generic file system ioctls (such as non-blocking mode toggles, block size queries,
/// and file cloning) at the VFS layer without delegating to underlying device drivers.
///
/// Returns `Some(result)` if the ioctl command is handled by the VFS layer, or `None` if the
/// command is unhandled and should be dispatched to [`FileOps::ioctl`].
pub fn default_vfs_ioctl(
    file: &FileObject,
    current_task: &CurrentTask,
    request: u32,
    arg: SyscallArg,
) -> Result<Option<SyscallResult>, Errno> {
    match request {
        FIGETBSZ if file.node().is_reg() || file.node().is_dir() => {
            let blocksize = file.node().stat(current_task)?.st_blksize;
            current_task.write_object(arg.into(), &blocksize)?;
            Ok(Some(SUCCESS))
        }
        FIONBIO => {
            let arg_ref = UserAddress::from(arg).into();
            let arg: i32 = current_task.read_object(arg_ref)?;
            let val = if arg == 0 {
                // Clear the NONBLOCK flag
                OpenFlags::empty()
            } else {
                // Set the NONBLOCK flag
                OpenFlags::NONBLOCK
            };
            file.update_file_flags(val, OpenFlags::NONBLOCK);
            Ok(Some(SUCCESS))
        }
        FIOQSIZE if file.node().is_reg() || file.node().is_dir() => {
            let size = file.node().stat(current_task)?.st_size;
            current_task.write_object(arg.into(), &size)?;
            Ok(Some(SUCCESS))
        }
        FIONREAD if file.node().is_reg() => {
            track_stub!(TODO("https://fxbug.dev/322874897"), "FIONREAD");
            let size =
                file.node().fetch_and_refresh_info(current_task).map_err(|_| errno!(EINVAL))?.size;
            let offset = usize::try_from(file.offset.read()).map_err(|_| errno!(EINVAL))?;
            let remaining =
                if size < offset { 0 } else { i32::try_from(size - offset).unwrap_or(i32::MAX) };
            current_task.write_object(arg.into(), &remaining)?;
            Ok(Some(SUCCESS))
        }
        FS_IOC_FSGETXATTR => {
            track_stub!(TODO("https://fxbug.dev/322875209"), "FS_IOC_FSGETXATTR");
            let arg = UserAddress::from(arg).into();
            current_task.write_object(arg, &fsxattr::default())?;
            Ok(Some(SUCCESS))
        }
        FS_IOC_FSSETXATTR => {
            track_stub!(TODO("https://fxbug.dev/322875271"), "FS_IOC_FSSETXATTR");
            let arg = UserAddress::from(arg).into();
            let _: fsxattr = current_task.read_object(arg)?;
            Ok(Some(SUCCESS))
        }
        uapi::FS_IOC_GETFLAGS => {
            track_stub!(TODO("https://fxbug.dev/322874935"), "FS_IOC_GETFLAGS");
            let arg = UserRef::<u32>::from(arg);
            let mut flags: u32 = 0;
            if matches!(*file.node().fsverity.lock(), FsVerityState::FsVerity) {
                flags |= FS_VERITY_FL;
            }
            if file.node().info().casefold {
                flags |= FS_CASEFOLD_FL;
            }
            current_task.write_object(arg, &flags)?;
            Ok(Some(SUCCESS))
        }
        uapi::FS_IOC_SETFLAGS => {
            track_stub!(TODO("https://fxbug.dev/322875367"), "FS_IOC_SETFLAGS");
            // In Linux, FS_IOC_SETFLAGS operates on the mount and inode ownership rather than
            // requiring an FD opened for writing (directories can only be opened O_RDONLY) or
            // checking DAC write permissions on the file mode.
            file.name.mount.check_readonly_filesystem()?;
            let arg = UserRef::<u32>::from(arg);
            let flags: u32 = current_task.read_object(arg)?;
            let new_casefold = flags & FS_CASEFOLD_FL != 0;
            file.name.entry.set_casefold(current_task, new_casefold)?;

            Ok(Some(SUCCESS))
        }
        FS_IOC_ENABLE_VERITY if file.node().is_reg() || file.node().is_dir() => {
            fsverity::ioctl::enable(current_task, UserAddress::from(arg).into(), file).map(Some)
        }
        FS_IOC_MEASURE_VERITY => {
            fsverity::ioctl::measure(current_task, UserAddress::from(arg).into(), file).map(Some)
        }
        FS_IOC_READ_VERITY_METADATA => {
            fsverity::ioctl::read_metadata(current_task, UserAddress::from(arg).into(), file)
                .map(Some)
        }
        FS_IOC_ADD_ENCRYPTION_KEY => fscrypt_add_encryption_key(file, current_task, arg).map(Some),
        FS_IOC_SET_ENCRYPTION_POLICY => {
            let crypt_service = file.node().fs().crypt_service().ok_or_else(|| errno!(ENOTSUP))?;
            let fscrypt_policy_ref = UserRef::<uapi::fscrypt_policy_v2>::from(arg);
            let policy = current_task.read_object(fscrypt_policy_ref)?;
            if policy.version as u32 != FSCRYPT_POLICY_V2 {
                track_stub!(TODO("https://fxbug.dev/375649656"), "fscrypt policy v1");
                return error!(ENOTSUP);
            }
            if policy.contents_encryption_mode as u32 != FSCRYPT_MODE_AES_256_XTS {
                track_stub!(
                    TODO("https://fxbug.dev/375684057"),
                    "fscrypt encryption modes",
                    policy.contents_encryption_mode
                );
            }
            if policy.filenames_encryption_mode as u32 != FSCRYPT_MODE_AES_256_CTS {
                track_stub!(
                    TODO("https://fxbug.dev/375684057"),
                    "fscrypt encryption modes",
                    policy.filenames_encryption_mode
                );
            }
            let user_id = current_task.current_creds().uid;
            if user_id != file.node().info().uid {
                security::check_task_capable(current_task, CAP_FOWNER)
                    .map_err(|_| errno!(EACCES))?;
            }

            if let Some(users) =
                crypt_service.get_users_for_key(EncryptionKeyId::from(policy.master_key_identifier))
            {
                if !users.contains(&user_id) {
                    return error!(ENOKEY);
                }
            } else {
                track_stub!(
                    TODO("https://fxbug.dev/375067633"),
                    "users with CAP_FOWNER can set encryption policies with unadded keys"
                );
                return error!(ENOKEY);
            }

            // Like Linux, reject flags that aren't defined rather than silently ignoring them.
            let flags =
                FscryptPolicyFlags::from_bits(policy.flags).ok_or_else(|| errno!(EINVAL))?;
            let supported_flags = FscryptPolicyFlags::PAD_8
                | FscryptPolicyFlags::PAD_16
                | FscryptPolicyFlags::IV_INO_LBLK_64
                | FscryptPolicyFlags::IV_INO_LBLK_32;
            if !supported_flags.contains(flags) {
                track_stub!(
                    TODO("https://fxbug.dev/375700939"),
                    "fscrypt policy flags",
                    policy.flags
                );
                return error!(EINVAL);
            }
            if flags.contains(FscryptPolicyFlags::IV_INO_LBLK_64)
                && flags.contains(FscryptPolicyFlags::IV_INO_LBLK_32)
            {
                return error!(EINVAL);
            }
            let new_policy = crate::vfs::FscryptNodePolicy {
                key_identifier: policy.master_key_identifier,
                flags,
            };

            let attributes = file.node().fetch_and_refresh_info(current_task)?;
            if let Some(existing_policy) = &attributes.encryption_policy {
                // TODO(https://fxbug.dev/567619442): Legacy directories formatted before fxfs
                // persisted policy flags in `DirType` only report `PAD_16`, even on legacy eMMC
                // devices that used `PAD_16 | IV_INO_LBLK_32`. Allow `PAD_16 | IV_INO_LBLK_32` to
                // match an existing `PAD_16` policy until support for those legacy devices is
                // dropped.
                let is_legacy_lblk32_fallback = existing_policy.flags == FscryptPolicyFlags::PAD_16
                    && new_policy.flags
                        == (FscryptPolicyFlags::PAD_16 | FscryptPolicyFlags::IV_INO_LBLK_32);
                if existing_policy.key_identifier != new_policy.key_identifier
                    || (existing_policy.flags != new_policy.flags && !is_legacy_lblk32_fallback)
                {
                    return error!(EEXIST);
                }
            } else {
                // Don't deadlock! update_attributes will also lock the attributes.
                std::mem::drop(attributes);
                file.node().update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
                    info.encryption_policy = Some(new_policy);
                    Ok(())
                })?;
            }
            Ok(Some(SUCCESS))
        }
        FS_IOC_GET_ENCRYPTION_POLICY => {
            let attributes = file.node().fetch_and_refresh_info(current_task)?;
            if attributes.encryption_policy.is_some() {
                // `FS_IOC_GET_ENCRYPTION_POLICY` only supports v1 policies and returns `EINVAL`
                // when the file is encrypted with a v2 policy.
                return error!(EINVAL);
            }
            error!(ENODATA)
        }
        FS_IOC_GET_ENCRYPTION_POLICY_EX => {
            let Some(node_policy) =
                file.node().fetch_and_refresh_info(current_task)?.encryption_policy
            else {
                return error!(ENODATA);
            };

            let policy_size_ref = UserRef::<u64>::from(arg);
            let policy_size = current_task.read_object(policy_size_ref.clone())?;
            let v2_size = std::mem::size_of::<uapi::fscrypt_policy_v2>() as u64;
            if policy_size < v2_size {
                return error!(EOVERFLOW);
            }

            // Starnix/Fxfs only supports v2 policies with AES-256-XTS for contents and
            // AES-256-CTS for filenames (see https://fxbug.dev/375684057), so only `key_identifier`
            // and `flags` are persisted on the node.
            let policy = uapi::fscrypt_policy_v2 {
                version: FSCRYPT_POLICY_V2 as u8,
                contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS as u8,
                filenames_encryption_mode: FSCRYPT_MODE_AES_256_CTS as u8,
                flags: node_policy.flags.bits(),
                log2_data_unit_size: 0,
                __reserved: [0; 3],
                master_key_identifier: node_policy.key_identifier,
            };

            current_task.write_object(policy_size_ref.clone(), &v2_size)?;
            let policy_ref = policy_size_ref.next()?.cast::<uapi::fscrypt_policy_v2>();
            current_task.write_object(policy_ref, &policy)?;
            Ok(Some(SUCCESS))
        }
        FS_IOC_REMOVE_ENCRYPTION_KEY => {
            fscrypt_remove_encryption_key(file, current_task, arg).map(Some)
        }
        linux_uapi::FICLONE | linux_uapi::FICLONERANGE | linux_uapi::FIDEDUPERANGE => {
            error!(EOPNOTSUPP)
        }
        _ => Ok(None),
    }
}

pub fn default_fcntl(cmd: u32) -> Result<SyscallResult, Errno> {
    track_stub!(TODO("https://fxbug.dev/322875704"), "default fcntl", cmd);
    error!(EINVAL)
}

pub fn default_mmap(
    file: &FileObject,
    current_task: &CurrentTask,
    addr: DesiredAddress,
    memory_offset: u64,
    length: usize,
    prot_flags: ProtectionFlags,
    mut options: MappingOptions,
) -> Result<UserAddress, Errno> {
    fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "FileOpsDefaultMmap");
    let min_memory_size = (memory_offset as usize)
        .checked_add(round_up_to_system_page_size(length)?)
        .ok_or_else(|| errno!(EINVAL))?;

    // Write guard is necessary only for shared mappings. Note that this doesn't depend on
    // `prot_flags` since these can be changed later with `mprotect()`.
    let mut file_write_guard = if options.contains(MappingOptions::SHARED) && file.can_write() {
        let node = &file.name.entry.node;
        let state = node.write_guard_state.lock();

        // `F_SEAL_WRITE` blocks any `MAP_SHARED` mapping on a writable file.
        // `F_SEAL_FUTURE_WRITE` allows `mmap(PROT_READ)`, but blocks `mprotect(PROT_WRITE)`.
        let seals = state.get_seals().unwrap_or(SealFlags::empty());
        if seals.contains(SealFlags::WRITE) {
            return error!(EPERM);
        }
        if seals.contains(SealFlags::FUTURE_WRITE) && !prot_flags.contains(ProtectionFlags::WRITE) {
            None
        } else {
            Some(FileWriteGuardMode::WriteMapping)
        }
    } else {
        None
    };

    let memory = if options.contains(MappingOptions::SHARED) {
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "GetSharedVmo");
        let memory = if file_write_guard == Some(FileWriteGuardMode::WriteMapping)
            && !prot_flags.contains(ProtectionFlags::WRITE)
            && file.ops.supports_shared_mmap_write_upgrade()
        {
            match file.ops.get_memory(
                file,
                current_task,
                Some(min_memory_size),
                prot_flags | ProtectionFlags::WRITE,
            ) {
                Ok(memory) => memory,
                // Falling back to `prot_flags` without `WRITE` on `EACCES`, `EPERM`, or `EROFS`
                // allows `O_RDWR` wrappers (such as overlayfs, loop, or FUSE passthrough) over
                // `O_RDONLY` or `F_SEAL_FUTURE_WRITE` backing files to map read-only, with
                // subsequent `mprotect(PROT_WRITE)` failing with `EACCES`. Direct `F_SEAL_WRITE`
                // files are rejected above; wrapped `F_SEAL_WRITE` files also fall back to a
                // non-upgradable read-only mapping here because `get_memory` does not distinguish
                // `F_SEAL_WRITE` from `F_SEAL_FUTURE_WRITE`. Other errors propagate directly.
                Err(e) if matches!(e.code, EACCES | EPERM | EROFS) => {
                    file_write_guard = None;
                    file.ops.get_memory(file, current_task, Some(min_memory_size), prot_flags)?
                }
                Err(e) => return Err(e),
            }
        } else {
            file.ops.get_memory(file, current_task, Some(min_memory_size), prot_flags)?
        };
        let write_rights = zx::Rights::WRITE | zx::Rights::RESIZE;
        if file_write_guard.is_none() && memory.get_rights().intersects(write_rights) {
            // Ensure `WRITE` and `RESIZE` are removed when `F_SEAL_FUTURE_WRITE` or a read-only
            // fallback disallows future `mprotect(PROT_WRITE)`.
            Arc::new(
                memory
                    .duplicate_handle(memory.get_rights() - write_rights)
                    .map_err(impossible_error)?,
            )
        } else {
            memory
        }
    } else {
        // TODO(tbodt): Use PRIVATE_CLONE to have the filesystem server do the clone for us.
        let base_prot_flags = (prot_flags | ProtectionFlags::READ) - ProtectionFlags::WRITE;
        let memory =
            file.ops.get_memory(file, current_task, Some(min_memory_size), base_prot_flags)?;
        // Writable private mappings of plain VMOs are mapped lazily too. Unmodified private file
        // mappings lack `WRITE` in the user VMAR (see `Mapping::vmar_flags()`), so the first write
        // faults and the memory manager creates the copy-on-write child then. Mappings that are
        // never written, including in forked processes, never need one.
        let can_map_lazy = !prot_flags.contains(ProtectionFlags::WRITE)
            || (!options.contains(MappingOptions::ANONYMOUS) && memory.as_vmo().is_some());
        if can_map_lazy {
            fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "GetPrivateLazyVmo");
            // Map the file VMO directly. The memory manager moves the mapping onto a copy-on-write
            // child when it is first written or made writable with mprotect(PROT_WRITE).
            options |= MappingOptions::LAZY_PRIVATE_FILE;
            let write_rights = zx::Rights::WRITE | zx::Rights::RESIZE;
            if memory.get_rights().intersects(write_rights) {
                Arc::new(
                    memory
                        .duplicate_handle(memory.get_rights() - write_rights)
                        .map_err(impossible_error)?,
                )
            } else {
                memory
            }
        } else {
            fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "GetPrivateWritableVmo");
            Arc::new(memory.create_private_child().map_err(MemoryManager::get_errno_for_map_err)?)
        }
    };

    current_task.mm()?.map_memory(
        addr,
        memory,
        memory_offset,
        length,
        prot_flags,
        options,
        MappingName::File(file.to_mapping(file_write_guard)?),
    )
}

pub struct OPathOps {}

impl OPathOps {
    pub fn new() -> OPathOps {
        OPathOps {}
    }
}

impl FileOps for OPathOps {
    fileops_impl_noop_sync!();

    fn has_persistent_offsets(&self) -> bool {
        false
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        error!(EBADF)
    }
    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(EBADF)
    }
    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _current_offset: off_t,
        _target: SeekTarget,
    ) -> Result<off_t, Errno> {
        error!(EBADF)
    }
    fn get_memory(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        _prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        error!(EBADF)
    }
    fn readdir(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        error!(EBADF)
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _request: u32,
        _arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        error!(EBADF)
    }
}

pub struct ProxyFileOps(pub FileHandle);

impl FileOps for ProxyFileOps {
    // `close` is not delegated because the last reference to a `ProxyFileOps` is not
    // necessarily the last reference of the proxied file. If this is the case, the
    // releaser will handle it.
    // These don't take &FileObject making it too hard to handle them properly in the macro
    fn has_persistent_offsets(&self) -> bool {
        self.0.ops().has_persistent_offsets()
    }
    fn writes_update_seek_offset(&self) -> bool {
        self.0.ops().writes_update_seek_offset()
    }
    fn is_seekable(&self) -> bool {
        self.0.ops().is_seekable()
    }
    fn can_map_executable(&self) -> bool {
        self.0.ops().can_map_executable()
    }
    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.0.ops().supports_shared_mmap_write_upgrade()
    }
    fn flush(&self, _file: &FileObject, current_task: &CurrentTask) {
        self.0.ops().flush(&self.0, current_task);
    }
    fn wait_async(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        self.0.ops().wait_async(&self.0, current_task, waiter, events, handler)
    }
    fn query_events(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        self.0.ops().query_events(&self.0, current_task)
    }
    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        self.0.ops().read(&self.0, current_task, offset, data)
    }
    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.0.ops().write(&self.0, current_task, offset, data)
    }
    fn splice_read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceOutputBuffer<'_>,
        non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.0.ops().splice_read(&self.0, current_task, offset, data, non_blocking)
    }
    fn splice_write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut SpliceInputBuffer<'_>,
        non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.0.ops().splice_write(&self.0, current_task, offset, data, non_blocking)
    }
    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        self.0.ops().ioctl(&self.0, current_task, request, arg)
    }
    fn fcntl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        cmd: u32,
        arg: u64,
    ) -> Result<SyscallResult, Errno> {
        self.0.ops().fcntl(&self.0, current_task, cmd, arg)
    }
    fn readdir(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        self.0.ops().readdir(&self.0, current_task, sink)
    }
    fn sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.0.ops().sync(&self.0, current_task)
    }
    fn data_sync(&self, _file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.0.ops().sync(&self.0, current_task)
    }
    fn get_memory(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.0.ops.get_memory(&self.0, current_task, length, prot)
    }
    fn mmap(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        self.0.ops.mmap(&self.0, current_task, addr, memory_offset, length, prot_flags, options)
    }
    fn seek(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        self.0.ops.seek(&self.0, current_task, offset, target)
    }
    fn append_eof_offset(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<off_t, Errno> {
        self.0.ops.append_eof_offset(&self.0, current_task)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum FileAsyncOwner {
    #[default]
    Unowned,
    Thread(Option<Pid>),
    Process(Option<Pid>),
    ProcessGroup(Option<Pid>),
}

impl FileAsyncOwner {
    pub fn new(current_task: &CurrentTask, pid: pid_t) -> Result<Self, Errno> {
        if pid == 0 {
            Ok(Self::Unowned)
        } else if pid > 0 {
            let entry = current_task.kernel().pids.get(pid)?;
            entry.get_task()?;
            Ok(Self::Process(Some(entry)))
        } else {
            let pgid = pid.checked_neg().ok_or_else(|| errno!(EINVAL))?;
            let entry = current_task.kernel().pids.get(pgid)?;
            if !entry.is_process_group(&fuchsia_rcu::RcuReadScope::new()) {
                return error!(ESRCH);
            }
            Ok(Self::ProcessGroup(Some(entry)))
        }
    }

    pub fn new_ex(
        current_task: &CurrentTask,
        requested_owner: uapi::f_owner_ex,
    ) -> Result<Self, Errno> {
        let pids = &current_task.kernel().pids;
        let get_pid = |lookup_pg: bool| -> Result<Option<Pid>, Errno> {
            if requested_owner.pid == 0 {
                Ok(None)
            } else {
                let entry = pids.get(requested_owner.pid)?;
                if lookup_pg {
                    if !entry.is_process_group(&fuchsia_rcu::RcuReadScope::new()) {
                        return error!(ESRCH);
                    }
                } else {
                    entry.get_task()?;
                }
                Ok(Some(entry))
            }
        };
        match requested_owner.type_ as u32 {
            F_OWNER_TID => Ok(Self::Thread(get_pid(false)?)),
            F_OWNER_PID => Ok(Self::Process(get_pid(false)?)),
            F_OWNER_PGRP => Ok(Self::ProcessGroup(get_pid(true)?)),
            _ => error!(EINVAL),
        }
    }

    pub fn get_owner(&self) -> pid_t {
        match self {
            Self::Unowned | Self::Thread(None) | Self::Process(None) | Self::ProcessGroup(None) => {
                0
            }
            Self::Thread(Some(pid)) | Self::Process(Some(pid)) => pid.id,
            Self::ProcessGroup(Some(pid)) => -pid.id,
        }
    }

    pub fn get_owner_ex(&self) -> uapi::f_owner_ex {
        match self {
            Self::Unowned => uapi::f_owner_ex { type_: F_OWNER_TID as i32, pid: 0 },
            Self::Thread(pid) => uapi::f_owner_ex {
                type_: F_OWNER_TID as i32,
                pid: pid.as_ref().map_or(0, |p| p.id),
            },
            Self::Process(pid) => uapi::f_owner_ex {
                type_: F_OWNER_PID as i32,
                pid: pid.as_ref().map_or(0, |p| p.id),
            },
            Self::ProcessGroup(pid) => uapi::f_owner_ex {
                type_: F_OWNER_PGRP as i32,
                pid: pid.as_ref().map_or(0, |p| p.id),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileObjectId(u64);

impl FileObjectId {
    pub fn as_epoll_key(&self) -> EpollKey {
        self.0 as EpollKey
    }
}

/// A session with a file object.
///
/// Each time a client calls open(), we create a new FileObject from the
/// underlying FsNode that receives the open(). This object contains the state
/// that is specific to this sessions whereas the underlying FsNode contains
/// the state that is shared between all the sessions.
pub struct FileObject {
    ops: Box<dyn FileOps>,
    state: FileObjectState,
}

impl std::ops::Deref for FileObject {
    type Target = FileObjectState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

/// Weak self-reference to the `Arc<FileReleaser>` allocation of a `FileObject`.
///
/// Besides letting a `FileObject` retrieve its `FileHandle`, this keeps the allocation alive
/// (with strong count 0) until an RCU grace period after the `FileObject` is dropped. `FdTable`
/// RCU readers may call `rcu_ptr_upgrade` on a raw pointer to this allocation after its fd slot
/// has been cleared, and clearing a slot does not defer a weak reference of its own.
struct RcuWeakFileHandle(WeakFileHandle);

impl Drop for RcuWeakFileHandle {
    fn drop(&mut self) {
        rcu_drop(std::mem::take(&mut self.0));
    }
}

pub struct FileObjectState {
    /// Weak reference to the `FileHandle` of this `FileObject`. This allows to retrieve the
    /// `FileHandle` from a `FileObject`. See `RcuWeakFileHandle`.
    weak_handle: RcuWeakFileHandle,

    /// A unique identifier for this file object.
    pub id: FileObjectId,

    /// The NamespaceNode associated with this FileObject.
    ///
    /// Represents the name the process used to open this file.
    pub name: ActiveNamespaceNode,

    pub fs: FileSystemHandle,

    pub offset: RcuAtomic<off_t, FileObjectOffset>,

    flags: AtomicOpenFlags,

    async_owner: LockDepMutex<FileAsyncOwner, FileAsyncOwnerLock>,

    /// A set of epoll file descriptor numbers that tracks which `EpollFileObject`s add this
    /// `FileObject` as the control file.
    epoll_files: LockDepMutex<HashMap<FileHandleKey, WeakFileHandle>, FileEpollFilesLock>,

    /// See fcntl F_SETLEASE and F_GETLEASE.
    lease: LockDepMutex<FileLeaseType, FileLeaseLock>,

    // This extra reference to the FsNode should not be needed, but it is needed to make
    // Inotify.ExcludeUnlinkInodeEvents pass.
    _mysterious_node: Option<FsNodeHandle>,

    /// Opaque security state associated this file object.
    pub security_state: security::FileObjectState,
}

pub enum FileObjectReleaserAction {}
impl ReleaserAction<FileObject> for FileObjectReleaserAction {
    fn release(file_object: ReleaseGuard<FileObject>) {
        register_delayed_release(file_object);
    }
}
pub type FileReleaser = ObjectReleaser<FileObject, FileObjectReleaserAction>;
pub type FileHandle = Arc<FileReleaser>;
pub type WeakFileHandle = Weak<FileReleaser>;
pub type FileHandleKey = WeakKey<FileReleaser>;

impl FileObjectState {
    /// Weak reference to the `FileHandle` of this `FileObject`.
    pub fn weak_handle(&self) -> &WeakFileHandle {
        &self.weak_handle.0
    }

    /// The FsNode from which this FileObject was created.
    pub fn node(&self) -> &FsNodeHandle {
        &self.name.entry.node
    }

    pub fn flags(&self) -> OpenFlags {
        self.flags.load(Ordering::Relaxed)
    }

    pub fn can_read(&self) -> bool {
        self.flags.load(Ordering::Relaxed).can_read()
    }

    pub fn can_write(&self) -> bool {
        self.flags.load(Ordering::Relaxed).can_write()
    }

    /// Returns false if the file was opened from a "noexec" mount.
    pub fn can_exec(&self) -> bool {
        !self.name.to_passive().mount.flags().contains(MountFlags::NOEXEC)
    }

    // Notifies watchers on the current node and its parent about an event.
    pub fn notify(&self, event_mask: InotifyMask) {
        if self.name.mount.is_some()
            && (self.fs.has_inotify_watches() || self.name.entry.has_cross_fs_parent())
        {
            self.name.entry.notify(event_mask);
        }
    }
}

impl FileObject {
    /// Create a FileObject that is not mounted in a namespace.
    ///
    /// In particular, this will create a new unrooted entries. This should not be used on
    /// file system with persistent entries, as the created entry will be out of sync with the one
    /// from the file system.
    ///
    /// The returned FileObject does not have a name.
    pub fn new_anonymous(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        node: FsNodeHandle,
        flags: OpenFlags,
    ) -> FileHandle {
        assert!(!node.fs().has_permanent_entries());
        Self::new(
            current_task,
            ops,
            NamespaceNode::new_anonymous_unrooted(current_task, node),
            flags,
        )
        .expect("Failed to create anonymous FileObject")
    }

    /// Create a FileObject with an associated NamespaceNode.
    ///
    /// This function is not typically called directly. Instead, consider
    /// calling NamespaceNode::open.
    pub fn new(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        name: NamespaceNode,
        flags: OpenFlags,
    ) -> Result<FileHandle, Errno> {
        Self::new_with_write_guard(current_task, ops, name, flags, None)
    }

    /// Creates a [`FileObject`] adopting an optional pre-acquired [`FileWriteGuardMode::WriteFile`]
    /// reservation (falling back to acquiring one if `flags.can_write()` and `write_guard` is
    /// `None`).
    pub(in crate::vfs) fn new_with_write_guard(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        name: NamespaceNode,
        flags: OpenFlags,
        write_guard: Option<FileWriteGuardRef<'_>>,
    ) -> Result<FileHandle, Errno> {
        let _mysterious_node = if flags.can_write() {
            if let Some(guard) = write_guard {
                guard.disarm_write_file(&name.entry.node);
            } else {
                name.entry.node.write_guard_state.lock().acquire(FileWriteGuardMode::WriteFile)?;
            }
            Some(name.entry.node.clone())
        } else {
            debug_assert!(write_guard.is_none());
            None
        };
        let fs = name.entry.node.fs();
        let id = FileObjectId(current_task.kernel.next_file_object_id.next());
        let security_state = security::file_alloc_security(current_task);
        // Strip file creation flags and `O_CLOEXEC` from the open file description flags.
        // Per `open(2)`/`fcntl(2)`, `O_CLOEXEC` is a per-FD flag (`FdFlags::CLOEXEC`) rather than
        // a file status flag, and none of these flags are returned by `fcntl(F_GETFL)`.
        let file_flags = flags
            - (OpenFlags::CREAT
                | OpenFlags::EXCL
                | OpenFlags::NOCTTY
                | OpenFlags::TRUNC
                | OpenFlags::CLOEXEC);
        let file = FileHandle::new_cyclic(|weak_handle| {
            Self {
                ops,
                state: FileObjectState {
                    weak_handle: RcuWeakFileHandle(weak_handle.clone()),
                    id,
                    name: name.into_active(),
                    fs,
                    offset: RcuAtomic::new(0),
                    flags: AtomicOpenFlags::new(file_flags),
                    async_owner: Default::default(),
                    epoll_files: Default::default(),
                    lease: Default::default(),
                    _mysterious_node,
                    security_state,
                },
            }
            .into()
        });
        // `FdTable` relies on `weak_handle` pointing at this allocation to keep it alive for
        // concurrent RCU readers.
        debug_assert!(std::ptr::eq(file.weak_handle().as_ptr(), Arc::as_ptr(&file)));
        file.notify(InotifyMask::OPEN);

        file.ops().open(&file, current_task)?;
        Ok(file)
    }

    pub fn max_access_for_memory_mapping(&self) -> Access {
        let mut access = Access::EXIST;
        if self.can_exec() && self.ops().can_map_executable() {
            access |= Access::EXEC;
        }
        let flags = self.flags.load(Ordering::Relaxed);
        if flags.can_read() {
            access |= Access::READ;
        }
        if flags.can_write() {
            access |= Access::WRITE;
        }
        access
    }

    pub fn ops(&self) -> &dyn FileOps {
        self.ops.as_ref()
    }

    pub fn ops_type_name(&self) -> &'static str {
        self.ops().type_name()
    }

    pub fn is_non_blocking(&self) -> bool {
        self.flags().contains(OpenFlags::NONBLOCK)
    }

    /// Common implementation for blocking operations.
    ///
    /// This function is used to implement the blocking operations for file objects. FileOps
    /// implementations should call this function to handle the blocking logic.
    ///
    /// The `op` parameter is a function that implements the non-blocking version of the operation.
    /// The function is called once without registering a waiter in case no wait is needed. If the
    /// operation returns EAGAIN and the file object is non-blocking, the function returns EAGAIN.
    ///
    /// If the operation returns EAGAIN and the file object is blocking, the function will block
    /// until the given events are triggered. At that time, the operation is retried. Notice that
    /// the `op` function can be called multiple times before the operation completes.
    ///
    /// The `deadline` parameter is the deadline for the operation. If the operation does not
    /// complete before the deadline, the function will return ETIMEDOUT.
    pub fn blocking_op<T, Op>(
        &self,
        current_task: &CurrentTask,
        events: FdEvents,
        deadline: Option<zx::MonotonicInstant>,
        mut op: Op,
    ) -> Result<T, Errno>
    where
        Op: FnMut() -> Result<T, Errno>,
    {
        self.blocking_op_with_waiter(current_task, events, deadline, |_| op())
    }

    /// Variant of [`Self::blocking_op`] that passes `Some(BlockingOpWaiter<'_>)` to `op` on
    /// blocking retries so operations whose wait target depends on per-call arguments (such as
    /// `sendto()`) can register on a target-specific `WaitQueue` without sharing the file's
    /// `poll()`/`epoll()` wait queue, while canceling that wait on every retry iteration and loop
    /// exit.
    pub fn blocking_op_with_waiter<T, Op>(
        &self,
        current_task: &CurrentTask,
        events: FdEvents,
        deadline: Option<zx::MonotonicInstant>,
        mut op: Op,
    ) -> Result<T, Errno>
    where
        Op: FnMut(Option<BlockingOpWaiter<'_>>) -> Result<T, Errno>,
    {
        // Don't return EAGAIN for directories. This can happen because glibc always opens a
        // directory with O_NONBLOCK.
        let can_return_eagain = self.flags().contains(OpenFlags::NONBLOCK)
            && !self.flags().contains(OpenFlags::DIRECTORY);
        // Run the operation a first time without registering a waiter in case no wait is needed.
        match op(None) {
            Err(errno) if errno == EAGAIN && !can_return_eagain => {}
            result => return result,
        }

        let waiter = Waiter::new();
        loop {
            // Register the waiter before running the operation to prevent a race, and cancel both
            // the file wait and any op-registered wait at the end of every iteration and on exit.
            let mut cancelers = scopeguard::guard(
                (self.wait_async(current_task, &waiter, events, WaitCallback::none()), None),
                |(file_canceler, op_canceler): (Option<WaitCanceler>, Option<WaitCanceler>)| {
                    if let Some(canceler) = op_canceler {
                        canceler.cancel();
                    }
                    if let Some(canceler) = file_canceler {
                        canceler.cancel();
                    }
                },
            );
            match op(Some(BlockingOpWaiter { waiter: &waiter, canceler: &mut cancelers.1 })) {
                Err(e) if e == EAGAIN => {}
                result => return result,
            }
            waiter
                .wait_until(current_task, deadline.unwrap_or(zx::MonotonicInstant::INFINITE))
                .map_err(|e| if e == ETIMEDOUT { errno!(EAGAIN) } else { e })?;
        }
    }

    pub fn is_seekable(&self) -> bool {
        self.ops().is_seekable()
    }

    pub fn has_persistent_offsets(&self) -> bool {
        self.ops().has_persistent_offsets()
    }

    /// Common implementation for `read` and `read_at`.
    fn read_internal<R>(&self, current_task: &CurrentTask, read: R) -> Result<usize, Errno>
    where
        R: FnOnce() -> Result<usize, Errno>,
    {
        if !self.can_read() {
            return error!(EBADF);
        }

        security::file_permission(current_task, self, security::PermissionFlags::READ)?;

        let bytes_read = read()?;

        // TODO(steveaustin) - omit updating time_access to allow info to be immutable
        // and thus allow simultaneous reads.
        self.update_atime();
        if bytes_read > 0 {
            self.notify(InotifyMask::ACCESS);
        }

        Ok(bytes_read)
    }

    fn read_op<R>(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        available: usize,
        read: R,
    ) -> Result<usize, Errno>
    where
        R: FnOnce(usize) -> Result<usize, Errno>,
    {
        if let Some(offset) = offset {
            if !self.ops().is_seekable() {
                return error!(ESPIPE);
            }
            checked_add_offset_and_length(offset, available)?;
            self.read_internal(current_task, || read(offset))
        } else {
            self.read_internal(current_task, || {
                if !self.ops().has_persistent_offsets() {
                    if available > MAX_LFS_FILESIZE {
                        return error!(EINVAL);
                    }
                    return read(0);
                }

                let mut offset_guard = self.offset.copy();
                let offset = *offset_guard as usize;
                checked_add_offset_and_length(offset, available)?;
                let bytes_read = read(offset)?;
                *offset_guard += bytes_read as off_t;
                offset_guard.update();
                Ok(bytes_read)
            })
        }
    }

    pub fn read(
        &self,
        current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        self.read_op(current_task, None, data.available(), |offset| {
            self.ops.read(self, current_task, offset, data)
        })
    }

    pub fn read_at(
        &self,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        self.read_op(current_task, Some(offset), data.available(), |offset| {
            self.ops.read(self, current_task, offset, data)
        })
    }

    pub fn splice_read(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: &mut SpliceOutputBuffer<'_>,
        non_blocking: bool,
    ) -> Result<usize, Errno> {
        self.read_op(current_task, offset, data.available(), |offset| {
            self.ops.splice_read(self, current_task, offset, data, non_blocking)
        })
    }

    /// Common pre-write checks for `write`, `write_at`, and `splice_write`.
    fn prepare_write(&self, current_task: &CurrentTask, available: usize) -> Result<(), Errno> {
        if !self.can_write() {
            return error!(EBADF);
        }
        security::file_permission(current_task, self, security::PermissionFlags::WRITE)?;
        if available > 0 {
            self.node().clear_privilege_bits(current_task)?;
        }
        Ok(())
    }

    /// Flushes data (and metadata for `O_SYNC`) if this file was opened with `O_SYNC` or `O_DSYNC`
    /// on a regular file or block device.
    ///
    /// Callers are responsible for invoking this only after a non-zero write, since this helper
    /// flushes unconditionally whenever those flags are set.
    pub(super) fn sync_after_write(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        let flags = self.flags();
        if flags.contains(OpenFlags::DSYNC) {
            let node = self.node();
            if node.is_reg() || node.is_blk() {
                // Check SYNC before DSYNC because O_SYNC includes O_DSYNC on Linux.
                if flags.contains(OpenFlags::SYNC) {
                    self.sync(current_task)?;
                } else {
                    self.data_sync(current_task)?;
                }
            }
        }
        Ok(())
    }

    /// Shared implementation for `write`, `write_at`, `write*_without_sync`, and `splice_write`.
    ///
    /// Runs `write` with `&mut data` and the resolved byte offset, holding `append_lock` (and
    /// `FileObjectOffset` when using the file's persistent offset) when `has_persistent_offsets()`
    /// is true. After `append_lock` is released, if `bytes_written > 0`, passes `data` and
    /// `bytes_written` to `after_write` before syncing (when `sync` is true) and before committing
    /// the updated file offset. When `sync` is true and bytes were written, emits
    /// `InotifyMask::MODIFY` after releasing the offset lock.
    fn write_op<Data, WriteFn, AfterWriteFn>(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        mut data: Data,
        available: usize,
        sync: bool,
        write: WriteFn,
        after_write: AfterWriteFn,
    ) -> Result<usize, Errno>
    where
        WriteFn: FnOnce(&mut Data, usize) -> Result<usize, Errno>,
        AfterWriteFn: FnOnce(Data, usize),
    {
        if offset.is_some() && !self.ops().is_seekable() {
            return error!(ESPIPE);
        }
        self.prepare_write(current_task, available)?;

        // Cap the size of `data` to prevent growing the file too large, according to
        // <https://man7.org/linux/man-pages/man2/write.2.html>:
        //
        //   The number of bytes written may be less than count if, for example, there is
        //   insufficient space on the underlying physical medium, or the RLIMIT_FSIZE resource
        //   limit is encountered (see setrlimit(2)),
        let write_common = |data: &mut Data, offset: usize| -> Result<usize, Errno> {
            checked_add_offset_and_length(offset, available)?;
            write(data, offset)
        };
        let finish_write = |data: Data, bytes_written: usize| -> Result<usize, Errno> {
            self.node().update_ctime_mtime();
            if bytes_written > 0 {
                after_write(data, bytes_written);
                if sync {
                    self.sync_after_write(current_task)?;
                }
            }
            Ok(bytes_written)
        };

        let bytes_written = if !self.ops().has_persistent_offsets() {
            let bytes_written = write_common(&mut data, offset.unwrap_or(0))?;
            finish_write(data, bytes_written)?
        } else if let Some(mut offset) = offset {
            let bytes_written = if self.flags().contains(OpenFlags::APPEND) {
                let _guard = self.node().append_lock.write(current_task)?;
                // According to LTP test pwrite04:
                //
                //   POSIX requires that opening a file with the O_APPEND flag should have no effect on the
                //   location at which pwrite() writes data. However, on Linux, if a file is opened with
                //   O_APPEND, pwrite() appends data to the end of the file, regardless of the value of offset.
                checked_add_offset_and_length(offset, available)?;
                offset = default_eof_offset(self, current_task)? as usize;
                write_common(&mut data, offset)
            } else {
                let _guard = self.node().append_lock.read(current_task)?;
                write_common(&mut data, offset)
            }?;
            finish_write(data, bytes_written)?
        } else {
            let mut offset = self.offset.copy();
            let mut new_offset = *offset;
            let bytes_written = if self.flags().contains(OpenFlags::APPEND) {
                let _guard = self.node().ops().append_lock_write(self.node(), current_task)?;
                new_offset = self.ops().append_eof_offset(self, current_task)?;
                write_common(&mut data, new_offset as usize)
            } else {
                let _guard = self.node().ops().append_lock_read(self.node(), current_task)?;
                write_common(&mut data, new_offset as usize)
            }?;
            finish_write(data, bytes_written)?;
            if self.ops().writes_update_seek_offset() {
                new_offset += bytes_written as off_t;
            }
            *offset = new_offset;
            offset.update();
            bytes_written
        };

        if sync && bytes_written > 0 {
            self.notify(InotifyMask::MODIFY);
        }
        Ok(bytes_written)
    }

    fn write_with_sync(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: &mut dyn InputBuffer,
        sync: bool,
    ) -> Result<usize, Errno> {
        let available = data.available();
        self.write_op(
            current_task,
            offset,
            data,
            available,
            sync,
            |data, offset| self.ops().write(self, current_task, offset, *data),
            |_, _| {},
        )
    }

    /// Writes to this file without syncing or emitting `InotifyMask::MODIFY`.
    ///
    /// Callers must call [`Self::sync_after_write`] and `self.notify(InotifyMask::MODIFY)` once
    /// the write completes.
    pub(super) fn write_without_sync(
        &self,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.write_with_sync(current_task, None, data, /* sync = */ false)
    }

    /// Writes to this file at `offset` without syncing or emitting `InotifyMask::MODIFY`.
    ///
    /// Callers must call [`Self::sync_after_write`] and `self.notify(InotifyMask::MODIFY)` once
    /// the write completes.
    pub(super) fn write_at_without_sync(
        &self,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.write_with_sync(current_task, Some(offset), data, /* sync = */ false)
    }

    pub fn write(
        &self,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.write_with_sync(current_task, None, data, /* sync = */ true)
    }

    pub fn write_at(
        &self,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        self.write_with_sync(current_task, Some(offset), data, /* sync = */ true)
    }

    /// Writes spliced pipe data to this file, running `after_write` on the buffer once bytes are
    /// written and before syncing or updating the file offset.
    pub(super) fn splice_write<AfterWriteFn>(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: SpliceInputBuffer<'_>,
        non_blocking: bool,
        after_write: AfterWriteFn,
    ) -> Result<usize, Errno>
    where
        AfterWriteFn: FnOnce(SpliceInputBuffer<'_>, usize),
    {
        let available = data.available();
        self.write_op(
            current_task,
            offset,
            data,
            available,
            /* sync = */ true,
            |data, offset| self.ops().splice_write(self, current_task, offset, data, non_blocking),
            after_write,
        )
    }

    pub fn seek(&self, current_task: &CurrentTask, target: SeekTarget) -> Result<off_t, Errno> {
        if !self.ops().is_seekable() {
            return error!(ESPIPE);
        }

        if !self.ops().has_persistent_offsets() {
            return self.ops().seek(self, current_task, 0, target);
        }

        let mut offset_guard = self.offset.copy();
        let new_offset = self.ops().seek(self, current_task, *offset_guard, target)?;
        *offset_guard = new_offset;
        offset_guard.update();
        Ok(new_offset)
    }

    pub fn sync(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.ops().sync(self, current_task)
    }

    pub fn data_sync(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.ops().data_sync(self, current_task)
    }

    pub fn get_memory(
        &self,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        if prot.contains(ProtectionFlags::READ) && !self.can_read() {
            return error!(EACCES);
        }
        if prot.contains(ProtectionFlags::WRITE) && !self.can_write() {
            return error!(EACCES);
        }
        if prot.contains(ProtectionFlags::EXEC) && !self.can_exec() {
            return error!(EPERM);
        }
        self.ops().get_memory(self, current_task, length, prot)
    }

    pub fn mmap(
        &self,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        if !self.can_read() {
            return error!(EACCES);
        }
        if prot_flags.contains(ProtectionFlags::WRITE)
            && !self.can_write()
            && options.contains(MappingOptions::SHARED)
        {
            return error!(EACCES);
        }
        if prot_flags.contains(ProtectionFlags::EXEC) && !self.can_exec() {
            return error!(EPERM);
        }
        // Only anonymous mappings can grow down.
        if options.contains(MappingOptions::GROWSDOWN) {
            return error!(EINVAL);
        }
        self.ops().mmap(self, current_task, addr, memory_offset, length, prot_flags, options)
    }

    pub fn readdir(
        &self,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        if !self.node().is_dir() {
            return error!(ENOTDIR);
        }
        if !self.can_read() {
            return error!(EBADF);
        }
        if self.name.entry.is_dead() {
            return error!(ENOENT);
        }

        security::file_permission(current_task, self, security::PermissionFlags::READ)?;

        self.ops().readdir(self, current_task, sink)?;
        self.update_atime();
        self.notify(InotifyMask::ACCESS);
        Ok(())
    }

    pub fn ioctl(
        &self,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        security::check_file_ioctl_access(current_task, &self, request)?;

        if request == FIBMAP {
            security::check_task_capable(current_task, CAP_SYS_RAWIO)?;

            // TODO: https://fxbug.dev/404795644 - eliminate this phoney response when the SELinux
            // Test Suite no longer requires it.
            if current_task.kernel().features.selinux_test_suite {
                let phoney_block = 0xbadf000du32;
                current_task.write_object(arg.into(), &phoney_block)?;
                return Ok(SUCCESS);
            }
        }

        if let Some(result) = default_vfs_ioctl(self, current_task, request, arg)? {
            return Ok(result);
        }

        self.ops().ioctl(self, current_task, request, arg)
    }

    pub fn fcntl(
        &self,
        current_task: &CurrentTask,
        cmd: u32,
        arg: u64,
    ) -> Result<SyscallResult, Errno> {
        self.ops().fcntl(self, current_task, cmd, arg)
    }

    pub fn ftruncate(&self, current_task: &CurrentTask, length: u64) -> Result<(), Errno> {
        // The file must be opened with write permissions. Otherwise
        // truncating it is forbidden.
        if !self.can_write() {
            return error!(EINVAL);
        }
        self.node().ftruncate(current_task, self, length)?;
        self.name.entry.notify_ignoring_excl_unlink(InotifyMask::MODIFY);
        Ok(())
    }

    pub fn fallocate(
        &self,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        // If the file is a pipe or FIFO, ESPIPE is returned.
        // See https://man7.org/linux/man-pages/man2/fallocate.2.html#ERRORS
        if self.node().is_fifo() {
            return error!(ESPIPE);
        }

        // Must be a regular file or directory.
        // See https://man7.org/linux/man-pages/man2/fallocate.2.html#ERRORS
        if !self.node().is_dir() && !self.node().is_reg() {
            return error!(ENODEV);
        }

        // The file must be opened with write permissions. Otherwise operation is forbidden.
        // See https://man7.org/linux/man-pages/man2/fallocate.2.html#ERRORS
        if !self.can_write() {
            return error!(EBADF);
        }

        // Only check `MAX_LFS_FILESIZE` bounds here; the filesystem enforces `RLIMIT_FSIZE` after
        // validating `mode`.
        checked_add_offset_and_length(offset as usize, length as usize)
            .map_err(|_| errno!(EFBIG))?;

        security::file_permission(current_task, self, security::PermissionFlags::WRITE)?;

        let node = self.node();
        let guard = node.ops().append_lock_write(node, current_task)?;
        self.ops().fallocate(&guard, self, current_task, mode, offset, length)?;
        node.update_ctime_mtime();
        std::mem::drop(guard);

        self.notify(InotifyMask::MODIFY);
        Ok(())
    }

    pub fn to_handle(
        &self,
        current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        self.ops().to_handle(self, current_task)
    }

    pub fn get_handles(
        &self,
        current_task: &CurrentTask,
    ) -> Result<Vec<zx::NullableHandle>, Errno> {
        self.ops().get_handles(self, current_task)
    }

    pub fn get_file_token(&self, current_task: &CurrentTask) -> Result<FileToken, Errno> {
        self.ops().get_file_token(self, current_task)
    }

    pub fn as_pid(&self) -> Result<Pid, Errno> {
        self.ops().as_pid(self)
    }

    /// Upgrades the weak reference to return the strong [`FileHandle`] referencing this
    /// [`FileObject`].
    pub fn to_file_handle(&self) -> FileHandle {
        self.weak_handle().upgrade().expect("FileObject is alive, so weak_handle must upgrade")
    }

    /// Creates a [`FileMapping`] for this file, acquiring the specified write guard mode on the
    /// node if any.
    pub fn to_mapping(&self, mode: Option<FileWriteGuardMode>) -> Result<Arc<FileMapping>, Errno> {
        FileMapping::new(self.to_file_handle(), mode)
    }

    /// Update the file flags.
    ///
    /// Writes the bits in `value` that are set in `mask` into the file flags.
    ///
    /// Does not provide any synchronization.
    pub fn update_file_flags(&self, value: OpenFlags, mask: OpenFlags) {
        self.flags.update(value, mask, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Get the async owner of this file.
    ///
    /// See fcntl(F_GETOWN)
    pub fn get_async_owner(&self) -> FileAsyncOwner {
        self.async_owner.lock().clone()
    }

    /// Set the async owner of this file.
    ///
    /// See fcntl(F_SETOWN)
    pub fn set_async_owner(&self, owner: FileAsyncOwner) {
        *self.async_owner.lock() = owner;
    }

    /// See fcntl(F_GETLEASE)
    pub fn get_lease(&self) -> FileLeaseType {
        *self.lease.lock()
    }

    /// See fcntl(F_SETLEASE)
    pub fn set_lease(&self, current_task: &CurrentTask, lease: FileLeaseType) -> Result<(), Errno> {
        if !self.node().is_reg() {
            return error!(EINVAL);
        }
        security::check_file_lock_access(current_task, self)?;
        if lease == FileLeaseType::Read && self.can_write() {
            return error!(EAGAIN);
        }
        *self.lease.lock() = lease;
        Ok(())
    }

    /// Wait on the specified events and call the EventHandler when ready
    pub fn wait_async(
        &self,
        current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        self.ops().wait_async(self, current_task, waiter, events, handler)
    }

    /// The events currently active on this file.
    pub fn query_events(&self, current_task: &CurrentTask) -> Result<FdEvents, Errno> {
        self.ops().query_events(self, current_task).map(FdEvents::add_equivalent_fd_events)
    }

    /// Whether `query_events` alone reports the current readiness of this file, without a prior
    /// `wait_async`. See `FileOps::can_query_events_without_wait`.
    pub fn can_query_events_without_wait(&self) -> bool {
        self.ops().can_query_events_without_wait()
    }

    pub fn record_lock(
        &self,
        current_task: &CurrentTask,
        cmd: RecordLockCommand,
        flock: uapi::flock,
    ) -> Result<Option<uapi::flock>, Errno> {
        security::check_file_lock_access(current_task, self)?;
        self.node().record_lock(current_task, self, cmd, flock)
    }

    pub fn flush(&self, current_task: &CurrentTask, id: FdTableId) {
        self.name.entry.node.record_lock_release(RecordLockOwner::FdTable(id));
        self.ops().flush(self, current_task)
    }

    fn update_atime(&self) {
        if !self.flags().contains(OpenFlags::NOATIME) {
            self.name.update_atime();
        }
    }

    pub fn readahead(
        &self,
        current_task: &CurrentTask,
        offset: usize,
        length: usize,
    ) -> Result<(), Errno> {
        // readfile() fails with EBADF if the file was not open for read.
        if !self.can_read() {
            return error!(EBADF);
        }
        checked_add_offset_and_length(offset, length)?;
        self.ops().readahead(self, current_task, offset, length)
    }

    pub fn extra_fdinfo(&self, current_task: &CurrentTask) -> Option<FsString> {
        let file = self.weak_handle().upgrade()?;
        self.ops().extra_fdinfo(&file, current_task)
    }

    /// Register the fd number of an `EpollFileObject` that listens to events from this
    /// `FileObject`.
    pub fn register_epfd(&self, file: &FileHandle) {
        self.epoll_files.lock().insert(WeakKey::from(file), file.weak_handle().clone());
    }

    pub fn unregister_epfd(&self, file: &FileHandle) {
        self.epoll_files.lock().remove(&WeakKey::from(file));
    }
}

impl Releasable for FileObject {
    type Context<'a> = &'a CurrentTask;

    fn release<'a>(self, context: &'a CurrentTask) {
        let current_task = context;
        // Release all wake leases associated with this file in the corresponding `WaitObject`
        // of each registered epfd.
        for (_, file) in self.epoll_files.lock().drain() {
            if let Some(file) = file.upgrade() {
                if let Some(epoll_object) = file.downcast_file::<EpollFileObject>() {
                    let _ = epoll_object.delete(current_task, &self);
                }
            }
        }

        if self.can_write() {
            self.name.entry.node.write_guard_state.lock().release(FileWriteGuardMode::WriteFile);
        }

        let ops = self.ops;
        let state = self.state;
        ops.close(&state, current_task);
        state.name.entry.node.on_file_closed(&state);
        let event =
            if state.can_write() { InotifyMask::CLOSE_WRITE } else { InotifyMask::CLOSE_NOWRITE };
        state.notify(event);
        // Dropping `state` defers dropping `weak_handle` to RCU. See `RcuWeakFileHandle`.
    }
}

impl fmt::Debug for FileObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileObject")
            .field("name", &self.name)
            .field("fs", &self.fs.name())
            .field("offset", &self.offset)
            .field("flags", &self.flags)
            .field("ops_ty", &self.ops().type_name())
            .finish()
    }
}

impl OnWakeOps for FileReleaser {
    fn on_wake(&self, _current_task: &CurrentTask, _baton_lease: &zx::NullableHandle) {}
}

/// Waiter handle passed to [`FileObject::blocking_op_with_waiter`] callbacks on blocking retries,
/// allowing an operation to register target-specific waits whose [`WaitCanceler`]s are canceled
/// at the end of every retry iteration and on loop exit.
pub struct BlockingOpWaiter<'a> {
    waiter: &'a Waiter,
    canceler: &'a mut Option<WaitCanceler>,
}

impl<'a> BlockingOpWaiter<'a> {
    #[cfg(test)]
    pub fn new(waiter: &'a Waiter, canceler: &'a mut Option<WaitCanceler>) -> Self {
        Self { waiter, canceler }
    }

    pub fn waiter(&self) -> &Waiter {
        self.waiter
    }

    /// Records a [`WaitCanceler`] to cancel at the end of the current retry iteration or on loop
    /// exit, merging with any cancelers already recorded on this iteration.
    pub fn add_canceler(&mut self, canceler: WaitCanceler) {
        *self.canceler = Some(match self.canceler.take() {
            Some(existing) => WaitCanceler::merge_unbounded(existing, canceler),
            None => canceler,
        });
    }

    pub fn reborrow(&mut self) -> BlockingOpWaiter<'_> {
        BlockingOpWaiter { waiter: self.waiter, canceler: self.canceler }
    }

    #[cfg(test)]
    pub fn has_canceler(&self) -> bool {
        self.canceler.is_some()
    }
}

/// A FileObject with the type of its FileOps known. Dereferencing it returns the FileOps.
pub struct DowncastedFile<'a, Ops> {
    file: &'a FileObject,
    ops: &'a Ops,
}
impl<'a, Ops> Copy for DowncastedFile<'a, Ops> {}
impl<'a, Ops> Clone for DowncastedFile<'a, Ops> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, Ops> DowncastedFile<'a, Ops> {
    pub fn file(&self) -> &'a FileObject {
        self.file
    }
}

impl<'a, Ops> Deref for DowncastedFile<'a, Ops> {
    type Target = &'a Ops;
    fn deref(&self) -> &Self::Target {
        &self.ops
    }
}

impl FileObject {
    /// Returns the `FileObject`'s `FileOps` as a `DowncastedFile<T>`, or `None` if the downcast
    /// fails.
    ///
    /// This is useful for syscalls that only operate on a certain type of file.
    pub fn downcast_file<'a, T>(&'a self) -> Option<DowncastedFile<'a, T>>
    where
        T: 'static,
    {
        let ops = self.ops().as_any().downcast_ref::<T>()?;
        Some(DowncastedFile { file: self, ops })
    }
}

/// Invokes the specified one-way `method` on the `proxy` and waits until the `proxy`'s underlying
/// channel has been closed by the peer.
///
/// This is used in `close()` implementations when the `FileOps` wraps a FIDL resource that provides
/// a one-way API to request teardown, and acknowledges completion of teardown by closing the FIDL
/// channel, to ensure that the `close()` call does not return until the FIDL server has actually
/// processed the teardown request.
pub fn call_fidl_and_await_close<P, M>(method: M, proxy: &P)
where
    P: fidl::endpoints::SynchronousProxy,
    M: FnOnce(&P) -> Result<(), fidl::Error>,
{
    if let Err(e) = method(proxy) {
        log_error!("call_fidl_and_await_close: call {} failed: {e:?}", P::Protocol::DEBUG_NAME);
        return;
    }
    let channel = proxy.as_channel();
    let result = channel.wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE);
    if let Err(status) = result.to_result() {
        log_error!(
            "call_fidl_and_await_close: wait_one {} failed: {status:?}",
            P::Protocol::DEBUG_NAME
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AES256_KEY_SIZE, CloseFreeSafe, FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE, FSCRYPT_MIN_KEY_SIZE,
        FileObject, FileOps, MAX_LFS_FILESIZE, ProxyFileOps, SeekTarget,
    };
    use crate::device::mem::{DevNull, mem_device_init, new_null_file};
    use crate::fs::tmpfs::TmpFs;
    use crate::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE, ProtectionFlags};
    use crate::task::CurrentTask;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::*;
    use crate::vfs::buffers::{InputBuffer, OutputBuffer, VecInputBuffer, VecOutputBuffer};
    use crate::vfs::fs_registry::FsRegistry;
    use crate::vfs::memory_regular::MemoryRegularFile;
    use crate::vfs::pipe::{new_pipe, register_pipe_fs};
    use crate::vfs::pseudo::simple_file::SimpleFileNode;
    use crate::vfs::{
        Anon, CacheMode, EpollFileObject, FdNumber, FileHandle, FileSystem, FileSystemOps,
        FileSystemOptions, FsNodeInfo, FsStr, MountInfo, XattrOp,
    };
    use fidl_fuchsia_hardware_inlineencryption::{
        DeviceMarker as InlineEncryptionDeviceMarker,
        DeviceRequest as InlineEncryptionDeviceRequest,
        DeviceSynchronousProxy as InlineEncryptionDeviceSynchronousProxy,
    };
    use futures::StreamExt;
    use linux_uapi::{
        __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED, FS_IOC_ADD_ENCRYPTION_KEY, FS_IOC_REMOVE_ENCRYPTION_KEY,
        FS_IOC_SET_ENCRYPTION_POLICY, FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR,
        FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER, FSCRYPT_MAX_KEY_SIZE, VFS_CAP_FLAGS_EFFECTIVE,
        VFS_CAP_REVISION_2, XATTR_NAME_CAPS, fscrypt_add_key_arg, fscrypt_descriptor,
        fscrypt_identifier, fscrypt_key_specifier, fscrypt_remove_key_arg, vfs_cap_data,
        vfs_cap_data__bindgen_ty_1,
    };
    use starnix_crypt::CryptService;
    use starnix_sync::{
        FileObjectOffset, FsNodeAppend, LockDepMutex, LockLevel, Mutex, TaskCredsLock,
    };
    use starnix_syscalls::SUCCESS;
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::auth::{CAP_FSETID, CAP_NET_RAW};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::errors::Errno;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::vfs::ResolveFlags;
    use starnix_uapi::{errno, off_t, statfs};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use zerocopy::{FromBytes, IntoBytes, LE, U64};

    struct RecordingSyncFileOps {
        sync_count: Arc<AtomicUsize>,
        data_sync_count: Arc<AtomicUsize>,
        fail_sync: Arc<AtomicBool>,
    }

    impl RecordingSyncFileOps {
        fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicBool>) {
            let sync_count = Arc::new(AtomicUsize::new(0));
            let data_sync_count = Arc::new(AtomicUsize::new(0));
            let fail_sync = Arc::new(AtomicBool::new(false));
            (
                Self {
                    sync_count: Arc::clone(&sync_count),
                    data_sync_count: Arc::clone(&data_sync_count),
                    fail_sync: Arc::clone(&fail_sync),
                },
                sync_count,
                data_sync_count,
                fail_sync,
            )
        }
    }

    impl FileOps for RecordingSyncFileOps {
        fileops_impl_seekable!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            Ok(0)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            Ok(data.drain())
        }

        fn sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
            self.sync_count.fetch_add(1, Ordering::SeqCst);
            if self.fail_sync.load(Ordering::SeqCst) {
                return Err(errno!(EIO));
            }
            Ok(())
        }

        fn data_sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
            self.data_sync_count.fetch_add(1, Ordering::SeqCst);
            if self.fail_sync.load(Ordering::SeqCst) {
                return Err(errno!(EIO));
            }
            Ok(())
        }
    }

    const MODE_REGULAR_UNPRIVILEGED: u32 = 0o644;
    const MODE_REGULAR_EXECUTABLE: u32 = 0o755;
    const MODE_REGULAR_SUID: u32 = 0o4755;
    const MODE_CHAR_DEVICE: u32 = 0o666;
    const TEST_PAYLOAD: &[u8] = b"hello";

    #[::fuchsia::test]
    async fn test_append_truncate_race() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let mount = MountInfo::detached();
            let root_node = Arc::clone(root_fs.root());
            let file = root_node
                .create_entry(&current_task, &mount, "test".into(), |dir, mount, name| {
                    dir.create_node(
                        &current_task,
                        mount,
                        name,
                        FileMode::IFREG | FileMode::ALLOW_ALL,
                        DeviceId::NONE,
                    )
                })
                .expect("create_node failed");
            let file_handle = file
                .open_anonymous(&current_task, OpenFlags::APPEND | OpenFlags::RDWR)
                .expect("open failed");
            let done = Arc::new(AtomicBool::new(false));

            let fh = file_handle.clone();
            let done_clone = done.clone();
            let closure = move |current_task: &CurrentTask| {
                for i in 0..2000 {
                    fh.write(current_task, &mut VecInputBuffer::new(U64::<LE>::new(i).as_bytes()))
                        .expect("write failed");
                }
                done_clone.store(true, Ordering::SeqCst);
                let result: Result<(), starnix_uapi::errors::Errno> = Ok(());
                result
            };
            let (write_thread, req) =
                SpawnRequestBuilder::new().with_sync_closure(closure).build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);

            let fh = file_handle.clone();
            let done_clone = done.clone();
            let closure = move |current_task: &CurrentTask| {
                while !done_clone.load(Ordering::SeqCst) {
                    fh.ftruncate(current_task, 0).expect("truncate failed");
                }
                let result: Result<(), starnix_uapi::errors::Errno> = Ok(());
                result
            };
            let (truncate_thread, req) =
                SpawnRequestBuilder::new().with_sync_closure(closure).build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);

            // If we read from the file, we should always find an increasing sequence. If there are
            // races, then we might unexpectedly see zeroes.
            while !done.load(Ordering::SeqCst) {
                let mut buffer = VecOutputBuffer::new(4096);
                let amount =
                    file_handle.read_at(&current_task, 0, &mut buffer).expect("read failed");
                let mut last = None;
                let buffer = &Vec::from(buffer)[..amount];
                for i in
                    buffer.chunks_exact(8).map(|chunk| U64::<LE>::read_from_bytes(chunk).unwrap())
                {
                    if let Some(last) = last {
                        assert!(i.get() > last, "buffer: {:?}", buffer);
                    }
                    last = Some(i.get());
                }
            }

            let _ = write_thread().unwrap();
            let _ = truncate_thread().unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn zero_byte_write_does_not_strip_suid_killpriv() {
        spawn_kernel_and_run(async |current_task| {
            let mut creds = (*current_task.current_creds()).as_ref().clone();
            creds.cap_effective &= !CAP_FSETID;
            current_task.set_creds(creds);

            let entry = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "suid_test".into(),
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_SUID),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry;
            let file = entry.open_anonymous(&current_task, OpenFlags::RDWR).expect("open");

            assert!(!file.node().has_no_privileges());
            assert!(file.node().info().mode.contains(FileMode::ISUID));

            let mut empty = VecInputBuffer::new(&[]);
            let written = file.write(&current_task, &mut empty).expect("write 0");
            assert_eq!(written, 0);
            assert!(file.node().info().mode.contains(FileMode::ISUID));

            let mut non_empty = VecInputBuffer::new(TEST_PAYLOAD);
            let written = file.write(&current_task, &mut non_empty).expect("write data");
            assert_eq!(written, TEST_PAYLOAD.len());
            assert!(!file.node().info().mode.contains(FileMode::ISUID));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn chmod_suid_after_open_strips_on_write_killpriv() {
        spawn_kernel_and_run(async |current_task| {
            let entry = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "chmod_after_open".into(),
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry;
            let file = entry.open_anonymous(&current_task, OpenFlags::RDWR).expect("open");

            assert!(file.node().has_no_privileges());
            assert!(!file.node().info().mode.contains(FileMode::ISUID));

            let mount = file.name.to_passive().mount;
            file.node()
                .chmod(&current_task, &mount, FileMode::from_bits(MODE_REGULAR_SUID))
                .expect("chmod");
            assert!(!file.node().has_no_privileges());
            assert!(file.node().info().mode.contains(FileMode::ISUID));

            let mut creds = (*current_task.current_creds()).as_ref().clone();
            creds.cap_effective &= !CAP_FSETID;
            current_task.set_creds(creds);

            let mut payload = VecInputBuffer::new(TEST_PAYLOAD);
            let written = file.write(&current_task, &mut payload).expect("write data");
            assert_eq!(written, TEST_PAYLOAD.len());
            assert!(!file.node().info().mode.contains(FileMode::ISUID));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn write_clears_file_capabilities_without_suid_killpriv() {
        spawn_kernel_and_run(async |current_task| {
            let entry = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "file_caps".into(),
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_EXECUTABLE),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry;
            let file = entry.open_anonymous(&current_task, OpenFlags::RDWR).expect("open");

            assert!(file.node().has_no_privileges());
            assert!(!file.node().info().mode.contains(FileMode::ISUID));
            assert!(!file.node().info().mode.contains(FileMode::ISGID));

            let (permitted_low, permitted_high) = CAP_NET_RAW.as_abi_v3();
            let cap_data = vfs_cap_data {
                magic_etc: (VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE).to_le(),
                data: [
                    vfs_cap_data__bindgen_ty_1 { permitted: permitted_low.to_le(), inheritable: 0 },
                    vfs_cap_data__bindgen_ty_1 {
                        permitted: permitted_high.to_le(),
                        inheritable: 0,
                    },
                ],
            };
            let mount = file.name.to_passive().mount;
            let cap_xattr = XATTR_NAME_CAPS.to_bytes().into();
            file.node()
                .set_xattr(&current_task, &mount, cap_xattr, cap_data.as_bytes(), XattrOp::Create)
                .expect("set_xattr");
            assert!(!file.node().has_no_privileges());
            assert!(
                file.node()
                    .get_xattr(
                        &current_task,
                        &mount,
                        cap_xattr,
                        std::mem::size_of::<vfs_cap_data>()
                    )
                    .is_ok()
            );

            let mut empty = VecInputBuffer::new(&[]);
            let written = file.write(&current_task, &mut empty).expect("write 0");
            assert_eq!(written, 0);
            assert!(
                file.node()
                    .get_xattr(
                        &current_task,
                        &mount,
                        cap_xattr,
                        std::mem::size_of::<vfs_cap_data>()
                    )
                    .is_ok()
            );

            let mut payload = VecInputBuffer::new(TEST_PAYLOAD);
            let written = file.write(&current_task, &mut payload).expect("write data");
            assert_eq!(written, TEST_PAYLOAD.len());
            assert_eq!(
                file.node().get_xattr(
                    &current_task,
                    &mount,
                    cap_xattr,
                    std::mem::size_of::<vfs_cap_data>(),
                ),
                Err(errno!(ENODATA)),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn non_regular_and_private_files_skip_killpriv_check() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            register_pipe_fs(kernel.expando.get::<FsRegistry>().as_ref());
            mem_device_init(&kernel).expect("mem_device_init");

            let (_pipe_out, pipe_in) = new_pipe(&current_task).expect("new_pipe");
            assert!(pipe_in.node().has_no_privileges());

            let anon_file =
                Anon::new_file(&current_task, Box::new(DevNull), OpenFlags::RDWR, "[null]")
                    .expect("new_file");
            assert!(anon_file.node().has_no_privileges());

            let private_anon_file = new_null_file(&current_task, OpenFlags::RDWR);
            assert!(private_anon_file.node().has_no_privileges());

            let private_regular_file = MemoryRegularFile::new_private_file_with_ops(
                &current_task,
                Box::new(DevNull),
                0,
                OpenFlags::RDWR,
                "[private_reg]",
            );
            assert!(private_regular_file.node().is_reg());
            assert!(private_regular_file.node().is_private());
            assert!(private_regular_file.node().has_no_privileges());

            let chr_node = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "null_chr".into(),
                    FileMode::IFCHR | FileMode::from_bits(MODE_CHAR_DEVICE),
                    DeviceId::NULL,
                )
                .expect("create_node");
            let chr_file = chr_node.open(&current_task, OpenFlags::RDWR).expect("open chr");
            assert!(chr_file.node().has_no_privileges());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn file_object_strips_creation_and_cloexec_flags() {
        spawn_kernel_and_run(async |current_task| {
            let file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "flag_test".into(),
                    OpenFlags::RDWR
                        | OpenFlags::CREAT
                        | OpenFlags::EXCL
                        | OpenFlags::NOCTTY
                        | OpenFlags::TRUNC
                        | OpenFlags::CLOEXEC
                        | OpenFlags::APPEND
                        | OpenFlags::NONBLOCK,
                    FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    ResolveFlags::empty(),
                )
                .expect("open_file_at");

            let stripped = OpenFlags::CREAT
                | OpenFlags::EXCL
                | OpenFlags::NOCTTY
                | OpenFlags::TRUNC
                | OpenFlags::CLOEXEC;
            let flags = file.flags();
            assert!(!flags.intersects(stripped), "unexpected flags: {flags:?}");
            assert_eq!(
                flags,
                OpenFlags::RDWR | OpenFlags::APPEND | OpenFlags::NONBLOCK | OpenFlags::LARGEFILE
            );

            let opath_file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "/".into(),
                    OpenFlags::PATH
                        | OpenFlags::CLOEXEC
                        | OpenFlags::DIRECTORY
                        | OpenFlags::NOFOLLOW,
                    FileMode::EMPTY,
                    ResolveFlags::empty(),
                )
                .expect("open_file_at O_PATH");
            assert!(!opath_file.flags().contains(OpenFlags::CLOEXEC));
            assert_eq!(
                opath_file.flags(),
                OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_blocking_op_with_waiter() {
        use super::{EventHandler, FdEvents, FileObject, FileOps, WaitCanceler, Waiter};
        use crate::task::WaitQueue;
        use starnix_uapi::error;
        use starnix_uapi::errors::Errno;

        struct TestWaitFileOps {
            waiters: WaitQueue,
        }

        impl FileOps for TestWaitFileOps {
            fileops_impl_dataless!();
            fileops_impl_nonseekable!();
            fileops_impl_noop_sync!();

            fn wait_async(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                waiter: &Waiter,
                events: FdEvents,
                handler: EventHandler,
            ) -> Option<WaitCanceler> {
                Some(self.waiters.wait_async_fd_events(waiter, events, handler))
            }

            fn query_events(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
            ) -> Result<FdEvents, Errno> {
                Ok(FdEvents::empty())
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let file_waiters = WaitQueue::default();
            let file = Anon::new_file(
                &current_task,
                Box::new(TestWaitFileOps { waiters: file_waiters.clone() }),
                OpenFlags::RDWR,
                "[test_blocking_op]",
            )
            .expect("new_file");

            // Fast-path: succeeds on the first call with `None` without registering any waiter.
            let mut calls = 0usize;
            let res =
                file.blocking_op_with_waiter(&current_task, FdEvents::POLLOUT, None, |waiter| {
                    calls += 1;
                    assert!(waiter.is_none());
                    Ok(42)
                });
            assert_eq!(res, Ok(42));
            assert_eq!(calls, 1);
            assert!(file_waiters.is_empty());

            // O_NONBLOCK: returns EAGAIN on the first `None` call without registering a waiter.
            let nb_waiters = WaitQueue::default();
            let nb_file = Anon::new_file(
                &current_task,
                Box::new(TestWaitFileOps { waiters: nb_waiters.clone() }),
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                "[test_blocking_op_nonblock]",
            )
            .expect("new_file");
            let mut nb_calls = 0usize;
            let nb_res: Result<(), Errno> =
                nb_file.blocking_op_with_waiter(&current_task, FdEvents::POLLOUT, None, |waiter| {
                    nb_calls += 1;
                    assert!(waiter.is_none());
                    error!(EAGAIN)
                });
            assert_eq!(nb_res, error!(EAGAIN));
            assert_eq!(nb_calls, 1);
            assert!(nb_waiters.is_empty());

            // Waking solely via an op-registered WaitQueue when `file_waiters` is never notified,
            // plus cleanup of both cancelers on success exit.
            let op_wait_queue = WaitQueue::default();
            let mut op_calls = 0usize;
            let op_res =
                file.blocking_op_with_waiter(&current_task, FdEvents::POLLOUT, None, |waiter| {
                    op_calls += 1;
                    match op_calls {
                        1 => {
                            assert!(waiter.is_none());
                            error!(EAGAIN)
                        }
                        2 => {
                            let mut w = waiter.expect("expected BlockingOpWaiter on retry");
                            assert_eq!(file_waiters.len(), 1);
                            assert_eq!(op_wait_queue.len(), 0);
                            assert_eq!(w.waiter().wait_queues_len(), 1);
                            assert_eq!(w.waiter().callbacks_len(), 1);
                            let canceler = op_wait_queue.wait_async_fd_events(
                                w.waiter(),
                                FdEvents::POLLOUT,
                                EventHandler::None,
                            );
                            w.add_canceler(canceler);
                            assert!(w.has_canceler());
                            assert_eq!(op_wait_queue.len(), 1);
                            assert_eq!(w.waiter().wait_queues_len(), 2);
                            assert_eq!(w.waiter().callbacks_len(), 2);
                            op_wait_queue.notify_fd_events(FdEvents::POLLOUT);
                            error!(EAGAIN)
                        }
                        3 => {
                            let w = waiter.expect("expected BlockingOpWaiter on retry");
                            assert_eq!(file_waiters.len(), 1);
                            assert_eq!(op_wait_queue.len(), 0);
                            assert_eq!(w.waiter().wait_queues_len(), 1);
                            assert_eq!(w.waiter().callbacks_len(), 1);
                            Ok(7)
                        }
                        _ => unreachable!(),
                    }
                });
            assert_eq!(op_res, Ok(7));
            assert_eq!(op_calls, 3);
            assert!(file_waiters.is_empty());
            assert!(op_wait_queue.is_empty());

            // Multiple EAGAIN retries waking from `file_waiters` while two op-registered wait
            // queues remain armed (verifying `add_canceler` merges via `merge_unbounded` and
            // WaitQueue/Waiter lengths stay bounded across iterations).
            let op_q1 = WaitQueue::default();
            let op_q2 = WaitQueue::default();
            let mut retry_calls = 0usize;
            let retry_res =
                file.blocking_op_with_waiter(&current_task, FdEvents::POLLOUT, None, |waiter| {
                    retry_calls += 1;
                    if retry_calls == 1 {
                        assert!(waiter.is_none());
                        return error!(EAGAIN);
                    }
                    let mut w = waiter.expect("expected BlockingOpWaiter on retry");
                    assert_eq!(file_waiters.len(), 1);
                    assert_eq!(op_q1.len(), 0);
                    assert_eq!(op_q2.len(), 0);
                    assert_eq!(w.waiter().wait_queues_len(), 1);
                    assert_eq!(w.waiter().callbacks_len(), 1);

                    if retry_calls <= 5 {
                        let c1 = op_q1.wait_async_fd_events(
                            w.waiter(),
                            FdEvents::POLLOUT,
                            EventHandler::None,
                        );
                        let c2 = op_q2.wait_async_fd_events(
                            w.waiter(),
                            FdEvents::POLLOUT,
                            EventHandler::None,
                        );
                        w.add_canceler(c1);
                        w.add_canceler(c2);
                        assert_eq!(op_q1.len(), 1);
                        assert_eq!(op_q2.len(), 1);
                        assert_eq!(w.waiter().wait_queues_len(), 3);
                        assert_eq!(w.waiter().callbacks_len(), 3);
                        file_waiters.notify_fd_events(FdEvents::POLLOUT);
                        error!(EAGAIN)
                    } else {
                        Ok(99)
                    }
                });
            assert_eq!(retry_res, Ok(99));
            assert_eq!(retry_calls, 6);
            assert!(file_waiters.is_empty());
            assert!(op_q1.is_empty());
            assert!(op_q2.is_empty());

            // Cleanup on timeout exit cancels both the file wait and op-registered wait.
            let timeout_res: Result<(), Errno> = file.blocking_op_with_waiter(
                &current_task,
                FdEvents::POLLOUT,
                Some(zx::MonotonicInstant::ZERO),
                |waiter| {
                    if let Some(mut w) = waiter {
                        let canceler = op_wait_queue.wait_async_fd_events(
                            w.waiter(),
                            FdEvents::POLLOUT,
                            EventHandler::None,
                        );
                        w.add_canceler(canceler);
                        assert_eq!(op_wait_queue.len(), 1);
                    }
                    error!(EAGAIN)
                },
            );
            assert_eq!(timeout_res, error!(EAGAIN));
            assert!(file_waiters.is_empty());
            assert!(op_wait_queue.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_append_eof_offset_dispatch_and_forwarding() {
        struct AppendOpsState {
            seek_count: AtomicUsize,
            append_count: AtomicUsize,
            write_count: AtomicUsize,
            last_write_offset: AtomicUsize,
            append_result: Mutex<Result<off_t, Errno>>,
        }

        impl AppendOpsState {
            fn new(append_result: Result<off_t, Errno>) -> Arc<Self> {
                Arc::new(Self {
                    seek_count: AtomicUsize::new(0),
                    append_count: AtomicUsize::new(0),
                    write_count: AtomicUsize::new(0),
                    last_write_offset: AtomicUsize::new(0),
                    append_result: Mutex::new(append_result),
                })
            }
        }

        struct RecordingAppendOps {
            state: Arc<AppendOpsState>,
        }

        impl CloseFreeSafe for RecordingAppendOps {}

        impl FileOps for RecordingAppendOps {
            fileops_impl_noop_sync!();

            fn is_seekable(&self) -> bool {
                true
            }

            fn read(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _offset: usize,
                _data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                Ok(0)
            }

            fn write(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                self.state.write_count.fetch_add(1, Ordering::SeqCst);
                self.state.last_write_offset.store(offset, Ordering::SeqCst);
                Ok(data.drain())
            }

            fn seek(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _current_offset: off_t,
                _target: SeekTarget,
            ) -> Result<off_t, Errno> {
                self.state.seek_count.fetch_add(1, Ordering::SeqCst);
                Ok(10)
            }

            fn append_eof_offset(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
            ) -> Result<off_t, Errno> {
                self.state.append_count.fetch_add(1, Ordering::SeqCst);
                self.state.append_result.lock().clone()
            }
        }

        struct DelegatingAppendOps {
            inner: RecordingAppendOps,
        }

        impl FileOps for DelegatingAppendOps {
            fileops_impl_delegate_read_write_and_seek!(self, self.inner);
            fileops_impl_noop_sync!();
        }

        spawn_kernel_and_run(async |current_task| {
            let assert_append_and_seek = |ops: Box<dyn FileOps>, state: Arc<AppendOpsState>| {
                let file = Anon::new_file(
                    &current_task,
                    ops,
                    OpenFlags::RDWR | OpenFlags::APPEND,
                    "[append_test]",
                )
                .expect("new_file");

                let mut payload = VecInputBuffer::new(TEST_PAYLOAD);
                assert_eq!(
                    file.write(&current_task, &mut payload).expect("append write"),
                    TEST_PAYLOAD.len()
                );
                assert_eq!(state.append_count.load(Ordering::SeqCst), 1);
                assert_eq!(state.seek_count.load(Ordering::SeqCst), 0);
                assert_eq!(state.write_count.load(Ordering::SeqCst), 1);
                assert_eq!(state.last_write_offset.load(Ordering::SeqCst), 42);

                assert_eq!(file.seek(&current_task, SeekTarget::End(0)).expect("seek end"), 10);
                assert_eq!(state.seek_count.load(Ordering::SeqCst), 1);
                assert_eq!(state.append_count.load(Ordering::SeqCst), 1);

                *state.append_result.lock() = Err(errno!(EIO));
                let mut err_payload = VecInputBuffer::new(TEST_PAYLOAD);
                assert_eq!(file.write(&current_task, &mut err_payload).unwrap_err(), errno!(EIO));
                assert_eq!(state.append_count.load(Ordering::SeqCst), 2);
                assert_eq!(state.seek_count.load(Ordering::SeqCst), 1);
                assert_eq!(state.write_count.load(Ordering::SeqCst), 1);
            };

            // Direct `FileOps` implementation.
            let direct_state = AppendOpsState::new(Ok(42));
            assert_append_and_seek(
                Box::new(RecordingAppendOps { state: direct_state.clone() }),
                direct_state,
            );

            // Blanket `Deref` forwarding (`Arc<RecordingAppendOps>`).
            let deref_state = AppendOpsState::new(Ok(42));
            assert_append_and_seek(
                Box::new(Arc::new(RecordingAppendOps { state: deref_state.clone() })),
                deref_state,
            );

            // `ProxyFileOps` forwarding.
            let proxy_state = AppendOpsState::new(Ok(42));
            let inner_file = Anon::new_file(
                &current_task,
                Box::new(RecordingAppendOps { state: proxy_state.clone() }),
                OpenFlags::RDWR | OpenFlags::APPEND,
                "[append_proxy_inner]",
            )
            .expect("new_file");
            assert_append_and_seek(Box::new(ProxyFileOps(inner_file)), proxy_state);

            // `fileops_impl_delegate_read_write_and_seek!` forwarding.
            let delegate_state = AppendOpsState::new(Ok(42));
            assert_append_and_seek(
                Box::new(DelegatingAppendOps {
                    inner: RecordingAppendOps { state: delegate_state.clone() },
                }),
                delegate_state,
            );
        })
        .await;
    }

    struct TestCryptFs {
        crypt_service: Arc<CryptService>,
        supports_hw_wrapped_keys: bool,
    }

    impl FileSystemOps for TestCryptFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }

        fn name(&self) -> &'static FsStr {
            "test_crypt_fs".into()
        }

        fn crypt_service(&self) -> Option<Arc<CryptService>> {
            Some(Arc::clone(&self.crypt_service))
        }

        fn supports_hw_wrapped_keys(&self) -> bool {
            self.supports_hw_wrapped_keys
        }
    }

    fn mock_derive_raw_secret(wrapped_key: &[u8]) -> [u8; AES256_KEY_SIZE] {
        let mut derived = [0u8; AES256_KEY_SIZE];
        for (i, &byte) in wrapped_key.iter().enumerate() {
            derived[i % AES256_KEY_SIZE] ^= byte;
        }
        derived
    }

    fn spawn_mock_inline_crypto_proxy()
    -> (InlineEncryptionDeviceSynchronousProxy, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (client, server) = fidl::endpoints::create_sync_proxy::<InlineEncryptionDeviceMarker>();
        let (key_tx, key_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server.into_stream();
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        InlineEncryptionDeviceRequest::DeriveRawSecret {
                            wrapped_key,
                            responder,
                        } => {
                            let _ = key_tx.send(wrapped_key.clone());
                            let derived_secret = mock_derive_raw_secret(&wrapped_key);
                            let _ = responder.send(Ok(&derived_secret));
                        }
                        InlineEncryptionDeviceRequest::ProgramKey {
                            wrapped_key,
                            responder,
                            ..
                        } => {
                            let _ = key_tx.send(wrapped_key);
                            let (_server_ep, client_ep) = zx::EventPair::create();
                            let _ = responder.send(Ok(client_ep));
                        }
                    }
                }
            });
        });
        (client, key_rx)
    }

    fn open_test_crypt_file(
        current_task: &CurrentTask,
        supports_hw_wrapped_keys: bool,
    ) -> (FileHandle, Option<std::sync::mpsc::Receiver<Vec<u8>>>) {
        let (inline_crypto_proxy, key_rx) = if supports_hw_wrapped_keys {
            let (proxy, rx) = spawn_mock_inline_crypto_proxy();
            (Some(proxy), Some(rx))
        } else {
            (None, None)
        };
        let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], inline_crypto_proxy));
        let fs = FileSystem::new(
            current_task.kernel(),
            CacheMode::Uncached,
            TestCryptFs { crypt_service, supports_hw_wrapped_keys },
            FileSystemOptions::default(),
        )
        .expect("create TestCryptFs");
        let root_ino = fs.allocate_ino();
        fs.create_root(root_ino, SimpleFileNode::new(|_| Ok(DevNull)));
        let file = fs.root().open_anonymous(current_task, OpenFlags::RDONLY).expect("open root");
        (file, key_rx)
    }

    fn map_page_before_guard(current_task: &CurrentTask) -> (UserAddress, UserAddress) {
        let page_size = *PAGE_SIZE as usize;
        let two_pages = map_memory(current_task, UserAddress::default(), (*PAGE_SIZE) * 2);
        let guard_page = (two_pages + *PAGE_SIZE).unwrap();
        current_task
            .mm()
            .unwrap()
            .protect(current_task, guard_page, page_size, ProtectionFlags::empty())
            .expect("protect guard page");
        let arg_addr = (guard_page - std::mem::size_of::<fscrypt_add_key_arg>()).unwrap();
        (guard_page, arg_addr)
    }

    #[::fuchsia::test]
    async fn fscrypt_add_key_non_fscrypt_fds_return_enotsup_before_reading_payload() {
        spawn_kernel_and_run(async |current_task| {
            let (_guard_page, arg_addr) = map_page_before_guard(&current_task);

            let epoll_file = EpollFileObject::new_file(&current_task);
            let tmpfs_dir = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "/".into(),
                    OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                    FileMode::EMPTY,
                    ResolveFlags::empty(),
                )
                .expect("open tmpfs dir");
            let tmpfs_file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "tmpfs_fscrypt_test".into(),
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    ResolveFlags::empty(),
                )
                .expect("open tmpfs file");

            for file in [epoll_file, tmpfs_dir, tmpfs_file] {
                for raw_size in [4096u32, 1 << 20, u32::MAX] {
                    let arg = fscrypt_add_key_arg {
                        key_spec: fscrypt_key_specifier {
                            type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                            ..Default::default()
                        },
                        raw_size,
                        ..Default::default()
                    };
                    current_task.write_object(arg_addr.into(), &arg).expect("write arg");
                    assert_eq!(
                        file.ioctl(&current_task, FS_IOC_ADD_ENCRYPTION_KEY, arg_addr.into()),
                        Err(errno!(ENOTSUP)),
                        "expected ENOTSUP for raw_size={raw_size} on non-fscrypt fd",
                    );
                }

                // Unsupported filesystems must fail fast with ENOTSUP without touching user memory.
                for req in [
                    FS_IOC_ADD_ENCRYPTION_KEY,
                    FS_IOC_SET_ENCRYPTION_POLICY,
                    FS_IOC_REMOVE_ENCRYPTION_KEY,
                ] {
                    assert_eq!(
                        file.ioctl(&current_task, req, UserAddress::NULL.into()),
                        Err(errno!(ENOTSUP)),
                    );
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn fscrypt_add_key_validates_fields_and_bounds_before_reading_payload() {
        spawn_kernel_and_run(async |current_task| {
            let (guard_page, arg_addr) = map_page_before_guard(&current_task);

            let (standard_file, _) = open_test_crypt_file(&current_task, false);
            let base_arg = || fscrypt_add_key_arg {
                key_spec: fscrypt_key_specifier {
                    type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                    ..Default::default()
                },
                raw_size: FSCRYPT_MAX_KEY_SIZE,
                ..Default::default()
            };

            let expect_add_key_err =
                |file: &FileHandle, arg: &fscrypt_add_key_arg, expected: Errno, label: &str| {
                    current_task.write_object(arg_addr.into(), arg).expect("write arg");
                    assert_eq!(
                        file.ioctl(&current_task, FS_IOC_ADD_ENCRYPTION_KEY, arg_addr.into()),
                        Err(expected.clone()),
                        "expected {expected:?} for {label}",
                    );
                };

            // Out-of-bounds raw_size must fail with EINVAL before touching the guard page.
            for raw_size in [0u32, 1, 15, FSCRYPT_MAX_KEY_SIZE + 1, 128, 4096, 1 << 20, u32::MAX] {
                let mut arg = base_arg();
                arg.raw_size = raw_size;
                expect_add_key_err(
                    &standard_file,
                    &arg,
                    errno!(EINVAL),
                    &format!("raw_size={raw_size}"),
                );
            }

            // Reserved fields, invalid flags, and invalid key_spec fields must fail with EINVAL
            // before reading the payload or returning ENOTSUP for unimplemented stubs.
            let mut bad_reserved = base_arg();
            bad_reserved.__reserved[0] = 1;
            let mut bad_reserved_last = base_arg();
            bad_reserved_last.__reserved[6] = 1;
            let mut bad_spec_reserved = base_arg();
            bad_spec_reserved.key_spec.__reserved = 1;
            let mut bad_spec_union_first = base_arg();
            bad_spec_union_first.key_spec.u.__reserved = std::array::from_fn(|i| u8::from(i == 0));
            let mut bad_spec_union_last = base_arg();
            bad_spec_union_last.key_spec.u.__reserved = std::array::from_fn(|i| u8::from(i == 31));
            let mut unknown_flag = base_arg();
            unknown_flag.__flags = 0x2;
            let mut bad_type = base_arg();
            bad_type.key_spec.type_ = 99;
            let mut key_id_with_raw = base_arg();
            key_id_with_raw.key_id = 1;
            let mut key_id_with_oversized_raw = base_arg();
            key_id_with_oversized_raw.key_id = 1;
            key_id_with_oversized_raw.raw_size = 4096;
            let mut descriptor_oversized = base_arg();
            descriptor_oversized.key_spec.type_ = FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR;
            descriptor_oversized.raw_size = 4096;
            let mut hw_wrapped_descriptor = base_arg();
            hw_wrapped_descriptor.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_wrapped_descriptor.key_spec.type_ = FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR;
            let mut hw_wrapped_oversized = base_arg();
            hw_wrapped_oversized.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_wrapped_oversized.raw_size = FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE + 1;
            let mut hw_wrapped_undersized = base_arg();
            hw_wrapped_undersized.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_wrapped_undersized.raw_size = FSCRYPT_MIN_KEY_SIZE - 1;

            for (label, bad_arg) in [
                ("__reserved[0]", bad_reserved),
                ("__reserved[6]", bad_reserved_last),
                ("key_spec.__reserved", bad_spec_reserved),
                ("key_spec.u.__reserved[0]", bad_spec_union_first),
                ("key_spec.u.__reserved[31]", bad_spec_union_last),
                ("unknown __flags", unknown_flag),
                ("invalid key_spec.type_", bad_type),
                ("key_id with non-zero raw_size", key_id_with_raw),
                ("key_id with oversized raw_size", key_id_with_oversized_raw),
                ("descriptor oversized", descriptor_oversized),
                ("hw_wrapped with descriptor", hw_wrapped_descriptor),
                ("hw_wrapped oversized", hw_wrapped_oversized),
                ("hw_wrapped undersized", hw_wrapped_undersized),
            ] {
                expect_add_key_err(&standard_file, &bad_arg, errno!(EINVAL), label);
            }

            // Unsupported but well-formed hw_wrapped / key_id / descriptor requests return ENOTSUP
            // without reading the payload.
            let mut hw_wrapped_without_support = base_arg();
            hw_wrapped_without_support.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_wrapped_without_support.raw_size = FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE;
            expect_add_key_err(
                &standard_file,
                &hw_wrapped_without_support,
                errno!(ENOTSUP),
                "hw_wrapped without support",
            );

            let mut key_id_only = base_arg();
            key_id_only.key_id = 1;
            key_id_only.raw_size = 0;
            expect_add_key_err(
                &standard_file,
                &key_id_only,
                errno!(ENOTSUP),
                "key_id without raw_size",
            );

            let mut descriptor_arg = base_arg();
            descriptor_arg.key_spec.type_ = FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR;
            descriptor_arg.key_spec.u.descriptor =
                fscrypt_descriptor { value: [1; 8], ..Default::default() };
            descriptor_arg.raw_size = FSCRYPT_MAX_KEY_SIZE;
            expect_add_key_err(&standard_file, &descriptor_arg, errno!(ENOTSUP), "descriptor");

            // Valid sizes bordering the PROT_NONE guard page reach read_memory_to_slice and fault
            // with EFAULT (confirming the guard page detects payload reads).
            for raw_size in [FSCRYPT_MIN_KEY_SIZE, FSCRYPT_MAX_KEY_SIZE] {
                let mut arg = base_arg();
                arg.raw_size = raw_size;
                expect_add_key_err(
                    &standard_file,
                    &arg,
                    errno!(EFAULT),
                    &format!("guard page control raw_size={raw_size}"),
                );
            }

            // Valid 16-byte and 64-byte keys placed flush against the PROT_NONE guard page succeed
            // without over-reading past raw_size, and write back the derived key identifier.
            for raw_size in [FSCRYPT_MIN_KEY_SIZE, FSCRYPT_MAX_KEY_SIZE] {
                let mut arg = base_arg();
                arg.raw_size = raw_size;
                let flush_arg_addr = (arg_addr - raw_size as usize).unwrap();
                let key_addr = (guard_page - raw_size as usize).unwrap();
                current_task.write_object(flush_arg_addr.into(), &arg).expect("write arg");
                let raw_key: Vec<u8> =
                    (0..raw_size).map(|i| (i as u8).wrapping_add(0xAB)).collect();
                current_task.write_memory(key_addr, &raw_key).expect("write key");
                assert_eq!(
                    standard_file.ioctl(
                        &current_task,
                        FS_IOC_ADD_ENCRYPTION_KEY,
                        flush_arg_addr.into(),
                    ),
                    Ok(SUCCESS),
                    "expected valid raw_size={raw_size} flush against guard page to succeed",
                );
                let expected_id = CryptService::new(&[0; 32], &[1; 32], None)
                    .add_wrapping_key(&raw_key, 0)
                    .expect("derive expected id");
                let written_arg: fscrypt_add_key_arg =
                    current_task.read_object(flush_arg_addr.into()).expect("read written arg");
                // SAFETY: `FS_IOC_ADD_ENCRYPTION_KEY` populated `key_spec.u.identifier` for
                // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
                let identifier = unsafe { written_arg.key_spec.u.identifier.value };
                assert_eq!(identifier, expected_id);
            }

            // On a mount supporting HW-wrapped keys, standard keys remain capped at
            // FSCRYPT_MAX_KEY_SIZE while HW-wrapped keys are accepted in 16..=128 bytes and
            // rejected outside that range before touching the guard page.
            let (inlinecrypt_file, hw_key_rx) = open_test_crypt_file(&current_task, true);
            let hw_key_rx = hw_key_rx.expect("inlinecrypt mock key receiver");
            let mut raw_too_big = base_arg();
            raw_too_big.raw_size = FSCRYPT_MAX_KEY_SIZE + 1;
            expect_add_key_err(
                &inlinecrypt_file,
                &raw_too_big,
                errno!(EINVAL),
                "inlinecrypt standard raw_size > FSCRYPT_MAX_KEY_SIZE",
            );

            for raw_size in [0u32, 15, FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE + 1, 4096, 1 << 20, u32::MAX]
            {
                let mut arg = base_arg();
                arg.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
                arg.raw_size = raw_size;
                expect_add_key_err(
                    &inlinecrypt_file,
                    &arg,
                    errno!(EINVAL),
                    &format!("HW-wrapped raw_size={raw_size}"),
                );
            }

            let mut hw_descriptor = base_arg();
            hw_descriptor.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_descriptor.key_spec.type_ = FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR;
            expect_add_key_err(
                &inlinecrypt_file,
                &hw_descriptor,
                errno!(EINVAL),
                "inlinecrypt hw_wrapped with descriptor",
            );

            for raw_size in [
                FSCRYPT_MIN_KEY_SIZE,
                FSCRYPT_MAX_KEY_SIZE,
                68,
                96,
                FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE,
            ] {
                let mut arg = base_arg();
                arg.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
                arg.raw_size = raw_size;
                expect_add_key_err(
                    &inlinecrypt_file,
                    &arg,
                    errno!(EFAULT),
                    &format!("inlinecrypt guard page control HW-wrapped raw_size={raw_size}"),
                );
            }

            // Valid 128-byte HW-wrapped key placed flush against the guard page succeeds,
            // delivers all 128 bytes intact to the inline encryption service, and writes back
            // the derived key identifier.
            let hw_raw_size = FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE;
            let mut hw_arg = base_arg();
            hw_arg.__flags = __FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED;
            hw_arg.raw_size = hw_raw_size;
            let flush_hw_arg_addr = (arg_addr - hw_raw_size as usize).unwrap();
            let hw_key_addr = (guard_page - hw_raw_size as usize).unwrap();
            current_task.write_object(flush_hw_arg_addr.into(), &hw_arg).expect("write arg");
            let hw_raw_key: Vec<u8> =
                (0..hw_raw_size).map(|i| (i as u8).wrapping_add(0xCD)).collect();
            current_task.write_memory(hw_key_addr, &hw_raw_key).expect("write key");
            assert_eq!(
                inlinecrypt_file.ioctl(
                    &current_task,
                    FS_IOC_ADD_ENCRYPTION_KEY,
                    flush_hw_arg_addr.into(),
                ),
                Ok(SUCCESS),
            );
            assert_eq!(hw_key_rx.try_recv(), Ok(hw_raw_key.clone()));
            assert_eq!(hw_key_rx.try_recv(), Ok(hw_raw_key.clone()));
            assert!(hw_key_rx.try_recv().is_err());

            let expected_hw_secret = mock_derive_raw_secret(&hw_raw_key);
            let expected_hw_id = CryptService::new(&[0; 32], &[1; 32], None)
                .add_wrapping_key(&expected_hw_secret, 0)
                .expect("derive expected hw key id");
            let written_hw_arg: fscrypt_add_key_arg =
                current_task.read_object(flush_hw_arg_addr.into()).expect("read written hw arg");
            // SAFETY: `FS_IOC_ADD_ENCRYPTION_KEY` populated `key_spec.u.identifier` for
            // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
            let hw_identifier = unsafe { written_hw_arg.key_spec.u.identifier.value };
            assert_eq!(hw_identifier, expected_hw_id);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn fscrypt_remove_key_validates_fields_and_removes_key() {
        spawn_kernel_and_run(async |current_task| {
            let (guard_page, add_arg_addr) = map_page_before_guard(&current_task);
            let (file, _) = open_test_crypt_file(&current_task, false);

            // Add a key so valid removal has a real identifier to forget.
            let add_arg = fscrypt_add_key_arg {
                key_spec: fscrypt_key_specifier {
                    type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                    ..Default::default()
                },
                raw_size: FSCRYPT_MAX_KEY_SIZE,
                ..Default::default()
            };
            let flush_add_arg_addr = (add_arg_addr - FSCRYPT_MAX_KEY_SIZE as usize).unwrap();
            let key_addr = (guard_page - FSCRYPT_MAX_KEY_SIZE as usize).unwrap();
            current_task.write_object(flush_add_arg_addr.into(), &add_arg).expect("write add arg");
            current_task
                .write_memory(key_addr, &[0xABu8; FSCRYPT_MAX_KEY_SIZE as usize])
                .expect("write key");
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_ADD_ENCRYPTION_KEY, flush_add_arg_addr.into()),
                Ok(SUCCESS),
            );
            let added_arg: fscrypt_add_key_arg =
                current_task.read_object(flush_add_arg_addr.into()).expect("read added arg");
            // SAFETY: `FS_IOC_ADD_ENCRYPTION_KEY` populated `key_spec.u.identifier` for
            // `FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER`.
            let identifier = unsafe { added_arg.key_spec.u.identifier.value };

            let remove_arg_addr =
                (guard_page - std::mem::size_of::<fscrypt_remove_key_arg>()).unwrap();
            let base_remove_arg = || {
                let mut arg = fscrypt_remove_key_arg {
                    key_spec: fscrypt_key_specifier {
                        type_: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                arg.key_spec.u.identifier =
                    fscrypt_identifier { value: identifier, ..Default::default() };
                arg
            };

            let spec_addr =
                (remove_arg_addr + std::mem::offset_of!(fscrypt_remove_key_arg, key_spec)).unwrap();
            let flags_addr = (remove_arg_addr
                + std::mem::offset_of!(fscrypt_remove_key_arg, removal_status_flags))
            .unwrap();
            let reserved_addr = (remove_arg_addr
                + std::mem::offset_of!(fscrypt_remove_key_arg, __reserved))
            .unwrap();

            let write_remove_arg = |arg: &fscrypt_remove_key_arg| {
                current_task.write_object(spec_addr.into(), &arg.key_spec).expect("spec");
                current_task
                    .write_object(flags_addr.into(), &arg.removal_status_flags)
                    .expect("flags");
                current_task.write_object(reserved_addr.into(), &arg.__reserved).expect("reserved");
            };

            let mut bad_reserved_first = base_remove_arg();
            bad_reserved_first.__reserved[0] = 1;
            let mut bad_reserved_last = base_remove_arg();
            bad_reserved_last.__reserved[4] = 1;
            let mut bad_spec_reserved = base_remove_arg();
            bad_spec_reserved.key_spec.__reserved = 1;
            let mut bad_type = base_remove_arg();
            bad_type.key_spec.type_ = 99;
            let mut descriptor_with_reserved = fscrypt_remove_key_arg {
                key_spec: fscrypt_key_specifier {
                    type_: FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR,
                    ..Default::default()
                },
                ..Default::default()
            };
            descriptor_with_reserved.__reserved[0] = 1;

            const SENTINEL_FLAGS: u32 = 0xDEAD_BEEF;

            for (label, mut bad_arg) in [
                ("__reserved[0]", bad_reserved_first),
                ("__reserved[4]", bad_reserved_last),
                ("key_spec.__reserved", bad_spec_reserved),
                ("invalid key_spec.type_", bad_type),
                ("descriptor with non-zero __reserved", descriptor_with_reserved),
            ] {
                bad_arg.removal_status_flags = SENTINEL_FLAGS;
                write_remove_arg(&bad_arg);
                assert_eq!(
                    file.ioctl(&current_task, FS_IOC_REMOVE_ENCRYPTION_KEY, remove_arg_addr.into()),
                    Err(errno!(EINVAL)),
                    "expected EINVAL for {label}",
                );
                let flags: u32 = current_task.read_object(flags_addr.into()).expect("read flags");
                assert_eq!(
                    flags, SENTINEL_FLAGS,
                    "expected flags unmodified on EINVAL for {label}",
                );
            }

            let descriptor_arg = fscrypt_remove_key_arg {
                key_spec: fscrypt_key_specifier {
                    type_: FSCRYPT_KEY_SPEC_TYPE_DESCRIPTOR,
                    ..Default::default()
                },
                removal_status_flags: SENTINEL_FLAGS,
                ..Default::default()
            };
            write_remove_arg(&descriptor_arg);
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_REMOVE_ENCRYPTION_KEY, remove_arg_addr.into()),
                Err(errno!(ENOTSUP)),
            );
            let flags: u32 = current_task.read_object(flags_addr.into()).expect("read flags");
            assert_eq!(flags, SENTINEL_FLAGS, "expected flags unmodified on ENOTSUP");

            // Valid removal succeeds cleanly, clears removal_status_flags, and forgets the key.
            let mut valid_arg = base_remove_arg();
            valid_arg.removal_status_flags = SENTINEL_FLAGS;
            write_remove_arg(&valid_arg);
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_REMOVE_ENCRYPTION_KEY, remove_arg_addr.into()),
                Ok(SUCCESS),
            );
            let written_flags: u32 =
                current_task.read_object(flags_addr.into()).expect("read removal_status_flags");
            assert_eq!(written_flags, 0);

            // Repeating the removal confirms the key was actually forgotten and leaves
            // removal_status_flags unmodified on ENOKEY.
            write_remove_arg(&valid_arg);
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_REMOVE_ENCRYPTION_KEY, remove_arg_addr.into()),
                Err(errno!(ENOKEY)),
            );
            let flags: u32 = current_task.read_object(flags_addr.into()).expect("read flags");
            assert_eq!(flags, SENTINEL_FLAGS, "expected flags unmodified on ENOKEY");

            // Re-add the key and map the page read-only (PROT_READ): clearing
            // removal_status_flags must fail with EFAULT without modifying user memory.
            current_task.write_object(flush_add_arg_addr.into(), &add_arg).expect("write add arg");
            current_task
                .write_memory(key_addr, &[0xABu8; FSCRYPT_MAX_KEY_SIZE as usize])
                .expect("write key");
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_ADD_ENCRYPTION_KEY, flush_add_arg_addr.into()),
                Ok(SUCCESS),
            );
            write_remove_arg(&valid_arg);
            let rw_page = (guard_page - *PAGE_SIZE).unwrap();
            current_task
                .mm()
                .unwrap()
                .protect(&current_task, rw_page, *PAGE_SIZE as usize, ProtectionFlags::READ)
                .expect("protect read-only");
            assert_eq!(
                file.ioctl(&current_task, FS_IOC_REMOVE_ENCRYPTION_KEY, remove_arg_addr.into()),
                Err(errno!(EFAULT)),
            );
            let flags: u32 = current_task.read_object(flags_addr.into()).expect("read flags");
            assert_eq!(flags, SENTINEL_FLAGS, "expected flags unmodified on EFAULT");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn write_enforces_o_sync_and_o_dsync() {
        spawn_kernel_and_run(async |current_task| {
            // O_SYNC calls sync (not data_sync) on non-zero writes and skips 0-byte writes.
            let (ops, sync_count, data_sync_count, fail_sync) = RecordingSyncFileOps::new();
            let sync_file = Anon::new_file_extended(
                &current_task,
                Box::new(ops),
                OpenFlags::RDWR | OpenFlags::SYNC,
                "[o_sync_reg]",
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    current_task.current_fscred(),
                ),
            )
            .expect("new_file_extended");

            assert_eq!(sync_file.write(&current_task, &mut VecInputBuffer::new(&[])), Ok(0));
            assert_eq!(sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 0);

            assert_eq!(
                sync_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );
            assert_eq!(sync_count.load(Ordering::SeqCst), 1);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 0);

            assert_eq!(
                sync_file.write_at(&current_task, 0, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );
            assert_eq!(sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 0);

            let offset_before = sync_file.offset.read();
            fail_sync.store(true, Ordering::SeqCst);
            assert_eq!(
                sync_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Err(errno!(EIO))
            );
            assert_eq!(sync_count.load(Ordering::SeqCst), 3);
            assert_eq!(sync_file.offset.read(), offset_before);
            assert_eq!(*sync_file.offset.copy(), offset_before);

            // O_DSYNC calls data_sync (not sync) on non-zero writes and skips 0-byte writes.
            let (ops, sync_count, data_sync_count, fail_sync) = RecordingSyncFileOps::new();
            let dsync_file = Anon::new_file_extended(
                &current_task,
                Box::new(ops),
                OpenFlags::RDWR | OpenFlags::DSYNC,
                "[o_dsync_reg]",
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    current_task.current_fscred(),
                ),
            )
            .expect("new_file_extended");

            assert_eq!(dsync_file.write(&current_task, &mut VecInputBuffer::new(&[])), Ok(0));
            assert_eq!(sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 0);

            assert_eq!(
                dsync_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );
            assert_eq!(sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 1);

            let offset_before = dsync_file.offset.read();
            fail_sync.store(true, Ordering::SeqCst);
            assert_eq!(
                dsync_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Err(errno!(EIO))
            );
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(dsync_file.offset.read(), offset_before);
            assert_eq!(*dsync_file.offset.copy(), offset_before);

            // Plain writes without O_SYNC or O_DSYNC do not sync.
            let (ops, sync_count, data_sync_count, _fail_sync) = RecordingSyncFileOps::new();
            let plain_file = Anon::new_file_extended(
                &current_task,
                Box::new(ops),
                OpenFlags::RDWR,
                "[plain_reg]",
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    current_task.current_fscred(),
                ),
            )
            .expect("new_file_extended");

            assert_eq!(
                plain_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );
            assert_eq!(sync_count.load(Ordering::SeqCst), 0);
            assert_eq!(data_sync_count.load(Ordering::SeqCst), 0);

            // Block devices also honor O_SYNC and O_DSYNC.
            for (sync_flag, expected_sync, expected_data_sync) in
                [(OpenFlags::SYNC, 1, 0), (OpenFlags::DSYNC, 0, 1)]
            {
                let (ops, sync_count, data_sync_count, _fail_sync) = RecordingSyncFileOps::new();
                let blk_file = Anon::new_file_extended(
                    &current_task,
                    Box::new(ops),
                    OpenFlags::RDWR | sync_flag,
                    "[o_sync_blk]",
                    FsNodeInfo::new(
                        FileMode::IFBLK | FileMode::from_bits(0o666),
                        current_task.current_fscred(),
                    ),
                )
                .expect("new_file_extended");

                assert_eq!(
                    blk_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                    Ok(TEST_PAYLOAD.len())
                );
                assert_eq!(sync_count.load(Ordering::SeqCst), expected_sync);
                assert_eq!(data_sync_count.load(Ordering::SeqCst), expected_data_sync);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn write_o_sync_and_o_dsync_non_regular_and_tmpfs() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            register_pipe_fs(kernel.expando.get::<FsRegistry>().as_ref());
            mem_device_init(&kernel).expect("mem_device_init");

            // Pipes ignore O_SYNC / O_DSYNC rather than failing with EINVAL.
            let (_pipe_out, pipe_in) = new_pipe(&current_task).expect("new_pipe");
            pipe_in.update_file_flags(OpenFlags::SYNC, OpenFlags::SYNC);
            assert_eq!(
                pipe_in.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );
            pipe_in.update_file_flags(OpenFlags::DSYNC, OpenFlags::SYNC);
            assert_eq!(
                pipe_in.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                Ok(TEST_PAYLOAD.len())
            );

            // Char devices ignore O_SYNC / O_DSYNC rather than failing with EINVAL.
            let chr_node = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "null_sync_chr".into(),
                    FileMode::IFCHR | FileMode::from_bits(MODE_CHAR_DEVICE),
                    DeviceId::NULL,
                )
                .expect("create_node");
            for sync_flag in [OpenFlags::SYNC, OpenFlags::DSYNC] {
                let chr_file =
                    chr_node.open(&current_task, OpenFlags::RDWR | sync_flag).expect("open chr");
                assert_eq!(
                    chr_file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                    Ok(TEST_PAYLOAD.len())
                );
            }

            // Tmpfs regular files succeed with O_SYNC / O_DSYNC.
            let entry = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "tmpfs_sync".into(),
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry;
            for sync_flag in [OpenFlags::SYNC, OpenFlags::DSYNC] {
                let file = entry
                    .open_anonymous(&current_task, OpenFlags::RDWR | sync_flag)
                    .expect("open tmpfs");
                assert_eq!(
                    file.write(&current_task, &mut VecInputBuffer::new(TEST_PAYLOAD)),
                    Ok(TEST_PAYLOAD.len())
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seekless_write_and_write_at_do_not_hold_append_lock() {
        const _: () = assert!(TaskCredsLock::LOCK_ID < FileObjectOffset::LOCK_ID);
        const _: () = assert!(FileObjectOffset::LOCK_ID < FsNodeAppend::LOCK_ID);

        struct SeeklessLockCheckFile {
            lower_level_lock: LockDepMutex<(), TaskCredsLock>,
            last_offset: Arc<Mutex<Option<usize>>>,
        }

        impl FileOps for SeeklessLockCheckFile {
            fileops_impl_seekless!();
            fileops_impl_noop_sync!();

            fn read(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _offset: usize,
                _data: &mut dyn OutputBuffer,
            ) -> Result<usize, Errno> {
                Ok(0)
            }

            fn write(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                offset: usize,
                data: &mut dyn InputBuffer,
            ) -> Result<usize, Errno> {
                // `TaskCredsLock` is ordered strictly before `FileObjectOffset` (and transitively
                // `FsNodeAppend`), so acquiring it panics under LockDep if either lock is held.
                let _guard = self.lower_level_lock.lock();
                *self.last_offset.lock() = Some(offset);
                Ok(data.drain())
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let last_offset = Arc::new(Mutex::new(None));
            let file = Anon::new_private_file(
                &current_task,
                Box::new(SeeklessLockCheckFile {
                    lower_level_lock: LockDepMutex::new(()),
                    last_offset: Arc::clone(&last_offset),
                }),
                OpenFlags::WRONLY,
                "[seekless-test]",
            );

            assert_eq!(file.seek(&current_task, SeekTarget::Set(0)), Ok(0));
            assert_eq!(file.write(&current_task, &mut VecInputBuffer::from(b"a".to_vec())), Ok(1));
            assert_eq!(*last_offset.lock(), Some(0));
            assert_eq!(
                file.write_at(&current_task, 7, &mut VecInputBuffer::from(b"b".to_vec())),
                Ok(1)
            );
            assert_eq!(*last_offset.lock(), Some(7));
            assert_eq!(
                file.write_at(
                    &current_task,
                    MAX_LFS_FILESIZE,
                    &mut VecInputBuffer::from(b"c".to_vec()),
                ),
                Err(errno!(EINVAL))
            );

            let append_last_offset = Arc::new(Mutex::new(None));
            let append_file = Anon::new_private_file(
                &current_task,
                Box::new(SeeklessLockCheckFile {
                    lower_level_lock: LockDepMutex::new(()),
                    last_offset: Arc::clone(&append_last_offset),
                }),
                OpenFlags::WRONLY | OpenFlags::APPEND,
                "[seekless-append-test]",
            );
            assert_eq!(
                append_file.write(&current_task, &mut VecInputBuffer::from(b"d".to_vec())),
                Ok(1)
            );
            assert_eq!(*append_last_offset.lock(), Some(0));
            assert_eq!(
                append_file.write_at(&current_task, 3, &mut VecInputBuffer::from(b"e".to_vec())),
                Ok(1)
            );
            assert_eq!(*append_last_offset.lock(), Some(3));
        })
        .await;
    }
}
