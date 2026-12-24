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
    AppendLockWriteGuard, DirentSink, EpollFileObject, EpollKey, FallocMode, FdTableId,
    FileMapping, FileSystemHandle, FileWriteGuardMode, FileWriteGuardRef, FsNodeAttrFlags,
    FsNodeHandle, FsString, FscryptFilenamesMode, FscryptPolicyFlags, MountWriteGuard,
    NamespaceNode, RecordLockCommand, RecordLockOwner,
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
    FSCRYPT_MODE_AES_256_CTS, FSCRYPT_MODE_AES_256_HCTR2, FSCRYPT_MODE_AES_256_XTS,
};
use smallvec::SmallVec;
use starnix_logging::{CATEGORY_STARNIX_MM, log_error, track_stub};
use starnix_sync::{
    AsyncCompleterLock, FileAsyncOwnerLock, FileEpollFilesLock, FileLeaseLock, FileObjectOffset,
    LockDepMutex,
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
    from_status_like_fdio, fscrypt_add_key_arg, fscrypt_identifier, fsxattr, off_t, pid_t, uapi,
};
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{AtomicU8, Ordering};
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

/// Cancels an in-flight asynchronous [`FileOps::async_read`] or [`FileOps::async_write`]
/// operation when invoked.
#[must_use = "dropping AsyncIoCanceler detaches rather than cancels the in-flight operation"]
pub struct AsyncIoCanceler(Box<dyn FnOnce() + Send + Sync + 'static>);

impl fmt::Debug for AsyncIoCanceler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncIoCanceler").finish_non_exhaustive()
    }
}

impl AsyncIoCanceler {
    pub fn new(cancel: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Box::new(cancel))
    }

    /// Requests cancellation of the in-flight async I/O operation.
    ///
    /// Cancellation is best-effort against a concurrent completion, and the cancel closure may
    /// synchronously disarm or drop the completer (invoking its callback with `ECANCELED`).
    /// Callers must not hold locks across `cancel()` that the completion callback also acquires,
    /// and should invoke it on a thread that flushes `DelayedReleaser`.
    pub fn cancel(self) {
        (self.0)();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum DeferredCancelPhase {
    Deferred = 0,
    Armed = 1,
    DroppedEarly = 2,
    Consumed = 3,
}

impl DeferredCancelPhase {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Deferred,
            1 => Self::Armed,
            2 => Self::DroppedEarly,
            3 => Self::Consumed,
            other => unreachable!("unexpected deferred completer state: {other}"),
        }
    }
}

struct AtomicDeferredCancelPhase(AtomicU8);

impl AtomicDeferredCancelPhase {
    fn new(phase: DeferredCancelPhase) -> Self {
        Self(AtomicU8::new(phase as u8))
    }

    fn load(&self, ordering: Ordering) -> DeferredCancelPhase {
        DeferredCancelPhase::from_u8(self.0.load(ordering))
    }

    fn store(&self, phase: DeferredCancelPhase, ordering: Ordering) {
        self.0.store(phase as u8, ordering);
    }

    fn compare_exchange(
        &self,
        current: DeferredCancelPhase,
        new: DeferredCancelPhase,
        success: Ordering,
        failure: Ordering,
    ) -> Result<DeferredCancelPhase, DeferredCancelPhase> {
        self.0
            .compare_exchange(current as u8, new as u8, success, failure)
            .map(DeferredCancelPhase::from_u8)
            .map_err(DeferredCancelPhase::from_u8)
    }
}

/// Coordinates deferred drop-cancellation between a submitting thread inside `FileOps::async_*`
/// and another thread that may complete, disarm, or drop the inner completer concurrently.
struct DeferredCancelState<C> {
    state: AtomicDeferredCancelPhase,
    parked: LockDepMutex<Option<C>, AsyncCompleterLock>,
}

impl<C> DeferredCancelState<C> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicDeferredCancelPhase::new(DeferredCancelPhase::Deferred),
            parked: LockDepMutex::new(None),
        })
    }

    fn mark_consumed(&self) {
        self.state.store(DeferredCancelPhase::Consumed, Ordering::Release);
    }

    fn on_drop(&self, callback: C, invoke_canceled: impl FnOnce(C)) {
        match self.state.load(Ordering::Acquire) {
            DeferredCancelPhase::Armed => {
                invoke_canceled(callback);
                return;
            }
            DeferredCancelPhase::Consumed => return,
            DeferredCancelPhase::Deferred => {}
            DeferredCancelPhase::DroppedEarly => {
                unreachable!("DeferredCancelState::on_drop called more than once");
            }
        }

        // Park the callback before announcing `DroppedEarly` so the submitting thread is
        // guaranteed to observe it if this CAS wins.
        *self.parked.lock() = Some(callback);
        match self.state.compare_exchange(
            DeferredCancelPhase::Deferred,
            DeferredCancelPhase::DroppedEarly,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(DeferredCancelPhase::Armed) => {
                let callback = self.parked.lock().take();
                if let Some(callback) = callback {
                    invoke_canceled(callback);
                }
            }
            Err(DeferredCancelPhase::Consumed) => {
                let callback = self.parked.lock().take();
                drop(callback);
            }
            Err(other @ (DeferredCancelPhase::Deferred | DeferredCancelPhase::DroppedEarly)) => {
                unreachable!("unexpected deferred completer state after on_drop CAS: {other:?}");
            }
        }
    }

    fn finish_submission(&self, accepted: bool, invoke_canceled: impl FnOnce(C)) {
        let target =
            if accepted { DeferredCancelPhase::Armed } else { DeferredCancelPhase::Consumed };
        match self.state.compare_exchange(
            DeferredCancelPhase::Deferred,
            target,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(DeferredCancelPhase::DroppedEarly) => {
                let callback = self.parked.lock().take();
                if accepted {
                    if let Some(callback) = callback {
                        invoke_canceled(callback);
                    }
                } else {
                    drop(callback);
                }
            }
            Err(DeferredCancelPhase::Consumed) => {}
            Err(other @ (DeferredCancelPhase::Deferred | DeferredCancelPhase::Armed)) => {
                unreachable!(
                    "unexpected deferred completer state after finish_submission CAS: {other:?}"
                );
            }
        }
    }
}

enum CompleterInner<C> {
    Immediate(C),
    Deferred { callback: C, state: Arc<DeferredCancelState<C>> },
}

impl<C> CompleterInner<C> {
    fn take_callback(self) -> C {
        match self {
            Self::Immediate(callback) => callback,
            Self::Deferred { callback, state } => {
                state.mark_consumed();
                callback
            }
        }
    }

    fn on_drop(self, invoke_canceled: impl FnOnce(C)) {
        match self {
            Self::Immediate(callback) => invoke_canceled(callback),
            Self::Deferred { callback, state } => state.on_drop(callback, invoke_canceled),
        }
    }
}

type AsyncReadCallback = Box<
    dyn FnOnce(Result<&mut dyn FnMut(&mut dyn OutputBuffer) -> Result<usize, Errno>, Errno>)
        + Send
        + Sync
        + 'static,
>;

/// Completes an asynchronous read operation submitted via [`FileOps::async_read`].
///
/// [`Self::complete_with`] streams slices directly into the caller's destination [`OutputBuffer`]
/// without allocating an intermediate heap bounce buffer. If an accepted completer is dropped
/// without calling [`Self::complete_with`], [`Self::fail`], or [`Self::disarm`], [`Drop`]
/// automatically fails the operation with `ECANCELED`.
///
/// Implementers must not hold internal `FileOps` or `LockDepMutex` locks across
/// [`Self::complete_with`], [`Self::fail`], [`Self::disarm`], or [`Drop`]: [`Self::complete_with`]
/// writes to `OutputBuffer` (which may fault user memory and acquire `MemoryManager` locks),
/// completion callbacks synchronously acquire VFS/inotify and caller locks, [`Self::disarm`] drops
/// the caller's callback immediately (which may run caller destructors or drop a captured
/// `FileHandle`), and an undisarmed [`Drop`] may acquire `Terminal(AsyncCompleterLock)` even
/// before submission returns. Callers may also retain a strong `FileHandle` inside the callback,
/// so accepted completers must always complete or drop independently of [`FileOps::close`] to
/// avoid `FileObject` <-> `AsyncReadCompleter` reference cycles, and all completion, disarm, or
/// drop paths must run on a thread that flushes `DelayedReleaser`.
pub struct AsyncReadCompleter {
    inner: Option<CompleterInner<AsyncReadCallback>>,
}

impl fmt::Debug for AsyncReadCompleter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncReadCompleter").finish_non_exhaustive()
    }
}

impl AsyncReadCompleter {
    pub fn new(
        completer: impl FnOnce(
            Result<&mut dyn FnMut(&mut dyn OutputBuffer) -> Result<usize, Errno>, Errno>,
        ) + Send
        + Sync
        + 'static,
    ) -> Self {
        Self { inner: Some(CompleterInner::Immediate(Box::new(completer))) }
    }

    fn new_deferred(
        completer: impl FnOnce(
            Result<&mut dyn FnMut(&mut dyn OutputBuffer) -> Result<usize, Errno>, Errno>,
        ) + Send
        + Sync
        + 'static,
    ) -> (Arc<DeferredCancelState<AsyncReadCallback>>, Self) {
        let state = DeferredCancelState::new();
        (
            Arc::clone(&state),
            Self { inner: Some(CompleterInner::Deferred { callback: Box::new(completer), state }) },
        )
    }

    fn take_callback(&mut self) -> Option<AsyncReadCallback> {
        self.inner.take().map(CompleterInner::take_callback)
    }

    pub fn complete_with(
        mut self,
        writer: impl FnOnce(&mut dyn OutputBuffer) -> Result<usize, Errno>,
    ) {
        if let Some(callback) = self.take_callback() {
            let mut writer = Some(writer);
            callback(Ok(&mut |out| (writer.take().expect("writer invoked once"))(out)));
        }
    }

    pub fn fail(mut self, err: Errno) {
        if let Some(callback) = self.take_callback() {
            callback(Err(err));
        }
    }

    /// Suppresses the automatic `ECANCELED` completion on [`Drop`], e.g. when the caller cancels
    /// an in-flight read via [`AsyncIoCanceler`].
    ///
    /// Drops the caller's callback immediately, so callers must not hold internal locks across
    /// this call and must invoke it on a thread that flushes `DelayedReleaser`.
    pub fn disarm(&mut self) {
        drop(self.take_callback());
    }
}

impl Drop for AsyncReadCompleter {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.on_drop(|cb| cb(Err(errno!(ECANCELED))));
        }
    }
}

type AsyncWriteCallback = Box<dyn FnOnce(Result<usize, Errno>) + Send + Sync + 'static>;

/// Completes an asynchronous write operation submitted via [`FileOps::async_write`].
///
/// [`Self::complete`] may be invoked synchronously during [`FileOps::async_write`] or
/// asynchronously from another thread once the underlying I/O finishes. If an accepted completer
/// is dropped without calling [`Self::complete`] or [`Self::disarm`], [`Drop`] automatically
/// resolves the operation with `ECANCELED`.
///
/// Implementers must not hold internal `FileOps` or `LockDepMutex` locks across [`Self::complete`],
/// [`Self::disarm`], or [`Drop`]: completion callbacks synchronously acquire VFS/inotify and
/// caller locks, [`Self::disarm`] drops the caller's callback immediately (which may run caller
/// destructors), and an undisarmed [`Drop`] may acquire `Terminal(AsyncCompleterLock)` even before
/// submission returns. Callers release their `FileHandle` on teardown (explicit teardown cancels
/// via [`AsyncIoCanceler::cancel`], while implicit teardown detaches by dropping
/// [`AsyncIoCanceler`] uninvoked), so [`FileOps::close`] may run while an accepted write is still
/// in flight. Implementations must settle pending completers from [`FileOps::close`] or
/// transport lifecycle in bounded time, keep their own internal references for any state that
/// must survive close, and invoke completion, disarm, or drop on a thread that flushes
/// `DelayedReleaser`.
pub struct AsyncWriteCompleter {
    inner: Option<CompleterInner<AsyncWriteCallback>>,
}

impl fmt::Debug for AsyncWriteCompleter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncWriteCompleter").finish_non_exhaustive()
    }
}

impl AsyncWriteCompleter {
    pub fn new(completer: impl FnOnce(Result<usize, Errno>) + Send + Sync + 'static) -> Self {
        Self { inner: Some(CompleterInner::Immediate(Box::new(completer))) }
    }

    fn new_deferred(
        completer: impl FnOnce(Result<usize, Errno>) + Send + Sync + 'static,
    ) -> (Arc<DeferredCancelState<AsyncWriteCallback>>, Self) {
        let state = DeferredCancelState::new();
        (
            Arc::clone(&state),
            Self { inner: Some(CompleterInner::Deferred { callback: Box::new(completer), state }) },
        )
    }

    fn take_callback(&mut self) -> Option<AsyncWriteCallback> {
        self.inner.take().map(CompleterInner::take_callback)
    }

    pub fn complete(mut self, result: Result<usize, Errno>) {
        if let Some(callback) = self.take_callback() {
            callback(result);
        }
    }

    /// Suppresses the automatic `ECANCELED` completion on [`Drop`], e.g. when the caller cancels
    /// an in-flight write via [`AsyncIoCanceler`].
    ///
    /// Drops the caller's callback immediately, so callers must not hold internal locks across
    /// this call and must invoke it on a thread that flushes `DelayedReleaser`.
    pub fn disarm(&mut self) {
        drop(self.take_callback());
    }
}

impl Drop for AsyncWriteCompleter {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.on_drop(|cb| cb(error!(ECANCELED)));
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
    ///
    /// Returning `false` has the side-effect of VFS not needing to hold the `FileObjectOffset` or
    /// `FsNodeAppend` locks during `write()`, reading the current file offset lock-free instead.
    fn writes_update_seek_offset(&self) -> bool {
        self.has_persistent_offsets()
    }

    /// Returns true if this `FileOps` implementation supports non-blocking asynchronous I/O via
    /// [`Self::async_read`] or [`Self::async_write`].
    ///
    /// Asynchronous I/O is only dispatched when [`Self::has_persistent_offsets`] also returns
    /// `false`; [`FileObject::supports_async_io`] checks both conditions. Returning `false` lets
    /// callers and [`FileObject::async_read`] / [`FileObject::async_write`] short-circuit in O(1)
    /// without running permission checks, clearing privilege bits, or allocating completer state.
    fn supports_async_io(&self) -> bool {
        false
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

    /// Submit an asynchronous read without blocking the calling thread.
    ///
    /// Returns `Ok(None)` when asynchronous reads are unsupported for this file, allowing the
    /// caller to fall back to synchronous [`Self::read`]. When `Ok(Some(canceler))` is returned,
    /// `completer` will be invoked once the read finishes (or if dropped without
    /// [`AsyncReadCompleter::disarm`]).
    ///
    /// Implementers must:
    /// - Return `true` from [`Self::supports_async_io`] and `false` from
    ///   [`Self::has_persistent_offsets`] so [`FileObject::async_read`] dispatches here.
    /// - Avoid holding internal `FileOps` or `LockDepMutex` locks across
    ///   [`AsyncReadCompleter::complete_with`], [`AsyncReadCompleter::fail`],
    ///   [`AsyncReadCompleter::disarm`], or any [`Drop`]: completion writes into `OutputBuffer`
    ///   (potentially acquiring `MemoryManager` locks) and synchronously acquires VFS/inotify and
    ///   caller locks, `disarm()` drops the caller's callback immediately (which may drop a
    ///   captured `FileHandle` or run caller destructors), and an undisarmed `Drop` acquires
    ///   `Terminal(AsyncCompleterLock)` even before `async_read` returns.
    /// - Ensure accepted completers always complete or drop independently of [`Self::close`]:
    ///   callers may retain a strong `FileHandle` inside `AsyncReadCompleter`, so waiting for
    ///   [`Self::close`] to drop a completer would create a reference cycle.
    /// - Invoke, disarm, or drop completers on a thread that flushes the thread-local
    ///   `DelayedReleaser` (such as a Starnix task thread or a future spawned via
    ///   `KernelThreads::spawn_future` / `DynamicThreadSpawner`), as completion or disarm may drop
    ///   the final `FileHandle` for the operation.
    /// - Call [`AsyncReadCompleter::disarm`] before dropping `completer` when returning `Ok(None)`
    ///   or `Err(_)` so direct callers do not observe a spurious `ECANCELED`.
    fn async_read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _max_len: usize,
        mut completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        completer.disarm();
        Ok(None)
    }

