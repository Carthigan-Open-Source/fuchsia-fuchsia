// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mutable_state::{state_accessor, state_implementation};
use crate::security;
use crate::task::{CurrentTask, register_delayed_release};
use crate::vfs::{FdNumber, FileHandle, FileReleaser};
use bitflags::bitflags;
use fuchsia_rcu::subtle::{RcuPtrRef, rcu_ptr_upgrade};
use fuchsia_rcu::{RcuDroppable, RcuReadScope};
use fuchsia_rcu_collections::rcu_array::RcuArray;
use linux_uapi::{FD_CLOEXEC, FIOCLEX, FIONCLEX};
use macro_rules_attribute::apply;
use smallvec::SmallVec;
use starnix_sync::{FdTableMutableStateLock, LockDepRwLock, LockGuarded, WriteProofToken};
use starnix_syscalls::SyscallResult;
use starnix_types::ownership::Releasable;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::{errno, error};
use static_assertions::const_assert;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct FdFlags: u32 {
        /// Whether the file descriptor should be closed when the process execs.
        const CLOEXEC = FD_CLOEXEC;
    }
}

impl std::convert::From<FdFlags> for SyscallResult {
    fn from(value: FdFlags) -> Self {
        value.bits().into()
    }
}

/// An identifier for an `FdTable`.
///
/// Used by flock to drop file locks when a file descriptor is closed.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct FdTableId(usize);

impl FdTableId {
    fn new(id: *const FdTable) -> Self {
        Self(id as usize)
    }

    pub fn raw(&self) -> usize {
        self.0
    }
}

/// We store the CLOEXEC bit and the address of the `FileObject` in a single `usize` so that we can
/// operate on an FdTable entry atomically. This mask is used to select the CLOEXEC bit.
const FLAGS_MASK: usize = 0x1;

/// An encoded entry in an `FdTable`.
///
/// Encodes both the `FileHandle` and the CLOEXEC bit. Can either hold an entry or be empty.
///
/// NOTE: EncodedEntries hold a raw pointer to a FileHandle, but do not control the lifetime of the
/// FileHandle. It is on the FdTable to release the FileHandles as appropriate. As such,
/// `EncodedEntries` may be dropped on rcu as dropping them requires no cleanup.
#[derive(Debug, Default, RcuDroppable)]
struct EncodedEntry {
    /// Rather than using a separate "flags" field, we encode the table entry into a single usize.
    ///
    /// If `value` is zero, the entry is empty.
    ///
    /// The lowest bit of `value` is the CLOEXEC bit.
    ///
    /// The remaining bits of `value` are a `FileHandle` converted to a raw pointer.
    ///
    /// Writers convert the `FdTableMutableState` write guard into a `WriteProofToken` because
    /// `EncodedEntry` lives on the heap inside `RcuArray`, outside `FdTable`'s struct address
    /// range checked by `mutable_state::Guard::assert_owns`.
    value: LockGuarded<AtomicUsize, FdTableMutableState>,
}

// An assert to ensure that the lowest bit of the `FileHandle` is available to store the CLOEXEC
// bit.
const_assert!(std::mem::align_of::<*const FileReleaser>() >= 1 << FLAGS_MASK);

impl EncodedEntry {
    /// Encodes a `FileHandle` and `FdFlags` into a single `usize`.
    ///
    /// The returned value holds a reference to the `FileObject` and must be released to avoid a
    /// memory leak.
    fn encode(file: FileHandle, flags: FdFlags) -> usize {
        let ptr = Arc::into_raw(file) as usize;
        let flags = (flags.bits() as usize) & FLAGS_MASK;
        ptr | flags
    }

    /// Releases the `FileHandle` for a previously encoded value.
    ///
    /// # Safety
    ///
    /// `value` must have been encoded by `Self::encode`.
    unsafe fn release(id: FdTableId, value: usize) {
        let ptr = Self::decode_ptr(value);
        if !ptr.is_null() {
            // SAFETY: The pointer is valid because it was encoded in `self.value`.
            // Concurrent `FdTable` RCU readers in `rcu_ptr_upgrade` remain safe because
            // `FileObjectState::weak_handle` holds a weak reference to this `Arc<FileReleaser>`
            // allocation and defers dropping it to RCU. See `RcuWeakFileHandle`.
            let file = unsafe { Arc::from_raw(ptr) };
            register_delayed_release(FlushedFile(file, id));
        }
    }

    /// Decodes the `FdFlags` from an encoded `usize`.
    fn decode_flags(value: usize) -> FdFlags {
        FdFlags::from_bits_truncate((value & FLAGS_MASK) as u32)
    }

    /// Decodes the `FileHandle` from an encoded `usize`.
    fn decode_ptr(value: usize) -> *const FileReleaser {
        (value & !FLAGS_MASK) as *const _
    }

    /// Creates a new `EncodedEntry` from a `FdTableEntry`.
    fn new(entry: FdTableEntry) -> Self {
        Self { value: LockGuarded::new(AtomicUsize::new(Self::encode(entry.file, entry.flags))) }
    }

    /// Whether this entry contains a valid `FileHandle`.
    fn is_some(&self) -> bool {
        let value = self.value.load(Ordering::Acquire);
        value != 0
    }

    /// Whether this entry is empty.
    fn is_none(&self) -> bool {
        !self.is_some()
    }

    /// Sets the `FdFlags` for this entry, preserving the `FileHandle`.
    fn set_flags(&self, flags: FdFlags, proof: WriteProofToken<'_, FdTableMutableState>) {
        let value = self.value.write(&proof);
        loop {
            let old_value = value.load(Ordering::Relaxed);
            assert!(old_value != 0);
            let new_value = (old_value & !FLAGS_MASK) | ((flags.bits() as usize) & FLAGS_MASK);
            if value
                .compare_exchange_weak(old_value, new_value, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    /// Sets the `FileHandle` for this entry, preserving the `FdFlags`.
    fn set_file(
        &self,
        id: FdTableId,
        file: FileHandle,
        proof: WriteProofToken<'_, FdTableMutableState>,
    ) {
        let ptr = Arc::into_raw(file) as usize;
        let value = self.value.write(&proof);
        loop {
            let old_value = value.load(Ordering::Relaxed);
            assert!(old_value != 0);
            let flags = old_value & FLAGS_MASK;
            let new_value = ptr | flags;
            if value
                .compare_exchange_weak(old_value, new_value, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                // SAFETY: The value was previously encoded by `Self::encode`.
                unsafe { Self::release(id, old_value) };
                return;
            }
        }
    }

    /// Reads the entry, returning a guard that maintains a consistent view of it.
    fn read<'a>(&self, scope: &'a RcuReadScope) -> Option<FdTableEntryGuard<'a>> {
        let value = self.value.load(Ordering::Acquire);
        if value == 0 {
            return None;
        }
        let ptr = Self::decode_ptr(value);
        let flags = Self::decode_flags(value);
        // SAFETY: The pointer is valid because it was encoded in `self.value`.
        let file = unsafe { RcuPtrRef::new(scope, ptr) };
        Some(FdTableEntryGuard { file, flags })
    }

    /// Sets the `FileHandle` and `FdFlags` for this entry.
    fn set_entry(
        &self,
        id: FdTableId,
        entry: FdTableEntry,
        proof: WriteProofToken<'_, FdTableMutableState>,
    ) -> bool {
        // SAFETY: The value is encoded by `Self::encode`.
        unsafe { self.set(id, Self::encode(entry.file, entry.flags), proof) }
    }

    /// Makes the entry empty.
    fn clear(&self, id: FdTableId, proof: WriteProofToken<'_, FdTableMutableState>) -> bool {
        // SAFETY: The value is zero.
        unsafe { self.set(id, 0, proof) }
    }

    /// Sets the value of this entry to the given value.
    ///
    /// Most clients should call `set_entry` or `clear` instead.
    ///
    /// # Safety
    ///
    /// The value must be encoded by `Self::encode` or be zero.
    unsafe fn set(
        &self,
        id: FdTableId,
        value: usize,
        proof: WriteProofToken<'_, FdTableMutableState>,
    ) -> bool {
        let old_value = self.value.write(&proof).swap(value, Ordering::AcqRel);
        if old_value != 0 {
            // SAFETY: The value was previously encoded by `Self::encode`.
            unsafe { Self::release(id, old_value) };
            true
        } else {
            false
        }
    }
}

impl Clone for EncodedEntry {
    fn clone(&self) -> Self {
        Self { value: LockGuarded::new(AtomicUsize::new(self.value.load(Ordering::Relaxed))) }
    }
}

/// An entry in the `FdTable`.
#[derive(Debug, Clone)]
struct FdTableEntry {
    /// The file handle.
    file: FileHandle,

    /// The flags associated with the file handle.
    flags: FdFlags,
}

/// A guard for reading an `FdTableEntry`.
///
/// This provides memory-safe access to decoded `FdTableEntry` data, which is guarded by RCU.
struct FdTableEntryGuard<'a> {
    /// The pointer to the file handle.
    file: RcuPtrRef<'a, FileReleaser>,

    /// The flags associated with the file handle.
    flags: FdFlags,
}

impl<'a> FdTableEntryGuard<'a> {
    fn flags(&self) -> FdFlags {
        self.flags
    }

    /// Acquire a strong reference to the file handle if it is still alive.
    fn to_handle(&self) -> Option<FileHandle> {
        // SAFETY: We can pass `self.file` to `rcu_ptr_upgrade` because it was obtained from
        // `Arc::into_raw` via `EncodedEntry::encode` and `EncodedEntry::decode_ptr`.
        unsafe { rcu_ptr_upgrade(self.file) }
    }

    /// Upgrade this guard to a full `FdTableEntry` independent of the guard lifetime.
    fn to_entry(&self) -> Option<FdTableEntry> {
        self.to_handle().map(|file| FdTableEntry { file, flags: self.flags })
    }
}

/// A `FileHandle` that has been closed and is waiting to be flushed.
struct FlushedFile(FileHandle, FdTableId);

impl Releasable for FlushedFile {
    type Context<'a> = &'a CurrentTask;
    fn release<'a>(self, context: Self::Context<'a>) {
        let current_task = context;
        let FlushedFile(file, id) = self;
        file.flush(current_task, id);
        // We are already inside `DelayedReleaser::apply`. If this was the last `FileHandle`
        // reference, release the `FileObject` inline instead of dropping `FileReleaser` and
        // boxing it for a second `DelayedReleaser` pass.
        let raw = Arc::as_ptr(&file);
        if let Some(releaser) = Arc::into_inner(file) {
            // `releaser` owns `weak_handle`, which keeps the allocation at `raw` alive (with
            // strong count 0) for concurrent `FdTable` RCU readers until it is dropped on RCU.
            debug_assert!(std::ptr::eq(releaser.weak_handle().as_ptr(), raw));
            releaser.release(current_task);
        }
    }
}

/// A read-only view of an `FdTable`.
///
/// When reading an `FdTable`, we use an `FdTableView` to have a coherent view of the table even
/// though the table can be modified by other threads concurrently.
///
/// The actual entries in the slice can still be modified by other threads. However, the view
/// provided by the `FdTableView` is protected by an RCU read lock.
struct FdTableView<'a> {
    /// The entries in the table.
    slice: &'a [EncodedEntry],
}

impl<'a> FdTableView<'a> {
    /// Returns the number of entries in the table.
    fn len(&self) -> usize {
        self.slice.len()
    }

    /// Whether the view contains a given `FdNumber`.
    fn is_some(&self, fd: FdNumber) -> bool {
        self.slice.get(fd.raw() as usize).map_or(false, |entry| entry.is_some())
    }

    /// Whether the view does not contain a given `FdNumber`.
    fn is_none(&self, fd: FdNumber) -> bool {
        !self.is_some(fd)
    }

    /// Returns the `FileHandle` for a given `FdNumber`, if any.
    fn get_file(&self, scope: &RcuReadScope, fd: FdNumber) -> Option<FileHandle> {
        self.slice
            .get(fd.raw() as usize)
            .and_then(|entry| entry.read(scope))
            .and_then(|guard| guard.to_handle())
    }

    /// Returns the `FdTableEntry` for a given `FdNumber`, if any.
    fn get_entry(&self, scope: &RcuReadScope, fd: FdNumber) -> Option<FdTableEntry> {
        self.slice
            .get(fd.raw() as usize)
            .and_then(|entry| entry.read(scope))
            .and_then(|guard| guard.to_entry())
    }
}

#[derive(Debug)]
pub struct FdTableMutableState {
    /// The number of shared references to this table.
    ///
    /// If the value is 0, the table is read-only and empty.
    pub share_count: usize,

    /// The next available `FdNumber`.
    pub next_fd: FdNumber,

    /// File descriptors reserved by in-flight operations (such as `CLONE_PIDFD`) before a
    /// `FileHandle` is installed. Invisible to RCU readers and skipped by FD allocation.
    reserved_fds: SmallVec<[FdNumber; 4]>,
}

#[apply(state_implementation!)]
impl FdTableMutableState<Base = FdTable> {
    /// Increases the share count for this `FdTable`.
    fn share(&mut self) {
        assert!(self.share_count > 0, "Cannot share unshared table");
        self.share_count += 1;
    }