    /// Submit an asynchronous write without blocking the calling thread.
    ///
    /// Returns `Ok(None)` when asynchronous writes are unsupported for this file, allowing the
    /// caller to fall back to synchronous [`Self::write`]. When `Ok(Some(canceler))` is returned,
    /// `completer` will be invoked once the write finishes (or if dropped without
    /// [`AsyncWriteCompleter::disarm`]).
    ///
    /// Implementers must:
    /// - Return `true` from [`Self::supports_async_io`] and `false` from
    ///   [`Self::has_persistent_offsets`] so [`FileObject::async_write`] dispatches here.
    /// - Leave `data` unconsumed when returning `Ok(None)` so callers can fall back to synchronous
    ///   [`FileObject::write`] with the same `InputBuffer`.
    /// - Avoid holding internal `FileOps` or `LockDepMutex` locks across
    ///   [`AsyncWriteCompleter::complete`], [`AsyncWriteCompleter::disarm`], or any [`Drop`]:
    ///   completion callbacks synchronously acquire VFS/inotify and caller locks, `disarm()` drops
    ///   the caller's callback immediately (which may drop a captured `FileHandle` or run caller
    ///   destructors), and an undisarmed `Drop` acquires `Terminal(AsyncCompleterLock)` even
    ///   before `async_write` returns.
    /// - Release or settle accepted completers from [`Self::close`] or transport lifecycle in
    ///   bounded time: callers release their `FileHandle` on teardown (explicit teardown cancels
    ///   via [`AsyncIoCanceler::cancel`], while implicit teardown detaches by dropping
    ///   [`AsyncIoCanceler`] uninvoked), so [`Self::close`] may run while an accepted write is
    ///   still draining. Backends that allow accepted writes to outlive [`Self::close`] must
    ///   retain their own internal references rather than relying on the caller's `FileHandle`.
    /// - Invoke, disarm, or drop completers on a thread that flushes the thread-local
    ///   `DelayedReleaser` (such as a Starnix task thread or a future spawned via
    ///   `KernelThreads::spawn_future` / `DynamicThreadSpawner`).
    /// - Call [`AsyncWriteCompleter::disarm`] before dropping `completer` when returning
    ///   `Ok(None)` or `Err(_)` so direct callers do not observe a spurious `ECANCELED`.
    fn async_write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
        mut completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        completer.disarm();
        Ok(None)
    }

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

    /// Returns a memory object representing this file. The returned handle must hold the rights
    /// required by `prot` and should not grant `zx::Rights::READ` on non-readable files
    /// (`!file.can_read()`), `zx::Rights::WRITE | zx::Rights::RESIZE`, or `zx::Rights::EXECUTE`
    /// unless requested in `prot` (non-anonymous file mappings preserve `Access::EXEC` once their
    /// handle carries `zx::Rights::EXECUTE`). Reading or writing the memory must read or write the
    /// file.
    /// If this is not possible given the requested protection, an error must be returned.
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
    /// Callers should use [`FileObject::supports_shared_mmap_write_upgrade`] so open flags and any
    /// [`Self::backing_file`] chain are checked iteratively. Implementations that override
    /// [`Self::backing_file`] only need to report their own readiness without recursing into the
    /// backing file.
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
    /// Callers should use [`FileObject::can_map_executable`] so `can_exec()` and any
    /// [`Self::backing_file`] chain are checked iteratively. Implementations that override
    /// [`Self::backing_file`] only need to report their own readiness without recursing into the
    /// backing file.
    ///
    /// This method is invoked while holding `MemoryManagerStateLock` (via `Mapping::max_access()`
    /// during `mprotect` and `/proc/[pid]/smaps`), so implementations must be non-blocking and
    /// must not acquire locks ordered before or unordered with `MemoryManagerStateLock`.
    ///
    /// Files whose `mmap()` maps memory that can't be executable, e.g. memory shared with Starnix,
    /// must return `false`, so that `PROT_EXEC` isn't implied when mapping them (e.g. by the
    /// `READ_IMPLIES_EXEC` personality) and `me` isn't reported in `/proc/[pid]/smaps`.
    fn can_map_executable(&self) -> bool {
        true
    }

    /// Returns the underlying backing file if this file directly passes through I/O and memory
    /// mappings to another [`FileObject`] (for example, FUSE passthrough).
    ///
    /// Used by `default_mmap`, [`FileObject::get_memory`], [`FileObject::can_map_executable`],
    /// [`FileObject::supports_shared_mmap_write_upgrade`], [`FileMapping`],
    /// [`CurrentTask::open_file_for_exec`], and `execve` loading (`loader::get_executable_memory`)
    /// to enforce file seals, open-flag / `noexec` checks, and [`FileWriteGuardMode`] accounting
    /// on the backing node alongside this file.
    ///
    /// This method is invoked while holding `MemoryManagerStateLock` (via `Mapping::max_access()`
    /// during `mprotect` and `/proc/[pid]/smaps`), so implementations must be non-blocking and
    /// must not acquire locks ordered before or unordered with `MemoryManagerStateLock`.
    ///
    /// Passthrough implementations whose `backing_file()` can return `None` after a weak handle
    /// expires should also override [`Self::can_map_executable`] to return `false` when unbacked.
    /// Unlike [`Self::supports_shared_mmap_write_upgrade`] (which defaults to `false`),
    /// [`Self::can_map_executable`] defaults to `true`, so leaving it at the default would allow
    /// [`FileObject::can_map_executable`] to return `true` once `backing_files()` becomes empty.
    fn backing_file(&self) -> Option<FileHandle> {
        None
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

    /// Returns whether this file supports monitoring with `epoll(7)`.
    ///
    /// Implementations returning `true` must ensure [`Self::wait_async`] always returns `Some(...)`
    /// (using [`WaitCanceler::new_noop`] for unmonitored masks or states). Implementations that
    /// override [`Self::wait_async`] only for internal `blocking_op` waits (such as
    /// `/proc/sys/net` directories) should keep returning `false`. Defaults to `false`.
    fn supports_epoll(&self) -> bool {
        false
    }

    /// Establish a one-shot, edge-triggered, asynchronous wait for the given FdEvents for the
    /// given file and task. Returns `None` if this file does not support blocking waits.
    ///
    /// Active events are not considered. This is similar to the semantics of the
    /// ZX_WAIT_ASYNC_EDGE flag on zx_wait_async. To avoid missing events, the caller must call
    /// query_events after calling this.
    ///
    /// If your file does not support blocking waits, leave this as the default implementation.
    /// Implementations that support `epoll(7)` must also override [`Self::supports_epoll`].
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

    /// Return a handle that allows access to this file descriptor through the zxio protocols.
    ///
    /// If `None` is returned, the file will act as if it were an fd to `/dev/null`.
    ///
    /// The default implementation serves the file via [`serve_file`] with rights derived directly
    /// from `file.flags()`. Exported directory file descriptors never receive write rights:
    /// readable directories receive read-only (`R_STAR_DIR`) rights, while non-readable
    /// directories (`O_PATH`, `O_WRONLY`, `O_ACCMODE`) receive neither read nor write rights.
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

    /// Extra information that is included in the `/proc/<pid>/fdinfo/<fd>` entry.
    ///
    /// The caller holds a [`FileHandle`] for the duration of the call, so
    /// `file.weak_handle().strong_count()` counts that reference in addition to the file's
    /// descriptors and mappings.
    fn extra_fdinfo(&self, _file: &FileObject, _current_task: &CurrentTask) -> Option<FsString> {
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

    fn supports_async_io(&self) -> bool {
        self.deref().supports_async_io()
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

    fn async_read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        max_len: usize,
        completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.deref().async_read(file, current_task, offset, max_len, completer)
    }

    fn async_write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
        completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.deref().async_write(file, current_task, offset, data, completer)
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

    fn backing_file(&self) -> Option<FileHandle> {
        self.deref().backing_file()
    }

    fn readdir(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        self.deref().readdir(file, current_task, sink)
    }

    fn supports_epoll(&self) -> bool {
        self.deref().supports_epoll()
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

    fn extra_fdinfo(&self, file: &FileObject, current_task: &CurrentTask) -> Option<FsString> {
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
        fn is_seekable(&$self) -> bool {
            $delegate.is_seekable()
        }

        fn has_persistent_offsets(&$self) -> bool {
            $delegate.has_persistent_offsets()
        }

        fn writes_update_seek_offset(&$self) -> bool {
            $delegate.writes_update_seek_offset()
        }

        fn supports_async_io(&$self) -> bool {
            $delegate.supports_async_io()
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

        fn async_read(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            max_len: usize,
            completer: $crate::vfs::AsyncReadCompleter,
        ) -> Result<Option<$crate::vfs::AsyncIoCanceler>, starnix_uapi::errors::Errno> {
            $delegate.async_read(file, current_task, offset, max_len, completer)
        }

        fn async_write(
            &$self,
            file: &FileObject,
            current_task: &$crate::task::CurrentTask,
            offset: usize,
            data: &mut dyn $crate::vfs::buffers::InputBuffer,
            completer: $crate::vfs::AsyncWriteCompleter,
        ) -> Result<Option<$crate::vfs::AsyncIoCanceler>, starnix_uapi::errors::Errno> {
            $delegate.async_write(file, current_task, offset, data, completer)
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
            // `FIGETBSZ` writes a 4-byte `int`. Convert `blksize` (`usize`) directly rather than
            // going through `stat()` so overflow returns `EINVAL` uniformly on all architectures
            // without repeating the `getattr` check.
            let blocksize: uapi::c_int = file
                .node()
                .fetch_and_refresh_info(current_task)?
                .blksize
                .try_into()
                .map_err(|_| errno!(EINVAL))?;
            current_task.write_object(UserRef::<uapi::c_int>::from(arg), &blocksize)?;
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
            let arg = UserRef::<u32>::from(arg);
            let flags: u32 = current_task.read_object(arg)?;
            // In Linux, FS_IOC_SETFLAGS operates on the mount and inode ownership rather than
            // requiring an FD opened for writing (directories can only be opened O_RDONLY) or
            // checking DAC write permissions on the file mode.
            let _mount_write_guard = file.name.mount.try_add_writer()?;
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
            let filenames_mode = match policy.filenames_encryption_mode as u32 {
                FSCRYPT_MODE_AES_256_CTS => FscryptFilenamesMode::Aes256Cts,
                FSCRYPT_MODE_AES_256_HCTR2
                    if flags.contains(FscryptPolicyFlags::IV_INO_LBLK_64) =>
                {
                    FscryptFilenamesMode::Aes256Hctr2
                }
                // Preserve the existing CTS fallback for non-IV_INO_LBLK_64 HCTR2 and unknown
                // modes (exercised by `set_encryption_policy_hctr2`) until wired up.
                _ => {
                    track_stub!(
                        TODO("https://fxbug.dev/375684057"),
                        "fscrypt encryption modes",
                        policy.filenames_encryption_mode
                    );
                    FscryptFilenamesMode::Aes256Cts
                }
            };

            let user_id = current_task.current_creds().uid;
            if user_id != file.node().info().uid {
                security::check_task_capable(current_task, CAP_FOWNER)
                    .map_err(|_| errno!(EACCES))?;
            }

            let _mount_write_guard = file.name.mount.try_add_writer()?;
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

            let new_policy = crate::vfs::FscryptNodePolicy {
                key_identifier: policy.master_key_identifier,
                flags,
                filenames_mode,
            };

            let attributes = file.node().fetch_and_refresh_info(current_task)?;
            if let Some(existing_policy) = &attributes.encryption_policy {
                if *existing_policy != new_policy {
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

            let policy = uapi::fscrypt_policy_v2 {
                version: FSCRYPT_POLICY_V2 as u8,
                contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS as u8,
                filenames_encryption_mode: node_policy.filenames_mode.as_uapi_mode(),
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

fn enforce_and_strip_memory_rights(
    memory: Arc<MemoryObject>,
    required_prot: ProtectionFlags,
    allowed_prot: ProtectionFlags,
    map_status: fn(zx::Status) -> Errno,
) -> Result<Arc<MemoryObject>, Errno> {
    let current_rights = memory.get_rights();
    let mut rights_to_remove = zx::Rights::empty();
    for (flag, required_right, strip_rights) in [
        (ProtectionFlags::READ, zx::Rights::READ, zx::Rights::READ),
        (ProtectionFlags::WRITE, zx::Rights::WRITE, zx::Rights::WRITE | zx::Rights::RESIZE),
        (ProtectionFlags::EXEC, zx::Rights::EXECUTE, zx::Rights::EXECUTE),
    ] {
        if required_prot.contains(flag) {
            if !allowed_prot.contains(flag) || !current_rights.contains(required_right) {
                return Err(if flag == ProtectionFlags::EXEC {
                    errno!(EPERM)
                } else {
                    map_status(zx::Status::ACCESS_DENIED)
                });
            }
        } else if !allowed_prot.contains(flag) {
            rights_to_remove |= strip_rights;
        }
    }
    if current_rights.intersects(rights_to_remove) {
        return Ok(Arc::new(
            memory.duplicate_handle(current_rights - rights_to_remove).map_err(map_status)?,
        ));
    }
    Ok(memory)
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

    // Keep strong references to any backing files (e.g. FUSE passthrough) for the duration of the
    // mmap so weak backing handles cannot expire between permission/seal checks and acquiring
    // `FileWriteGuardMode::WriteMapping` on their nodes.
    let backing_files = file.backing_files();
    for backing in &backing_files {
        backing.check_mmap_access(prot_flags, options)?;
    }

    // Write guard is necessary only for shared mappings when the file (and every backing file) is
    // opened for writing. Note that this doesn't depend on `prot_flags` since these can be changed
    // later with `mprotect()`.
    let can_write_shared = options.contains(MappingOptions::SHARED)
        && file.can_write()
        && backing_files.iter().all(|backing| backing.can_write());
    let mut file_write_guard = if can_write_shared {
        let mut seals =
            file.node().write_guard_state.lock().get_seals().unwrap_or(SealFlags::empty());
        for backing in &backing_files {
            seals |=
                backing.node().write_guard_state.lock().get_seals().unwrap_or(SealFlags::empty());
        }

        // `F_SEAL_WRITE` blocks any `MAP_SHARED` mapping on a writable file.
        // `F_SEAL_FUTURE_WRITE` allows `mmap(PROT_READ)`, but blocks `mprotect(PROT_WRITE)`.
        if seals.contains(SealFlags::WRITE) {
            return error!(EPERM);
        }
        if seals.contains(SealFlags::FUTURE_WRITE) {
            if prot_flags.contains(ProtectionFlags::WRITE) {
                return error!(EPERM);
            }
            None
        } else {
            Some(FileWriteGuardMode::WriteMapping)
        }
    } else {
        None
    };

    let allowed_read_exec = || {
        let mut allowed = ProtectionFlags::empty();
        if file.can_read() {
            allowed |= ProtectionFlags::READ;
        }
        if prot_flags.contains(ProtectionFlags::EXEC)
            && file.can_map_executable_with_backing_files(&backing_files)
        {
            allowed |= ProtectionFlags::EXEC;
        }
        allowed
    };

    let memory = if options.contains(MappingOptions::SHARED) {
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "GetSharedVmo");
        // Shared file mappings always require `READ` (both so `PROT_WRITE` / `PROT_EXEC` VMAR
        // flags and later `mprotect(PROT_READ)` upgrades work, and so wrappers honor backing
        // `O_WRONLY` checks consistently with `MAP_PRIVATE`).
        let required_prot = prot_flags | ProtectionFlags::READ;
        if file_write_guard.is_some()
            && !prot_flags.contains(ProtectionFlags::WRITE)
            && !(file.can_read()
                && file.ops().supports_shared_mmap_write_upgrade()
                && backing_files.iter().all(|b| b.ops().supports_shared_mmap_write_upgrade()))
        {
            // When write upgrades are not supported for a read-only `MAP_SHARED` mapping, clear
            // `file_write_guard` unconditionally so `WRITE | RESIZE` are stripped even if
            // `get_memory()` returns a handle that still carries `zx::Rights::WRITE`.
            file_write_guard = None;
        }
        let memory = if file_write_guard.is_some() && !prot_flags.contains(ProtectionFlags::WRITE) {
            match file.ops.get_memory(
                file,
                current_task,
                Some(min_memory_size),
                required_prot | ProtectionFlags::WRITE,
            ) {
                Ok(memory) => memory,
                // Falling back to `required_prot` without `WRITE` on `EACCES`, `EPERM`, or `EROFS`
                // allows `O_RDWR` wrappers (such as overlayfs or loop) over `F_SEAL_FUTURE_WRITE`
                // or otherwise read-only-at-`get_memory` backing files to map read-only, with
                // subsequent `mprotect(PROT_WRITE)` failing with `EACCES`. Direct and passthrough
                // `F_SEAL_WRITE` files are rejected above (and re-checked below on `EPERM` against
                // a concurrent `F_SEAL_WRITE`); other wrapped `F_SEAL_WRITE` files also fall back
                // to a non-upgradable read-only mapping here because `get_memory` does not
                // distinguish `F_SEAL_WRITE` from `F_SEAL_FUTURE_WRITE`. Other errors propagate
                // directly.
                Err(e) if matches!(e.code, EACCES | EPERM | EROFS) => {
                    if e.code == EPERM {
                        file.node().write_guard_state.lock().check_no_seal(SealFlags::WRITE)?;
                        for backing in &backing_files {
                            backing
                                .node()
                                .write_guard_state
                                .lock()
                                .check_no_seal(SealFlags::WRITE)?;
                        }
                    }
                    file_write_guard = None;
                    file.ops.get_memory(file, current_task, Some(min_memory_size), required_prot)?
                }
                Err(e) => return Err(e),
            }
        } else {
            file.ops.get_memory(file, current_task, Some(min_memory_size), required_prot)?
        };
        if file_write_guard.is_some()
            && !prot_flags.contains(ProtectionFlags::WRITE)
            && !memory.get_rights().contains(zx::Rights::WRITE)
        {
            // A read-only shared mapping whose handle lacks `zx::Rights::WRITE` cannot later
            // upgrade via `mprotect(PROT_WRITE)`, so do not hold a `WriteMapping` guard.
            file_write_guard = None;
        }
        // Verify requested `READ`/`WRITE`/`EXECUTE` rights upfront (before acquiring
        // `WriteMapping` or calling `mm.map_memory()`), strip `WRITE | RESIZE` when
        // `F_SEAL_FUTURE_WRITE`, a non-upgradable file, or a read-only fallback disallows future
        // `mprotect(PROT_WRITE)`, and strip `EXECUTE` unless `PROT_EXEC` was requested.
        let mut allowed_prot = allowed_read_exec();
        if file_write_guard.is_some() {
            allowed_prot |= ProtectionFlags::WRITE;
        }
        enforce_and_strip_memory_rights(
            memory,
            required_prot,
            allowed_prot,
            MemoryManager::get_errno_for_map_err,
        )?
    } else {
        // TODO(tbodt): Use PRIVATE_CLONE to have the filesystem server do the clone for us.
        let base_prot_flags = (prot_flags | ProtectionFlags::READ) - ProtectionFlags::WRITE;
        let memory =
            file.ops.get_memory(file, current_task, Some(min_memory_size), base_prot_flags)?;
        let memory = enforce_and_strip_memory_rights(
            memory,
            base_prot_flags,
            allowed_read_exec(),
            MemoryManager::get_errno_for_map_err,
        )?;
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
            memory
        } else {
            fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "GetPrivateWritableVmo");
            // `enforce_and_strip_memory_rights()` already stripped `zx::Rights::EXECUTE` when
            // `PROT_EXEC` was not requested, so `create_private_child()` only calls
            // `replace_as_executable()` for executable mappings.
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
        MappingName::File(FileMapping::new_with_backing_files(
            file.to_file_handle(),
            &backing_files,
            file_write_guard,
        )?),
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

/// `FileOps` adapter that delegates all operations (including `get_memory()` and `mmap()`, which
/// records `MappingName::File(self.0)`) directly to an underlying [`FileHandle`].
///
/// Callers creating a [`FileObject`] backed by `ProxyFileOps` must ensure the outer `FileObject`'s
/// open flags and mount flags (such as `O_RDONLY` or `MS_NOEXEC`) are not more restrictive than
/// those of the proxied `FileHandle`, because `ProxyFileOps` forwards operations directly to
/// `self.0` without re-applying outer `FileObject` restrictions.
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
    fn supports_async_io(&self) -> bool {
        self.0.ops().supports_async_io()
    }
    fn can_map_executable(&self) -> bool {
        self.0.can_map_executable()
    }
    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        self.0.supports_shared_mmap_write_upgrade()
    }
    fn flush(&self, _file: &FileObject, current_task: &CurrentTask) {
        self.0.ops().flush(&self.0, current_task);
    }
    fn supports_epoll(&self) -> bool {
        self.0.ops().supports_epoll()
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
    fn async_read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        max_len: usize,
        completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.0.ops().async_read(&self.0, current_task, offset, max_len, completer)
    }
    fn async_write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
        completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.0.ops().async_write(&self.0, current_task, offset, data, completer)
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
        self.0.get_memory(current_task, length, prot)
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
        self.0.mmap(current_task, addr, memory_offset, length, prot_flags, options)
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

    /// Writer reservation held for writable opens of non-special nodes, released after
    /// `FileOps::close` and `ops` drop.
    ///
    /// Drop-order invariant: MUST be declared before `name` so that `mount.writers`,
    /// `mount.fs.writers`, and the guard's `Arc<Mount>` are released before `name` releases its
    /// active client pin. Otherwise, a concurrent non-`MNT_DETACH` unmount could observe zero
    /// active clients and detach the mount while this file's writer count and `Arc<Mount>` are
    /// still held.
    _mount_write_guard: Option<MountWriteGuard>,

    /// The NamespaceNode associated with this FileObject.
    ///
    /// Represents the name the process used to open this file.
    pub name: NamespaceNode,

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
        !self.name.mount.flags().contains(MountFlags::NOEXEC)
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
        let mount_write_guard = if flags.can_write() && !name.entry.node.is_special() {
            name.mount.try_add_writer()?
        } else {
            None
        };
        Self::new_with_write_guard(current_task, ops, name, flags, None, mount_write_guard)
    }

    /// Creates a [`FileObject`] adopting an optional pre-acquired [`FileWriteGuardMode::WriteFile`]
    /// reservation (falling back to acquiring one if `flags.can_write()` and `write_guard` is
    /// `None`) and an optional pre-acquired [`MountWriteGuard`].
    pub(in crate::vfs) fn new_with_write_guard(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        name: NamespaceNode,
        flags: OpenFlags,
        write_guard: Option<FileWriteGuardRef<'_>>,
        mount_write_guard: Option<MountWriteGuard>,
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
                    name,
                    fs,
                    offset: RcuAtomic::new(0),
                    flags: AtomicOpenFlags::new(file_flags),
                    async_owner: Default::default(),
                    epoll_files: Default::default(),
                    lease: Default::default(),
                    _mysterious_node,
                    _mount_write_guard: mount_write_guard,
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
        if self.can_map_executable() {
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

    /// Returns whether this file (and the given pinned `backing_files` chain) can be mapped
    /// executable.
    fn can_map_executable_with_backing_files(&self, backing_files: &[FileHandle]) -> bool {
        self.can_exec()
            && self.ops().can_map_executable()
            && backing_files
                .iter()
                .all(|backing| backing.can_exec() && backing.ops().can_map_executable())
    }

    /// Returns whether this file (and any backing files it delegates to) can be mapped executable.
    pub fn can_map_executable(&self) -> bool {
        if !self.can_exec() {
            return false;
        }
        // Resolve and pin weak backing handles before checking `self.ops().can_map_executable()`
        // so a weak handle cannot expire between the `ops` predicate and walking `backing_files`.
        let backing_files = self.backing_files();
        self.can_map_executable_with_backing_files(&backing_files)
    }

    /// Returns whether a `MAP_SHARED` mapping of this file (and any backing files it delegates to)
    /// should speculatively request a writable memory handle so `mprotect(PROT_WRITE)` can later
    /// upgrade it.
    pub fn supports_shared_mmap_write_upgrade(&self) -> bool {
        let flags = self.flags();
        if !(flags.can_read() && flags.can_write()) {
            return false;
        }
        // Resolve and pin weak backing handles before checking
        // `self.ops().supports_shared_mmap_write_upgrade()` so a weak handle cannot expire between
        // the `ops` predicate and walking `backing_files`.
        let backing_files = self.backing_files();
        self.ops().supports_shared_mmap_write_upgrade()
            && backing_files.iter().all(|backing| {
                let backing_flags = backing.flags();
                backing_flags.can_read()
                    && backing_flags.can_write()
                    && backing.ops().supports_shared_mmap_write_upgrade()
            })
    }

    pub fn ops(&self) -> &dyn FileOps {
        self.ops.as_ref()
    }

    /// Collects the chain of backing files delegated to by this file (for example, FUSE
    /// passthrough), keeping strong references so weak backing handles stay alive for the
    /// duration of an operation.
    pub(crate) fn backing_files(&self) -> SmallVec<[FileHandle; 1]> {
        let mut backing_files = SmallVec::new();
        let mut next = self.ops().backing_file();
        while let Some(backing) = next {
            if std::ptr::eq(self, &**backing)
                || backing_files.iter().any(|existing: &FileHandle| Arc::ptr_eq(existing, &backing))
            {
                break;
            }
            next = backing.ops().backing_file();
            backing_files.push(backing);
        }
        backing_files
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

    pub fn supports_async_io(&self) -> bool {
        !self.ops().has_persistent_offsets() && self.ops().supports_async_io()
    }

    fn check_read_permissions(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        if !self.can_read() {
            return error!(EBADF);
        }
        security::file_permission(current_task, self, security::PermissionFlags::READ)?;
        Ok(())
    }

    fn notify_read_completed(&self, bytes_read: usize) {
        // TODO(steveaustin) - omit updating time_access to allow info to be immutable
        // and thus allow simultaneous reads.
        self.update_atime();
        if bytes_read > 0 {
            self.notify(InotifyMask::ACCESS);
        }
    }

    /// Common implementation for `read` and `read_at`.
    fn read_internal<R>(&self, current_task: &CurrentTask, read: R) -> Result<usize, Errno>
    where
        R: FnOnce() -> Result<usize, Errno>,
    {
        self.check_read_permissions(current_task)?;
        let bytes_read = read()?;
        self.notify_read_completed(bytes_read);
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

    fn check_write_permissions(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        if !self.can_write() {
            return error!(EBADF);
        }
        security::file_permission(current_task, self, security::PermissionFlags::WRITE)?;
        Ok(())
    }

    /// Common pre-write checks for `write`, `write_at`, and `splice_write`.
    fn prepare_write(&self, current_task: &CurrentTask, available: usize) -> Result<(), Errno> {
        self.check_write_permissions(current_task)?;
        if available > 0 {
            self.node().clear_privilege_bits(current_task)?;
        }
        Ok(())
    }

    fn notify_write_completed(&self, bytes_written: usize) {
        self.node().update_ctime_mtime_for_write();
        if bytes_written > 0 {
            self.notify(InotifyMask::MODIFY);
        }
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
    /// and `writes_update_seek_offset()` are both true. When `!writes_update_seek_offset()`, reads
    /// the current offset lock-free without holding `FileObjectOffset` or `FsNodeAppend`. After
    /// `append_lock` is released, if `bytes_written > 0`, passes `data` and `bytes_written` to
    /// `after_write` before syncing (when `sync` is true) and before committing the updated file
    /// offset. When `sync` is true and bytes were written, emits `InotifyMask::MODIFY` after
    /// releasing the offset lock.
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
            self.node().update_ctime_mtime_for_write();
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
        } else if !self.ops().writes_update_seek_offset() {
            // Writes do not update the seek offset, so read the current offset lock-free and avoid
            // holding `FileObjectOffset` or `FsNodeAppend` across `FileOps::write` (allowing
            // pseudo-files like `/proc/<pid>/attr/*` to acquire higher-level locks such as
            // `TaskCredsLock`).
            let offset = offset.unwrap_or_else(|| self.offset.read() as usize);
            let bytes_written = write_common(&mut data, offset)?;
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
            new_offset += bytes_written as off_t;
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

    fn validate_async_offset(&self, offset: Option<usize>, len: usize) -> Result<usize, Errno> {
        let effective_offset = offset.unwrap_or(0);
        checked_add_offset_and_length(effective_offset, len)?;
        Ok(effective_offset)
    }

    /// Submits a non-blocking asynchronous read to [`FileOps::async_read`].
    ///
    /// Returns `Ok(None)` when async I/O is unsupported for this file (disarming `completer`
    /// without invoking its callback). When `Ok(Some(canceler))` is returned, `completer`'s
    /// callback may have already run synchronously before this method returns (via inline
    /// completion or an early-drop race), so callers must not hold locks across submission that
    /// the callback also acquires.
    ///
    /// The `writer` closure passed to `completer` runs `notify_read_completed` (which acquires VFS
    /// and inotify locks) and panics if called more than once.
    pub fn async_read(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        max_len: usize,
        completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.async_read_inner(current_task, offset, max_len, completer, true)
    }

    /// Dispatches an asynchronous read after the caller has already verified
    /// `security::file_permission(..., READ)`.
    pub(super) fn async_read_checked(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        max_len: usize,
        completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.async_read_inner(current_task, offset, max_len, completer, false)
    }

    fn async_read_inner(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        max_len: usize,
        mut completer: AsyncReadCompleter,
        check_security: bool,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        if !self.supports_async_io() {
            completer.disarm();
            return Ok(None);
        }
        let check_res = (|| -> Result<usize, Errno> {
            if offset.is_some() && !self.ops().is_seekable() {
                return error!(ESPIPE);
            }
            if check_security {
                self.check_read_permissions(current_task)?;
            } else if !self.can_read() {
                return error!(EBADF);
            }
            self.validate_async_offset(offset, max_len)
        })();
        let effective_offset = match check_res {
            Ok(off) => off,
            Err(err) => {
                completer.disarm();
                return Err(err);
            }
        };

        let outer_callback = completer.take_callback();
        let weak_file = self.weak_handle().clone();
        let (deferred, inner_completer) = AsyncReadCompleter::new_deferred(move |res| {
            let Some(outer_callback) = outer_callback else {
                return;
            };
            match res {
                Ok(writer) => {
                    let mut wrapped = |out: &mut dyn OutputBuffer| {
                        let bytes_read = writer(out)?;
                        if let Some(file) = weak_file.upgrade() {
                            file.notify_read_completed(bytes_read);
                        }
                        Ok(bytes_read)
                    };
                    outer_callback(Ok(&mut wrapped));
                }
                Err(err) => outer_callback(Err(err)),
            }
        });
        let result =
            self.ops().async_read(self, current_task, effective_offset, max_len, inner_completer);
        deferred.finish_submission(matches!(result, Ok(Some(_))), |cb| cb(Err(errno!(ECANCELED))));
        result
    }

    /// Submits a non-blocking asynchronous write to [`FileOps::async_write`].
    ///
    /// Returns `Ok(None)` when async I/O is unsupported for this file (disarming `completer`
    /// without invoking its callback or consuming `data`). When `Ok(Some(canceler))` is returned,
    /// `completer`'s callback may have already run synchronously before this method returns (via
    /// inline completion or an early-drop race), so callers must not hold locks across submission
    /// that the callback also acquires.
    pub fn async_write(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: &mut dyn InputBuffer,
        completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.async_write_inner(current_task, offset, data, completer, true)
    }

    /// Dispatches an asynchronous write after the caller has already verified
    /// `security::file_permission(..., WRITE)`.
    pub(super) fn async_write_checked(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: &mut dyn InputBuffer,
        completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        self.async_write_inner(current_task, offset, data, completer, false)
    }

    fn async_write_inner(
        &self,
        current_task: &CurrentTask,
        offset: Option<usize>,
        data: &mut dyn InputBuffer,
        mut completer: AsyncWriteCompleter,
        check_security: bool,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        if !self.supports_async_io() {
            completer.disarm();
            return Ok(None);
        }
        let check_res = (|| -> Result<usize, Errno> {
            if offset.is_some() && !self.ops().is_seekable() {
                return error!(ESPIPE);
            }
            if check_security {
                self.check_write_permissions(current_task)?;
            } else if !self.can_write() {
                return error!(EBADF);
            }
            let effective_offset = self.validate_async_offset(offset, data.available())?;
            if data.available() > 0 {
                self.node().clear_privilege_bits(current_task)?;
            }
            Ok(effective_offset)
        })();
        let effective_offset = match check_res {
            Ok(off) => off,
            Err(err) => {
                completer.disarm();
                return Err(err);
            }
        };

        let outer_callback = completer.take_callback();
        let weak_file = self.weak_handle().clone();
        let (deferred, inner_completer) = AsyncWriteCompleter::new_deferred(move |result| {
            if let Ok(bytes_written) = result {
                if let Some(file) = weak_file.upgrade() {
                    file.notify_write_completed(bytes_written);
                }
            }
            if let Some(outer_callback) = outer_callback {
                outer_callback(result);
            }
        });
        let initial_bytes_read = data.bytes_read();
        let result =
            self.ops().async_write(self, current_task, effective_offset, data, inner_completer);
        deferred.finish_submission(matches!(result, Ok(Some(_))), |cb| cb(error!(ECANCELED)));
        if matches!(result, Ok(None)) {
            debug_assert_eq!(
                data.bytes_read(),
                initial_bytes_read,
                "FileOps::async_write must leave InputBuffer unconsumed when returning Ok(None)"
            );
        }
        result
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

    fn check_memory_prot(&self, prot: ProtectionFlags) -> Result<(), Errno> {
        if prot.contains(ProtectionFlags::READ) && !self.can_read() {
            return error!(EACCES);
        }
        if prot.contains(ProtectionFlags::WRITE) && !self.can_write() {
            return error!(EACCES);
        }
        if prot.contains(ProtectionFlags::EXEC) && !self.can_exec() {
            return error!(EPERM);
        }
        Ok(())
    }

    fn check_mmap_access(
        &self,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
    ) -> Result<(), Errno> {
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
        Ok(())
    }

    pub fn get_memory(
        &self,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.check_memory_prot(prot)?;
        // Keep `backing_files` in scope across `self.ops().get_memory()` so weak backing handles
        // stay pinned between these checks and the underlying operation.
        let backing_files = self.backing_files();
        for backing in &backing_files {
            backing.check_memory_prot(prot)?;
        }
        let memory = self.ops().get_memory(self, current_task, length, prot)?;
        // Retain `READ` when this file and its backing chain are readable so callers like
        // `file_server.rs` can create `PRIVATE_CLONE` children when `VmoFlags::READ` is omitted
        // (and `O_RDWR` `WRITE` calls avoid unnecessary handle duplication), while still stripping
        // `READ` when any file in the chain is `O_WRONLY`. Also disallow `EXEC` when any file in
        // the chain cannot be mapped executable (after `self.ops().get_memory()` so objects like
        // `BpfHandle`/`Binder`/`IoUring` preserve their `EINVAL`/`ENODEV` errors).
        let can_read = self.can_read() && backing_files.iter().all(|b| b.can_read());
        let mut allowed_prot = if can_read { prot | ProtectionFlags::READ } else { prot };
        if prot.contains(ProtectionFlags::EXEC)
            && !self.can_map_executable_with_backing_files(&backing_files)
        {
            allowed_prot.remove(ProtectionFlags::EXEC);
        }
        enforce_and_strip_memory_rights(memory, prot, allowed_prot, |status| {
            from_status_like_fdio!(status)
        })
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
        self.check_mmap_access(prot_flags, options)?;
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
    /// node (and any backing passthrough nodes) if any.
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

    /// Returns whether this file supports monitoring with `epoll(7)`.
    pub fn supports_epoll(&self) -> bool {
        self.ops().supports_epoll()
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
        self.ops().extra_fdinfo(self, current_task)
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
        AES256_KEY_SIZE, AsyncIoCanceler, AsyncReadCompleter, AsyncWriteCompleter, CloseFreeSafe,
        FSCRYPT_MAX_HW_WRAPPED_KEY_SIZE, FSCRYPT_MIN_KEY_SIZE, FileObject, FileOps,
        MAX_LFS_FILESIZE, ProxyFileOps, SeekTarget, default_mmap, default_vfs_ioctl,
        enforce_and_strip_memory_rights,
    };
    use crate::device::mem::{DevNull, mem_device_init, new_null_file};
    use crate::fs::tmpfs::TmpFs;
    use crate::mm::memory::MemoryObject;
    use crate::mm::syscalls::do_mmap;
    use crate::mm::{
        DesiredAddress, MappingOptions, MemoryAccessor, MemoryAccessorExt, MemoryManager,
        PAGE_SIZE, ProtectionFlags, VMEX_RESOURCE,
    };
    use crate::task::CurrentTask;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::task::loader::{ResolvedProgram, resolve_executable};
    use crate::testing::*;
    use crate::vfs::buffers::{InputBuffer, OutputBuffer, VecInputBuffer, VecOutputBuffer};
    use crate::vfs::fs_registry::FsRegistry;
    use crate::vfs::inotify_hook::{InotifyWatchers, NotifyHook};
    use crate::vfs::memory_regular::MemoryRegularFile;
    use crate::vfs::pipe::{new_pipe, register_pipe_fs};
    use crate::vfs::pseudo::simple_file::SimpleFileNode;
    use crate::vfs::{
        Anon, CacheMode, DirEntry, EpollFileObject, FdFlags, FdNumber, FileHandle, FileMapping,
        FileSystem, FileSystemOps, FileSystemOptions, FileWriteGuardMode, FsNodeHandle, FsNodeInfo,
        FsStr, Mount, MountInfo, NamespaceNode, OpenAccessCheck, TimestampPolicy, WdNumber,
        WeakFileHandle, XattrOp, new_memfd,
    };
    use fidl_fuchsia_hardware_inlineencryption::{
        DeviceMarker as InlineEncryptionDeviceMarker,
        DeviceRequest as InlineEncryptionDeviceRequest,
        DeviceSynchronousProxy as InlineEncryptionDeviceSynchronousProxy,
    };
    use fuchsia_runtime::UtcInstant;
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
    use starnix_uapi::arc_key::WeakKey;
    use starnix_uapi::auth::{CAP_FSETID, CAP_NET_RAW};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::errors::Errno;
    use starnix_uapi::file_mode::{FileMode, mode};
    use starnix_uapi::inotify_mask::InotifyMask;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::personality::PersonalityFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::vfs::ResolveFlags;
    use starnix_uapi::{
        FIGETBSZ, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE, errno,
        error, from_status_like_fdio, off_t, statfs, uapi,
    };
    use std::ffi::CString;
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

            let mount = file.name.mount.clone();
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
            let mount = file.name.mount.clone();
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

    struct LockCheckFile {
        persistent_offsets: bool,
        lower_level_lock: LockDepMutex<(), TaskCredsLock>,
        last_offset: Arc<Mutex<Option<usize>>>,
    }

    impl LockCheckFile {
        fn new(persistent_offsets: bool, last_offset: Arc<Mutex<Option<usize>>>) -> Self {
            const _: () = assert!(TaskCredsLock::LOCK_ID < FileObjectOffset::LOCK_ID);
            const _: () = assert!(FileObjectOffset::LOCK_ID < FsNodeAppend::LOCK_ID);
            Self { persistent_offsets, lower_level_lock: LockDepMutex::new(()), last_offset }
        }
    }

    impl FileOps for LockCheckFile {
        fileops_impl_noop_sync!();

        fn is_seekable(&self) -> bool {
            true
        }

        fn has_persistent_offsets(&self) -> bool {
            self.persistent_offsets
        }

        fn writes_update_seek_offset(&self) -> bool {
            false
        }

        fn seek(
            &self,
            file: &FileObject,
            current_task: &CurrentTask,
            current_offset: off_t,
            target: SeekTarget,
        ) -> Result<off_t, Errno> {
            if self.persistent_offsets {
                crate::vfs::default_seek(current_offset, target, || {
                    crate::vfs::default_eof_offset(file, current_task)
                })
            } else {
                Ok(0)
            }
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
            // `TaskCredsLock` is ordered strictly before `FileObjectOffset` (and transitively
            // `FsNodeAppend`), so acquiring it panics under LockDep if either lock is held.
            let _guard = self.lower_level_lock.lock();
            *self.last_offset.lock() = Some(offset);
            Ok(data.drain())
        }
    }

    #[::fuchsia::test]
    async fn test_seekless_write_and_write_at_do_not_hold_append_lock() {
        spawn_kernel_and_run(async |current_task| {
            let last_offset = Arc::new(Mutex::new(None));
            let file = Anon::new_private_file(
                &current_task,
                Box::new(LockCheckFile::new(false, Arc::clone(&last_offset))),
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
                Box::new(LockCheckFile::new(false, Arc::clone(&append_last_offset))),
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

    #[::fuchsia::test]
    async fn test_non_offset_updating_write_and_write_at_do_not_hold_offset_or_append_lock() {
        spawn_kernel_and_run(async |current_task| {
            let last_offset = Arc::new(Mutex::new(None));
            let file = Anon::new_private_file(
                &current_task,
                Box::new(LockCheckFile::new(true, Arc::clone(&last_offset))),
                OpenFlags::WRONLY,
                "[non-offset-updating-test]",
            );

            assert_eq!(file.write(&current_task, &mut VecInputBuffer::from(b"a".to_vec())), Ok(1));
            assert_eq!(*last_offset.lock(), Some(0));
            assert_eq!(file.seek(&current_task, SeekTarget::Cur(0)), Ok(0));

            assert_eq!(file.seek(&current_task, SeekTarget::Set(5)), Ok(5));
            assert_eq!(file.write(&current_task, &mut VecInputBuffer::from(b"b".to_vec())), Ok(1));
            assert_eq!(*last_offset.lock(), Some(5));
            assert_eq!(file.seek(&current_task, SeekTarget::Cur(0)), Ok(5));

            assert_eq!(
                file.write_at(&current_task, 9, &mut VecInputBuffer::from(b"c".to_vec())),
                Ok(1)
            );
            assert_eq!(*last_offset.lock(), Some(9));
            assert_eq!(file.seek(&current_task, SeekTarget::Cur(0)), Ok(5));

            let append_last_offset = Arc::new(Mutex::new(None));
            let append_file = Anon::new_private_file(
                &current_task,
                Box::new(LockCheckFile::new(true, Arc::clone(&append_last_offset))),
                OpenFlags::WRONLY | OpenFlags::APPEND,
                "[non-offset-updating-append-test]",
            );
            assert_eq!(append_file.seek(&current_task, SeekTarget::Set(4)), Ok(4));
            assert_eq!(
                append_file.write(&current_task, &mut VecInputBuffer::from(b"d".to_vec())),
                Ok(1)
            );
            assert_eq!(*append_last_offset.lock(), Some(4));
            assert_eq!(append_file.seek(&current_task, SeekTarget::Cur(0)), Ok(4));
            assert_eq!(
                append_file.write_at(&current_task, 2, &mut VecInputBuffer::from(b"e".to_vec())),
                Ok(1)
            );
            assert_eq!(*append_last_offset.lock(), Some(2));
        })
        .await;
    }

    /// Test `FileOps` whose `get_memory()` returns a fixed `MemoryObject` regardless of `prot`,
    /// exercising defensive rights and write-guard stripping in `default_mmap()`.
    struct OverPermissiveGetMemoryOps {
        memory: Arc<MemoryObject>,
        supports_write_upgrade: bool,
    }
    impl CloseFreeSafe for OverPermissiveGetMemoryOps {}
    impl FileOps for OverPermissiveGetMemoryOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn supports_shared_mmap_write_upgrade(&self) -> bool {
            self.supports_write_upgrade
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.memory))
        }
    }

    struct NonExecutableMemoryOps(Arc<MemoryObject>);
    impl CloseFreeSafe for NonExecutableMemoryOps {}
    impl FileOps for NonExecutableMemoryOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn can_map_executable(&self) -> bool {
            false
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            _prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            Ok(Arc::clone(&self.0))
        }
    }

    /// Test `FileOps` that grants `READ` / `WRITE` / `EXECUTE` rights only when requested in
    /// `prot`, with optional error and concurrent-seal injection on `WRITE` requests.
    struct StrictProtMemoryOps {
        memory: Arc<MemoryObject>,
        write_err: Option<Errno>,
        seal_on_write: Option<SealFlags>,
    }
    impl CloseFreeSafe for StrictProtMemoryOps {}
    impl FileOps for StrictProtMemoryOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn supports_shared_mmap_write_upgrade(&self) -> bool {
            true
        }

        fn get_memory(
            &self,
            file: &FileObject,
            _current_task: &CurrentTask,
            _length: Option<usize>,
            prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            if prot.contains(ProtectionFlags::WRITE) {
                if let Some(seal) = self.seal_on_write {
                    file.node().write_guard_state.lock().try_add_seal(seal).expect("try_add_seal");
                }
                if let Some(err) = &self.write_err {
                    return Err(err.clone());
                }
            }
            let mut rights = self.memory.get_rights();
            if !prot.contains(ProtectionFlags::READ) {
                rights.remove(zx::Rights::READ);
            }
            if !prot.contains(ProtectionFlags::WRITE) {
                rights.remove(zx::Rights::WRITE | zx::Rights::RESIZE);
            }
            if !prot.contains(ProtectionFlags::EXEC) {
                rights.remove(zx::Rights::EXECUTE);
            }
            Ok(Arc::new(self.memory.duplicate_handle(rights).expect("duplicate handle")))
        }
    }

    fn new_test_memfd(current_task: &CurrentTask, name: &str) -> FileHandle {
        let memfd = new_memfd(current_task, name.into(), SealFlags::empty(), OpenFlags::RDWR)
            .expect("new_memfd");
        memfd.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
        memfd
    }

    fn new_tmpfs_node_with_mount(
        current_task: &CurrentTask,
        name: &str,
        flags: MountpointFlags,
    ) -> (Arc<Mount>, NamespaceNode) {
        let fs = TmpFs::new_fs(current_task.kernel());
        let mount = Mount::new(fs.clone(), flags);
        let node = NamespaceNode::new(mount.clone(), fs.root().clone())
            .create_node(current_task, name.into(), mode!(IFREG, 0o600), DeviceId::NONE)
            .expect("create tmpfs node");
        (mount, node)
    }

    fn new_noexec_tmpfs_node(current_task: &CurrentTask, name: &str) -> NamespaceNode {
        new_tmpfs_node_with_mount(current_task, name, MountpointFlags::NOEXEC).1
    }

    fn reopen_memfd(current_task: &CurrentTask, name: &str, reopen_flags: OpenFlags) -> FileHandle {
        let reopened = {
            let rw = new_test_memfd(current_task, name);
            rw.name.open(current_task, reopen_flags).expect("reopen memfd")
        };
        current_task.trigger_delayed_releaser();
        reopened
    }

    fn new_test_memory_without_rights(rights_to_drop: zx::Rights) -> Arc<MemoryObject> {
        let mut vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, *PAGE_SIZE)
            .expect("create resizable VMO");
        if !rights_to_drop.contains(zx::Rights::EXECUTE) {
            vmo = vmo.replace_as_executable(&VMEX_RESOURCE).expect("make executable");
        }
        if !rights_to_drop.is_empty() {
            let rights = vmo.basic_info().expect("basic_info").rights - rights_to_drop;
            vmo = vmo.replace_handle(rights).expect("replace VMO rights");
        }
        Arc::new(MemoryObject::from(vmo))
    }

    fn wrap_file_ops(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        flags: OpenFlags,
        name: &'static str,
    ) -> FileHandle {
        MemoryRegularFile::new_private_file_with_ops(
            current_task,
            ops,
            *PAGE_SIZE as usize,
            flags,
            name,
        )
    }

    fn mmap_page(
        current_task: &CurrentTask,
        fd: FdNumber,
        prot: u32,
        flags: u32,
    ) -> Result<UserAddress, Errno> {
        do_mmap(current_task, UserAddress::default(), *PAGE_SIZE as usize, prot, flags, fd, 0)
    }

    fn protect_page(
        current_task: &CurrentTask,
        addr: UserAddress,
        prot: ProtectionFlags,
    ) -> Result<(), Errno> {
        current_task.mm().unwrap().protect(current_task, addr, *PAGE_SIZE as usize, prot)
    }

    fn unmap_page(current_task: &CurrentTask, addr: UserAddress) {
        current_task.mm().unwrap().unmap(addr, *PAGE_SIZE as usize).expect("unmap");
    }

    #[::fuchsia::test]
    async fn test_default_mmap_and_get_memory_strip_unused_rights_and_write_guard() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let rwx_memory = new_test_memory_without_rights(zx::Rights::empty());
            assert!(
                rwx_memory
                    .get_rights()
                    .contains(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let over_perm = FileObject::new(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: Arc::clone(&rwx_memory),
                    supports_write_upgrade: false,
                }),
                new_noexec_tmpfs_node(current_task, "over_perm"),
                OpenFlags::RDWR,
            )
            .expect("FileObject::new over_perm");
            over_perm.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let over_perm_fd =
                current_task.add_file(over_perm.clone(), FdFlags::empty()).expect("add_file");

            // `MAP_SHARED | PROT_READ` on a non-upgradable `MS_NOEXEC` file clears `WriteMapping`
            // and strips `WRITE | RESIZE | EXECUTE`.
            let shared_addr = mmap_page(current_task, over_perm_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED");
            let (shared_mem, _) =
                mm.get_mapping_memory(shared_addr, ProtectionFlags::READ).expect("shared memory");
            assert!(
                !shared_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_eq!(
                protect_page(
                    current_task,
                    shared_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE
                ),
                error!(EACCES)
            );
            assert_eq!(
                protect_page(
                    current_task,
                    shared_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC
                ),
                error!(EACCES)
            );
            assert_eq!(
                over_perm.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, shared_addr);

            // Lazy `MAP_PRIVATE | PROT_READ` strips `WRITE | RESIZE | EXECUTE`.
            let lazy_priv_addr = mmap_page(current_task, over_perm_fd, PROT_READ, MAP_PRIVATE)
                .expect("PROT_READ MAP_PRIVATE");
            let (lazy_priv_mem, _) = mm
                .get_mapping_memory(lazy_priv_addr, ProtectionFlags::READ)
                .expect("lazy private memory");
            assert!(
                !lazy_priv_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_eq!(
                protect_page(
                    current_task,
                    lazy_priv_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, lazy_priv_addr);

            // An upgradable `FileOps` whose `get_memory()` returns a handle lacking
            // `zx::Rights::WRITE` (even if it retains `RESIZE | EXECUTE`) clears `WriteMapping`
            // and strips `RESIZE | EXECUTE`.
            let ro_resize_exec_memory = new_test_memory_without_rights(zx::Rights::WRITE);
            assert!(!ro_resize_exec_memory.get_rights().contains(zx::Rights::WRITE));
            assert!(ro_resize_exec_memory.get_rights().contains(zx::Rights::RESIZE));
            let ro_handle_upgradable = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: ro_resize_exec_memory,
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDWR,
                "ro_handle_upgradable",
            );
            ro_handle_upgradable.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let ro_handle_upgradable_fd = current_task
                .add_file(ro_handle_upgradable.clone(), FdFlags::empty())
                .expect("add_file");
            let ro_upg_addr =
                mmap_page(current_task, ro_handle_upgradable_fd, PROT_READ, MAP_SHARED)
                    .expect("PROT_READ MAP_SHARED on RO-handle upgradable");
            let (ro_upg_mem, _) = mm
                .get_mapping_memory(ro_upg_addr, ProtectionFlags::READ)
                .expect("RO-handle upgradable memory");
            assert!(
                !ro_upg_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_eq!(
                protect_page(
                    current_task,
                    ro_upg_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(
                ro_handle_upgradable.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, ro_upg_addr);

            // `MAP_SHARED | PROT_READ` on an exec-capable upgradable file strips `EXECUTE` while
            // keeping `WRITE | RESIZE` and holding `WriteMapping`.
            let exec_upgradable = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: Arc::clone(&rwx_memory),
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDWR,
                "exec_upgradable",
            );
            exec_upgradable.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let exec_upgradable_fd =
                current_task.add_file(exec_upgradable.clone(), FdFlags::empty()).expect("add_file");
            let upg_addr = mmap_page(current_task, exec_upgradable_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED on exec-capable upgradable");
            let (upg_mem, _) = mm
                .get_mapping_memory(upg_addr, ProtectionFlags::READ)
                .expect("exec-capable upgradable memory");
            assert!(upg_mem.get_rights().contains(zx::Rights::WRITE | zx::Rights::RESIZE));
            assert!(!upg_mem.get_rights().contains(zx::Rights::EXECUTE));
            assert_eq!(
                exec_upgradable.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            unmap_page(current_task, upg_addr);
            assert_eq!(
                exec_upgradable.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            // Eager `MAP_PRIVATE | PROT_READ | PROT_WRITE` omits `EXECUTE` without calling
            // `replace_as_executable()` when `PROT_EXEC` is not requested, and preserves
            // `EXECUTE` when `PROT_EXEC` is requested.
            let exec_over_perm = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: rwx_memory,
                    supports_write_upgrade: false,
                }),
                OpenFlags::RDWR,
                "exec_over_perm",
            );
            let eager_rw_addr = exec_over_perm
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                )
                .expect("eager MAP_PRIVATE RW");
            let (eager_rw_mem, _) = mm
                .get_mapping_memory(eager_rw_addr, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("eager RW mapping memory");
            assert!(!eager_rw_mem.get_rights().contains(zx::Rights::EXECUTE));
            unmap_page(current_task, eager_rw_addr);

            let eager_rwx_addr = exec_over_perm
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                    MappingOptions::ANONYMOUS,
                )
                .expect("eager MAP_PRIVATE RWX");
            let (eager_rwx_mem, _) = mm
                .get_mapping_memory(
                    eager_rwx_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                )
                .expect("eager RWX mapping memory");
            assert!(eager_rwx_mem.get_rights().contains(zx::Rights::EXECUTE));
            unmap_page(current_task, eager_rwx_addr);

            // `FileObject::get_memory()` strips unrequested `WRITE | RESIZE` and `EXECUTE` while
            // preserving `READ` on readable files when `ProtectionFlags::READ` is omitted.
            let get_empty_mem = exec_over_perm
                .get_memory(current_task, None, ProtectionFlags::empty())
                .expect("get_memory empty");
            assert!(get_empty_mem.get_rights().contains(zx::Rights::READ));
            assert!(
                !get_empty_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let get_wo_mem = exec_over_perm
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("get_memory WRITE");
            assert!(
                get_wo_mem
                    .get_rights()
                    .contains(zx::Rights::READ | zx::Rights::WRITE | zx::Rights::RESIZE)
            );
            assert!(!get_wo_mem.get_rights().contains(zx::Rights::EXECUTE));
            let get_ro_mem = exec_over_perm
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ");
            assert!(
                !get_ro_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let get_rw_mem = exec_over_perm
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("get_memory READ|WRITE");
            assert!(get_rw_mem.get_rights().contains(zx::Rights::WRITE | zx::Rights::RESIZE));
            assert!(!get_rw_mem.get_rights().contains(zx::Rights::EXECUTE));
            let get_rx_mem = exec_over_perm
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory READ|EXEC");
            assert!(get_rx_mem.get_rights().contains(zx::Rights::EXECUTE));
            assert!(!get_rx_mem.get_rights().intersects(zx::Rights::WRITE | zx::Rights::RESIZE));
            let get_rwx_mem = exec_over_perm
                .get_memory(
                    current_task,
                    None,
                    ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                )
                .expect("get_memory READ|WRITE|EXEC");
            assert!(
                get_rwx_mem
                    .get_rights()
                    .contains(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_default_mmap_and_get_memory_enforce_required_rights() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;

            // Missing `zx::Rights::EXECUTE` fails `FileObject::get_memory(EXEC)` and
            // `default_mmap(PROT_EXEC)` upfront with `EPERM` across `MAP_SHARED` (without
            // acquiring `WriteMapping`), lazy `MAP_PRIVATE`, and eager `MAP_PRIVATE | ANONYMOUS`.
            let non_exec_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: new_test_memory_without_rights(zx::Rights::EXECUTE),
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDWR,
                "non_exec_file",
            );
            non_exec_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert_eq!(
                non_exec_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            let non_exec_ro = non_exec_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ on non-exec file");
            assert!(
                !non_exec_ro
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let non_exec_fd =
                current_task.add_file(non_exec_file.clone(), FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_exec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            assert_eq!(
                mmap_page(current_task, non_exec_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE),
                error!(EPERM)
            );
            assert_eq!(
                non_exec_file.mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                    MappingOptions::ANONYMOUS,
                ),
                error!(EPERM)
            );
            let non_exec_ro_addr = mmap_page(current_task, non_exec_fd, PROT_READ, MAP_SHARED)
                .expect("MAP_SHARED PROT_READ on non-exec handle");
            assert_eq!(
                protect_page(
                    current_task,
                    non_exec_ro_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, non_exec_ro_addr);
            assert_eq!(
                non_exec_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            // Stripping unrequested rights on a handle lacking `zx::Rights::DUPLICATE` returns
            // `EACCES` from `FileObject::get_memory()` (via `from_status_like_fdio!`) and `EPERM`
            // from `default_mmap()` (via `MemoryManager::get_errno_for_map_err`) instead of
            // panicking, while requests whose rights already match succeed without duplicating.
            let no_dup_memory =
                new_test_memory_without_rights(zx::Rights::EXECUTE | zx::Rights::DUPLICATE);
            assert!(no_dup_memory.get_rights().contains(zx::Rights::WRITE));
            assert!(!no_dup_memory.get_rights().contains(zx::Rights::DUPLICATE));
            let no_dup_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: no_dup_memory,
                    supports_write_upgrade: false,
                }),
                OpenFlags::RDWR,
                "no_dup_file",
            );
            no_dup_file
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("get_memory READ|WRITE without needing duplicate_handle");
            let no_dup_write = no_dup_file
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("get_memory WRITE on readable file without needing duplicate_handle");
            assert!(no_dup_write.get_rights().contains(zx::Rights::READ | zx::Rights::WRITE));
            assert_eq!(
                no_dup_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            let no_dup_fd = current_task.add_file(no_dup_file, FdFlags::empty()).expect("add_file");
            assert_eq!(mmap_page(current_task, no_dup_fd, PROT_READ, MAP_SHARED), error!(EPERM));
            assert_eq!(mmap_page(current_task, no_dup_fd, PROT_READ, MAP_PRIVATE), error!(EPERM));

            // Handles lacking `zx::Rights::WRITE` fail `FileObject::get_memory(WRITE)` with
            // `EACCES` and `default_mmap(MAP_SHARED | PROT_WRITE)` upfront with `EPERM` (without
            // leaking a `WriteMapping` guard), while `MAP_PRIVATE | PROT_WRITE` still succeeds
            // with `allowed_prot` omitting `ProtectionFlags::WRITE`.
            let no_write_memory = new_test_memory_without_rights(zx::Rights::WRITE);
            assert!(!no_write_memory.get_rights().contains(zx::Rights::WRITE));
            let no_write_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: no_write_memory,
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDWR,
                "no_write_file",
            );
            no_write_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert_eq!(
                no_write_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                    .unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                no_write_file.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            let no_write_ro = no_write_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ on no-write handle");
            assert!(
                !no_write_ro
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            let no_write_fd =
                current_task.add_file(no_write_file.clone(), FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, no_write_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EPERM)
            );
            let priv_rw_addr =
                mmap_page(current_task, no_write_fd, PROT_READ | PROT_WRITE, MAP_PRIVATE)
                    .expect("lazy MAP_PRIVATE RW on no-write handle");
            unmap_page(current_task, priv_rw_addr);
            let eager_no_write_addr = no_write_file
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                )
                .expect("eager MAP_PRIVATE RW on no-write handle");
            unmap_page(current_task, eager_no_write_addr);
            assert_eq!(
                no_write_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            // An `O_RDWR` `MemoryRegularFile` backed by a read-only handle (missing `WRITE` and
            // `DUPLICATE`) must return `EACCES` from `FileObject::get_memory(READ | WRITE)`,
            // distinct from `F_SEAL_WRITE` / `F_SEAL_FUTURE_WRITE` returning `EPERM`.
            let ro_vmo_memory = new_test_memory_without_rights(
                zx::Rights::WRITE
                    | zx::Rights::RESIZE
                    | zx::Rights::EXECUTE
                    | zx::Rights::DUPLICATE,
            );
            let ro_mem_file = MemoryRegularFile::new_private_file(
                current_task,
                ro_vmo_memory,
                OpenFlags::RDWR,
                "ro_mem",
            );
            ro_mem_file.node().write_guard_state.lock().enable_sealing(SealFlags::SHRINK);
            assert_eq!(
                ro_mem_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                    .unwrap_err(),
                errno!(EACCES)
            );
            let ro_mem_ro = ro_mem_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ on read-only MemoryRegularFile without DUPLICATE");
            assert!(ro_mem_ro.get_rights().contains(zx::Rights::READ));
            assert!(!ro_mem_ro.get_rights().intersects(zx::Rights::WRITE | zx::Rights::EXECUTE));
            for seal in [SealFlags::WRITE, SealFlags::FUTURE_WRITE] {
                let sealed_mem = new_test_memory_without_rights(zx::Rights::EXECUTE);
                let sealed_file = MemoryRegularFile::new_private_file(
                    current_task,
                    sealed_mem,
                    OpenFlags::RDWR,
                    "sealed_mem",
                );
                sealed_file
                    .node()
                    .write_guard_state
                    .lock()
                    .enable_sealing(SealFlags::SHRINK | seal);
                assert_eq!(
                    sealed_file
                        .get_memory(
                            current_task,
                            None,
                            ProtectionFlags::READ | ProtectionFlags::WRITE,
                        )
                        .unwrap_err(),
                    errno!(EPERM)
                );
            }

            // Requesting `READ`, `WRITE`, or `EXEC` when omitted from `allowed_prot` (including
            // direct `default_mmap()` calls on `O_RDONLY`, `O_WRONLY`, or `MS_NOEXEC` files) must
            // fail upfront (`EPERM` under `get_errno_for_map_err`, `EACCES` for `READ`/`WRITE` and
            // `EPERM` for `EXEC` under `from_status_like_fdio!`), and
            // `FileObject::get_memory(WRITE)` on an `O_WRONLY` file must strip `zx::Rights::READ`
            // even when `FileOps::get_memory()` returns a full handle.
            let rwx_memory = new_test_memory_without_rights(zx::Rights::empty());
            for (req, allowed) in [
                (ProtectionFlags::WRITE, ProtectionFlags::READ),
                (ProtectionFlags::READ | ProtectionFlags::WRITE, ProtectionFlags::READ),
                (ProtectionFlags::READ, ProtectionFlags::WRITE),
                (ProtectionFlags::EXEC, ProtectionFlags::READ),
            ] {
                assert_eq!(
                    enforce_and_strip_memory_rights(
                        Arc::clone(&rwx_memory),
                        req,
                        allowed,
                        MemoryManager::get_errno_for_map_err,
                    )
                    .unwrap_err(),
                    errno!(EPERM)
                );
            }
            for (req, allowed, expected) in [
                (ProtectionFlags::WRITE, ProtectionFlags::READ, errno!(EACCES)),
                (
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    ProtectionFlags::READ,
                    errno!(EACCES),
                ),
                (ProtectionFlags::READ, ProtectionFlags::WRITE, errno!(EACCES)),
                (ProtectionFlags::EXEC, ProtectionFlags::READ, errno!(EPERM)),
            ] {
                assert_eq!(
                    enforce_and_strip_memory_rights(
                        Arc::clone(&rwx_memory),
                        req,
                        allowed,
                        |status| from_status_like_fdio!(status),
                    )
                    .unwrap_err(),
                    expected
                );
            }
            let ro_direct_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: Arc::clone(&rwx_memory),
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDONLY,
                "ro_direct_file",
            );
            assert_eq!(
                default_mmap(
                    &ro_direct_file,
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::SHARED,
                ),
                error!(EPERM)
            );

            let wo_direct_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: Arc::clone(&rwx_memory),
                    supports_write_upgrade: false,
                }),
                OpenFlags::WRONLY,
                "wo_direct_file",
            );
            let wo_mem = wo_direct_file
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("O_WRONLY get_memory WRITE strips READ");
            assert!(wo_mem.get_rights().contains(zx::Rights::WRITE));
            assert!(!wo_mem.get_rights().intersects(zx::Rights::READ | zx::Rights::EXECUTE));
            for options in [MappingOptions::SHARED, MappingOptions::empty()] {
                assert_eq!(
                    default_mmap(
                        &wo_direct_file,
                        current_task,
                        DesiredAddress::Any,
                        0,
                        page_size,
                        ProtectionFlags::READ,
                        options,
                    ),
                    error!(EPERM)
                );
            }

            let noexec_direct_file = FileObject::new(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: Arc::clone(&rwx_memory),
                    supports_write_upgrade: false,
                }),
                new_noexec_tmpfs_node(current_task, "noexec_direct_file"),
                OpenFlags::RDONLY,
            )
            .expect("FileObject::new noexec_direct_file");
            for options in [MappingOptions::SHARED, MappingOptions::empty()] {
                assert_eq!(
                    default_mmap(
                        &noexec_direct_file,
                        current_task,
                        DesiredAddress::Any,
                        0,
                        page_size,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                        options,
                    ),
                    error!(EPERM)
                );
            }

            // A `FileOps` with `can_map_executable() == false` on an exec-capable mount holding an
            // executable VMO must reject `get_memory(EXEC)` and `mmap(PROT_EXEC)` (`MAP_SHARED`
            // and `MAP_PRIVATE`) with `EPERM` (without leaking `WriteMapping`), while allowing
            // `PROT_READ` with `EXECUTE` stripped and rejecting `mprotect(PROT_EXEC)` with
            // `EACCES`.
            let non_exec_ops_file = wrap_file_ops(
                current_task,
                Box::new(NonExecutableMemoryOps(rwx_memory)),
                OpenFlags::RDWR,
                "non_exec_ops_file",
            );
            non_exec_ops_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(non_exec_ops_file.can_exec());
            assert!(!non_exec_ops_file.can_map_executable());
            assert_eq!(
                non_exec_ops_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            let non_exec_ops_ro = non_exec_ops_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ on can_map_executable() == false");
            assert!(!non_exec_ops_ro.get_rights().contains(zx::Rights::EXECUTE));
            let non_exec_ops_fd = current_task
                .add_file(non_exec_ops_file.clone(), FdFlags::empty())
                .expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_exec_ops_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            assert_eq!(
                mmap_page(
                    current_task,
                    non_exec_ops_fd,
                    PROT_READ | PROT_WRITE | PROT_EXEC,
                    MAP_SHARED,
                ),
                error!(EPERM)
            );
            assert_eq!(
                mmap_page(current_task, non_exec_ops_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE),
                error!(EPERM)
            );
            let non_exec_ops_addr = mmap_page(current_task, non_exec_ops_fd, PROT_READ, MAP_SHARED)
                .expect("MAP_SHARED PROT_READ on can_map_executable() == false");
            assert_eq!(
                protect_page(
                    current_task,
                    non_exec_ops_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, non_exec_ops_addr);
            assert_eq!(
                non_exec_ops_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            // Handles lacking `zx::Rights::READ` fail `FileObject::get_memory(READ)` with `EACCES`
            // and `default_mmap()` (`MAP_SHARED` and `MAP_PRIVATE`, even when `PROT_READ` is
            // omitted) upfront with `EPERM` (without leaking a `WriteMapping` guard), while
            // write-only `get_memory(WRITE)` still succeeds.
            let no_read_memory = new_test_memory_without_rights(zx::Rights::READ);
            assert!(!no_read_memory.get_rights().contains(zx::Rights::READ));
            assert!(no_read_memory.get_rights().contains(zx::Rights::WRITE | zx::Rights::RESIZE));
            let no_read_file = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: no_read_memory,
                    supports_write_upgrade: true,
                }),
                OpenFlags::RDWR,
                "no_read_file",
            );
            no_read_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert_eq!(
                no_read_file.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                no_read_file
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                    .unwrap_err(),
                errno!(EACCES)
            );
            let no_read_wo = no_read_file
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("get_memory WRITE without READ");
            assert!(no_read_wo.get_rights().contains(zx::Rights::WRITE));
            assert!(!no_read_wo.get_rights().intersects(zx::Rights::READ | zx::Rights::EXECUTE));
            let no_read_fd =
                current_task.add_file(no_read_file.clone(), FdFlags::empty()).expect("add_file");
            for flags in [MAP_SHARED, MAP_PRIVATE] {
                for prot in [PROT_NONE, PROT_READ, PROT_WRITE, PROT_READ | PROT_WRITE] {
                    assert_eq!(
                        mmap_page(current_task, no_read_fd, prot, flags),
                        error!(EPERM),
                        "expected flags={flags:#x} prot={prot:#x} to reject missing READ"
                    );
                }
            }
            assert_eq!(
                no_read_file.mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                ),
                error!(EPERM)
            );
            assert_eq!(
                no_read_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_default_mmap_shared_write_upgrade_and_fallback() {
        spawn_kernel_and_run(async |current_task| {
            // A `FileOps` that grants `zx::Rights::READ` only when `ProtectionFlags::READ` is
            // requested (and `WRITE` / `EXECUTE` only when requested) must still succeed for
            // `MAP_SHARED | PROT_WRITE` (holding `WriteMapping`), retain `WriteMapping` +
            // `mprotect(PROT_WRITE)` upgradeability on `MAP_SHARED | PROT_NONE`, and succeed for
            // `O_RDONLY` `get_memory(EXEC)`, `MAP_SHARED | PROT_READ | PROT_EXEC` (plus
            // execute-only `PROT_EXEC` where supported), and `MAP_SHARED | PROT_NONE` ->
            // `mprotect(PROT_READ)`.
            let strict_memory = new_test_memory_without_rights(zx::Rights::empty());
            let strict_prot_file = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: Arc::clone(&strict_memory),
                    write_err: None,
                    seal_on_write: None,
                }),
                OpenFlags::RDWR,
                "strict_prot_file",
            );
            strict_prot_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let strict_prot_fd = current_task
                .add_file(strict_prot_file.clone(), FdFlags::empty())
                .expect("add_file");

            let strict_wo_addr = mmap_page(current_task, strict_prot_fd, PROT_WRITE, MAP_SHARED)
                .expect("MAP_SHARED PROT_WRITE on strict-prot FileOps");
            assert_eq!(
                strict_prot_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            unmap_page(current_task, strict_wo_addr);

            let strict_none_addr = mmap_page(current_task, strict_prot_fd, PROT_NONE, MAP_SHARED)
                .expect("MAP_SHARED PROT_NONE on strict-prot FileOps");
            assert_eq!(
                strict_prot_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            protect_page(current_task, strict_none_addr, ProtectionFlags::WRITE)
                .expect("mprotect(PROT_WRITE) upgrade from MAP_SHARED PROT_NONE");
            unmap_page(current_task, strict_none_addr);
            assert_eq!(
                strict_prot_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            let strict_ro_file = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: Arc::clone(&strict_memory),
                    write_err: None,
                    seal_on_write: None,
                }),
                OpenFlags::RDONLY,
                "strict_ro_file",
            );
            let strict_ro_exec_mem = strict_ro_file
                .get_memory(current_task, None, ProtectionFlags::EXEC)
                .expect("O_RDONLY get_memory(EXEC) on strict-prot FileOps");
            assert!(strict_ro_exec_mem.get_rights().contains(zx::Rights::EXECUTE));
            assert!(
                !strict_ro_exec_mem
                    .get_rights()
                    .intersects(zx::Rights::READ | zx::Rights::WRITE | zx::Rights::RESIZE)
            );
            let strict_ro_fd =
                current_task.add_file(strict_ro_file, FdFlags::empty()).expect("add_file");
            let strict_ro_rx_addr =
                mmap_page(current_task, strict_ro_fd, PROT_READ | PROT_EXEC, MAP_SHARED)
                    .expect("O_RDONLY MAP_SHARED PROT_READ | PROT_EXEC on strict-prot FileOps");
            unmap_page(current_task, strict_ro_rx_addr);
            // TODO(https://fxbug.dev/418975186): Re-enable execute-only `MAP_SHARED` `PROT_EXEC`
            // testing once Zircon either supports execute-only mappings on `riscv64` or stops
            // reporting `ZX_VM_FEATURE_CAN_MAP_XOM`. Currently `riscv64` reports
            // `ZX_VM_FEATURE_CAN_MAP_XOM` (so `ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED` omits
            // `ZX_VM_PERM_READ`), while Zircon VMAR/MMU layers still reject execute-only mappings
            // with `ZX_ERR_INVALID_ARGS` (`EINVAL`).
            #[cfg(not(target_arch = "riscv64"))]
            {
                let strict_ro_exec_addr =
                    mmap_page(current_task, strict_ro_fd, PROT_EXEC, MAP_SHARED)
                        .expect("O_RDONLY MAP_SHARED PROT_EXEC on strict-prot FileOps");
                unmap_page(current_task, strict_ro_exec_addr);
            }

            let strict_ro_none_addr = mmap_page(current_task, strict_ro_fd, PROT_NONE, MAP_SHARED)
                .expect("O_RDONLY MAP_SHARED PROT_NONE on strict-prot FileOps");
            protect_page(current_task, strict_ro_none_addr, ProtectionFlags::READ)
                .expect("O_RDONLY mprotect(PROT_READ) upgrade from MAP_SHARED PROT_NONE");
            assert_eq!(
                protect_page(
                    current_task,
                    strict_ro_none_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, strict_ro_none_addr);

            // Speculative write-upgrade fallback on `EACCES`/`EPERM`/`EROFS` must retry with
            // `required_prot` (including `ProtectionFlags::READ`) and clear `WriteMapping`.
            for (name, write_err) in [
                ("strict_write_eacces", errno!(EACCES)),
                ("strict_write_eperm", errno!(EPERM)),
                ("strict_write_erofs", errno!(EROFS)),
            ] {
                let fallback_file = wrap_file_ops(
                    current_task,
                    Box::new(StrictProtMemoryOps {
                        memory: Arc::clone(&strict_memory),
                        write_err: Some(write_err.clone()),
                        seal_on_write: None,
                    }),
                    OpenFlags::RDWR,
                    name,
                );
                fallback_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
                assert!(fallback_file.supports_shared_mmap_write_upgrade());
                let fallback_fd = current_task
                    .add_file(fallback_file.clone(), FdFlags::empty())
                    .expect("add_file");

                assert_eq!(
                    mmap_page(current_task, fallback_fd, PROT_WRITE, MAP_SHARED),
                    Err(write_err)
                );

                let addr = mmap_page(current_task, fallback_fd, PROT_NONE, MAP_SHARED)
                    .expect("MAP_SHARED PROT_NONE should fall back to required_prot");
                assert_eq!(
                    fallback_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                    Ok(())
                );
                protect_page(current_task, addr, ProtectionFlags::READ)
                    .expect("mprotect(PROT_READ) should succeed after write-upgrade fallback");
                let (mapped_mem, _) = current_task
                    .mm()
                    .unwrap()
                    .get_mapping_memory(addr, ProtectionFlags::READ)
                    .expect("mapped memory");
                let mapping_rights = mapped_mem.get_rights();
                assert!(mapping_rights.contains(zx::Rights::READ));
                assert!(
                    !mapping_rights
                        .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
                );
                assert_eq!(
                    protect_page(current_task, addr, ProtectionFlags::WRITE),
                    error!(EACCES)
                );
                assert_eq!(
                    protect_page(
                        current_task,
                        addr,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                    ),
                    error!(EACCES)
                );
                unmap_page(current_task, addr);
            }

            // A concurrent `F_SEAL_WRITE` applied before the speculative `get_memory(WRITE)`
            // returns `EPERM` must fail the `EPERM` fallback re-check instead of retrying
            // read-only, while a concurrent `F_SEAL_FUTURE_WRITE` still falls back read-only.
            let race_write_seal_file = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: Arc::clone(&strict_memory),
                    write_err: Some(errno!(EPERM)),
                    seal_on_write: Some(SealFlags::WRITE),
                }),
                OpenFlags::RDWR,
                "strict_race_seal_write",
            );
            race_write_seal_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let race_write_seal_fd =
                current_task.add_file(race_write_seal_file, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, race_write_seal_fd, PROT_NONE, MAP_SHARED),
                error!(EPERM)
            );

            let race_future_write_file = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: Arc::clone(&strict_memory),
                    write_err: Some(errno!(EPERM)),
                    seal_on_write: Some(SealFlags::FUTURE_WRITE),
                }),
                OpenFlags::RDWR,
                "strict_race_seal_future_write",
            );
            race_future_write_file
                .node()
                .write_guard_state
                .lock()
                .enable_sealing(SealFlags::empty());
            let race_future_write_fd = current_task
                .add_file(race_future_write_file.clone(), FdFlags::empty())
                .expect("add_file");
            let race_fw_addr = mmap_page(current_task, race_future_write_fd, PROT_NONE, MAP_SHARED)
                .expect("concurrent F_SEAL_FUTURE_WRITE should still fall back read-only");
            assert_eq!(
                race_future_write_file
                    .node()
                    .write_guard_state
                    .lock()
                    .try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            protect_page(current_task, race_fw_addr, ProtectionFlags::READ)
                .expect("mprotect(PROT_READ) after concurrent F_SEAL_FUTURE_WRITE fallback");
            assert_eq!(
                protect_page(current_task, race_fw_addr, ProtectionFlags::WRITE),
                error!(EACCES)
            );
            unmap_page(current_task, race_fw_addr);

            // Non-fallback errors (such as `EIO`) from speculative write-upgrade must propagate
            // directly without retrying with `required_prot` or leaking `WriteMapping`.
            let non_fallback_file = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: strict_memory,
                    write_err: Some(errno!(EIO)),
                    seal_on_write: None,
                }),
                OpenFlags::RDWR,
                "strict_write_eio",
            );
            non_fallback_file.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(non_fallback_file.supports_shared_mmap_write_upgrade());
            non_fallback_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("direct required_prot get_memory succeeds");
            let non_fallback_fd = current_task
                .add_file(non_fallback_file.clone(), FdFlags::empty())
                .expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_fallback_fd, PROT_NONE, MAP_SHARED),
                error!(EIO)
            );
            assert_eq!(
                mmap_page(current_task, non_fallback_fd, PROT_READ, MAP_SHARED),
                error!(EIO)
            );
            assert_eq!(
                non_fallback_file.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proxy_file_ops_delegates_capabilities_get_memory_and_mmap() {
        spawn_kernel_and_run(async |current_task| {
            let ro_file = reopen_memfd(current_task, "proxy_ro", OpenFlags::RDONLY);
            let wo_file = reopen_memfd(current_task, "proxy_wo", OpenFlags::WRONLY);
            let noexec_file = new_noexec_tmpfs_node(current_task, "proxy_noexec")
                .open(current_task, OpenFlags::RDWR)
                .expect("open noexec file");
            noexec_file.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            let rw_file = new_test_memfd(current_task, "proxy_rw");

            // Permissive `O_RDWR` `ProxyFileOps` over an `O_RDONLY` file honors read-only limits.
            let proxy_ro = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(ro_file)),
                OpenFlags::RDWR,
                "p_ro",
            );
            assert!(!proxy_ro.supports_shared_mmap_write_upgrade());
            assert_eq!(
                proxy_ro.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            let proxy_ro_fd = current_task.add_file(proxy_ro, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, proxy_ro_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );
            let ro_addr = mmap_page(current_task, proxy_ro_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED via ProxyFileOps");
            assert_eq!(
                protect_page(current_task, ro_addr, ProtectionFlags::READ | ProtectionFlags::WRITE),
                error!(EACCES)
            );
            unmap_page(current_task, ro_addr);

            // Permissive `O_RDWR` `ProxyFileOps` over an `O_WRONLY` file rejects reads/mmaps.
            assert!(!wo_file.supports_shared_mmap_write_upgrade());
            let proxy_wo = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(wo_file)),
                OpenFlags::RDWR,
                "p_wo",
            );
            assert!(!proxy_wo.supports_shared_mmap_write_upgrade());
            assert_eq!(
                proxy_wo.get_memory(current_task, None, ProtectionFlags::READ).unwrap_err(),
                errno!(EACCES)
            );
            let proxy_wo_fd = current_task.add_file(proxy_wo, FdFlags::empty()).expect("add_file");
            assert_eq!(mmap_page(current_task, proxy_wo_fd, PROT_READ, MAP_SHARED), error!(EACCES));

            // Permissive `O_RDWR` `ProxyFileOps` over an `MS_NOEXEC` file rejects `PROT_EXEC`,
            // `mprotect(PROT_READ | PROT_EXEC)`, and `READ_IMPLIES_EXEC`.
            let proxy_noexec = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(noexec_file)),
                OpenFlags::RDWR,
                "p_noexec",
            );
            assert!(!proxy_noexec.can_map_executable());
            assert_eq!(
                proxy_noexec
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            let proxy_noexec_fd =
                current_task.add_file(proxy_noexec, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, proxy_noexec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            let noexec_ro_addr = mmap_page(current_task, proxy_noexec_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED via noexec ProxyFileOps");
            assert_eq!(
                protect_page(
                    current_task,
                    noexec_ro_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, noexec_ro_addr);

            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            let noexec_rie_addr = mmap_page(current_task, proxy_noexec_fd, PROT_READ, MAP_SHARED)
                .expect("READ_IMPLIES_EXEC PROT_READ MAP_SHARED via noexec ProxyFileOps");
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);
            let mm = current_task.mm().unwrap();
            assert!(
                mm.get_mapping_memory(
                    noexec_rie_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                )
                .is_err()
            );
            let (noexec_rie_mem, _) = mm
                .get_mapping_memory(noexec_rie_addr, ProtectionFlags::READ)
                .expect("mapped memory");
            assert!(!noexec_rie_mem.get_rights().contains(zx::Rights::EXECUTE));
            assert_eq!(
                protect_page(
                    current_task,
                    noexec_rie_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, noexec_rie_addr);

            // `O_RDWR` `ProxyFileOps` over an `O_RDWR` executable file allows upgrades and exec.
            let proxy_rw = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(rw_file)),
                OpenFlags::RDWR,
                "p_rw",
            );
            assert!(proxy_rw.supports_shared_mmap_write_upgrade());
            assert!(proxy_rw.can_map_executable());
            proxy_rw
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("RW get_memory via ProxyFileOps");
            let proxy_rw_fd = current_task.add_file(proxy_rw, FdFlags::empty()).expect("add_file");
            let rw_addr = mmap_page(current_task, proxy_rw_fd, PROT_READ | PROT_WRITE, MAP_SHARED)
                .expect("RW MAP_SHARED via ProxyFileOps");
            unmap_page(current_task, rw_addr);
            let rw_upg_addr = mmap_page(current_task, proxy_rw_fd, PROT_READ, MAP_SHARED)
                .expect("RO MAP_SHARED via RW ProxyFileOps");
            protect_page(current_task, rw_upg_addr, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("mprotect(PROT_READ | PROT_WRITE) upgrade via ProxyFileOps");
            unmap_page(current_task, rw_upg_addr);
            let rw_exec_addr =
                mmap_page(current_task, proxy_rw_fd, PROT_READ | PROT_EXEC, MAP_SHARED)
                    .expect("RX MAP_SHARED via ProxyFileOps");
            unmap_page(current_task, rw_exec_addr);
        })
        .await;
    }

    struct PassthroughOps {
        backing: WeakFileHandle,
        supports_write_upgrade: bool,
    }
    impl PassthroughOps {
        fn new(backing: &FileHandle) -> Self {
            Self { backing: Arc::downgrade(backing), supports_write_upgrade: true }
        }

        fn without_write_upgrade(backing: &FileHandle) -> Self {
            Self { backing: Arc::downgrade(backing), supports_write_upgrade: false }
        }
    }
    impl CloseFreeSafe for PassthroughOps {}
    impl FileOps for PassthroughOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn backing_file(&self) -> Option<FileHandle> {
            self.backing.upgrade()
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            length: Option<usize>,
            prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            let backing = self.backing.upgrade().ok_or_else(|| errno!(ENODEV))?;
            backing.get_memory(current_task, length, prot)
        }

        fn can_map_executable(&self) -> bool {
            self.backing.strong_count() > 0
        }

        fn supports_shared_mmap_write_upgrade(&self) -> bool {
            self.supports_write_upgrade && self.backing.strong_count() > 0
        }
    }

    struct DirectOpsPassthroughOps {
        backing: WeakFileHandle,
        get_memory_called: Arc<AtomicBool>,
    }
    impl CloseFreeSafe for DirectOpsPassthroughOps {}
    impl FileOps for DirectOpsPassthroughOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn backing_file(&self) -> Option<FileHandle> {
            self.backing.upgrade()
        }

        fn get_memory(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            length: Option<usize>,
            prot: ProtectionFlags,
        ) -> Result<Arc<MemoryObject>, Errno> {
            self.get_memory_called.store(true, Ordering::Relaxed);
            let backing = self.backing.upgrade().ok_or_else(|| errno!(ENODEV))?;
            // Intentionally bypass `backing.get_memory()` to verify `FileObject::get_memory()`
            // enforces backing open flags and `can_exec()` before invoking `FileOps::get_memory`.
            backing.ops().get_memory(&backing, current_task, length, prot)
        }
    }

    fn wrap_passthrough(
        current_task: &CurrentTask,
        backing: &FileHandle,
        flags: OpenFlags,
        name: &'static str,
    ) -> FileHandle {
        wrap_file_ops(current_task, Box::new(PassthroughOps::new(backing)), flags, name)
    }

    fn new_noexec_tmpfs_file(
        current_task: &CurrentTask,
        name: &str,
        flags: OpenFlags,
    ) -> FileHandle {
        let node = new_noexec_tmpfs_node(current_task, name);
        if flags.can_write() {
            let file = node.open(current_task, flags).expect("open noexec file");
            file.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            return file;
        }
        let reopened = {
            let rw = node.open(current_task, OpenFlags::RDWR).expect("open noexec RW");
            rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            node.open(current_task, flags).expect("reopen noexec file")
        };
        current_task.trigger_delayed_releaser();
        reopened
    }

    #[::fuchsia::test]
    async fn test_passthrough_backing_seals() {
        spawn_kernel_and_run(async |current_task| {
            // `F_SEAL_WRITE` on backing memfd blocks both `PROT_READ | PROT_WRITE` and `PROT_READ`
            // `MAP_SHARED` through an `O_RDWR` wrapper, while allowing `MAP_PRIVATE` and allowing
            // `PROT_READ` `MAP_SHARED` through an `O_RDONLY` wrapper.
            let write_sealed = new_test_memfd(current_task, "pt_seal_w");
            write_sealed
                .node()
                .write_guard_state
                .lock()
                .try_add_seal(SealFlags::WRITE)
                .expect("add WRITE seal");

            let rw_fd = current_task
                .add_file(
                    wrap_passthrough(current_task, &write_sealed, OpenFlags::RDWR, "pt_rw"),
                    FdFlags::empty(),
                )
                .expect("add_file");
            assert_eq!(
                mmap_page(current_task, rw_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EPERM)
            );
            assert_eq!(mmap_page(current_task, rw_fd, PROT_READ, MAP_SHARED), error!(EPERM));
            let priv_addr = mmap_page(current_task, rw_fd, PROT_READ | PROT_WRITE, MAP_PRIVATE)
                .expect("MAP_PRIVATE allowed on F_SEAL_WRITE");
            unmap_page(current_task, priv_addr);

            let ro_fd = current_task
                .add_file(
                    wrap_passthrough(current_task, &write_sealed, OpenFlags::RDONLY, "pt_ro"),
                    FdFlags::empty(),
                )
                .expect("add_file");
            let ro_addr = mmap_page(current_task, ro_fd, PROT_READ, MAP_SHARED)
                .expect("O_RDONLY wrapper allows PROT_READ MAP_SHARED on F_SEAL_WRITE");
            assert_eq!(
                protect_page(current_task, ro_addr, ProtectionFlags::READ | ProtectionFlags::WRITE),
                error!(EACCES)
            );
            unmap_page(current_task, ro_addr);

            // `F_SEAL_FUTURE_WRITE` on backing memfd blocks `PROT_READ | PROT_WRITE | MAP_SHARED`
            // with `EPERM`, allows `PROT_READ | MAP_SHARED` without acquiring `WriteMapping`
            // (so `mprotect(PROT_WRITE)` fails with `EACCES` and `F_SEAL_WRITE` still succeeds),
            // and allows `MAP_PRIVATE | PROT_READ | PROT_WRITE`.
            let future_sealed = new_test_memfd(current_task, "pt_seal_fw");
            future_sealed
                .node()
                .write_guard_state
                .lock()
                .try_add_seal(SealFlags::FUTURE_WRITE)
                .expect("add FUTURE_WRITE seal");
            let fw_fd = current_task
                .add_file(
                    wrap_passthrough(current_task, &future_sealed, OpenFlags::RDWR, "pt_fw_rw"),
                    FdFlags::empty(),
                )
                .expect("add_file");
            assert_eq!(
                mmap_page(current_task, fw_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EPERM)
            );
            let fw_priv_addr = mmap_page(current_task, fw_fd, PROT_READ | PROT_WRITE, MAP_PRIVATE)
                .expect("MAP_PRIVATE allowed on F_SEAL_FUTURE_WRITE");
            unmap_page(current_task, fw_priv_addr);

            let fw_ro_addr = mmap_page(current_task, fw_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED allowed on F_SEAL_FUTURE_WRITE");
            assert_eq!(
                protect_page(
                    current_task,
                    fw_ro_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(
                future_sealed.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, fw_ro_addr);

            // A concurrent `F_SEAL_WRITE` applied to the backing node during the speculative
            // `get_memory(WRITE)` call must fail the `EPERM` fallback re-check instead of
            // retrying read-only, while a concurrent `F_SEAL_FUTURE_WRITE` on the backing node
            // falls back read-only without holding `WriteMapping` on either node.
            let race_mem = new_test_memory_without_rights(zx::Rights::empty());
            let race_write_backing = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: Arc::clone(&race_mem),
                    write_err: Some(errno!(EPERM)),
                    seal_on_write: Some(SealFlags::WRITE),
                }),
                OpenFlags::RDWR,
                "pt_race_seal_w_back",
            );
            race_write_backing.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let race_write_wrap = wrap_passthrough(
                current_task,
                &race_write_backing,
                OpenFlags::RDWR,
                "pt_race_seal_w_wrap",
            );
            race_write_wrap.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let race_write_fd =
                current_task.add_file(race_write_wrap.clone(), FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, race_write_fd, PROT_NONE, MAP_SHARED),
                error!(EPERM)
            );
            assert_eq!(
                race_write_wrap.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            let race_fw_backing = wrap_file_ops(
                current_task,
                Box::new(StrictProtMemoryOps {
                    memory: race_mem,
                    write_err: Some(errno!(EPERM)),
                    seal_on_write: Some(SealFlags::FUTURE_WRITE),
                }),
                OpenFlags::RDWR,
                "pt_race_seal_fw_back",
            );
            race_fw_backing.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let race_fw_wrap = wrap_passthrough(
                current_task,
                &race_fw_backing,
                OpenFlags::RDWR,
                "pt_race_seal_fw_wrap",
            );
            race_fw_wrap.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let race_fw_fd =
                current_task.add_file(race_fw_wrap.clone(), FdFlags::empty()).expect("add_file");
            let race_fw_addr = mmap_page(current_task, race_fw_fd, PROT_NONE, MAP_SHARED)
                .expect("concurrent backing F_SEAL_FUTURE_WRITE falls back read-only");
            assert_eq!(
                race_fw_backing.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                race_fw_wrap.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            protect_page(current_task, race_fw_addr, ProtectionFlags::READ)
                .expect("mprotect(PROT_READ) after concurrent backing F_SEAL_FUTURE_WRITE");
            assert_eq!(
                protect_page(current_task, race_fw_addr, ProtectionFlags::WRITE),
                error!(EACCES)
            );
            unmap_page(current_task, race_fw_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_passthrough_write_mapping_guard_lifecycle() {
        spawn_kernel_and_run(async |current_task| {
            // Active `MAP_SHARED` mapping through `O_RDWR` wrapper acquires `WriteMapping` on the
            // backing node (blocking `F_SEAL_WRITE` with `EBUSY`) and releases it on `munmap`,
            // even if the backing `FileHandle` is dropped while mapped.
            let unsealed = new_test_memfd(current_task, "pt_unsealed");
            let unsealed_node = unsealed.node().clone();
            let rw_unsealed_fd = current_task
                .add_file(
                    wrap_passthrough(current_task, &unsealed, OpenFlags::RDWR, "pt_unsealed_rw"),
                    FdFlags::empty(),
                )
                .expect("add_file");
            let mapped =
                mmap_page(current_task, rw_unsealed_fd, PROT_READ | PROT_WRITE, MAP_SHARED)
                    .expect("mmap unsealed");
            drop(unsealed);
            current_task.trigger_delayed_releaser();
            assert_eq!(
                unsealed_node.write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            unmap_page(current_task, mapped);
            assert_eq!(
                unsealed_node.write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            // Once the backing `WeakFileHandle` has expired, `default_mmap()` propagates `ENODEV`.
            assert_eq!(
                mmap_page(current_task, rw_unsealed_fd, PROT_READ, MAP_SHARED),
                error!(ENODEV)
            );

            // An upgradable `O_RDWR` passthrough over an unsealed `O_RDWR` backing memfd mapped
            // `PROT_READ | MAP_SHARED` speculatively acquires `WriteMapping` on both wrapper and
            // backing nodes, allows `mprotect(PROT_READ | PROT_WRITE)`, and releases both guards
            // on `munmap`.
            let upg_backing = new_test_memfd(current_task, "pt_upg_back");
            let upg_wrapper =
                wrap_passthrough(current_task, &upg_backing, OpenFlags::RDWR, "pt_upg_wrap");
            upg_wrapper.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(upg_wrapper.supports_shared_mmap_write_upgrade());
            let upg_fd =
                current_task.add_file(upg_wrapper.clone(), FdFlags::empty()).expect("add_file");
            let upg_addr = mmap_page(current_task, upg_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED on upgradable passthrough");
            assert_eq!(
                upg_wrapper.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            assert_eq!(
                upg_backing.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            protect_page(current_task, upg_addr, ProtectionFlags::READ | ProtectionFlags::WRITE)
                .expect("mprotect(PROT_READ | PROT_WRITE) on upgradable passthrough");
            unmap_page(current_task, upg_addr);
            assert_eq!(
                upg_wrapper.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                upg_backing.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );

            // An `O_RDWR` passthrough wrapper with `supports_shared_mmap_write_upgrade() == false`
            // mapped `PROT_READ | MAP_SHARED` clears `file_write_guard` on both wrapper and
            // backing nodes.
            let non_upg_backing = new_test_memfd(current_task, "pt_non_upg_back");
            let non_upg_wrapper = wrap_file_ops(
                current_task,
                Box::new(PassthroughOps::without_write_upgrade(&non_upg_backing)),
                OpenFlags::RDWR,
                "pt_non_upg_wrap",
            );
            non_upg_wrapper.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            let non_upg_fd =
                current_task.add_file(non_upg_wrapper.clone(), FdFlags::empty()).expect("add_file");
            let non_upg_addr = mmap_page(current_task, non_upg_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED on non-upgradable passthrough");
            assert_eq!(
                protect_page(
                    current_task,
                    non_upg_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(
                non_upg_backing.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                non_upg_wrapper.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, non_upg_addr);

            // An upgradable `O_RDWR` `PassthroughOps` over an `O_RDWR` backing file whose own
            // `FileOps::supports_shared_mmap_write_upgrade()` returns `false` (even with
            // `backing.can_write() == true`) reports `supports_shared_mmap_write_upgrade() ==
            // false`, clears `WriteMapping` on both nodes, and strips `WRITE | RESIZE | EXECUTE`.
            let non_upg_mem = new_test_memory_without_rights(zx::Rights::empty());
            let non_upg_rw_backing = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: non_upg_mem,
                    supports_write_upgrade: false,
                }),
                OpenFlags::RDWR,
                "pt_non_upg_rw_back",
            );
            non_upg_rw_backing.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(non_upg_rw_backing.can_write());
            assert!(!non_upg_rw_backing.ops().supports_shared_mmap_write_upgrade());

            let upg_over_non_upg = wrap_passthrough(
                current_task,
                &non_upg_rw_backing,
                OpenFlags::RDWR,
                "pt_upg_over_non_upg",
            );
            upg_over_non_upg.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(upg_over_non_upg.ops().supports_shared_mmap_write_upgrade());
            assert!(!upg_over_non_upg.supports_shared_mmap_write_upgrade());

            let upg_over_non_upg_fd = current_task
                .add_file(upg_over_non_upg.clone(), FdFlags::empty())
                .expect("add_file");
            let upg_over_non_upg_addr =
                mmap_page(current_task, upg_over_non_upg_fd, PROT_READ, MAP_SHARED)
                    .expect("PROT_READ MAP_SHARED over non-upgradable O_RDWR backing");
            let (mapped_mem, _) = current_task
                .mm()
                .unwrap()
                .get_mapping_memory(upg_over_non_upg_addr, ProtectionFlags::READ)
                .expect("mapped memory");
            assert!(
                !mapped_mem
                    .get_rights()
                    .intersects(zx::Rights::WRITE | zx::Rights::RESIZE | zx::Rights::EXECUTE)
            );
            assert_eq!(
                protect_page(
                    current_task,
                    upg_over_non_upg_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(
                non_upg_rw_backing.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            assert_eq!(
                upg_over_non_upg.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, upg_over_non_upg_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_passthrough_open_flag_mismatches() {
        spawn_kernel_and_run(async |current_task| {
            // `O_RDWR` wrapper over `O_RDONLY` backing rejects `PROT_WRITE | MAP_SHARED` with
            // `EACCES` and allows `PROT_READ | MAP_SHARED` without acquiring `WriteMapping`.
            let ro_backing = reopen_memfd(current_task, "pt_ro_back", OpenFlags::RDONLY);
            let rw_over_ro_wrapper =
                wrap_passthrough(current_task, &ro_backing, OpenFlags::RDWR, "pt_rw_over_ro");
            rw_over_ro_wrapper.node().write_guard_state.lock().enable_sealing(SealFlags::empty());
            assert!(!rw_over_ro_wrapper.supports_shared_mmap_write_upgrade());

            let rw_over_ro_fd = current_task
                .add_file(rw_over_ro_wrapper.clone(), FdFlags::empty())
                .expect("add_file");
            assert_eq!(
                mmap_page(current_task, rw_over_ro_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );
            let ro_shared_addr = mmap_page(current_task, rw_over_ro_fd, PROT_READ, MAP_SHARED)
                .expect("PROT_READ MAP_SHARED over O_RDONLY backing");
            assert_eq!(
                protect_page(
                    current_task,
                    ro_shared_addr,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(
                rw_over_ro_wrapper.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
            unmap_page(current_task, ro_shared_addr);
            let ro_priv_addr =
                mmap_page(current_task, rw_over_ro_fd, PROT_READ | PROT_WRITE, MAP_PRIVATE)
                    .expect("PROT_READ | PROT_WRITE MAP_PRIVATE over O_RDONLY backing");
            unmap_page(current_task, ro_priv_addr);

            // `O_RDWR` wrapper over `O_WRONLY` backing rejects every `mmap` mode with `EACCES`.
            let wronly_backing = reopen_memfd(current_task, "pt_wo_back", OpenFlags::WRONLY);
            assert!(!wronly_backing.supports_shared_mmap_write_upgrade());
            let rw_over_wronly_wrapper = wrap_passthrough(
                current_task,
                &wronly_backing,
                OpenFlags::RDWR,
                "pt_rw_over_wronly",
            );
            assert!(!rw_over_wronly_wrapper.supports_shared_mmap_write_upgrade());
            let rw_over_wo_mem = rw_over_wronly_wrapper
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("O_RDWR passthrough over O_WRONLY backing get_memory(WRITE)");
            assert!(rw_over_wo_mem.get_rights().contains(zx::Rights::WRITE));
            assert!(
                !rw_over_wo_mem.get_rights().intersects(zx::Rights::READ | zx::Rights::EXECUTE)
            );
            let rw_over_wronly_fd =
                current_task.add_file(rw_over_wronly_wrapper, FdFlags::empty()).expect("add_file");
            for (prot, flags) in [
                (PROT_NONE, MAP_SHARED),
                (PROT_READ, MAP_SHARED),
                (PROT_WRITE, MAP_SHARED),
                (PROT_READ | PROT_WRITE, MAP_SHARED),
                (PROT_READ, MAP_PRIVATE),
                (PROT_NONE, MAP_PRIVATE),
            ] {
                assert_eq!(
                    mmap_page(current_task, rw_over_wronly_fd, prot, flags),
                    error!(EACCES),
                    "O_WRONLY backing must reject mmap(prot={prot:#x}, flags={flags:#x})"
                );
            }

            // `ProxyFileOps` wrapping a passthrough wrapper honors backing-chain constraints.
            let proxy_over_rw_ro = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(rw_over_ro_wrapper)),
                OpenFlags::RDWR,
                "proxy_rw_over_ro",
            );
            assert!(!proxy_over_rw_ro.supports_shared_mmap_write_upgrade());
            assert_eq!(
                proxy_over_rw_ro
                    .get_memory(current_task, None, ProtectionFlags::WRITE)
                    .unwrap_err(),
                errno!(EACCES)
            );
            let proxy_fd =
                current_task.add_file(proxy_over_rw_ro, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, proxy_fd, PROT_READ | PROT_WRITE, MAP_SHARED),
                error!(EACCES)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_passthrough_noexec_mount_and_expired_backing() {
        spawn_kernel_and_run(async |current_task| {
            // `MS_NOEXEC` on a backing file blocks `PROT_EXEC` mmap, `mprotect(PROT_EXEC)`,
            // `can_map_executable()`, and `ProxyFileOps` delegation.
            let noexec_mount_file =
                new_noexec_tmpfs_file(current_task, "pt_noexec_mnt", OpenFlags::RDWR);
            let noexec_mount_wrapper = wrap_passthrough(
                current_task,
                &noexec_mount_file,
                OpenFlags::RDWR,
                "pt_noexec_mnt_wrap",
            );
            let proxy_noexec = wrap_file_ops(
                current_task,
                Box::new(ProxyFileOps(noexec_mount_wrapper.clone())),
                OpenFlags::RDWR,
                "proxy_noexec",
            );
            assert!(!proxy_noexec.can_map_executable());
            assert_eq!(
                proxy_noexec
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            let proxy_noexec_fd =
                current_task.add_file(proxy_noexec, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, proxy_noexec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );

            assert!(!noexec_mount_wrapper.can_map_executable());
            let noexec_fd =
                current_task.add_file(noexec_mount_wrapper, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, noexec_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            let addr = mmap_page(current_task, noexec_fd, PROT_READ, MAP_SHARED)
                .expect("MS_NOEXEC PROT_READ mmap");
            assert_eq!(
                protect_page(current_task, addr, ProtectionFlags::READ | ProtectionFlags::EXEC),
                error!(EACCES)
            );
            unmap_page(current_task, addr);

            let exec_expiring = new_test_memfd(current_task, "pt_exec_exp");
            let exec_expiring_wrapper =
                wrap_passthrough(current_task, &exec_expiring, OpenFlags::RDWR, "pt_exec_exp_wrap");
            assert!(exec_expiring_wrapper.can_map_executable());
            let exec_expiring_fd =
                current_task.add_file(exec_expiring_wrapper, FdFlags::empty()).expect("add_file");

            // An executable `O_RDWR` `PassthroughOps` wrapping an `O_RDWR` backing file on an
            // exec-capable mount whose `FileOps::can_map_executable()` returns `false` reports
            // `can_map_executable() == false` and suppresses `READ_IMPLIES_EXEC`.
            let non_exec_vmo = new_test_memory_without_rights(zx::Rights::empty());
            let non_exec_ops_backing = wrap_file_ops(
                current_task,
                Box::new(NonExecutableMemoryOps(non_exec_vmo)),
                OpenFlags::RDWR,
                "pt_non_exec_ops_back",
            );
            assert!(non_exec_ops_backing.can_exec());
            assert!(!non_exec_ops_backing.ops().can_map_executable());
            let non_exec_ops_wrapper = wrap_passthrough(
                current_task,
                &non_exec_ops_backing,
                OpenFlags::RDWR,
                "pt_non_exec_ops_wrap",
            );
            assert!(non_exec_ops_wrapper.ops().can_map_executable());
            assert!(!non_exec_ops_wrapper.can_map_executable());
            assert_eq!(
                non_exec_ops_wrapper
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            let non_exec_ops_fd =
                current_task.add_file(non_exec_ops_wrapper, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_exec_ops_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );

            // `READ_IMPLIES_EXEC` must NOT imply `PROT_EXEC` on passthrough files backed by
            // `MS_NOEXEC` files or non-executable `FileOps` (via `do_mmap`'s
            // `file.can_map_executable()` check), while still implying `PROT_EXEC` on an
            // executable passthrough control.
            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            let mm = current_task.mm().unwrap();
            for (label, fd, expect_exec) in [
                ("MS_NOEXEC", noexec_fd, false),
                ("non_exec_ops", non_exec_ops_fd, false),
                ("exec_control", exec_expiring_fd, true),
            ] {
                let rie_addr = mmap_page(current_task, fd, PROT_READ, MAP_SHARED)
                    .unwrap_or_else(|e| panic!("READ_IMPLIES_EXEC mmap on {label} failed: {e:?}"));
                if expect_exec {
                    let (mem, _) = mm
                        .get_mapping_memory(rie_addr, ProtectionFlags::READ | ProtectionFlags::EXEC)
                        .unwrap_or_else(|e| {
                            panic!("{label}: READ_IMPLIES_EXEC should imply PROT_EXEC: {e:?}")
                        });
                    assert!(
                        mem.get_rights().contains(zx::Rights::EXECUTE),
                        "{label}: expected EXECUTE right"
                    );
                } else {
                    assert_eq!(
                        mm.get_mapping_memory(
                            rie_addr,
                            ProtectionFlags::READ | ProtectionFlags::EXEC,
                        )
                        .unwrap_err(),
                        errno!(EACCES),
                        "{label}: READ_IMPLIES_EXEC must not imply PROT_EXEC"
                    );
                    let (mem, _) = mm
                        .get_mapping_memory(rie_addr, ProtectionFlags::READ)
                        .expect("mapping should be readable");
                    assert!(
                        !mem.get_rights().contains(zx::Rights::EXECUTE),
                        "{label}: handle must lack EXECUTE right"
                    );
                    assert_eq!(
                        protect_page(
                            current_task,
                            rie_addr,
                            ProtectionFlags::READ | ProtectionFlags::EXEC,
                        ),
                        error!(EACCES),
                        "{label}: mprotect(PROT_EXEC) must fail"
                    );
                }
                unmap_page(current_task, rie_addr);
            }
            current_task.write().personality.remove(PersonalityFlags::READ_IMPLIES_EXEC);

            // Dropping the backing `FileHandle` after an executable mapping is created preserves
            // `may_exec()` and allows `mprotect(PROT_READ)` -> `mprotect(PROT_EXEC)`, whereas a
            // non-executable mapping loses `may_exec()` once the backing expires.
            let active_exec_addr =
                mmap_page(current_task, exec_expiring_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE)
                    .expect("PROT_READ | PROT_EXEC MAP_PRIVATE");
            let non_exec_addr = mmap_page(current_task, exec_expiring_fd, PROT_READ, MAP_PRIVATE)
                .expect("PROT_READ MAP_PRIVATE");
            drop(exec_expiring);
            current_task.trigger_delayed_releaser();

            protect_page(current_task, active_exec_addr, ProtectionFlags::READ)
                .expect("mprotect active exec down to PROT_READ");
            protect_page(
                current_task,
                active_exec_addr,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect active exec back to PROT_READ | PROT_EXEC");
            assert_eq!(
                protect_page(
                    current_task,
                    non_exec_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, active_exec_addr);
            unmap_page(current_task, non_exec_addr);

            // A 2-hop `O_RDWR` passthrough chain whose leaf backing expired leaves the intermediate
            // wrapper with `can_exec() && can_write() == true` while its `FileOps` capability
            // predicates return `false`, propagating `false` to the outer wrapper.
            let leaf = new_test_memfd(current_task, "pt_2hop_leaf");
            let inner = wrap_passthrough(current_task, &leaf, OpenFlags::RDWR, "pt_2hop_inner");
            let outer = wrap_passthrough(current_task, &inner, OpenFlags::RDWR, "pt_2hop_outer");
            assert!(outer.can_map_executable());
            assert!(outer.supports_shared_mmap_write_upgrade());
            drop(leaf);
            current_task.trigger_delayed_releaser();
            assert!(inner.can_exec() && inner.can_write());
            assert!(!inner.ops().can_map_executable());
            assert!(!inner.ops().supports_shared_mmap_write_upgrade());
            assert!(!outer.can_map_executable());
            assert!(!outer.supports_shared_mmap_write_upgrade());

            // 2-hop capability propagation: `MS_NOEXEC` on the deepest backing mount disables
            // `can_map_executable()` on the outer wrapper while the backing handle is alive.
            let (tmpfs_mount, tmpfs_node) =
                new_tmpfs_node_with_mount(current_task, "pt_2hop_noexec", MountpointFlags::empty());
            let noexec_2hop_backing =
                tmpfs_node.open(current_task, OpenFlags::RDONLY).expect("open tmpfs file");
            let noexec_2hop_mid = wrap_passthrough(
                current_task,
                &noexec_2hop_backing,
                OpenFlags::RDONLY,
                "pt_2hop_noexec_mid",
            );
            let noexec_2hop_outer = wrap_passthrough(
                current_task,
                &noexec_2hop_mid,
                OpenFlags::RDONLY,
                "pt_2hop_noexec_outer",
            );
            assert!(noexec_2hop_outer.can_map_executable());
            tmpfs_mount.update_flags(MountpointFlags::NOEXEC).expect("update_flags NOEXEC");
            assert!(!noexec_2hop_outer.can_map_executable());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_passthrough_execve_backing_checks() {
        spawn_kernel_and_run(async |current_task| {
            // `loader::get_executable_memory()` maps backing `MS_NOEXEC` to `EACCES` rather than
            // leaking `get_memory(EXEC)`'s `EPERM`.
            let noexec_mount_file =
                new_noexec_tmpfs_file(current_task, "pt_execve_noexec_mnt", OpenFlags::RDWR);
            let noexec_mount_wrapper = wrap_passthrough(
                current_task,
                &noexec_mount_file,
                OpenFlags::RDWR,
                "pt_execve_noexec_wrap",
            );
            let mut noexec_program = ResolvedProgram::new(
                current_task,
                FileMapping::new(noexec_mount_wrapper, None).expect("FileMapping"),
                CString::new("/pt_noexec").expect("CString"),
                vec![],
                vec![],
            );
            assert_eq!(resolve_executable(current_task, &mut noexec_program), error!(EACCES));

            // Concurrent `MS_NOEXEC` remount on the backing mount during `get_memory()` exercises
            // `get_executable_memory()`'s `EPERM` fallback branch and translates `EPERM` to
            // `EACCES`.
            struct RemountNoExecOnGetMemoryOps {
                mount: Arc<Mount>,
            }
            impl CloseFreeSafe for RemountNoExecOnGetMemoryOps {}
            impl FileOps for RemountNoExecOnGetMemoryOps {
                crate::fileops_impl_dataless!();
                crate::fileops_impl_nonseekable!();
                fileops_impl_noop_sync!();

                fn get_memory(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _length: Option<usize>,
                    _prot: ProtectionFlags,
                ) -> Result<Arc<MemoryObject>, Errno> {
                    self.mount.update_flags(MountpointFlags::NOEXEC).expect("update_flags NOEXEC");
                    error!(EPERM)
                }
            }
            let (remount_mount, remount_node) = new_tmpfs_node_with_mount(
                current_task,
                "pt_execve_remount_back",
                MountpointFlags::empty(),
            );
            let remount_backing = FileObject::new(
                current_task,
                Box::new(RemountNoExecOnGetMemoryOps { mount: remount_mount }),
                remount_node,
                OpenFlags::RDONLY,
            )
            .expect("FileObject::new remount_backing");
            let remount_wrapper = wrap_passthrough(
                current_task,
                &remount_backing,
                OpenFlags::RDONLY,
                "pt_execve_remount_wrap",
            );
            assert!(remount_backing.can_exec());
            let mut remount_program = ResolvedProgram::new(
                current_task,
                FileMapping::new(remount_wrapper, None).expect("FileMapping"),
                CString::new("/pt_remount_noexec").expect("CString"),
                vec![],
                vec![],
            );
            assert_eq!(resolve_executable(current_task, &mut remount_program), error!(EACCES));
            assert!(!remount_backing.can_exec());

            // An `EPERM` from `get_memory(READ | EXEC)` on an exec-allowed mount (such as a VMO
            // lacking `zx::Rights::EXECUTE`) must preserve `EPERM` instead of mapping to `EACCES`.
            let no_exec_right_backing = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: new_test_memory_without_rights(zx::Rights::EXECUTE),
                    supports_write_upgrade: false,
                }),
                OpenFlags::RDONLY,
                "pt_execve_no_exec_right_back",
            );
            let no_exec_right_wrapper = wrap_passthrough(
                current_task,
                &no_exec_right_backing,
                OpenFlags::RDONLY,
                "pt_execve_no_exec_right_wrap",
            );
            assert!(no_exec_right_backing.can_exec());
            let mut no_exec_right_program = ResolvedProgram::new(
                current_task,
                FileMapping::new(no_exec_right_wrapper, None).expect("FileMapping"),
                CString::new("/pt_no_exec_right").expect("CString"),
                vec![],
                vec![],
            );
            assert_eq!(resolve_executable(current_task, &mut no_exec_right_program), error!(EPERM));

            // `CurrentTask::open_file_for_exec()` checks backing `MS_NOEXEC` with `EACCES` before
            // acquiring `ExecMapping` (so `EACCES` takes precedence over `ETXTBSY` on an `O_RDWR`
            // backing file), while exec-allowed backing files enforce `ExecMapping` guards.
            let exec_fs = TmpFs::new_fs(current_task.kernel());
            let open_passthrough_exec_fd = |backing: &FileHandle, name: &str| {
                let backing_weak = Arc::downgrade(backing);
                let node = exec_fs.create_node_and_allocate_node_id(
                    SimpleFileNode::new(move |_| {
                        Ok(PassthroughOps {
                            backing: backing_weak.clone(),
                            supports_write_upgrade: true,
                        })
                    }),
                    FsNodeInfo::new(mode!(IFREG, 0o755), current_task.current_fscred()),
                );
                let pt_file = NamespaceNode::new_anonymous(DirEntry::new(node, None, name.into()))
                    .open(current_task, OpenFlags::RDONLY)
                    .expect("open passthrough exec node");
                current_task.add_file(pt_file, FdFlags::empty()).expect("add_file")
            };
            let pt_noexec_rw_fd = open_passthrough_exec_fd(&noexec_mount_file, "pt_noexec_rw");
            assert_eq!(
                current_task.open_file_for_exec(pt_noexec_rw_fd, "".into(), OpenFlags::empty()),
                error!(EACCES)
            );
            let noexec_mount_ro =
                new_noexec_tmpfs_file(current_task, "pt_noexec_mnt_ro", OpenFlags::RDONLY);
            let pt_noexec_ro_fd = open_passthrough_exec_fd(&noexec_mount_ro, "pt_noexec_ro");
            assert_eq!(
                current_task.open_file_for_exec(pt_noexec_ro_fd, "".into(), OpenFlags::empty()),
                error!(EACCES)
            );
            let exec_rw_backing = new_test_memfd(current_task, "pt_exec_rw");
            let pt_exec_rw_fd = open_passthrough_exec_fd(&exec_rw_backing, "pt_exec_rw");
            assert_eq!(
                current_task.open_file_for_exec(pt_exec_rw_fd, "".into(), OpenFlags::empty()),
                error!(ETXTBSY)
            );
            let exec_ro_backing = reopen_memfd(current_task, "pt_exec_ro", OpenFlags::RDONLY);
            let pt_exec_ro_fd = open_passthrough_exec_fd(&exec_ro_backing, "pt_exec_ro");
            let exec_mapping = current_task
                .open_file_for_exec(pt_exec_ro_fd, "".into(), OpenFlags::empty())
                .expect("open_file_for_exec on exec-allowed RO backing");
            assert_eq!(
                exec_ro_backing
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .unwrap_err(),
                errno!(ETXTBSY)
            );
            drop(exec_mapping);
            let _write_guard = exec_ro_backing
                .node()
                .create_write_guard(FileWriteGuardMode::WriteFile)
                .expect("WriteFile succeeds once ExecMapping is dropped");

            // A concurrent `MS_NOEXEC` remount of the outer mount during `name.open()` must also
            // make `CurrentTask::open_file_for_exec()` return `EACCES` rather than `ETXTBSY` even
            // while an `O_RDWR` backing file is open.
            let outer_remount_fs = TmpFs::new_fs(current_task.kernel());
            let outer_remount_mount =
                Mount::new(outer_remount_fs.clone(), MountpointFlags::empty());
            let backing_weak = Arc::downgrade(&exec_rw_backing);
            let mount_for_open = outer_remount_mount.clone();
            let remount_on_open_node = outer_remount_fs.create_node_and_allocate_node_id(
                SimpleFileNode::new(move |_| {
                    mount_for_open
                        .update_flags(MountpointFlags::NOEXEC)
                        .expect("update_flags NOEXEC");
                    Ok(PassthroughOps {
                        backing: backing_weak.clone(),
                        supports_write_upgrade: true,
                    })
                }),
                FsNodeInfo::new(mode!(IFREG, 0o755), current_task.current_fscred()),
            );
            let remount_on_open_file = NamespaceNode::new(
                outer_remount_mount.clone(),
                DirEntry::new(remount_on_open_node, None, "pt_outer_remount".into()),
            )
            .open(current_task, OpenFlags::RDONLY)
            .expect("open outer remount passthrough node");
            // Reset mount flags to executable before invoking `open_file_for_exec()` so
            // `name.open(OpenAccessCheck::for_exec())` passes its pre-open `MS_NOEXEC` check and
            // `create_file_ops` triggers the concurrent remount during open.
            outer_remount_mount.update_flags(MountpointFlags::empty()).expect("update_flags empty");
            assert!(remount_on_open_file.can_exec());
            let remount_on_open_fd = current_task
                .add_file(remount_on_open_file.clone(), FdFlags::empty())
                .expect("add_file");
            assert_eq!(
                current_task.open_file_for_exec(remount_on_open_fd, "".into(), OpenFlags::empty()),
                error!(EACCES)
            );
            assert!(!remount_on_open_file.can_exec());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_passthrough_get_memory_enforces_backing_checks() {
        spawn_kernel_and_run(async |current_task| {
            let wrap_direct = |backing: &FileHandle, name: &'static str| {
                let called = Arc::new(AtomicBool::new(false));
                let file = wrap_file_ops(
                    current_task,
                    Box::new(DirectOpsPassthroughOps {
                        backing: Arc::downgrade(backing),
                        get_memory_called: Arc::clone(&called),
                    }),
                    OpenFlags::RDWR,
                    name,
                );
                (file, called)
            };

            let wronly_backing = reopen_memfd(current_task, "pt_gm_wo", OpenFlags::WRONLY);
            let rdonly_backing = reopen_memfd(current_task, "pt_gm_ro", OpenFlags::RDONLY);
            let noexec_mnt_backing =
                new_noexec_tmpfs_file(current_task, "pt_gm_mnt", OpenFlags::RDWR);

            for (label, backing, denied_prot, expected_err, allowed_prot) in [
                (
                    "O_WRONLY",
                    &wronly_backing,
                    ProtectionFlags::READ,
                    errno!(EACCES),
                    ProtectionFlags::WRITE,
                ),
                (
                    "O_RDONLY",
                    &rdonly_backing,
                    ProtectionFlags::WRITE,
                    errno!(EACCES),
                    ProtectionFlags::READ,
                ),
                (
                    "MS_NOEXEC",
                    &noexec_mnt_backing,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                    errno!(EPERM),
                    ProtectionFlags::READ,
                ),
            ] {
                let (wrap, called) = wrap_direct(backing, "pt_gm_wrap");
                assert_eq!(
                    wrap.get_memory(current_task, None, denied_prot).unwrap_err(),
                    expected_err,
                    "{label}: denied get_memory must fail before FileOps::get_memory"
                );
                assert!(!called.load(Ordering::Relaxed), "{label}: ops::get_memory must not run");
                wrap.get_memory(current_task, None, allowed_prot)
                    .unwrap_or_else(|e| panic!("{label}: allowed get_memory failed: {e:?}"));
                assert!(called.load(Ordering::Relaxed), "{label}: ops::get_memory should run");
            }

            // An `O_RDWR` passthrough over an `O_WRONLY` backing file whose `FileOps::get_memory`
            // returns a full `READ | WRITE | EXECUTE` handle must still strip `zx::Rights::READ`
            // (and unrequested `EXECUTE`) via `FileObject::get_memory()`'s `can_read` chain check.
            let over_perm_wo_backing = wrap_file_ops(
                current_task,
                Box::new(OverPermissiveGetMemoryOps {
                    memory: new_test_memory_without_rights(zx::Rights::empty()),
                    supports_write_upgrade: false,
                }),
                OpenFlags::WRONLY,
                "pt_gm_over_perm_wo",
            );
            let (wo_wrap, wo_called) = wrap_direct(&over_perm_wo_backing, "pt_gm_over_perm_wrap");
            let wo_mem = wo_wrap
                .get_memory(current_task, None, ProtectionFlags::WRITE)
                .expect("O_RDWR passthrough over O_WRONLY OverPermissiveGetMemoryOps");
            assert!(wo_called.load(Ordering::Relaxed));
            assert!(wo_mem.get_rights().contains(zx::Rights::WRITE));
            assert!(!wo_mem.get_rights().intersects(zx::Rights::READ | zx::Rights::EXECUTE));

            // A `DirectOpsPassthroughOps` wrapping `NonExecutableMemoryOps` (whose `can_exec()` is
            // `true`, `ops().can_map_executable()` is `false`, and VMO carries
            // `zx::Rights::EXECUTE`) must still reject `get_memory(READ | EXEC)` and
            // `mmap(PROT_READ | PROT_EXEC)` (`MAP_SHARED` and `MAP_PRIVATE`) with `EPERM`, while
            // allowing `PROT_READ` with `EXECUTE` stripped.
            let non_exec_ops_backing = wrap_file_ops(
                current_task,
                Box::new(NonExecutableMemoryOps(new_test_memory_without_rights(
                    zx::Rights::empty(),
                ))),
                OpenFlags::RDWR,
                "pt_gm_non_exec_ops_back",
            );
            assert!(non_exec_ops_backing.can_exec());
            assert!(!non_exec_ops_backing.ops().can_map_executable());
            let (non_exec_wrap, non_exec_called) =
                wrap_direct(&non_exec_ops_backing, "pt_gm_non_exec_ops_wrap");
            assert_eq!(
                non_exec_wrap
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .unwrap_err(),
                errno!(EPERM)
            );
            assert!(non_exec_called.load(Ordering::Relaxed));
            let non_exec_ro_mem = non_exec_wrap
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("DirectOpsPassthroughOps get_memory(READ) over NonExecutableMemoryOps");
            assert!(!non_exec_ro_mem.get_rights().contains(zx::Rights::EXECUTE));
            let non_exec_wrap_fd =
                current_task.add_file(non_exec_wrap, FdFlags::empty()).expect("add_file");
            assert_eq!(
                mmap_page(current_task, non_exec_wrap_fd, PROT_READ | PROT_EXEC, MAP_SHARED),
                error!(EPERM)
            );
            assert_eq!(
                mmap_page(current_task, non_exec_wrap_fd, PROT_READ | PROT_EXEC, MAP_PRIVATE),
                error!(EPERM)
            );
            let non_exec_addr = mmap_page(current_task, non_exec_wrap_fd, PROT_READ, MAP_SHARED)
                .expect("DirectOpsPassthroughOps MAP_SHARED PROT_READ over NonExecutableMemoryOps");
            assert_eq!(
                protect_page(
                    current_task,
                    non_exec_addr,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES)
            );
            unmap_page(current_task, non_exec_addr);
        })
        .await;
    }

    struct TestSeeklessAsyncIoFile {
        read_completer: Mutex<Option<AsyncReadCompleter>>,
        write_completer: Mutex<Option<AsyncWriteCompleter>>,
        cancelled_count: Arc<AtomicUsize>,
    }

    impl TestSeeklessAsyncIoFile {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                read_completer: Mutex::new(None),
                write_completer: Mutex::new(None),
                cancelled_count: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    impl CloseFreeSafe for TestSeeklessAsyncIoFile {}

    impl FileOps for TestSeeklessAsyncIoFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!("seekless FileObject::async_read dispatches to FileOps::async_read")
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!("seekless FileObject::async_write dispatches to FileOps::async_write")
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            *self.read_completer.lock() = Some(completer);
            let cancelled = Arc::clone(&self.cancelled_count);
            Ok(Some(AsyncIoCanceler::new(move || {
                cancelled.fetch_add(1, Ordering::SeqCst);
            })))
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let _ = data.drain();
            *self.write_completer.lock() = Some(completer);
            let cancelled = Arc::clone(&self.cancelled_count);
            Ok(Some(AsyncIoCanceler::new(move || {
                cancelled.fetch_add(1, Ordering::SeqCst);
            })))
        }
    }

    struct DelegatingAsyncWrapper {
        inner: Arc<TestSeeklessAsyncIoFile>,
    }

    impl FileOps for DelegatingAsyncWrapper {
        fileops_impl_delegate_read_write_and_seek!(self, self.inner);
        fileops_impl_noop_sync!();
    }

    struct TestNonSeekableAsyncIoFile {
        read_completer: Mutex<Option<AsyncReadCompleter>>,
        write_completer: Mutex<Option<AsyncWriteCompleter>>,
    }

    impl CloseFreeSafe for TestNonSeekableAsyncIoFile {}

    impl FileOps for TestNonSeekableAsyncIoFile {
        fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            *self.read_completer.lock() = Some(completer);
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let _ = data.drain();
            *self.write_completer.lock() = Some(completer);
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }
    }

    struct TestDynamicFallbackAsyncFile {
        return_err: Option<Errno>,
    }

    impl FileOps for TestDynamicFallbackAsyncFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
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
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            Ok(data.drain())
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            _completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            match &self.return_err {
                Some(err) => Err(err.clone()),
                None => Ok(None),
            }
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
            _completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            match &self.return_err {
                Some(err) => Err(err.clone()),
                None => Ok(None),
            }
        }
    }

    struct TestInlineCompleteAsyncFile;

    impl FileOps for TestInlineCompleteAsyncFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let owned = b"inline-read".to_vec();
            completer.complete_with(move |out| out.write(&owned));
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let n = data.drain();
            completer.complete(Ok(n));
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }
    }

    struct RecordingNotifyHook {
        events: Arc<Mutex<Vec<InotifyMask>>>,
    }

    impl NotifyHook for RecordingNotifyHook {
        fn notify(
            &self,
            _watchers: &InotifyWatchers,
            event_mask: InotifyMask,
            _cookie: u32,
            _name: &FsStr,
            _mode: FileMode,
            _is_dead: bool,
        ) {
            self.events.lock().push(event_mask);
        }

        fn get_next_cookie(&self) -> u32 {
            1
        }
    }

    fn submit_async_read(
        file: &FileObject,
        current_task: &CurrentTask,
        offset: Option<usize>,
        max_len: usize,
    ) -> (Result<Option<AsyncIoCanceler>, Errno>, Arc<Mutex<Option<Result<Vec<u8>, Errno>>>>) {
        let read_res = Arc::new(Mutex::new(None));
        let read_res_clone = Arc::clone(&read_res);
        let res = file.async_read(
            current_task,
            offset,
            max_len,
            AsyncReadCompleter::new(move |outcome| {
                let out_res = outcome.and_then(|writer| {
                    let mut out = VecOutputBuffer::new(max_len.min(4096));
                    let n = writer(&mut out)?;
                    let mut bytes: Vec<u8> = out.into();
                    bytes.truncate(n);
                    Ok(bytes)
                });
                *read_res_clone.lock() = Some(out_res);
            }),
        );
        (res, read_res)
    }

    fn submit_async_write(
        file: &FileObject,
        current_task: &CurrentTask,
        offset: Option<usize>,
        payload: &[u8],
    ) -> (Result<Option<AsyncIoCanceler>, Errno>, Arc<Mutex<Option<Result<usize, Errno>>>>) {
        let write_res = Arc::new(Mutex::new(None));
        let write_res_clone = Arc::clone(&write_res);
        let mut buf = VecInputBuffer::new(payload);
        let res = file.async_write(
            current_task,
            offset,
            &mut buf,
            AsyncWriteCompleter::new(move |outcome| {
                *write_res_clone.lock() = Some(outcome);
            }),
        );
        (res, write_res)
    }

    #[::fuchsia::test]
    async fn test_async_read_and_write_completers_and_delegation() {
        spawn_kernel_and_run(async |current_task| {
            let ops = TestSeeklessAsyncIoFile::new();
            let inner_file = Anon::new_private_file(
                current_task,
                Box::new(Arc::clone(&ops)),
                OpenFlags::RDWR,
                "[test-seekless-async-io]",
            );
            let proxy_file = Anon::new_private_file(
                current_task,
                Box::new(ProxyFileOps(inner_file)),
                OpenFlags::RDWR,
                "[test-proxy-async-io]",
            );
            assert!(proxy_file.supports_async_io());
            assert!(!proxy_file.has_persistent_offsets());

            // Verify Debug formatting on canceler and completers.
            let dbg_canceler = AsyncIoCanceler::new(|| {});
            assert!(format!("{dbg_canceler:?}").contains("AsyncIoCanceler"));
            dbg_canceler.cancel();
            let mut dbg_read = AsyncReadCompleter::new(|_| {});
            assert!(format!("{dbg_read:?}").contains("AsyncReadCompleter"));
            dbg_read.disarm();
            let mut dbg_write = AsyncWriteCompleter::new(|_| {});
            assert!(format!("{dbg_write:?}").contains("AsyncWriteCompleter"));
            dbg_write.disarm();

            // 1. Async read happy path (FnOnce moving owned Vec out of writer) + canceler.
            let (read_submit, read_res) = submit_async_read(&proxy_file, current_task, Some(0), 16);
            let read_canceler = read_submit.expect("async_read").expect("async_read supported");
            assert!(read_res.lock().is_none());
            let held_read = ops.read_completer.lock().take().expect("read completer captured");
            let owned_rx = b"rx-data".to_vec();
            held_read.complete_with(move |out| out.write(&owned_rx));
            assert_eq!(*read_res.lock(), Some(Ok(b"rx-data".to_vec())));
            read_canceler.cancel();
            assert_eq!(ops.cancelled_count.load(Ordering::SeqCst), 1);

            // 2. AsyncReadCompleter non-happy paths: fail(), writer Err, unhandled Drop, disarm().
            let (r_fail, res_fail) = submit_async_read(&proxy_file, current_task, None, 16);
            let _c = r_fail.expect("submit").expect("supported");
            ops.read_completer.lock().take().unwrap().fail(errno!(EIO));
            assert_eq!(*res_fail.lock(), Some(error!(EIO)));

            let (r_werr, res_werr) = submit_async_read(&proxy_file, current_task, None, 16);
            let _c = r_werr.expect("submit").expect("supported");
            ops.read_completer.lock().take().unwrap().complete_with(|_out| error!(EFAULT));
            assert_eq!(*res_werr.lock(), Some(error!(EFAULT)));

            let (r_drop, res_drop) = submit_async_read(&proxy_file, current_task, None, 16);
            let _c = r_drop.expect("submit").expect("supported");
            drop(ops.read_completer.lock().take().unwrap());
            assert_eq!(*res_drop.lock(), Some(error!(ECANCELED)));

            let (r_disarm, res_disarm) = submit_async_read(&proxy_file, current_task, None, 16);
            let canceler = r_disarm.expect("submit").expect("supported");
            let mut held = ops.read_completer.lock().take().unwrap();
            canceler.cancel();
            held.disarm();
            drop(held);
            assert!(res_disarm.lock().is_none());

            // 3. Async write happy path, Err completion, unhandled Drop, and disarm().
            let (w_ok, res_w_ok) = submit_async_write(&proxy_file, current_task, Some(0), b"hello");
            let _c = w_ok.expect("submit").expect("supported");
            assert!(res_w_ok.lock().is_none());
            ops.write_completer.lock().take().unwrap().complete(Ok(5));
            assert_eq!(*res_w_ok.lock(), Some(Ok(5)));

            let (w_err, res_w_err) = submit_async_write(&proxy_file, current_task, None, b"err");
            let _c = w_err.expect("submit").expect("supported");
            ops.write_completer.lock().take().unwrap().complete(error!(EPIPE));
            assert_eq!(*res_w_err.lock(), Some(error!(EPIPE)));

            let (w_drop, res_w_drop) =
                submit_async_write(&proxy_file, current_task, None, b"dropped");
            let _c = w_drop.expect("submit").expect("supported");
            drop(ops.write_completer.lock().take().unwrap());
            assert_eq!(*res_w_drop.lock(), Some(error!(ECANCELED)));

            let (w_disarm, res_w_disarm) =
                submit_async_write(&proxy_file, current_task, None, b"disarmed");
            let canceler = w_disarm.expect("submit").expect("supported");
            let mut held = ops.write_completer.lock().take().unwrap();
            canceler.cancel();
            held.disarm();
            drop(held);
            assert!(res_w_disarm.lock().is_none());

            // 4. fileops_impl_delegate_read_write_and_seek! delegates seekless/async metadata
            // and dispatches async_read / async_write through to the inner delegate.
            let delegated_file = Anon::new_private_file(
                current_task,
                Box::new(DelegatingAsyncWrapper { inner: Arc::clone(&ops) }),
                OpenFlags::RDWR,
                "[test-delegate-async-io]",
            );
            assert!(delegated_file.is_seekable());
            assert!(!delegated_file.has_persistent_offsets());
            assert!(delegated_file.supports_async_io());
            let (d_r, d_r_res) = submit_async_read(&delegated_file, current_task, None, 16);
            let _c = d_r.expect("delegated async_read").expect("delegated supported");
            ops.read_completer.lock().take().unwrap().complete_with(|out| out.write(b"del-rx"));
            assert_eq!(*d_r_res.lock(), Some(Ok(b"del-rx".to_vec())));

            let (d_w, d_w_res) = submit_async_write(&delegated_file, current_task, None, b"del-tx");
            let _c = d_w.expect("delegated async_write").expect("delegated supported");
            ops.write_completer.lock().take().unwrap().complete(Ok(6));
            assert_eq!(*d_w_res.lock(), Some(Ok(6)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_async_io_fallback_validation_and_error_precedence() {
        spawn_kernel_and_run(async |current_task| {
            // 1. File with persistent offsets returns Ok(None) without ECANCELED or consuming data.
            let reg_file = current_task
                .fs()
                .root()
                .create_node(
                    current_task,
                    "async_persistent".into(),
                    FileMode::IFREG | FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry
                .open_anonymous(current_task, OpenFlags::RDWR)
                .expect("open");
            assert!(reg_file.has_persistent_offsets());
            assert!(!reg_file.supports_async_io());
            let (r, r_res) = submit_async_read(&reg_file, current_task, Some(0), 16);
            assert!(r.expect("ok").is_none());
            assert!(r_res.lock().is_none());
            let mut reg_buf = VecInputBuffer::new(b"unconsumed");
            let w_res = Arc::new(Mutex::new(None));
            let w_res_c = Arc::clone(&w_res);
            assert!(
                reg_file
                    .async_write(
                        current_task,
                        Some(0),
                        &mut reg_buf,
                        AsyncWriteCompleter::new(move |res| *w_res_c.lock() = Some(res)),
                    )
                    .expect("ok")
                    .is_none()
            );
            assert_eq!(reg_buf.bytes_read(), 0);
            assert!(w_res.lock().is_none());

            // 1b. FileOps with persistent offsets that opts into `supports_async_io()` still
            // reports `FileObject::supports_async_io() == false` and falls back to Ok(None).
            struct PersistentAsyncOptInOps;
            impl FileOps for PersistentAsyncOptInOps {
                fileops_impl_seekable!();
                fileops_impl_noop_sync!();

                fn supports_async_io(&self) -> bool {
                    true
                }

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    unreachable!("sync read not called")
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    unreachable!("sync write not called")
                }

                fn async_read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _max_len: usize,
                    _completer: AsyncReadCompleter,
                ) -> Result<Option<AsyncIoCanceler>, Errno> {
                    unreachable!("async_read must not dispatch when has_persistent_offsets is true")
                }

                fn async_write(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                    _completer: AsyncWriteCompleter,
                ) -> Result<Option<AsyncIoCanceler>, Errno> {
                    unreachable!(
                        "async_write must not dispatch when has_persistent_offsets is true"
                    )
                }
            }
            let persistent_opt_in_file = Anon::new_private_file(
                current_task,
                Box::new(PersistentAsyncOptInOps),
                OpenFlags::RDWR,
                "[test-persistent-async-opt-in]",
            );
            assert!(persistent_opt_in_file.has_persistent_offsets());
            assert!(persistent_opt_in_file.ops().supports_async_io());
            assert!(!persistent_opt_in_file.supports_async_io());
            let (pr, pr_res) =
                submit_async_read(&persistent_opt_in_file, current_task, Some(0), 16);
            assert!(pr.expect("ok").is_none());
            assert!(pr_res.lock().is_none());
            let mut persistent_buf = VecInputBuffer::new(b"unconsumed");
            let pw_res = Arc::new(Mutex::new(None));
            let pw_res_c = Arc::clone(&pw_res);
            assert!(
                persistent_opt_in_file
                    .async_write(
                        current_task,
                        Some(0),
                        &mut persistent_buf,
                        AsyncWriteCompleter::new(move |res| *pw_res_c.lock() = Some(res)),
                    )
                    .expect("ok")
                    .is_none()
            );
            assert_eq!(persistent_buf.bytes_read(), 0);
            assert!(pw_res.lock().is_none());

            // 2. Seekless file using default FileOps (supports_async_io == false) returns Ok(None)
            // without ECANCELED and leaves InputBuffer unconsumed; direct FileOps calls also do
            // not fire ECANCELED.
            let null_file = new_null_file(current_task, OpenFlags::RDWR);
            assert!(!null_file.has_persistent_offsets());
            assert!(!null_file.supports_async_io());
            let (r, r_res) = submit_async_read(&null_file, current_task, None, 16);
            assert!(r.expect("ok").is_none());
            assert!(r_res.lock().is_none());
            let mut null_buf = VecInputBuffer::new(b"keep-me");
            let nw_res = Arc::new(Mutex::new(None));
            let nw_res_c = Arc::clone(&nw_res);
            assert!(
                null_file
                    .async_write(
                        current_task,
                        None,
                        &mut null_buf,
                        AsyncWriteCompleter::new(move |res| *nw_res_c.lock() = Some(res)),
                    )
                    .expect("ok")
                    .is_none()
            );
            assert_eq!(null_buf.bytes_read(), 0);
            assert!(nw_res.lock().is_none());

            let direct_called = Arc::new(AtomicBool::new(false));
            let dc = Arc::clone(&direct_called);
            assert!(
                null_file
                    .ops()
                    .async_read(
                        &null_file,
                        current_task,
                        0,
                        16,
                        AsyncReadCompleter::new(move |_| dc.store(true, Ordering::SeqCst)),
                    )
                    .expect("direct default async_read")
                    .is_none()
            );
            let dc = Arc::clone(&direct_called);
            assert!(
                null_file
                    .ops()
                    .async_write(
                        &null_file,
                        current_task,
                        0,
                        &mut null_buf,
                        AsyncWriteCompleter::new(move |_| dc.store(true, Ordering::SeqCst)),
                    )
                    .expect("direct default async_write")
                    .is_none()
            );
            assert!(!direct_called.load(Ordering::SeqCst));

            // 3. Dynamic Ok(None) fallback and Err(errno) from FileOps::async_* do not fire
            // ECANCELED and leave InputBuffer unconsumed.
            let fallback_file = Anon::new_private_file(
                current_task,
                Box::new(TestDynamicFallbackAsyncFile { return_err: None }),
                OpenFlags::RDWR,
                "[test-dynamic-fallback]",
            );
            let (r, r_res) = submit_async_read(&fallback_file, current_task, None, 16);
            assert!(r.expect("ok").is_none());
            assert!(r_res.lock().is_none());
            let mut fb_buf = VecInputBuffer::new(b"still-here");
            let fbw_res = Arc::new(Mutex::new(None));
            let fbw_res_c = Arc::clone(&fbw_res);
            assert!(
                fallback_file
                    .async_write(
                        current_task,
                        None,
                        &mut fb_buf,
                        AsyncWriteCompleter::new(move |res| *fbw_res_c.lock() = Some(res)),
                    )
                    .expect("ok")
                    .is_none()
            );
            assert_eq!(fb_buf.bytes_read(), 0);
            assert!(fbw_res.lock().is_none());

            let err_file = Anon::new_private_file(
                current_task,
                Box::new(TestDynamicFallbackAsyncFile { return_err: Some(errno!(ENODEV)) }),
                OpenFlags::RDWR,
                "[test-submit-err]",
            );
            let (r, r_res) = submit_async_read(&err_file, current_task, None, 16);
            assert_eq!(r.unwrap_err(), errno!(ENODEV));
            assert!(r_res.lock().is_none());
            let (w, w_res) = submit_async_write(&err_file, current_task, None, b"fail");
            assert_eq!(w.unwrap_err(), errno!(ENODEV));
            assert!(w_res.lock().is_none());

            // 4. Validation & error precedence: ESPIPE, EBADF (over EINVAL), and EINVAL.
            let nonseek_ops = Arc::new(TestNonSeekableAsyncIoFile {
                read_completer: Mutex::new(None),
                write_completer: Mutex::new(None),
            });
            let nonseek_file = Anon::new_private_file(
                current_task,
                Box::new(nonseek_ops),
                OpenFlags::RDWR,
                "[test-nonseek-async]",
            );
            let (r, r_res) = submit_async_read(&nonseek_file, current_task, Some(0), 16);
            assert_eq!(r.unwrap_err(), errno!(ESPIPE));
            assert!(r_res.lock().is_none());
            let (w, w_res) = submit_async_write(&nonseek_file, current_task, Some(0), b"x");
            assert_eq!(w.unwrap_err(), errno!(ESPIPE));
            assert!(w_res.lock().is_none());

            let wronly_file = Anon::new_private_file(
                current_task,
                Box::new(TestSeeklessAsyncIoFile::new()),
                OpenFlags::WRONLY,
                "[test-wronly-async]",
            );
            // Wrong open mode (EBADF) takes precedence over offset/length overflow (EINVAL).
            let (r, r_res) =
                submit_async_read(&wronly_file, current_task, Some(MAX_LFS_FILESIZE), 16);
            assert_eq!(r.unwrap_err(), errno!(EBADF));
            assert!(r_res.lock().is_none());

            let rdonly_file = Anon::new_private_file(
                current_task,
                Box::new(TestSeeklessAsyncIoFile::new()),
                OpenFlags::RDONLY,
                "[test-rdonly-async]",
            );
            let (w, w_res) =
                submit_async_write(&rdonly_file, current_task, Some(MAX_LFS_FILESIZE), b"overflow");
            assert_eq!(w.unwrap_err(), errno!(EBADF));
            assert!(w_res.lock().is_none());

            let rdwr_file = Anon::new_private_file(
                current_task,
                Box::new(TestSeeklessAsyncIoFile::new()),
                OpenFlags::RDWR,
                "[test-rdwr-async]",
            );
            let (r, r_res) = submit_async_read(&rdwr_file, current_task, Some(MAX_LFS_FILESIZE), 1);
            assert_eq!(r.unwrap_err(), errno!(EINVAL));
            assert!(r_res.lock().is_none());
            let (r2, r2_res) =
                submit_async_read(&rdwr_file, current_task, None, MAX_LFS_FILESIZE + 1);
            assert_eq!(r2.unwrap_err(), errno!(EINVAL));
            assert!(r2_res.lock().is_none());
            let (w, w_res) =
                submit_async_write(&rdwr_file, current_task, Some(MAX_LFS_FILESIZE), b"x");
            assert_eq!(w.unwrap_err(), errno!(EINVAL));
            assert!(w_res.lock().is_none());
        })
        .await;
    }

    fn new_mounted_test_file(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        name: &str,
    ) -> super::FileHandle {
        let node = current_task
            .fs()
            .root()
            .create_node(
                current_task,
                name.into(),
                FileMode::IFREG | FileMode::ALLOW_ALL,
                DeviceId::NONE,
            )
            .expect("create mounted node");
        let file =
            FileObject::new(current_task, ops, node, OpenFlags::RDWR).expect("new FileObject");
        file.node().ensure_watchers().add(
            InotifyMask::ACCESS | InotifyMask::MODIFY,
            WdNumber::from_raw(1),
            WeakKey::from(&file),
        );
        file
    }

    #[::fuchsia::test]
    async fn test_async_io_inline_completion_inotify_and_dropped_file() {
        spawn_kernel_and_run(async |current_task| {
            let events = Arc::new(Mutex::new(Vec::new()));
            let _ = current_task.kernel().expando.get_or_init(|| {
                Arc::new(RecordingNotifyHook { events: Arc::clone(&events) }) as Arc<dyn NotifyHook>
            });

            // 1. Synchronous completion inside FileOps::async_* completes once with no ECANCELED.
            let inline_file = new_mounted_test_file(
                current_task,
                Box::new(TestInlineCompleteAsyncFile),
                "test-inline-async",
            );
            events.lock().clear();
            let (r, r_res) = submit_async_read(&inline_file, current_task, None, 32);
            let _c = r.expect("inline async_read").expect("supported");
            assert_eq!(*r_res.lock(), Some(Ok(b"inline-read".to_vec())));

            let (w, w_res) = submit_async_write(&inline_file, current_task, None, b"inline-write");
            let _c = w.expect("inline async_write").expect("supported");
            assert_eq!(*w_res.lock(), Some(Ok(b"inline-write".len())));
            assert_eq!(*events.lock(), vec![InotifyMask::ACCESS, InotifyMask::MODIFY]);
            events.lock().clear();

            // 2. Inotify ACCESS / MODIFY fires on >0 bytes and is suppressed on 0 bytes.
            let ops = TestSeeklessAsyncIoFile::new();
            let file = new_mounted_test_file(
                current_task,
                Box::new(Arc::clone(&ops)),
                "test-inotify-async",
            );
            events.lock().clear();

            let (r0, r0_res) = submit_async_read(&file, current_task, None, 16);
            let _c = r0.expect("submit").expect("supported");
            ops.read_completer.lock().take().unwrap().complete_with(|_out| Ok(0));
            assert_eq!(*r0_res.lock(), Some(Ok(Vec::new())));
            assert!(events.lock().is_empty(), "0-byte async_read must not emit ACCESS");

            let (w0, w0_res) = submit_async_write(&file, current_task, None, b"");
            let _c = w0.expect("submit").expect("supported");
            ops.write_completer.lock().take().unwrap().complete(Ok(0));
            assert_eq!(*w0_res.lock(), Some(Ok(0)));
            assert!(events.lock().is_empty(), "0-byte async_write must not emit MODIFY");

            let (we, we_res) = submit_async_write(&file, current_task, None, b"err");
            let _c = we.expect("submit").expect("supported");
            ops.write_completer.lock().take().unwrap().complete(error!(EIO));
            assert_eq!(*we_res.lock(), Some(error!(EIO)));
            assert!(events.lock().is_empty(), "failed async_write must not emit MODIFY");

            let (r1, r1_res) = submit_async_read(&file, current_task, None, 16);
            let _c = r1.expect("submit").expect("supported");
            ops.read_completer.lock().take().unwrap().complete_with(|out| out.write(b"abc"));
            assert_eq!(*r1_res.lock(), Some(Ok(b"abc".to_vec())));
            assert_eq!(*events.lock(), vec![InotifyMask::ACCESS]);
            events.lock().clear();

            let (w1, w1_res) = submit_async_write(&file, current_task, None, b"xyz");
            let _c = w1.expect("submit").expect("supported");
            ops.write_completer.lock().take().unwrap().complete(Ok(3));
            assert_eq!(*w1_res.lock(), Some(Ok(3)));
            assert_eq!(*events.lock(), vec![InotifyMask::MODIFY]);
            events.lock().clear();

            // 3. Dropping all strong FileHandle refs while I/O is in flight still completes cleanly.
            let weak_file = Arc::downgrade(&file);
            let (rf, rf_res) = submit_async_read(&file, current_task, None, 16);
            let _cr = rf.expect("submit").expect("supported");
            let (wf, wf_res) = submit_async_write(&file, current_task, None, b"tail");
            let _cw = wf.expect("submit").expect("supported");
            drop(file);
            current_task.trigger_delayed_releaser();
            assert!(weak_file.upgrade().is_none());
            // Closing the mounted file emits CLOSE_WRITE; clear it so we verify late completions
            // emit no ACCESS or MODIFY events after the FileObject is gone.
            events.lock().clear();

            ops.read_completer.lock().take().unwrap().complete_with(|out| out.write(b"late"));
            assert_eq!(*rf_res.lock(), Some(Ok(b"late".to_vec())));
            ops.write_completer.lock().take().unwrap().complete(Ok(4));
            assert_eq!(*wf_res.lock(), Some(Ok(4)));
            assert!(events.lock().is_empty());
        })
        .await;
    }

    #[derive(Clone, Copy)]
    enum ConcurrentCompleterAction {
        Drop,
        Disarm,
    }

    #[derive(Clone, Copy)]
    enum ConcurrentSubmitReturn {
        Accepted,
        FallbackNone,
        Error,
    }

    struct TestConcurrentDropRaceFile {
        action: ConcurrentCompleterAction,
        submit_return: ConcurrentSubmitReturn,
    }

    impl FileOps for TestConcurrentDropRaceFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            mut completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let action = self.action;
            let done = Arc::new(zx::Event::create());
            let done_clone = Arc::clone(&done);
            std::thread::spawn(move || {
                match action {
                    ConcurrentCompleterAction::Drop => drop(completer),
                    ConcurrentCompleterAction::Disarm => {
                        completer.disarm();
                        drop(completer);
                    }
                }
                let _ = done_clone.signal(zx::Signals::NONE, zx::Signals::USER_0);
            });
            done.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("worker");
            match self.submit_return {
                ConcurrentSubmitReturn::Accepted => Ok(Some(AsyncIoCanceler::new(|| {}))),
                ConcurrentSubmitReturn::FallbackNone => Ok(None),
                ConcurrentSubmitReturn::Error => error!(EIO),
            }
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            mut completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            if matches!(self.submit_return, ConcurrentSubmitReturn::Accepted) {
                let _ = data.drain();
            }
            let action = self.action;
            let done = Arc::new(zx::Event::create());
            let done_clone = Arc::clone(&done);
            std::thread::spawn(move || {
                match action {
                    ConcurrentCompleterAction::Drop => drop(completer),
                    ConcurrentCompleterAction::Disarm => {
                        completer.disarm();
                        drop(completer);
                    }
                }
                let _ = done_clone.signal(zx::Signals::NONE, zx::Signals::USER_0);
            });
            done.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("worker");
            match self.submit_return {
                ConcurrentSubmitReturn::Accepted => Ok(Some(AsyncIoCanceler::new(|| {}))),
                ConcurrentSubmitReturn::FallbackNone => Ok(None),
                ConcurrentSubmitReturn::Error => error!(EIO),
            }
        }
    }

    #[::fuchsia::test]
    async fn test_async_io_concurrent_early_drop_and_disarm_races() {
        spawn_kernel_and_run(async |current_task| {
            // 1. Another thread drops inner_completer BEFORE ops().async_* returns Ok(Some):
            // ECANCELED must be flushed once FileObject::async_* observes Ok(Some).
            let file_drop_accepted = Anon::new_private_file(
                current_task,
                Box::new(TestConcurrentDropRaceFile {
                    action: ConcurrentCompleterAction::Drop,
                    submit_return: ConcurrentSubmitReturn::Accepted,
                }),
                OpenFlags::RDWR,
                "[test-race-drop-accepted]",
            );
            let (r, r_res) = submit_async_read(&file_drop_accepted, current_task, None, 16);
            let _c = r.expect("ok").expect("accepted");
            assert_eq!(*r_res.lock(), Some(error!(ECANCELED)));

            let (w, w_res) = submit_async_write(&file_drop_accepted, current_task, None, b"race");
            let _c = w.expect("ok").expect("accepted");
            assert_eq!(*w_res.lock(), Some(error!(ECANCELED)));

            // 2. Another thread calls disarm() BEFORE ops().async_* returns Ok(Some):
            // ECANCELED must NOT fire.
            let file_disarm_accepted = Anon::new_private_file(
                current_task,
                Box::new(TestConcurrentDropRaceFile {
                    action: ConcurrentCompleterAction::Disarm,
                    submit_return: ConcurrentSubmitReturn::Accepted,
                }),
                OpenFlags::RDWR,
                "[test-race-disarm-accepted]",
            );
            let (r, r_res) = submit_async_read(&file_disarm_accepted, current_task, None, 16);
            let _c = r.expect("ok").expect("accepted");
            assert!(r_res.lock().is_none());

            let (w, w_res) = submit_async_write(&file_disarm_accepted, current_task, None, b"race");
            let _c = w.expect("ok").expect("accepted");
            assert!(w_res.lock().is_none());

            // 3. Another thread drops inner_completer BEFORE ops().async_* returns Ok(None) or
            // Err(EIO): ECANCELED must NOT fire.
            for ret in [ConcurrentSubmitReturn::FallbackNone, ConcurrentSubmitReturn::Error] {
                let file_rejected = Anon::new_private_file(
                    current_task,
                    Box::new(TestConcurrentDropRaceFile {
                        action: ConcurrentCompleterAction::Drop,
                        submit_return: ret,
                    }),
                    OpenFlags::RDWR,
                    "[test-race-drop-rejected]",
                );
                let (r, r_res) = submit_async_read(&file_rejected, current_task, None, 16);
                match ret {
                    ConcurrentSubmitReturn::FallbackNone => assert!(r.expect("ok").is_none()),
                    ConcurrentSubmitReturn::Error => assert_eq!(r.unwrap_err(), errno!(EIO)),
                    ConcurrentSubmitReturn::Accepted => unreachable!(),
                }
                assert!(r_res.lock().is_none());

                let (w, w_res) = submit_async_write(&file_rejected, current_task, None, b"race");
                match ret {
                    ConcurrentSubmitReturn::FallbackNone => assert!(w.expect("ok").is_none()),
                    ConcurrentSubmitReturn::Error => assert_eq!(w.unwrap_err(), errno!(EIO)),
                    ConcurrentSubmitReturn::Accepted => unreachable!(),
                }
                assert!(w_res.lock().is_none());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_async_write_privilege_bits_handling() {
        spawn_kernel_and_run(async |current_task| {
            let ops = TestSeeklessAsyncIoFile::new();
            let node = current_task
                .fs()
                .root()
                .create_node(
                    current_task,
                    "async_priv_test".into(),
                    FileMode::IFREG
                        | FileMode::ISUID
                        | FileMode::ISGID
                        | FileMode::from_bits(MODE_REGULAR_EXECUTABLE),
                    DeviceId::NONE,
                )
                .expect("create_node");
            let file =
                FileObject::new(current_task, Box::new(Arc::clone(&ops)), node, OpenFlags::RDWR)
                    .expect("new FileObject");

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
            let mount = file.name.mount.clone();
            let cap_xattr = XATTR_NAME_CAPS.to_bytes().into();
            file.node()
                .set_xattr(current_task, &mount, cap_xattr, cap_data.as_bytes(), XattrOp::Create)
                .expect("set_xattr");

            let mut creds = (*current_task.current_creds()).as_ref().clone();
            creds.cap_effective &= !CAP_FSETID;
            current_task.set_creds(creds);

            let assert_privileges_present = || {
                assert!(!file.node().has_no_privileges());
                let mode = file.node().info().mode;
                assert!(mode.contains(FileMode::ISUID));
                assert!(mode.contains(FileMode::ISGID));
                assert!(
                    file.node()
                        .get_xattr(
                            current_task,
                            &mount,
                            cap_xattr,
                            std::mem::size_of::<vfs_cap_data>(),
                        )
                        .is_ok()
                );
            };
            assert_privileges_present();

            // 0-byte async_write preserves SUID, SGID, and file capabilities.
            let (w0, w0_res) = submit_async_write(&file, current_task, None, b"");
            let _c0 = w0.expect("0-byte async_write").expect("accepted");
            ops.write_completer.lock().take().unwrap().complete(Ok(0));
            assert_eq!(*w0_res.lock(), Some(Ok(0)));
            assert_privileges_present();

            // Rejected EINVAL async_write preserves SUID, SGID, and file capabilities.
            let (we, we_res) =
                submit_async_write(&file, current_task, Some(MAX_LFS_FILESIZE), b"x");
            assert_eq!(we.unwrap_err(), errno!(EINVAL));
            assert!(we_res.lock().is_none());
            assert_privileges_present();

            // Non-empty async_write clears SUID, SGID, and file capabilities.
            let (w1, w1_res) = submit_async_write(&file, current_task, None, TEST_PAYLOAD);
            let _c1 = w1.expect("non-empty async_write").expect("accepted");
            ops.write_completer.lock().take().unwrap().complete(Ok(TEST_PAYLOAD.len()));
            assert_eq!(*w1_res.lock(), Some(Ok(TEST_PAYLOAD.len())));
            assert!(!file.node().info().mode.contains(FileMode::ISUID));
            assert!(!file.node().info().mode.contains(FileMode::ISGID));
            assert_eq!(
                file.node().get_xattr(
                    current_task,
                    &mount,
                    cap_xattr,
                    std::mem::size_of::<vfs_cap_data>(),
                ),
                Err(errno!(ENODATA)),
            );
            assert!(file.node().has_no_privileges());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_async_write_timestamp_policy() {
        struct PolicyFs {
            timestamp_policy: TimestampPolicy,
        }

        impl FileSystemOps for PolicyFs {
            fn statfs(
                &self,
                _fs: &FileSystem,
                _current_task: &CurrentTask,
            ) -> Result<statfs, Errno> {
                Ok(Default::default())
            }

            fn name(&self) -> &'static FsStr {
                "async_write_policy_fs".into()
            }

            fn timestamp_policy(&self) -> TimestampPolicy {
                self.timestamp_policy
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let sentinel_ctime = UtcInstant::from_nanos(1);
            let sentinel_mtime = UtcInstant::from_nanos(2);
            let reset_timestamps = |node: &FsNodeHandle| {
                node.update_info(|info| {
                    info.time_status_change = sentinel_ctime;
                    info.time_modify = sentinel_mtime;
                });
            };

            for timestamp_policy in [
                TimestampPolicy::VfsManaged,
                TimestampPolicy::SkipWriteUpdates,
                TimestampPolicy::FilesystemManaged,
            ] {
                let expect_update = timestamp_policy == TimestampPolicy::VfsManaged;
                let fs = FileSystem::new(
                    current_task.kernel(),
                    CacheMode::Uncached,
                    PolicyFs { timestamp_policy },
                    FileSystemOptions::default(),
                )
                .expect("create policy fs");
                let ops = TestSeeklessAsyncIoFile::new();
                let ops_for_node = Arc::clone(&ops);
                let node = fs.create_node_and_allocate_node_id(
                    SimpleFileNode::new(move |_| Ok(Arc::clone(&ops_for_node))),
                    FsNodeInfo::new(mode!(IFREG, 0o666), current_task.current_fscred()),
                );
                let file = NamespaceNode::new_anonymous_unrooted(current_task, node.clone())
                    .open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR))
                    .expect("open async node");

                // Failed async_write never updates timestamps regardless of policy.
                reset_timestamps(&node);
                let (we, we_res) = submit_async_write(&file, current_task, None, b"err");
                let _ce = we.expect("submit err").expect("supported");
                ops.write_completer.lock().take().unwrap().complete(error!(EIO));
                assert_eq!(*we_res.lock(), Some(error!(EIO)));
                {
                    let info = node.info();
                    assert_eq!(info.time_status_change, sentinel_ctime);
                    assert_eq!(info.time_modify, sentinel_mtime);
                }

                // Completed async_write updates ctime/mtime only under `VfsManaged`.
                reset_timestamps(&node);
                let (w, w_res) = submit_async_write(&file, current_task, None, TEST_PAYLOAD);
                let _c = w.expect("submit ok").expect("supported");
                ops.write_completer.lock().take().unwrap().complete(Ok(TEST_PAYLOAD.len()));
                assert_eq!(*w_res.lock(), Some(Ok(TEST_PAYLOAD.len())));
                {
                    let info = node.info();
                    assert_eq!(
                        info.time_status_change != sentinel_ctime,
                        expect_update,
                        "async_write ctime for {timestamp_policy:?}"
                    );
                    assert_eq!(
                        info.time_modify != sentinel_mtime,
                        expect_update,
                        "async_write mtime for {timestamp_policy:?}"
                    );
                    if expect_update {
                        assert_eq!(info.time_status_change, info.time_modify);
                    }
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_figetbsz_overflow_and_non_file_dispatch() {
        spawn_kernel_and_run(async |current_task| {
            let buf_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let file = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "figetbsz_test".into(),
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    FileMode::from_bits(MODE_REGULAR_UNPRIVILEGED),
                    ResolveFlags::empty(),
                )
                .expect("open regular file");

            // Block sizes exceeding `c_int::MAX` return `EINVAL`.
            file.node().update_info(|info| info.blksize = uapi::c_int::MAX as usize + 1);
            assert_eq!(file.ioctl(&current_task, FIGETBSZ, buf_addr.into()), error!(EINVAL));

            // Non-regular, non-directory files are not handled by `default_vfs_ioctl`'s `FIGETBSZ`.
            let epoll_file = EpollFileObject::new_file(&current_task);
            assert_eq!(
                default_vfs_ioctl(&epoll_file, &current_task, FIGETBSZ, buf_addr.into()),
                Ok(None)
            );
        })
        .await;
    }
}