    /// Decreases the share count for this `FdTable`. The table is cleared when the count reaches
    /// zero.
    fn unshare(&mut self) {
        if self.share_count > 0 {
            self.share_count -= 1;
            if self.share_count == 0 {
                self.clear();
            }
        }
    }

    /// Creates a snapshot of the table with the same files but a separate share count.
    fn fork(&self) -> FdTable {
        let scope = RcuReadScope::new();
        let view = self.base.read_entries(&scope);
        let trimmed_len = view.slice.iter().rposition(|e| e.is_some()).map_or(0, |i| i + 1);
        let mut new_entries = Vec::with_capacity(trimmed_len);
        for entry in &view.slice[..trimmed_len] {
            if let Some(guard) = entry.read(&scope) {
                if let Some(fd_entry) = guard.to_entry() {
                    new_entries.push(EncodedEntry::new(fd_entry));
                    continue;
                }
            }
            new_entries.push(EncodedEntry::default());
        }
        let next_fd = self.reserved_fds.iter().copied().fold(self.next_fd, Ord::min);
        FdTable {
            entries: LockGuarded::new(RcuArray::from(new_entries)),
            mutable_state: LockDepRwLock::new(FdTableMutableState {
                share_count: 1,
                next_fd,
                reserved_fds: SmallVec::new(),
            }),
        }
    }

    /// The lowest available `FdNumber`.
    fn next_fd(&self) -> FdNumber {
        self.next_fd
    }

    /// Recalculates the lowest available FD >= minfd based on the contents of the map.
    fn calculate_lowest_available_fd(&self, view: &FdTableView<'_>, minfd: &FdNumber) -> FdNumber {
        let mut fd: FdNumber = *minfd;
        while view.is_some(fd) || self.reserved_fds.contains(&fd) {
            fd = FdNumber::from_raw(fd.raw() + 1);
        }
        fd
    }

    // Returns the (possibly memoized) lowest available FD >= minfd in this map.
    fn get_lowest_available_fd(&self, scope: &RcuReadScope, minfd: FdNumber) -> FdNumber {
        if minfd > self.next_fd {
            let view = self.base.read_entries(scope);
            return self.calculate_lowest_available_fd(&view, &minfd);
        }
        self.next_fd
    }

    /// Returns the `FileHandle` for a given `FdNumber`, if any.
    fn get_file(&self, scope: &RcuReadScope, fd: FdNumber) -> Option<FileHandle> {
        self.base.read_entries(scope).get_file(scope, fd)
    }

    /// Validates `fd` against `rlimit`, ensures `entries` has a slot for it, advances `next_fd` if
    /// `fd` claims it, and returns an up-to-date view.
    fn prepare_slot<'a>(
        &mut self,
        scope: &'a RcuReadScope,
        fd: FdNumber,
        rlimit: u64,
    ) -> Result<FdTableView<'a>, Errno> {
        let raw_fd = fd.raw();
        if raw_fd < 0 {
            return error!(EBADF);
        }
        if raw_fd as u64 >= rlimit {
            return error!(EMFILE);
        }
        if self.reserved_fds.contains(&fd) {
            return error!(EBUSY);
        }
        let raw_fd = raw_fd as usize;
        let mut view = self.base.read_entries(scope);
        if view.len() <= raw_fd {
            // SAFETY: `self` is the write guard for `self.base`'s mutable state, which serializes
            // updates to `self.base.entries`, and we hold it exclusively via `&mut self`.
            unsafe { self.base.entries.write(self).ensure_at_least(raw_fd + 1) };
            view = self.base.read_entries(scope);
        }
        if fd == self.next_fd {
            self.next_fd =
                self.calculate_lowest_available_fd(&view, &FdNumber::from_raw(fd.raw() + 1));
        }
        Ok(view)
    }

    /// Inserts a new entry into the `FdTable`.
    ///
    /// Returns whether the `FdTable` previously contained an entry for the given `FdNumber`.
    fn insert_entry(
        &mut self,
        scope: &RcuReadScope,
        fd: FdNumber,
        rlimit: u64,
        entry: FdTableEntry,
    ) -> Result<bool, Errno> {
        let view = self.prepare_slot(scope, fd, rlimit)?;
        let id = self.base.id();
        Ok(view.slice[fd.raw() as usize].set_entry(id, entry, WriteProofToken::from(&*self)))
    }

    /// Removes an entry from the `FdTable`.
    ///
    /// Returns whether the `FdTable` previously contained an entry for the given `FdNumber`.
    fn remove_entry(&mut self, scope: &RcuReadScope, fd: &FdNumber) -> bool {
        let raw_fd = fd.raw() as usize;
        let view = self.base.read_entries(scope);
        if raw_fd >= view.len() {
            return false;
        }
        let id = self.base.id();
        let removed = view.slice[raw_fd].clear(id, WriteProofToken::from(&*self));
        if removed && raw_fd < self.next_fd.raw() as usize {
            self.next_fd = *fd;
        }
        removed
    }

    /// Sets the flags for a given `FdNumber`.
    ///
    /// Returns `Errno` if the `FdTable` does not contain an entry for the given `FdNumber`.
    fn set_fd_flags(
        &mut self,
        scope: &RcuReadScope,
        fd: FdNumber,
        flags: FdFlags,
    ) -> Result<(), Errno> {
        let view = self.base.read_entries(scope);
        if view.is_none(fd) {
            return error!(EBADF);
        }
        let raw_fd = fd.raw() as usize;
        view.slice[raw_fd].set_flags(flags, WriteProofToken::from(&*self));
        Ok(())
    }

    /// Removes `fd` from the set of reserved file descriptors.
    ///
    /// Panics if `fd` is not currently reserved.
    fn remove_reserved(&mut self, fd: FdNumber) {
        let pos =
            self.reserved_fds.iter().position(|&f| f == fd).expect("reserved fd must be present");
        self.reserved_fds.swap_remove(pos);
    }

    /// Retains only the entries for which the given predicate returns `true`.
    ///
    /// The predicate is called with the `FdNumber` and a mutable reference to the `FdFlags` for
    /// each entry in the `FdTable`. If the predicate returns `false`, the entry is removed from
    /// the `FdTable`. Otherwise, the `FdFlags` are updated to the value modified by the predicate.
    fn retain<F>(&mut self, scope: &RcuReadScope, mut predicate: F)
    where
        F: FnMut(FdNumber, &mut FdFlags) -> bool,
    {
        let id = self.base.id();
        let view = self.base.read_entries(scope);
        let proof = WriteProofToken::from(&*self);
        for (index, encoded_entry) in view.slice.iter().enumerate() {
            let fd = FdNumber::from_raw(index as i32);
            if let Some(guard) = encoded_entry.read(scope) {
                let mut modified_flags = guard.flags();
                if !predicate(fd, &mut modified_flags) {
                    encoded_entry.clear(id, proof);
                } else if modified_flags != guard.flags() {
                    encoded_entry.set_flags(modified_flags, proof);
                }
            }
        }
        self.next_fd = self.calculate_lowest_available_fd(&view, &FdNumber::from_raw(0));
    }

    /// Retain none of the entries in the table.
    fn clear(&mut self) {
        self.retain(&RcuReadScope::new(), |_, _| false);
    }

    /// Replaces the `FileHandle` for each entry in the `FdTable` with the result of the given
    /// predicate.
    ///
    /// The predicate is called with the `FileHandle` for each entry in the `FdTable`. If the
    /// predicate returns `Some(file)`, the entry is updated with the new `FileHandle`. Otherwise,
    /// the entry is left unchanged.
    fn remap<F>(&mut self, scope: &RcuReadScope, predicate: F)
    where
        F: Fn(&FileHandle) -> Option<FileHandle>,
    {
        let id = self.base.id();
        let view = self.base.read_entries(scope);
        let proof = WriteProofToken::from(&*self);
        for encoded_entry in view.slice.iter() {
            if let Some(guard) = encoded_entry.read(scope) {
                if let Some(file) = guard.to_handle() {
                    if let Some(replacement_file) = predicate(&file) {
                        encoded_entry.set_file(id, replacement_file, proof);
                    }
                }
            }
        }
    }
}

/// A reserved file descriptor slot in an [`FdTable`] that has not yet been populated.
///
/// Both [`ReservedFd::install()`] and [`Drop`] acquire the [`FdTable`] write lock
/// (`FdTableMutableStateLock`). Callers must not hold locks that cannot precede
/// `FdTableMutableStateLock` when installing or dropping a `ReservedFd` (including on
/// early-return drop paths).
#[derive(Debug)]
pub struct ReservedFd {
    table: Arc<FdTable>,
    fd: FdNumber,
    installed: bool,
}

impl ReservedFd {
    /// Returns the reserved file descriptor number.
    pub fn fd(&self) -> FdNumber {
        self.fd
    }

    /// Populates the reserved slot with `file` and `flags` and makes it visible to readers.
    pub fn install(mut self, file: FileHandle, flags: FdFlags) {
        self.installed = true;
        let Ok(mut state) = self.table.write_active() else {
            return;
        };
        let scope = RcuReadScope::new();
        state.remove_reserved(self.fd);
        let view = self.table.read_entries(&scope);
        let id = self.table.id();
        let existing_entry = view.slice[self.fd.raw() as usize].set_entry(
            id,
            FdTableEntry { file, flags },
            WriteProofToken::from(&state),
        );
        assert!(!existing_entry);
    }
}

impl Drop for ReservedFd {
    fn drop(&mut self) {
        if self.installed {
            return;
        }
        let Ok(mut state) = self.table.write_active() else {
            return;
        };
        state.remove_reserved(self.fd);
        if self.fd < state.next_fd {
            state.next_fd = self.fd;
        }
    }
}

/// A file descriptor table which is shared between tasks.
///
/// # Thread Safety
///
/// The table supports concurrent, lock-free reads via RCU. Writers serialize on the share count
/// mutex independently from readers.
#[derive(Debug)]
pub struct FdTable {
    /// The entries of the `FdTable`.
    entries: LockGuarded<RcuArray<EncodedEntry>, FdTableMutableState>,

    /// The mutable state of the `FdTable`.
    mutable_state: LockDepRwLock<FdTableMutableState, FdTableMutableStateLock>,
}

impl Default for FdTable {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            mutable_state: LockDepRwLock::new(FdTableMutableState {
                share_count: 1,
                next_fd: FdNumber::from_raw(0),
                reserved_fds: SmallVec::new(),
            }),
        }
    }
}

impl Clone for FdTable {
    fn clone(&self) -> Self {
        self.read().fork()
    }
}

impl Drop for FdTable {
    fn drop(&mut self) {
        let scope = RcuReadScope::new();
        let view = self.read_entries(&scope);
        for entry in view.slice.iter() {
            assert!(entry.is_none());
        }
    }
}

impl FdTable {
    /// Returns the `FdTableId` of the `FdTable`.
    pub fn id(&self) -> FdTableId {
        FdTableId::new(self as *const Self)
    }

    /// Returns a `FdTableView` that provides read-only access to the state of the `FdTable`.
    fn read_entries<'a>(&self, scope: &'a RcuReadScope) -> FdTableView<'a> {
        let slice = self.entries.as_slice(scope);
        FdTableView { slice }
    }

    /// Returns new unshared `FdTable` that is a snapshot of the state of the `FdTable`.
    pub fn fork(&self) -> Arc<Self> {
        Arc::new(self.read().fork())
    }

    /// Trims close-on-exec file descriptors from the table.
    pub fn exec(&self) {
        self.retain(|_fd, flags| !flags.contains(FdFlags::CLOEXEC));
    }

    /// Inserts a file descriptor into the table.
    pub fn insert(
        &self,
        current_task: &CurrentTask,
        fd: FdNumber,
        file: FileHandle,
    ) -> Result<(), Errno> {
        let flags = FdFlags::empty();
        let rlimit = current_task.thread_group().get_rlimit(Resource::NOFILE);
        let mut state = self.write_active()?;
        state.insert_entry(&RcuReadScope::new(), fd, rlimit, FdTableEntry { file, flags })?;
        Ok(())
    }

    /// Reserves the next available file descriptor slot without publishing a `FileHandle` yet.
    ///
    /// Other threads sharing this `FdTable` cannot observe or allocate the reserved fd until
    /// [`ReservedFd::install()`] is called. Dropping the returned [`ReservedFd`] without
    /// installing releases the reservation.
    pub fn reserve(self: &Arc<Self>, current_task: &CurrentTask) -> Result<ReservedFd, Errno> {
        let rlimit = current_task.thread_group().get_rlimit(Resource::NOFILE);
        let mut state = self.write_active()?;
        let fd = state.next_fd();
        state.prepare_slot(&RcuReadScope::new(), fd, rlimit)?;
        state.reserved_fds.push(fd);
        Ok(ReservedFd { table: Arc::clone(self), fd, installed: false })
    }

    /// Adds a file descriptor to the table.
    ///
    /// The file descriptor will be assigned the next available number.
    ///
    /// Returns the assigned file descriptor number.
    ///
    /// This function is the most common way to add a file descriptor to the table.
    pub fn add(
        &self,
        current_task: &CurrentTask,
        file: FileHandle,
        flags: FdFlags,
    ) -> Result<FdNumber, Errno> {
        let rlimit = current_task.thread_group().get_rlimit(Resource::NOFILE);
        let mut state = self.write_active()?;
        let fd = state.next_fd();
        state.insert_entry(&RcuReadScope::new(), fd, rlimit, FdTableEntry { file, flags })?;
        Ok(fd)
    }

    /// Duplicates a file descriptor.
    ///
    /// If `target` is `TargetFdNumber::Minimum`, a new `FdNumber` is allocated. Returns the new
    /// `FdNumber`.
    pub fn duplicate(
        &self,
        current_task: &CurrentTask,
        oldfd: FdNumber,
        target: TargetFdNumber,
        flags: FdFlags,
    ) -> Result<FdNumber, Errno> {
        let rlimit = current_task.thread_group().get_rlimit(Resource::NOFILE);
        let mut state = self.write_active()?;
        let scope = RcuReadScope::new();
        let file = state.get_file(&scope, oldfd).ok_or_else(|| errno!(EBADF))?;

        let fd = match target {
            TargetFdNumber::Specific(fd) => {
                // We need to check the rlimit before we remove the entry from state
                // because we cannot error out after removing the entry.
                if fd.raw() as u64 >= rlimit {
                    // ltp_dup201 shows that we're supposed to return EBADF in this
                    // situation, instead of EMFILE, which is what we normally return
                    // when we're past the rlimit.
                    return error!(EBADF);
                }
                state.remove_entry(&scope, &fd);
                fd
            }
            TargetFdNumber::Minimum(fd) => state.get_lowest_available_fd(&scope, fd),
            TargetFdNumber::Default => state.get_lowest_available_fd(&scope, FdNumber::from_raw(0)),
        };
        let existing_entry =
            state.insert_entry(&scope, fd, rlimit, FdTableEntry { file, flags })?;
        assert!(!existing_entry);
        Ok(fd)
    }

    /// Returns the file handle associated with the given file descriptor.
    ///
    /// Returns the file handle even if the file was opened with `O_PATH`.
    ///
    /// This operation is uncommon. Most clients should use `get` instead, which fails if the file
    /// was opened with `O_PATH`.
    pub fn get_allowing_opath(&self, fd: FdNumber) -> Result<FileHandle, Errno> {
        self.get_allowing_opath_with_flags(fd).map(|(file, _flags)| file)
    }

    /// Returns the file handle and flags associated with the given file descriptor.
    ///
    /// Returns the file handle even if the file was opened with `O_PATH`.
    ///
    /// This operation is uncommon. Most clients should use `get` instead, which fails if the file
    /// was opened with `O_PATH`.
    pub fn get_allowing_opath_with_flags(
        &self,
        fd: FdNumber,
    ) -> Result<(FileHandle, FdFlags), Errno> {
        let scope = RcuReadScope::new();
        let view = self.read_entries(&scope);
        view.get_entry(&scope, fd)
            .map(|entry| (entry.file, entry.flags))
            .ok_or_else(|| errno!(EBADF))
    }

    /// Returns the file handle associated with the given file descriptor.
    ///
    /// This operation fails if the file was opened with `O_PATH`.
    pub fn get(&self, fd: FdNumber) -> Result<FileHandle, Errno> {
        let file = self.get_allowing_opath(fd)?;
        if file.flags().contains(OpenFlags::PATH) {
            return error!(EBADF);
        }
        Ok(file)
    }

    /// Closes the file descriptor associated with the given file descriptor.
    ///
    /// This operation fails if the file descriptor is not valid.
    pub fn close(&self, fd: FdNumber) -> Result<(), Errno> {
        let mut state = self.write_active()?;
        let scope = RcuReadScope::new();
        if state.remove_entry(&scope, &fd) { Ok(()) } else { error!(EBADF) }
    }

    /// Returns the flags associated with the given file descriptor.
    ///
    /// Returns the flags even if the file was opened with `O_PATH`.
    pub fn get_fd_flags_allowing_opath(&self, fd: FdNumber) -> Result<FdFlags, Errno> {
        self.get_allowing_opath_with_flags(fd).map(|(_file, flags)| flags)
    }

    /// Updates the flags of the specified FD with the `request`ed change.
    ///
    /// This operation fails if the file descriptor was opened with `O_PATH` or is not valid.
    pub fn ioctl_fd_flags(
        &self,
        current_task: &CurrentTask,
        fd: FdNumber,
        request: u32,
    ) -> Result<(), Errno> {
        let mut state = self.write_active()?;
        let scope = RcuReadScope::new();
        let file = state.get_file(&scope, fd).ok_or_else(|| errno!(EBADF))?;
        if file.flags().contains(OpenFlags::PATH) {
            return error!(EBADF);
        }
        let flags = match request {
            FIOCLEX => FdFlags::CLOEXEC,
            FIONCLEX => FdFlags::empty(),
            _ => {
                return error!(EINVAL);
            }
        };
        security::check_file_ioctl_access(current_task, &file, request)?;
        state.set_fd_flags(&scope, fd, flags)
    }

    /// Sets the flags associated with the given file descriptor.
    ///
    /// This operation fails if the file descriptor is not valid.
    pub fn set_fd_flags_allowing_opath(&self, fd: FdNumber, flags: FdFlags) -> Result<(), Errno> {
        let mut state = self.write_active()?;
        state.set_fd_flags(&RcuReadScope::new(), fd, flags)
    }

    /// Retains only the FDs matching the given `predicate`.
    ///
    /// The predicate is called with the `FdNumber` and a mutable reference to the `FdFlags` for
    /// each entry in the `FdTable`. If the predicate returns `false`, the entry is removed from
    /// the `FdTable`. Otherwise, the `FdFlags` are updated to the value modified by the predicate.
    pub fn retain<F>(&self, predicate: F)
    where
        F: Fn(FdNumber, &mut FdFlags) -> bool,
    {
        if let Ok(mut state) = self.write_active() {
            state.retain(&RcuReadScope::new(), predicate);
        }
    }

    /// Invokes `f` with each current file descriptor in the table.
    pub fn for_each_fd<F: FnMut(FdNumber)>(&self, mut f: F) {
        let scope = RcuReadScope::new();
        let view = self.read_entries(&scope);
        for (index, encoded_entry) in view.slice.iter().enumerate() {
            if !encoded_entry.is_none() {
                f(FdNumber::from_raw(index as i32));
            }
        }
    }

    /// Fills `batch` with open file descriptors starting at `start_fd` (inclusive), returning
    /// the number of descriptors written to `batch`.
    pub fn fill_fd_batch(&self, start_fd: usize, batch: &mut [FdNumber]) -> usize {
        if batch.is_empty() {
            return 0;
        }
        let scope = RcuReadScope::new();
        let view = self.read_entries(&scope);
        let Some(slice) = view.slice.get(start_fd..) else {
            return 0;
        };
        let mut count = 0;
        for (offset, encoded_entry) in slice.iter().enumerate() {
            if !encoded_entry.is_none() {
                batch[count] = FdNumber::from_raw((start_fd + offset) as i32);
                count += 1;
                if count == batch.len() {
                    break;
                }
            }
        }
        count
    }

    /// Returns a vector of all current file descriptors in the table.
    pub fn get_all_fds(&self) -> Vec<FdNumber> {
        let mut fds = Vec::new();
        self.for_each_fd(|fd| fds.push(fd));
        fds
    }

    /// Executes `predicate(file) => maybe_replacement` on every non-empty table entry.
    ///
    /// Replaces `file` with `replacement_file` in the table when
    /// `maybe_replacement == Some(replacement_file)`.
    pub fn remap<F: Fn(&FileHandle) -> Option<FileHandle>>(
        &self,
        _current_task: &CurrentTask,
        predicate: F,
    ) {
        if let Ok(mut state) = self.write_active() {
            state.remap(&RcuReadScope::new(), predicate);
        }
    }

    /// Returns a `FdTableWriteGuard` that provides exclusive access to the state of an active
    /// `FdTable`.
    ///
    /// # Errors
    ///
    /// Returns [`Err(ESRCH)`] if the table has no active sharers, indicating it is in the process
    /// of being destroyed.
    fn write_active(&self) -> Result<FdTableWriteGuard<'_>, Errno> {
        let state = self.write();
        if state.share_count == 0 {
            return error!(ESRCH);
        }
        Ok(state)
    }

    state_accessor!(FdTable, mutable_state);
}

/// A wrapper around `FdTable` that manages the table's logical share count.
///
/// This type represents the primary reference to the file descriptor table held by a task. Cloning
/// and dropping `SharedFdTable` increment and decrement the share count of the `FdTable`,
/// respectively. When the last `SharedFdTable` for the table is dropped, the table is cleared.
#[derive(Debug, Default)]
pub struct SharedFdTable {
    pub table: Arc<FdTable>,
}

impl Clone for SharedFdTable {
    fn clone(&self) -> Self {
        let mut state = self.table.write_active().expect("FdTable must be active");
        state.share();
        Self { table: self.table.clone() }
    }
}

impl std::ops::Deref for SharedFdTable {
    type Target = FdTable;
    fn deref(&self) -> &Self::Target {
        &self.table
    }
}

impl Drop for SharedFdTable {
    fn drop(&mut self) {
        self.table.write().unshare();
    }
}

impl SharedFdTable {
    pub fn new(table: Arc<FdTable>) -> Self {
        Self { table }
    }

    /// Replaces the wrapped table with a fork that has an independent share count.
    pub fn unshare(&mut self) {
        if let Ok(mut state) = self.table.clone().write_active() {
            if state.share_count > 1 {
                let table = Arc::new(state.fork());
                state.share_count -= 1;
                self.table = table;
            }
        }
    }
}

/// The target `FdNumber` for a duplicated file descriptor.
pub enum TargetFdNumber {
    /// The duplicated `FdNumber` will be the smallest available `FdNumber`.
    Default,

    /// The duplicated `FdNumber` should be this specific `FdNumber`.
    Specific(FdNumber),

    /// The duplicated `FdNumber` should be greater than this `FdNumber`.
    Minimum(FdNumber),
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::fs::fuchsia::SyslogFile;
    use crate::task::DelayedReleaser;
    use crate::testing::*;
    use fuchsia_rcu::rcu_synchronize;

    fn add(
        current_task: &CurrentTask,
        files: &FdTable,
        file: FileHandle,
    ) -> Result<FdNumber, Errno> {
        files.add(current_task, file, FdFlags::empty())
    }

    #[::fuchsia::test]
    async fn test_fd_table_install() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            assert_eq!(fd0.raw(), 0);
            let fd1 = add(&current_task, &files, file.clone()).unwrap();
            assert_eq!(fd1.raw(), 1);

            assert!(Arc::ptr_eq(&files.get(fd0).unwrap(), &file));
            assert!(Arc::ptr_eq(&files.get(fd1).unwrap(), &file));
            assert_eq!(files.get(FdNumber::from_raw(fd1.raw() + 1)).map(|_| ()), error!(EBADF));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_fork() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file).unwrap();
            let fd2 = FdNumber::from_raw(2);

            let forked = SharedFdTable::new(files.fork());

            assert_eq!(
                Arc::as_ptr(&files.get(fd0).unwrap()),
                Arc::as_ptr(&forked.get(fd0).unwrap())
            );
            assert_eq!(
                Arc::as_ptr(&files.get(fd1).unwrap()),
                Arc::as_ptr(&forked.get(fd1).unwrap())
            );
            assert!(files.get(fd2).is_err());
            assert!(forked.get(fd2).is_err());

            files.set_fd_flags_allowing_opath(fd0, FdFlags::CLOEXEC).unwrap();
            assert_eq!(FdFlags::CLOEXEC, files.get_fd_flags_allowing_opath(fd0).unwrap());
            assert_ne!(FdFlags::CLOEXEC, forked.get_fd_flags_allowing_opath(fd0).unwrap());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_exec() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file).unwrap();

            files.set_fd_flags_allowing_opath(fd0, FdFlags::CLOEXEC).unwrap();

            assert!(files.get(fd0).is_ok());
            assert!(files.get(fd1).is_ok());

            files.exec();

            assert!(files.get(fd0).is_err());
            assert!(files.get(fd1).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_pack_values() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            // Add two FDs.
            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file.clone()).unwrap();
            assert_eq!(fd0.raw(), 0);
            assert_eq!(fd1.raw(), 1);

            // Close FD 0
            assert!(files.close(fd0).is_ok());
            assert!(files.close(fd0).is_err());
            // Now it's gone.
            assert!(files.get(fd0).is_err());

            // The next FD we insert fills in the hole we created.
            let another_fd = add(&current_task, &files, file).unwrap();
            assert_eq!(another_fd.raw(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_shared_release() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd = add(&current_task, &files, file).unwrap();
            assert_eq!(files.get_all_fds(), vec![fd]);

            let shared_files = files.clone();
            assert_eq!(shared_files.get_all_fds(), vec![fd]);

            // Release the original files. Since `shared_files` holds a shared reference, the table
            // should not be cleared.
            drop(files);
            assert_eq!(shared_files.get_all_fds(), vec![fd]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_mutate_after_clear() {
        spawn_kernel_and_run(async |current_task| {
            let shared_files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            // Clone the underlying FdTable. This does not increment the share_count, but it does
            // increment the Arc reference count.
            let fd_table_clone = shared_files.table.clone();

            // Drop the SharedFdTable. This decrements share_count to 0, triggering a table clear.
            drop(shared_files);

            // Now attempt to add a file to the cloned FdTable. It should fail with ESRCH.
            let result = fd_table_clone.add(&current_task, file, FdFlags::empty());
            assert_eq!(result.map(|_| ()), error!(ESRCH));

            // When fd_table_clone is dropped, it should not panic because the above add() call
            // failed to insert an entry.
            drop(fd_table_clone);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_for_each_fd() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file1 = SyslogFile::new_file(&current_task);
            let file2 = SyslogFile::new_file(&current_task);

            let fd1 = add(&current_task, &files, file1).unwrap();
            let fd2 = add(&current_task, &files, file2).unwrap();

            let mut visited = Vec::new();
            files.for_each_fd(|fd| visited.push(fd));
            assert_eq!(visited, vec![fd1, fd2]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_fill_fd_batch() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file.clone()).unwrap();
            let fd2 = add(&current_task, &files, file.clone()).unwrap();
            let fd3 = add(&current_task, &files, file).unwrap();
            files.close(fd1).unwrap();

            let mut batch = [FdNumber::from_raw(0); 2];
            assert_eq!(files.fill_fd_batch(0, &mut batch), 2);
            assert_eq!(batch, [fd0, fd2]);

            let next_start = batch[1].raw() as usize + 1;
            assert_eq!(files.fill_fd_batch(next_start, &mut batch), 1);
            assert_eq!(batch[0], fd3);

            let after_last = batch[0].raw() as usize + 1;
            assert_eq!(files.fill_fd_batch(after_last, &mut batch), 0);
            assert_eq!(files.fill_fd_batch(100, &mut batch), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_close_rcu_guard_upgrade() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);
            let fd = add(&current_task, &files, file).unwrap();

            // Hold an RCU read guard across close() and DelayedReleaser::apply() to verify that
            // the underlying Arc<FileReleaser> allocation remains valid (and un-upgradable)
            // after unique FileObject inline release.
            {
                let scope = RcuReadScope::new();
                let view = files.read_entries(&scope);
                let guard = view.slice[fd.raw() as usize].read(&scope).unwrap();
                assert!(guard.to_handle().is_some());

                assert!(files.close(fd).is_ok());
                DelayedReleaser::default().apply(&current_task);

                assert!(guard.to_handle().is_none());
            }
            rcu_synchronize();

            // Also cover the non-unique FlushedFile path (Arc::into_inner -> None), where a
            // cloned FileHandle outlives close() + FlushedFile::release and drops later via
            // FileReleaser::drop -> DelayedReleaser::apply -> RcuWeakFileHandle::drop.
            let shared_file = SyslogFile::new_file(&current_task);
            let shared_fd0 = add(&current_task, &files, shared_file.clone()).unwrap();
            let shared_fd1 = add(&current_task, &files, shared_file.clone()).unwrap();

            assert!(files.close(shared_fd0).is_ok());
            DelayedReleaser::default().apply(&current_task);
            rcu_synchronize();

            {
                let scope = RcuReadScope::new();
                let view = files.read_entries(&scope);
                let shared_guard = view.slice[shared_fd1.raw() as usize].read(&scope).unwrap();
                assert!(shared_guard.to_handle().is_some());

                assert!(files.close(shared_fd1).is_ok());
                DelayedReleaser::default().apply(&current_task);
                assert!(shared_guard.to_handle().is_some());

                drop(shared_file);
                DelayedReleaser::default().apply(&current_task);
                assert!(shared_guard.to_handle().is_none());
            }
            rcu_synchronize();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_fork_trims_trailing_closed_fds() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file.clone()).unwrap();
            let high_fd = FdNumber::from_raw(128);
            files.insert(&current_task, high_fd, file.clone()).unwrap();
            files.close(high_fd).unwrap();

            {
                let scope = RcuReadScope::new();
                assert!(files.read_entries(&scope).len() > 128);
            }

            let forked = SharedFdTable::new(files.fork());
            {
                let scope = RcuReadScope::new();
                assert_eq!(forked.read_entries(&scope).len(), 2);
            }
            assert!(forked.get(fd0).is_ok());
            assert!(forked.get(fd1).is_ok());
            assert_eq!(forked.get(high_fd).map(|_| ()), error!(EBADF));

            let fd2 = add(&current_task, &forked, file).unwrap();
            assert_eq!(fd2.raw(), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_fork_preserves_interior_closed_slot() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let fd1 = add(&current_task, &files, file.clone()).unwrap();
            let fd2 = add(&current_task, &files, file.clone()).unwrap();
            let high_fd = FdNumber::from_raw(128);
            files.insert(&current_task, high_fd, file.clone()).unwrap();
            files.close(high_fd).unwrap();
            files.close(fd1).unwrap();

            let forked = SharedFdTable::new(files.fork());
            {
                let scope = RcuReadScope::new();
                assert_eq!(forked.read_entries(&scope).len(), 3);
            }
            assert!(forked.get(fd0).is_ok());
            assert_eq!(forked.get(fd1).map(|_| ()), error!(EBADF));
            assert!(forked.get(fd2).is_ok());
            assert_eq!(forked.get(high_fd).map(|_| ()), error!(EBADF));

            let reused_fd = add(&current_task, &forked, file).unwrap();
            assert_eq!(reused_fd.raw(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_fork_trims_to_empty_when_all_fds_closed() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let fd0 = add(&current_task, &files, file.clone()).unwrap();
            let high_fd = FdNumber::from_raw(128);
            files.insert(&current_task, high_fd, file.clone()).unwrap();
            files.close(fd0).unwrap();
            files.close(high_fd).unwrap();

            {
                let scope = RcuReadScope::new();
                assert!(files.read_entries(&scope).len() > 128);
            }

            let forked = SharedFdTable::new(files.fork());
            {
                let scope = RcuReadScope::new();
                assert_eq!(forked.read_entries(&scope).len(), 0);
            }
            assert_eq!(forked.get(fd0).map(|_| ()), error!(EBADF));

            let new_fd = add(&current_task, &forked, file).unwrap();
            assert_eq!(new_fd.raw(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_visibility_and_ebusy() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let reserved = files.table.reserve(&current_task).unwrap();
            let reserved_fd = reserved.fd();

            // A reserved slot is invisible to readers, cannot be closed, and is skipped by
            // subsequent allocations.
            assert!(files.get(reserved_fd).is_err());
            assert_eq!(files.close(reserved_fd), error!(EBADF));
            let next_fd = add(&current_task, &files, file.clone()).unwrap();
            assert_ne!(next_fd, reserved_fd);

            // Specific insertion or duplication into a reserved slot fails with EBUSY.
            assert_eq!(files.insert(&current_task, reserved_fd, file.clone()), error!(EBUSY));
            assert_eq!(
                files.duplicate(
                    &current_task,
                    next_fd,
                    TargetFdNumber::Specific(reserved_fd),
                    FdFlags::empty(),
                ),
                error!(EBUSY)
            );

            // Installing populates the slot with the requested flags.
            reserved.install(file.clone(), FdFlags::CLOEXEC);
            let (installed_file, flags) = files.get_allowing_opath_with_flags(reserved_fd).unwrap();
            assert!(Arc::ptr_eq(&installed_file, &file));
            assert_eq!(flags, FdFlags::CLOEXEC);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_drop_and_multiple() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let first = files.table.reserve(&current_task).unwrap();
            let first_fd = first.fd();
            let second = files.table.reserve(&current_task).unwrap();
            let second_fd = second.fd();
            assert_ne!(first_fd, second_fd);

            // Dropping without installing makes the first slot reusable while keeping the second
            // slot reserved.
            drop(first);
            assert_eq!(files.insert(&current_task, second_fd, file.clone()), error!(EBUSY));
            let reused = files.table.reserve(&current_task).unwrap();
            assert_eq!(reused.fd(), first_fd);

            // Spilling past SmallVec's inline capacity keeps every reservation independent.
            let mut extra: Vec<_> =
                (0..4).map(|_| files.table.reserve(&current_task).unwrap()).collect();
            let removed = extra.remove(2);
            let spilled_fd = removed.fd();
            drop(removed);
            let reused_spilled = files.table.reserve(&current_task).unwrap();
            assert_eq!(reused_spilled.fd(), spilled_fd);
            drop(reused_spilled);
            drop(extra);
            drop(reused);
            drop(second);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_lowest_available_fd_skips_reserved() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let low_fd = add(&current_task, &files, file.clone()).unwrap();
            let high_reserved = files.table.reserve(&current_task).unwrap();
            let high_reserved_fd = high_reserved.fd();
            let source_fd = add(&current_task, &files, file.clone()).unwrap();
            files.close(low_fd).unwrap();

            let dup_min_fd = files
                .duplicate(
                    &current_task,
                    source_fd,
                    TargetFdNumber::Minimum(high_reserved_fd),
                    FdFlags::empty(),
                )
                .unwrap();
            assert!(dup_min_fd > high_reserved_fd);
            files.close(dup_min_fd).unwrap();

            let refilled_fd = add(&current_task, &files, file.clone()).unwrap();
            assert_eq!(refilled_fd, low_fd);
            let past_reserved_fd = add(&current_task, &files, file.clone()).unwrap();
            assert_ne!(past_reserved_fd, high_reserved_fd);

            // Dropping a higher reservation while a lower slot is open preserves the lower next_fd.
            files.close(refilled_fd).unwrap();
            drop(high_reserved);
            let reused_low_fd = add(&current_task, &files, file).unwrap();
            assert_eq!(reused_low_fd, low_fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_fork_and_retain() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let file = SyslogFile::new_file(&current_task);

            let first = files.table.reserve(&current_task).unwrap();
            let first_fd = first.fd();
            let _next_fd = add(&current_task, &files, file.clone()).unwrap();

            // `retain()` recomputes `next_fd` from 0 and still skips the reserved slot.
            files.retain(|_, _| true);
            let after_retain_fd = add(&current_task, &files, file.clone()).unwrap();
            assert_ne!(after_retain_fd, first_fd);

            // `fork()` drops all reservations and resets `next_fd` to the lowest reserved slot.
            let second = files.table.reserve(&current_task).unwrap();
            assert_ne!(second.fd(), first_fd);

            let forked = SharedFdTable::new(files.fork());
            let forked_fd = add(&current_task, &forked, file).unwrap();
            assert_eq!(forked_fd, first_fd);

            drop(second);
            drop(first);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_rlimit_nofile() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let saved_rlimit = current_task.thread_group().get_rlimit(Resource::NOFILE);

            current_task.thread_group().limits.lock().set(
                Resource::NOFILE,
                starnix_uapi::rlimit { rlim_cur: 1, rlim_max: saved_rlimit },
            );
            let first = files.table.reserve(&current_task).unwrap();
            assert_eq!(first.fd(), FdNumber::from_raw(0));
            assert_eq!(files.table.reserve(&current_task).err(), Some(errno!(EMFILE)));
            drop(first);

            current_task.thread_group().limits.lock().set(
                Resource::NOFILE,
                starnix_uapi::rlimit { rlim_cur: 0, rlim_max: saved_rlimit },
            );
            assert_eq!(files.table.reserve(&current_task).err(), Some(errno!(EMFILE)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_reserve_after_unshare() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let table = files.table.clone();
            let file = SyslogFile::new_file(&current_task);

            let reserved_to_drop = table.reserve(&current_task).unwrap();
            let reserved_to_install = table.reserve(&current_task).unwrap();
            drop(files);

            drop(reserved_to_drop);
            reserved_to_install.install(file, FdFlags::CLOEXEC);
            assert_eq!(table.reserve(&current_task).err(), Some(errno!(ESRCH)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_table_remap() {
        spawn_kernel_and_run(async |current_task| {
            let files = SharedFdTable::default();
            let replaced = SyslogFile::new_file(&current_task);
            let replacement = SyslogFile::new_file(&current_task);
            let untouched = SyslogFile::new_file(&current_task);
            let replaced_ptr = Arc::as_ptr(&replaced);
            let replaced_weak = Arc::downgrade(&replaced);

            let fd_cloexec = files.add(&current_task, replaced.clone(), FdFlags::CLOEXEC).unwrap();
            let fd_untouched =
                files.add(&current_task, untouched.clone(), FdFlags::empty()).unwrap();
            let fd_plain = files.add(&current_task, replaced, FdFlags::empty()).unwrap();

            files.remap(&current_task, |file| {
                (Arc::as_ptr(file) == replaced_ptr).then(|| replacement.clone())
            });

            let (file0, flags0) = files.get_allowing_opath_with_flags(fd_cloexec).unwrap();
            assert!(Arc::ptr_eq(&file0, &replacement));
            assert_eq!(flags0, FdFlags::CLOEXEC);

            let (file1, flags1) = files.get_allowing_opath_with_flags(fd_untouched).unwrap();
            assert!(Arc::ptr_eq(&file1, &untouched));
            assert_eq!(flags1, FdFlags::empty());

            let (file2, flags2) = files.get_allowing_opath_with_flags(fd_plain).unwrap();
            assert!(Arc::ptr_eq(&file2, &replacement));
            assert_eq!(flags2, FdFlags::empty());

            DelayedReleaser::default().apply(&current_task);
            assert!(replaced_weak.upgrade().is_none());
            rcu_synchronize();
        })
        .await;
    }
}
