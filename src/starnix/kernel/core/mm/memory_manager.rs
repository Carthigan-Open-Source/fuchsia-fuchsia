// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::barrier::{BarrierType, system_barrier};
use crate::mm::mapping::MappingBackingMemory;
use crate::mm::memory::MemoryObject;
use crate::mm::private_anonymous_memory_manager::PrivateAnonymousMemoryManager;
use crate::mm::{
    FaultRegisterMode, InflightVmsplicedPayloads, MapInfoCache, Mapping, MappingAccess,
    MappingBacking, MappingFlags, MappingMode, MappingName, MappingNameRef, MemoryAccessor,
    MlockPinFlavor, PrefetchMessage, ProtectionFlags, TaskMemoryAccessor, UserFault, VMEX_RESOURCE,
    VmsplicePayload, VmsplicePayloadSegment,
};
use crate::security;
use crate::signals::{SignalDetail, SignalInfo};
use crate::task::{
    CurrentTask, ExceptionResult, Kernel, PageFaultExceptionReport, Task,
    confirm_fs_syscall_trace_if, register_delayed_call,
};
use crate::vfs::aio::AioContext;
use crate::vfs::{FileHandle, FsString, NamespaceNode};
use anyhow::{Error, anyhow};
use bitflags::bitflags;
use crossbeam::atomic::AtomicCell;
use flyweights::FlyByteStr;
use fuchsia_rcu::RcuArc;
use linux_uapi::BUS_ADRERR;
use memory_pinning::PinnedMapping;
use range_map::RangeMap;
use smallvec::SmallVec;
use starnix_lifecycle::DropNotifier;
use starnix_logging::{CATEGORY_STARNIX_MM, impossible_error, log_error, log_warn, track_stub};
use starnix_sync::{
    LockDepMutex, LockDepReadGuard, LockDepRwLock, LockDepWriteGuard, LockFreeAtomicCell,
    LockGuarded, MemoryManagerCachedStatsLock, MemoryManagerStateLock, Unlocked, WriteProof,
    assert_lock_level,
};
use starnix_types::futex_address::FutexAddress;
use starnix_types::math::{round_down_to_system_page_size, round_up_to_system_page_size};
use starnix_types::user_buffer::{UserBuffer, UserBuffers};
use starnix_uapi::auth::CAP_IPC_LOCK;
use starnix_uapi::errors::{EPERM, Errno};
use starnix_uapi::personality::PersonalityFlags;
use starnix_uapi::range_ext::RangeExt;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::restricted_aspace::{
    RESTRICTED_ASPACE_BASE, RESTRICTED_ASPACE_HIGHEST_ADDRESS, RESTRICTED_ASPACE_RANGE,
    RESTRICTED_ASPACE_SIZE,
};
use starnix_uapi::signals::{SIGBUS, SIGSEGV};
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    MADV_COLD, MADV_COLLAPSE, MADV_DODUMP, MADV_DOFORK, MADV_DONTDUMP, MADV_DONTFORK,
    MADV_DONTNEED, MADV_DONTNEED_LOCKED, MADV_FREE, MADV_HUGEPAGE, MADV_HWPOISON, MADV_KEEPONFORK,
    MADV_MERGEABLE, MADV_NOHUGEPAGE, MADV_NORMAL, MADV_PAGEOUT, MADV_POPULATE_READ, MADV_RANDOM,
    MADV_REMOVE, MADV_SEQUENTIAL, MADV_SOFT_OFFLINE, MADV_UNMERGEABLE, MADV_WILLNEED,
    MADV_WIPEONFORK, MCL_CURRENT, MCL_FUTURE, MCL_ONFAULT, MREMAP_DONTUNMAP, MREMAP_FIXED,
    MREMAP_MAYMOVE, errno, error, from_status_like_fdio,
};
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::ops::{ControlFlow, Deref, DerefMut, Range};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use zerocopy::IntoBytes;

pub const ZX_VM_SPECIFIC_OVERWRITE: zx::VmarFlags =
    zx::VmarFlags::from_bits_retain(zx::VmarFlagsExtended::SPECIFIC_OVERWRITE.bits());

/// Initializes the usercopy utilities.
///
/// It is useful to explicitly call this so that the usercopy is initialized
/// at a known instant. For example, Starnix may want to make sure the usercopy
/// thread created to support user copying is associated to the Starnix process
/// and not a restricted-mode process.
pub fn init_usercopy() {
    // This call lazily initializes the `Usercopy` instance.
    let _ = usercopy();
}

thread_local! {
    /// The last mapping generation seen by this thread.
    /// Used to prevent infinite loops in page fault handling.
    static LAST_SEEN_MAPPING_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub const GUARD_PAGE_COUNT_FOR_GROWSDOWN_MAPPINGS: usize = 256;

#[cfg(target_arch = "x86_64")]
const ASLR_RANDOM_BITS: usize = 27;

#[cfg(target_arch = "aarch64")]
const ASLR_RANDOM_BITS: usize = 28;

#[cfg(target_arch = "riscv64")]
const ASLR_RANDOM_BITS: usize = 18;

// The biggest we expect stack to be; increase as needed
// TODO(https://fxbug.dev/571982693): Compute stack layout and growth limits from RLIMIT_STACK.
const MAX_STACK_SIZE: usize = 512 * 1024 * 1024;

// Value to report temporarily as the VM RSS HWM.
// TODO(https://fxbug.dev/396221597): Need support from the kernel to track the committed bytes high
// water mark.
const STUB_VM_RSS_HWM: usize = 2 * 1024 * 1024;

fn usercopy() -> &'static usercopy::Usercopy {
    static USERCOPY: LazyLock<usercopy::Usercopy> = LazyLock::new(|| {
        // ASUMPTION: All Starnix managed Linux processes have the same
        // restricted mode address range.
        usercopy::Usercopy::new(RESTRICTED_ASPACE_RANGE).unwrap()
    });

    LazyLock::force(&USERCOPY)
}

fn shared_aspace_range() -> Range<usize> {
    static SHARED_ASPACE_RANGE: LazyLock<Range<usize>> = LazyLock::new(|| {
        let info =
            fuchsia_runtime::vmar_root_self().info().expect("failed to query root VMAR info");
        let start = info.base.max(RESTRICTED_ASPACE_HIGHEST_ADDRESS + (*PAGE_SIZE as usize));
        let end = info.base.checked_add(info.len).expect("root VMAR range overflows usize");
        start..end
    });
    SHARED_ASPACE_RANGE.clone()
}

/// Provides an implementation for zxio's `zxio_maybe_faultable_copy` that supports
/// catching faults.
///
/// See zxio's `zxio_maybe_faultable_copy` documentation for more details.
///
/// # Safety
///
/// `ret_dest` identifies the potentially faultable buffer (`dest` when `true`, `src` when
/// `false`). When `count > 0`:
/// - The non-faultable buffer (`src` when `ret_dest` is `true`, or `dest` when `ret_dest` is
///   `false`) must be valid for `count` bytes and never fault when accessed.
/// - The potentially faultable buffer (`dest` when `ret_dest` is `true`, or `src` when `ret_dest`
///   is `false`) must be a valid, non-faulting buffer for `count` bytes if its range falls within
///   `shared_aspace_range()`. Otherwise, out-of-range or invalid addresses outside
///   `shared_aspace_range()` (and faults in restricted-mode memory) are safely caught or rejected.
#[unsafe(no_mangle)]
pub unsafe fn zxio_maybe_faultable_copy_impl(
    dest: *mut u8,
    src: *const u8,
    count: usize,
    ret_dest: bool,
) -> bool {
    if count == 0 {
        return true;
    }
    let faultable_addr = if ret_dest { dest as usize } else { src as usize };
    let Some(faultable_end) = faultable_addr.checked_add(count) else {
        return false;
    };
    let shared_range = shared_aspace_range();
    if faultable_addr >= shared_range.start && faultable_end <= shared_range.end {
        // SAFETY: `faultable_addr..faultable_end` lies in Starnix's shared/normal VMAR, so both
        // `src` and `dest` are valid, non-faulting Starnix/zxio buffers for `count` bytes per
        // `zxio_maybe_faultable_copy`'s contract.
        unsafe { std::ptr::copy(src, dest, count) };
        return true;
    }
    // SAFETY: The non-user buffer is valid for `count` bytes per our own SAFETY guarantee.
    // `raw_hermetic_copy` rejects addresses outside `RESTRICTED_ASPACE_RANGE` (including below
    // `RESTRICTED_ASPACE_BASE`, straddling `RESTRICTED_ASPACE_HIGHEST_ADDRESS`, Zircon's guard
    // page, and addresses above `shared_range.end`) by returning `0`.
    let ret = unsafe { usercopy().raw_hermetic_copy(dest, src, count, ret_dest) };
    ret == count
}

pub static PAGE_SIZE: LazyLock<u64> = LazyLock::new(|| zx::system_get_page_size() as u64);

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct MappingOptions: u32 {
      const SHARED            = 1 << 0;
      const ANONYMOUS         = 1 << 1;
      const LOWER_32BIT       = 1 << 2;
      const GROWSDOWN         = 1 << 3;
      const ELF_BINARY        = 1 << 4;
      const DONTFORK          = 1 << 5;
      const WIPEONFORK        = 1 << 6;
      const DONT_SPLIT        = 1 << 7;
      const DONT_EXPAND       = 1 << 8;
      const LAZY_PRIVATE_FILE = 1 << 9;
      const DONTDUMP          = 1 << 10;
      const NO_MAY_READ       = 1 << 11;
      const NO_MAY_WRITE      = 1 << 12;
      const NO_MAY_EXEC       = 1 << 13;
      const POPULATE          = 1 << 14;
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct MremapFlags: u32 {
        const MAYMOVE = MREMAP_MAYMOVE;
        const FIXED = MREMAP_FIXED;
        const DONTUNMAP = MREMAP_DONTUNMAP;
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct MsyncFlags: u32 {
        const ASYNC = starnix_uapi::MS_ASYNC;
        const INVALIDATE = starnix_uapi::MS_INVALIDATE;
        const SYNC = starnix_uapi::MS_SYNC;
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct MlockallFlags: u32 {
        const CURRENT = MCL_CURRENT;
        const FUTURE = MCL_FUTURE;
        const ONFAULT = MCL_ONFAULT;
    }
}

const PROGRAM_BREAK_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Eq, PartialEq)]
struct ProgramBreak {
    // These base address at which the data segment is mapped.
    base: UserAddress,

    // The current program break.
    //
    // The addresses from [base, current.round_up(*PAGE_SIZE)) are mapped into the
    // client address space from the underlying |memory|.
    current: UserAddress,
}

/// The policy about whether the address space can be dumped.
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum DumpPolicy {
    /// The address space cannot be dumped.
    ///
    /// Corresponds to SUID_DUMP_DISABLE.
    #[default]
    Disable = 0,

    /// The address space can be dumped.
    ///
    /// Corresponds to SUID_DUMP_USER.
    User = 1,
}

impl From<DumpPolicy> for i32 {
    fn from(policy: DumpPolicy) -> i32 {
        policy as i32
    }
}

impl TryFrom<i32> for DumpPolicy {
    type Error = Errno;

    fn try_from(value: i32) -> Result<Self, Errno> {
        match value {
            0 => Ok(Self::Disable),
            1 => Ok(Self::User),
            2 => {
                track_stub!(TODO("https://fxbug.dev/322873960"), "SUID_DUMP_ROOT");
                error!(EINVAL)
            }
            _ => error!(EINVAL),
        }
    }
}

static_assertions::const_assert!(AtomicCell::<DumpPolicy>::is_lock_free());

// Supported types of membarriers.
pub enum MembarrierType {
    Memory,   // MEMBARRIER_CMD_GLOBAL, etc
    SyncCore, // MEMBARRIER_CMD_..._SYNC_CORE
}

/// Tracks the types of membarriers this address space is registered to receive.
///
/// These are atomics rather than part of `MemoryManagerState` so that `membarrier(2)`, which ART
/// issues frequently (e.g. after updating JIT code), does not wait for the memory manager lock
/// while other threads map or unmap memory. A registration is never cleared for the lifetime of the
/// address space.
#[derive(Default)]
struct MembarrierRegistrations {
    memory: AtomicBool,
    sync_core: AtomicBool,
}

impl MembarrierRegistrations {
    fn flag(&self, mtype: MembarrierType) -> &AtomicBool {
        match mtype {
            MembarrierType::Memory => &self.memory,
            MembarrierType::SyncCore => &self.sync_core,
        }
    }

    /// Copies the registrations of `parent` into the registrations of an address space forked from
    /// it.
    fn inherit_from(&self, parent: &Self) {
        self.memory.store(parent.memory.load(Ordering::Acquire), Ordering::Release);
        self.sync_core.store(parent.sync_core.load(Ordering::Acquire), Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Mappings {
    /// The mappings record which object backs each address.
    map: RangeMap<UserAddress, Mapping>,

    /// Generation counter for mappings. Incremented on any modification to `mappings`.
    ///
    /// This is used to detect stale mappings in `handle_page_fault`.
    generation: u64,

    /// The cached sum of the lengths of all mapped ranges.
    total_usage: usize,

    /// The cached sum of the lengths of all `MappingFlags::GROWSDOWN` ranges.
    stack_usage: usize,

    /// The cached sum of the lengths of all `MappingFlags::LOCKED` ranges.
    locked_usage: usize,

    /// Whether `MappingMode::Lazy` entries may be stored in `map`, matching the owning
    /// `MemoryManager::has_lazy_mappings`.
    #[cfg(debug_assertions)]
    allow_lazy_mappings: bool,
}

impl Deref for Mappings {
    type Target = RangeMap<UserAddress, Mapping>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl Mappings {
    fn new(allow_lazy_mappings: bool) -> Self {
        let mut mappings = Self::default();
        mappings.set_allow_lazy_mappings(allow_lazy_mappings);
        mappings
    }

    #[inline(always)]
    fn set_allow_lazy_mappings(&mut self, _allow_lazy_mappings: bool) {
        #[cfg(debug_assertions)]
        {
            self.allow_lazy_mappings = _allow_lazy_mappings;
        }
    }

    /// Returns the total, `GROWSDOWN` and `LOCKED` lengths of the mappings in `range`.
    fn usage_in_range(&self, range: &std::ops::Range<UserAddress>) -> (usize, usize, usize) {
        self.map.range(range.clone()).fold((0, 0, 0), |(total, stack, locked), (r, m)| {
            let intersection = r.intersect(range);
            let len = intersection.end - intersection.start;
            let stack_len = if m.flags().contains(MappingFlags::GROWSDOWN) { len } else { 0 };
            let locked_len = if m.flags().contains(MappingFlags::LOCKED) { len } else { 0 };
            (total + len, stack + stack_len, locked + locked_len)
        })
    }

    pub fn insert(&mut self, range: std::ops::Range<UserAddress>, value: Mapping) -> Vec<Mapping> {
        #[cfg(debug_assertions)]
        assert!(
            value.mapping_mode() == MappingMode::Eager || self.allow_lazy_mappings,
            "cannot insert MappingMode::Lazy when MemoryManager::has_lazy_mappings is false"
        );
        self.generation = self.generation.wrapping_add(1);
        let range_len = range.end - range.start;
        let is_growsdown = value.flags().contains(MappingFlags::GROWSDOWN);
        let is_locked = value.flags().contains(MappingFlags::LOCKED);
        let (removed_len, removed_stack_len, removed_locked_len) = self.usage_in_range(&range);
        let removed = self.map.insert(range, value);
        self.total_usage = self.total_usage.saturating_add(range_len).saturating_sub(removed_len);
        let added_stack_len = if is_growsdown { range_len } else { 0 };
        self.stack_usage =
            self.stack_usage.saturating_add(added_stack_len).saturating_sub(removed_stack_len);
        let added_locked_len = if is_locked { range_len } else { 0 };
        self.locked_usage =
            self.locked_usage.saturating_add(added_locked_len).saturating_sub(removed_locked_len);
        removed
    }

    pub fn remove(&mut self, range: std::ops::Range<UserAddress>) -> Vec<Mapping> {
        self.generation = self.generation.wrapping_add(1);
        let (removed_len, removed_stack_len, removed_locked_len) = self.usage_in_range(&range);
        let removed = self.map.remove(range);
        self.total_usage = self.total_usage.saturating_sub(removed_len);
        self.stack_usage = self.stack_usage.saturating_sub(removed_stack_len);
        self.locked_usage = self.locked_usage.saturating_sub(removed_locked_len);
        removed
    }

    pub fn append_non_overlapping(
        &mut self,
        range: std::ops::Range<UserAddress>,
        value: Mapping,
    ) -> bool {
        #[cfg(debug_assertions)]
        assert!(
            value.mapping_mode() == MappingMode::Eager || self.allow_lazy_mappings,
            "cannot append MappingMode::Lazy when MemoryManager::has_lazy_mappings is false"
        );
        self.generation = self.generation.wrapping_add(1);
        let range_len = range.end - range.start;
        let is_growsdown = value.flags().contains(MappingFlags::GROWSDOWN);
        let is_locked = value.flags().contains(MappingFlags::LOCKED);
        if self.map.append_non_overlapping(range, value) {
            self.total_usage = self.total_usage.saturating_add(range_len);
            if is_growsdown {
                self.stack_usage = self.stack_usage.saturating_add(range_len);
            }
            if is_locked {
                self.locked_usage = self.locked_usage.saturating_add(range_len);
            }
            true
        } else {
            false
        }
    }

    /// Updates the mapping covering exactly `range` with `f`.
    ///
    /// `f` must not change `MappingFlags::GROWSDOWN` or `MappingFlags::LOCKED`, so that
    /// `stack_usage` and `locked_usage` stay exact. Change them with `insert()` instead.
    pub fn update_exact<F, E>(
        &mut self,
        range: &std::ops::Range<UserAddress>,
        f: F,
    ) -> Result<bool, E>
    where
        F: FnOnce(&mut Mapping) -> Result<(), E>,
    {
        self.generation = self.generation.wrapping_add(1);
        // In debug builds, check that `f` leaves the flags counted in `stack_usage` and
        // `locked_usage` alone, and does not introduce `MappingMode::Lazy` when disallowed.
        #[cfg(debug_assertions)]
        let f = {
            let allow_lazy_mappings = self.allow_lazy_mappings;
            move |mapping: &mut Mapping| {
                let counted_flags = MappingFlags::GROWSDOWN | MappingFlags::LOCKED;
                let counted_flags_before = mapping.flags() & counted_flags;
                let result = f(mapping);
                assert_eq!(mapping.flags() & counted_flags, counted_flags_before);
                assert!(
                    mapping.mapping_mode() == MappingMode::Eager || allow_lazy_mappings,
                    "cannot set MappingMode::Lazy when MemoryManager::has_lazy_mappings is false"
                );
                result
            }
        };
        self.map.update_exact(range, f)
    }
}

pub struct MemoryManagerState {
    /// The memory mappings currently used by this address space.
    pub(super) mappings: Mappings,

    /// UserFaults registered with this memory manager.
    userfaultfds: Vec<Weak<UserFault>>,

    /// Shadow mappings for mlock()'d pages.
    ///
    /// Used for MlockPinFlavor::ShadowProcess to keep track of when we need to unmap
    /// memory from the shadow process.
    shadow_mappings_for_mlock: RangeMap<UserAddress, Arc<PinnedMapping>>,

    forkable_state: MemoryManagerForkableState,
}

// `MemoryManagerState` is non-`Clone`/`Copy`/`Default`, has private fields (preventing external
// construction), and is only stored inside `MemoryManager::state`, so `&mut self` methods can
// prove write access to `LockGuarded<_, MemoryManagerState>` fields.
impl WriteProof<MemoryManagerState> for &mut MemoryManagerState {}

#[derive(Default, Clone)]
pub struct MemoryManagerForkableState {
    /// State for the brk and sbrk syscalls.
    brk: Option<ProgramBreak>,

    /// The namespace node that represents the executable associated with this task.
    executable_node: Option<NamespaceNode>,

    pub stack_start: UserAddress,
    pub auxv_start: UserAddress,
    pub auxv_end: UserAddress,
    pub argv_start: UserAddress,
    pub argv_end: UserAddress,
    pub environ_start: UserAddress,
    pub environ_end: UserAddress,

    /// Randomized regions:
    pub mmap_top: UserAddress,
    pub stack_origin: UserAddress,
    pub brk_origin: UserAddress,
}

impl Deref for MemoryManagerState {
    type Target = MemoryManagerForkableState;
    fn deref(&self) -> &Self::Target {
        &self.forkable_state
    }
}

impl DerefMut for MemoryManagerState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.forkable_state
    }
}

#[derive(Debug, Default)]
struct ReleasedMappings {
    doomed: Vec<Mapping>,
    doomed_pins: Vec<Arc<PinnedMapping>>,
    doomed_pin_map: RangeMap<UserAddress, Arc<PinnedMapping>>,
}

impl ReleasedMappings {
    fn extend(&mut self, mappings: impl IntoIterator<Item = Mapping>) {
        self.doomed.extend(mappings);
    }

    fn extend_pins(&mut self, mappings: impl IntoIterator<Item = Arc<PinnedMapping>>) {
        self.doomed_pins.extend(mappings);
    }

    fn set_pin_map(&mut self, pin_map: RangeMap<UserAddress, Arc<PinnedMapping>>) {
        debug_assert!(self.doomed_pin_map.is_empty());
        self.doomed_pin_map = pin_map;
    }

    fn is_empty(&self) -> bool {
        self.doomed.is_empty() && self.doomed_pins.is_empty() && self.doomed_pin_map.is_empty()
    }

    fn len(&self) -> usize {
        self.doomed.len() + self.doomed_pins.len() + self.doomed_pin_map.len()
    }

    fn finalize(&mut self, mm_state: LockDepWriteGuard<'_, MemoryManagerState>) {
        // Drop the state before the unmapped mappings, since dropping a mapping may acquire a lock
        // in `DirEntry`'s `drop`.
        std::mem::drop(mm_state);
        std::mem::take(&mut self.doomed);
        std::mem::take(&mut self.doomed_pins);
        std::mem::take(&mut self.doomed_pin_map);
    }
}

impl Drop for ReleasedMappings {
    fn drop(&mut self) {
        assert!(self.is_empty(), "ReleasedMappings::finalize() must be called before drop");
    }
}

fn map_in_vmar(
    vmar: &zx::Vmar,
    vmar_info: &zx::VmarInfo,
    addr: SelectedAddress,
    memory: &MemoryObject,
    memory_offset: u64,
    length: usize,
    flags: MappingFlags,
    populate: bool,
) -> Result<(), Errno> {
    let vmar_offset = addr.addr().checked_sub(vmar_info.base).ok_or_else(|| errno!(EINVAL))?;
    let vmar_extra_flags = match addr {
        SelectedAddress::Fixed(_) => zx::VmarFlags::SPECIFIC,
        SelectedAddress::FixedOverwrite(_) => ZX_VM_SPECIFIC_OVERWRITE,
    };

    if populate {
        let op = if flags.contains(MappingFlags::WRITE) {
            // Requires ZX_RIGHT_WRITEABLE which we should expect when the mapping is writeable.
            zx::VmoOp::COMMIT
        } else {
            // When we don't expect to have ZX_RIGHT_WRITEABLE, fall back to a VMO op that doesn't
            // need it.
            zx::VmoOp::PREFETCH
        };
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "MmapCommitPages");
        let _ = memory.op_range(op, memory_offset, length as u64);
        // "The mmap() call doesn't fail if the mapping cannot be populated."
    }

    let vmar_maybe_map_range = if populate && !vmar_extra_flags.contains(ZX_VM_SPECIFIC_OVERWRITE) {
        zx::VmarFlags::MAP_RANGE
    } else {
        zx::VmarFlags::empty()
    };
    let vmar_flags = flags.access_flags().to_vmar_flags()
        | zx::VmarFlags::ALLOW_FAULTS
        | vmar_extra_flags
        | vmar_maybe_map_range;

    let map_result = memory.map_in_vmar(vmar, vmar_offset.ptr(), memory_offset, length, vmar_flags);
    let mapped_addr = map_result.map_err(MemoryManager::get_errno_for_map_err)?;

    let expected_addr = addr.addr().ptr();
    debug_assert_eq!(
        mapped_addr, expected_addr,
        "Zircon mapped to a different address than requested!"
    );

    Ok(())
}

/// Advice values for `madvise(2)` that update per-mapping flags in `MemoryManagerState::mappings`
/// and therefore require holding the `MemoryManagerState` write lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MadviseFlagAdvice {
    DontFork,
    DoFork,
    WipeOnFork,
    KeepOnFork,
    DontDump,
    DoDump,
    Mergeable,
    Unmergeable,
}

/// Advice values for `madvise(2)` that only perform VMO range operations or provide paging hints
/// without modifying `MemoryManagerState::mappings`, allowing execution under a shared read lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MadviseReadOnlyAdvice {
    Normal,
    Random,
    Sequential,
    DontNeed,
    DontNeedLocked,
    WillNeed,
    Cold,
    PageOut,
    PopulateRead,
    Free,
    Remove,
    HwPoison,
    SoftOffline,
    HugePage,
    Collapse,
    NoHugePage,
    Unknown(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MadviseAdvice {
    UpdateFlags(MadviseFlagAdvice),
    /// Advice that normally executes under the `MemoryManagerState` read lock. `MADV_DONTNEED` and
    /// `MADV_FREE` escalate to the write lock when zeroing ranges overlapping a
    /// `userfaultfd`-registered mapping to serialize against concurrent population.
    ReadOnly(MadviseReadOnlyAdvice),
}

impl MadviseAdvice {
    fn from_raw(advice: u32) -> Self {
        match advice {
            MADV_DONTFORK => Self::UpdateFlags(MadviseFlagAdvice::DontFork),
            MADV_DOFORK => Self::UpdateFlags(MadviseFlagAdvice::DoFork),
            MADV_WIPEONFORK => Self::UpdateFlags(MadviseFlagAdvice::WipeOnFork),
            MADV_KEEPONFORK => Self::UpdateFlags(MadviseFlagAdvice::KeepOnFork),
            MADV_DONTDUMP => Self::UpdateFlags(MadviseFlagAdvice::DontDump),
            MADV_DODUMP => Self::UpdateFlags(MadviseFlagAdvice::DoDump),
            MADV_MERGEABLE => Self::UpdateFlags(MadviseFlagAdvice::Mergeable),
            MADV_UNMERGEABLE => Self::UpdateFlags(MadviseFlagAdvice::Unmergeable),
            MADV_NORMAL => Self::ReadOnly(MadviseReadOnlyAdvice::Normal),
            MADV_RANDOM => Self::ReadOnly(MadviseReadOnlyAdvice::Random),
            MADV_SEQUENTIAL => Self::ReadOnly(MadviseReadOnlyAdvice::Sequential),
            MADV_DONTNEED => Self::ReadOnly(MadviseReadOnlyAdvice::DontNeed),
            MADV_DONTNEED_LOCKED => Self::ReadOnly(MadviseReadOnlyAdvice::DontNeedLocked),
            MADV_WILLNEED => Self::ReadOnly(MadviseReadOnlyAdvice::WillNeed),
            MADV_COLD => Self::ReadOnly(MadviseReadOnlyAdvice::Cold),
            MADV_PAGEOUT => Self::ReadOnly(MadviseReadOnlyAdvice::PageOut),
            MADV_POPULATE_READ => Self::ReadOnly(MadviseReadOnlyAdvice::PopulateRead),
            MADV_FREE => Self::ReadOnly(MadviseReadOnlyAdvice::Free),
            MADV_REMOVE => Self::ReadOnly(MadviseReadOnlyAdvice::Remove),
            MADV_HWPOISON => Self::ReadOnly(MadviseReadOnlyAdvice::HwPoison),
            MADV_SOFT_OFFLINE => Self::ReadOnly(MadviseReadOnlyAdvice::SoftOffline),
            MADV_HUGEPAGE => Self::ReadOnly(MadviseReadOnlyAdvice::HugePage),
            MADV_COLLAPSE => Self::ReadOnly(MadviseReadOnlyAdvice::Collapse),
            MADV_NOHUGEPAGE => Self::ReadOnly(MadviseReadOnlyAdvice::NoHugePage),
            other => Self::ReadOnly(MadviseReadOnlyAdvice::Unknown(other)),
        }
    }
}

/// Controls whether [`MemoryManager::get_contiguous_mapping_memory`] accepts mappings backed by
/// [`MappingBacking::PrivateAnonymous`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrivateAnonymousBehavior {
    /// Reject [`MappingBacking::PrivateAnonymous`] mappings with `ENOTSUP`.
    Disallow,
    /// Allow [`MappingBacking::PrivateAnonymous`] mappings, returning the shared
    /// private-anonymous backing [`MemoryObject`].
    Allow,
}

/// Result of validating a contiguous mapping range for
/// [`MemoryManager::get_contiguous_mapping_memory`].
enum ContiguousMappingMemory {
    /// The range is already backed by a single contiguous memory object and needs no promotion.
    Ready(Arc<MemoryObject>, u64),
    /// One or more intersecting mappings require copy-on-write promotion or recording a private
    /// file write under the state write lock.
    NeedsPromotion,
}

/// Returns the file and the memory of `mapping`, if `mapping` is a file mapping that may be
/// executable but whose memory handle lacks `Rights::EXECUTE`.
///
/// File memory is obtained with only the rights needed by the protection requested in `mmap()`,
/// so such mappings need a new handle to be made executable with `mprotect()`.
fn file_lacking_executable_memory(mapping: &Mapping) -> Option<(&FileHandle, &Arc<MemoryObject>)> {
    let file = mapping.name().as_file()?;
    let memory = mapping.get_backing_internal().as_memory()?.memory();
    if memory.get_rights().contains(zx::Rights::EXECUTE) || !mapping.may_exec() {
        return None;
    }
    Some((file.file(), memory))
}

/// Executable memory handles probed from the files of mappings that `mprotect()` may need to make
/// executable.
///
/// Probing a file may make a synchronous FIDL call (e.g. for remote files), so it is done without
/// holding the memory manager's lock (see `MemoryManager::protect()`). Retaining the probed handle
/// lets `executable_memory_for_mapping()` reuse it when its KOID and rights match, avoiding a
/// redundant duplication and keeping cached executable handles alive across the mapping swap.
#[derive(Default)]
struct ExecutableMemoryProbes(Vec<(FileHandle, Option<Arc<MemoryObject>>)>);

impl ExecutableMemoryProbes {
    /// Returns the probed executable memory for `file`, or `None` if `file` wasn't probed or
    /// doesn't provide executable memory.
    fn probed_memory(&self, file: &FileHandle) -> Option<&Arc<MemoryObject>> {
        self.0.iter().find(|(probed, _)| Arc::ptr_eq(probed, file))?.1.as_ref()
    }

    /// Returns the files of the mappings in `range` of `state` that may need to be made
    /// executable, and weren't probed.
    fn unprobed_files(
        &self,
        state: &MemoryManagerState,
        range: Range<UserAddress>,
    ) -> Vec<FileHandle> {
        let mut files: Vec<FileHandle> = state
            .mappings
            .range(range)
            .filter_map(|(_, mapping)| file_lacking_executable_memory(mapping))
            .filter(|(file, _)| !self.0.iter().any(|(probed, _)| Arc::ptr_eq(probed, file)))
            .map(|(file, _)| file.clone())
            .collect();
        files.dedup_by(|a, b| Arc::ptr_eq(a, b));
        files
    }

    /// Probes `files`. Must not be called while holding the memory manager's lock.
    fn probe(&mut self, current_task: &CurrentTask, files: Vec<FileHandle>) {
        for file in files {
            let probed_memory = file
                .get_memory(
                    current_task,
                    /* length = */ None,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                )
                .ok();
            self.0.push((file, probed_memory));
        }
    }
}

/// Returns a handle to `memory` with `zx::Rights::EXECUTE` added to its other rights. Starnix holds
/// the VMEX resource, so it can make any VMO executable.
fn executable_memory_handle(memory: &MemoryObject) -> Result<MemoryObject, zx::Status> {
    memory
        .duplicate_handle(zx::Rights::SAME_RIGHTS)
        .and_then(|memory| memory.replace_as_executable(&VMEX_RESOURCE))
}

/// Returns an executable handle to the memory backing `mapping`, if `mapping` is a file mapping
/// that may be executable but whose memory handle lacks `zx::Rights::EXECUTE` (see
/// `file_lacking_executable_memory()`). Callers must have checked that the protection change is
/// allowed (see `Mapping::may_write()` and `security::file_mprotect()`).
///
/// Returns `EACCES` if the memory can't be made executable, e.g. because the file doesn't provide
/// executable memory.
fn executable_memory_for_mapping(
    mapping: &Mapping,
    probes: &ExecutableMemoryProbes,
) -> Result<Option<Arc<MemoryObject>>, Errno> {
    let Some((file, memory)) = file_lacking_executable_memory(mapping) else {
        return Ok(None);
    };
    // `MemoryManager::protect()` probes all the files before calling this.
    let Some(probed) = probes.probed_memory(file) else {
        return error!(EACCES);
    };
    // Reuse the probed handle directly when it backs the same VMO and adds only
    // `zx::Rights::EXECUTE`. This avoids a redundant duplication and keeps cached executable
    // handles alive across the mapping swap.
    if probed.get_koid() == memory.get_koid()
        && probed.get_rights() == (memory.get_rights() | zx::Rights::EXECUTE)
    {
        return Ok(Some(Arc::clone(probed)));
    }
    // Only `zx::Rights::EXECUTE` is added: the other rights of the handle (e.g. the lack of
    // `zx::Rights::WRITE` for shared mappings of read-only files) are preserved.
    let memory = executable_memory_handle(memory).map_err(|status| match status {
        zx::Status::NO_MEMORY => errno!(ENOMEM),
        // E.g. memory that isn't a plain VMO, like BPF ring buffers, or handles that can't be
        // duplicated.
        _ => errno!(EACCES),
    })?;
    Ok(Some(Arc::new(memory)))
}

/// Changes the protection of `range`, which must lie within `mapping`, to `prot_flags`, and
/// updates `mapping` accordingly.
///
/// Returns whether the memory backing `mapping` was replaced, in which case any mlock pin of
/// `range` must be moved to the new memory.
fn protect_mapping_range(
    mapping_context: &MappingContext,
    range: &Range<UserAddress>,
    mapping: &mut Mapping,
    prot_flags: ProtectionFlags,
    probes: &ExecutableMemoryProbes,
) -> Result<bool, Errno> {
    debug_assert!(
        !prot_flags.contains(ProtectionFlags::WRITE)
            || mapping.get_backing_internal().as_memory().is_none_or(|backing| {
                !mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
                    && backing.memory().get_rights().contains(zx::Rights::WRITE)
            })
    );

    mapping.set_flags(mapping.flags().with_access_flags(prot_flags));

    if prot_flags.contains(ProtectionFlags::EXEC) {
        if let Some(memory) = executable_memory_for_mapping(mapping, probes)? {
            // The memory currently mapped lacks `Rights::EXECUTE`, so the existing mapping can't be
            // made executable. Replace it with a mapping of the same memory through an executable
            // handle. As for the protection change, access that the memory doesn't allow is reported
            // as `EACCES`.
            mapping_context
                .replace_mapping_memory(range, mapping, memory)
                .map_err(|e| if e == EPERM { errno!(EACCES) } else { e })?;
            return Ok(true);
        }
    }

    mapping_context.protect_vmar_range(
        range.start,
        range.end - range.start,
        mapping.vmar_flags().access_flags(),
    )?;
    Ok(false)
}

/// Returns whether `mapping` is executable, or can be made executable by `mprotect()` (provided the
/// security checks allow it).
fn can_become_executable(mapping: &Mapping, probes: &ExecutableMemoryProbes) -> bool {
    if mapping.can_exec() {
        return true;
    }
    if !mapping.may_exec() {
        return false;
    }
    match mapping.get_backing_internal() {
        MappingBacking::PrivateAnonymous => true,
        MappingBacking::Memory(backing) => {
            backing.memory().get_rights().contains(zx::Rights::EXECUTE)
                || file_lacking_executable_memory(mapping)
                    .is_some_and(|(file, _)| probes.probed_memory(file).is_some())
        }
    }
}

/// Returns the protection that `mprotect()` applies to `mapping` when `prot_flags` is requested by
/// a task with `personality`.
///
/// With `READ_IMPLIES_EXEC`, `PROT_READ` implies `PROT_EXEC` (see personality(2)), for mappings
/// that can become executable. Other mappings keep the requested protection.
fn effective_prot_flags(
    mapping: &Mapping,
    prot_flags: ProtectionFlags,
    personality: PersonalityFlags,
    probes: &ExecutableMemoryProbes,
) -> ProtectionFlags {
    if prot_flags.contains(ProtectionFlags::READ)
        && personality.contains(PersonalityFlags::READ_IMPLIES_EXEC)
        && can_become_executable(mapping, probes)
    {
        prot_flags | ProtectionFlags::EXEC
    } else {
        prot_flags
    }
}

/// Target memory of `MemoryManager::snapshot_of()` for the private memory of the source with a
/// given koid.
#[derive(Default)]
struct ForkedMemory {
    /// The memory of the target, by rights of the handle. Mappings of the same memory may use
    /// handles with different rights, e.g. an ELF file mapped read-only for its `.rodata`
    /// section, and read-execute for its `.text` section.
    clones: SmallVec<[(zx::Rights, Arc<MemoryObject>); 1]>,
}

impl ForkedMemory {
    /// Returns the memory of the target for `rights`, cloning `memory` if needed.
    fn get_or_clone(
        &mut self,
        memory: &Arc<MemoryObject>,
        rights: zx::Rights,
        options: MappingOptions,
    ) -> Result<Arc<MemoryObject>, Errno> {
        if let Some((_, clone)) = self.clones.iter().find(|(r, _)| *r == rights) {
            return Ok(clone.clone());
        }
        // Parts of a mapping may use handles to the same memory that differ only by
        // `Rights::EXECUTE`, if only some of them were made executable with `mprotect()`. Keep
        // them sharing the snapshot of the memory, if it was snapshotted, as in the source.
        let snapshot = self.clones.iter().find(|(r, clone)| {
            r.symmetric_difference(rights) == zx::Rights::EXECUTE && !Arc::ptr_eq(clone, memory)
        });
        let clone = match snapshot {
            Some((_, snapshot)) if rights.contains(zx::Rights::EXECUTE) => {
                Arc::new(executable_memory_handle(snapshot).map_err(|_| errno!(ENOMEM))?)
            }
            Some((_, snapshot)) => Arc::new(
                snapshot
                    .duplicate_handle(snapshot.get_rights() - zx::Rights::EXECUTE)
                    .map_err(|_| errno!(ENOMEM))?,
            ),
            None => memory.clone_memory(rights, options)?,
        };
        self.clones.push((rights, clone.clone()));
        Ok(clone)
    }
}

impl MemoryManagerState {
    /// Returns the `[start_brk, brk)` range, if `brk` has been initialized.
    pub fn brk_range(&self) -> Option<Range<UserAddress>> {
        self.brk.as_ref().map(|brk| brk.base..brk.current)
    }

    /// Returns the total mapped virtual address space size in bytes.
    pub fn total_usage(&self) -> usize {
        self.mappings.total_usage
    }

    /// Returns the total mapped stack virtual address space size in bytes.
    pub fn stack_usage(&self) -> usize {
        self.mappings.stack_usage
    }

    /// Returns the total locked virtual address space size in bytes.
    pub fn locked_usage(&self) -> usize {
        self.mappings.locked_usage
    }

    /// Returns occupied address ranges that intersect with the given range.
    ///
    /// An address range is "occupied" if (a) there is already a mapping in that range or (b) there
    /// is a GROWSDOWN mapping <= 256 pages above that range. The 256 pages below a GROWSDOWN
    /// mapping is the "guard region." The memory manager avoids mapping memory in the guard region
    /// in some circumstances to preserve space for the GROWSDOWN mapping to grow down.
    fn get_occupied_address_ranges<'a>(
        &'a self,
        subrange: &'a Range<UserAddress>,
    ) -> impl Iterator<Item = Range<UserAddress>> + 'a {
        let query_range = subrange.start
            ..(subrange
                .end
                .saturating_add(*PAGE_SIZE as usize * GUARD_PAGE_COUNT_FOR_GROWSDOWN_MAPPINGS));
        self.mappings.range(query_range).filter_map(|(range, mapping)| {
            let occupied_range = mapping.inflate_to_include_guard_pages(range);
            if occupied_range.start < subrange.end && subrange.start < occupied_range.end {
                Some(occupied_range)
            } else {
                None
            }
        })
    }

    fn count_possible_placements(
        &self,
        length: usize,
        subrange: &Range<UserAddress>,
    ) -> Option<usize> {
        let mut occupied_ranges = self.get_occupied_address_ranges(subrange);
        let mut possible_placements = 0;
        // If the allocation is placed at the first available address, every page that is left
        // before the next mapping or the end of subrange is +1 potential placement.
        let mut first_fill_end = subrange.start.checked_add(length)?;
        while first_fill_end <= subrange.end {
            let Some(mapping) = occupied_ranges.next() else {
                possible_placements += (subrange.end - first_fill_end) / (*PAGE_SIZE as usize) + 1;
                break;
            };
            if mapping.start >= first_fill_end {
                possible_placements += (mapping.start - first_fill_end) / (*PAGE_SIZE as usize) + 1;
            }
            first_fill_end = mapping.end.checked_add(length)?;
        }
        Some(possible_placements)
    }

    fn pick_placement(
        &self,
        length: usize,
        mut chosen_placement_idx: usize,
        subrange: &Range<UserAddress>,
    ) -> Option<UserAddress> {
        let mut candidate =
            Range { start: subrange.start, end: subrange.start.checked_add(length)? };
        let mut occupied_ranges = self.get_occupied_address_ranges(subrange);
        loop {
            let Some(mapping) = occupied_ranges.next() else {
                // No more mappings: treat the rest of the index as an offset.
                let res =
                    candidate.start.checked_add(chosen_placement_idx * *PAGE_SIZE as usize)?;
                debug_assert!(res.checked_add(length)? <= subrange.end);
                return Some(res);
            };
            if mapping.start < candidate.end {
                // doesn't fit, skip
                candidate = Range { start: mapping.end, end: mapping.end.checked_add(length)? };
                continue;
            }
            let unused_space =
                (mapping.start.ptr() - candidate.end.ptr()) / (*PAGE_SIZE as usize) + 1;
            if unused_space > chosen_placement_idx {
                // Chosen placement is within the range; treat the rest of the index as an offset.
                let res =
                    candidate.start.checked_add(chosen_placement_idx * *PAGE_SIZE as usize)?;
                return Some(res);
            }

            // chosen address is further up, skip
            chosen_placement_idx -= unused_space;
            candidate = Range { start: mapping.end, end: mapping.end.checked_add(length)? };
        }
    }

    fn find_random_unused_range(
        &self,
        length: usize,
        subrange: &Range<UserAddress>,
    ) -> Option<UserAddress> {
        let possible_placements = self.count_possible_placements(length, subrange)?;
        if possible_placements == 0 {
            return None;
        }
        let chosen_placement_idx = rand::random_range(0..possible_placements);
        self.pick_placement(length, chosen_placement_idx, subrange)
    }

    // Find the first unused range of addresses that fits a mapping of `length` bytes, searching
    // from `mmap_top` downwards.
    pub fn find_next_unused_range(&self, length: usize) -> Option<UserAddress> {
        let gap_size = length as u64;
        let min_addr = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE);
        let mut upper_bound = self.mmap_top;

        loop {
            let gap_end = self.mappings.find_gap_end(gap_size, &upper_bound);
            let candidate = gap_end.checked_sub(length)?;
            if candidate < min_addr {
                return None;
            }

            // Is there a next mapping? If not, the candidate is already good.
            let Some((occupied_range, mapping)) = self.mappings.get(gap_end) else {
                return Some(candidate);
            };
            let occupied_range = mapping.inflate_to_include_guard_pages(occupied_range);
            // If it doesn't overlap, the gap is big enough to fit.
            if occupied_range.start >= gap_end {
                return Some(candidate);
            }
            // If there was a mapping in the way, use the start of that range as the upper bound.
            upper_bound = occupied_range.start;
        }
    }

    // Accept the hint if the range is unused and within the range available for mapping.
    fn is_hint_acceptable(&self, hint_addr: UserAddress, length: usize) -> bool {
        let Some(hint_end) = hint_addr.checked_add(length) else {
            return false;
        };
        if !RESTRICTED_ASPACE_RANGE.contains(&hint_addr.ptr())
            || !RESTRICTED_ASPACE_RANGE.contains(&hint_end.ptr())
        {
            return false;
        };
        self.get_occupied_address_ranges(&(hint_addr..hint_end)).next().is_none()
    }

    fn select_address(
        &self,
        addr: DesiredAddress,
        length: usize,
        flags: MappingFlags,
    ) -> Result<SelectedAddress, Errno> {
        let adjusted_length = round_up_to_system_page_size(length).or_else(|_| error!(ENOMEM))?;

        let find_address = || -> Result<SelectedAddress, Errno> {
            let new_addr = if flags.contains(MappingFlags::LOWER_32BIT) {
                // MAP_32BIT specifies that the memory allocated will
                // be within the first 2 GB of the process address space.
                self.find_random_unused_range(
                    adjusted_length,
                    &(UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)
                        ..UserAddress::from_ptr(0x80000000)),
                )
                .ok_or_else(|| errno!(ENOMEM))?
            } else {
                self.find_next_unused_range(adjusted_length).ok_or_else(|| errno!(ENOMEM))?
            };

            Ok(SelectedAddress::Fixed(new_addr))
        };

        Ok(match addr {
            DesiredAddress::Any => find_address()?,
            DesiredAddress::Hint(hint_addr) => {
                // Round down to page size
                let hint_addr =
                    UserAddress::from_ptr(hint_addr.ptr() - hint_addr.ptr() % *PAGE_SIZE as usize);
                if self.is_hint_acceptable(hint_addr, adjusted_length) {
                    SelectedAddress::Fixed(hint_addr)
                } else {
                    find_address()?
                }
            }
            DesiredAddress::Fixed(addr) => {
                let end = addr.checked_add(adjusted_length).ok_or_else(|| errno!(ENOMEM))?;
                if self.mappings.range(addr..end).next().is_some() {
                    return error!(EEXIST);
                }
                SelectedAddress::Fixed(addr)
            }
            DesiredAddress::FixedOverwrite(addr) => SelectedAddress::FixedOverwrite(addr),
        })
    }

    fn validate_addr(&self, addr: DesiredAddress, length: usize) -> Result<(), Errno> {
        let length = round_up_to_system_page_size(length).map_err(|_| errno!(ENOMEM))?;
        if length > RESTRICTED_ASPACE_SIZE {
            return error!(ENOMEM);
        }
        match addr {
            DesiredAddress::Fixed(a) | DesiredAddress::FixedOverwrite(a) => {
                let end = a.checked_add(length).ok_or_else(|| errno!(ENOMEM))?;
                if end > UserAddress::from_ptr(RESTRICTED_ASPACE_HIGHEST_ADDRESS as usize) {
                    return error!(ENOMEM);
                }
                if a < UserAddress::from_ptr(RESTRICTED_ASPACE_BASE) {
                    return error!(EINVAL);
                }
                if matches!(addr, DesiredAddress::FixedOverwrite(_))
                    && self.check_has_unauthorized_splits(a, length)
                {
                    return error!(ENOMEM);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Maps `length` bytes of `memory`, from `memory_offset`, at `addr`.
    ///
    /// `cow_modified` records that `memory` is known to hold pages modified via copy-on-write (see
    /// `Mapping::has_cow_modifications`), e.g. when re-mapping the memory of such a mapping.
    fn add_memory_mapping(
        &mut self,
        mm: &MemoryManager,
        addr: DesiredAddress,
        memory: Arc<MemoryObject>,
        memory_offset: u64,
        length: usize,
        flags: MappingFlags,
        populate: bool,
        cow_modified: bool,
        name: MappingName,
        mapping_mode: MappingMode,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        self.validate_addr(addr, length)?;

        let selected_address = self.select_address(addr, length, flags)?;
        let mapped_addr = selected_address.addr();
        if !mapped_addr.is_aligned(*PAGE_SIZE) || memory_offset % *PAGE_SIZE != 0 {
            return error!(EINVAL);
        }
        if flags.contains(MappingFlags::READ)
            && (flags.contains(MappingFlags::NO_MAY_READ)
                || (!matches!(name, MappingName::Vvar)
                    && !memory.get_rights().contains(zx::Rights::READ)))
        {
            return error!(EPERM);
        }
        if flags.contains(MappingFlags::WRITE)
            && (flags.contains(MappingFlags::NO_MAY_WRITE)
                || (!flags.contains(MappingFlags::LAZY_PRIVATE_FILE)
                    && !memory.get_rights().contains(zx::Rights::WRITE)))
        {
            return error!(EPERM);
        }
        if flags.contains(MappingFlags::EXEC) && flags.contains(MappingFlags::NO_MAY_EXEC) {
            return error!(EPERM);
        }
        let mut backing = MappingBackingMemory::new(mapped_addr, memory, memory_offset);
        if cow_modified {
            backing.set_cow_modified();
        }
        let mapping =
            Mapping::with_name(MappingBacking::Memory(backing), flags, name, mapping_mode);
        if mapping_mode == MappingMode::Eager {
            // For unmodified writable private file mappings, `mapping.vmar_flags()` omits `WRITE`,
            // which also causes `populate` (`MAP_POPULATE`) to prefetch pages read-only rather
            // than pre-committing writable copy-on-write pages before any write occurs.
            mm.mapping_context.map_in_user_vmar(
                selected_address,
                Self::mapping_memory(&mm.mapping_context, &mapping),
                memory_offset,
                length,
                mapping.vmar_flags(),
                populate,
            )?;
        }

        let end = (mapped_addr + length)?.round_up(*PAGE_SIZE)?;

        if let DesiredAddress::FixedOverwrite(addr) = addr {
            assert_eq!(addr, mapped_addr);
            // Replacing `[vdso]` in place keeps its base address; preserve `vdso_base` so
            // lock-free signal delivery never observes a transient null address.
            let preserve_vdso_base =
                matches!(mapping.name(), MappingNameRef::Vdso) && mm.vdso_base() == mapped_addr;
            self.update_after_unmap(mm, addr, end - addr, preserve_vdso_base, released_mappings);
        }

        released_mappings.extend(self.mappings.insert(mapped_addr..end, mapping));

        Ok(mapped_addr)
    }

    fn map_private_anonymous(
        &mut self,
        mm: &MemoryManager,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        populate: bool,
        name: MappingName,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        self.validate_addr(addr, length)?;

        let flags = MappingFlags::from_access_flags_and_options(prot_flags, options);
        let selected_addr = self.select_address(addr, length, flags)?;
        if (flags.contains(MappingFlags::READ) && flags.contains(MappingFlags::NO_MAY_READ))
            || (flags.contains(MappingFlags::WRITE) && flags.contains(MappingFlags::NO_MAY_WRITE))
            || (flags.contains(MappingFlags::EXEC) && flags.contains(MappingFlags::NO_MAY_EXEC))
        {
            return error!(EPERM);
        }
        let mapped_addr = selected_addr.addr();
        let backing_memory_offset = selected_addr.addr().ptr();

        mm.mapping_context.map_in_user_vmar(
            selected_addr,
            &mm.mapping_context.private_anonymous.backing,
            backing_memory_offset as u64,
            length,
            flags,
            populate,
        )?;

        let end = (mapped_addr + length)?.round_up(*PAGE_SIZE)?;
        if let DesiredAddress::FixedOverwrite(addr) = addr {
            assert_eq!(addr, mapped_addr);
            self.update_after_unmap(mm, addr, end - addr, false, released_mappings);
        }

        let mapping = Mapping::new_private_anonymous(flags, name, MappingMode::Eager);
        released_mappings.extend(self.mappings.insert(mapped_addr..end, mapping));

        Ok(mapped_addr)
    }

    fn map_anonymous(
        &mut self,
        mm: &MemoryManager,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        self.map_anonymous_with_kernel(
            mm,
            None,
            addr,
            length,
            prot_flags,
            options,
            name,
            released_mappings,
        )
    }

    fn map_anonymous_with_kernel(
        &mut self,
        mm: &MemoryManager,
        kernel: Option<&Kernel>,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        if !options.contains(MappingOptions::SHARED) {
            return self.map_private_anonymous(
                mm,
                addr,
                length,
                prot_flags,
                options,
                options.contains(MappingOptions::POPULATE),
                name,
                released_mappings,
            );
        }
        // Shared anonymous memory is shared memory in Linux's accounting.
        let memory = match kernel {
            Some(kernel) => create_shmem_anonymous_mapping_memory(kernel, length as u64)?,
            None => create_anonymous_mapping_memory(length as u64)?,
        };
        let flags = MappingFlags::from_access_flags_and_options(prot_flags, options);
        self.add_memory_mapping(
            mm,
            addr,
            memory,
            /* memory_offset= */ 0,
            length,
            flags,
            options.contains(MappingOptions::POPULATE),
            /* cow_modified= */ false,
            name,
            MappingMode::Eager,
            released_mappings,
        )
    }

    /// Returns whether `mapping` needs to be mapped or have its write permissions enabled in the
    /// user VMAR for `access`.
    fn mapping_needs_vmar_update(mapping: &Mapping, access: MappingAccess) -> bool {
        mapping.mapping_mode() == MappingMode::Lazy
            || (access == MappingAccess::ForWriting
                && mapping.can_write()
                && mapping.is_unmodified_private_file())
    }

    /// Returns whether any mapping in `ranges` needs a user VMAR update for `access`.
    ///
    /// For each `(addr, length)` item, `length: None` checks only the mapping covering the single
    /// address `addr`, whereas `length: Some(len)` (with `len > 0`) checks all mappings
    /// intersecting `addr..(addr + len)`.
    fn any_ranges_need_vmar_update<I>(&self, ranges: I, access: MappingAccess) -> bool
    where
        I: IntoIterator<Item = (UserAddress, Option<usize>)>,
    {
        for (addr, length) in ranges {
            match length {
                None => {
                    if let Some((_, mapping)) = self.mappings.get(addr) {
                        if Self::mapping_needs_vmar_update(mapping, access) {
                            return true;
                        }
                    }
                }
                Some(len) => {
                    assert!(len > 0);
                    let end = addr.checked_add(len).expect("address overflowed after validation");
                    if self
                        .mappings
                        .range(addr..end)
                        .any(|(_, mapping)| Self::mapping_needs_vmar_update(mapping, access))
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Ensures that the mapping at `addr` (if `length` is `None`) or all mappings intersecting
    /// `addr..(addr + len)` (if `length` is `Some(len)` with `len > 0`) are mapped in the user VMAR
    /// for reading.
    ///
    /// Returns `true` if any mappings were updated in the user VMAR.
    fn ensure_range_mapped_in_user_vmar(
        &mut self,
        addr: UserAddress,
        length: Option<usize>,
        context: &MappingContext,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<bool, Errno> {
        self.ensure_range_mapped_in_user_vmar_for_access(
            addr,
            length,
            MappingAccess::ForReading,
            context,
            released_mappings,
        )
    }

    /// Ensures that the mapping at `addr` (if `length` is `None`) or all mappings intersecting
    /// `addr..(addr + len)` (if `length` is `Some(len)` with `len > 0`) are mapped in the user VMAR
    /// with the permissions needed for `access`.
    ///
    /// Returns `true` if any mappings were updated in the user VMAR.
    fn ensure_range_mapped_in_user_vmar_for_access(
        &mut self,
        addr: UserAddress,
        length: Option<usize>,
        access: MappingAccess,
        context: &MappingContext,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<bool, Errno> {
        self.ensure_ranges_mapped_in_user_vmar_for_access(
            std::iter::once((addr, length)),
            access,
            context,
            released_mappings,
        )
    }

    /// Ensures that any mappings in `ranges` are mapped in the user VMAR with the permissions
    /// needed for `access`.
    ///
    /// For each `(addr, length)` item, `length: None` handles a fault at the single address `addr`
    /// (updating the mapping covering `addr`), whereas `length: Some(len)` (with `len > 0`) updates
    /// all mappings intersecting the range `addr..(addr + len)`. Returns `true` if any mappings
    /// were updated in the user VMAR.
    ///
    /// For writing, writable `LAZY_PRIVATE_FILE` mappings are first moved onto a copy-on-write
    /// child of their file VMO.
    fn ensure_ranges_mapped_in_user_vmar_for_access<I>(
        &mut self,
        ranges: I,
        access: MappingAccess,
        context: &MappingContext,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<bool, Errno>
    where
        I: IntoIterator<Item = (UserAddress, Option<usize>)>,
    {
        // Cap the number of lazy VMAs materialized in a single fault batch to bound stack usage and
        // per-fault VMAR map latency. The asymmetric window (4 MiB backward, up to 16 VMAs; 8 MiB
        // forward, up to 64 VMAs total) favors forward sequential access across nearby segments
        // (such as adjacent ELF segments or heap allocations after `fork()`).
        const MAX_BATCH_RANGES: usize = 64;
        const MAX_BATCH_BEFORE_FAULT: usize = 16;
        const BATCH_BACKWARD_WINDOW: usize = 4 * 1024 * 1024;
        const BATCH_FORWARD_WINDOW: usize = 8 * 1024 * 1024;

        let mut ranges_to_update =
            SmallVec::<[std::ops::Range<UserAddress>; MAX_BATCH_RANGES]>::new();
        // A single fault or buffer check typically touches at most one unmodified writable private
        // file mapping, so an inline capacity of 1 avoids heap allocation in the common case.
        let mut cow_addrs = SmallVec::<[UserAddress; 1]>::new();
        for (addr, length) in ranges {
            match length {
                // `None` indicates a single-address fault (e.g. from a page fault or usercopy
                // fault). Unlike the explicit range case (`Some(len)`), where the caller already
                // knows the exact buffer span to materialize, a single-address fault on a lazy
                // mapping after `fork()` is often followed by faults on nearby mappings, so we
                // opportunistically batch-materialize nearby accessible lazy VMAs around the
                // faulting range.
                None => {
                    if let Some((fault_range, mapping)) = self.mappings.get(addr) {
                        if access == MappingAccess::ForWriting
                            && mapping.can_write()
                            && mapping.is_unmodified_private_file()
                            && !cow_addrs.contains(&fault_range.start)
                        {
                            cow_addrs.push(fault_range.start);
                        }
                        if mapping.mapping_mode() == MappingMode::Lazy {
                            let target_access = mapping.flags().access_flags();
                            if ranges_to_update.is_empty() && !target_access.is_empty() {
                                let fault_range = fault_range.clone();
                                let window_start =
                                    fault_range.start.saturating_sub(BATCH_BACKWARD_WINDOW);
                                let window_end = fault_range
                                    .end
                                    .checked_add(BATCH_FORWARD_WINDOW)
                                    .unwrap_or_else(|| context.max_address());
                                for (range, m) in self.mappings.range(window_start..window_end) {
                                    if m.mapping_mode() != MappingMode::Lazy
                                        || m.flags().access_flags().is_empty()
                                    {
                                        continue;
                                    }
                                    if range.end <= fault_range.start {
                                        if ranges_to_update.len() == MAX_BATCH_BEFORE_FAULT {
                                            ranges_to_update.remove(0);
                                        }
                                        ranges_to_update.push(range.clone());
                                    } else if ranges_to_update.len() < MAX_BATCH_RANGES {
                                        ranges_to_update.push(range.clone());
                                    } else {
                                        break;
                                    }
                                }
                            } else if !ranges_to_update.contains(fault_range) {
                                ranges_to_update.push(fault_range.clone());
                            }
                        }
                    }
                }
                // `Some(len)` indicates an explicit buffer range `addr..(addr + len)` (e.g. before
                // passing user buffer `iovec`s directly to Zircon syscalls); only the mappings
                // intersecting that range need to be updated.
                Some(len) => {
                    assert!(len > 0);
                    let end = addr.checked_add(len).expect("address overflowed after validation");
                    for (range, mapping) in self.mappings.range(addr..end) {
                        if access == MappingAccess::ForWriting
                            && mapping.can_write()
                            && mapping.is_unmodified_private_file()
                            && !cow_addrs.contains(&range.start)
                        {
                            cow_addrs.push(range.start);
                        }
                        if mapping.mapping_mode() == MappingMode::Lazy {
                            ranges_to_update.push(range.clone());
                        }
                    }
                }
            }
        }

        if ranges_to_update.is_empty() && cow_addrs.is_empty() {
            return Ok(false);
        }

        if !cow_addrs.is_empty() {
            for start_addr in cow_addrs {
                // Writable `LAZY_PRIVATE_FILE` mappings are backed directly by the file VMO, so
                // move them onto a copy-on-write child first. This maps them `Eager`, so the loop
                // over `ranges_to_update` below skips them.
                self.promote_lazy_private_for_write(context, start_addr, released_mappings)?;
                self.set_private_file_cow_modified(context, start_addr)?;
            }
            // Marking a mapping as CoW-modified will trigger RangeMap to merge it with a neighbour
            // if its neighbour was also CoW-modified. The ranges we hold may now be stale, so we
            // need to refresh with the now possibly merged mappings. We'll dedup them out in the
            // next step.
            for range in &mut ranges_to_update {
                if let Some((actual_range, _)) = self.mappings.get(range.start) {
                    *range = actual_range.clone();
                }
            }
        }

        if ranges_to_update.is_empty() {
            return Ok(true);
        }

        // We're about to scan through these ranges looking for a contiguous run. We need the
        // ranges deduped in ascending order.
        ranges_to_update.sort_unstable_by_key(|r| r.start);
        ranges_to_update.dedup();

        // RangeMap merges adjacent ranges together, but it has to be conservative to match Linux
        // semantics and /proc/pid/maps output. For example, setting a mapping name, or madvise
        // advice may differ between the ranges. Zircon doesn't care about these differences, so we
        // can do additional coalescing to reduce the number of map syscalls we need to make.
        struct PendingVmarBatch {
            range: Range<UserAddress>,
            memory: Arc<MemoryObject>,
            memory_offset: u64,
            flags: MappingFlags,
            range_indices: Range<usize>,
        }

        impl PendingVmarBatch {
            fn can_coalesce(
                &self,
                next_range: &Range<UserAddress>,
                next_memory: &Arc<MemoryObject>,
                next_offset: u64,
                next_flags: MappingFlags,
            ) -> bool {
                self.memory.as_vmo().is_some()
                    && self.range.end == next_range.start
                    && &self.memory == next_memory
                    && self.memory_offset.checked_add((self.range.end - self.range.start) as u64)
                        == Some(next_offset)
                    && self.flags.access_flags() == next_flags.access_flags()
            }

            fn flush(
                self,
                context: &MappingContext,
                mappings: &mut Mappings,
                ranges_to_update: &[Range<UserAddress>],
            ) -> Result<(), Errno> {
                context.map_in_user_vmar(
                    SelectedAddress::FixedOverwrite(self.range.start),
                    &self.memory,
                    self.memory_offset,
                    self.range.end - self.range.start,
                    self.flags,
                    /* populate = */ false,
                )?;
                for r in &ranges_to_update[self.range_indices] {
                    let updated = mappings
                        .update_exact(r, |m| {
                            m.set_mapping_mode(MappingMode::Eager);
                            Ok::<(), Errno>(())
                        })
                        .expect("infallible update");
                    assert!(updated, "Expected to update exactly one mapping");
                }
                Ok(())
            }
        }

        let mut pending_batch: Option<PendingVmarBatch> = None;
        for (idx, range) in ranges_to_update.iter().enumerate() {
            let Some((_, mapping)) = self.mappings.get(range.start) else {
                continue;
            };
            if mapping.mapping_mode() != MappingMode::Lazy {
                continue;
            }
            let flags = mapping.vmar_flags();
            let memory_ref = Self::mapping_memory(context, mapping);
            let memory_offset = mapping.address_to_offset(range.start);

            if let Some(batch) = &mut pending_batch
                && batch.can_coalesce(range, memory_ref, memory_offset, flags)
            {
                batch.range.end = range.end;
                batch.range_indices.end = idx + 1;
                continue;
            }

            let memory = Arc::clone(memory_ref);
            if let Some(prev_batch) = pending_batch.take() {
                prev_batch.flush(context, &mut self.mappings, &ranges_to_update)?;
            }
            pending_batch = Some(PendingVmarBatch {
                range: range.clone(),
                memory,
                memory_offset,
                flags,
                range_indices: idx..idx + 1,
            });
        }

        if let Some(prev_batch) = pending_batch.take() {
            prev_batch.flush(context, &mut self.mappings, &ranges_to_update)?;
        }

        Ok(true)
    }

    /// Enforces `CAP_IPC_LOCK` and `RLIMIT_MEMLOCK` for `mremap` when growing a locked mapping or
    /// duplicating a locked `MAP_SHARED` mapping (`old_length == 0`).
    fn check_mremap_memlock_limit(
        &self,
        current_task: &CurrentTask,
        src_mapping: &Mapping,
        old_length: usize,
        new_length: usize,
    ) -> Result<(), Errno> {
        if !src_mapping.flags().contains(MappingFlags::LOCKED) {
            return Ok(());
        }
        let added_locked_bytes = if old_length == 0 {
            new_length
        } else if new_length > old_length {
            new_length - old_length
        } else {
            return Ok(());
        };
        // Check `CAP_IPC_LOCK` before falling back to `RLIMIT_MEMLOCK`, matching Linux
        // `mremap(2)` capability/audit ordering.
        if crate::security::check_task_capable(current_task, CAP_IPC_LOCK).is_ok() {
            return Ok(());
        }
        let memlock_rlimit = current_task.thread_group().get_rlimit(Resource::MEMLOCK);
        if (self.mappings.locked_usage as u64).saturating_add(added_locked_bytes as u64)
            > memlock_rlimit
        {
            return error!(EAGAIN);
        }
        Ok(())
    }

    /// Re-establishes the lock pin over `dst_range` and opportunistically populates
    /// `populate_range` when `mlock_always_onfault` is disabled.
    ///
    /// Called only after the remap has already been committed to `user_vmar` and `self.mappings`,
    /// so failures are logged rather than propagated: returning an error after moving or unmapping
    /// the source would hide the new destination address from userspace, and Linux `mremap(2)`
    /// ignores post-commit page-population failures.
    fn repin_and_populate_remapped(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        dst_range: &Range<UserAddress>,
        dst_mapping: &Mapping,
        populate_range: Range<UserAddress>,
        released_mappings: &mut ReleasedMappings,
    ) {
        if !dst_mapping.flags().contains(MappingFlags::LOCKED) {
            return;
        }
        if let Err(e) = self.repin_locked_mapping(
            current_task.kernel(),
            &mm.mapping_context,
            dst_range,
            dst_mapping,
            released_mappings,
        ) {
            log_warn!("Failed to re-pin locked mapping after mremap: {:?}", e);
        }
        // TODO(https://fxbug.dev/591128691): Skip population when the mapping was locked with
        // `MLOCK_ONFAULT` once per-mapping lock-on-fault state is tracked.
        if !current_task.kernel().features.mlock_always_onfault
            && populate_range.start < populate_range.end
        {
            match self.populate_locked_range(
                &mm.mapping_context,
                populate_range,
                /*best_effort=*/ false,
            ) {
                // Invalidate cached stats while `self` still holds the state write lock
                // (see `MemoryManager::map_memory`).
                Ok(()) => mm.invalidate_cached_stats(),
                Err(e) => log_warn!("Failed to populate locked mapping after mremap: {:?}", e),
            }
        }
    }

    /// Synchronizes `LOCKED` state, shadow-process pins, `VmarAlwaysNeed` hints, and page
    /// population after moving, copying, or `MREMAP_DONTUNMAP`ing `src_mapping`.
    fn sync_locked_after_remap_move(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        src_range: Range<UserAddress>,
        src_mapping: &Mapping,
        dst_range: Range<UserAddress>,
        dst_mapping: &Mapping,
        keep_source: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let src_length = src_range.end - src_range.start;
        if src_length != 0 {
            if keep_source {
                if src_mapping.flags().contains(MappingFlags::LOCKED) {
                    let mut unlocked_src = src_mapping.clone();
                    unlocked_src.clear_mlock();
                    released_mappings.extend(self.mappings.insert(src_range.clone(), unlocked_src));
                    self.remove_shadow_pins_in_range(
                        &mm.mapping_context,
                        src_range,
                        released_mappings,
                    );
                }
            } else {
                self.unmap(mm, src_range.start, src_length, released_mappings)?;
            }
        }

        let populate_start = dst_range.start.checked_add(src_length).unwrap_or(dst_range.end);
        self.repin_and_populate_remapped(
            current_task,
            mm,
            &dst_range,
            dst_mapping,
            populate_start..dst_range.end,
            released_mappings,
        );
        Ok(())
    }

    fn remap(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        old_addr: UserAddress,
        old_length: usize,
        new_length: usize,
        flags: MremapFlags,
        new_addr: UserAddress,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        // MREMAP_FIXED moves a mapping, which requires MREMAP_MAYMOVE.
        if flags.contains(MremapFlags::FIXED) && !flags.contains(MremapFlags::MAYMOVE) {
            return error!(EINVAL);
        }

        // MREMAP_DONTUNMAP is always a move, so it requires MREMAP_MAYMOVE.
        // There is no resizing allowed either.
        if flags.contains(MremapFlags::DONTUNMAP)
            && (!flags.contains(MremapFlags::MAYMOVE) || old_length != new_length)
        {
            return error!(EINVAL);
        }

        if new_length == 0 {
            return error!(EINVAL);
        }

        // Make sure old_addr is page-aligned.
        if !old_addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }

        let old_length = round_up_to_system_page_size(old_length)?;
        let new_length = round_up_to_system_page_size(new_length)?;

        // Make sure old_addr is mapped.
        if self.mappings.get(old_addr).is_none() {
            return error!(EFAULT);
        }

        // In-place copies are invalid.
        if !flags.contains(MremapFlags::MAYMOVE) && old_length == 0 {
            return error!(ENOMEM);
        }

        if self.check_has_unauthorized_splits(old_addr, old_length) {
            return error!(EINVAL);
        }

        if self.check_has_unauthorized_splits(new_addr, new_length) {
            return error!(EINVAL);
        }

        let may_move = flags.contains(MremapFlags::MAYMOVE);
        if !flags.contains(MremapFlags::DONTUNMAP)
            && !flags.contains(MremapFlags::FIXED)
            && old_length != 0
        {
            // We are not requested to remap to a specific address, so first we see if we can remap
            // in-place. In-place copies (old_length == 0) are not allowed.
            if let Some(new_addr) = self.try_remap_in_place(
                current_task,
                mm,
                old_addr,
                old_length,
                new_length,
                may_move,
                released_mappings,
            )? {
                return Ok(new_addr);
            }
        }

        // There is no space to grow in place, or there is an explicit request to move.
        if may_move {
            let dst_address =
                if flags.contains(MremapFlags::FIXED) { Some(new_addr) } else { None };
            self.remap_move(
                current_task,
                mm,
                old_addr,
                old_length,
                dst_address,
                new_length,
                flags.contains(MremapFlags::DONTUNMAP),
                released_mappings,
            )
        } else {
            error!(ENOMEM)
        }
    }

    /// Attempts to grow or shrink the mapping in-place. Returns `Ok(Some(addr))` if the remap was
    /// successful. Returns `Ok(None)` if there was no space to grow.
    fn try_remap_in_place(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        old_addr: UserAddress,
        old_length: usize,
        new_length: usize,
        may_move: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<Option<UserAddress>, Errno> {
        let old_range = old_addr..old_addr.checked_add(old_length).ok_or_else(|| errno!(EINVAL))?;
        let new_range_in_place =
            old_addr..old_addr.checked_add(new_length).ok_or_else(|| errno!(EINVAL))?;

        if new_length <= old_length {
            // Shrink the mapping in-place, which should always succeed.
            // This is done by unmapping the extraneous region.
            if new_length != old_length {
                self.unmap(mm, new_range_in_place.end, old_length - new_length, released_mappings)?;
            }
            return Ok(Some(old_addr));
        }

        // The old range must be one contiguous mapping.
        let (original_range, mapping) =
            self.mappings.get(old_addr).ok_or_else(|| errno!(EFAULT))?;

        if old_range.end > original_range.end {
            return error!(EFAULT);
        }
        let src_uffd = self.single_uffd_for_range(mapping, &old_range)?;

        if mapping.flags().contains(MappingFlags::DONT_EXPAND) {
            return error!(EFAULT);
        }

        // When we can't move, check `RLIMIT_MEMLOCK` (EAGAIN) before reporting missing space
        // (ENOMEM). When we can move, `remap_move` performs the check after any `MREMAP_FIXED`
        // unmaps.
        let no_in_place_space =
            self.mappings.range(old_range.end..new_range_in_place.end).next().is_some()
                || new_range_in_place.end > mm.mapping_context.max_address();
        if no_in_place_space && may_move {
            return Ok(None);
        }
        self.check_mremap_memlock_limit(current_task, mapping, old_length, new_length)?;
        if no_in_place_space {
            return Ok(None);
        }

        let original_range = original_range.clone();
        let original_mapping = mapping.clone();

        // If `old_range.end < original_range.end`, `original_range` would have overlapped
        // `old_range.end..new_range_in_place.end` above and returned `Ok(None)`.
        debug_assert_eq!(old_range.end, original_range.end);

        // Compute the new length of the entire mapping once it has grown.
        let final_length = (original_range.end - original_range.start) + (new_length - old_length);
        let growth_start = original_range.end;
        let growth_length = new_length - old_length;
        let final_end = (original_range.start + final_length)?;

        match self.get_mapping_backing(&original_mapping) {
            MappingBacking::Memory(backing) => {
                // Re-map the original range, which may include pages before the requested range.
                let memory_offset = backing.address_to_offset(original_range.start);
                memory_offset.checked_add(final_length as u64).ok_or_else(|| errno!(EINVAL))?;
                self.add_memory_mapping(
                    mm,
                    DesiredAddress::FixedOverwrite(original_range.start),
                    backing.memory().clone(),
                    memory_offset,
                    final_length,
                    original_mapping.flags(),
                    false,
                    original_mapping.has_cow_modifications(),
                    original_mapping.name().to_owned(),
                    original_mapping.mapping_mode(),
                    released_mappings,
                )?;
            }
            MappingBacking::PrivateAnonymous => {
                if original_mapping.mapping_mode() == MappingMode::Eager {
                    // Grown pages of a UFFD-registered mapping start unpopulated and must be
                    // mapped `PROT_NONE` in the user VMAR so accesses trap until populated.
                    let vmar_flags = if src_uffd.is_some() {
                        MappingFlags::empty()
                    } else {
                        original_mapping.vmar_flags()
                    };
                    // Map new pages to back the growth.
                    mm.mapping_context.map_in_user_vmar(
                        SelectedAddress::FixedOverwrite(growth_start),
                        &mm.mapping_context.private_anonymous.backing,
                        growth_start.ptr() as u64,
                        growth_length,
                        vmar_flags,
                        false,
                    )?;
                }
                // Overwrite the mapping entry with the new larger size.
                released_mappings.extend(
                    self.mappings.insert(original_range.start..final_end, original_mapping.clone()),
                );
                if let Some(userfault) = src_uffd {
                    userfault.insert_pages(growth_start..final_end, false);
                }
            }
        }

        self.repin_and_populate_remapped(
            current_task,
            mm,
            &(original_range.start..final_end),
            &original_mapping,
            growth_start..final_end,
            released_mappings,
        );
        Ok(Some(old_addr))
    }

    /// Grows or shrinks the mapping while moving it to a new destination.
    fn remap_move(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        src_addr: UserAddress,
        src_length: usize,
        dst_addr: Option<UserAddress>,
        dst_length: usize,
        keep_source: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        let src_range = src_addr..src_addr.checked_add(src_length).ok_or_else(|| errno!(EINVAL))?;
        let (original_range, src_mapping) =
            self.mappings.get(src_addr).ok_or_else(|| errno!(EFAULT))?;
        let original_range = original_range.clone();
        let src_mapping = src_mapping.clone();
        // Check single-UFFD ownership before shrinking or unmapping, but defer returning `EFAULT`
        // until the `original_range.end` check below to preserve Linux side-effect ordering.
        let src_uffd = self.single_uffd_for_range(&src_mapping, &src_range);

        if src_length == 0 && !src_mapping.flags().contains(MappingFlags::SHARED) {
            // src_length == 0 means that the mapping is to be copied. This behavior is only valid
            // with MAP_SHARED mappings.
            return error!(EINVAL);
        }

        if keep_source && src_mapping.flags().contains(MappingFlags::DONT_EXPAND) {
            return error!(EINVAL);
        }

        // If the destination range is smaller than the source range, we must first shrink
        // the source range in place. This must be done now and visible to processes, even if
        // a later failure causes the remap operation to fail.
        if src_length != 0 && src_length > dst_length {
            self.unmap(mm, (src_addr + dst_length)?, src_length - dst_length, released_mappings)?;
        }

        let dst_addr_for_map = match dst_addr {
            None => DesiredAddress::Any,
            Some(dst_addr) => {
                // The mapping is being moved to a specific address.
                let dst_range =
                    dst_addr..(dst_addr.checked_add(dst_length).ok_or_else(|| errno!(EINVAL))?);
                // Compare endpoints directly rather than `RangeExt::intersect` so a destination
                // strictly straddling an empty `src_range` (`src_length == 0`) is also rejected.
                if src_range.end > dst_range.start && dst_range.end > src_range.start {
                    return error!(EINVAL);
                }

                // The destination range must be unmapped. This must be done now and visible to
                // processes, even if a later failure causes the remap operation to fail.
                self.unmap(mm, dst_addr, dst_length, released_mappings)?;
                if self.mappings.get(src_addr).is_none() {
                    return error!(EFAULT);
                }

                DesiredAddress::Fixed(dst_addr)
            }
        };

        // According to gVisor's aio_test, Linux checks for DONT_EXPAND after unmapping the dst
        // range.
        if dst_length > src_length && src_mapping.flags().contains(MappingFlags::DONT_EXPAND) {
            return error!(EFAULT);
        }

        if src_range.end > original_range.end {
            // The source range is not one contiguous mapping. This check must be done only after
            // the source range is shrunk and the destination unmapped.
            return error!(EFAULT);
        }
        let src_uffd = src_uffd?;

        self.check_mremap_memlock_limit(current_task, &src_mapping, src_length, dst_length)?;

        let (dst_addr, dst_mapping) = match self.get_mapping_backing(&src_mapping) {
            MappingBacking::PrivateAnonymous => {
                let dst_addr =
                    self.select_address(dst_addr_for_map, dst_length, src_mapping.flags())?.addr();
                let dst_end = (dst_addr + dst_length)?;

                let length_to_move = std::cmp::min(dst_length, src_length) as u64;

                let src_move_end = (src_range.start + length_to_move)?;
                let range_to_move = src_range.start..src_move_end;

                debug_assert_ne!(length_to_move, 0);
                debug_assert_ne!(dst_addr, src_addr);
                if keep_source
                    && src_mapping.flags().contains(MappingFlags::UFFD)
                    && src_mapping.mapping_mode() == MappingMode::Eager
                {
                    // Strip user VMAR permissions on the source range before moving pages or
                    // committing the destination mapping so concurrent accesses fault via
                    // `userfaultfd` and any VMAR error aborts before mutating state.
                    mm.mapping_context.protect_vmar_range(
                        src_addr,
                        length_to_move as usize,
                        ProtectionFlags::empty(),
                    )?;
                }
                // Move the previously mapped pages into their new location while retargeting any
                // in-flight `vmsplice` payloads referencing `range_to_move` to `dst_addr`. `self`
                // already holds the `MemoryManagerState` write lock, excluding concurrent
                // `get_mappings_for_vmsplice` calls.
                mm.inflight_vmspliced_payloads.handle_remapping(
                    &mm.mapping_context.private_anonymous,
                    &range_to_move,
                    dst_addr,
                )?;
                if keep_source {
                    // Reset UFFD page state immediately after stripping source VMAR perms and
                    // moving pages so a subsequent OOM in `dst` mapping cannot leave
                    // `userfault_pages == true` with `PROT_NONE` VMAR permissions.
                    if let Some(userfault) = src_uffd {
                        userfault.insert_pages(range_to_move, false);
                    }
                }

                // The destination mapping does not inherit `userfaultfd` registration; for remap
                // modes other than `MREMAP_DONTUNMAP`, `sync_locked_after_remap_move` unmaps the
                // source range and clears its registration.
                let new_flags =
                    src_mapping.flags().difference(MappingFlags::UFFD | MappingFlags::UFFD_MISSING);
                if src_mapping.mapping_mode() == MappingMode::Eager {
                    mm.mapping_context.map_in_user_vmar(
                        SelectedAddress::FixedOverwrite(dst_addr),
                        &mm.mapping_context.private_anonymous.backing,
                        dst_addr.ptr() as u64,
                        dst_length,
                        new_flags,
                        false,
                    )?;
                }

                let dst_mapping = Mapping::new_private_anonymous(
                    new_flags,
                    src_mapping.name().to_owned(),
                    src_mapping.mapping_mode(),
                );
                released_mappings
                    .extend(self.mappings.insert(dst_addr..dst_end, dst_mapping.clone()));

                (dst_addr, dst_mapping)
            }
            MappingBacking::Memory(backing) => {
                // This mapping is backed by an FD or is a shared anonymous mapping. Just map the
                // range of the memory object covering the moved pages. If the memory object already
                // had COW semantics, this preserves them.
                let (dst_memory_offset, memory) =
                    (backing.address_to_offset(src_addr), backing.memory().clone());

                let new_address = self.add_memory_mapping(
                    mm,
                    dst_addr_for_map,
                    memory,
                    dst_memory_offset,
                    dst_length,
                    src_mapping.flags(),
                    false,
                    src_mapping.has_cow_modifications(),
                    src_mapping.name().to_owned(),
                    src_mapping.mapping_mode(),
                    released_mappings,
                )?;
                // Update `vdso_base` before unmapping the source so concurrent signal delivery
                // always observes a mapped address and `unmap` does not clear it.
                if src_length != 0
                    && !keep_source
                    && mm.vdso_base() == src_addr
                    && matches!(src_mapping.name(), MappingNameRef::Vdso)
                {
                    mm.vdso_base.write(&self).store(new_address);
                }

                let dst_mapping =
                    self.mappings.get(new_address).expect("remapped mapping must exist").1.clone();
                (new_address, dst_mapping)
            }
        };

        let dst_end = (dst_addr + dst_length)?;
        self.sync_locked_after_remap_move(
            current_task,
            mm,
            src_range,
            &src_mapping,
            dst_addr..dst_end,
            &dst_mapping,
            keep_source,
            released_mappings,
        )?;

        Ok(dst_addr)
    }

    // Checks if an operation may be performed over the target mapping that may
    // result in a split mapping.
    //
    // An operation may be forbidden if the target mapping only partially covers
    // an existing mapping with the `MappingOptions::DONT_SPLIT` flag set.
    fn check_has_unauthorized_splits(&self, addr: UserAddress, length: usize) -> bool {
        debug_assert_eq!(length % *PAGE_SIZE as usize, 0);
        let query_range = addr..addr.saturating_add(length);
        let mut intersection = self.mappings.range(query_range.clone());

        // A mapping is not OK if it disallows splitting and the target range
        // does not fully cover the mapping range.
        let check_if_mapping_has_unauthorized_split =
            |mapping: Option<(&Range<UserAddress>, &Mapping)>| {
                mapping.is_some_and(|(mapping_range, mapping)| {
                    mapping.flags().contains(MappingFlags::DONT_SPLIT)
                        && (mapping_range.start < query_range.start
                            || query_range.end < mapping_range.end)
                })
            };

        // We only check the first and last mappings in the range because naturally,
        // the mappings in the middle are fully covered by the target mapping and
        // won't be split.
        check_if_mapping_has_unauthorized_split(intersection.next())
            || check_if_mapping_has_unauthorized_split(intersection.next_back())
    }

    /// Unmaps the specified range. Unmapped mappings are placed in `released_mappings`.
    fn unmap(
        &mut self,
        mm: &MemoryManager,
        addr: UserAddress,
        length: usize,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        let length = round_up_to_system_page_size(length)?;
        if length == 0 {
            return error!(EINVAL);
        }

        if self.check_has_unauthorized_splits(addr, length) {
            return error!(EINVAL);
        }

        // Unmap the range, including the the tail of any range that would have been split. This
        // operation is safe because we're operating on another process.
        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        match unsafe { mm.mapping_context.user_vmar.unmap(addr.ptr(), length) } {
            Ok(_) => (),
            Err(zx::Status::NOT_FOUND) => (),
            Err(zx::Status::INVALID_ARGS) => return error!(EINVAL),
            Err(status) => {
                impossible_error(status);
            }
        };

        self.update_after_unmap(mm, addr, length, false, released_mappings);

        Ok(())
    }

    fn flush_private_anonymous_unmap_range(mm: &MemoryManager, range: Range<UserAddress>) {
        if let Err(e) = mm
            .inflight_vmspliced_payloads
            .handle_unmapping(&mm.mapping_context.private_anonymous.backing, &range)
        {
            log_error!("Failed to handle vmsplice unmapping: {:?}", e);
        }

        if let Err(e) =
            mm.mapping_context.private_anonymous.zero(range.start, range.end - range.start)
        {
            log_error!("Failed to zero private anonymous memory: {:?}", e);
        }
    }

    // Updates `self.mappings` after the specified range was unmaped.
    //
    // The range to unmap can span multiple mappings, and can split mappings if
    // the range start or end falls in the middle of a mapping.
    //
    // Private anonymous memory is contained in the same memory object; The pages of that object
    // that are no longer reachable should be released.
    //
    // File-backed mappings don't need to have their memory object modified.
    //
    // Unmapped mappings are placed in `released_mappings`.
    fn update_after_unmap(
        &mut self,
        mm: &MemoryManager,
        addr: UserAddress,
        length: usize,
        preserve_vdso_base: bool,
        released_mappings: &mut ReleasedMappings,
    ) {
        let end_addr = addr.checked_add(length).expect("address overflow during unmap");
        let unmap_range = addr..end_addr;

        // Remove any shadow mappings for mlock()'d pages that are now unmapped, trimming any
        // remaining sub-ranges.
        self.remove_shadow_pins_in_range(
            &mm.mapping_context,
            unmap_range.clone(),
            released_mappings,
        );

        if !preserve_vdso_base {
            let vdso_base = mm.vdso_base();
            if !vdso_base.is_null() && unmap_range.contains(&vdso_base) {
                mm.vdso_base.write(&self).store(UserAddress::NULL);
            }
        }

        let mut has_uffd = false;
        let mut pending_anon_range: Option<Range<UserAddress>> = None;
        for (range, mapping) in self.mappings.range(unmap_range.clone()) {
            has_uffd |= mapping.flags().contains(MappingFlags::UFFD);
            // Deallocate any pages in the private, anonymous backing that are now unreachable,
            // coalescing contiguous private-anonymous sub-ranges (such as regions split by
            // `mprotect` or `PR_SET_VMA`) into a single VMO zero operation.
            if let MappingBacking::PrivateAnonymous = self.get_mapping_backing(mapping) {
                let unmapped_range = unmap_range.intersect(range);
                match &mut pending_anon_range {
                    Some(prev) if prev.end == unmapped_range.start => {
                        prev.end = unmapped_range.end;
                    }
                    Some(prev) => {
                        let flushed = std::mem::replace(prev, unmapped_range);
                        Self::flush_private_anonymous_unmap_range(mm, flushed);
                    }
                    None => {
                        pending_anon_range = Some(unmapped_range);
                    }
                }
            }
        }
        if has_uffd {
            for userfault in &self.userfaultfds {
                if let Some(userfault) = userfault.upgrade() {
                    userfault.remove_pages(unmap_range.clone());
                }
            }
        }
        if let Some(flushed) = pending_anon_range {
            Self::flush_private_anonymous_unmap_range(mm, flushed);
        }
        released_mappings.extend(self.mappings.remove(unmap_range));
    }

    /// Returns the range whose protection `protect()` changes for `addr..end` and `prot_flags`.
    ///
    /// With `ProtectionFlags::GROWSDOWN`, the range is extended down to the beginning of the
    /// mapping that grows downward.
    fn protection_range(
        &self,
        addr: UserAddress,
        end: UserAddress,
        prot_flags: ProtectionFlags,
    ) -> Result<Range<UserAddress>, Errno> {
        if !prot_flags.contains(ProtectionFlags::GROWSDOWN) {
            return Ok(addr..end);
        }
        let Some((range, mapping)) = self.mappings.get(addr) else {
            return error!(EINVAL);
        };
        // Ensure that the mapping has GROWSDOWN if PROT_GROWSDOWN was specified.
        if !mapping.flags().contains(MappingFlags::GROWSDOWN) {
            return error!(EINVAL);
        }
        let access_flags = mapping.flags().access_flags();
        // From <https://man7.org/linux/man-pages/man2/mprotect.2.html>:
        //
        //   PROT_GROWSDOWN
        //     Apply the protection mode down to the beginning of a
        //     mapping that grows downward (which should be a stack
        //     segment or a segment mapped with the MAP_GROWSDOWN flag
        //     set).
        let mut start = range.start;
        while let Some(prev_addr) = start.checked_sub(*PAGE_SIZE as usize) {
            let Some((range, mapping)) = self.mappings.get(prev_addr) else {
                break;
            };
            debug_assert!(range.start < start);
            if !mapping.flags().contains(MappingFlags::GROWSDOWN)
                || mapping.flags().access_flags() != access_flags
            {
                break;
            }
            start = range.start;
        }
        Ok(start..end)
    }

    fn protect(
        &mut self,
        current_task: &CurrentTask,
        addr: UserAddress,
        end: UserAddress,
        prot_flags: ProtectionFlags,
        personality: PersonalityFlags,
        probes: &ExecutableMemoryProbes,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        debug_assert!(addr.is_aligned(*PAGE_SIZE) && end.is_aligned(*PAGE_SIZE));
        if self.check_has_unauthorized_splits(addr, end - addr) {
            return error!(EINVAL);
        }

        let prot_range = self.protection_range(addr, end, prot_flags)?;

        let mapping_context = &current_task.mm()?.mapping_context;

        // Like Linux, apply the protection change one mapping at a time and stop at the first
        // failure. Mappings preceding the failure keep their new protection. Walk the range with a
        // cursor rather than an iterator, since each step mutates `self.mappings`.
        let mut cursor = prot_range.start;
        while cursor < prot_range.end {
            let Some((range, mapping)) = self.mappings.range(cursor..prot_range.end).next() else {
                return error!(ENOMEM);
            };
            if range.start > cursor {
                return error!(ENOMEM);
            }

            let intersection = range.intersect(&prot_range);
            let prot_flags = effective_prot_flags(mapping, prot_flags, personality, probes);

            // Mappings that can't be readable (e.g. ashmem with `PROT_READ` cleared from its
            // protection mask), writable (e.g. shared mappings of read-only files), or executable
            // (e.g. of files on a `noexec` mount) can't be granted those permissions.
            if prot_flags.contains(ProtectionFlags::READ)
                && !mapping.can_read()
                && !mapping.may_read()
            {
                return error!(EACCES);
            }
            if prot_flags.contains(ProtectionFlags::WRITE)
                && !mapping.can_write()
                && !mapping.may_write()
            {
                return error!(EACCES);
            }
            if prot_flags.contains(ProtectionFlags::EXEC)
                && !mapping.can_exec()
                && !mapping.may_exec()
            {
                return error!(EACCES);
            }

            security::file_mprotect(current_task, self, range, mapping, prot_flags)?;

            if mapping.flags().contains(MappingFlags::UFFD) {
                track_stub!(
                    TODO("https://fxbug.dev/297375964"),
                    "mprotect on uffd-registered range should not alter protections"
                );
                return error!(EINVAL);
            }

            if mapping.flags().access_flags() != prot_flags {
                let range = range.clone();
                let mut mapping = mapping.clone();

                // Adding write access to a read-only private file mapping requires a
                // copy-on-write child of the file VMO. Promotion doesn't change the mapping's
                // access flags, so the protection is still updated below.
                if prot_flags.contains(ProtectionFlags::WRITE)
                    && Self::can_promote_lazy_private(&mapping)
                {
                    mapping = self.promote_to_private_child(
                        Some(current_task.kernel()),
                        mapping_context,
                        range.clone(),
                        mapping,
                        released_mappings,
                    )?;
                }

                // A lazily-mapped mapping (e.g. after `fork()`) must be mapped in the user VMAR
                // before its protection can be changed. Do this only now, after any promotion, so
                // the file VMO isn't mapped just to be overwritten by its child, and so mappings
                // past an earlier failure are left untouched.
                if mapping.mapping_mode() == MappingMode::Lazy {
                    self.ensure_range_mapped_in_user_vmar(
                        range.start,
                        Some(range.end - range.start),
                        mapping_context,
                        released_mappings,
                    )?;
                    // Keep the local copy in sync, since it is written back to `self.mappings`
                    // below.
                    mapping.set_mapping_mode(MappingMode::Eager);
                }

                let memory_replaced = protect_mapping_range(
                    mapping_context,
                    &intersection,
                    &mut mapping,
                    prot_flags,
                    probes,
                )?;
                released_mappings
                    .extend(self.mappings.insert(intersection.clone(), mapping.clone()));
                // Replacing the memory of a locked mapping drops its mlock pin.
                if memory_replaced && mapping.flags().contains(MappingFlags::LOCKED) {
                    self.repin_locked_mapping(
                        current_task.kernel(),
                        mapping_context,
                        &intersection,
                        &mapping,
                        released_mappings,
                    )?;
                }
            }

            cursor = intersection.end;
        }

        Ok(())
    }

    /// Returns whether `mapping` is a `LAZY_PRIVATE_FILE` mapping that should be promoted to a
    /// copy-on-write child VMO before changing its protection or writing to it.
    ///
    /// Mappings whose memory lacks `EXECUTE` rights are promoted too: making them executable then
    /// maps the child through an executable handle, if allowed (see
    /// `executable_memory_for_mapping()`).
    fn can_promote_lazy_private(mapping: &Mapping) -> bool {
        mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
            && matches!(mapping.get_backing_internal(), MappingBacking::Memory(_))
    }

    /// Moves the private `mapping` covering `range` onto a new copy-on-write child of its backing
    /// memory, returning the updated `mapping`.
    ///
    /// This is used to make a private mapping writable when its current backing memory isn't,
    /// e.g. a `LAZY_PRIVATE_FILE` mapping backed directly by the file VMO. Any
    /// `LAZY_PRIVATE_FILE` flag is cleared. For a `LAZY_PRIVATE_FILE` mapping, every adjacent
    /// mapping returned by `collect_lazy_private_run` is moved onto the same child.
    ///
    /// Only the memory backing the mappings changes; their access flags are preserved, so this is
    /// not observable by userspace. Sharing one child VMO lets the entries merge back into a single
    /// `RangeMap` entry once their flags match again. If any of the mappings are locked, their mlock
    /// pins are moved to the new backing. Every promoted entry is mapped into the user VMAR, so any
    /// lazily-mapped entries become `Eager`.
    ///
    /// Each entry's VMAR mapping and `RangeMap` entry are updated together, so a failure part way
    /// through leaves the address space consistent.
    ///
    /// `kernel` is needed to move mlock pins. Without it, locked neighbors are left out of the
    /// run, and `mapping` must not be locked. `mlock()` promotes writable `LAZY_PRIVATE_FILE`
    /// mappings before locking them, so the first write to a mapping never needs to move a pin.
    fn promote_to_private_child(
        &mut self,
        kernel: Option<&Kernel>,
        context: &MappingContext,
        range: Range<UserAddress>,
        mapping: Mapping,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<Mapping, Errno> {
        debug_assert!(!mapping.flags().contains(MappingFlags::SHARED));
        debug_assert!(
            kernel.is_some() || !mapping.flags().contains(MappingFlags::LOCKED),
            "locked mappings need the kernel to be promoted",
        );
        let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
            unreachable!("only memory-backed mappings can be promoted to a private child");
        };
        let run = if mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE) {
            self.collect_lazy_private_run(
                &range,
                &mapping,
                backing,
                /* include_locked = */ kernel.is_some(),
            )
        } else {
            vec![(range.clone(), mapping.clone())]
        };
        let child_memory = Arc::new(
            backing
                .memory()
                .create_private_child()
                .map_err(MemoryManager::get_errno_for_vmo_err)?,
        );

        let mut promoted_mapping = None;
        for (run_range, mut run_mapping) in run {
            let cow_modified = run_mapping.has_cow_modifications();
            let memory_offset = run_mapping.address_to_offset(run_range.start);
            let flags = run_mapping.flags().difference(MappingFlags::LAZY_PRIVATE_FILE);
            run_mapping.set_backing_internal(MappingBacking::Memory(MappingBackingMemory::new(
                run_range.start,
                child_memory.clone(),
                memory_offset,
            )));
            if cow_modified {
                run_mapping.set_cow_modified();
            }
            run_mapping.set_flags(flags);
            // Map every entry, even ones that were lazily mapped (e.g. after `fork()`), so all
            // entries in the run end up `Eager`. Otherwise `MAPPED_IN_VMAR` would differ between
            // neighbors and keep them from merging once their protections match.
            context.map_in_user_vmar(
                SelectedAddress::FixedOverwrite(run_range.start),
                &child_memory,
                memory_offset,
                run_range.end - run_range.start,
                run_mapping.vmar_flags(),
                /* populate = */ false,
            )?;
            run_mapping.set_mapping_mode(MappingMode::Eager);
            released_mappings.extend(self.mappings.insert(run_range.clone(), run_mapping.clone()));
            if run_mapping.flags().contains(MappingFlags::LOCKED) {
                let kernel = kernel.expect("locked mappings are only promoted with the kernel");
                self.repin_locked_mapping(
                    kernel,
                    context,
                    &run_range,
                    &run_mapping,
                    released_mappings,
                )?;
            }
            if run_range == range {
                promoted_mapping = Some(run_mapping);
            }
        }
        Ok(promoted_mapping.expect("the run always contains `range`"))
    }

    /// Returns `range` and all contiguous `LAZY_PRIVATE_FILE` mappings immediately preceding and
    /// following it that share the same underlying file VMO (`koid`), `EXECUTE` handle right,
    /// mapping name, and contiguous file offsets, in address order.
    ///
    /// These are typically pieces of a single `MAP_PRIVATE` file mapping that were split
    /// into multiple entries by `mprotect` or `madvise`. Promoting them together ensures they keep
    /// sharing a single backing VMO. Locked neighbors are left out unless `include_locked`.
    fn collect_lazy_private_run(
        &self,
        range: &Range<UserAddress>,
        mapping: &Mapping,
        backing: &MappingBackingMemory,
        include_locked: bool,
    ) -> Vec<(Range<UserAddress>, Mapping)> {
        let memory = backing.memory();
        let memory_koid = memory.get_koid();
        let has_exec_right = memory.get_rights().contains(zx::Rights::EXECUTE);
        let can_promote_together = |adj_mapping: &Mapping, shared_addr: UserAddress| -> bool {
            if !adj_mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
                || adj_mapping.name() != mapping.name()
                || (!include_locked && adj_mapping.flags().contains(MappingFlags::LOCKED))
            {
                return false;
            }
            debug_assert!(!adj_mapping.flags().contains(MappingFlags::SHARED));
            let MappingBacking::Memory(adj_backing) = adj_mapping.get_backing_internal() else {
                return false;
            };
            if adj_backing.address_to_offset(shared_addr) != backing.address_to_offset(shared_addr)
            {
                return false;
            }
            let adj_memory = adj_backing.memory();
            (adj_memory == memory || adj_memory.get_koid() == memory_koid)
                && adj_memory.get_rights().contains(zx::Rights::EXECUTE) == has_exec_right
        };

        let mut run = Vec::new();
        let mut cursor = range.start;
        for (prev_range, prev_mapping) in self.mappings.range(..range.start).rev() {
            if prev_range.end != cursor || !can_promote_together(prev_mapping, cursor) {
                break;
            }
            cursor = prev_range.start;
            run.push((prev_range.clone(), prev_mapping.clone()));
        }
        run.reverse();

        run.push((range.clone(), mapping.clone()));

        cursor = range.end;
        for (next_range, next_mapping) in self.mappings.range(range.end..) {
            if next_range.start != cursor || !can_promote_together(next_mapping, cursor) {
                break;
            }
            cursor = next_range.end;
            run.push((next_range.clone(), next_mapping.clone()));
        }
        run
    }

    /// Moves the writable `LAZY_PRIVATE_FILE` mapping covering `addr`, if any, onto a copy-on-write
    /// child of its file VMO, which must never be written in place. This must be done before
    /// writing to the mapping, whether from userspace or from Starnix.
    ///
    /// The child is mapped without `WRITE` in the user VMAR, as the mapping is still unmodified;
    /// callers record the write with `set_private_file_cow_modified()`.
    fn promote_lazy_private_for_write(
        &mut self,
        context: &MappingContext,
        addr: UserAddress,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let Some((range, mapping)) = self.mappings.get(addr) else {
            return Ok(());
        };
        if !mapping.can_write() || !Self::can_promote_lazy_private(mapping) {
            return Ok(());
        }
        let (range, mapping) = (range.clone(), mapping.clone());
        let _ = self.promote_to_private_child(None, context, range, mapping, released_mappings)?;
        Ok(())
    }

    /// Applies `madvise(2)` advice that mutates [`MappingFlags`] in `self.mappings`.
    ///
    /// Advice values that only perform VMO range operations or paging hints without modifying
    /// `self.mappings` are handled by [`Self::madvise_read_only`].
    fn madvise_update_flags(
        &mut self,
        addr: UserAddress,
        length: usize,
        advice: MadviseFlagAdvice,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }

        let end_addr =
            addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?.round_up(*PAGE_SIZE)?;

        let mut updates = vec![];
        let mut last_end = addr;
        let mut result = Ok(());
        let range_for_op = addr..end_addr;
        for (range, mapping) in self.mappings.range(range_for_op.clone()) {
            let range_to_update = range.intersect(&range_for_op);
            if range_to_update.is_empty() {
                continue;
            }
            // Per madvise(2), unmapped gaps are skipped while continuing to apply the advice to
            // mapped subranges, and the call returns ENOMEM after processing the range.
            if range_to_update.start > last_end && result.is_ok() {
                result = error!(ENOMEM);
            }
            last_end = range_to_update.end;

            let new_flags = match advice {
                MadviseFlagAdvice::DontFork => mapping.flags() | MappingFlags::DONTFORK,
                // On Linux, MADV_DOFORK is rejected with EINVAL on special non-expandable mappings
                // (such as `[vdso]`, `[vvar]`, AIO rings, binder, and io_uring rings).
                MadviseFlagAdvice::DoFork
                    if mapping.flags().contains(MappingFlags::DONT_EXPAND) =>
                {
                    result = error!(EINVAL);
                    break;
                }
                MadviseFlagAdvice::DoFork => mapping.flags() & MappingFlags::DONTFORK.complement(),
                // WIPEONFORK is only supported on private anonymous mappings per madvise(2).
                // KEEPONFORK can be specified on ranges that cover other sorts of mappings. It
                // should have no effect on mappings that are not private and anonymous as such
                // mappings cannot have the WIPEONFORK option set.
                MadviseFlagAdvice::WipeOnFork if !mapping.private_anonymous() => {
                    result = error!(EINVAL);
                    break;
                }
                MadviseFlagAdvice::WipeOnFork => mapping.flags() | MappingFlags::WIPEONFORK,
                MadviseFlagAdvice::KeepOnFork => {
                    mapping.flags() & MappingFlags::WIPEONFORK.complement()
                }
                MadviseFlagAdvice::DontDump => mapping.flags() | MappingFlags::DONTDUMP,
                // On Linux, MADV_DODUMP is rejected with EINVAL on special non-expandable mappings
                // (such as `[vdso]`, `[vvar]`, AIO rings, binder, and io_uring rings).
                MadviseFlagAdvice::DoDump
                    if mapping.flags().contains(MappingFlags::DONT_EXPAND) =>
                {
                    result = error!(EINVAL);
                    break;
                }
                MadviseFlagAdvice::DoDump => mapping.flags() & MappingFlags::DONTDUMP.complement(),
                MadviseFlagAdvice::Mergeable => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_MERGEABLE");
                    mapping.flags()
                }
                MadviseFlagAdvice::Unmergeable => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_UNMERGEABLE");
                    mapping.flags()
                }
            };
            if new_flags == mapping.flags() {
                continue;
            }
            // Reject partial flag changes that would split a `DONT_SPLIT` mapping (such as
            // `[vdso]`).
            if range_to_update != *range && mapping.flags().contains(MappingFlags::DONT_SPLIT) {
                result = error!(EINVAL);
                break;
            }
            let mut new_mapping = mapping.clone();
            new_mapping.set_flags(new_flags);
            updates.push((range_to_update, new_mapping));
        }
        if last_end < end_addr && result.is_ok() {
            result = error!(ENOMEM);
        }
        // Use a separate loop to avoid mutating the mappings structure while iterating over it.
        // Applying updates accumulated before an early error matches Linux's per-mapping walk.
        for (range, mapping) in updates {
            released_mappings.extend(self.mappings.insert(range, mapping));
        }
        result
    }

    /// Returns whether `madvise_read_only` must escalate to the `MemoryManagerState` write lock
    /// because it will zero a `userfaultfd`-registered mapping.
    fn madvise_requires_write_lock(
        &self,
        context: &MappingContext,
        addr: UserAddress,
        length: usize,
        advice: MadviseReadOnlyAdvice,
    ) -> Result<bool, Errno> {
        if !matches!(advice, MadviseReadOnlyAdvice::DontNeed | MadviseReadOnlyAdvice::Free)
            || self.userfaultfds.is_empty()
        {
            return Ok(false);
        }
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        let end_addr =
            addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?.round_up(*PAGE_SIZE)?;
        if end_addr > context.max_address() {
            return error!(EFAULT);
        }
        Ok(self
            .mappings
            .range(addr..end_addr)
            .any(|(_, mapping)| mapping.flags().contains(MappingFlags::UFFD)))
    }

    /// Applies `madvise(2)` advice that operates on backing VMOs or provides paging hints without
    /// modifying `self.mappings`, allowing it to execute under a shared read lock (except when
    /// zeroing `userfaultfd`-registered pages, for which callers must hold the write lock and pass
    /// `allow_uffd_reset = true`).
    ///
    /// Flag-mutating advice values are handled by [`Self::madvise_update_flags`].
    fn madvise_read_only(
        &self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        addr: UserAddress,
        length: usize,
        advice: MadviseReadOnlyAdvice,
        allow_uffd_reset: bool,
    ) -> Result<(), Errno> {
        let context = &mm.mapping_context;
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }

        let end_addr =
            addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?.round_up(*PAGE_SIZE)?;
        if end_addr > context.max_address() {
            return error!(EFAULT);
        }

        match advice {
            MadviseReadOnlyAdvice::Normal => {
                track_stub!(
                    TODO("https://fxbug.dev/322874202"),
                    "madvise paging hints",
                    MADV_NORMAL
                );
                return Ok(());
            }
            MadviseReadOnlyAdvice::Random => {
                track_stub!(
                    TODO("https://fxbug.dev/322874202"),
                    "madvise paging hints",
                    MADV_RANDOM
                );
                return Ok(());
            }
            MadviseReadOnlyAdvice::Sequential => {
                track_stub!(
                    TODO("https://fxbug.dev/322874202"),
                    "madvise paging hints",
                    MADV_SEQUENTIAL
                );
                return Ok(());
            }
            _ => {}
        }

        let range_for_op = addr..end_addr;
        for (range, mapping) in self.mappings.range(range_for_op.clone()) {
            let range_to_zero = range.intersect(&range_for_op);
            if range_to_zero.is_empty() {
                continue;
            }
            let start_offset = mapping.address_to_offset(range_to_zero.start);
            let end_offset = mapping.address_to_offset(range_to_zero.end);
            if mapping.flags().contains(MappingFlags::SHARED)
                && advice != MadviseReadOnlyAdvice::WillNeed
            {
                continue;
            }
            let op = match advice {
                MadviseReadOnlyAdvice::Normal
                | MadviseReadOnlyAdvice::Random
                | MadviseReadOnlyAdvice::Sequential => unreachable!(),
                MadviseReadOnlyAdvice::DontNeed if !mapping.private_anonymous() => {
                    // Note, we cannot simply implemented MADV_DONTNEED with
                    // zx::VmoOp::DONT_NEED because they have different
                    // semantics.
                    track_stub!(
                        TODO("https://fxbug.dev/322874496"),
                        "MADV_DONTNEED with file-backed mapping"
                    );
                    return Ok(());
                }
                MadviseReadOnlyAdvice::DontNeed
                    if mapping.flags().contains(MappingFlags::LOCKED) =>
                {
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::DontNeed => zx::VmoOp::ZERO,
                MadviseReadOnlyAdvice::DontNeedLocked => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_DONTNEED_LOCKED");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::WillNeed => {
                    let memory = match self.get_mapping_backing(mapping) {
                        MappingBacking::Memory(backing) => backing.memory(),
                        MappingBacking::PrivateAnonymous => &context.private_anonymous.backing,
                    };
                    current_task.kernel().kthreads.prefetch_pool().enqueue(PrefetchMessage {
                        memory: memory.clone(),
                        offset: start_offset,
                        length: end_offset - start_offset,
                    });
                    continue;
                }
                MadviseReadOnlyAdvice::Cold => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_COLD");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::PageOut => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_PAGEOUT");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::PopulateRead => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_POPULATE_READ");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::Free if !mapping.private_anonymous() => {
                    track_stub!(
                        TODO("https://fxbug.dev/411748419"),
                        "MADV_FREE with file-backed mapping"
                    );
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::Free if mapping.flags().contains(MappingFlags::LOCKED) => {
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::Free => {
                    track_stub!(TODO("https://fxbug.dev/411748419"), "MADV_FREE");
                    // TODO(https://fxbug.dev/411748419) For now, treat MADV_FREE like
                    // MADV_DONTNEED as a stopgap until we have proper support.
                    zx::VmoOp::ZERO
                }
                MadviseReadOnlyAdvice::Remove => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_REMOVE");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::HwPoison => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_HWPOISON");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::SoftOffline => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_SOFT_OFFLINE");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::HugePage => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_HUGEPAGE");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::Collapse => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "MADV_COLLAPSE");
                    return error!(EINVAL);
                }
                MadviseReadOnlyAdvice::NoHugePage => return Ok(()),
                MadviseReadOnlyAdvice::Unknown(advice) => {
                    track_stub!(TODO("https://fxbug.dev/322874202"), "madvise", advice);
                    return error!(EINVAL);
                }
            };

            let memory = match self.get_mapping_backing(mapping) {
                MappingBacking::Memory(backing) => backing.memory(),
                MappingBacking::PrivateAnonymous => &context.private_anonymous.backing,
            };
            let reset_uffd = op == zx::VmoOp::ZERO && mapping.flags().contains(MappingFlags::UFFD);
            let do_op = || {
                if reset_uffd {
                    debug_assert!(allow_uffd_reset);
                    // Strip user VMAR permissions before zeroing so concurrent user threads trap
                    // via `userfaultfd` instead of reading freshly zeroed pages.
                    let len = range_to_zero.end - range_to_zero.start;
                    context.protect_vmar_range(
                        range_to_zero.start,
                        len,
                        ProtectionFlags::empty(),
                    )?;
                }
                memory.op_range(op, start_offset, end_offset - start_offset).map_err(|s| match s {
                    zx::Status::OUT_OF_RANGE => errno!(EINVAL),
                    zx::Status::NO_MEMORY => errno!(ENOMEM),
                    zx::Status::INVALID_ARGS => errno!(EINVAL),
                    zx::Status::ACCESS_DENIED => errno!(EACCES),
                    _ => impossible_error(s),
                })
            };
            if op == zx::VmoOp::ZERO {
                mm.inflight_vmspliced_payloads.handle_zeroing(memory, &range_to_zero, do_op)?;
            } else {
                do_op()?;
            }
            if reset_uffd {
                for userfault in &self.userfaultfds {
                    if let Some(userfault) = userfault.upgrade() {
                        userfault.reset_pages(range_to_zero.clone());
                    }
                }
            }
        }
        Ok(())
    }

    fn mlock(
        &mut self,
        context: &MappingContext,
        current_task: &CurrentTask,
        desired_addr: UserAddress,
        desired_length: usize,
        on_fault: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let memlock_rlimit = current_task.thread_group().get_rlimit(Resource::MEMLOCK);
        if memlock_rlimit == 0
            && crate::security::check_task_capable(current_task, CAP_IPC_LOCK).is_err()
        {
            return error!(EPERM);
        }

        let desired_end_addr =
            desired_addr.checked_add(desired_length).ok_or_else(|| errno!(EINVAL))?;
        let start_addr = round_down_to_system_page_size(desired_addr)?;
        let end_addr = round_up_to_system_page_size(desired_end_addr)?;

        let mut bytes_mapped_in_range = 0;
        let mut num_new_locked_bytes = 0;
        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            let clamped_start = std::cmp::max(range.start, start_addr);
            let clamped_end = std::cmp::min(range.end, end_addr);
            bytes_mapped_in_range += (clamped_end - clamped_start) as u64;
            if !mapping.flags().contains(MappingFlags::LOCKED) {
                num_new_locked_bytes += (clamped_end - clamped_start) as u64;
            }
        }

        if bytes_mapped_in_range as usize != end_addr - start_addr {
            return error!(ENOMEM);
        }

        let total_locked = self.mappings.locked_usage as u64;
        if total_locked + num_new_locked_bytes > memlock_rlimit {
            if crate::security::check_task_capable(current_task, CAP_IPC_LOCK).is_err() {
                return error!(ENOMEM);
            }
        }

        if start_addr == end_addr {
            return Ok(());
        }

        let kernel = current_task.kernel();
        let failed_to_lock = self.lock_range(
            context,
            kernel,
            start_addr..end_addr,
            /*apply_vmar_always_need=*/ true,
            released_mappings,
        )?;

        if !on_fault && !kernel.features.mlock_always_onfault {
            self.populate_locked_range(context, start_addr..end_addr, /*best_effort=*/ false)?;
        }

        if failed_to_lock { error!(ENOMEM) } else { Ok(()) }
    }

    /// Locks the mappings in `range`, which must be non-empty and page-aligned: marks them
    /// `LOCKED`, materializes them in `user_vmar`, and pins their memory as configured by
    /// `mlock_pin_flavor`. Neither checks `RLIMIT_MEMLOCK` nor populates the range.
    ///
    /// For `MlockPinFlavor::VmarAlwaysNeed`, skips `ZX_VMAR_OP_ALWAYS_NEED` when
    /// `apply_vmar_always_need` is false so `mlockall()` can apply it under the read lock.
    ///
    /// Returns whether `range` contains `PROT_NONE` mappings, which are locked, but can't be
    /// populated.
    fn lock_range(
        &mut self,
        context: &MappingContext,
        kernel: &Kernel,
        range: Range<UserAddress>,
        apply_vmar_always_need: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<bool, Errno> {
        let Range { start: start_addr, end: end_addr } = range;

        let mut lazy_writable_addrs = SmallVec::<[UserAddress; 1]>::new();
        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            if mapping.can_write() && Self::can_promote_lazy_private(mapping) {
                lazy_writable_addrs.push(range.start);
            }
        }

        // The first write to a writable `LAZY_PRIVATE_FILE` mapping moves it onto a copy-on-write
        // child of the file VMO, and the write paths can't move an mlock pin. Move these mappings
        // before locking them instead. Userspace can't observe the difference.
        for addr in lazy_writable_addrs {
            // A mapping may already have been promoted along with an adjacent one.
            let Some((range, mapping)) = self.mappings.get(addr) else {
                continue;
            };
            if !Self::can_promote_lazy_private(mapping) {
                continue;
            }
            let (range, mapping) = (range.clone(), mapping.clone());
            let _ = self.promote_to_private_child(
                Some(kernel),
                context,
                range,
                mapping,
                released_mappings,
            )?;
        }

        let mut updates = vec![];
        let mut failed_to_lock = false;
        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            let mut range = range.clone();
            let mut mapping = mapping.clone();

            // Handle mappings that start before the region to be locked.
            range.start = std::cmp::max(range.start, start_addr);
            // Handle mappings that extend past the region to be locked.
            range.end = std::cmp::min(range.end, end_addr);

            if !self.can_lock(context, &mapping) {
                continue;
            }

            // PROT_NONE mappings generate ENOMEM but are left locked.
            if !mapping
                .flags()
                .intersects(MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXEC)
            {
                failed_to_lock = true;
            }

            if !mapping.flags().contains(MappingFlags::LOCKED) {
                let shadow_mapping = match kernel.features.mlock_pin_flavor {
                    // Pin the memory by mapping the backing memory into the high priority vmar.
                    MlockPinFlavor::ShadowProcess => {
                        Some(self.pin_in_mlock_shadow_process(kernel, context, &range, &mapping)?)
                    }

                    // Relying on VMAR-level operations means just flags are set per-mapping.
                    MlockPinFlavor::Noop | MlockPinFlavor::VmarAlwaysNeed => None,
                };
                mapping.set_mlock();
                updates.push((range, mapping, shadow_mapping));
            }
        }

        if !updates.is_empty() {
            self.ensure_range_mapped_in_user_vmar(
                start_addr,
                Some(end_addr - start_addr),
                context,
                released_mappings,
            )?;
        }

        // Lock the mappings before populating so a populate failure leaves the range locked.
        for (range, mut mapping, shadow_mapping) in updates {
            if let Some(shadow_mapping) = shadow_mapping {
                released_mappings.extend_pins(
                    self.shadow_mappings_for_mlock.insert(range.clone(), shadow_mapping),
                );
            }
            // `ensure_range_mapped_in_user_vmar` above materialized any `Lazy` mappings in
            // `start_addr..end_addr`, so ensure the cloned `mapping` retains `MappingMode::Eager`.
            mapping.set_mapping_mode(MappingMode::Eager);
            released_mappings.extend(self.mappings.insert(range, mapping));
        }

        // Apply the hint before populating, so that a populate failure does not skip it. It only
        // applies to the locked mappings, so that the ones that can't be locked are left alone.
        if apply_vmar_always_need
            && matches!(kernel.features.mlock_pin_flavor, MlockPinFlavor::VmarAlwaysNeed)
        {
            self.apply_vmar_always_need(context, start_addr..end_addr)?;
        }

        Ok(failed_to_lock)
    }

    /// Applies `ZX_VMAR_OP_ALWAYS_NEED` to every locked mapping in `range`.
    fn apply_vmar_always_need(
        &self,
        context: &MappingContext,
        range: Range<UserAddress>,
    ) -> Result<(), Errno> {
        let Range { start: start_addr, end: end_addr } = range;
        // Coalesce adjacent clamped locked ranges to reduce the number of kernel VMAR operations.
        let mut pending: Option<Range<UserAddress>> = None;
        let flush = |range: Range<UserAddress>| -> Result<(), Errno> {
            if context
                .user_vmar
                .op_range(zx::VmarOp::ALWAYS_NEED, range.start.ptr(), range.end - range.start)
                .is_ok()
            {
                return Ok(());
            }
            for (sub_range, mapping) in self.mappings.range(range.clone()) {
                if !mapping.flags().contains(MappingFlags::LOCKED) {
                    continue;
                }
                let start = std::cmp::max(sub_range.start, range.start);
                let end = std::cmp::min(sub_range.end, range.end);
                self.vmar_always_need(context, start..end, mapping)?;
            }
            Ok(())
        };

        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            if !mapping.flags().contains(MappingFlags::LOCKED) {
                continue;
            }
            let sub_start = std::cmp::max(range.start, start_addr);
            let sub_end = std::cmp::min(range.end, end_addr);
            let sub_end = (sub_start + self.backing_clamped_len(mapping, sub_start..sub_end))?;
            if sub_start == sub_end {
                continue;
            }
            if let Some(pending_range) = &mut pending
                && pending_range.end == sub_start
            {
                pending_range.end = sub_end;
            } else if let Some(pending_range) = pending.replace(sub_start..sub_end) {
                flush(pending_range)?;
            }
        }

        if let Some(pending_range) = pending {
            flush(pending_range)?;
        }

        Ok(())
    }

    /// Populates the locked `range`, as required by mlock(2) and mlockall(2). `range` must be
    /// page-aligned and already materialized in `user_vmar` (e.g., by `lock_range()`). Mappings
    /// that aren't locked (e.g. the ones that can't be locked) are skipped.
    ///
    /// When `best_effort` is false (`mlock()`), populating stops at the first `PROT_NONE` mapping
    /// and propagates errors. When `best_effort` is true (`mlockall()`), `PROT_NONE` mappings are
    /// skipped, each mapping's length is clamped to its backing VMO size so valid pages before EOF
    /// are still populated, and individual population errors are ignored.
    fn populate_locked_range(
        &self,
        context: &MappingContext,
        range: Range<UserAddress>,
        best_effort: bool,
    ) -> Result<(), Errno> {
        let Range { start: start_addr, end: end_addr } = range;
        // Coalesce adjacent ranges that use the same VMAR op.
        let mut pending: Option<(zx::VmarOp, Range<UserAddress>)> = None;
        let flush = |op: zx::VmarOp, range: Range<UserAddress>| -> Result<(), Errno> {
            let res = context.user_vmar.op_range(op, range.start.ptr(), range.end - range.start);
            if res.is_ok() {
                return Ok(());
            }
            if !best_effort && (res != Err(zx::Status::ACCESS_DENIED) || op != zx::VmarOp::PREFETCH)
            {
                return res.map_err(Self::mlock_op_range_status_to_errno);
            }
            // A coalesced `op_range` stops at the first failing mapping (e.g., `ACCESS_DENIED` on
            // `ZX_VMAR_OP_PREFETCH` for an execute-only mapping lacking `ZX_RIGHT_READ`, or a
            // past-EOF mapping in best-effort mode). Fall back to populating each locked mapping
            // in `range` individually so later mappings are not skipped.
            for (sub_range, mapping) in self.mappings.range(range.clone()) {
                if !mapping.flags().contains(MappingFlags::LOCKED) {
                    continue;
                }
                let start = std::cmp::max(sub_range.start, range.start);
                let end = std::cmp::min(sub_range.end, range.end);
                if best_effort {
                    let _ = self.vmar_op_clamped(context, op, start..end, mapping);
                } else {
                    match context.user_vmar.op_range(op, start.ptr(), end - start) {
                        Ok(()) | Err(zx::Status::ACCESS_DENIED) => {}
                        Err(e) => return Err(Self::mlock_op_range_status_to_errno(e)),
                    }
                }
            }
            Ok(())
        };

        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            let sub_start = std::cmp::max(range.start, start_addr);
            let sub_end = std::cmp::min(range.end, end_addr);
            debug_assert!(sub_start < sub_end, "mappings.range() yields intersecting ranges");

            // Skip the mappings that can't be locked, and the ones that were unlocked or remapped
            // since `range` was locked, if the write lock was released in between.
            if !mapping.flags().contains(MappingFlags::LOCKED) {
                continue;
            }

            // Private mappings that are writable in the VMAR are committed. Unmodified private
            // file mappings are prefetched instead, as COMMIT would break copy-on-write without
            // `set_cow_modified()`, and so are userfaultfd ranges, as COMMIT would fill missing
            // pages behind its back. Other accessible mappings are prefetched.
            // TODO(https://fxbug.dev/579404355): PREFETCH does not allocate non-pager-backed
            // shared memory (shared anonymous, memfd, tmpfs). Consider also using COMMIT in
            // those cases.
            let new_op = if mapping.vmar_flags().contains(MappingFlags::WRITE)
                && !mapping.flags().intersects(MappingFlags::SHARED | MappingFlags::UFFD)
            {
                zx::VmarOp::COMMIT
            } else if mapping
                .flags()
                .intersects(MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXEC)
            {
                zx::VmarOp::PREFETCH
            } else if best_effort {
                continue;
            } else {
                break;
            };

            // In best-effort mode, clamp to the backing VMO size so `op_range` doesn't reject the
            // whole mapping with `ZX_ERR_OUT_OF_RANGE` when it extends past EOF.
            let sub_end = if best_effort {
                (sub_start + self.backing_clamped_len(mapping, sub_start..sub_end))?
            } else {
                sub_end
            };
            if sub_start == sub_end {
                continue;
            }

            // Extend the pending op if it is adjacent and uses the same op; otherwise flush it and
            // start a new pending range.
            if let Some((op, range)) = &mut pending
                && *op == new_op
                && range.end == sub_start
            {
                range.end = sub_end;
            } else if let Some((op, range)) = pending.replace((new_op, sub_start..sub_end)) {
                flush(op, range)?;
            }
        }

        if let Some((op, range)) = pending {
            flush(op, range)?;
        }

        Ok(())
    }

    fn mlock_op_range_status_to_errno(e: zx::Status) -> Errno {
        match e {
            // mlock(2): EAGAIN if some or all of the range could not be locked.
            zx::Status::NO_MEMORY => errno!(EAGAIN),
            // Includes errors a pager can return while paging in file contents, and a defensive
            // mapping for ACCESS_DENIED in case a mapped VMO lacks the rights required by an
            // op_range operation (rather than panicking with unreachable!()).
            zx::Status::ACCESS_DENIED
            | zx::Status::BAD_STATE
            | zx::Status::NOT_SUPPORTED
            | zx::Status::IO
            | zx::Status::IO_DATA_INTEGRITY
            | zx::Status::NO_SPACE
            | zx::Status::BUFFER_TOO_SMALL => errno!(ENOMEM),
            zx::Status::INVALID_ARGS | zx::Status::OUT_OF_RANGE => errno!(EINVAL),
            zx::Status::BAD_HANDLE => {
                unreachable!("user vmar should always be a valid handle")
            }
            zx::Status::WRONG_TYPE => unreachable!("user vmar handle should be a vmar"),
            _ => unreachable!("unknown error from op_range on user vmar for mlock: {e}"),
        }
    }

    fn locked_mapping_vmo<'a>(
        &self,
        context: &'a MappingContext,
        start: UserAddress,
        mapping: &'a Mapping,
    ) -> Result<(&'a zx::Vmo, u64), Errno> {
        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(m) => {
                Ok((m.memory().as_vmo().ok_or_else(|| errno!(ENOMEM))?, m.address_to_offset(start)))
            }
            MappingBacking::PrivateAnonymous => Ok((
                context.private_anonymous.backing.as_vmo().ok_or_else(|| errno!(ENOMEM))?,
                start.ptr() as u64,
            )),
        }
    }

    /// Pins the memory backing `range` of `mapping` by mapping it into the mlock shadow process,
    /// for `MlockPinFlavor::ShadowProcess`.
    fn pin_in_mlock_shadow_process(
        &self,
        kernel: &Kernel,
        context: &MappingContext,
        range: &Range<UserAddress>,
        mapping: &Mapping,
    ) -> Result<Arc<PinnedMapping>, Errno> {
        let shadow_process = MlockShadowProcess::get_or_try_init(kernel)?;
        let (vmo, offset) = self.locked_mapping_vmo(context, range.start, mapping)?;
        shadow_process.pin_pages(vmo, offset, range.end - range.start)
    }

    /// Unpins `unpin_range` from `shadow_mappings_for_mlock` and re-pins any surviving locked
    /// prefix or suffix sub-ranges so shrinking or splitting does not leave oversized pins mapped.
    fn remove_shadow_pins_in_range(
        &mut self,
        context: &MappingContext,
        unpin_range: Range<UserAddress>,
        released_mappings: &mut ReleasedMappings,
    ) {
        let partial_pins: Vec<(Range<UserAddress>, Arc<PinnedMapping>)> = self
            .shadow_mappings_for_mlock
            .range(unpin_range.clone())
            .filter(|(pin_range, _)| {
                pin_range.start < unpin_range.start || pin_range.end > unpin_range.end
            })
            .map(|(pin_range, pin)| (pin_range.clone(), pin.clone()))
            .collect();

        for (pin_range, old_pin) in partial_pins {
            let mut replacements = Vec::new();
            let mut repin_failed = false;
            let surviving_ranges = [
                (pin_range.start < unpin_range.start).then_some(pin_range.start..unpin_range.start),
                (pin_range.end > unpin_range.end).then_some(unpin_range.end..pin_range.end),
            ];
            'outer: for surviving in surviving_ranges.into_iter().flatten() {
                for (m_range, mapping) in self.mappings.range(surviving.clone()) {
                    if !mapping.flags().contains(MappingFlags::LOCKED) {
                        continue;
                    }
                    let sub = surviving.intersect(m_range);
                    if sub.start >= sub.end {
                        continue;
                    }
                    let Ok((vmo, offset)) = self.locked_mapping_vmo(context, sub.start, mapping)
                    else {
                        repin_failed = true;
                        break 'outer;
                    };
                    match old_pin.pin_in_same_vmar(vmo, offset, sub.end - sub.start) {
                        Ok(new_pin) => replacements.push((sub, new_pin)),
                        Err(e) => {
                            log_warn!("Failed to trim mlock shadow mapping pin: {:?}", e);
                            repin_failed = true;
                            break 'outer;
                        }
                    }
                }
            }
            if !repin_failed {
                released_mappings.extend_pins(self.shadow_mappings_for_mlock.remove(pin_range));
                for (sub, new_pin) in replacements {
                    released_mappings
                        .extend_pins(self.shadow_mappings_for_mlock.insert(sub, new_pin));
                }
            }
        }

        released_mappings.extend_pins(self.shadow_mappings_for_mlock.remove(unpin_range));
    }

    /// Returns whether `mapping` can be locked. The vDSO and vvar are never locked, and neither is
    /// memory that isn't backed by a VMO (e.g. BPF ring buffers), which can't be pinned. Locking a
    /// range that contains such mappings succeeds without locking them.
    fn can_lock(&self, context: &MappingContext, mapping: &Mapping) -> bool {
        if matches!(mapping.name(), MappingNameRef::Vdso | MappingNameRef::Vvar) {
            return false;
        }
        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(m) => m.memory().as_vmo().is_some(),
            MappingBacking::PrivateAnonymous => {
                context.private_anonymous.backing.as_vmo().is_some()
            }
        }
    }

    /// Returns the length of `range` clamped to the size of `mapping`'s backing memory.
    fn backing_clamped_len(&self, mapping: &Mapping, range: Range<UserAddress>) -> usize {
        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(m) => {
                let offset = m.address_to_offset(range.start);
                let available = m.memory().get_size().saturating_sub(offset);
                std::cmp::min(
                    range.end - range.start,
                    usize::try_from(available).unwrap_or(usize::MAX),
                )
            }
            MappingBacking::PrivateAnonymous => range.end - range.start,
        }
    }

    /// Applies `op` to `range` of `mapping`, clamped to the size of its backing memory (since
    /// `op_range` fails with `ZX_ERR_OUT_OF_RANGE` for pages mapped past the end of the VMO).
    /// Retries if the backing memory is concurrently truncated between checking its size and
    /// calling `op_range`.
    fn vmar_op_clamped(
        &self,
        context: &MappingContext,
        op: zx::VmarOp,
        range: Range<UserAddress>,
        mapping: &Mapping,
    ) -> Result<(), zx::Status> {
        let mut len = self.backing_clamped_len(mapping, range.clone());
        while len > 0 {
            match context.user_vmar.op_range(op, range.start.ptr(), len) {
                Ok(()) => return Ok(()),
                Err(zx::Status::OUT_OF_RANGE) => {
                    let new_len = self.backing_clamped_len(mapping, range.clone());
                    if new_len >= len {
                        return Ok(());
                    }
                    len = new_len;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Applies `ZX_VMAR_OP_ALWAYS_NEED` to `range` of `mapping`, clamped to the size of its
    /// backing memory.
    fn vmar_always_need(
        &self,
        context: &MappingContext,
        range: Range<UserAddress>,
        mapping: &Mapping,
    ) -> Result<(), Errno> {
        self.vmar_op_clamped(context, zx::VmarOp::ALWAYS_NEED, range, mapping)
            .map_err(Self::mlock_op_range_status_to_errno)
    }

    /// Re-establishes the mlock pin for the locked `mapping` covering `range` after its backing
    /// memory has been replaced, e.g. by a copy-on-write child.
    ///
    /// Overwriting a VMAR mapping clears `ZX_VMAR_OP_ALWAYS_NEED`, and shadow process pins refer to
    /// the previous backing memory, so both need to be redone for the new backing.
    fn repin_locked_mapping(
        &mut self,
        kernel: &Kernel,
        context: &MappingContext,
        range: &Range<UserAddress>,
        mapping: &Mapping,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        debug_assert!(mapping.flags().contains(MappingFlags::LOCKED));
        match kernel.features.mlock_pin_flavor {
            MlockPinFlavor::ShadowProcess => {
                let pin = self.pin_in_mlock_shadow_process(kernel, context, range, mapping)?;
                self.remove_shadow_pins_in_range(context, range.clone(), released_mappings);
                released_mappings
                    .extend_pins(self.shadow_mappings_for_mlock.insert(range.clone(), pin));
            }
            MlockPinFlavor::VmarAlwaysNeed => {
                if mapping.mapping_mode() == MappingMode::Eager {
                    self.vmar_always_need(context, range.clone(), mapping)?;
                }
            }
            MlockPinFlavor::Noop => (),
        }
        Ok(())
    }

    fn munlock(
        &mut self,
        context: &MappingContext,
        _current_task: &CurrentTask,
        desired_addr: UserAddress,
        desired_length: usize,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let desired_end_addr =
            desired_addr.checked_add(desired_length).ok_or_else(|| errno!(EINVAL))?;
        let start_addr = round_down_to_system_page_size(desired_addr)?;
        let end_addr = round_up_to_system_page_size(desired_end_addr)?;

        let mut updates = vec![];
        let mut bytes_mapped_in_range = 0;
        for (range, mapping) in self.mappings.range(start_addr..end_addr) {
            let mut range = range.clone();
            let mut mapping = mapping.clone();

            // Handle mappings that start before the region to be locked.
            range.start = std::cmp::max(range.start, start_addr);
            // Handle mappings that extend past the region to be locked.
            range.end = std::cmp::min(range.end, end_addr);

            bytes_mapped_in_range += (range.end - range.start) as u64;

            if mapping.flags().contains(MappingFlags::LOCKED) {
                // This clears the locking for the shadow process pin flavor. It's not currently
                // possible to actually unlock pages that were locked with the
                // ZX_VMAR_OP_ALWAYS_NEED pin flavor.
                mapping.clear_mlock();
                updates.push((range, mapping));
            }
        }

        if bytes_mapped_in_range as usize != end_addr - start_addr {
            return error!(ENOMEM);
        }

        if !updates.is_empty() {
            for (range, mapping) in updates {
                released_mappings.extend(self.mappings.insert(range, mapping));
            }
            self.remove_shadow_pins_in_range(context, start_addr..end_addr, released_mappings);
        }

        Ok(())
    }

    /// Locks the address space as requested by mlockall(). Returns the range of locked mappings
    /// when `MCL_CURRENT` locked a non-empty span.
    fn mlockall(
        &mut self,
        context: &MappingContext,
        current_task: &CurrentTask,
        flags: MlockallFlags,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<Option<Range<UserAddress>>, Errno> {
        let lock_current = flags.contains(MlockallFlags::CURRENT);

        // Without CAP_IPC_LOCK, nothing can be locked with a zero RLIMIT_MEMLOCK, and MCL_CURRENT
        // requires the limit to cover the whole address space, as reported in VmSize.
        let memlock_rlimit = current_task.thread_group().get_rlimit(Resource::MEMLOCK);
        let exceeds_rlimit = memlock_rlimit == 0
            || (lock_current && self.mappings.total_usage as u64 > memlock_rlimit);
        if exceeds_rlimit
            && crate::security::check_task_capable(current_task, CAP_IPC_LOCK).is_err()
        {
            return if memlock_rlimit == 0 { error!(EPERM) } else { error!(ENOMEM) };
        }

        let mut locked_range = None;
        if lock_current {
            let mut iter = self.mappings.iter();
            if let Some((first, _)) = iter.next() {
                let start = first.start;
                let end = iter.next_back().map_or(first.end, |(r, _)| r.end);
                let full_range = start..end;
                let kernel = current_task.kernel();
                // Mappings that can't be locked are skipped, and PROT_NONE mappings are locked
                // without failing.
                //
                // For `MlockPinFlavor::VmarAlwaysNeed`, defer `ZX_VMAR_OP_ALWAYS_NEED` to the
                // read-lock phase so pager I/O does not hold the MM write lock.
                self.lock_range(
                    context,
                    kernel,
                    full_range.clone(),
                    /*apply_vmar_always_need=*/ false,
                    released_mappings,
                )?;
                locked_range = Some(full_range);
            }
        }

        Ok(locked_range)
    }

    /// Unlocks every mapping. Returns whether any mappings were unlocked.
    ///
    /// As with munlock(), memory locked with `MlockPinFlavor::VmarAlwaysNeed` keeps the
    /// `ZX_VMAR_OP_ALWAYS_NEED` hint, which can't be undone.
    fn munlockall(&mut self, released_mappings: &mut ReleasedMappings) -> bool {
        if self.mappings.locked_usage == 0 {
            debug_assert!(self.shadow_mappings_for_mlock.is_empty());
            return false;
        }
        let unlocked: Vec<_> = self
            .mappings
            .iter()
            .filter(|(_, mapping)| mapping.flags().contains(MappingFlags::LOCKED))
            .map(|(range, mapping)| {
                let mut mapping = mapping.clone();
                mapping.clear_mlock();
                (range.clone(), mapping)
            })
            .collect();
        for (range, mapping) in unlocked {
            released_mappings.extend(self.mappings.insert(range, mapping));
        }
        released_mappings.set_pin_map(std::mem::take(&mut self.shadow_mappings_for_mlock));
        true
    }

    /// Builds a list of page-bounded [`VmsplicePayload`] segments covering up to `max_bytes`
    /// from `buffers`.
    ///
    /// Stops at the first unmapped address, unreadable mapping, or address overflow:
    /// - If at least one segment has already been collected, returns `Ok(vmsplice_mappings)` so
    ///   `vmsplice` reports a short transfer count for the valid prefix.
    /// - If the very first byte faults or is unreadable, returns `Err(EFAULT)`.
    fn get_mappings_for_vmsplice(
        &self,
        mm: &MemoryManager,
        buffers: &UserBuffers,
        max_bytes: usize,
    ) -> Result<Vec<Arc<VmsplicePayload>>, Errno> {
        let page_size = *PAGE_SIZE as usize;
        let mut vmsplice_mappings = Vec::new();
        let mut remaining = max_bytes;

        for UserBuffer { mut address, length } in buffers.iter().copied() {
            if remaining == 0 {
                break;
            }
            // Cap the transfer to the remaining capacity in the destination pipe.
            let length = std::cmp::min(length, remaining);
            if length == 0 {
                continue;
            }
            // Look up contiguous mappings starting at `address`. If `address` itself is invalid,
            // return any segments already collected from earlier buffers before failing.
            let mappings =
                match self.get_contiguous_mappings_at(address, length, &mm.mapping_context) {
                    Ok(mappings) => mappings,
                    Err(e) => {
                        if vmsplice_mappings.is_empty() {
                            return Err(e);
                        }
                        return Ok(vmsplice_mappings);
                    }
                };
            let mut covered = 0;
            for (mapping, mut seg_len) in mappings {
                // `vmsplice` from user memory into a pipe reads from the mapping; reject mappings
                // without read permission (such as `PROT_NONE` or write-only pages).
                if !mapping.can_read() {
                    if vmsplice_mappings.is_empty() {
                        return error!(EFAULT);
                    }
                    return Ok(vmsplice_mappings);
                }
                // Split each mapping into page-aligned chunks so that each `VmsplicePayload`
                // spans at most a single page, matching Linux's per-page `pipe_buffer` granularity
                // and preserving partial progress up to a faulting page boundary.
                while seg_len > 0 && remaining > 0 {
                    let max_in_page = page_size - (address.ptr() % page_size);
                    let chunk_len = std::cmp::min(seg_len, std::cmp::min(max_in_page, remaining));
                    // Validate `next_address` before constructing `VmsplicePayload`, because
                    // `VmsplicePayload::new` registers the payload in `inflight_vmspliced_payloads`.
                    let Some(next_address) = address.checked_add(chunk_len) else {
                        if vmsplice_mappings.is_empty() {
                            return error!(EFAULT);
                        }
                        return Ok(vmsplice_mappings);
                    };
                    let vmsplice_payload = match self.get_mapping_backing(mapping) {
                        MappingBacking::Memory(m) => VmsplicePayloadSegment {
                            addr_offset: address,
                            length: chunk_len,
                            memory: m.memory().clone(),
                            memory_offset: m.address_to_offset(address),
                            should_snapshot_on_unmap: false,
                        },
                        MappingBacking::PrivateAnonymous => VmsplicePayloadSegment {
                            addr_offset: address,
                            length: chunk_len,
                            memory: mm.mapping_context.private_anonymous.backing.clone(),
                            memory_offset: address.ptr() as u64,
                            should_snapshot_on_unmap: true,
                        },
                    };
                    vmsplice_mappings.push(VmsplicePayload::new(
                        &mm.inflight_vmspliced_payloads,
                        vmsplice_payload,
                    ));

                    address = next_address;
                    seg_len -= chunk_len;
                    covered += chunk_len;
                    remaining -= chunk_len;
                }
            }
            // `get_contiguous_mappings_at` stops at the first unmapped page. If it covered fewer
            // than `length` bytes, this buffer hit an unmapped gap; stop immediately rather than
            // continuing to subsequent `iovec` entries.
            if covered < length {
                if vmsplice_mappings.is_empty() {
                    return error!(EFAULT);
                }
                return Ok(vmsplice_mappings);
            }
        }

        Ok(vmsplice_mappings)
    }

    /// Returns all the mappings starting at `addr`, and continuing until either `length` bytes have
    /// been covered or an unmapped page is reached.
    ///
    /// Mappings are returned in ascending order along with the number of bytes that intersect the
    /// requested range. The returned mappings are guaranteed to be contiguous and the total length
    /// corresponds to the number of contiguous mapped bytes starting from `addr`, i.e.:
    /// - 0 (empty iterator) if `addr` is not mapped.
    /// - exactly `length` if the requested range is fully mapped.
    /// - the offset of the first unmapped page (between 0 and `length`) if the requested range is
    ///   only partially mapped.
    ///
    /// Returns EFAULT if the requested range overflows or extends past the end of the vmar.
    fn get_contiguous_mappings_at(
        &self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
    ) -> Result<impl Iterator<Item = (&Mapping, usize)>, Errno> {
        let end_addr = addr.checked_add(length).ok_or_else(|| errno!(EFAULT))?;
        if end_addr > context.max_address() {
            return error!(EFAULT);
        }

        // Iterate over all contiguous mappings intersecting the requested range.
        let mut mappings = self.mappings.range(addr..end_addr);
        let mut prev_range_end = None;
        let mut offset = 0;
        let result = std::iter::from_fn(move || {
            if offset != length {
                if let Some((range, mapping)) = mappings.next() {
                    return match prev_range_end {
                        // If this is the first mapping that we are considering, it may not actually
                        // contain `addr` at all.
                        None if range.start > addr => None,

                        // Subsequent mappings may not be contiguous.
                        Some(prev_range_end) if range.start != prev_range_end => None,

                        // This mapping can be returned.
                        _ => {
                            let mapping_length = std::cmp::min(length, range.end - addr) - offset;
                            offset += mapping_length;
                            prev_range_end = Some(range.end);
                            Some((mapping, mapping_length))
                        }
                    };
                }
            }

            None
        });

        Ok(result)
    }

    /// Determines whether a fault at the given address could be covered by extending a growsdown
    /// mapping.
    ///
    /// If the address already belongs to a mapping, this function returns `None`. If the next
    /// mapping above the given address has the `MappingFlags::GROWSDOWN` flag, this function
    /// returns the address at which that mapping starts and the mapping itself. Otherwise, this
    /// function returns `None`.
    fn find_growsdown_mapping(&self, addr: UserAddress) -> Option<(UserAddress, &Mapping)> {
        match self.mappings.range(addr..).next() {
            Some((range, mapping)) => {
                if range.contains(&addr) {
                    // |addr| is already contained within a mapping, nothing to grow.
                    return None;
                } else if !mapping.flags().contains(MappingFlags::GROWSDOWN) {
                    // The next mapping above the given address does not have the
                    // `MappingFlags::GROWSDOWN` flag.
                    None
                } else {
                    Some((range.start, mapping))
                }
            }
            None => None,
        }
    }

    /// Determines if an access at a given address could be covered by extending a growsdown mapping
    /// and extends it if possible. Returns true if the given address is covered by a mapping.
    fn extend_growsdown_mapping_to_address(
        &mut self,
        mm: &MemoryManager,
        addr: UserAddress,
        is_write: bool,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<bool, Error> {
        let Some((mapping_low_addr, mapping_to_grow)) = self.find_growsdown_mapping(addr) else {
            return Ok(false);
        };
        if (is_write && !mapping_to_grow.can_write()) || (!is_write && !mapping_to_grow.can_read())
        {
            // Don't grow a GROWSDOWN mapping if it doesn't have the required permissions for the
            // access.
            return Ok(false);
        }
        if !mapping_to_grow.flags().contains(MappingFlags::ANONYMOUS)
            || mapping_to_grow.flags().contains(MappingFlags::SHARED)
        {
            // Only private anonymous mappings can grow.
            return Ok(false);
        }
        let low_addr = (addr - (addr.ptr() as u64 % *PAGE_SIZE))?;
        if low_addr < mm.base_addr {
            return Ok(false);
        }
        let high_addr = mapping_low_addr;

        let length = high_addr
            .ptr()
            .checked_sub(low_addr.ptr())
            .ok_or_else(|| anyhow!("Invalid growth range"))?;
        // TODO(https://fxbug.dev/571982693): Enforce RLIMIT_STACK on the total grown mapping size.
        // TODO(https://fxbug.dev/596936575): Keep growing a locked mapping locked (e.g. after
        // mlockall(MCL_CURRENT)), subject to RLIMIT_MEMLOCK.

        let before_len = released_mappings.len();
        self.map_anonymous(
            mm,
            DesiredAddress::FixedOverwrite(low_addr),
            length,
            mapping_to_grow.flags().access_flags(),
            mapping_to_grow.flags().options(),
            mapping_to_grow.name().to_owned(),
            released_mappings,
        )?;
        // `map_anonymous` must not release any additional mappings because `find_growsdown_mapping`
        // returns `None` if a mapping already exists in this range.
        assert_eq!(
            released_mappings.len(),
            before_len,
            "expected to not remove mappings by inserting, got {released_mappings:#?}"
        );
        Ok(true)
    }

    /// Reads exactly `bytes.len()` bytes of memory.
    ///
    /// # Parameters
    /// - `addr`: The address to read data from.
    /// - `bytes`: The byte array to read into.
    fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
        context: &MappingContext,
    ) -> Result<&'a mut [u8], Errno> {
        let total_len = bytes.len();
        let bytes_read = self.read_memory_partial(addr, bytes, context)?;
        if bytes_read.len() != total_len { error!(EFAULT) } else { Ok(bytes_read) }
    }

    /// Reads exactly `bytes.len()` bytes of memory from `addr`.
    ///
    /// # Parameters
    /// - `addr`: The address to read data from.
    /// - `bytes`: The byte array to read into.
    fn read_mapping_memory<'a>(
        &self,
        addr: UserAddress,
        mapping: &Mapping,
        bytes: &'a mut [MaybeUninit<u8>],
        context: &MappingContext,
    ) -> Result<&'a mut [u8], Errno> {
        if !mapping.can_read() {
            return error!(EFAULT, "read_mapping_memory called on unreadable mapping");
        }
        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(backing) => backing.read_memory(addr, bytes),
            MappingBacking::PrivateAnonymous => context.private_anonymous.read_memory(addr, bytes),
        }
    }

    /// Reads bytes starting at `addr`, continuing until either `bytes.len()` bytes have been read
    /// or no more bytes can be read.
    ///
    /// This is used, for example, to read null-terminated strings where the exact length is not
    /// known, only the maximum length is.
    ///
    /// # Parameters
    /// - `addr`: The address to read data from.
    /// - `bytes`: The byte array to read into.
    fn read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
        context: &MappingContext,
    ) -> Result<&'a mut [u8], Errno> {
        let mut bytes_read = 0;
        for (mapping, len) in self.get_contiguous_mappings_at(addr, bytes.len(), context)? {
            let next_offset = bytes_read + len;
            if self
                .read_mapping_memory(
                    (addr + bytes_read)?,
                    mapping,
                    &mut bytes[bytes_read..next_offset],
                    context,
                )
                .is_err()
            {
                break;
            }
            bytes_read = next_offset;
        }

        let initialized = &mut bytes[..bytes_read];
        // SAFETY: `initialized` is an exclusive `&'a mut [MaybeUninit<u8>]` subslice of `bytes` of
        // length `bytes_read`, which guarantees a non-null, aligned pointer with exclusive
        // provenance over a single live allocation of size `bytes_read <= bytes.len() <= isize::MAX`.
        // `MaybeUninit<u8>` has the same layout as `u8`, and each succeeded `read_mapping_memory`
        // call initialized its contiguous segment via `MemoryObject::read_uninit`
        // (`zx::Vmo::read_uninit`), so all `bytes_read` bytes in `initialized` are initialized.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(initialized.as_mut_ptr() as *mut u8, bytes_read)
        };
        Ok(bytes)
    }

    /// Like `read_memory_partial` but only returns the bytes up to and including
    /// a null (zero) byte.
    fn read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
        context: &MappingContext,
    ) -> Result<&'a mut [u8], Errno> {
        let read_bytes = self.read_memory_partial(addr, bytes, context)?;
        let max_len =
            memchr::memchr(b'\0', read_bytes).map_or(read_bytes.len(), |null_index| null_index + 1);
        Ok(&mut read_bytes[..max_len])
    }

    /// Writes the provided bytes.
    ///
    /// In case of success, the number of bytes written will always be `bytes.len()`.
    ///
    /// # Parameters
    /// - `addr`: The address to write to.
    /// - `bytes`: The bytes to write.
    fn write_memory(
        &self,
        addr: UserAddress,
        bytes: &[u8],
        context: &MappingContext,
    ) -> Result<usize, Errno> {
        let bytes_written = self.write_memory_partial(addr, bytes, context)?;
        if bytes_written != bytes.len() { error!(EFAULT) } else { Ok(bytes.len()) }
    }

    /// Writes the provided bytes to `addr`.
    ///
    /// # Parameters
    /// - `addr`: The address to write to.
    /// - `bytes`: The bytes to write to the memory object.
    fn write_mapping_memory(
        &self,
        addr: UserAddress,
        mapping: &Mapping,
        bytes: &[u8],
        context: &MappingContext,
    ) -> Result<(), Errno> {
        if !mapping.can_write() {
            return error!(EFAULT, "write_mapping_memory called on unwritable memory");
        }
        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(backing) => backing.write_memory(addr, bytes),
            MappingBacking::PrivateAnonymous => context.private_anonymous.write_memory(addr, bytes),
        }
    }

    /// Writes bytes starting at `addr`, continuing until either `bytes.len()` bytes have been
    /// written or no more bytes can be written.
    ///
    /// # Parameters
    /// - `addr`: The address to read data from.
    /// - `bytes`: The byte array to write from.
    fn write_memory_partial(
        &self,
        addr: UserAddress,
        bytes: &[u8],
        context: &MappingContext,
    ) -> Result<usize, Errno> {
        let mut bytes_written = 0;
        for (mapping, len) in self.get_contiguous_mappings_at(addr, bytes.len(), context)? {
            let next_offset = bytes_written + len;
            if self
                .write_mapping_memory(
                    (addr + bytes_written)?,
                    mapping,
                    &bytes[bytes_written..next_offset],
                    context,
                )
                .is_err()
            {
                break;
            }
            bytes_written = next_offset;
        }

        Ok(bytes_written)
    }

    fn zero_partial(
        &self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
    ) -> Result<usize, Errno> {
        let mut bytes_written = 0;
        for (mapping, len) in self.get_contiguous_mappings_at(addr, length, context)? {
            let next_offset = bytes_written + len;
            if self.zero_mapping((addr + bytes_written)?, mapping, len, context).is_err() {
                break;
            }
            bytes_written = next_offset;
        }

        Ok(bytes_written)
    }

    fn zero(
        &self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
    ) -> Result<usize, Errno> {
        let bytes_written = self.zero_partial(addr, length, context)?;
        if length != bytes_written { error!(EFAULT) } else { Ok(length) }
    }

    fn zero_mapping(
        &self,
        addr: UserAddress,
        mapping: &Mapping,
        length: usize,
        context: &MappingContext,
    ) -> Result<usize, Errno> {
        if !mapping.can_write() {
            return error!(EFAULT);
        }

        match self.get_mapping_backing(mapping) {
            MappingBacking::Memory(backing) => backing.zero(addr, length),
            MappingBacking::PrivateAnonymous => context.private_anonymous.zero(addr, length),
        }
    }

    pub fn get_mapping_backing<'a>(&self, mapping: &'a Mapping) -> &'a MappingBacking {
        mapping.get_backing_internal()
    }

    fn get_aio_context(&self, addr: UserAddress) -> Option<(Range<UserAddress>, Arc<AioContext>)> {
        let Some((range, mapping)) = self.mappings.get(addr) else {
            return None;
        };
        if range.start != addr {
            return None;
        }
        let MappingNameRef::AioContext(ref aio_context) = mapping.name() else {
            return None;
        };
        if !mapping.can_read() {
            return None;
        }
        Some((range.clone(), Arc::clone(aio_context)))
    }

    fn find_uffd(&self, addr: UserAddress) -> Option<Arc<UserFault>> {
        for userfault in self.userfaultfds.iter() {
            if let Some(userfault) = userfault.upgrade() {
                if userfault.contains_addr(addr) {
                    return Some(userfault);
                }
            }
        }
        None
    }

    /// Returns the single `UserFault` covering all of `range` when `mapping` is UFFD-registered.
    ///
    /// Returns `EFAULT` if `mapping` is UFFD-registered and `range` spans more than one
    /// `UserFault` (which can occur because adjacent mappings registered to different
    /// `userfaultfd`s coalesce in `self.mappings`, whereas on Linux they remain distinct VMAs).
    fn single_uffd_for_range(
        &self,
        mapping: &Mapping,
        range: &Range<UserAddress>,
    ) -> Result<Option<Arc<UserFault>>, Errno> {
        if !mapping.flags().contains(MappingFlags::UFFD) || range.is_empty() {
            return Ok(None);
        }
        match self.find_uffd(range.start) {
            Some(userfault) if userfault.covers_range(range) => Ok(Some(userfault)),
            _ => error!(EFAULT),
        }
    }

    fn force_write_memory(
        &mut self,
        kernel: &Kernel,
        context: &MappingContext,
        addr: UserAddress,
        bytes: &[u8],
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        if bytes.is_empty() {
            return Ok(());
        }
        let (range, mut mapping) = {
            let (r, m) = self.mappings.get(addr).ok_or_else(|| errno!(EFAULT))?;
            (r.clone(), m.clone())
        };
        if range.end < addr.saturating_add(bytes.len()) {
            track_stub!(
                TODO("https://fxbug.dev/445790710"),
                "ptrace poke across multiple mappings"
            );
            return error!(EFAULT);
        }

        // Forced writes may only copy-on-write private mappings that are allowed to become
        // writable.
        if !mapping.can_write()
            && (mapping.flags().contains(MappingFlags::SHARED) || !mapping.may_write())
        {
            // Linux returns EIO here instead of EFAULT.
            return error!(EIO);
        }

        let addr_offset = mapping.address_to_offset(addr);

        // `LAZY_PRIVATE_FILE` mappings are backed directly by the file VMO and must be moved onto
        // a writable copy-on-write child before writing, the same way `protect()` does.
        if mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE) {
            mapping = self.promote_to_private_child(
                Some(kernel),
                context,
                range,
                mapping,
                released_mappings,
            )?;
        }
        Self::mapping_vmo(context, &mapping)?
            .write(bytes, addr_offset)
            .map_err(MemoryManager::get_errno_for_vmo_err)?;
        if mapping.is_unmodified_private_file() {
            self.set_private_file_cow_modified(context, addr)?;
        }

        // Only synchronize caches if the mapping itself is currently executable; backing VMOs
        // (such as `private_anonymous`) may carry `Rights::EXECUTE` even for non-executable
        // mappings, and Zircon synchronizes the instruction cache if a mapping is later made
        // executable via `mprotect`. This is also needed after promotion, since the child is mapped
        // before it is written.
        if mapping.can_exec() {
            // Synchronize the data and instruction caches across cores and issue an instruction
            // stream barrier to avoid executing stale instructions.
            Self::mapping_memory(context, &mapping)
                .op_range(zx::VmoOp::CACHE_SYNC, addr_offset, bytes.len() as u64)
                .map_err(MemoryManager::get_errno_for_vmo_err)?;
            system_barrier(BarrierType::InstructionStream);
        }

        Ok(())
    }

    /// Marks the private file mapping at `addr` (and any other mappings sharing its backing VMO)
    /// as holding pages modified via copy-on-write, and updates the user VMAR protection of any
    /// eagerly mapped writable ones.
    ///
    /// Keeping `cow_modified` consistent across all mappings that share a private file VMO ensures
    /// that CoW modifications are tracked across both contiguous and non-contiguous splits (e.g.
    /// after `mremap()`) and allows adjacent split mappings to merge back together once their
    /// protections match.
    ///
    /// When a private file VMO is first written to, it becomes CoW-modified, and we iterate over
    /// all mappings once to mark any unmodified private file mappings backed by that same open file
    /// memory.
    fn set_private_file_cow_modified(
        &mut self,
        context: &MappingContext,
        addr: UserAddress,
    ) -> Result<(), Errno> {
        let Some((_, mapping)) = self.mappings.get(addr) else {
            return Ok(());
        };
        if !mapping.is_unmodified_private_file()
            || mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
        {
            return Ok(());
        }
        let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
            return Ok(());
        };

        let Some(file) = mapping.name().as_file().cloned() else {
            return Ok(());
        };
        let memory = backing.memory().clone();
        let mut memory_koid = None;
        let ranges: SmallVec<[Range<UserAddress>; 1]> = self
            .mappings
            .iter()
            .filter_map(|(r, m)| {
                if !m.is_unmodified_private_file()
                    || m.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
                    || m.name().as_file() != Some(&file)
                {
                    return None;
                }
                let MappingBacking::Memory(m_backing) = m.get_backing_internal() else {
                    return None;
                };
                let m_memory = m_backing.memory();
                let same_vmo = *m_memory == memory
                    || m_memory.get_koid() == *memory_koid.get_or_insert_with(|| memory.get_koid());
                same_vmo.then(|| r.clone())
            })
            .collect();

        for run_range in ranges {
            let updated = self.mappings.update_exact(&run_range, |mapping| {
                // `set_cow_modified()` adds `WRITE` to `mapping.vmar_flags()`, so update the
                // user VMAR to grant write access before marking the mapping modified.
                if mapping.mapping_mode() == MappingMode::Eager && mapping.can_write() {
                    context.protect_vmar_range(
                        run_range.start,
                        run_range.end - run_range.start,
                        mapping.flags().access_flags(),
                    )?;
                }
                mapping.set_cow_modified();
                Ok(())
            })?;
            assert!(updated, "Expected to update exactly one mapping");
        }
        Ok(())
    }

    /// Returns whether any contiguous writable mapping starting at `addr` (up to `length` bytes)
    /// is a private file mapping that is not yet recorded as modified via copy-on-write.
    fn any_writable_private_file_mappings_unmodified(
        &self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
    ) -> Result<bool, Errno> {
        Ok(self
            .get_contiguous_mappings_at(addr, length, context)?
            .take_while(|(mapping, _)| mapping.can_write())
            .any(|(mapping, _)| mapping.is_unmodified_private_file()))
    }

    /// Records that any contiguous writable private file mappings starting at `addr` (up to
    /// `length` bytes) hold pages modified via copy-on-write, and updates their user VMAR
    /// protection if they are eagerly mapped.
    fn record_writable_private_file_mappings_modified(
        &mut self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
    ) -> Result<(), Errno> {
        let mut addrs = SmallVec::<[UserAddress; 1]>::new();
        let mut cur_addr = addr;
        for (mapping, len) in self.get_contiguous_mappings_at(addr, length, context)? {
            if !mapping.can_write() {
                break;
            }
            if mapping.is_unmodified_private_file() {
                addrs.push(cur_addr);
            }
            cur_addr = (cur_addr + len)?;
        }
        for start_addr in addrs {
            self.set_private_file_cow_modified(context, start_addr)?;
        }
        Ok(())
    }

    /// Moves any writable `LAZY_PRIVATE_FILE` mappings among the contiguous writable mappings
    /// starting at `addr` (up to `length` bytes) onto copy-on-write children of their file VMOs,
    /// so that they can be written through their backing memory.
    fn promote_lazy_private_mappings_for_write(
        &mut self,
        addr: UserAddress,
        length: usize,
        context: &MappingContext,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let mut addrs = SmallVec::<[UserAddress; 1]>::new();
        let mut cur_addr = addr;
        for (mapping, len) in self.get_contiguous_mappings_at(addr, length, context)? {
            if !mapping.can_write() {
                break;
            }
            if Self::can_promote_lazy_private(mapping) {
                addrs.push(cur_addr);
            }
            cur_addr = (cur_addr + len)?;
        }
        // Promoting a mapping may also promote the adjacent ones (see
        // `collect_lazy_private_run`), which are then skipped.
        for start_addr in addrs {
            self.promote_lazy_private_for_write(context, start_addr, released_mappings)?;
        }
        Ok(())
    }

    /// Returns the memory backing `mapping`.
    fn mapping_memory<'a>(
        context: &'a MappingContext,
        mapping: &'a Mapping,
    ) -> &'a Arc<MemoryObject> {
        match mapping.get_backing_internal() {
            MappingBacking::PrivateAnonymous => &context.private_anonymous.backing,
            MappingBacking::Memory(backing) => backing.memory(),
        }
    }

    /// Returns the memory object backing `mapping` and the offset of `addr` into it.
    fn mapping_memory_at(
        context: &MappingContext,
        mapping: &Mapping,
        addr: UserAddress,
    ) -> (Arc<MemoryObject>, u64) {
        (Arc::clone(Self::mapping_memory(context, mapping)), mapping.address_to_offset(addr))
    }

    /// Returns whether returning the backing memory of `mapping` for `perms` requires acquiring
    /// the write lock to promote a writable `LAZY_PRIVATE_FILE` mapping or record copy-on-write
    /// modification.
    fn mapping_needs_cow_promotion(mapping: &Mapping, perms: ProtectionFlags) -> bool {
        let needs_promotion = mapping.can_write() && Self::can_promote_lazy_private(mapping);
        let needs_cow_modified =
            perms.contains(ProtectionFlags::WRITE) && mapping.is_unmodified_private_file();
        needs_promotion || needs_cow_modified
    }

    /// Promotes a writable `LAZY_PRIVATE_FILE` mapping at `addr` onto a private copy-on-write
    /// child if needed, records copy-on-write modification when `perms` includes `WRITE`, and
    /// returns the resulting backing memory and offset of `addr` into it.
    ///
    /// Callers must validate that `addr` is mapped with `perms` while holding the state write lock
    /// before calling this method.
    fn promote_and_get_mapping_memory(
        &mut self,
        context: &MappingContext,
        addr: UserAddress,
        perms: ProtectionFlags,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(Arc<MemoryObject>, u64), Errno> {
        self.promote_lazy_private_for_write(context, addr, released_mappings)?;
        if perms.contains(ProtectionFlags::WRITE) {
            self.set_private_file_cow_modified(context, addr)?;
        }
        let (_, mapping) = self
            .mappings
            .get(addr)
            .expect("mapping remains present while holding the state write lock");
        Ok(Self::mapping_memory_at(context, mapping, addr))
    }

    /// Validates that `[addr, addr + length)` is fully covered by contiguous, non-UFFD mappings
    /// granting `perms` over contiguous offsets of the same VMO-backed [`MemoryObject`],
    /// returning either the backing memory or indicating that one or more intersecting mappings
    /// require copy-on-write promotion or recording under the write lock.
    fn resolve_contiguous_mapping_memory(
        &self,
        context: &MappingContext,
        addr: UserAddress,
        length: usize,
        perms: ProtectionFlags,
        private_anonymous: PrivateAnonymousBehavior,
    ) -> Result<ContiguousMappingMemory, Errno> {
        debug_assert!(length > 0);
        let mut cur_addr = addr;
        let mut covered = 0usize;
        let mut access_denied = false;
        let mut unsupported = false;
        let mut needs_cow_promotion = false;
        let mut first: Option<(&Arc<MemoryObject>, u64)> = None;

        for (mapping, seg_len) in self.get_contiguous_mappings_at(addr, length, context)? {
            if !mapping.flags().access_flags().contains(perms) {
                access_denied = true;
            }

            if mapping.flags().contains(MappingFlags::UFFD)
                || (private_anonymous == PrivateAnonymousBehavior::Disallow
                    && matches!(
                        self.get_mapping_backing(mapping),
                        MappingBacking::PrivateAnonymous
                    ))
            {
                unsupported = true;
            }

            let seg_memory = Self::mapping_memory(context, mapping);
            if seg_memory.as_vmo().is_none() {
                unsupported = true;
            }
            let seg_offset = mapping.address_to_offset(cur_addr);

            match first {
                None => first = Some((seg_memory, seg_offset)),
                Some((first_memory, first_offset)) => {
                    let expected_offset = first_offset.checked_add(covered as u64);
                    if !Arc::ptr_eq(first_memory, seg_memory) || expected_offset != Some(seg_offset)
                    {
                        unsupported = true;
                    }
                }
            }

            if Self::mapping_needs_cow_promotion(mapping, perms) {
                needs_cow_promotion = true;
            }

            covered += seg_len;
            cur_addr = (cur_addr + seg_len)?;
        }

        if covered != length {
            return error!(EFAULT);
        }
        if access_denied {
            return error!(EACCES);
        }
        if unsupported {
            return error!(ENOTSUP);
        }

        if needs_cow_promotion {
            Ok(ContiguousMappingMemory::NeedsPromotion)
        } else {
            let (memory, offset) =
                first.expect("covered == length > 0 implies at least one mapping");
            Ok(ContiguousMappingMemory::Ready(Arc::clone(memory), offset))
        }
    }

    /// Promotes any writable `LAZY_PRIVATE_FILE` mappings in `[addr, addr + length)` onto private
    /// copy-on-write children, records copy-on-write modification when `perms` includes `WRITE`,
    /// re-validates `[addr, addr + length)`, and returns the resulting backing memory and starting
    /// offset of `addr` into it.
    ///
    /// Callers must first validate via [`Self::resolve_contiguous_mapping_memory`] under the state
    /// write lock that `[addr, addr + length)` has no coverage, permission, or unsupported-backing
    /// errors and requires copy-on-write promotion or recording.
    fn promote_and_get_contiguous_mapping_memory(
        &mut self,
        context: &MappingContext,
        addr: UserAddress,
        length: usize,
        perms: ProtectionFlags,
        private_anonymous: PrivateAnonymousBehavior,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(Arc<MemoryObject>, u64), Errno> {
        // Walk the full span without stopping at non-writable mappings so `READ` requests spanning
        // mixed read-only and writable `mprotect`-split `LAZY_PRIVATE_FILE` pieces still promote
        // the writable pieces (along with contiguous `LAZY_PRIVATE_FILE` neighbors in their run).
        let mut promote_addrs = SmallVec::<[UserAddress; 1]>::new();
        let mut cur_addr = addr;
        for (mapping, seg_len) in self.get_contiguous_mappings_at(addr, length, context)? {
            if mapping.can_write() && Self::can_promote_lazy_private(mapping) {
                promote_addrs.push(cur_addr);
            }
            cur_addr = (cur_addr + seg_len)?;
        }
        for start_addr in promote_addrs {
            self.promote_lazy_private_for_write(context, start_addr, released_mappings)?;
        }

        if perms.contains(ProtectionFlags::WRITE) {
            // Re-validate contiguity after promotion before recording CoW modifications so we never
            // mark mappings modified if promotion leaves segments on distinct backing objects.
            match self.resolve_contiguous_mapping_memory(
                context,
                addr,
                length,
                perms - ProtectionFlags::WRITE,
                private_anonymous,
            )? {
                ContiguousMappingMemory::Ready(_, _) => {}
                ContiguousMappingMemory::NeedsPromotion => {
                    unreachable!("all writable lazy private mappings in range were promoted");
                }
            }

            let mut cow_addrs = SmallVec::<[UserAddress; 1]>::new();
            let mut cur_addr = addr;
            for (mapping, seg_len) in self.get_contiguous_mappings_at(addr, length, context)? {
                if mapping.is_unmodified_private_file() {
                    cow_addrs.push(cur_addr);
                }
                cur_addr = (cur_addr + seg_len)?;
            }
            for start_addr in cow_addrs {
                self.set_private_file_cow_modified(context, start_addr)?;
            }
        }

        match self.resolve_contiguous_mapping_memory(
            context,
            addr,
            length,
            perms,
            private_anonymous,
        )? {
            ContiguousMappingMemory::Ready(memory, offset) => Ok((memory, offset)),
            ContiguousMappingMemory::NeedsPromotion => {
                unreachable!("all required CoW promotions and modifications were applied");
            }
        }
    }

    /// Returns the VMO backing `mapping`, or `EFAULT` if it isn't backed by a VMO.
    fn mapping_vmo<'a>(
        context: &'a MappingContext,
        mapping: &'a Mapping,
    ) -> Result<&'a zx::Vmo, Errno> {
        Self::mapping_memory(context, mapping).as_vmo().ok_or_else(|| errno!(EFAULT))
    }

    fn set_brk(
        &mut self,
        current_task: &CurrentTask,
        mm: &MemoryManager,
        addr: UserAddress,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<UserAddress, Errno> {
        let rlimit_data = std::cmp::min(
            PROGRAM_BREAK_LIMIT,
            current_task.thread_group().get_rlimit(Resource::DATA),
        );

        let brk = match self.brk.clone() {
            None => {
                let brk = ProgramBreak { base: self.brk_origin, current: self.brk_origin };
                self.brk = Some(brk.clone());
                brk
            }
            Some(brk) => brk,
        };

        let Ok(last_address) = brk.base + rlimit_data else {
            // The requested program break is out-of-range. We're supposed to simply
            // return the current program break.
            return Ok(brk.current);
        };

        if addr < brk.base || addr > last_address {
            // The requested program break is out-of-range. We're supposed to simply
            // return the current program break.
            return Ok(brk.current);
        }

        let Ok(old_end) = brk.current.round_up(*PAGE_SIZE) else {
            return Ok(brk.current);
        };
        let Ok(new_end) = addr.round_up(*PAGE_SIZE) else {
            return Ok(brk.current);
        };
        if new_end > mm.maximum_valid_user_address {
            return Ok(brk.current);
        }

        match new_end.cmp(&old_end) {
            std::cmp::Ordering::Less => {
                // Shrinking the program break removes any mapped pages in the
                // affected range, regardless of whether they were actually program
                // break pages, or other mappings.
                let delta = old_end - new_end;

                if self.unmap(mm, new_end, delta, released_mappings).is_err() {
                    return Ok(brk.current);
                }
            }
            std::cmp::Ordering::Greater => {
                let range = old_end..new_end;
                let delta = new_end - old_end;

                // Check for mappings over the program break region.
                if self.mappings.range(range).next().is_some() {
                    return Ok(brk.current);
                }

                if self
                    .map_anonymous(
                        mm,
                        DesiredAddress::FixedOverwrite(old_end),
                        delta,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        MappingOptions::ANONYMOUS,
                        MappingName::Heap,
                        released_mappings,
                    )
                    .is_err()
                {
                    return Ok(brk.current);
                }
            }
            _ => {}
        };

        // Any required updates to the program break succeeded, so update internal state.
        let mut new_brk = brk;
        new_brk.current = addr;
        self.brk = Some(new_brk);

        Ok(addr)
    }

    fn register_with_uffd(
        &mut self,
        mm: &MemoryManager,
        addr: UserAddress,
        length: usize,
        userfault: &Arc<UserFault>,
        mode: FaultRegisterMode,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let end_addr = addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?;
        let range_for_op = addr..end_addr;
        self.ensure_range_mapped_in_user_vmar(
            addr,
            Some(length),
            &mm.mapping_context,
            released_mappings,
        )?;

        let mut updates = vec![];

        for (range, mapping) in self.mappings.range(range_for_op.clone()) {
            if !mapping.private_anonymous() {
                track_stub!(TODO("https://fxbug.dev/391599171"), "uffd for shmem and hugetlbfs");
                return error!(EINVAL);
            }
            if mapping.flags().contains(MappingFlags::UFFD) {
                return error!(EBUSY);
            }
            let range = range.intersect(&range_for_op);
            let mut mapping = mapping.clone();
            mapping.set_uffd(mode);
            updates.push((range, mapping));
        }
        if updates.is_empty() {
            return error!(EINVAL);
        }

        mm.mapping_context
            .protect_vmar_range(addr, length, ProtectionFlags::empty())
            .expect("Failed to remove protections on uffd-registered range");

        // Use a separate loop to avoid mutating the mappings structure while iterating over it.
        for (range, mapping) in updates {
            released_mappings.extend(self.mappings.insert(range, mapping));
        }

        userfault.insert_pages(range_for_op, false);

        Ok(())
    }

    fn unregister_range_from_uffd(
        &mut self,
        mm: &MemoryManager,
        userfault: &Arc<UserFault>,
        addr: UserAddress,
        length: usize,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let end_addr = addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?;
        let range_for_op = addr..end_addr;
        let mut updates = vec![];

        for (range, mapping) in self.mappings.range(range_for_op.clone()) {
            if !mapping.private_anonymous() {
                track_stub!(TODO("https://fxbug.dev/391599171"), "uffd for shmem and hugetlbfs");
                return error!(EINVAL);
            }
            if mapping.flags().contains(MappingFlags::UFFD) {
                let range = range.intersect(&range_for_op);
                if userfault.remove_pages(range.clone()) {
                    let mut mapping = mapping.clone();
                    mapping.clear_uffd();
                    updates.push((range, mapping));
                }
            }
        }
        for (range, mapping) in updates {
            let length = range.end - range.start;
            let restored_flags = mapping.vmar_flags().access_flags();

            released_mappings.extend(self.mappings.insert(range.clone(), mapping));

            mm.mapping_context
                .protect_vmar_range(range.start, length, restored_flags)
                .expect("Failed to restore original protection bits on uffd-registered range");
        }
        Ok(())
    }

    fn unregister_uffd(
        &mut self,
        mm: &MemoryManager,
        userfault: &Arc<UserFault>,
        released_mappings: &mut ReleasedMappings,
    ) {
        let mut updates = vec![];

        for (range, mapping) in self.mappings.iter() {
            if mapping.flags().contains(MappingFlags::UFFD) {
                for range in userfault.get_registered_pages_overlapping_range(range.clone()) {
                    let mut mapping = mapping.clone();
                    mapping.clear_uffd();
                    updates.push((range, mapping));
                }
            }
        }
        // Use a separate loop to avoid mutating the mappings structure while iterating over it.
        for (range, mapping) in updates {
            let length = range.end - range.start;
            let restored_flags = mapping.vmar_flags().access_flags();
            released_mappings.extend(self.mappings.insert(range.clone(), mapping));
            // We can't recover from an error here as this is run during the cleanup.
            mm.mapping_context
                .protect_vmar_range(range.start, length, restored_flags)
                .expect("Failed to restore original protection bits on uffd-registered range");
        }

        userfault.remove_pages(
            UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)
                ..UserAddress::from_ptr(RESTRICTED_ASPACE_HIGHEST_ADDRESS),
        );

        let weak_userfault = Arc::downgrade(userfault);
        self.userfaultfds.retain(|uf| !Weak::ptr_eq(uf, &weak_userfault));
    }

    fn set_mapping_name(
        &mut self,
        addr: UserAddress,
        end: UserAddress,
        new_name: MappingName,
        memories_to_name: &mut SmallVec<[Arc<MemoryObject>; 1]>,
        released_mappings: &mut ReleasedMappings,
    ) -> Result<(), Errno> {
        let mappings_in_range: SmallVec<[(Range<UserAddress>, Mapping); 2]> =
            self.mappings.range(addr..end).map(|(r, m)| (r.clone(), m.clone())).collect();

        if mappings_in_range.is_empty() {
            return error!(EINVAL);
        }
        if !mappings_in_range[0].0.contains(&addr) {
            return error!(ENOMEM);
        }

        let mut last_range_end = None;
        // Update whole-mapping renames in-place via `update_exact`, and fall back to cloning and
        // inserting when splitting a range or after a neighbor merge.
        for (orig_range, mut mapping) in mappings_in_range {
            match mapping.name() {
                MappingNameRef::None
                | MappingNameRef::Stack
                | MappingNameRef::Heap
                | MappingNameRef::Vma(_)
                | MappingNameRef::Vdso
                | MappingNameRef::Vvar => {}
                MappingNameRef::File(_)
                | MappingNameRef::Ashmem(_)
                | MappingNameRef::AioContext(_) => {
                    // It's invalid to assign an anonymous VMA name to a file-backed mapping.
                    return error!(EBADF);
                }
            }
            let range = std::cmp::max(orig_range.start, addr)..std::cmp::min(orig_range.end, end);
            // Reject partial renames that would split a `DONT_SPLIT` mapping (such as `[vdso]`) or
            // `[vvar]` (which is mapped without `DONT_SPLIT` during ELF loading, but still cannot
            // be partially renamed).
            if orig_range != range
                && (mapping.flags().contains(MappingFlags::DONT_SPLIT)
                    || matches!(mapping.name(), MappingNameRef::Vvar))
            {
                return error!(EINVAL);
            }

            if let Some(last_range_end) = last_range_end {
                if last_range_end != range.start {
                    // The name must apply to a contiguous range of mapped pages.
                    return error!(ENOMEM);
                }
            }
            last_range_end = Some(range.end.round_up(*PAGE_SIZE)?);
            if matches!(mapping.name(), MappingNameRef::Vdso | MappingNameRef::Vvar) {
                // Naming a full `[vdso]` or `[vvar]` range succeeds on Linux while preserving the
                // special mapping name in `/proc/[pid]/maps`; keep `MappingName::Vdso`/`Vvar` and
                // avoid mutating shared kernel VMO names.
                continue;
            }
            // TODO(b/310255065): We have no place to store names in a way visible to programs outside of Starnix
            // such as memory analysis tools.
            if let MappingBacking::Memory(backing) = self.get_mapping_backing(&mapping) {
                let memory = backing.memory();
                if !memories_to_name.iter().any(|existing| Arc::ptr_eq(existing, memory)) {
                    memories_to_name.push(Arc::clone(memory));
                }
            }
            if orig_range == range && mapping.name() == new_name {
                continue;
            }
            let updated_in_place = if orig_range == range {
                self.mappings.update_exact::<_, Errno>(&range, |m| {
                    m.set_name(new_name.clone());
                    Ok(())
                })?
            } else {
                false
            };
            if !updated_in_place {
                mapping.set_name(new_name.clone());
                released_mappings.extend(self.mappings.insert(range, mapping));
            }
        }
        if let Some(last_range_end) = last_range_end {
            if last_range_end < end {
                // The name must apply to a contiguous range of mapped pages.
                return error!(ENOMEM);
            }
        }
        Ok(())
    }
}

/// The memory pinning shadow process used for `mlock()` and `tmpfs -o noswap`.
///
/// Uses its own distinct shadow process so that it doesn't interfere with other uses of memory
/// pinning.
pub struct MlockShadowProcess(memory_pinning::ShadowProcess);

impl MlockShadowProcess {
    /// Returns the kernel's shared memory-pinning shadow process, initializing it on first use.
    pub fn get_or_try_init(kernel: &Kernel) -> Result<Arc<Self>, Errno> {
        kernel.expando.get_or_try_init(|| {
            memory_pinning::ShadowProcess::new(zx::Name::new_lossy("starnix_mlock_pins"))
                .map(MlockShadowProcess)
                .map_err(|e| from_status_like_fdio!(e))
        })
    }

    /// Returns the kernel's shared memory-pinning shadow process if it has been initialized.
    pub fn peek(kernel: &Kernel) -> Option<Arc<Self>> {
        kernel.expando.peek::<Self>()
    }

    /// Pins `[offset..offset + length]` of `vmo` in the shadow process VMAR.
    pub fn pin_pages(
        &self,
        vmo: &zx::Vmo,
        offset: u64,
        length: usize,
    ) -> Result<Arc<PinnedMapping>, Errno> {
        self.0.pin_pages(vmo, offset, length)
    }

    /// Returns whether `koid` is currently pinned in this mlock shadow process (via `pin_pages` or
    /// `pin_in_same_vmar`).
    ///
    /// Because all pins share a single shadow address space, a `true` result represents at most
    /// `+1` in Zircon's `ZX_INFO_VMO` `share_count` regardless of how many ranges are pinned.
    pub fn is_vmo_pinned(&self, koid: zx::Koid) -> bool {
        self.0.is_vmo_pinned(koid)
    }

    /// Returns the koids of the VMOs currently mapped into the mlock shadow process, or an empty
    /// `Vec` if the shadow process has not been initialized.
    #[cfg(test)]
    pub fn pinned_vmo_koids(kernel: &Kernel) -> Vec<zx::Koid> {
        Self::pinned_mappings(kernel).into_iter().map(|(koid, _, _)| koid).collect()
    }

    /// Returns `(vmo_koid, vmo_offset, size)` for each mapping currently pinned in the mlock
    /// shadow process, sorted by `(vmo_koid, vmo_offset, size)`, or an empty `Vec` if the shadow
    /// process has not been initialized.
    #[cfg(test)]
    pub fn pinned_mappings(kernel: &Kernel) -> Vec<(zx::Koid, u64, usize)> {
        let Some(shadow_process) = Self::peek(kernel) else {
            return Vec::new();
        };
        let mut mappings: Vec<_> = shadow_process
            .0
            .vmar()
            .maps_vec()
            .expect("maps_vec")
            .iter()
            .filter_map(|map| match map.details() {
                zx::MapDetails::Mapping(details) => {
                    Some((details.vmo_koid, details.vmo_offset, map.size))
                }
                _ => None,
            })
            .collect();
        mappings.sort_unstable();
        mappings
    }
}

impl MemoryManager {
    /// Ensures that the mapping at `addr` (if `length` is `None`) or all mappings intersecting
    /// `addr..(addr + len)` (if `length` is `Some(len)` with `len > 0`) are mapped in the user VMAR
    /// for reading.
    ///
    /// Returns `true` if any mappings were updated in the user VMAR.
    pub fn ensure_range_mapped_in_user_vmar(
        &self,
        addr: UserAddress,
        length: Option<usize>,
    ) -> Result<bool, Errno> {
        self.ensure_range_mapped_in_user_vmar_for_access(addr, length, MappingAccess::ForReading)
    }

    /// Ensures that the mapping at `addr` (if `length` is `None`) or all mappings intersecting
    /// `addr..(addr + len)` (if `length` is `Some(len)` with `len > 0`) are mapped in the user VMAR
    /// with the permissions needed for `access`.
    ///
    /// Returns `true` if any mappings were updated in the user VMAR.
    fn ensure_range_mapped_in_user_vmar_for_access(
        &self,
        addr: UserAddress,
        length: Option<usize>,
        access: MappingAccess,
    ) -> Result<bool, Errno> {
        self.ensure_ranges_mapped_in_user_vmar_for_access(std::iter::once((addr, length)), access)
    }

    /// Ensures that any mappings in `ranges` are mapped in the user VMAR with the permissions
    /// needed for `access`.
    ///
    /// For each `(addr, length)` item, `length: None` handles a fault at the single address `addr`
    /// (updating the mapping covering `addr`), whereas `length: Some(len)` (with `len > 0`) updates
    /// all mappings intersecting the range `addr..(addr + len)`. Returns `true` if any mappings
    /// were updated in the user VMAR.
    ///
    /// Intended for fault and user-buffer access; intentionally does not invalidate `cached_stats`.
    /// For `/proc/[pid]` accounting walks that bulk-materialize the address space, use
    /// [`Self::materialize_all_lazy_mappings_for_stats`].
    pub fn ensure_ranges_mapped_in_user_vmar_for_access<I>(
        &self,
        ranges: I,
        access: MappingAccess,
    ) -> Result<bool, Errno>
    where
        I: IntoIterator<Item = (UserAddress, Option<usize>)>,
        I::IntoIter: Clone,
    {
        self.ensure_ranges_mapped_in_user_vmar_inner(
            ranges, access, /* invalidate_stats = */ false,
        )
    }

    /// Materializes all `MappingMode::Lazy` entries across the address space into `user_vmar` for
    /// `/proc/[pid]` accounting (such as `smaps`) so their resident and swap pages appear in
    /// `ZX_INFO_VMAR_MAPS`, invalidating `cached_stats` whenever mappings may have been flushed.
    ///
    /// Uses `MappingAccess::ForReading` so unmodified writable `LAZY_PRIVATE_FILE` mappings are not
    /// promoted onto Copy-on-Write children just to inspect stats. For fault or user-buffer access
    /// (which should not invalidate `cached_stats`), use [`Self::ensure_range_mapped_in_user_vmar`]
    /// or [`Self::ensure_ranges_mapped_in_user_vmar_for_access`] instead.
    pub(super) fn materialize_all_lazy_mappings_for_stats(&self) -> Result<(), Errno> {
        self.ensure_ranges_mapped_in_user_vmar_inner(
            std::iter::once((UserAddress::from(0), Some(self.maximum_valid_user_address.ptr()))),
            MappingAccess::ForReading,
            /* invalidate_stats = */ true,
        )
        .map(|_| ())
    }

    fn ensure_ranges_mapped_in_user_vmar_inner<I>(
        &self,
        ranges: I,
        access: MappingAccess,
        invalidate_stats: bool,
    ) -> Result<bool, Errno>
    where
        I: IntoIterator<Item = (UserAddress, Option<usize>)>,
        I::IntoIter: Clone,
    {
        // Fast path: for reads, `mapping_needs_vmar_update` is true only for `MappingMode::Lazy`
        // mappings. Lazy mappings are created in `snapshot_of` before publication or derived from
        // existing lazy mappings in the same address space (such as via `mremap`), so an address
        // space that starts with none never gains one.
        let ranges = ranges.into_iter();
        if access == MappingAccess::ForReading && !self.has_lazy_mappings {
            debug_assert!(
                !self.state.read().any_ranges_need_vmar_update(ranges, access),
                "MemoryManager::has_lazy_mappings is false but a read range needs a VMAR update"
            );
            return Ok(false);
        }
        if !self.state.read().any_ranges_need_vmar_update(ranges.clone(), access) {
            return Ok(false);
        }
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result = state.ensure_ranges_mapped_in_user_vmar_for_access(
            ranges,
            access,
            &self.mapping_context,
            &mut released_mappings,
        );
        if invalidate_stats && !matches!(result, Ok(false)) {
            // Invalidate the cached stats while the state is still locked, so that no `get_stats`
            // call that locks the state after this change uses or caches stats from before it.
            // Invalidate unless we know nothing was flushed: a mid-batch error may have already
            // mapped earlier ranges into `user_vmar`.
            self.invalidate_cached_stats();
        }
        released_mappings.finalize(state);
        result
    }

    /// Releases private anonymous memory for an exiting process (`process_mrelease(2)`).
    pub fn mrelease(&self) -> Result<(), Errno> {
        // Acquire `self.state.write()` to serialize against concurrent mapping or `vmsplice(2)`
        // operations, and snapshot any in-flight `vmsplice(2)` pipe segments backed by private
        // anonymous pages before zeroing the backing memory object.
        let _state = self.state.write();
        let base = UserAddress::from_ptr(self.mapping_context.user_vmar_info.base);
        let len = self.mapping_context.user_vmar_info.len;
        let end = base.checked_add(len).ok_or_else(|| errno!(EINVAL))?;
        self.inflight_vmspliced_payloads
            .handle_unmapping(&self.mapping_context.private_anonymous.backing, &(base..end))?;
        self.mapping_context.private_anonymous.zero(base, len)?;
        self.clear_cached_stats();
        Ok(())
    }

    /// Returns the number of private populated anonymous bytes (both uncompressed and compressed,
    /// excluding pages shared across copy-on-write snapshot clones) via a single `ZX_INFO_VMO`
    /// query on the backing private anonymous VMO.
    pub fn populated_private_anonymous_bytes(&self) -> Result<u64, Errno> {
        self.mapping_context.private_anonymous.populated_private_bytes()
    }

    pub fn summarize(&self, summary: &mut crate::mm::MappingSummary) {
        let state = self.state.read();
        for (_, mapping) in state.mappings.iter() {
            summary.add(&state, mapping);
        }
    }

    /// Returns page-bounded [`VmsplicePayload`] segments for up to `max_bytes` across `buffers`,
    /// stopping at the first unmapped or unreadable page.
    pub fn get_mappings_for_vmsplice(
        &self,
        buffers: &UserBuffers,
        max_bytes: usize,
    ) -> Result<Vec<Arc<VmsplicePayload>>, Errno> {
        self.state.read().get_mappings_for_vmsplice(self, buffers, max_bytes)
    }

    pub fn has_same_address_space(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }

    /// Returns whether the mapping at `addr`, if any, allows writing (if `is_write`) or reading it.
    fn mapping_allows_access(&self, addr: UserAddress, is_write: bool) -> bool {
        self.state.read().mappings.get(addr).is_some_and(|(_, mapping)| {
            if is_write { mapping.can_write() } else { mapping.can_read() }
        })
    }

    /// Transfers up to `len` bytes starting at `addr` by repeatedly invoking `transfer_fn(cur_addr,
    /// offset)` (`cur_addr == addr + offset`, `offset < len`), returning the total number of bytes
    /// transferred before stopping.
    ///
    /// `transfer_fn` should transfer as many contiguous accessible bytes in `cur_addr..(addr + len)`
    /// as possible and return:
    /// - `Ok(ControlFlow::Break(num_copied))` when a caller-defined stop condition is reached (such
    ///   as a NUL terminator), ending the loop immediately with `offset + num_copied` bytes.
    /// - `Ok(ControlFlow::Continue(num_copied))` otherwise. If `offset + num_copied < len`, the
    ///   transfer stopped at a fault at `addr + offset + num_copied`; the loop attempts to resolve
    ///   the fault and continue, or stops and returns the partial byte count if it cannot.
    fn unified_transfer_loop<F>(
        &self,
        addr: UserAddress,
        len: usize,
        is_write: bool,
        mut transfer_fn: F,
    ) -> Result<usize, Errno>
    where
        F: FnMut(UserAddress, usize) -> Result<ControlFlow<usize, usize>, Errno>,
    {
        // A usercopy fault acquires MemoryManagerStateLock via
        // ensure_range_mapped_in_user_vmar_for_access or extend_growsdown_mapping_to_address.
        // Assert lock ordering upfront so lockdep catches callers holding higher-level locks even
        // when the user buffer is resident.
        assert_lock_level::<MemoryManagerStateLock>();
        let mut copied = 0;
        // The address at which the transfer was last retried because the mapping allowed it.
        let mut retried_fault_addr = None;
        while copied < len {
            match transfer_fn((addr + copied)?, copied)? {
                ControlFlow::Continue(num_copied) => {
                    copied += num_copied;
                    if copied < len {
                        let fault_addr = (addr + copied)?;
                        // If we successfully mapped a lazy mapping (or enabled write access to a
                        // writable private file mapping), retry the copy.
                        // Otherwise, this might be a permission fault or invalid address, so we
                        // stop and return the partial result.
                        //
                        // NOTE: We lazily materialize mappings one page at a time here.
                        // An alternative approach would be to materialize the entire range
                        // or the first mapping up front. That might avoid bouncing between
                        // threads on faults, but adds overhead (locks and range lookups)
                        // if the memory is already mapped. We use the reactive approach
                        // for now, but this could be tuned in the future.
                        let access = if is_write {
                            MappingAccess::ForWriting
                        } else {
                            MappingAccess::ForReading
                        };
                        if self.ensure_range_mapped_in_user_vmar_for_access(
                            fault_addr, /* length = */ None, access,
                        )? {
                            continue;
                        }
                        // A failed transfer can also be resolved by extending a GROWSDOWN mapping
                        // above, if there is one.
                        match self.extend_growsdown_mapping_to_address(fault_addr, is_write) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(e) => {
                                log_warn!("Error extending growsdown mapping: {e}");
                            }
                        }
                        // The transfer may have failed because of a race between updating the
                        // mapping's VMAR permissions (e.g. when another thread concurrently
                        // enables write access on a private file mapping or unregisters uffd) and
                        // the usercopy fault. Retry once if the mapping allows the access.
                        if retried_fault_addr != Some(fault_addr)
                            && self.mapping_allows_access(fault_addr, is_write)
                        {
                            retried_fault_addr = Some(fault_addr);
                            continue;
                        }
                        break;
                    }
                }
                ControlFlow::Break(num_copied) => {
                    copied += num_copied;
                    break;
                }
            }
        }
        Ok(copied)
    }

    /// Finalizes a partially-initialized `MaybeUninit<u8>` buffer after reading `copied` bytes.
    ///
    /// Returns `error!(EFAULT)` if `copied == 0` and `!bytes.is_empty()`.
    ///
    /// # Safety
    /// The caller must guarantee that the first `copied` bytes of `bytes` (`bytes[..copied]`)
    /// have been initialized, and `copied <= bytes.len()`.
    unsafe fn finalize_partial_read<'a>(
        bytes: &'a mut [MaybeUninit<u8>],
        copied: usize,
    ) -> Result<&'a mut [u8], Errno> {
        if copied == 0 && !bytes.is_empty() {
            return error!(EFAULT);
        }
        let initialized = &mut bytes[..copied];
        // SAFETY: `initialized` is an exclusive `&'a mut [MaybeUninit<u8>]` subslice of `bytes` of
        // length `copied`, which guarantees a non-null, aligned pointer with exclusive provenance
        // over a single live allocation of size `copied <= bytes.len() <= isize::MAX`.
        // `MaybeUninit<u8>` has the same layout as `u8`, and the caller guarantees that all
        // `copied` bytes in `initialized` are initialized.
        Ok(unsafe { std::slice::from_raw_parts_mut(initialized.as_mut_ptr() as *mut u8, copied) })
    }

    pub fn unified_read_memory<'a>(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        let total_len = bytes.len();
        let bytes_read = self.unified_read_memory_partial(current_task, addr, bytes)?;
        if bytes_read.len() < total_len { error!(EFAULT) } else { Ok(bytes_read) }
    }

    /// Transfers up to `len` bytes starting at `addr` against backing memory objects by repeatedly
    /// invoking `transfer_fn(&state, cur_addr, offset)`, returning the total number of bytes
    /// transferred.
    ///
    /// `transfer_fn` follows the same `ControlFlow` contract as [`Self::unified_transfer_loop`]:
    /// `Break(num_copied)` ends the transfer immediately (e.g. on a NUL terminator), while
    /// `Continue(num_copied)` with `offset + num_copied < len` indicates an unmapped or
    /// inaccessible boundary at `addr + offset + num_copied`.
    fn syscall_transfer_loop<F>(
        &self,
        addr: UserAddress,
        len: usize,
        is_write: bool,
        mut transfer_fn: F,
    ) -> Result<usize, Errno>
    where
        F: FnMut(
            &MemoryManagerState,
            UserAddress,
            usize,
        ) -> Result<ControlFlow<usize, usize>, Errno>,
    {
        let mut copied = 0;
        while copied < len {
            let cur_addr = (addr + copied)?;
            let flow = {
                let state = self.state.read();
                if is_write
                    && state.any_writable_private_file_mappings_unmodified(
                        cur_addr,
                        len - copied,
                        &self.mapping_context,
                    )?
                {
                    std::mem::drop(state);
                    let mut state = self.state.write();
                    // Writable `LAZY_PRIVATE_FILE` mappings are backed directly by the file VMO,
                    // which can't be written, so move them onto a copy-on-write child first.
                    let mut released_mappings = ReleasedMappings::default();
                    let res = (|| {
                        state.promote_lazy_private_mappings_for_write(
                            cur_addr,
                            len - copied,
                            &self.mapping_context,
                            &mut released_mappings,
                        )?;
                        let flow = transfer_fn(&state, cur_addr, copied)?;
                        let (ControlFlow::Continue(num_copied) | ControlFlow::Break(num_copied)) =
                            flow;
                        if num_copied > 0 {
                            if let Err(e) = state.record_writable_private_file_mappings_modified(
                                cur_addr,
                                num_copied,
                                &self.mapping_context,
                            ) {
                                log_error!(
                                    "Failed to record private file CoW modification after write: {e}"
                                );
                                return Ok(ControlFlow::Break(num_copied));
                            }
                        }
                        Ok(flow)
                    })();
                    released_mappings.finalize(state);
                    res?
                } else {
                    transfer_fn(&state, cur_addr, copied)?
                }
            };
            match flow {
                ControlFlow::Continue(num_copied) => {
                    copied += num_copied;
                    if copied < len {
                        let fault_addr = (addr + copied)?;
                        match self.extend_growsdown_mapping_to_address(fault_addr, is_write) {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(e) => {
                                log_warn!("Error extending growsdown mapping: {e}");
                            }
                        }
                        break;
                    }
                }
                ControlFlow::Break(num_copied) => {
                    copied += num_copied;
                    break;
                }
            }
        }
        Ok(copied)
    }

    pub fn syscall_read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        let total_len = bytes.len();
        let bytes_read = self.syscall_read_memory_partial(addr, bytes)?;
        if bytes_read.len() < total_len { error!(EFAULT) } else { Ok(bytes_read) }
    }

    pub fn unified_read_memory_partial_until_null_byte<'a>(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        debug_assert!(self.has_same_address_space(&current_task.mm().unwrap()));

        let copied = self.unified_transfer_loop(
            addr,
            bytes.len(),
            /*is_write=*/ false,
            |cur_addr, offset| {
                let (read_bytes, _unread_bytes) =
                    usercopy().copyin_until_null_byte(cur_addr.ptr(), &mut bytes[offset..]);

                let num_copied = read_bytes.len();
                if read_bytes.last().map(|b| *b == 0).unwrap_or(false) {
                    Ok(ControlFlow::Break(num_copied))
                } else {
                    Ok(ControlFlow::Continue(num_copied))
                }
            },
        )?;
        // SAFETY: Each iteration of `unified_transfer_loop` initializes `read_bytes.len()`
        // contiguous bytes starting at `offset` via `usercopy().copyin_until_null_byte`, so the
        // first `copied` bytes of `bytes` are initialized and `copied <= bytes.len()`.
        unsafe { Self::finalize_partial_read(bytes, copied) }
    }

    pub fn syscall_read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        let copied = self.syscall_transfer_loop(
            addr,
            bytes.len(),
            /*is_write=*/ false,
            |state, cur_addr, offset| {
                let read_bytes = state.read_memory_partial_until_null_byte(
                    cur_addr,
                    &mut bytes[offset..],
                    &self.mapping_context,
                )?;
                let num_copied = read_bytes.len();
                if read_bytes.last().map(|b| *b == 0).unwrap_or(false) {
                    Ok(ControlFlow::Break(num_copied))
                } else {
                    Ok(ControlFlow::Continue(num_copied))
                }
            },
        )?;
        // SAFETY: Each iteration of `syscall_transfer_loop` initializes `read_bytes.len()`
        // contiguous bytes starting at `offset` via `read_memory_partial_until_null_byte`
        // (`MemoryObject::read_uninit`), so the first `copied` bytes of `bytes` are initialized
        // and `copied <= bytes.len()`.
        unsafe { Self::finalize_partial_read(bytes, copied) }
    }

    /// Returns `error!(EFAULT)` if `addr..addr + len` is non-empty and overflows `usize` or falls
    /// outside `self.base_addr..self.maximum_valid_user_address`.
    #[inline]
    fn check_user_range(&self, addr: UserAddress, len: usize) -> Result<(), Errno> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or_else(|| errno!(EFAULT))?;
        if addr < self.base_addr || end > self.maximum_valid_user_address {
            return error!(EFAULT);
        }
        Ok(())
    }

    pub fn unified_read_memory_partial<'a>(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        debug_assert!(self.has_same_address_space(&current_task.mm().unwrap()));
        self.check_user_range(addr, bytes.len())?;

        let copied = self.unified_transfer_loop(
            addr,
            bytes.len(),
            /*is_write=*/ false,
            |cur_addr, offset| {
                let (read_bytes, _unread_bytes) =
                    usercopy().copyin(cur_addr.ptr(), &mut bytes[offset..]);
                Ok(ControlFlow::Continue(read_bytes.len()))
            },
        )?;
        // SAFETY: Each iteration of `unified_transfer_loop` initializes `read_bytes.len()`
        // contiguous bytes starting at `offset` via `usercopy().copyin`, so the first `copied`
        // bytes of `bytes` are initialized and `copied <= bytes.len()`.
        unsafe { Self::finalize_partial_read(bytes, copied) }
    }

    pub fn syscall_read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        let copied = self.syscall_transfer_loop(
            addr,
            bytes.len(),
            /*is_write=*/ false,
            |state, cur_addr, offset| {
                let read_bytes = state.read_memory_partial(
                    cur_addr,
                    &mut bytes[offset..],
                    &self.mapping_context,
                )?;
                Ok(ControlFlow::Continue(read_bytes.len()))
            },
        )?;
        // SAFETY: Each iteration of `syscall_transfer_loop` initializes `read_bytes.len()`
        // contiguous bytes starting at `offset` via `read_memory_partial`
        // (`MemoryObject::read_uninit`), so the first `copied` bytes of `bytes` are initialized
        // and `copied <= bytes.len()`.
        unsafe { Self::finalize_partial_read(bytes, copied) }
    }

    pub fn unified_write_memory(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        bytes: &[u8],
    ) -> Result<usize, Errno> {
        let copied = self.unified_write_memory_partial(current_task, addr, bytes)?;
        if copied < bytes.len() { error!(EFAULT) } else { Ok(copied) }
    }

    /// Write `bytes` to memory address `addr`, making a copy-on-write child of the VMO backing and
    /// replacing the mapping if necessary.
    ///
    /// NOTE: this bypasses userspace's memory protection configuration and should only be called
    /// by codepaths like ptrace which bypass memory protection.
    pub fn force_write_memory(
        &self,
        kernel: &Kernel,
        addr: UserAddress,
        bytes: &[u8],
    ) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result = state.force_write_memory(
            kernel,
            &self.mapping_context,
            addr,
            bytes,
            &mut released_mappings,
        );
        released_mappings.finalize(state);
        result
    }

    pub fn syscall_write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        let copied = self.syscall_write_memory_partial(addr, bytes)?;
        if copied < bytes.len() { error!(EFAULT) } else { Ok(copied) }
    }

    pub fn unified_write_memory_partial(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        bytes: &[u8],
    ) -> Result<usize, Errno> {
        debug_assert!(self.has_same_address_space(&current_task.mm().unwrap()));
        self.check_user_range(addr, bytes.len())?;

        let len = bytes.len();
        let copied =
            self.unified_transfer_loop(addr, len, /*is_write=*/ true, |cur_addr, offset| {
                Ok(ControlFlow::Continue(usercopy().copyout(&bytes[offset..], cur_addr.ptr())))
            })?;
        if copied == 0 && !bytes.is_empty() { error!(EFAULT) } else { Ok(copied) }
    }

    pub fn syscall_write_memory_partial(
        &self,
        addr: UserAddress,
        bytes: &[u8],
    ) -> Result<usize, Errno> {
        let len = bytes.len();
        let copied = self.syscall_transfer_loop(
            addr,
            len,
            /*is_write=*/ true,
            |state, cur_addr, offset| {
                Ok(ControlFlow::Continue(state.write_memory_partial(
                    cur_addr,
                    &bytes[offset..],
                    &self.mapping_context,
                )?))
            },
        )?;
        if copied == 0 && !bytes.is_empty() { error!(EFAULT) } else { Ok(copied) }
    }

    pub fn unified_zero(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        length: usize,
    ) -> Result<usize, Errno> {
        debug_assert!(self.has_same_address_space(&current_task.mm().unwrap()));
        self.check_user_range(addr, length)?;

        {
            let page_size = *PAGE_SIZE as usize;
            // Get the page boundary immediately following `addr` if `addr` is
            // not page aligned.
            let next_page_boundary = round_up_to_system_page_size(addr.ptr())?;
            // The number of bytes needed to zero at least a full page (not just
            // a pages worth of bytes) starting at `addr`.
            let length_with_atleast_one_full_page = page_size + (next_page_boundary - addr.ptr());
            // If at least one full page is being zeroed, go through the memory object since Zircon
            // can swap the mapped pages with the zero page which should be cheaper than zeroing
            // out a pages worth of bytes manually.
            //
            // If we are not zeroing out a full page, then go through usercopy
            // if unified aspaces is enabled.
            if length >= length_with_atleast_one_full_page {
                return self.syscall_zero(addr, length);
            }
        }

        let copied = self.unified_transfer_loop(
            addr,
            length,
            /*is_write=*/ true,
            |cur_addr, offset| {
                Ok(ControlFlow::Continue(usercopy().zero(cur_addr.ptr(), length - offset)))
            },
        )?;
        if copied == 0 && length > 0 { error!(EFAULT) } else { Ok(copied) }
    }

    pub fn syscall_zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno> {
        let copied = self.syscall_transfer_loop(
            addr,
            length,
            /*is_write=*/ true,
            |state, cur_addr, offset| {
                Ok(ControlFlow::Continue(state.zero_partial(
                    cur_addr,
                    length - offset,
                    &self.mapping_context,
                )?))
            },
        )?;
        if copied == 0 && length > 0 { error!(EFAULT) } else { Ok(copied) }
    }

    /// Register the address space managed by this memory manager for interest in
    /// receiving private expedited memory barriers of the given type.
    ///
    /// Registrations are never cleared, so they don't need the memory manager lock: a
    /// `membarrier(2)` call that is ordered after this call (e.g. by the synchronization through
    /// which its thread learned about the registration) observes it through the release/acquire
    /// pair.
    pub fn register_membarrier_private_expedited(
        &self,
        mtype: MembarrierType,
    ) -> Result<(), Errno> {
        self.membarrier_registrations.flag(mtype).store(true, Ordering::Release);
        Ok(())
    }

    /// Checks if the address space managed by this memory manager is registered
    /// for interest in private expedited barriers of the given kind.
    pub fn membarrier_private_expedited_registered(&self, mtype: MembarrierType) -> bool {
        self.membarrier_registrations.flag(mtype).load(Ordering::Acquire)
    }
}

/// State and resources of the `MemoryManager` that are either immutable after creation
/// or handle their own interior mutability (e.g., `private_anonymous`).
///
/// This is distinct from `MemoryManagerState` in that the fields here do not require
/// acquisition of the `MemoryManager`'s main lock for access. This allows concurrent
/// access to these resources without lock contention.
///
/// This structure primarily holds the Zircon VMAR handle and the manager for private
/// anonymous memory, which are the core primitives used to manipulate the address space.
pub struct MappingContext {
    /// The VMAR in which userspace mappings occur.
    ///
    /// We map userspace memory in this child VMAR so that we can destroy the
    /// entire VMAR during exec.
    ///
    /// This field is set to `ZX_HANDLE_INVALID` when the address-space has been destroyed (e.g. on
    /// `exec()`), allowing the value to be pro-actively checked for, or the `ZX_ERR_BAD_HANDLE`
    /// status return from Zircon operations handled, to suit the call-site.
    pub user_vmar: zx::Vmar,

    /// Cached VmarInfo for user_vmar.
    pub user_vmar_info: zx::VmarInfo,

    /// Memory object backing private, anonymous memory allocations in this address space.
    pub private_anonymous: PrivateAnonymousMemoryManager,
}

impl MappingContext {
    fn map_in_user_vmar(
        &self,
        addr: SelectedAddress,
        memory: &MemoryObject,
        memory_offset: u64,
        length: usize,
        flags: MappingFlags,
        populate: bool,
    ) -> Result<(), Errno> {
        map_in_vmar(
            &self.user_vmar,
            &self.user_vmar_info,
            addr,
            memory,
            memory_offset,
            length,
            flags,
            populate,
        )
    }

    /// Changes the protection of the pages of the user VMAR between `addr` and `addr + length` to
    /// `prot_flags`, without updating the mappings that cover them.
    fn protect_vmar_range(
        &self,
        addr: UserAddress,
        length: usize,
        prot_flags: ProtectionFlags,
    ) -> Result<(), Errno> {
        let vmar_flags = prot_flags.to_vmar_flags();
        // SAFETY: Modifying user vmar
        unsafe { self.user_vmar.protect(addr.ptr(), length, vmar_flags) }.map_err(|s| match s {
            zx::Status::INVALID_ARGS => errno!(EINVAL),
            zx::Status::NOT_FOUND => errno!(ENOMEM),
            zx::Status::ACCESS_DENIED => errno!(EACCES),
            _ => impossible_error(s),
        })
    }

    /// Maps `memory` over `range` in the user VMAR, in place of what is currently mapped there,
    /// and makes `memory` the backing of `mapping`.
    ///
    /// `range` must lie within `mapping`. `memory` is mapped with the flags of `mapping`, at the
    /// offset that `mapping` uses for `range.start`.
    fn replace_mapping_memory(
        &self,
        range: &Range<UserAddress>,
        mapping: &mut Mapping,
        memory: Arc<MemoryObject>,
    ) -> Result<(), Errno> {
        let memory_offset = mapping.address_to_offset(range.start);
        self.map_in_user_vmar(
            SelectedAddress::FixedOverwrite(range.start),
            &memory,
            memory_offset,
            range.end - range.start,
            mapping.vmar_flags(),
            /* populate = */ false,
        )?;
        let mut backing = MappingBackingMemory::new(range.start, memory, memory_offset);
        if mapping.has_cow_modifications() {
            backing.set_cow_modified();
        }
        mapping.set_backing_internal(MappingBacking::Memory(backing));
        Ok(())
    }

    pub fn max_address(&self) -> UserAddress {
        UserAddress::from_ptr(self.user_vmar_info.base + self.user_vmar_info.len)
    }
}

pub struct MemoryManager {
    /// The base address of the root_vmar.
    pub base_addr: UserAddress,

    /// The mapping context for this address space.
    pub mapping_context: MappingContext,

    /// Mutable state for the memory manager.
    pub state: LockDepRwLock<MemoryManagerState, MemoryManagerStateLock>,

    /// Whether this address space is dumpable.
    pub dumpable: AtomicCell<DumpPolicy>,

    /// The address at which the vDSO is mapped.
    ///
    /// Set when `[vdso]` is mapped, copied by `fork()`, and updated if `[vdso]` is moved or
    /// unmapped while holding `state` exclusively. Kept out of `MemoryManagerState` because every
    /// signal delivery reads it (to set the `sigreturn` trampoline on arm64 and riscv64), and those
    /// reads must not wait for the state lock while other threads map or unmap memory.
    vdso_base: LockGuarded<LockFreeAtomicCell<UserAddress>, MemoryManagerState>,

    /// Maximum valid user address for this vmar.
    pub maximum_valid_user_address: UserAddress,

    /// In-flight payloads enqueued to a pipe as a consequence of a `vmsplice(2)`
    /// operation.
    ///
    /// Stored in its own `Arc` so payloads can reference only this tracker rather
    /// than holding a `Weak<MemoryManager>`, preventing pipe operations under
    /// `PipeLock` from ever dropping the final `MemoryManager`.
    ///
    /// For details on why we need to keep track of in-flight vmspliced payloads,
    /// see [`VmsplicePayload`].
    ///
    /// For details on why this isn't under the `LockDepRwLock` protected `MemoryManagerState`,
    /// See [`InflightVmsplicedPayloads::payloads`].
    pub inflight_vmspliced_payloads: Arc<InflightVmsplicedPayloads>,

    /// A mechanism to be notified when this `MemoryManager` is destroyed.
    pub drop_notifier: DropNotifier,

    /// Cached `(timestamp, stats)` to avoid expensive Zircon VMAR walks on repeated procfs reads;
    /// see [`Self::get_stats`] for the caching contract.
    pub cached_stats:
        LockDepMutex<Option<(zx::MonotonicInstant, MemoryStats)>, MemoryManagerCachedStatsLock>,

    /// The types of private expedited membarriers this address space is registered to receive.
    membarrier_registrations: MembarrierRegistrations,

    /// The number of times `cached_stats` has been invalidated, only incremented while
    /// `cached_stats` is locked.
    ///
    /// [`Self::get_stats`] walks the Zircon mappings without holding the state lock, and uses this
    /// to avoid caching stats computed from a snapshot of the mappings taken before an
    /// invalidation.
    cached_stats_invalidations: LockGuarded<AtomicU64, Option<(zx::MonotonicInstant, MemoryStats)>>,

    /// Whether this `MemoryManager` may contain any `MappingMode::Lazy` mappings.
    ///
    /// `MappingMode::Lazy` mappings are created in [`Self::snapshot_of`] on a newly created child
    /// `MemoryManager` before it is published, or derived from an existing `MappingMode::Lazy`
    /// mapping in the same address space (for example via `mremap`). No operation creates a lazy
    /// mapping from scratch or demotes an `Eager` mapping to `Lazy` after publication, so an
    /// address space created without lazy mappings never gains one.
    has_lazy_mappings: bool,

    /// Number of running tasks currently attached to this address space.
    ///
    /// Tracked separately from `Arc::strong_count` so transient `Arc<MemoryManager>` references
    /// do not delay AIO context teardown when the last user task exits.
    active_users: AtomicUsize,

    /// Fast-path flag set whenever an [`AioContext`] is mapped into this address space so non-AIO
    /// processes skip acquiring `state.write()` during exit.
    has_aio_contexts: LockGuarded<AtomicBool, MemoryManagerState>,

    /// Set by [`Self::exec_internal`] once this address space has been torn down (its `user_vmar`
    /// destroyed and mappings removed), so [`Self::upgrade_live`] and [`CurrentTask::mm_access`]
    /// ignore it even while [`ExecOldMappings`] retains an `Arc<MemoryManager>`.
    torn_down: LockGuarded<AtomicBool, MemoryManagerState>,
}

/// Holds the previous address space's mappings and [`MemoryManager`] across `exec` so the caller
/// can drop them at the `Unlocked` lock level after releasing credential locks.
pub struct ExecOldMappings {
    // Field order is significant: `_old_mappings` drops before `_old_mm` so any `AioContext::drop`
    // joins its workers while `_old_mm` keeps the old `MemoryManager` alive.
    _old_mappings: Mappings,
    _old_mm: Arc<MemoryManager>,
}

impl Drop for ExecOldMappings {
    fn drop(&mut self) {
        assert_lock_level::<Unlocked>();
    }
}

/// Controls whether [`MemoryManager::snapshot_of`] carries mapped [`AioContext`] ownership into
/// the snapshotted address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AioContextInheritance {
    /// Retain mapped [`AioContext`] ownership in the child address space.
    Inherit,
    /// Retain mapped [`AioContext`] regions as regular anonymous mappings without [`AioContext`]
    /// ownership.
    Skip,
}

/// Wrapper around [`RcuArc<MemoryManager>`] that maintains [`MemoryManager::active_users`] and
/// tears down any mapped [`AioContext`]s synchronously when the last user task detaches.
pub struct SharedMemoryManager(RcuArc<MemoryManager>);

impl SharedMemoryManager {
    /// Creates a [`SharedMemoryManager`] holding `mm` and increments `active_users` if present.
    pub fn new(mm: Option<Arc<MemoryManager>>) -> Self {
        if let Some(ref mm) = mm {
            mm.active_users.fetch_add(1, Ordering::Relaxed);
        }
        Self(RcuArc::new(mm))
    }

    /// Returns a strong reference to the underlying [`MemoryManager`], or `None` if cleared.
    pub fn upgrade(&self) -> Option<Arc<MemoryManager>> {
        self.0.upgrade()
    }

    /// Returns `true` if no [`MemoryManager`] is currently attached.
    pub fn is_none(&self) -> bool {
        self.0.is_none()
    }

    /// Replaces the held [`MemoryManager`] with `mm`, updating `active_users` for both the old
    /// and new address spaces and tearing down AIO contexts if the old address space has no
    /// remaining user tasks.
    pub fn update(&self, mm: Arc<MemoryManager>) {
        self.set(None, Some(mm));
    }

    /// Detaches the [`MemoryManager`] during [`CurrentTask::exit`], flushing any already-dropped
    /// file descriptors via `current_task.trigger_delayed_releaser()` before tearing down AIO
    /// contexts when this task is the last active user of an address space with AIO contexts.
    pub fn update_for_exit(&self, current_task: &CurrentTask) {
        debug_assert!(std::ptr::eq(&current_task.running_state().mm, self));
        self.set(Some(current_task), None);
    }

    fn set(&self, current_task: Option<&CurrentTask>, mm: Option<Arc<MemoryManager>>) {
        if let Some(ref mm) = mm {
            mm.active_users.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(old_mm) = self.0.swap(mm) {
            let previous = old_mm.active_users.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous >= 1);
            if previous == 1 && old_mm.has_aio_contexts.load(Ordering::Acquire) {
                if let Some(current_task) = current_task {
                    current_task.trigger_delayed_releaser();
                }
                old_mm.exit_aio();
            }
        }
    }
}

impl Drop for SharedMemoryManager {
    fn drop(&mut self) {
        // Skip `exit_aio()` here because `TaskRunningState` can be dropped on an arbitrary thread
        // or while holding locks (for example, on a failed `clone_task` path). Normal task
        // teardown detaches via `update_for_exit()`.
        if let Some(old_mm) = self.0.swap(None) {
            let previous = old_mm.active_users.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous >= 1);
        }
    }
}

fn check_access_permissions_in_page_fault(
    is_write: bool,
    is_execute: bool,
    mapping: &Mapping,
) -> bool {
    let exec_denied = is_execute && !mapping.can_exec();
    let write_denied = is_write && !mapping.can_write();
    let read_denied = (!is_execute && !is_write) && !mapping.can_read();
    !exec_denied && !write_denied && !read_denied
}

/// Returns the signal that reports a page fault that could not be resolved.
///
/// `is_mapped` reports whether the faulting address is covered by a mapping. It is only called
/// for faults that are reported as `SIGSEGV`, to choose between `SEGV_ACCERR` and `SEGV_MAPERR`.
fn unresolved_page_fault_signal(
    error_code: zx::Status,
    raw_faulting_address: u64,
    is_mapped: impl FnOnce() -> bool,
) -> ExceptionResult {
    // For this exception type, the synth_code field in the exception report's context is the
    // error generated by the page fault handler. For us this is used to distinguish between a
    // segmentation violation and a bus error. Unfortunately this detail is not documented in
    // Zircon's public documentation and is only described in the architecture-specific
    // exception definitions such as:
    // zircon/kernel/arch/x86/include/arch/x86.h
    // zircon/kernel/arch/arm64/include/arch/arm64.h
    let (signo, si_code) = match error_code {
        zx::Status::OUT_OF_RANGE => (SIGBUS, linux_uapi::BUS_ADRERR as i32),
        _ => {
            let code = if is_mapped() { linux_uapi::SEGV_ACCERR } else { linux_uapi::SEGV_MAPERR };
            (SIGSEGV, code as i32)
        }
    };
    ExceptionResult::Signal(SignalInfo::with_detail(
        signo,
        si_code,
        SignalDetail::SigFault { addr: raw_faulting_address },
    ))
}

impl MemoryManager {
    /// Returns a new `MemoryManager` suitable for use in tests.
    pub fn new_for_test(root_vmar: zx::Unowned<'_, zx::Vmar>) -> Arc<Self> {
        Self::new(root_vmar, /* executable_node = */ None).expect("can create MemoryManager")
    }

    // Returns details of mappings in the `user_vmar`, or an empty vector if the `user_vmar` has
    // been destroyed.
    pub(super) fn with_zx_mappings<R>(
        &self,
        current_task: &CurrentTask,
        op: impl FnOnce(&[zx::MapInfo]) -> R,
    ) -> R {
        if let Ok(Some(cache)) = MapInfoCache::get_or_init(current_task) {
            cache.with_map_infos(&self.mapping_context.user_vmar, |infos| match infos {
                Ok(infos) => op(infos),
                Err(_) => op(&[]),
            })
        } else {
            match self.mapping_context.user_vmar.maps_vec() {
                Ok(infos) => op(&infos),
                Err(_) => op(&[]),
            }
        }
    }

    /// Marks `cached_stats` as expired so the next `get_stats` call recomputes live stats, while
    /// retaining the previous stats for budget-limited poller clamping and `/proc/[pid]/stat`.
    fn invalidate_cached_stats(&self) {
        let mut cached_stats = self.cached_stats.lock();
        self.cached_stats_invalidations.write(&cached_stats).fetch_add(1, Ordering::Relaxed);
        if let Some((timestamp, _)) = &mut *cached_stats {
            *timestamp = zx::MonotonicInstant::INFINITE_PAST;
        }
    }

    /// Drops `cached_stats` completely after `process_mrelease(2)` so `/proc/[pid]/stat` and
    /// budget-limited pollers immediately drop pre-release RSS rather than serving cached stats.
    fn clear_cached_stats(&self) {
        let mut cached_stats = self.cached_stats.lock();
        self.cached_stats_invalidations.write(&cached_stats).fetch_add(1, Ordering::Relaxed);
        *cached_stats = None;
    }

    /// Allocates a new userspace VMAR under the restricted-mode `root_vmar`.
    fn create_user_vmar(
        root_vmar: zx::Unowned<'_, zx::Vmar>,
    ) -> Result<(zx::Vmar, zx::VmarInfo), Errno> {
        debug_assert!(!root_vmar.is_invalid());

        let vmar_info = root_vmar.info().map_err(|status| from_status_like_fdio!(status))?;

        let (user_vmar, ptr) = root_vmar
            .allocate(
                0,
                vmar_info.len,
                zx::VmarFlags::SPECIFIC
                    | zx::VmarFlags::CAN_MAP_SPECIFIC
                    | zx::VmarFlags::CAN_MAP_READ
                    | zx::VmarFlags::CAN_MAP_WRITE
                    | zx::VmarFlags::CAN_MAP_EXECUTE,
            )
            .map_err(|status| from_status_like_fdio!(status))?;
        assert_eq!(ptr, vmar_info.base);

        let user_vmar_info = user_vmar.info().map_err(|status| from_status_like_fdio!(status))?;

        // Ensure that the `user_vmar_info` matches assumptions for the requested layout.
        debug_assert_eq!(RESTRICTED_ASPACE_BASE, user_vmar_info.base);
        debug_assert_eq!(RESTRICTED_ASPACE_SIZE, user_vmar_info.len);

        Ok((user_vmar, user_vmar_info))
    }

    /// Returns a new `MemoryManager` initialized with a new userspace VMAR, under the specified
    /// restricted-mode `root_vmar`.  The `executable_node` that the new address-space will execute
    /// may optionally be supplied.
    fn new(
        root_vmar: zx::Unowned<'_, zx::Vmar>,
        executable_node: Option<NamespaceNode>,
    ) -> Result<Arc<Self>, Errno> {
        Self::new_internal(root_vmar, executable_node, false)
    }

    fn new_internal(
        root_vmar: zx::Unowned<'_, zx::Vmar>,
        executable_node: Option<NamespaceNode>,
        has_lazy_mappings: bool,
    ) -> Result<Arc<Self>, Errno> {
        let (user_vmar, user_vmar_info) = Self::create_user_vmar(root_vmar)?;

        // The private anonymous backing memory object extend from the user address 0 up to the
        // highest mappable address. The pages below `user_vmar_info.base` are never mapped, but
        // including them in the memory object makes the math for mapping address to memory object
        // offsets simpler.
        let backing_size = (user_vmar_info.base + user_vmar_info.len) as u64;

        // Place the stack at the end of the address space, subject to ASLR adjustment. The stack
        // grows down, so the origin corresponds to the top of the initial stack.
        let stack_origin = UserAddress::from_ptr(
            user_vmar_info.base + user_vmar_info.len - generate_random_offset_for_aslr(),
        )
        .round_up(*PAGE_SIZE)?;

        // Set the highest address that `mmap` will assign to the allocations that don't ask for a
        // specific address, subject to ASLR adjustment.
        let mmap_top = stack_origin
            .checked_sub(MAX_STACK_SIZE + generate_random_offset_for_aslr())
            .ok_or_else(|| errno!(EINVAL))?;

        Ok(Arc::new(MemoryManager {
            base_addr: UserAddress::from_ptr(user_vmar_info.base),
            mapping_context: MappingContext {
                user_vmar,
                user_vmar_info,
                private_anonymous: PrivateAnonymousMemoryManager::new(backing_size),
            },
            state: MemoryManagerState {
                mappings: Mappings::new(has_lazy_mappings),
                userfaultfds: Default::default(),
                shadow_mappings_for_mlock: Default::default(),
                forkable_state: MemoryManagerForkableState {
                    executable_node,
                    stack_origin,
                    mmap_top,
                    ..Default::default()
                },
            }
            .into(),
            dumpable: AtomicCell::new(DumpPolicy::User),
            vdso_base: LockGuarded::default(),
            maximum_valid_user_address: UserAddress::from_ptr(
                user_vmar_info.base + user_vmar_info.len,
            ),
            inflight_vmspliced_payloads: Default::default(),
            drop_notifier: DropNotifier::default(),
            cached_stats: LockDepMutex::default(),
            membarrier_registrations: Default::default(),
            cached_stats_invalidations: LockGuarded::new(AtomicU64::new(0)),
            has_lazy_mappings,
            active_users: AtomicUsize::new(0),
            has_aio_contexts: LockGuarded::new(AtomicBool::new(false)),
            torn_down: LockGuarded::new(AtomicBool::new(false)),
        }))
    }

    #[cfg(test)]
    fn enable_lazy_mappings_for_test(current_task: &mut CurrentTask) -> Arc<Self> {
        let old_mm = current_task.mm().ok().cloned();
        let exe_node = old_mm.as_ref().and_then(|mm| mm.executable_node());
        let mut _old_mappings = None;
        let mm = Self::exec_internal(
            current_task.thread_group().root_vmar.unowned(),
            old_mm,
            exe_node,
            true,
            &mut _old_mappings,
        )
        .expect("create MemoryManager with lazy mappings enabled");
        current_task.set_mm_for_test(Arc::clone(&mm));
        mm
    }

    pub fn set_brk(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        addr: UserAddress,
    ) -> Result<UserAddress, Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result = state.set_brk(current_task, self, addr, &mut released_mappings);
        released_mappings.finalize(state);
        result
    }

    pub fn register_uffd(&self, userfault: &Arc<UserFault>) {
        let mut state = self.state.write();
        state.userfaultfds.push(Arc::downgrade(userfault));
    }

    /// Register a given memory range with a userfault object.
    pub fn register_with_uffd(
        self: &Arc<Self>,
        addr: UserAddress,
        length: usize,
        userfault: &Arc<UserFault>,
        mode: FaultRegisterMode,
    ) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result =
            state.register_with_uffd(self, addr, length, userfault, mode, &mut released_mappings);
        released_mappings.finalize(state);
        result
    }

    /// Unregister a given range from any userfault objects associated with it.
    pub fn unregister_range_from_uffd(
        &self,
        userfault: &Arc<UserFault>,
        addr: UserAddress,
        length: usize,
    ) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result =
            state.unregister_range_from_uffd(self, userfault, addr, length, &mut released_mappings);
        released_mappings.finalize(state);
        result
    }

    /// Unregister any mappings registered with a given userfault object. Used when closing the last
    /// file descriptor associated to it.
    pub fn unregister_uffd(&self, userfault: &Arc<UserFault>) {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        state.unregister_uffd(self, userfault, &mut released_mappings);
        released_mappings.finalize(state);
    }

    /// Populate a range of pages registered with an userfaulfd according to a `populate` function.
    /// This will fail if the pages were not registered with userfaultfd, or if the page at `addr`
    /// was already populated. If any page other than the first one was populated, the `length`
    /// is adjusted to only include the first N unpopulated pages, and this adjusted length
    /// is then passed to `populate`. On success, returns the number of populated bytes.
    pub fn populate_from_uffd<F>(
        &self,
        addr: UserAddress,
        length: usize,
        userfault: &Arc<UserFault>,
        populate: F,
    ) -> Result<usize, Errno>
    where
        F: FnOnce(&MemoryManagerState, usize) -> Result<usize, Errno>,
    {
        let state = self.state.read();
        // Check that the addr..length range is a contiguous range of mappings which are all
        // registered with an userfault object.
        let mut bytes_registered_with_uffd = 0;
        for (mapping, len) in
            state.get_contiguous_mappings_at(addr, length, &self.mapping_context)?
        {
            if !mapping.flags().contains(MappingFlags::UFFD) {
                return error!(ENOENT);
            }
            bytes_registered_with_uffd += len;
        }
        if bytes_registered_with_uffd != length {
            return error!(ENOENT);
        }

        let end_addr = addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?;

        userfault.populate_range(addr..end_addr, |effective_length| {
            let trimmed_end = addr.checked_add(effective_length).ok_or_else(|| errno!(EINVAL))?;
            populate(&state, effective_length)?;

            // Since we used protection bits to force pagefaults, we now need to reverse this
            // change by restoring the protections on the underlying Zircon mappings to the "real"
            // protection bits that were kept in the Starnix mappings. This will prevent new
            // pagefaults from being generated. Only do this on the pages that were populated by
            // this operation.
            for (range, mapping) in state.mappings.range(addr..trimmed_end) {
                let range_to_protect = range.intersect(&(addr..trimmed_end));
                let restored_flags = mapping.vmar_flags().access_flags();
                let length = range_to_protect.end - range_to_protect.start;
                self.mapping_context
                    .protect_vmar_range(range_to_protect.start, length, restored_flags)
                    .expect("Failed to restore original protection bits on uffd-registered range");
            }
            Ok(())
        })
    }

    pub fn zero_from_uffd(
        &self,
        addr: UserAddress,
        length: usize,
        userfault: &Arc<UserFault>,
    ) -> Result<usize, Errno> {
        self.populate_from_uffd(addr, length, userfault, |state, effective_length| {
            state.zero(addr, effective_length, &self.mapping_context)
        })
    }

    pub fn fill_from_uffd(
        &self,
        addr: UserAddress,
        buf: &[u8],
        length: usize,
        userfault: &Arc<UserFault>,
    ) -> Result<usize, Errno> {
        self.populate_from_uffd(addr, length, userfault, |state, effective_length| {
            state.write_memory(addr, &buf[..effective_length], &self.mapping_context)
        })
    }

    pub fn copy_from_uffd(
        &self,
        source_addr: UserAddress,
        dst_addr: UserAddress,
        length: usize,
        userfault: &Arc<UserFault>,
    ) -> Result<usize, Errno> {
        self.populate_from_uffd(dst_addr, length, userfault, |state, effective_length| {
            let mut buf = vec![std::mem::MaybeUninit::uninit(); effective_length];
            let buf = state.read_memory(source_addr, &mut buf, &self.mapping_context)?;
            state.write_memory(dst_addr, &buf[..effective_length], &self.mapping_context)
        })
    }

    /// Returns the new `MemoryManager` for a process, pre-populated with a snapshot of the layout
    /// and mappings of `source_mm`.  This is used during `CurrentTask::clone()` operations to
    /// create the initial address-space for the cloned child process.
    pub fn snapshot_of(
        source_mm: &Arc<MemoryManager>,
        root_vmar: zx::Unowned<'_, zx::Vmar>,
        aio_contexts: AioContextInheritance,
    ) -> Result<Arc<Self>, Errno> {
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "snapshot_of");
        let (user_vmar, user_vmar_info) = Self::create_user_vmar(root_vmar)?;
        let backing_size = (user_vmar_info.base + user_vmar_info.len) as u64;

        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let (
            private_anonymous,
            target_state,
            dumpable,
            vdso_base,
            has_lazy_mappings,
            has_aio_contexts,
            cached_stats,
        ) = {
            let state = source_mm.state.write();
            debug_assert_eq!(source_mm.mapping_context.user_vmar_info, user_vmar_info);

            let mut target_mappings = Mappings::new(true);
            let mut has_aio_contexts = false;
            let mut vdso_base = source_mm.vdso_base();
            let mut wipe_on_fork: Vec<Range<UserAddress>> = Vec::new();
            let push_wipe_on_fork =
                |wipe_on_fork: &mut Vec<Range<UserAddress>>, range: &Range<UserAddress>| {
                    if let Some(prev) = wipe_on_fork.last_mut()
                        && prev.end == range.start
                    {
                        prev.end = range.end;
                    } else {
                        wipe_on_fork.push(range.clone());
                    }
                };

            // The target's memory for the source's private memory, by koid of the source's memory.
            let mut clone_cache = HashMap::<zx::Koid, ForkedMemory>::with_capacity(64);

            for (range, mapping) in state.mappings.iter() {
                if mapping.flags().contains(MappingFlags::DONTFORK) {
                    if !vdso_base.is_null()
                        && matches!(mapping.name(), MappingNameRef::Vdso)
                        && range.contains(&vdso_base)
                    {
                        vdso_base = UserAddress::NULL;
                    }
                    // `private_anonymous` is snapshotted across the full user address space, and
                    // `map_private_anonymous` assumes unmapped offsets are zero-filled. Zero
                    // omitted `DONTFORK` private-anonymous ranges in the child snapshot so
                    // subsequent anonymous allocations cannot observe parent data and COW
                    // references to those pages are dropped.
                    if matches!(
                        state.get_mapping_backing(mapping),
                        MappingBacking::PrivateAnonymous
                    ) {
                        push_wipe_on_fork(&mut wipe_on_fork, range);
                    }
                    continue;
                }
                let target_mapping_name = match (mapping.name(), aio_contexts) {
                    (MappingNameRef::AioContext(_), AioContextInheritance::Skip) => {
                        MappingName::None
                    }
                    (MappingNameRef::AioContext(_), AioContextInheritance::Inherit) => {
                        has_aio_contexts = true;
                        mapping.name().to_owned()
                    }
                    (name, _) => name.to_owned(),
                };
                // Locking and UFFD registrations are not inherited when forking.
                let target_mapping_flags = mapping.flags().difference(
                    MappingFlags::LOCKED | MappingFlags::UFFD | MappingFlags::UFFD_MISSING,
                );
                match state.get_mapping_backing(mapping) {
                    MappingBacking::Memory(backing) => {
                        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "memory_backing_clone");
                        let memory_offset = backing.address_to_offset(range.start);

                        let target_memory = if mapping.flags().contains(MappingFlags::SHARED)
                            || mapping.name().is_vvar()
                        {
                            // Note that the Vvar is a special mapping that behaves like a shared mapping but
                            // is private to each process.
                            backing.memory().clone()
                        } else {
                            let memory_obj = backing.memory();
                            let options = mapping.flags().options();
                            let mut rights = memory_obj.get_rights();
                            // `LAZY_PRIVATE_FILE` mappings stay on the file VMO, which the target
                            // shares, so they keep a handle without `WRITE` rights. Each process
                            // moves its mapping onto its own copy-on-write child on its first
                            // write.
                            if mapping.flags().contains(MappingFlags::WRITE)
                                && !mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
                            {
                                rights |= zx::Rights::WRITE;
                            }
                            clone_cache
                                .entry(memory_obj.get_koid())
                                .or_default()
                                .get_or_clone(memory_obj, rights, options)?
                        };

                        let mut target_backing =
                            MappingBackingMemory::new(range.start, target_memory, memory_offset);
                        if mapping.has_cow_modifications() {
                            target_backing.set_cow_modified();
                        }
                        let mapping = Mapping::with_name(
                            MappingBacking::Memory(target_backing),
                            target_mapping_flags,
                            target_mapping_name,
                            MappingMode::Lazy,
                        );
                        assert!(target_mappings.append_non_overlapping(range.clone(), mapping));
                    }
                    MappingBacking::PrivateAnonymous => {
                        fuchsia_trace::duration!(
                            CATEGORY_STARNIX_MM,
                            "private_anonymous_backing_clone"
                        );
                        if mapping.flags().contains(MappingFlags::WIPEONFORK) {
                            push_wipe_on_fork(&mut wipe_on_fork, range);
                        }

                        let mapping = Mapping::new_private_anonymous(
                            target_mapping_flags,
                            target_mapping_name,
                            MappingMode::Lazy,
                        );
                        assert!(target_mappings.append_non_overlapping(range.clone(), mapping));
                    }
                };
            }

            // Snapshot `private_anonymous` under `source_mm.state.write()` so concurrent `mmap()` /
            // `munmap()` calls cannot race with it and leave it inconsistent with `state.mappings`.
            //
            // Other threads in the source process may still execute in userspace and write to
            // already-mapped pages while VMOs are snapshotted one by one. Dynamically allocated
            // heap and stack memory lives in `private_anonymous`, whereas global variables in
            // executables and shared libraries live in private file VMOs (`MappingBacking::Memory`).
            // Snapshotting `MappingBacking::Memory` first and `private_anonymous` second ensures
            // that if a thread initializes heap/stack data and then publishes a pointer to it in a
            // global (e.g., `pthread_create()` linking a new stack into `ld.so`'s `.data` list), a
            // child that observes the published pointer will also observe the initialized data.
            let private_anonymous =
                source_mm.mapping_context.private_anonymous.snapshot(backing_size)?;
            for range in wipe_on_fork {
                let length = range.end - range.start;
                private_anonymous.zero(range.start, length).map_err(|_| errno!(ENOMEM))?;
            }

            let has_lazy_mappings = !target_mappings.is_empty();
            target_mappings.set_allow_lazy_mappings(has_lazy_mappings);
            let target_state = MemoryManagerState {
                mappings: target_mappings,
                userfaultfds: Default::default(),
                shadow_mappings_for_mlock: Default::default(),
                forkable_state: state.forkable_state.clone(),
            };
            let dumpable = source_mm.dumpable.load();
            // Read the parent's entry under the state lock, which changes that invalidate it also
            // hold, so the seed cannot include such a change made after the mappings were copied.
            let cached_stats = seed_child_cached_stats(
                *source_mm.cached_stats.lock(),
                target_state.mappings.total_usage,
                zx::MonotonicInstant::get(),
            );
            (
                private_anonymous,
                target_state,
                dumpable,
                vdso_base,
                has_lazy_mappings,
                has_aio_contexts,
                cached_stats,
            )
        };

        let target = Arc::new(MemoryManager {
            base_addr: UserAddress::from_ptr(user_vmar_info.base),
            mapping_context: MappingContext { user_vmar, user_vmar_info, private_anonymous },
            state: target_state.into(),
            dumpable: AtomicCell::new(dumpable),
            vdso_base: LockGuarded::new(LockFreeAtomicCell::new(vdso_base)),
            maximum_valid_user_address: UserAddress::from_ptr(
                user_vmar_info.base + user_vmar_info.len,
            ),
            inflight_vmspliced_payloads: Default::default(),
            drop_notifier: DropNotifier::default(),
            cached_stats: LockDepMutex::new(cached_stats),
            membarrier_registrations: Default::default(),
            cached_stats_invalidations: LockGuarded::new(AtomicU64::new(0)),
            has_lazy_mappings,
            active_users: AtomicUsize::new(0),
            has_aio_contexts: LockGuarded::new(AtomicBool::new(has_aio_contexts)),
            torn_down: LockGuarded::new(AtomicBool::new(false)),
        });
        target.membarrier_registrations.inherit_from(&source_mm.membarrier_registrations);

        Ok(target)
    }

    /// Returns `true` if this address space has been torn down (for example by `execve()`).
    pub fn is_torn_down(&self) -> bool {
        self.torn_down.load(Ordering::Acquire)
    }

    /// Returns `Some(self)` unless this [`MemoryManager`] has already been torn down.
    ///
    /// If torn down, defers dropping `self` via [`register_delayed_call`] so callers holding locks
    /// never drop the final `Arc<MemoryManager>` synchronously.
    pub fn into_live(self: Arc<Self>) -> Option<Arc<Self>> {
        if self.is_torn_down() {
            register_delayed_call(move |_| drop(self));
            return None;
        }
        Some(self)
    }

    /// Upgrades `mm` unless the [`MemoryManager`] has already been dropped or torn down.
    ///
    /// If `mm` upgrades to a torn-down [`MemoryManager`], its strong reference drop is deferred
    /// via [`register_delayed_call`] so callers holding locks never drop the final
    /// `Arc<MemoryManager>` synchronously.
    pub fn upgrade_live(mm: &Weak<Self>) -> Option<Arc<Self>> {
        mm.upgrade().and_then(Self::into_live)
    }

    /// Returns the replacement `MemoryManager` to be used by the `exec()`ing task.
    ///
    /// POSIX requires that "a call to any exec function from a process with more than one thread
    /// shall result in all threads being terminated and the new executable being loaded and
    /// executed. No destructor functions or cleanup handlers shall be called".
    /// The caller is responsible for having ensured that this is the only `Task` in the
    /// `ThreadGroup`, and thereby the `zx::process`, such that it is safe to tear-down the Zircon
    /// userspace VMAR for the current address-space.
    ///
    /// Any removed mappings from `old_mm` are stored in `old_mappings_out` so the caller can drop
    /// them at `Unlocked` (for example, after releasing credential locks).
    pub fn exec(
        root_vmar: zx::Unowned<'_, zx::Vmar>,
        old_mm: Option<Arc<Self>>,
        exe_node: NamespaceNode,
        old_mappings_out: &mut Option<ExecOldMappings>,
    ) -> Result<Arc<Self>, Errno> {
        Self::exec_internal(root_vmar, old_mm, Some(exe_node), false, old_mappings_out)
    }

    fn exec_internal(
        root_vmar: zx::Unowned<'_, zx::Vmar>,
        old_mm: Option<Arc<Self>>,
        exe_node: Option<NamespaceNode>,
        has_lazy_mappings: bool,
        old_mappings_out: &mut Option<ExecOldMappings>,
    ) -> Result<Arc<Self>, Errno> {
        debug_assert!(old_mappings_out.is_none());
        // To safeguard against concurrent accesses by other tasks through this `MemoryManager`, the
        // following steps are performed while holding the write lock on the old MM, if any:
        //
        // 1. All `mappings` are removed, so that remote `MemoryAccessor` calls will fail.
        // 2. The `user_vmar` is `destroy()`ed to free-up the user address-space.
        // 3. `old_mm` is marked torn down so `MemoryManager::upgrade_live()` and
        //    `CurrentTask::mm_access()` ignore it even while `old_mappings_out` retains an `Arc`.
        //
        // Once these steps are complete the caller can drop `old_mappings_out` at `Unlocked`.
        if let Some(old_mm) = old_mm {
            let mappings = {
                let mut state = old_mm.state.write();

                // SAFETY: This operation is safe because this is the only `Task` active in the address-
                // space, and accesses by remote tasks will use syscalls on the `root_vmar`.
                unsafe {
                    old_mm
                        .mapping_context
                        .user_vmar
                        .destroy()
                        .map_err(|status| from_status_like_fdio!(status))?
                }

                old_mm.torn_down.write(&state).store(true, Ordering::Release);
                old_mm.has_aio_contexts.write(&state).store(false, Ordering::Release);
                std::mem::replace(&mut state.mappings, Default::default())
            };
            *old_mappings_out = Some(ExecOldMappings { _old_mappings: mappings, _old_mm: old_mm });
        }

        Self::new_internal(root_vmar, exe_node, has_lazy_mappings)
    }

    pub fn initialize_brk_origin(&self, executable_end: UserAddress) -> Result<(), Errno> {
        self.initialize_brk_origin_with_aslr(executable_end, generate_random_offset_for_aslr())
    }

    fn initialize_brk_origin_with_aslr(
        &self,
        executable_end: UserAddress,
        aslr_offset: usize,
    ) -> Result<(), Errno> {
        if executable_end >= self.maximum_valid_user_address {
            return error!(ENOMEM);
        }
        let max_offset = round_down_to_system_page_size(
            (self.maximum_valid_user_address - executable_end).saturating_sub(1),
        )?;
        let clamped_offset = std::cmp::min(aslr_offset, max_offset);
        let brk_origin =
            executable_end.checked_add(clamped_offset).ok_or_else(|| errno!(ENOMEM))?;
        debug_assert!(brk_origin < self.maximum_valid_user_address);
        self.state.write().brk_origin = brk_origin;
        Ok(())
    }

    // Get a randomised address for loading a position-independent executable.
    pub fn get_random_base_for_executable(&self, length: usize) -> Result<UserAddress, Errno> {
        let state = self.state.read();

        // Place it at approx. 2/3 of the available mmap space, subject to ASLR adjustment.
        let base = round_up_to_system_page_size(2 * state.mmap_top.ptr() / 3).unwrap()
            + generate_random_offset_for_aslr();
        if base.checked_add(length).ok_or_else(|| errno!(EINVAL))? <= state.mmap_top.ptr() {
            Ok(UserAddress::from_ptr(base))
        } else {
            error!(EINVAL)
        }
    }
    pub fn executable_node(&self) -> Option<NamespaceNode> {
        self.state.read().executable_node.clone()
    }

    /// Returns the address at which the vDSO is mapped, without locking the state.
    pub fn vdso_base(&self) -> UserAddress {
        self.vdso_base.load()
    }

    /// Records the address at which the vDSO is mapped.
    #[cfg(test)]
    pub(crate) fn set_vdso_base(
        &self,
        vdso_base: UserAddress,
        guard: &LockDepWriteGuard<'_, MemoryManagerState>,
    ) {
        self.vdso_base.write(guard).store(vdso_base);
    }

    #[track_caller]
    pub fn get_errno_for_map_err(status: zx::Status) -> Errno {
        match status {
            zx::Status::INVALID_ARGS => errno!(EINVAL),
            zx::Status::ACCESS_DENIED => errno!(EPERM),
            zx::Status::NOT_SUPPORTED => errno!(ENODEV),
            zx::Status::NO_MEMORY => errno!(ENOMEM),
            zx::Status::NO_RESOURCES => errno!(ENOMEM),
            zx::Status::OUT_OF_RANGE => errno!(ENOMEM),
            zx::Status::ALREADY_EXISTS => errno!(EEXIST),
            zx::Status::BAD_STATE => errno!(EINVAL),
            _ => impossible_error(status),
        }
    }

    #[track_caller]
    pub fn get_errno_for_vmo_err(status: zx::Status) -> Errno {
        match status {
            zx::Status::NO_MEMORY => errno!(ENOMEM),
            zx::Status::ACCESS_DENIED => errno!(EPERM),
            zx::Status::NOT_SUPPORTED => errno!(EIO),
            zx::Status::BAD_STATE => errno!(EIO),
            _ => return impossible_error(status),
        }
    }

    pub fn map_memory(
        self: &Arc<Self>,
        addr: DesiredAddress,
        memory: Arc<MemoryObject>,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
    ) -> Result<UserAddress, Errno> {
        let flags = MappingFlags::from_access_flags_and_options(prot_flags, options);
        let is_vdso = matches!(name, MappingName::Vdso);

        // Unmapped mappings must be released after the state is unlocked.
        let mut released_mappings = ReleasedMappings::default();
        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut state = self.state.write();
        let result = state.add_memory_mapping(
            self,
            addr,
            memory,
            memory_offset,
            length,
            flags,
            options.contains(MappingOptions::POPULATE),
            /* cow_modified = */ false,
            name,
            MappingMode::Eager,
            &mut released_mappings,
        );

        if let Ok(mapped_addr) = result {
            if is_vdso {
                self.vdso_base.write(&state).store(mapped_addr);
            }

            // `MAP_POPULATE` only commits or faults in pages when the mapping is accessible
            // (`!prot_flags.is_empty()`); `PROT_NONE` mappings leave resident stats unchanged.
            // Invalidate the cached stats while the state is still locked, so that no `get_stats`
            // call that locks the state after this change uses or caches stats from before it.
            if options.contains(MappingOptions::POPULATE) && !prot_flags.is_empty() {
                self.invalidate_cached_stats();
            }
        }

        // Drop the state before the unmapped mappings, since dropping a mapping may acquire a lock
        // in `DirEntry`'s `drop`.
        released_mappings.finalize(state);

        result
    }

    pub fn map_anonymous(
        self: &Arc<Self>,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
    ) -> Result<UserAddress, Errno> {
        debug_assert!(!options.contains(MappingOptions::SHARED));
        self.map_anonymous_with_kernel(None, addr, length, prot_flags, options, name)
    }

    pub fn map_shared_anonymous(
        self: &Arc<Self>,
        kernel: &Kernel,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
    ) -> Result<UserAddress, Errno> {
        debug_assert!(options.contains(MappingOptions::SHARED));
        self.map_anonymous_with_kernel(Some(kernel), addr, length, prot_flags, options, name)
    }

    fn map_anonymous_with_kernel(
        self: &Arc<Self>,
        kernel: Option<&Kernel>,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
        name: MappingName,
    ) -> Result<UserAddress, Errno> {
        let is_aio_context = matches!(name, MappingName::AioContext(_));
        let mut released_mappings = ReleasedMappings::default();
        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut state = self.state.write();
        let result = state.map_anonymous_with_kernel(
            self,
            kernel,
            addr,
            length,
            prot_flags,
            options,
            name,
            &mut released_mappings,
        );

        if is_aio_context && result.is_ok() {
            self.has_aio_contexts.write(&state).store(true, Ordering::Release);
        }

        // `MAP_POPULATE` only commits or faults in pages when the mapping is accessible
        // (`!prot_flags.is_empty()`); `PROT_NONE` mappings leave resident stats unchanged.
        // Invalidate the cached stats while the state is still locked, so that no `get_stats` call
        // that locks the state after this change uses or caches stats from before it.
        if options.contains(MappingOptions::POPULATE) && !prot_flags.is_empty() && result.is_ok() {
            self.invalidate_cached_stats();
        }
        released_mappings.finalize(state);

        result
    }

    /// Map the stack into a pre-selected address region
    pub fn map_stack(
        self: &Arc<Self>,
        length: usize,
        prot_flags: ProtectionFlags,
    ) -> Result<UserAddress, Errno> {
        assert!(length <= MAX_STACK_SIZE);
        let addr = (self.state.read().stack_origin - length)?;
        // The address range containing stack_origin should normally be available: it's above the
        // mmap_top, and this method is called early enough in the process lifetime that only the
        // main ELF and the interpreter are already loaded. However, in the rare case that the
        // static position-independent executable is overlapping the chosen address, mapping as Hint
        // will make mmap choose a new place for it.
        // TODO(https://fxbug.dev/370027241): Consider a more robust approach
        let stack_addr = self.map_anonymous(
            DesiredAddress::Hint(addr),
            length,
            prot_flags,
            MappingOptions::ANONYMOUS | MappingOptions::GROWSDOWN,
            MappingName::Stack,
        )?;
        if stack_addr != addr {
            log_warn!(
                "An address designated for stack ({}) was unavailable, mapping at {} instead.",
                addr,
                stack_addr
            );
        }
        Ok(stack_addr)
    }

    pub fn remap(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        addr: UserAddress,
        old_length: usize,
        new_length: usize,
        flags: MremapFlags,
        new_addr: UserAddress,
    ) -> Result<UserAddress, Errno> {
        let mut released_mappings = ReleasedMappings::default();
        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut state = self.state.write();
        let result = state.remap(
            current_task,
            self,
            addr,
            old_length,
            new_length,
            flags,
            new_addr,
            &mut released_mappings,
        );

        released_mappings.finalize(state);

        result
    }

    pub fn unmap(self: &Arc<Self>, addr: UserAddress, length: usize) -> Result<(), Errno> {
        let mut released_mappings = ReleasedMappings::default();
        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut state = self.state.write();
        let result = state.unmap(self, addr, length, &mut released_mappings);

        released_mappings.finalize(state);

        result
    }

    pub fn protect(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        length: usize,
        prot_flags: ProtectionFlags,
    ) -> Result<(), Errno> {
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        if length == 0 {
            return Ok(());
        }
        let length = round_up_to_system_page_size(length).map_err(|_| errno!(ENOMEM))?;
        let end = addr.checked_add(length).ok_or_else(|| errno!(ENOMEM))?;
        if end > self.maximum_valid_user_address {
            return error!(ENOMEM);
        }

        let personality = current_task.read().personality;
        // Whether `PROT_EXEC` is requested, or may be implied by `READ_IMPLIES_EXEC`.
        let may_add_exec = prot_flags.contains(ProtectionFlags::EXEC)
            || (prot_flags.contains(ProtectionFlags::READ)
                && personality.contains(PersonalityFlags::READ_IMPLIES_EXEC));

        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut probes = ExecutableMemoryProbes::default();
        let mut state = loop {
            let state = self.state.write();
            if !may_add_exec {
                break state;
            }
            // Probe the files that may need to be made executable without holding the lock, and
            // retry until all the files mapped in the range when the lock is held were probed.
            // If the range is invalid, `MemoryManagerState::protect()` reports it.
            let Ok(prot_range) = state.protection_range(addr, end, prot_flags) else {
                break state;
            };
            let unprobed_files = probes.unprobed_files(&state, prot_range);
            if unprobed_files.is_empty() {
                break state;
            }
            std::mem::drop(state);
            probes.probe(current_task, unprobed_files);
        };
        let mut released_mappings = ReleasedMappings::default();
        let result = state.protect(
            current_task,
            addr,
            end,
            prot_flags,
            personality,
            &probes,
            &mut released_mappings,
        );
        released_mappings.finalize(state);
        result
    }

    pub fn msync(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        length: usize,
        flags: MsyncFlags,
    ) -> Result<(), Errno> {
        // According to POSIX, either MS_SYNC or MS_ASYNC must be specified in flags,
        // and indeed failure to include one of these flags will cause msync() to fail
        // on some systems.  However, Linux permits a call to msync() that specifies
        // neither of these flags, with semantics that are (currently) equivalent to
        // specifying MS_ASYNC.

        // Both MS_SYNC and MS_ASYNC are set in flags
        if flags.contains(MsyncFlags::ASYNC) && flags.contains(MsyncFlags::SYNC) {
            return error!(EINVAL);
        }

        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }

        // We collect the nodes to sync first, release the memory manager lock, and then sync them.
        // This avoids holding the lock during blocking I/O operations (sync), which prevents
        // stalling other memory operations and avoids potential deadlocks.
        // It also allows us to deduplicate nodes, avoiding redundant sync calls for the same file.
        let mut nodes_to_sync = {
            let mm_state = self.state.read();

            let length_rounded = round_up_to_system_page_size(length)?;
            let end_addr = addr.checked_add(length_rounded).ok_or_else(|| errno!(EINVAL))?;

            let mut last_end = addr;
            let mut nodes = vec![];
            for (range, mapping) in mm_state.mappings.range(addr..end_addr) {
                // Check if there is a gap between the last mapped address and the current mapping.
                // msync requires the entire range to be mapped, so any gap results in ENOMEM.
                if range.start > last_end {
                    return error!(ENOMEM);
                }
                last_end = range.end;

                if flags.contains(MsyncFlags::INVALIDATE)
                    && mapping.flags().contains(MappingFlags::LOCKED)
                {
                    return error!(EBUSY);
                }

                if let MappingNameRef::File(file_mapping) = mapping.name() {
                    confirm_fs_syscall_trace_if(|| file_mapping.node().fs().is_storage_backed());
                    if flags.contains(MsyncFlags::SYNC) {
                        nodes.push(file_mapping.node().clone());
                    }
                }
            }
            if last_end < end_addr {
                return error!(ENOMEM);
            }
            nodes
        };

        // Deduplicate nodes to avoid redundant sync calls.
        nodes_to_sync.sort_by_key(|n| Arc::as_ptr(n) as usize);
        nodes_to_sync.dedup_by(|a, b| Arc::ptr_eq(a, b));

        for node in nodes_to_sync {
            // Range-based sync is non-trivial for Fxfs to support due to its complicated
            // reservation system (b/322874588#comment5). Naive range-based sync could exhaust
            // space reservations if called page-by-page, as transaction costs are based on the
            // number of dirty pages rather than file ranges. We use whole-file sync for now
            // to ensure data durability without adding excessive complexity.
            node.ops().sync(&node, current_task)?;
        }
        Ok(())
    }

    pub fn madvise(
        &self,
        current_task: &CurrentTask,
        addr: UserAddress,
        length: usize,
        advice: u32,
    ) -> Result<(), Errno> {
        match MadviseAdvice::from_raw(advice) {
            MadviseAdvice::UpdateFlags(advice) => {
                let mut state = self.state.write();
                let mut released_mappings = ReleasedMappings::default();
                let result =
                    state.madvise_update_flags(addr, length, advice, &mut released_mappings);
                released_mappings.finalize(state);
                result
            }
            MadviseAdvice::ReadOnly(advice) => {
                let state = self.state.read();
                if !state.madvise_requires_write_lock(
                    &self.mapping_context,
                    addr,
                    length,
                    advice,
                )? {
                    return state.madvise_read_only(
                        current_task,
                        self,
                        addr,
                        length,
                        advice,
                        /* allow_uffd_reset = */ false,
                    );
                }
                std::mem::drop(state);
                // Re-run under the write lock to exclude concurrent `populate_from_uffd` calls
                // while stripping VMAR permissions, zeroing the VMO, and resetting UFFD state.
                let state = self.state.write();
                state.madvise_read_only(
                    current_task,
                    self,
                    addr,
                    length,
                    advice,
                    /* allow_uffd_reset = */ true,
                )
            }
        }
    }

    pub fn mlock(
        &self,
        current_task: &CurrentTask,
        desired_addr: UserAddress,
        desired_length: usize,
        on_fault: bool,
    ) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result = state.mlock(
            &self.mapping_context,
            current_task,
            desired_addr,
            desired_length,
            on_fault,
            &mut released_mappings,
        );
        // Invalidate the cached stats while the state is still locked (see `map_memory`).
        self.invalidate_cached_stats();
        released_mappings.finalize(state);
        result
    }

    pub fn munlock(
        &self,
        current_task: &CurrentTask,
        desired_addr: UserAddress,
        desired_length: usize,
    ) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result = state.munlock(
            &self.mapping_context,
            current_task,
            desired_addr,
            desired_length,
            &mut released_mappings,
        );
        // Invalidate the cached stats while the state is still locked (see `map_memory`).
        self.invalidate_cached_stats();
        released_mappings.finalize(state);
        result
    }

    /// Implements mlockall().
    pub fn mlockall(&self, current_task: &CurrentTask, flags: MlockallFlags) -> Result<(), Errno> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let result =
            state.mlockall(&self.mapping_context, current_task, flags, &mut released_mappings);
        if matches!(result, Ok(Some(_))) {
            // Invalidate the cached stats while the state is still locked (see `map_memory`).
            self.invalidate_cached_stats();
        }
        released_mappings.finalize(state);

        let Some(range) = result? else {
            return Ok(());
        };

        let kernel = current_task.kernel();
        let needs_always_need =
            matches!(kernel.features.mlock_pin_flavor, MlockPinFlavor::VmarAlwaysNeed);
        let needs_populate =
            !flags.contains(MlockallFlags::ONFAULT) && !kernel.features.mlock_always_onfault;
        if !needs_always_need && !needs_populate {
            return Ok(());
        }

        // Populate under the read lock so other threads can still fault in memory and query the
        // address space in the meantime.
        //
        // For `MlockPinFlavor::VmarAlwaysNeed`, apply `ZX_VMAR_OP_ALWAYS_NEED` here as well.
        let state = self.state.read();
        let always_need_result = if needs_always_need {
            state.apply_vmar_always_need(&self.mapping_context, range.clone())
        } else {
            Ok(())
        };
        if always_need_result.is_ok() && needs_populate {
            let _ = state.populate_locked_range(
                &self.mapping_context,
                range,
                /*best_effort=*/ true,
            );
        }
        self.invalidate_cached_stats();
        always_need_result
    }

    pub fn munlockall(&self) {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        if state.munlockall(&mut released_mappings) {
            // Invalidate the cached stats while the state is still locked (see `map_memory`).
            self.invalidate_cached_stats();
        }
        released_mappings.finalize(state);
    }

    pub fn log_memory_map(&self, task: &Task, fault_address: UserAddress) {
        let fs_context = task.fs();
        let state = self.state.read();
        log_warn!("Memory map for pid={}:", task.pid);
        let mut last_end = UserAddress::from_ptr(0);
        for (range, map) in state.mappings.iter() {
            if fault_address >= last_end && fault_address < range.start {
                log_warn!("{:08x} <= FAULT", fault_address.ptr());
            }

            let perms = format!(
                "{}{}{}{}",
                if map.can_read() { 'r' } else { '-' },
                if map.can_write() { 'w' } else { '-' },
                if map.can_exec() { 'x' } else { '-' },
                if map.flags().contains(MappingFlags::SHARED) { 's' } else { 'p' }
            );

            let backing = match state.get_mapping_backing(map) {
                MappingBacking::Memory(backing) => backing.address_to_offset(range.start),
                MappingBacking::PrivateAnonymous => 0,
            };

            let name_str = match &map.name() {
                MappingNameRef::File(file) => {
                    let Ok(ref fs) = fs_context else {
                        log_warn!("Task {} is not running", task.get_tid());
                        continue;
                    };
                    String::from_utf8_lossy(&file.name().path(fs)).into_owned()
                }
                MappingNameRef::None | MappingNameRef::AioContext(_) => {
                    if map.flags().contains(MappingFlags::SHARED)
                        && map.flags().contains(MappingFlags::ANONYMOUS)
                    {
                        "/dev/zero (deleted)".to_string()
                    } else {
                        "".to_string()
                    }
                }
                MappingNameRef::Stack => "[stack]".to_string(),
                MappingNameRef::Heap => "[heap]".to_string(),
                MappingNameRef::Vdso => "[vdso]".to_string(),
                MappingNameRef::Vvar => "[vvar]".to_string(),
                _ => format!("{:?}", map.name()),
            };

            let fault_marker = if range.contains(&fault_address) { " <= FAULT" } else { "" };

            log_warn!(
                "{:08x}-{:08x} {} {:08x} {}{}",
                range.start.ptr(),
                range.end.ptr(),
                perms,
                backing,
                name_str,
                fault_marker
            );
            last_end = range.end;
        }

        if fault_address >= last_end {
            log_warn!("{:08x} <= FAULT", fault_address.ptr());
        }
    }

    pub fn handle_page_fault(
        self: &Arc<Self>,
        decoded: PageFaultExceptionReport,
        error_code: zx::Status,
    ) -> ExceptionResult {
        let PageFaultExceptionReport {
            faulting_address: raw_faulting_address,
            not_present,
            is_write,
            is_execute,
        } = decoded;
        #[cfg(target_arch = "aarch64")]
        // On aarch64, processes can use Top Byte Ignore (TBI). We need to mask out the top byte of
        // the faulting address to get the actual userspace address.
        let addr = UserAddress::from(raw_faulting_address & 0x00FF_FFFF_FFFF_FFFF);
        #[cfg(not(target_arch = "aarch64"))]
        let addr = UserAddress::from(raw_faulting_address);

        // No mapping can exist outside the user VMAR, so a fault there can't be resolved by
        // materializing a lazy mapping or growing a growsdown mapping, and retrying the access
        // can't succeed. Some language runtimes access address 0 on purpose, for example for null
        // checks or safepoints, so many threads can fault this way at once. Report these faults
        // without taking `self.state`, so they don't queue behind other users of the lock.
        if addr < self.base_addr || addr >= self.maximum_valid_user_address {
            return unresolved_page_fault_signal(error_code, raw_faulting_address, || false);
        }

        // An `ACCESS_DENIED` fault can occur when the user VMAR permissions are stricter than the
        // mapping's permissions in Starnix (e.g. for `userfaultfd`-registered ranges or unmodified
        // writable private file mappings).
        let mut checked_vmar_mapping = false;
        if error_code == zx::Status::ACCESS_DENIED {
            let state = self.state.read();
            if let Some((_, mapping)) = state.mappings.get(addr) {
                if check_access_permissions_in_page_fault(is_write, is_execute, mapping) {
                    // On uffd-registered range, handle according to the uffd rules.
                    if mapping.flags().contains(MappingFlags::UFFD) {
                        // TODO(https://fxbug.dev/391599171): Support other modes
                        assert!(mapping.flags().contains(MappingFlags::UFFD_MISSING));

                        if let Some(_uffd) = state.find_uffd(addr) {
                            // If the SIGBUS feature was set, no event will be sent to the file.
                            // Instead, SIGBUS is delivered to the process that triggered the fault.
                            // TODO(https://fxbug.dev/391599171): For now we only support this feature,
                            // so we assume it is set.
                            // Check for the SIGBUS feature when we start supporting running without it.
                            return ExceptionResult::Signal(SignalInfo::with_detail(
                                SIGBUS,
                                BUS_ADRERR as i32,
                                SignalDetail::SigFault { addr: raw_faulting_address },
                            ));
                        };
                    }
                    if is_write && !mapping.vmar_flags().contains(MappingFlags::WRITE) {
                        std::mem::drop(state);
                        checked_vmar_mapping = true;
                        let mut state = self.state.write();
                        let mut released_mappings = ReleasedMappings::default();
                        let handled = match state.ensure_range_mapped_in_user_vmar_for_access(
                            addr,
                            /* length = */ None,
                            MappingAccess::ForWriting,
                            &self.mapping_context,
                            &mut released_mappings,
                        ) {
                            Ok(true) => true,
                            // Another thread may have enabled write access concurrently, or
                            // changed the mapping's protection before we acquired the write lock.
                            Ok(false) => {
                                state.mappings.get(addr).is_some_and(|(_, m)| m.can_write())
                            }
                            Err(e) => {
                                log_error!("Failed to enable write access to mapping: {e}");
                                false
                            }
                        };
                        released_mappings.finalize(state);
                        if handled {
                            return ExceptionResult::Handled;
                        }
                    } else {
                        // The access may have been denied because of a race between updating
                        // the mapping's VMAR permissions (e.g. when enabling write access on a
                        // private file mapping or unregistering uffd) and the page fault. Retry
                        // the access if Starnix's own information about the mapping allows it.
                        if !(is_write && mapping.is_private_file()) {
                            track_stub!(
                                TODO("https://fxbug.dev/435171399"),
                                "Inconsistent permission fault"
                            );
                        }
                        return ExceptionResult::Handled;
                    }
                }
            }
        }

        if not_present {
            let mut state = self.state.write();
            let mut released_mappings = ReleasedMappings::default();
            let gen_at_lock = state.mappings.generation;
            let handled = 'handled: {
                let mut resolved = false;
                if !checked_vmar_mapping {
                    let access = if is_write {
                        MappingAccess::ForWriting
                    } else {
                        MappingAccess::ForReading
                    };
                    match state.ensure_range_mapped_in_user_vmar_for_access(
                        addr,
                        /* length = */ None,
                        access,
                        &self.mapping_context,
                        &mut released_mappings,
                    ) {
                        Ok(mapped) => resolved = mapped,
                        Err(e) => {
                            log_error!("Failed to map lazy memory: {e}");
                            break 'handled false;
                        }
                    }
                }
                // A not-present fault on an unmapped page may be resolved by extending a GROWSDOWN
                // mapping above it. Attempt growth under the same write lock before the
                // spurious-generation retry check so newly created or concurrently updated address
                // spaces extend the stack on the first fault without an extra round-trip exception.
                if !resolved {
                    resolved = state
                        .extend_growsdown_mapping_to_address(
                            self,
                            addr,
                            is_write,
                            &mut released_mappings,
                        )
                        .unwrap_or_else(|e| {
                            log_warn!("Failed to extend GROWSDOWN mapping: {e}");
                            false
                        });
                }
                if checked_vmar_mapping {
                    break 'handled resolved;
                }
                // Compare against `gen_at_lock` (captured before our own lazy-map and growth
                // attempts) while storing the final generation, so a failed attempt that bumped
                // the generation mid-way cannot look like a concurrent change and loop.
                let old_gen =
                    LAST_SEEN_MAPPING_GENERATION.with(|c| c.replace(state.mappings.generation));
                resolved || old_gen != gen_at_lock
            };
            released_mappings.finalize(state);
            if handled {
                return ExceptionResult::Handled;
            }
        }

        unresolved_page_fault_signal(error_code, raw_faulting_address, || {
            self.state.read().mappings.get(addr).is_some()
        })
    }

    pub fn set_mapping_name(
        &self,
        addr: UserAddress,
        length: usize,
        name: Option<FsString>,
    ) -> Result<(), Errno> {
        if addr.ptr() % *PAGE_SIZE as usize != 0 {
            return error!(EINVAL);
        }
        let end = match addr.checked_add(length) {
            Some(addr) => addr.round_up(*PAGE_SIZE).map_err(|_| errno!(ENOMEM))?,
            None => return error!(EINVAL),
        };
        let new_name = match &name {
            Some(name) => MappingName::Vma(FlyByteStr::new(name.as_bytes())),
            None => MappingName::None,
        };

        let mut memories_to_name: SmallVec<[Arc<MemoryObject>; 1]> = SmallVec::new();
        let mut released_mappings = ReleasedMappings::default();
        let result = {
            let mut state = self.state.write();
            let res = state.set_mapping_name(
                addr,
                end,
                new_name,
                &mut memories_to_name,
                &mut released_mappings,
            );
            released_mappings.finalize(state);
            res
        };
        let zx_name: &[u8] = name.as_deref().map_or(b"", |n| n.as_slice());
        for memory in memories_to_name {
            memory.set_zx_name(zx_name);
        }
        result
    }

    /// Returns [`Ok`] if the entire range specified by `addr..(addr+length)` contains valid
    /// mappings with at least `perms` access flags.
    ///
    /// `perms` must contain only [`ProtectionFlags::ACCESS_FLAGS`] (`READ`, `WRITE`, `EXEC`).
    /// Passing [`ProtectionFlags::empty`] checks mapping coverage only. A zero-length request
    /// returns `Ok(())` without inspecting mappings (after validating alignment of `addr`).
    ///
    /// # Errors
    ///
    /// Returns [`Err(errno)`] where `errno` is:
    ///
    ///   - `EINVAL`: `addr` is not page-aligned, or the range overflows / is too large,
    ///   - `ENOMEM`: one or more pages in the range are not mapped (takes precedence over `EACCES`),
    ///   - `EACCES`: the range is fully mapped, but one or more mappings lack `perms`.
    pub fn ensure_mapped(
        &self,
        addr: UserAddress,
        length: usize,
        perms: ProtectionFlags,
    ) -> Result<(), Errno> {
        debug_assert!(ProtectionFlags::ACCESS_FLAGS.contains(perms));
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        if length == 0 {
            return Ok(());
        }

        let length = round_up_to_system_page_size(length)?;
        let end_addr = addr.checked_add(length).ok_or_else(|| errno!(EINVAL))?;
        let state = self.state.read();
        let mut last_end = addr;
        let mut access_denied = false;
        for (range, mapping) in state.mappings.range(addr..end_addr) {
            if range.start > last_end {
                // This mapping does not start immediately after the last.
                return error!(ENOMEM);
            }
            if !mapping.flags().access_flags().contains(perms) {
                access_denied = true;
            }
            last_end = range.end;
        }
        if last_end < end_addr {
            // There is a gap of no mappings at the end of the range.
            error!(ENOMEM)
        } else if access_denied {
            error!(EACCES)
        } else {
            Ok(())
        }
    }

    /// Returns the memory object mapped at the address and the offset into the memory object of
    /// the address. Intended for implementing futexes.
    pub fn get_mapping_memory(
        &self,
        addr: UserAddress,
        perms: ProtectionFlags,
    ) -> Result<(Arc<MemoryObject>, u64), Errno> {
        // Move a writable `LAZY_PRIVATE_FILE` mapping onto its copy-on-write child first, even
        // when only reading. Its memory is the file VMO, which must not be written. Also, the
        // first write moves the mapping to the child anyway, so returning the file VMO here would
        // give callers memory that the mapping is about to stop using. For example, a shared futex
        // keyed on the file VMO would never be woken by a `FUTEX_WAKE` after that write. Linux
        // does the same: `get_futex_key()` breaks CoW on writable private mappings by getting the
        // page with `FOLL_WRITE` first.
        //
        // Other mappings are looked up under a single read lock. Their memory doesn't depend on
        // whether they are mapped in the user VMAR, so lazy ones are left unmapped.
        {
            let state = self.state.read();
            let (_, mapping) = state.mappings.get(addr).ok_or_else(|| errno!(EFAULT))?;
            if !mapping.flags().access_flags().contains(perms) {
                return error!(EACCES);
            }
            if !MemoryManagerState::mapping_needs_cow_promotion(mapping, perms) {
                return Ok(MemoryManagerState::mapping_memory_at(
                    &self.mapping_context,
                    mapping,
                    addr,
                ));
            }
        }

        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let res = (|| {
            let (_, mapping) = state.mappings.get(addr).ok_or_else(|| errno!(EFAULT))?;
            if !mapping.flags().access_flags().contains(perms) {
                return error!(EACCES);
            }
            state.promote_and_get_mapping_memory(
                &self.mapping_context,
                addr,
                perms,
                &mut released_mappings,
            )
        })();
        released_mappings.finalize(state);
        res
    }

    /// Returns the memory object backing the contiguous mapped range `[addr, addr + length)` and
    /// the starting offset of `addr` into it, if every mapping intersecting the range grants
    /// `perms`, is not `userfaultfd`-registered, and maps contiguous offsets of the same
    /// VMO-backed `Arc<MemoryObject>` handle (checked via [`Arc::ptr_eq`]).
    ///
    /// If any mapping in the range requires copy-on-write promotion of a writable
    /// `LAZY_PRIVATE_FILE` mapping or recording a private file write (`ProtectionFlags::WRITE` on
    /// an unmodified private file mapping), this acquires the state write lock, re-validates
    /// `[addr, addr + length)`, promotes any writable `LAZY_PRIVATE_FILE` mappings (together with
    /// contiguous `LAZY_PRIVATE_FILE` neighbors in their run), records copy-on-write modification
    /// when `perms` includes `ProtectionFlags::WRITE`, and re-validates that `[addr, addr + length)`
    /// resolves to a single contiguous backing `MemoryObject` (returning `ENOTSUP` otherwise).
    ///
    /// # Errors
    ///
    /// Validation errors are evaluated across the entire requested range in the following
    /// precedence order:
    ///
    /// - `EINVAL`: `length == 0`.
    /// - `EFAULT`: `addr + length` overflows, extends past the end of the user VMAR, or
    ///   `[addr, addr + length)` is not completely covered by contiguous mappings (unmapped start,
    ///   tail, or internal gap).
    /// - `EACCES`: any intersecting mapping does not grant all requested `perms`.
    /// - `ENOTSUP`: any intersecting mapping is registered with `userfaultfd`
    ///   ([`MappingFlags::UFFD`], even when `private_anonymous` is
    ///   [`PrivateAnonymousBehavior::Allow`]); any intersecting mapping is backed by
    ///   [`MappingBacking::PrivateAnonymous`] when `private_anonymous` is
    ///   [`PrivateAnonymousBehavior::Disallow`]; any intersecting mapping is backed by a non-VMO
    ///   [`MemoryObject`] ([`MemoryObject::as_vmo`] returns `None`, such as [`MemoryObject::RingBuf`]
    ///   or [`MemoryObject::MemoryMappedClock`]); or intersecting mappings do not share the same
    ///   `Arc<MemoryObject>` handle ([`Arc::ptr_eq`], even if distinct handles reference the same
    ///   VMO KOID) or do not map contiguous offsets (including if copy-on-write promotion leaves
    ///   segments on distinct backing objects).
    ///
    /// On the promotion path, errors from copy-on-write promotion or VMAR protection updates
    /// (such as `ENOMEM`) are also propagated.
    pub fn get_contiguous_mapping_memory(
        &self,
        addr: UserAddress,
        length: usize,
        perms: ProtectionFlags,
        private_anonymous: PrivateAnonymousBehavior,
    ) -> Result<(Arc<MemoryObject>, u64), Errno> {
        if length == 0 {
            return error!(EINVAL);
        }

        {
            let state = self.state.read();
            if let ContiguousMappingMemory::Ready(memory, offset) = state
                .resolve_contiguous_mapping_memory(
                    &self.mapping_context,
                    addr,
                    length,
                    perms,
                    private_anonymous,
                )?
            {
                return Ok((memory, offset));
            }
        }

        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let res = (|| match state.resolve_contiguous_mapping_memory(
            &self.mapping_context,
            addr,
            length,
            perms,
            private_anonymous,
        )? {
            ContiguousMappingMemory::Ready(memory, offset) => Ok((memory, offset)),
            ContiguousMappingMemory::NeedsPromotion => state
                .promote_and_get_contiguous_mapping_memory(
                    &self.mapping_context,
                    addr,
                    length,
                    perms,
                    private_anonymous,
                    &mut released_mappings,
                ),
        })();
        released_mappings.finalize(state);
        res
    }

    /// Does a rough check that the given address is plausibly in the address space of the
    /// application. This does not mean the pointer is valid for any particular purpose or that
    /// it will remain so!
    ///
    /// In some syscalls, Linux seems to do some initial validation of the pointer up front to
    /// tell the caller early if it's invalid. For example, in epoll_wait() it's returning a vector
    /// of events. If the caller passes an invalid pointer, it wants to fail without dropping any
    /// events. Failing later when actually copying the required events to userspace would mean
    /// those events will be lost. But holding a lock on the memory manager for an asynchronous
    /// wait is not desirable.
    ///
    /// Testing shows that Linux seems to do some initial plausibility checking of the pointer to
    /// be able to report common usage errors before doing any (possibly unreversable) work. This
    /// checking is easy to get around if you try, so this function is also not required to
    /// be particularly robust. Certainly the more advanced cases of races (the memory could be
    /// unmapped after this call but before it's used) are not handled.
    ///
    /// The buffer_size variable is the size of the data structure that needs to fit
    /// in the given memory.
    ///
    /// Returns the error EFAULT if invalid.
    pub fn check_plausible(&self, addr: UserAddress, buffer_size: usize) -> Result<(), Errno> {
        let state = self.state.read();

        if let Some(range) = state.mappings.last_range() {
            if (range.end - buffer_size)? >= addr {
                return Ok(());
            }
        }
        error!(EFAULT)
    }

    pub fn get_aio_context(&self, addr: UserAddress) -> Option<Arc<AioContext>> {
        let state = self.state.read();
        state.get_aio_context(addr).map(|(_, aio_context)| aio_context)
    }

    pub fn destroy_aio_context(
        self: &Arc<Self>,
        addr: UserAddress,
    ) -> Result<Arc<AioContext>, Errno> {
        let mut released_mappings = ReleasedMappings::default();

        // Hold the lock throughout the operation to uphold memory manager's invariants.
        // See mm/README.md.
        let mut state = self.state.write();

        // Validate that this address actually has an AioContext. We need to hold the state lock
        // until we actually remove the mappings to ensure that another thread does not manipulate
        // the mappings after we've validated that they contain an AioContext.
        let Some((range, aio_context)) = state.get_aio_context(addr) else {
            return error!(EINVAL);
        };

        let length = range.end - range.start;
        let result = state.unmap(self, range.start, length, &mut released_mappings);

        released_mappings.finalize(state);

        result.map(|_| aio_context)
    }

    /// Unmaps and drops all [`AioContext`] mappings from this address space.
    ///
    /// Invoked when the last running task detaches from this `MemoryManager`, while the caller
    /// still holds a strong `Arc<MemoryManager>`, so `AioContext::drop` runs synchronously at the
    /// `Unlocked` lock level independently of `MemoryManager::drop`.
    fn exit_aio(self: &Arc<Self>) {
        assert_lock_level::<Unlocked>();
        let mut released_mappings = ReleasedMappings::default();
        let mut state = self.state.write();
        let aio_ranges: SmallVec<[Range<UserAddress>; 2]> = state
            .mappings
            .iter()
            .filter_map(|(range, mapping)| {
                matches!(mapping.name(), MappingNameRef::AioContext(_)).then_some(range.clone())
            })
            .collect();
        let mut all_unmapped = true;
        for range in aio_ranges {
            let length = range.end - range.start;
            if let Err(err) = state.unmap(self, range.start, length, &mut released_mappings) {
                log_warn!("Failed to unmap AIO context at {range:?} during exit: {err:?}");
                all_unmapped = false;
            }
        }
        if all_unmapped {
            self.has_aio_contexts.write(&state).store(false, Ordering::Release);
        }
        released_mappings.finalize(state);
    }

    pub fn get_mapping_name(
        &self,
        addr: UserAddress,
    ) -> Result<Option<flyweights::FlyByteStr>, Errno> {
        let state = self.state.read();
        let (_, mapping) = state.mappings.get(addr).ok_or_else(|| errno!(EFAULT))?;
        if let MappingNameRef::Vma(name) = mapping.name() {
            Ok(Some(name.clone()))
        } else {
            Ok(None)
        }
    }

    #[cfg(test)]
    pub fn get_mapping_count(&self) -> usize {
        self.state.read().mappings.len()
    }

    fn extend_growsdown_mapping_to_address(
        &self,
        addr: UserAddress,
        is_write: bool,
    ) -> Result<bool, Error> {
        let mut state = self.state.write();
        let mut released_mappings = ReleasedMappings::default();
        let res =
            state.extend_growsdown_mapping_to_address(self, addr, is_write, &mut released_mappings);
        released_mappings.finalize(state);
        res
    }

    pub fn get_total_usage(&self) -> usize {
        self.state.read().mappings.total_usage
    }

    /// Returns `(vm_size, vm_rss)` in bytes for `/proc/[pid]/stat` without walking Zircon VMARs.
    ///
    /// Used on the `should_skip_memory_stats` fast path (e.g. `traced`, `traced_probes`, and
    /// `lmkd`) to avoid `ZX_INFO_VMAR_MAPS` walks while still reporting exact `O(1)` `vsize` from
    /// `state.mappings.total_usage` and the most recent cached `vm_rss` (or 1 page when uncached
    /// and `vsize >= PAGE_SIZE`), clamped to `vsize` so `vm_rss <= vm_size` always holds.
    pub fn get_stat_vsize_and_rss(&self, state: &MemoryManagerState) -> (usize, usize) {
        let vsize = state.mappings.total_usage;
        let page_size = *PAGE_SIZE as usize;
        let vm_rss =
            self.cached_stats.lock().map_or(page_size, |(_, stats)| stats.vm_rss).min(vsize);
        (vsize, vm_rss)
    }

    /// Returns memory statistics for this address space.
    ///
    /// Computing resident stats requires an expensive Zircon `ZX_INFO_VMAR_MAPS` walk, so results
    /// are cached in `self.cached_stats`. `cache_mode` sets how old a cached entry may be; see
    /// [`StatsCacheMode`]. A large forked child starts with its parent's entry, which only other
    /// readers of `/proc/<pid>/{stat,status}` use (see `seed_child_cached_stats`). When returning
    /// cached stats:
    /// - `vm_size` and `vm_stack` are always exact (`O(1)` from `Mappings::{total_usage,
    ///   stack_usage}`), and so is `vm_lck` (from `Mappings::locked_usage`).
    /// - `MAP_POPULATE` (when `!prot_flags.is_empty()`, since `PROT_NONE` does not populate
    ///   pages), `mlock`, `munlock`, `mlockall`, `munlockall`, and
    ///   `materialize_all_lazy_mappings_for_stats` expire the cache, while `process_mrelease`
    ///   clears it, so bulk page population/reclaim, lazy materialization, and `rss_locked`
    ///   changes trigger a fresh walk on the next permitted read.
    /// - Other `Mappings` mutations (lazy VMA fault materialization, `mprotect`, `PR_SET_VMA`,
    ///   `madvise`, non-`POPULATE` `mmap`, `PROT_NONE` `MAP_POPULATE`, `munmap`) and in-place page
    ///   faults do not invalidate the cache, so `vm_rss`, `rss_*`, `vm_swap`, `vm_data`, and
    ///   `vm_exe` may be stale by up to the TTL `cache_mode` allows, except that cached entries
    ///   with `vm_rss > vm_size` or `rss_locked > vm_lck` (after a large `munmap`) are bypassed so
    ///   that `vm_rss <= vm_size` and `rss_locked <= vm_lck` always hold.
    ///   Callers requiring immediate resident page accuracy on self-reads (such as
    ///   `/proc/self/statm`) pass [`StatsCacheMode::BypassForSelf`].
    ///
    /// The Zircon mappings are walked without holding the state lock, so the resident stats are
    /// best-effort if the mappings change during the walk. They are clamped so that
    /// `vm_rss <= vm_size` still holds.
    pub fn get_stats(&self, current_task: &CurrentTask, cache_mode: StatsCacheMode) -> MemoryStats {
        self.get_stats_locked(current_task, self.state.read(), cache_mode)
    }

    /// Like [`Self::get_stats`], for a caller that already holds the state lock for reading, e.g.
    /// to read other state with the same lock acquisition. Takes over `state`, and releases it
    /// before walking the Zircon mappings.
    pub fn get_stats_locked(
        &self,
        current_task: &CurrentTask,
        state: LockDepReadGuard<'_, MemoryManagerState>,
        cache_mode: StatsCacheMode,
    ) -> MemoryStats {
        self.get_stats_locked_impl(current_task, state, cache_mode, None)
    }

    /// Like [`Self::get_stats_locked`], using an explicit `now` timestamp (clamped to current
    /// monotonic time so callers cannot pin future timestamps) for deterministic test clocks.
    pub fn get_stats_locked_at(
        &self,
        current_task: &CurrentTask,
        state: LockDepReadGuard<'_, MemoryManagerState>,
        cache_mode: StatsCacheMode,
        now: zx::MonotonicInstant,
    ) -> MemoryStats {
        self.get_stats_locked_impl(current_task, state, cache_mode, Some(now))
    }

    fn get_stats_locked_impl(
        &self,
        current_task: &CurrentTask,
        state: LockDepReadGuard<'_, MemoryManagerState>,
        cache_mode: StatsCacheMode,
        fixed_now: Option<zx::MonotonicInstant>,
    ) -> MemoryStats {
        let sample_now = || match fixed_now {
            Some(ts) => ts.min(zx::MonotonicInstant::get()),
            None => zx::MonotonicInstant::get(),
        };
        let is_self_read =
            current_task.mm().map_or(false, |mm| std::ptr::eq(Arc::as_ptr(&mm), self));

        let total_usage = state.mappings.total_usage;
        let stack_usage = state.mappings.stack_usage;
        // Like `VmSize`, `VmLck` counts the full size of the locked mappings, whether or not their
        // pages are resident.
        let locked_usage = state.mappings.locked_usage;
        let cache_ttl = match (cache_mode, is_self_read) {
            (StatsCacheMode::BypassForSelf, true) => None,
            (StatsCacheMode::AllowStaleForOthers, false) => Some(OTHER_READER_STATS_CACHE_TTL),
            _ => Some(STATS_CACHE_TTL),
        };
        let now = if let Some(cache_ttl) = cache_ttl {
            let cached = self.cached_stats.lock();
            // Sample monotonic time under `cached_stats.lock()` on the production path so a reader
            // waiting behind a writer does not observe a freshly cached `timestamp > now`.
            let now = sample_now();
            if let Some((timestamp, mut stats)) = *cached {
                // `munmap` does not invalidate `cached_stats`, so unmapping a large populated
                // region can drop `total_usage` (`vm_size`) below the cached `vm_rss`. Bypass the
                // cache when `stats.vm_rss > total_usage` so `vm_rss <= vm_size` always holds.
                // Likewise for `rss_locked` and `locked_usage` (`vm_lck`).
                if is_cached_stats_fresh(timestamp, now, cache_ttl)
                    && stats.vm_rss <= total_usage
                    && stats.rss_locked <= locked_usage
                {
                    stats.vm_size = total_usage;
                    stats.vm_stack = stack_usage;
                    stats.vm_lck = locked_usage;
                    return stats;
                }
            }
            now
        } else {
            sample_now()
        };

        let mut stats = MemoryStats::default();
        // Recounting all the mappings is O(number of mappings), so it's only done in debug builds.
        debug_assert_eq!(
            (total_usage, stack_usage, locked_usage),
            state.mappings.usage_in_range(&(UserAddress::NULL..UserAddress::from(u64::MAX))),
        );
        stats.vm_size = total_usage;
        stats.vm_stack = stack_usage;
        stats.vm_lck = locked_usage;

        // Walking the Zircon mappings is slow, and holding the state lock during the walk would
        // block every mapping change and lazy mapping fault of the process. Instead, take a
        // snapshot of what the stats need from each mapping, and release the lock before the walk.
        struct MappingSummary {
            range: Range<UserAddress>,
            flags: MappingFlags,
            private_anonymous: bool,
            is_file: bool,
        }
        let mm_mappings: Vec<_> = state
            .mappings
            .iter()
            .map(|(range, mapping)| MappingSummary {
                range: range.clone(),
                flags: mapping.flags(),
                private_anonymous: mapping.private_anonymous(),
                is_file: mapping.name().is_file(),
            })
            .collect();
        let invalidations = self.cached_stats_invalidations.load(Ordering::Relaxed);
        std::mem::drop(state);

        // `mm_mappings` is known before the walk, so recording it shows how well it predicts the
        // number of Zircon mappings that the walk returns.
        fuchsia_trace::instant!(
            CATEGORY_STARNIX_MM,
            "MemoryManager::get_stats::mm_mappings",
            fuchsia_trace::Scope::Thread,
            "count" => mm_mappings.len() as u64
        );
        self.with_zx_mappings(current_task, |zx_mappings| {
            let mut mappings_iter = mm_mappings.iter().peekable();
            for zx_mapping in zx_mappings {
                // We only care about map info for actual mappings.
                let zx_details = zx_mapping.details();
                let Some(zx_details) = zx_details.as_mapping() else { continue };
                while mappings_iter
                    .peek()
                    .is_some_and(|mm_mapping| mm_mapping.range.end.ptr() <= zx_mapping.base)
                {
                    mappings_iter.next();
                }
                // Skip the Zircon mappings that do not start within a mapping of the snapshot,
                // which can happen if the mappings changed after the snapshot was taken.
                let Some(mm_mapping) = mappings_iter
                    .peek()
                    .filter(|mm_mapping| mm_mapping.range.start.ptr() <= zx_mapping.base)
                else {
                    continue;
                };

                stats.vm_rss += zx_details.committed_bytes;
                stats.vm_swap += zx_details.populated_bytes - zx_details.committed_bytes;

                if mm_mapping.flags.contains(MappingFlags::SHARED) {
                    stats.rss_shared += zx_details.committed_bytes;
                } else if mm_mapping.private_anonymous {
                    stats.rss_anonymous += zx_details.committed_bytes;
                } else if mm_mapping.is_file {
                    stats.rss_file += zx_details.committed_bytes;
                }

                if mm_mapping.flags.contains(MappingFlags::LOCKED) {
                    stats.rss_locked += zx_details.committed_bytes;
                }

                if mm_mapping.flags.contains(MappingFlags::ELF_BINARY)
                    && mm_mapping.flags.contains(MappingFlags::WRITE)
                {
                    stats.vm_data += zx_mapping.size;
                }

                if mm_mapping.flags.contains(MappingFlags::ELF_BINARY)
                    && mm_mapping.flags.contains(MappingFlags::EXEC)
                {
                    stats.vm_exe += zx_mapping.size;
                }
            }
        });

        // A mapping that grew or was replaced by a larger one during the walk can contribute more
        // committed bytes than the snapshot accounts for. Clamp the resident stats so that, as on
        // Linux, `vm_rss` does not exceed `vm_size` and none of its breakdowns exceeds `vm_rss`.
        stats.vm_rss = stats.vm_rss.min(stats.vm_size);
        stats.rss_anonymous = stats.rss_anonymous.min(stats.vm_rss);
        stats.rss_file = stats.rss_file.min(stats.vm_rss);
        stats.rss_shared = stats.rss_shared.min(stats.vm_rss);
        stats.rss_locked = stats.rss_locked.min(stats.vm_rss).min(stats.vm_lck);

        // TODO(https://fxbug.dev/396221597): Placeholder for now. We need kernel support to track
        // the committed bytes high water mark.
        stats.vm_rss_hwm = STUB_VM_RSS_HWM;
        // Do not cache the stats if the cache was invalidated after the snapshot was taken, as they
        // may not reflect the change that invalidated it, or if a strictly newer valid walk already
        // populated `cached_stats`.
        let mut cached_stats = self.cached_stats.lock();
        let cached_is_newer = cached_stats.is_some_and(|(cached_ts, _)| {
            cached_ts != zx::MonotonicInstant::INFINITE_PAST && cached_ts > now
        });
        if self.cached_stats_invalidations.load(Ordering::Relaxed) == invalidations
            && now != zx::MonotonicInstant::INFINITE_PAST
            && !cached_is_newer
        {
            *cached_stats = Some((now, stats));
        }
        stats
    }

    fn run_atomic_op<F, T>(
        &self,
        futex_addr: FutexAddress,
        access: MappingAccess,
        mut op: F,
    ) -> Result<T, Errno>
    where
        F: FnMut(&usercopy::Usercopy) -> Result<T, ()>,
    {
        let uc = usercopy();
        // Try the lock-free fast path first.
        // Note: `op` returns `Err(())` strictly on memory access faults. For
        // compare-exchange operations, a logical mismatch is wrapped inside a
        // successful `Ok(value_or_error)`, meaning we will short-circuit here
        // and won't incorrectly retry on logical failures.
        if let Ok(val) = op(uc) {
            return Ok(val);
        }
        self.ensure_range_mapped_in_user_vmar_for_access(
            futex_addr.into(),
            /* length = */ None,
            access,
        )?;
        op(uc).map_err(|_| errno!(EFAULT))
    }

    pub fn atomic_load_u32_acquire(&self, futex_addr: FutexAddress) -> Result<u32, Errno> {
        self.run_atomic_op(futex_addr, MappingAccess::ForReading, |uc| {
            uc.atomic_load_u32_acquire(futex_addr.ptr())
        })
    }

    pub fn atomic_load_u32_relaxed(&self, futex_addr: FutexAddress) -> Result<u32, Errno> {
        self.run_atomic_op(futex_addr, MappingAccess::ForReading, |uc| {
            uc.atomic_load_u32_relaxed(futex_addr.ptr())
        })
    }

    pub fn atomic_store_u32_relaxed(
        &self,
        futex_addr: FutexAddress,
        value: u32,
    ) -> Result<(), Errno> {
        self.run_atomic_op(futex_addr, MappingAccess::ForWriting, |uc| {
            uc.atomic_store_u32_relaxed(futex_addr.ptr(), value)
        })
    }

    pub fn atomic_compare_exchange_u32_acq_rel(
        &self,
        futex_addr: FutexAddress,
        current: u32,
        new: u32,
    ) -> CompareExchangeResult<u32> {
        CompareExchangeResult::from_usercopy(self.run_atomic_op(
            futex_addr,
            MappingAccess::ForWriting,
            |uc| uc.atomic_compare_exchange_u32_acq_rel(futex_addr.ptr(), current, new),
        ))
    }

    pub fn atomic_compare_exchange_weak_u32_acq_rel(
        &self,
        futex_addr: FutexAddress,
        current: u32,
        new: u32,
    ) -> CompareExchangeResult<u32> {
        CompareExchangeResult::from_usercopy(self.run_atomic_op(
            futex_addr,
            MappingAccess::ForWriting,
            |uc| uc.atomic_compare_exchange_weak_u32_acq_rel(futex_addr.ptr(), current, new),
        ))
    }
}

impl MemoryAccessor for MemoryManager {
    fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        // Using a `MemoryManager` directly generally indicates that the memory is being read from a
        // task different than the `CurrentTask`, so its address space may not be mapped and access
        // must go through the backing VMO.
        self.syscall_read_memory(addr, bytes)
    }

    fn read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.syscall_read_memory_partial_until_null_byte(addr, bytes)
    }

    fn read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.syscall_read_memory_partial(addr, bytes)
    }

    fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        self.syscall_write_memory(addr, bytes)
    }

    fn write_memory_partial(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        self.syscall_write_memory_partial(addr, bytes)
    }

    fn zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno> {
        self.syscall_zero(addr, length)
    }
}

impl TaskMemoryAccessor for MemoryManager {
    fn maximum_valid_address(&self) -> Option<UserAddress> {
        Some(self.maximum_valid_user_address)
    }

    fn ensure_buffers_mapped_in_user_vmar(
        &self,
        _buffers: &[UserBuffer],
        _access: MappingAccess,
    ) -> Result<(), Errno> {
        // Using `MemoryManager` rather than `CurrentTask` indicates that the target address space
        // is not mapped in the current thread, so buffers cannot be mapped for direct user-VMAR
        // access. Returning `ENOTSUP` lets callers of `peek_each_segment` (like
        // `with_iovec_segments`) fall back to `InputBuffer` / `OutputBuffer` read/write methods.
        error!(ENOTSUP)
    }
}

/// The result of an atomic compare/exchange operation on user memory.
#[derive(Debug, Clone)]
pub enum CompareExchangeResult<T> {
    /// The current value provided matched the one observed in memory and the new value provided
    /// was written.
    Success,
    /// The provided current value did not match the current value in memory.
    Stale { observed: T },
    /// There was a general error while accessing the requested memory.
    Error(Errno),
}

impl<T> CompareExchangeResult<T> {
    fn from_usercopy(res: Result<Result<T, T>, Errno>) -> Self {
        match res {
            Ok(Ok(_)) => Self::Success,
            Ok(Err(observed)) => Self::Stale { observed },
            Err(e) => Self::Error(e),
        }
    }
}

impl<T> From<Errno> for CompareExchangeResult<T> {
    fn from(e: Errno) -> Self {
        Self::Error(e)
    }
}

/// The user-space address at which a mapping should be placed. Used by [`MemoryManager::map`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesiredAddress {
    /// Map at any address chosen by the kernel.
    Any,
    /// The address is a hint. If the address overlaps an existing mapping a different address may
    /// be chosen.
    Hint(UserAddress),
    /// The address is a requirement. If the address overlaps an existing mapping (and cannot
    /// overwrite it), mapping fails.
    Fixed(UserAddress),
    /// The address is a requirement. If the address overlaps an existing mapping (and cannot
    /// overwrite it), they should be unmapped.
    FixedOverwrite(UserAddress),
}

/// The user-space address at which a mapping should be placed. Used by [`map_in_vmar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedAddress {
    /// See DesiredAddress::Fixed.
    Fixed(UserAddress),
    /// See DesiredAddress::FixedOverwrite.
    FixedOverwrite(UserAddress),
}

impl SelectedAddress {
    fn addr(&self) -> UserAddress {
        match self {
            SelectedAddress::Fixed(addr) => *addr,
            SelectedAddress::FixedOverwrite(addr) => *addr,
        }
    }
}

/// How long `MemoryManager::get_stats` returns `cached_stats`, unless `StatsCacheMode` says
/// otherwise.
const STATS_CACHE_TTL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);

/// How long `MemoryManager::get_stats` returns `cached_stats` to other processes and kernel
/// threads under `StatsCacheMode::AllowStaleForOthers`. Each miss walks all of the target's
/// Zircon mappings. System services poll other processes' `/proc/<pid>/{stat,status}` every few
/// seconds, mostly for fields other than resident stats, so a TTL well above that period avoids a
/// walk on most polls. Resident stats in those files can be this stale, since page faults do not
/// invalidate the cache.
const OTHER_READER_STATS_CACHE_TTL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(30);

// `seed_child_cached_stats` relies on an entry older than `STATS_CACHE_TTL` still being usable
// under `OTHER_READER_STATS_CACHE_TTL`, which needs the latter to be strictly longer.
const _: () = assert!(STATS_CACHE_TTL.into_nanos() < OTHER_READER_STATS_CACHE_TTL.into_nanos());

/// Minimum child address-space size (`vm_size`, including reservations) for seeding the child's
/// `cached_stats` from its parent on fork. Children of large runtime processes are well above it
/// and are often read by other processes right after fork, while most native fork children are
/// below it and get exact first reads.
const MIN_FORK_SEED_TOTAL_USAGE: usize = 1 << 30;

fn is_cached_stats_fresh(
    timestamp: zx::MonotonicInstant,
    now: zx::MonotonicInstant,
    ttl: zx::MonotonicDuration,
) -> bool {
    timestamp != zx::MonotonicInstant::INFINITE_PAST && now >= timestamp && now - timestamp < ttl
}

/// Returns the `cached_stats` entry that a forked child with `child_total_usage` bytes of mappings
/// starts with, given its parent's entry.
///
/// The seed's timestamp is at least `STATS_CACHE_TTL` before `now`, so the child's own reads and
/// `/proc/<pid>/{statm,smaps_rollup}` ignore it. Other readers of `/proc/<pid>/{stat,status}` use
/// it no longer than they would use the parent's entry. Until it expires or is replaced, they see
/// the parent's resident stats instead of the child's.
fn seed_child_cached_stats(
    parent: Option<(zx::MonotonicInstant, MemoryStats)>,
    child_total_usage: usize,
    now: zx::MonotonicInstant,
) -> Option<(zx::MonotonicInstant, MemoryStats)> {
    if child_total_usage < MIN_FORK_SEED_TOTAL_USAGE {
        return None;
    }
    let (timestamp, mut stats) = parent?;
    // `get_stats` would never use an entry that is expired for every reader, or that has more
    // resident memory than the child has mappings.
    if !is_cached_stats_fresh(timestamp, now, OTHER_READER_STATS_CACHE_TTL)
        || stats.vm_rss > child_total_usage
    {
        return None;
    }
    // Memory locks are not inherited across fork.
    stats.rss_locked = 0;
    Some((timestamp.min(now - STATS_CACHE_TTL), stats))
}

/// How old a `cached_stats` entry `MemoryManager::get_stats` may return. A read is a self-read
/// when the reader shares the address space, and otherwise comes from another process or a
/// kernel thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatsCacheMode {
    /// Up to `STATS_CACHE_TTL` old for every reader (used for `/proc/<pid>/smaps_rollup`, which
    /// only reports memory usage).
    AllowCached,
    /// Up to `STATS_CACHE_TTL` old on self-reads, and up to `OTHER_READER_STATS_CACHE_TTL` old
    /// for other readers (used for `/proc/<pid>/{stat,status}`, which other processes poll mostly
    /// for fields other than resident stats).
    AllowStaleForOthers,
    /// Bypasses `cached_stats` on self-reads, to reflect in-place committed page changes from
    /// userspace page faults immediately, and allows up to `STATS_CACHE_TTL` for other readers
    /// (used for `/proc/<pid>/statm`).
    BypassForSelf,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryStats {
    pub vm_size: usize,
    pub vm_rss: usize,
    pub vm_rss_hwm: usize,
    pub rss_anonymous: usize,
    pub rss_file: usize,
    pub rss_shared: usize,
    pub vm_data: usize,
    pub vm_stack: usize,
    pub vm_exe: usize,
    pub vm_swap: usize,
    /// The full size of the locked mappings, whether or not their pages are resident.
    pub vm_lck: usize,
    /// The resident memory of the locked mappings.
    pub rss_locked: usize,
}

fn create_anonymous_mapping_memory_object(size: u64) -> Result<MemoryObject, Errno> {
    // mremap can grow memory regions, so make sure the memory object is resizable.
    let memory = MemoryObject::from(
        zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, size).map_err(|s| match s {
            zx::Status::NO_MEMORY => errno!(ENOMEM),
            zx::Status::OUT_OF_RANGE => errno!(ENOMEM),
            _ => impossible_error(s),
        })?,
    )
    .with_zx_name(b"starnix:memory_manager");

    memory.set_zx_name(b"starnix-anon");

    // TODO(https://fxbug.dev/42056890): Audit replace_as_executable usage
    memory.replace_as_executable(&VMEX_RESOURCE).map_err(impossible_error)
}

/// Creates a memory object that can be used in an anonymous mapping for the `mmap` syscall.
pub fn create_anonymous_mapping_memory(size: u64) -> Result<Arc<MemoryObject>, Errno> {
    Ok(Arc::new(create_anonymous_mapping_memory_object(size)?))
}

/// Creates a shared-memory-tracked anonymous mapping memory object (for `MAP_SHARED | MAP_ANONYMOUS`
/// and `/dev/zero` `MAP_SHARED`).
pub fn create_shmem_anonymous_mapping_memory(
    kernel: &Kernel,
    size: u64,
) -> Result<Arc<MemoryObject>, Errno> {
    let memory = create_anonymous_mapping_memory_object(size)?;
    Ok(Arc::new(kernel.expando.get::<crate::mm::memory::ShmemRegistry>().register_memory(memory)))
}

fn generate_random_offset_for_aslr() -> usize {
    // Generate a number with ASLR_RANDOM_BITS.
    let randomness = {
        let mask = (1 << ASLR_RANDOM_BITS) - 1;
        let mut bytes = [0; std::mem::size_of::<usize>()];
        starnix_crypto::cprng_draw(&mut bytes);
        usize::from_le_bytes(bytes) & mask
    };

    // Transform it into a page-aligned offset.
    randomness * (*PAGE_SIZE as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::UserFaultFeatures;
    use crate::mm::memory_accessor::{MemoryAccessor, MemoryAccessorExt};
    use crate::mm::syscalls::do_mmap;
    use crate::signals::compute_vdso_sigreturn_address;
    use crate::task::KernelFeatures;
    use crate::testing::*;
    use crate::vfs::pseudo::dynamic_file::DynamicFileBuf;
    use crate::vfs::{
        FdFlags, FdNumber, FileObject, FileOps, fileops_impl_dataless, fileops_impl_memory,
        fileops_impl_noop_sync, fileops_impl_seekless, new_memfd,
    };
    use assert_matches::assert_matches;
    use itertools::assert_equal;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::{UserCString, UserRef};
    use starnix_uapi::{
        MAP_ANONYMOUS, MAP_FIXED, MAP_GROWSDOWN, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE,
        PROT_READ, PROT_WRITE, rlimit,
    };
    use test_case::test_case;
    use zerocopy::{FromBytes, Immutable, KnownLayout};

    #[::fuchsia::test]
    fn test_mapping_flags() {
        let options = MappingOptions::ANONYMOUS;
        let access_flags = ProtectionFlags::READ | ProtectionFlags::WRITE;
        let mapping_flags = MappingFlags::from_access_flags_and_options(access_flags, options);
        assert_eq!(mapping_flags.access_flags(), access_flags);
        assert_eq!(mapping_flags.options(), options);

        let new_access_flags = ProtectionFlags::READ | ProtectionFlags::EXEC;
        let adusted_mapping_flags = mapping_flags.with_access_flags(new_access_flags);
        assert_eq!(adusted_mapping_flags.access_flags(), new_access_flags);
        assert_eq!(adusted_mapping_flags.options(), options);
    }

    #[::fuchsia::test]
    fn test_write_vm_flags() {
        let options = MappingOptions::ANONYMOUS;
        let access_flags = ProtectionFlags::READ | ProtectionFlags::WRITE;
        let mapping_flags = MappingFlags::from_access_flags_and_options(access_flags, options);
        let mapping = Mapping::with_name(
            MappingBacking::PrivateAnonymous,
            mapping_flags,
            MappingName::None,
            MappingMode::Eager,
        );
        let mut sink = DynamicFileBuf::default();
        mapping.write_vm_flags(&mut sink);
        let bytes: Vec<u8> = sink.into();
        let str_flags = std::str::from_utf8(&bytes).unwrap();
        assert!(str_flags.contains("rd "));
        assert!(str_flags.contains("wr "));
        assert!(str_flags.contains("mr "));
        assert!(str_flags.contains("mw "));
        assert!(str_flags.contains("ac "));
        assert!(!str_flags.contains("dd "));

        // Exhaustive test covering all 16 VM flags:
        // rd, wr, ex, sh, mr, mw, me, ms, gd, lo, dc, de, ac, wf, dd, and um.
        let all_access = ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC;
        let all_options = MappingOptions::SHARED
            | MappingOptions::GROWSDOWN
            | MappingOptions::DONTFORK
            | MappingOptions::WIPEONFORK
            | MappingOptions::DONT_EXPAND
            | MappingOptions::DONTDUMP;
        let mut exhaustive_flags =
            MappingFlags::from_access_flags_and_options(all_access, all_options);
        exhaustive_flags |= MappingFlags::LOCKED | MappingFlags::UFFD_MISSING;

        let mapping_all = Mapping::with_name(
            MappingBacking::PrivateAnonymous,
            exhaustive_flags,
            MappingName::None,
            MappingMode::Eager,
        );
        let mut sink_all = DynamicFileBuf::default();
        mapping_all.write_vm_flags(&mut sink_all);
        let bytes_all: Vec<u8> = sink_all.into();
        let str_all = std::str::from_utf8(&bytes_all).unwrap();

        // Verify the exact full sequence
        assert_eq!(str_all, "rd wr ex sh mr mw me ms gd lo dc de ac wf dd um ");
    }

    #[::fuchsia::test]
    fn test_mapping_flags_populate_is_not_stored() {
        // POPULATE is a creation only option and must be stripped when used in creating the actual
        // MappingFlags.
        let options = MappingOptions::ANONYMOUS | MappingOptions::POPULATE;
        let access_flags = ProtectionFlags::READ | ProtectionFlags::WRITE;
        let mapping_flags = MappingFlags::from_access_flags_and_options(access_flags, options);
        assert!(!mapping_flags.contains(MappingFlags::LOCKED));
        assert_eq!(mapping_flags.options(), MappingOptions::ANONYMOUS);

        // A locked mapping must not report `POPULATE` as one of its options.
        let locked_flags = mapping_flags | MappingFlags::LOCKED;
        assert_eq!(locked_flags.options(), MappingOptions::ANONYMOUS);
    }

    #[::fuchsia::test]
    async fn test_any_ranges_lazy() {
        spawn_kernel_and_run(async |current_task| {
            let mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
            let page_size = *PAGE_SIZE as usize;
            let addr = (mm.base_addr + 10 * page_size).unwrap();
            let length = page_size;

            let memory = create_anonymous_mapping_memory(length as u64).unwrap();
            let flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::empty(),
            );

            let mapping = Mapping::with_name(
                MappingBacking::Memory(MappingBackingMemory::new(addr, memory, 0)),
                flags,
                MappingName::None,
                MappingMode::Lazy,
            );

            {
                let mut state = mm.state.write();
                state.mappings.insert(addr..(addr + length).unwrap(), mapping);
            }

            {
                let state = mm.state.read();
                assert!(state.any_ranges_need_vmar_update(
                    std::iter::once((addr, Some(length))),
                    MappingAccess::ForReading,
                ));
            }

            assert!(mm.ensure_range_mapped_in_user_vmar(addr, Some(length)).unwrap());

            {
                let state = mm.state.read();
                assert!(!state.any_ranges_need_vmar_update(
                    std::iter::once((addr, Some(length))),
                    MappingAccess::ForReading,
                ));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_has_lazy_mappings_fast_path() {
        spawn_kernel_and_run(async |current_task| {
            let mm = Arc::clone(current_task.mm().unwrap());
            let page_size = *PAGE_SIZE as usize;
            assert!(!mm.has_lazy_mappings);

            // Normal eager mappings take the fast path for `ForReading`.
            let anon_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            assert!(!mm.has_lazy_mappings);
            assert_eq!(
                mm.ensure_ranges_mapped_in_user_vmar_for_access(
                    std::iter::once((anon_addr, Some(page_size))),
                    MappingAccess::ForReading,
                ),
                Ok(false)
            );

            // `ForWriting` must NOT be skipped when `!has_lazy_mappings`, because eager
            // writable private file mappings still require CoW promotion on first write.
            let file = new_memfd(
                &current_task,
                b"fast_path_priv".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .unwrap();
            file.ftruncate(&current_task, *PAGE_SIZE).unwrap();
            let priv_addr = file
                .mmap(
                    &current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::empty(),
                )
                .unwrap();
            assert!(!mm.has_lazy_mappings);
            assert!(
                mm.state.read().mappings.get(priv_addr).unwrap().1.is_unmodified_private_file()
            );
            assert_eq!(
                mm.ensure_ranges_mapped_in_user_vmar_for_access(
                    std::iter::once((priv_addr, Some(page_size))),
                    MappingAccess::ForWriting,
                ),
                Ok(true)
            );
            assert!(
                !mm.state.read().mappings.get(priv_addr).unwrap().1.is_unmodified_private_file()
            );

            // Forking populates `MappingMode::Lazy` entries and sets `has_lazy_mappings = true`,
            // so `ForReading` in the child materializes them into the child's user VMAR.
            let mut child_task = current_task.clone_task_for_test(0, None);
            let child_mm = Arc::clone(child_task.mm().unwrap());
            assert!(child_mm.has_lazy_mappings);
            assert_eq!(
                child_mm.state.read().mappings.get(anon_addr).unwrap().1.mapping_mode(),
                MappingMode::Lazy
            );
            assert_eq!(
                child_mm.ensure_ranges_mapped_in_user_vmar_for_access(
                    std::iter::once((anon_addr, Some(page_size))),
                    MappingAccess::ForReading,
                ),
                Ok(true)
            );
            assert_eq!(
                child_mm.state.read().mappings.get(anon_addr).unwrap().1.mapping_mode(),
                MappingMode::Eager
            );

            // Calling `exec` on the forked task replaces its address space with a fresh
            // `MemoryManager` where `has_lazy_mappings` is reset to `false`.
            let exe_node = child_task.lookup_path_from_root("/".into()).unwrap();
            let mut _old_mappings = None;
            let exec_mm = MemoryManager::exec(
                child_task.thread_group().root_vmar.unowned(),
                child_task.running_state().mm.upgrade(),
                exe_node,
                &mut _old_mappings,
            )
            .expect("exec child memory manager");
            assert!(!exec_mm.has_lazy_mappings);
            child_task.set_mm_for_test(exec_mm);

            // Forking an unmapped address space produces no lazy mappings and keeps
            // `has_lazy_mappings == false`.
            let empty_fork_task = child_task.clone_task_for_test(0, None);
            let empty_fork_mm = empty_fork_task.mm().unwrap();
            assert!(empty_fork_mm.state.read().mappings.is_empty());
            assert!(!empty_fork_mm.has_lazy_mappings);

            // Forking an address space whose only mapping is marked `MADV_DONTFORK` also leaves
            // the child with no inherited mappings and `has_lazy_mappings == false`.
            let dontfork_addr = map_memory(&child_task, UserAddress::default(), *PAGE_SIZE);
            child_task
                .mm()
                .unwrap()
                .madvise(&child_task, dontfork_addr, page_size, MADV_DONTFORK)
                .expect("madvise MADV_DONTFORK");
            let dontfork_child_task = child_task.clone_task_for_test(0, None);
            let dontfork_child_mm = dontfork_child_task.mm().unwrap();
            assert!(dontfork_child_mm.state.read().mappings.is_empty());
            assert!(!dontfork_child_mm.has_lazy_mappings);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_brk() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            // Look up the given addr in the mappings table.
            let get_range = |addr: UserAddress| {
                let state = mm.state.read();
                state
                    .mappings
                    .map
                    .get(addr)
                    .map(|(range, mapping)| (range.clone(), mapping.clone()))
            };

            // Initialize the program break.
            let base_addr = mm
                .set_brk(&current_task, UserAddress::default())
                .expect("failed to set initial program break");
            assert!(base_addr > UserAddress::default());

            // Page containing the program break address should not be mapped.
            assert_eq!(get_range(base_addr), None);

            // Growing it by a single byte results in that page becoming mapped.
            let addr0 =
                mm.set_brk(&current_task, (base_addr + 1u64).unwrap()).expect("failed to grow brk");
            assert!(addr0 > base_addr);
            let (range0, _) = get_range(base_addr).expect("base_addr should be mapped");
            assert_eq!(range0.start, base_addr);
            assert_eq!(range0.end, (base_addr + *PAGE_SIZE).unwrap());

            // Grow the program break by another byte, which won't be enough to cause additional pages to be mapped.
            let addr1 =
                mm.set_brk(&current_task, (base_addr + 2u64).unwrap()).expect("failed to grow brk");
            assert_eq!(addr1, (base_addr + 2u64).unwrap());
            let (range1, _) = get_range(base_addr).expect("base_addr should be mapped");
            assert_eq!(range1.start, range0.start);
            assert_eq!(range1.end, range0.end);

            // Grow the program break by a non-trival amount and observe the larger mapping.
            let addr2 = mm
                .set_brk(&current_task, (base_addr + 24893u64).unwrap())
                .expect("failed to grow brk");
            assert_eq!(addr2, (base_addr + 24893u64).unwrap());
            let (range2, _) = get_range(base_addr).expect("base_addr should be mapped");
            assert_eq!(range2.start, base_addr);
            assert_eq!(range2.end, addr2.round_up(*PAGE_SIZE).unwrap());

            // Shrink the program break and observe the smaller mapping.
            let addr3 = mm
                .set_brk(&current_task, (base_addr + 14832u64).unwrap())
                .expect("failed to shrink brk");
            assert_eq!(addr3, (base_addr + 14832u64).unwrap());
            let (range3, _) = get_range(base_addr).expect("base_addr should be mapped");
            assert_eq!(range3.start, base_addr);
            assert_eq!(range3.end, addr3.round_up(*PAGE_SIZE).unwrap());

            // Shrink the program break close to zero and observe the smaller mapping.
            let addr4 = mm
                .set_brk(&current_task, (base_addr + 3u64).unwrap())
                .expect("failed to drastically shrink brk");
            assert_eq!(addr4, (base_addr + 3u64).unwrap());
            let (range4, _) = get_range(base_addr).expect("base_addr should be mapped");
            assert_eq!(range4.start, base_addr);
            assert_eq!(range4.end, addr4.round_up(*PAGE_SIZE).unwrap());

            // Shrink the program break to zero and observe that the mapping is entirely gone.
            let addr5 = mm
                .set_brk(&current_task, base_addr)
                .expect("failed to drastically shrink brk to zero");
            assert_eq!(addr5, base_addr);
            assert_eq!(get_range(base_addr), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_initialize_brk_origin_bounds() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let initial_brk_origin = mm.state.read().brk_origin;

            // Executable end at or beyond the user address space limit must be rejected without
            // modifying `brk_origin`.
            assert_eq!(mm.initialize_brk_origin(mm.maximum_valid_user_address), error!(ENOMEM));
            assert_eq!(mm.state.read().brk_origin, initial_brk_origin);
            assert_eq!(
                mm.initialize_brk_origin(UserAddress::from(0xffffff00_0000_0000)),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.initialize_brk_origin(UserAddress::from(u64::MAX - 0x7ff)),
                error!(ENOMEM)
            );

            // An executable end inside user space with an ASLR offset that would reach or exceed
            // `maximum_valid_user_address` clamps the offset to the remaining page-aligned space.
            let last_user_page = (mm.maximum_valid_user_address - *PAGE_SIZE).unwrap();
            assert_eq!(
                mm.initialize_brk_origin_with_aslr(last_user_page, *PAGE_SIZE as usize),
                Ok(())
            );
            assert_eq!(mm.state.read().brk_origin, last_user_page);
            assert_eq!(mm.initialize_brk_origin_with_aslr(last_user_page, usize::MAX), Ok(()));
            assert_eq!(mm.state.read().brk_origin, last_user_page);

            let two_pages_below = (mm.maximum_valid_user_address - (*PAGE_SIZE * 2)).unwrap();
            assert_eq!(
                mm.initialize_brk_origin_with_aslr(two_pages_below, (*PAGE_SIZE * 5) as usize),
                Ok(())
            );
            assert_eq!(mm.state.read().brk_origin, last_user_page);
            assert_eq!(
                mm.initialize_brk_origin_with_aslr(two_pages_below, *PAGE_SIZE as usize),
                Ok(())
            );
            assert_eq!(mm.state.read().brk_origin, last_user_page);

            // `0` succeeds for ELFs with no `PT_LOAD` segments.
            assert_eq!(mm.initialize_brk_origin(UserAddress::NULL), Ok(()));
            assert!(mm.state.read().brk_origin < mm.maximum_valid_user_address);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_brk_top_page_overflow_does_not_panic() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            // Lower RLIMIT_DATA so `brk.base + rlimit_data` stays within `u64` in the top page
            // and reaches page-rounding logic in `set_brk`.
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::DATA, rlimit { rlim_cur: 0x400, rlim_max: 0x400 });

            // Unaligned `brk_origin` in the top page: `brk.current.round_up(*PAGE_SIZE)` fails.
            let top_page_unaligned = UserAddress::from(u64::MAX - 0x7ff);
            {
                let mut state = mm.state.write();
                state.brk = None;
                state.brk_origin = top_page_unaligned;
            }
            let requested = UserAddress::from(u64::MAX - 0x5ff);
            assert_eq!(mm.set_brk(&current_task, requested), Ok(top_page_unaligned));

            // Page-aligned `brk_origin` at the start of the top page: `brk.current.round_up`
            // succeeds while `addr.round_up(*PAGE_SIZE)` fails.
            let top_page_start = UserAddress::from(u64::MAX - (*PAGE_SIZE - 1));
            {
                let mut state = mm.state.write();
                state.brk = None;
                state.brk_origin = top_page_start;
            }
            let requested_in_top_page = UserAddress::from(top_page_start.ptr() as u64 + 0x100);
            assert_eq!(mm.set_brk(&current_task, requested_in_top_page), Ok(top_page_start));

            // Out-of-user-space `brk_origin` below the top page must not advance `brk.current`
            // even when `old_end == new_end`.
            let non_canonical = UserAddress::from(0xffffff00_0000_0001);
            {
                let mut state = mm.state.write();
                state.brk = None;
                state.brk_origin = non_canonical;
            }
            let requested_non_canonical = UserAddress::from(0xffffff00_0000_0100);
            assert_eq!(mm.set_brk(&current_task, requested_non_canonical), Ok(non_canonical));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_brk_user_address_upper_bound() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let last_user_page = (mm.maximum_valid_user_address - *PAGE_SIZE).unwrap();
            assert_eq!(mm.initialize_brk_origin_with_aslr(last_user_page, 0), Ok(()));
            mm.state.write().brk = None;

            // Ensure RLIMIT_DATA permits requests past `maximum_valid_user_address` so the
            // rejection below is enforced by the user-space upper bound.
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::DATA, rlimit { rlim_cur: *PAGE_SIZE * 4, rlim_max: *PAGE_SIZE * 4 });

            // Attempting to grow past `maximum_valid_user_address` from a valid origin is
            // rejected without advancing `brk.current`.
            let past_max = (mm.maximum_valid_user_address + 1u64).unwrap();
            assert_eq!(mm.set_brk(&current_task, past_max), Ok(last_user_page));
            assert_eq!(mm.set_brk(&current_task, UserAddress::NULL), Ok(last_user_page));

            // Growing up to `maximum_valid_user_address` succeeds and maps the final user page.
            assert_eq!(
                mm.set_brk(&current_task, mm.maximum_valid_user_address),
                Ok(mm.maximum_valid_user_address)
            );
            assert!(mm.state.read().mappings.get(last_user_page).is_some());

            // Growing further past `maximum_valid_user_address` is rejected without advancing
            // `brk.current`.
            assert_eq!(mm.set_brk(&current_task, past_max), Ok(mm.maximum_valid_user_address));
            assert_eq!(
                mm.set_brk(&current_task, UserAddress::NULL),
                Ok(mm.maximum_valid_user_address)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_exec() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap().clone();

            let has = |addr: UserAddress| -> bool {
                let state = mm.state.read();
                state.mappings.get(addr).is_some()
            };

            let brk_addr = mm
                .set_brk(&current_task, UserAddress::default())
                .expect("failed to set initial program break");
            assert!(brk_addr > UserAddress::default());

            // Allocate a single page of BRK space, so that the break base address is mapped.
            let _ = mm
                .set_brk(&current_task, (brk_addr + 1u64).unwrap())
                .expect("failed to grow program break");
            assert!(has(brk_addr));

            let mapped_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            assert!(mapped_addr > UserAddress::default());
            assert!(has(mapped_addr));

            let node = current_task.lookup_path_from_root("/".into()).unwrap();
            let mut _old_mappings = None;
            let new_mm = MemoryManager::exec(
                current_task.thread_group().root_vmar.unowned(),
                current_task.running_state().mm.upgrade(),
                node,
                &mut _old_mappings,
            )
            .expect("failed to exec memory manager");
            current_task.set_mm_for_test(new_mm);

            assert!(!has(brk_addr));
            assert!(!has(mapped_addr));

            // Check that the old addresses are actually available for mapping.
            let brk_addr2 = map_memory(&current_task, brk_addr, *PAGE_SIZE);
            assert_eq!(brk_addr, brk_addr2);
            let mapped_addr2 = map_memory(&current_task, mapped_addr, *PAGE_SIZE);
            assert_eq!(mapped_addr, mapped_addr2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mappings_at() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let context = &mm.mapping_context;

            // Create four one-page mappings with a hole between the third one and the fourth one.
            let page_size = *PAGE_SIZE as usize;
            let addr_a = (mm.base_addr + 10 * page_size).unwrap();
            let addr_b = (mm.base_addr + 11 * page_size).unwrap();
            let addr_c = (mm.base_addr + 12 * page_size).unwrap();
            let addr_d = (mm.base_addr + 14 * page_size).unwrap();
            assert_eq!(map_memory(&current_task, addr_a, *PAGE_SIZE), addr_a);
            assert_eq!(map_memory(&current_task, addr_b, *PAGE_SIZE), addr_b);
            assert_eq!(map_memory(&current_task, addr_c, *PAGE_SIZE), addr_c);
            assert_eq!(map_memory(&current_task, addr_d, *PAGE_SIZE), addr_d);

            {
                let mm_state = mm.state.read();
                // Verify that requesting an unmapped address returns an empty iterator.
                assert_equal(
                    mm_state
                        .get_contiguous_mappings_at((addr_a - 100u64).unwrap(), 50, &context)
                        .unwrap(),
                    vec![],
                );
                assert_equal(
                    mm_state
                        .get_contiguous_mappings_at((addr_a - 100u64).unwrap(), 200, &context)
                        .unwrap(),
                    vec![],
                );

                // Verify that requesting zero bytes returns an empty iterator.
                assert_equal(
                    mm_state.get_contiguous_mappings_at(addr_a, 0, &context).unwrap(),
                    vec![],
                );

                // Verify errors.
                assert_eq!(
                    mm_state
                        .get_contiguous_mappings_at(UserAddress::from(100), usize::MAX, &context)
                        .err()
                        .unwrap(),
                    errno!(EFAULT)
                );
                assert_eq!(
                    mm_state
                        .get_contiguous_mappings_at(
                            (context.max_address() + 1u64).unwrap(),
                            0,
                            &context
                        )
                        .err()
                        .unwrap(),
                    errno!(EFAULT)
                );
            }

            assert_eq!(mm.get_mapping_count(), 2);
            let mm_state = mm.state.read();
            let (map_a, map_b) = {
                let mut it = mm_state.mappings.iter();
                (it.next().unwrap().1, it.next().unwrap().1)
            };

            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_a, page_size, &context).unwrap(),
                vec![(map_a, page_size)],
            );

            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_a, page_size / 2, &context).unwrap(),
                vec![(map_a, page_size / 2)],
            );

            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_a, page_size * 3, &context).unwrap(),
                vec![(map_a, page_size * 3)],
            );

            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_b, page_size, &context).unwrap(),
                vec![(map_a, page_size)],
            );

            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_d, page_size, &context).unwrap(),
                vec![(map_b, page_size)],
            );

            // Verify that results stop if there is a hole.
            assert_equal(
                mm_state
                    .get_contiguous_mappings_at(
                        (addr_a + page_size / 2).unwrap(),
                        page_size * 10,
                        &context,
                    )
                    .unwrap(),
                vec![(map_a, page_size * 2 + page_size / 2)],
            );

            // Verify that results stop at the last mapped page.
            assert_equal(
                mm_state.get_contiguous_mappings_at(addr_d, page_size * 10, &context).unwrap(),
                vec![(map_b, page_size)],
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_write_crossing_mappings() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();

            // Map two contiguous pages at fixed addresses, but backed by distinct mappings.
            let page_size = *PAGE_SIZE;
            let addr = (mm.base_addr + 10 * page_size).unwrap();
            assert_eq!(map_memory(&current_task, addr, page_size), addr);
            assert_eq!(
                map_memory(&current_task, (addr + page_size).unwrap(), page_size),
                (addr + page_size).unwrap()
            );
            // Mappings get merged since they are baked by the same memory object
            assert_eq!(mm.get_mapping_count(), 1);

            // Write a pattern crossing our two mappings.
            let test_addr = (addr + page_size / 2).unwrap();
            let data: Vec<u8> = (0..page_size).map(|i| (i % 256) as u8).collect();
            ma.write_memory(test_addr, &data).expect("failed to write test data");

            // Read it back.
            let data_readback =
                ma.read_memory_to_vec(test_addr, data.len()).expect("failed to read test data");
            assert_eq!(&data, &data_readback);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_write_errors() {
        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();

            let page_size = *PAGE_SIZE;
            let addr = map_memory(&current_task, UserAddress::default(), page_size);
            let buf = vec![0u8; page_size as usize];

            // Verify that accessing data that is only partially mapped is an error.
            let partial_addr_before = (addr - page_size / 2).unwrap();
            assert_eq!(ma.write_memory(partial_addr_before, &buf), error!(EFAULT));
            assert_eq!(ma.read_memory_to_vec(partial_addr_before, buf.len()), error!(EFAULT));
            let partial_addr_after = (addr + page_size / 2).unwrap();
            assert_eq!(ma.write_memory(partial_addr_after, &buf), error!(EFAULT));
            assert_eq!(ma.read_memory_to_vec(partial_addr_after, buf.len()), error!(EFAULT));

            // Verify that accessing unmapped memory is an error.
            let unmapped_addr = (addr - 10 * page_size).unwrap();
            assert_eq!(ma.write_memory(unmapped_addr, &buf), error!(EFAULT));
            assert_eq!(ma.read_memory_to_vec(unmapped_addr, buf.len()), error!(EFAULT));

            // However, accessing zero bytes in unmapped memory is not an error.
            ma.write_memory(unmapped_addr, &[]).expect("failed to write no data");
            ma.read_memory_to_vec(unmapped_addr, 0).expect("failed to read no data");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_c_string_to_vec_large() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();

            let page_size = *PAGE_SIZE;
            let max_size = 4 * page_size as usize;
            let addr = (mm.base_addr + 10 * page_size).unwrap();

            assert_eq!(map_memory(&current_task, addr, max_size as u64), addr);

            let mut random_data = vec![0; max_size];
            starnix_crypto::cprng_draw(&mut random_data);
            // Remove all NUL bytes.
            for i in 0..random_data.len() {
                if random_data[i] == 0 {
                    random_data[i] = 1;
                }
            }
            random_data[max_size - 1] = 0;

            ma.write_memory(addr, &random_data).expect("failed to write test string");
            // We should read the same value minus the last byte (NUL char).
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(addr), max_size).unwrap(),
                random_data[..max_size - 1]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_c_string_to_vec() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();

            let page_size = *PAGE_SIZE;
            let max_size = 2 * page_size as usize;
            let addr = (mm.base_addr + 10 * page_size).unwrap();

            // Map a page at a fixed address, fill it with non-NUL bytes, and write an unterminated
            // string at the end of it.
            assert_eq!(map_memory(&current_task, addr, page_size), addr);
            ma.write_memory(addr, &vec![b'a'; page_size as usize])
                .expect("failed to fill test page");
            let test_str = b"foo!";
            let test_addr =
                addr.checked_add(page_size as usize).unwrap().checked_sub(test_str.len()).unwrap();
            ma.write_memory(test_addr, test_str).expect("failed to write test string");

            // Expect EFAULT if the string runs into an unmapped page before `max_size`.
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(test_addr), max_size),
                error!(EFAULT)
            );
            // Expect ENAMETOOLONG if `max_size` is reached right at the unmapped page boundary.
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(test_addr), test_str.len()),
                error!(ENAMETOOLONG)
            );
            // Expect EFAULT if a multi-chunk read fills the first page and faults on the next.
            assert_eq!(ma.read_c_string_to_vec(UserCString::new(addr), max_size), error!(EFAULT));

            // Expect success if the string is terminated.
            ma.write_memory((addr + (page_size - 1)).unwrap(), b"\0").expect("failed to write nul");
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(test_addr), max_size).unwrap(),
                "foo"
            );

            // Expect success if the string spans over two mappings.
            assert_eq!(
                map_memory(&current_task, (addr + page_size).unwrap(), page_size),
                (addr + page_size).unwrap()
            );
            // TODO: Adjacent private anonymous mappings are collapsed. To test this case this test needs to
            // provide a backing for the second mapping.
            // assert_eq!(mm.get_mapping_count(), 2);
            ma.write_memory((addr + (page_size - 1)).unwrap(), b"bar\0")
                .expect("failed to write extra chars");
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(test_addr), max_size).unwrap(),
                "foobar",
            );

            // Expect error if the string exceeds max limit
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(test_addr), 2),
                error!(ENAMETOOLONG)
            );

            // Expect error if the address is invalid.
            assert_eq!(ma.read_c_string_to_vec(UserCString::default(), max_size), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn can_read_argv_like_regions() {
        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();

            // Map a page.
            let page_size = *PAGE_SIZE;
            let addr = map_memory_anywhere(&current_task, page_size);
            assert!(!addr.is_null());

            // Write an unterminated string.
            let mut payload = "first".as_bytes().to_vec();
            let mut expected_parses = vec![];
            ma.write_memory(addr, &payload).unwrap();

            // Expect success if the string is terminated.
            expected_parses.push(payload.clone());
            payload.push(0);
            ma.write_memory(addr, &payload).unwrap();
            assert_eq!(
                ma.read_nul_delimited_c_string_list(addr, payload.len()).unwrap(),
                expected_parses,
            );

            // Make sure we can parse multiple strings from the same region.
            let second = b"second";
            payload.extend(second);
            payload.push(0);
            expected_parses.push(second.to_vec());

            let third = b"third";
            payload.extend(third);
            payload.push(0);
            expected_parses.push(third.to_vec());

            ma.write_memory(addr, &payload).unwrap();
            assert_eq!(
                ma.read_nul_delimited_c_string_list(addr, payload.len()).unwrap(),
                expected_parses,
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn truncate_argv_like_regions() {
        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();

            // Map a page.
            let page_size = *PAGE_SIZE;
            let addr = map_memory_anywhere(&current_task, page_size);
            assert!(!addr.is_null());

            let payload = b"first\0second\0third\0";
            ma.write_memory(addr, payload).unwrap();
            assert_eq!(
                ma.read_nul_delimited_c_string_list(addr, payload.len() - 3).unwrap(),
                vec![b"first".to_vec(), b"second".to_vec(), b"thi".to_vec()],
                "Skipping last three bytes of payload should skip last two bytes of 3rd string"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_c_string() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();

            let page_size = *PAGE_SIZE;
            let buf_cap = 2 * page_size as usize;
            let mut buf = Vec::with_capacity(buf_cap);
            // We can't just use `spare_capacity_mut` because `Vec::with_capacity`
            // returns a `Vec` with _at least_ the requested capacity.
            let buf = &mut buf.spare_capacity_mut()[..buf_cap];
            let addr = (mm.base_addr + 10 * page_size).unwrap();

            // Map a page at a fixed address and write an unterminated string at the end of it..
            assert_eq!(map_memory(&current_task, addr, page_size), addr);
            let test_str = b"foo!";
            let test_addr = (addr + (page_size - test_str.len() as u64)).unwrap();
            ma.write_memory(test_addr, test_str).expect("failed to write test string");

            // Expect EFAULT if the string runs into an unmapped page before `buf.len()`.
            assert_eq!(ma.read_c_string(UserCString::new(test_addr), buf), error!(EFAULT));
            // Expect ENAMETOOLONG if `buffer` fills right up to the unmapped page boundary.
            assert_eq!(
                ma.read_c_string(UserCString::new(test_addr), &mut [MaybeUninit::uninit(); 4]),
                error!(ENAMETOOLONG)
            );

            // Expect success if the string is terminated.
            ma.write_memory((addr + (page_size - 1)).unwrap(), b"\0").expect("failed to write nul");
            assert_eq!(ma.read_c_string(UserCString::new(test_addr), buf).unwrap(), "foo");

            // Expect success if the string spans over two mappings.
            assert_eq!(
                map_memory(&current_task, (addr + page_size).unwrap(), page_size),
                (addr + page_size).unwrap()
            );
            // TODO: To be multiple mappings we need to provide a file backing for the next page or the
            // mappings will be collapsed.
            //assert_eq!(mm.get_mapping_count(), 2);
            ma.write_memory((addr + (page_size - 1)).unwrap(), b"bar\0")
                .expect("failed to write extra chars");
            assert_eq!(ma.read_c_string(UserCString::new(test_addr), buf).unwrap(), "foobar");

            // Expect error if the string does not fit in the provided buffer.
            assert_eq!(
                ma.read_c_string(UserCString::new(test_addr), &mut [MaybeUninit::uninit(); 2]),
                error!(ENAMETOOLONG)
            );

            // Expect error if the address is invalid.
            assert_eq!(ma.read_c_string(UserCString::default(), buf), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_c_string_to_vec_clamps_to_unaligned_max_size() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();
            let page_size = *PAGE_SIZE as usize;
            let max_size = page_size + 4;

            let base = (mm.base_addr + 30 * *PAGE_SIZE).unwrap();
            assert_eq!(map_memory(&current_task, base, 2 * *PAGE_SIZE), base);
            let growsdown_page = (base + 3 * page_size).unwrap();
            assert_eq!(
                map_memory_with_flags(
                    &current_task,
                    growsdown_page,
                    *PAGE_SIZE,
                    MAP_ANONYMOUS | MAP_PRIVATE | MAP_GROWSDOWN | MAP_FIXED,
                ),
                growsdown_page
            );

            // 1. A NUL byte at offset `max_size` requires `max_size + 1` bytes including the
            //    terminator and must return ENAMETOOLONG, whereas a NUL at `max_size - 1` succeeds.
            let mut data = vec![b'x'; max_size + 1];
            data[max_size] = 0;
            ma.write_memory(base, &data).unwrap();
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(base), max_size),
                error!(ENAMETOOLONG)
            );
            ma.write_memory((base + (max_size - 1)).unwrap(), b"\0").unwrap();
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(base), max_size).unwrap(),
                data[..max_size - 1]
            );

            // 2. When `start + max_size` ends right before an unmapped `MAP_GROWSDOWN` gap page,
            //    `read_c_string_to_vec` must not read past `max_size` or extend the stack mapping.
            ma.write_memory(base, &vec![b'y'; 2 * page_size]).unwrap();
            let start = (base + (page_size - 4)).unwrap();
            let gap_page = (base + 2 * page_size).unwrap();
            assert_eq!(
                ma.read_c_string_to_vec(UserCString::new(start), max_size),
                error!(ENAMETOOLONG)
            );
            assert!(mm.state.read().mappings.get(gap_page).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_find_next_unused_range() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let mmap_top = mm.state.read().find_next_unused_range(0).unwrap().ptr();
            let page_size = *PAGE_SIZE as usize;
            assert!(mmap_top <= RESTRICTED_ASPACE_HIGHEST_ADDRESS);

            // No mappings - top address minus requested size is available
            assert_eq!(
                mm.state.read().find_next_unused_range(page_size).unwrap(),
                UserAddress::from_ptr(mmap_top - page_size)
            );

            // Fill it.
            let addr = UserAddress::from_ptr(mmap_top - page_size);
            assert_eq!(map_memory(&current_task, addr, *PAGE_SIZE), addr);

            // The next available range is right before the new mapping.
            assert_eq!(
                mm.state.read().find_next_unused_range(page_size).unwrap(),
                UserAddress::from_ptr(addr.ptr() - page_size)
            );

            // Allocate an extra page before a one-page gap.
            let addr2 = UserAddress::from_ptr(addr.ptr() - 2 * page_size);
            assert_eq!(map_memory(&current_task, addr2, *PAGE_SIZE), addr2);

            // Searching for one-page range still gives the same result
            assert_eq!(
                mm.state.read().find_next_unused_range(page_size).unwrap(),
                UserAddress::from_ptr(addr.ptr() - page_size)
            );

            // Searching for a bigger range results in the area before the second mapping
            assert_eq!(
                mm.state.read().find_next_unused_range(2 * page_size).unwrap(),
                UserAddress::from_ptr(addr2.ptr() - 2 * page_size)
            );

            // Searching for more memory than available should fail.
            assert_eq!(mm.state.read().find_next_unused_range(mmap_top), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_find_next_unused_range_respects_restricted_aspace_base() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let base = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE);
            let mmap_top = mm.state.read().mmap_top;
            let total_available = mmap_top - base;

            // With no mappings, an allocation filling `[RESTRICTED_ASPACE_BASE, mmap_top)` fits at
            // `RESTRICTED_ASPACE_BASE`, while anything larger fails rather than dropping below it.
            assert_eq!(mm.state.read().find_next_unused_range(total_available), Some(base));
            assert_eq!(mm.state.read().find_next_unused_range(total_available + page_size), None);

            // Fill `[RESTRICTED_ASPACE_BASE, mmap_top)` so the lowest mapping starts at
            // `RESTRICTED_ASPACE_BASE` and no gaps exist.
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::Fixed(base),
                    total_available,
                    ProtectionFlags::empty(),
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                ),
                Ok(base),
            );
            assert_eq!(mm.state.read().find_next_unused_range(RESTRICTED_ASPACE_BASE), None);
            assert_eq!(mm.state.read().find_next_unused_range(page_size), None);
            assert_eq!(mm.state.read().find_next_unused_range(RESTRICTED_ASPACE_BASE / 2), None);

            // Opening a single page at `RESTRICTED_ASPACE_BASE` fits exactly one page.
            mm.unmap(base, page_size).expect("unmap lowest page");
            assert_eq!(mm.state.read().find_next_unused_range(page_size), Some(base));
            assert_eq!(mm.state.read().find_next_unused_range(2 * page_size), None);
            assert_eq!(mm.state.read().find_next_unused_range(RESTRICTED_ASPACE_BASE), None);

            // Clear `[RESTRICTED_ASPACE_BASE, mmap_top)` and test GROWSDOWN guard-page exhaustion.
            mm.unmap((base + page_size).unwrap(), total_available - page_size)
                .expect("unmap remainder");

            let check_growsdown_boundary =
                |growsdown_addr: UserAddress,
                 expected_one_page: Option<UserAddress>,
                 larger_len: usize| {
                    assert_eq!(
                        mm.map_anonymous(
                            DesiredAddress::Fixed(growsdown_addr),
                            page_size,
                            ProtectionFlags::READ | ProtectionFlags::WRITE,
                            MappingOptions::ANONYMOUS | MappingOptions::GROWSDOWN,
                            MappingName::None,
                        ),
                        Ok(growsdown_addr),
                    );
                    let filler_start = (growsdown_addr + page_size).unwrap();
                    assert_eq!(
                        mm.map_anonymous(
                            DesiredAddress::Fixed(filler_start),
                            mmap_top - filler_start,
                            ProtectionFlags::empty(),
                            MappingOptions::ANONYMOUS,
                            MappingName::None,
                        ),
                        Ok(filler_start),
                    );
                    assert_eq!(
                        mm.state.read().find_next_unused_range(page_size),
                        expected_one_page
                    );
                    assert_eq!(mm.state.read().find_next_unused_range(larger_len), None);
                    mm.unmap(growsdown_addr, mmap_top - growsdown_addr)
                        .expect("unmap growsdown and filler");
                };

            let guard_size = GUARD_PAGE_COUNT_FOR_GROWSDOWN_MAPPINGS * page_size;

            // A GROWSDOWN mapping within `GUARD_PAGE_COUNT_FOR_GROWSDOWN_MAPPINGS` pages of
            // `RESTRICTED_ASPACE_BASE` inflates its guard region below `RESTRICTED_ASPACE_BASE`,
            // consuming all space below it.
            let near_base_growsdown = (base + 10 * page_size).unwrap();
            check_growsdown_boundary(near_base_growsdown, None, RESTRICTED_ASPACE_BASE);

            // Placing the GROWSDOWN mapping exactly `GUARD_PAGE_COUNT_FOR_GROWSDOWN_MAPPINGS`
            // pages above `RESTRICTED_ASPACE_BASE` leaves zero usable pages below its guard region;
            // shifting it up by one page leaves exactly one page at `RESTRICTED_ASPACE_BASE`.
            let exact_guard_growsdown = (base + guard_size).unwrap();
            check_growsdown_boundary(exact_guard_growsdown, None, RESTRICTED_ASPACE_BASE);

            let one_page_above_guard_growsdown = (base + (guard_size + page_size)).unwrap();
            check_growsdown_boundary(one_page_above_guard_growsdown, Some(base), 2 * page_size);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_protection_range_at_null_terminates() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let page_one = (UserAddress::NULL + page_size).unwrap();
            let page_two = (UserAddress::NULL + 2 * page_size).unwrap();
            let growsdown_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::ANONYMOUS | MappingOptions::GROWSDOWN,
            );
            let low_mapping = Mapping::new_private_anonymous(
                growsdown_flags,
                MappingName::None,
                MappingMode::Eager,
            );
            let high_mapping = Mapping::new_private_anonymous(
                growsdown_flags,
                MappingName::Stack,
                MappingMode::Eager,
            );

            let mut state = mm.state.write();
            let _ = state.mappings.insert(UserAddress::NULL..page_one, low_mapping);
            assert_eq!(
                state.protection_range(
                    UserAddress::NULL,
                    page_one,
                    ProtectionFlags::READ | ProtectionFlags::GROWSDOWN,
                ),
                Ok(UserAddress::NULL..page_one),
            );

            // Insert a distinct adjacent GROWSDOWN mapping above page 0 so `protection_range`
            // walks down to `UserAddress::NULL` and stops without looping.
            let _ = state.mappings.insert(page_one..page_two, high_mapping);
            assert_eq!(state.mappings.get(page_one).unwrap().0, &(page_one..page_two));
            assert_eq!(
                state.protection_range(
                    page_one,
                    page_two,
                    ProtectionFlags::READ | ProtectionFlags::GROWSDOWN,
                ),
                Ok(UserAddress::NULL..page_two),
            );

            let _ = state.mappings.remove(UserAddress::NULL..page_two);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remap_move_forked_lazy_growsdown_exhausted_aspace_returns_enomem() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let base = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE);
            let mmap_top = mm.state.read().mmap_top;
            let growsdown_len = RESTRICTED_ASPACE_BASE / 2;
            let target_len = RESTRICTED_ASPACE_BASE;
            assert_eq!(growsdown_len * 2, target_len);

            // Place a MAP_GROWSDOWN mapping at `RESTRICTED_ASPACE_BASE` and fill the rest of
            // `[RESTRICTED_ASPACE_BASE, mmap_top)` immediately above it so in-place growth is
            // blocked and no gap fits the remapped size.
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::Fixed(base),
                    growsdown_len,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS | MappingOptions::GROWSDOWN,
                    MappingName::None,
                ),
                Ok(base),
            );
            current_task.write_memory(base, b"growsdown").expect("write growsdown page");

            let blocker_start = (base + growsdown_len).unwrap();
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::Fixed(blocker_start),
                    mmap_top - blocker_start,
                    ProtectionFlags::empty(),
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                ),
                Ok(blocker_start),
            );

            // Fork so the child inherits the MAP_GROWSDOWN mapping as `MappingMode::Lazy`.
            let child = current_task.clone_task_for_test(0, None);
            let child_mm = child.mm().unwrap();
            {
                let state = child_mm.state.read();
                let (_, mapping) = state.mappings.get(base).expect("forked growsdown mapping");
                assert_eq!(mapping.mapping_mode(), MappingMode::Lazy);
                assert!(mapping.flags().contains(MappingFlags::GROWSDOWN));
            }

            // Growing to `RESTRICTED_ASPACE_BASE` or `growsdown_len + page_size` must fail with
            // `ENOMEM` instead of placing a lazy mapping at `UserAddress::NULL` or below
            // `RESTRICTED_ASPACE_BASE`.
            assert_eq!(
                child_mm.remap(
                    &child,
                    base,
                    growsdown_len,
                    target_len,
                    MremapFlags::MAYMOVE,
                    UserAddress::NULL,
                ),
                error!(ENOMEM),
            );
            assert_eq!(
                child_mm.remap(
                    &child,
                    base,
                    growsdown_len,
                    growsdown_len + page_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::NULL,
                ),
                error!(ENOMEM),
            );

            {
                let state = child_mm.state.read();
                assert!(state.mappings.range(UserAddress::NULL..base).next().is_none());
                let (range, mapping) =
                    state.mappings.get(base).expect("original growsdown mapping preserved");
                assert_eq!(range, &(base..blocker_start));
                assert_eq!(mapping.mapping_mode(), MappingMode::Lazy);
                assert!(mapping.flags().contains(MappingFlags::GROWSDOWN));
            }

            assert_eq!(
                child_mm.protect(
                    &child,
                    UserAddress::NULL,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::GROWSDOWN,
                ),
                error!(EINVAL),
            );
            assert_eq!(child.read_memory_to_array::<9>(base).unwrap(), *b"growsdown");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_count_placements() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            // ten-page range
            let page_size = *PAGE_SIZE as usize;
            let subrange_ten = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)
                ..UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 10 * page_size);

            assert_eq!(
                mm.state.read().count_possible_placements(11 * page_size, &subrange_ten),
                Some(0)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(10 * page_size, &subrange_ten),
                Some(1)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(9 * page_size, &subrange_ten),
                Some(2)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(page_size, &subrange_ten),
                Some(10)
            );

            // map 6th page
            let addr = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 5 * page_size);
            assert_eq!(map_memory(&current_task, addr, *PAGE_SIZE), addr);

            assert_eq!(
                mm.state.read().count_possible_placements(10 * page_size, &subrange_ten),
                Some(0)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(5 * page_size, &subrange_ten),
                Some(1)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(4 * page_size, &subrange_ten),
                Some(3)
            );
            assert_eq!(
                mm.state.read().count_possible_placements(page_size, &subrange_ten),
                Some(9)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pick_placement() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let page_size = *PAGE_SIZE as usize;
            let subrange_ten = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)
                ..UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 10 * page_size);

            let addr = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 5 * page_size);
            assert_eq!(map_memory(&current_task, addr, *PAGE_SIZE), addr);
            assert_eq!(
                mm.state.read().count_possible_placements(4 * page_size, &subrange_ten),
                Some(3)
            );

            assert_eq!(
                mm.state.read().pick_placement(4 * page_size, 0, &subrange_ten),
                Some(UserAddress::from_ptr(RESTRICTED_ASPACE_BASE))
            );
            assert_eq!(
                mm.state.read().pick_placement(4 * page_size, 1, &subrange_ten),
                Some(UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + page_size))
            );
            assert_eq!(
                mm.state.read().pick_placement(4 * page_size, 2, &subrange_ten),
                Some(UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 6 * page_size))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_find_random_unused_range() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            // ten-page range
            let page_size = *PAGE_SIZE as usize;
            let subrange_ten = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)
                ..UserAddress::from_ptr(RESTRICTED_ASPACE_BASE + 10 * page_size);

            for _ in 0..10 {
                let addr = mm.state.read().find_random_unused_range(page_size, &subrange_ten);
                assert!(addr.is_some());
                assert_eq!(map_memory(&current_task, addr.unwrap(), *PAGE_SIZE), addr.unwrap());
            }
            assert_eq!(mm.state.read().find_random_unused_range(page_size, &subrange_ten), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grows_down_near_aspace_base() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let page_count = 10;

            let page_size = *PAGE_SIZE as usize;
            let addr =
                (UserAddress::from_ptr(RESTRICTED_ASPACE_BASE) + page_count * page_size).unwrap();
            assert_eq!(
                map_memory_with_flags(
                    &current_task,
                    addr,
                    page_size as u64,
                    MAP_ANONYMOUS | MAP_PRIVATE | MAP_GROWSDOWN
                ),
                addr
            );

            let subrange_ten = UserAddress::from_ptr(RESTRICTED_ASPACE_BASE)..addr;
            assert_eq!(mm.state.read().find_random_unused_range(page_size, &subrange_ten), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmap_returned_mappings() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE * 2);

            let mut released_mappings = ReleasedMappings::default();
            let mut mm_state = mm.state.write();
            let unmap_result =
                mm_state.unmap(&mm, addr, *PAGE_SIZE as usize, &mut released_mappings);
            assert!(unmap_result.is_ok());
            assert_eq!(released_mappings.len(), 1);
            released_mappings.finalize(mm_state);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmap_returns_multiple_mappings() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = mm.state.read().find_next_unused_range(3 * *PAGE_SIZE as usize).unwrap();
            let addr = map_memory(&current_task, addr, *PAGE_SIZE);
            let _ = map_memory(&current_task, (addr + 2 * *PAGE_SIZE).unwrap(), *PAGE_SIZE);

            let mut released_mappings = ReleasedMappings::default();
            let mut mm_state = mm.state.write();
            let unmap_result =
                mm_state.unmap(&mm, addr, (*PAGE_SIZE * 3) as usize, &mut released_mappings);
            assert!(unmap_result.is_ok());
            assert_eq!(released_mappings.len(), 2);
            released_mappings.finalize(mm_state);
        })
        .await;
    }

    /// Maps two pages in separate mappings next to each other, then unmaps the first page.
    /// The second page should not be modified.
    #[::fuchsia::test]
    async fn test_map_two_unmap_one() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            // reserve memory for both pages
            let addr_reserve = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE * 2);
            let addr1 = do_mmap(
                &current_task,
                addr_reserve,
                *PAGE_SIZE as usize,
                PROT_READ, // Map read-only to avoid merging of the two mappings
                MAP_ANONYMOUS | MAP_SHARED | MAP_FIXED,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("failed to mmap");
            let addr2 = map_memory_with_flags(
                &current_task,
                (addr_reserve + *PAGE_SIZE).unwrap(),
                *PAGE_SIZE,
                MAP_ANONYMOUS | MAP_SHARED | MAP_FIXED,
            );
            let state = mm.state.read();
            let (range1, _) = state.mappings.get(addr1).expect("mapping");
            assert_eq!(range1.start, addr1);
            assert_eq!(range1.end, (addr1 + *PAGE_SIZE).unwrap());
            let (range2, mapping2) = state.mappings.get(addr2).expect("mapping");
            assert_eq!(range2.start, addr2);
            assert_eq!(range2.end, (addr2 + *PAGE_SIZE).unwrap());
            let original_memory2 = {
                match state.get_mapping_backing(mapping2) {
                    MappingBacking::Memory(backing) => {
                        assert_eq!(backing.memory().get_size(), *PAGE_SIZE);
                        backing.memory().clone()
                    }
                    MappingBacking::PrivateAnonymous => {
                        panic!("Unexpected private anonymous mapping")
                    }
                }
            };
            std::mem::drop(state);

            assert_eq!(mm.unmap(addr1, *PAGE_SIZE as usize), Ok(()));

            let state = mm.state.read();

            // The first page should be unmapped.
            assert!(state.mappings.get(addr1).is_none());

            // The second page should remain unchanged.
            let (range2, mapping2) = state.mappings.get(addr2).expect("second page");
            assert_eq!(range2.start, addr2);
            assert_eq!(range2.end, (addr2 + *PAGE_SIZE).unwrap());
            match state.get_mapping_backing(mapping2) {
                MappingBacking::Memory(backing) => {
                    assert_eq!(backing.memory().get_size(), *PAGE_SIZE);
                    assert_eq!(original_memory2.get_koid(), backing.memory().get_koid());
                }
                MappingBacking::PrivateAnonymous => panic!("Unexpected private anonymous mapping"),
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_write_objects() {
        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();
            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let items_ref = UserRef::<i32>::new(addr);

            let items_written = vec![0, 2, 3, 7, 1];
            ma.write_objects(items_ref, &items_written).expect("Failed to write object array.");

            let items_read = ma
                .read_objects_to_vec(items_ref, items_written.len())
                .expect("Failed to read object array.");

            assert_eq!(items_written, items_read);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_write_objects_null() {
        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();
            let items_ref = UserRef::<i32>::new(UserAddress::default());

            let items_written = vec![];
            ma.write_objects(items_ref, &items_written)
                .expect("Failed to write empty object array.");

            let items_read = ma
                .read_objects_to_vec(items_ref, items_written.len())
                .expect("Failed to read empty object array.");

            assert_eq!(items_written, items_read);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_object_partial() {
        #[derive(Debug, Default, Copy, Clone, KnownLayout, FromBytes, Immutable, PartialEq)]
        struct Items {
            val: [i32; 4],
        }

        spawn_kernel_and_run(async |current_task| {
            let ma = current_task.deref();
            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let items_array_ref = UserRef::<i32>::new(addr);

            // Populate some values.
            let items_written = vec![75, 23, 51, 98];
            ma.write_objects(items_array_ref, &items_written)
                .expect("Failed to write object array.");

            // Full read of all 4 values.
            let items_ref = UserRef::<Items>::new(addr);
            let items_read = ma
                .read_object_partial(items_ref, std::mem::size_of::<Items>())
                .expect("Failed to read object");
            assert_eq!(items_written, items_read.val);

            // Partial read of the first two.
            let items_read = ma.read_object_partial(items_ref, 8).expect("Failed to read object");
            assert_eq!(vec![75, 23, 0, 0], items_read.val);

            // The API currently allows reading 0 bytes (this could be re-evaluated) so test that does
            // the right thing.
            let items_read = ma.read_object_partial(items_ref, 0).expect("Failed to read object");
            assert_eq!(vec![0, 0, 0, 0], items_read.val);

            // Size bigger than the object.
            assert_eq!(
                ma.read_object_partial(items_ref, std::mem::size_of::<Items>() + 8),
                error!(EINVAL)
            );

            // Bad pointer.
            assert_eq!(
                ma.read_object_partial(UserRef::<Items>::new(UserAddress::from(1)), 16),
                error!(EFAULT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_partial_read() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();
            let task_ma: &Task = &current_task.task;

            let addr = mm.state.read().find_next_unused_range(2 * *PAGE_SIZE as usize).unwrap();
            let addr = map_memory(&current_task, addr, *PAGE_SIZE);
            let second_map = map_memory(&current_task, (addr + *PAGE_SIZE).unwrap(), *PAGE_SIZE);

            let bytes = vec![0xf; (*PAGE_SIZE * 2) as usize];
            assert!(ma.write_memory(addr, &bytes).is_ok());
            let mut state = mm.state.write();
            let mut released_mappings = ReleasedMappings::default();
            state
                .protect(
                    ma,
                    second_map,
                    (second_map + *PAGE_SIZE).unwrap(),
                    ProtectionFlags::empty(),
                    PersonalityFlags::empty(),
                    &ExecutableMemoryProbes::default(),
                    &mut released_mappings,
                )
                .unwrap();
            released_mappings.finalize(state);
            assert_eq!(
                ma.read_memory_partial_to_vec(addr, bytes.len()).unwrap().len(),
                *PAGE_SIZE as usize,
            );
            assert_eq!(
                task_ma.read_memory_partial_to_vec(addr, bytes.len()).unwrap().len(),
                *PAGE_SIZE as usize,
            );
            assert_eq!(ma.read_memory_partial_to_vec(second_map, bytes.len()), error!(EFAULT));
            assert_eq!(task_ma.read_memory_partial_to_vec(second_map, bytes.len()), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_partial_write() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let ma = current_task.deref();
            let task_ma: &Task = &current_task.task;

            let addr = mm.state.read().find_next_unused_range(2 * *PAGE_SIZE as usize).unwrap();
            let addr = map_memory(&current_task, addr, *PAGE_SIZE);
            let second_map = map_memory(&current_task, (addr + *PAGE_SIZE).unwrap(), *PAGE_SIZE);

            let mut state = mm.state.write();
            let mut released_mappings = ReleasedMappings::default();
            state
                .protect(
                    ma,
                    second_map,
                    (second_map + *PAGE_SIZE).unwrap(),
                    ProtectionFlags::empty(),
                    PersonalityFlags::empty(),
                    &ExecutableMemoryProbes::default(),
                    &mut released_mappings,
                )
                .unwrap();
            released_mappings.finalize(state);

            let bytes = vec![0xab; (*PAGE_SIZE * 2) as usize];
            assert_eq!(ma.write_memory_partial(addr, &bytes), Ok(*PAGE_SIZE as usize));
            assert_eq!(
                ma.read_memory_to_vec(addr, *PAGE_SIZE as usize).unwrap(),
                &bytes[..*PAGE_SIZE as usize]
            );

            let bytes2 = vec![0xcd; (*PAGE_SIZE * 2) as usize];
            assert_eq!(task_ma.write_memory_partial(addr, &bytes2), Ok(*PAGE_SIZE as usize));
            assert_eq!(
                task_ma.read_memory_to_vec(addr, *PAGE_SIZE as usize).unwrap(),
                &bytes2[..*PAGE_SIZE as usize]
            );

            assert_eq!(ma.write_memory_partial(second_map, &bytes), error!(EFAULT));
            assert_eq!(task_ma.write_memory_partial(second_map, &bytes), error!(EFAULT));
            assert_eq!(ma.write_memory_partial(second_map, &[]), Ok(0));
            assert_eq!(task_ma.write_memory_partial(second_map, &[]), Ok(0));
        })
        .await;
    }

    fn map_memory_growsdown(current_task: &CurrentTask, length: u64) -> UserAddress {
        map_memory_with_flags(
            current_task,
            UserAddress::default(),
            length,
            MAP_ANONYMOUS | MAP_PRIVATE | MAP_GROWSDOWN,
        )
    }

    #[::fuchsia::test]
    async fn test_grow_mapping_empty_mm() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = UserAddress::from(0x100000);

            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, false), Ok(false));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_inside_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, false), Ok(false));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_write_fault_inside_read_only_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = do_mmap(
                &current_task,
                UserAddress::default(),
                *PAGE_SIZE as usize,
                PROT_READ,
                MAP_ANONYMOUS | MAP_PRIVATE,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("Could not map memory");

            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, false), Ok(false));
            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, true), Ok(false));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_fault_inside_prot_none_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = do_mmap(
                &current_task,
                UserAddress::default(),
                *PAGE_SIZE as usize,
                PROT_NONE,
                MAP_ANONYMOUS | MAP_PRIVATE,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("Could not map memory");

            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, false), Ok(false));
            assert_matches!(mm.extend_growsdown_mapping_to_address(addr, true), Ok(false));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_below_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = map_memory_growsdown(&current_task, *PAGE_SIZE) - *PAGE_SIZE;

            assert_matches!(mm.extend_growsdown_mapping_to_address(addr.unwrap(), false), Ok(true));
        })
        .await;
    }

    fn simulate_not_present_fault(
        target_mm: &Arc<MemoryManager>,
        addr: UserAddress,
        is_write: bool,
    ) -> ExceptionResult {
        #[cfg(target_arch = "aarch64")]
        let raw = addr.ptr() as u64 | (0xab << 56);
        #[cfg(not(target_arch = "aarch64"))]
        let raw = addr.ptr() as u64;
        target_mm.handle_page_fault(
            PageFaultExceptionReport {
                faulting_address: raw,
                not_present: true,
                is_write,
                is_execute: false,
            },
            zx::Status::NOT_FOUND,
        )
    }

    #[::fuchsia::test]
    async fn test_handle_page_fault_growsdown() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let mapped_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);
            let fault_addr = (mapped_addr - *PAGE_SIZE).unwrap();
            assert!(mm.state.read().mappings.get(fault_addr).is_none());

            // `handle_page_fault` extends a GROWSDOWN mapping on the first fault without burning
            // a spurious generation-retry round-trip.
            assert!(matches!(
                simulate_not_present_fault(&mm, fault_addr, true),
                ExceptionResult::Handled
            ));
            assert!(mm.state.read().mappings.get(fault_addr).is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_handle_page_fault_outside_user_vmar() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            // Change the mapping generation. An unresolved fault inside the user VMAR would now
            // return `Handled` once to retry the access.
            map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let assert_segv_maperr = |faulting_address: u64| {
                let report = PageFaultExceptionReport {
                    faulting_address,
                    not_present: true,
                    is_write: false,
                    is_execute: false,
                };
                let ExceptionResult::Signal(info) =
                    mm.handle_page_fault(report, zx::Status::NOT_FOUND)
                else {
                    panic!("fault at {faulting_address:#x} was not reported with a signal");
                };
                assert_eq!(info.signal, SIGSEGV);
                assert_eq!(info.code, linux_uapi::SEGV_MAPERR as i32);
                assert_eq!(info.detail, SignalDetail::SigFault { addr: faulting_address });
            };

            // Null pointer accesses fault at and just above address 0.
            assert_segv_maperr(0);
            assert_segv_maperr(0x10);
            #[cfg(target_arch = "aarch64")]
            assert_segv_maperr(0xab << 56);
            assert_segv_maperr(mm.base_addr.ptr() as u64 - 1);
            assert_segv_maperr(mm.maximum_valid_user_address.ptr() as u64);

            // These faults don't take the state lock, so they don't wait behind another holder of
            // it, such as a concurrent `mmap()`. This would deadlock if they did.
            let _state = mm.state.write();
            assert_segv_maperr(0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_growsdown_vm_stack_stats() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let mm = current_task.mm().unwrap();
                let page_size = *PAGE_SIZE as usize;

                let base_stats = mm.get_stats(&current_task, StatsCacheMode::AllowCached);
                assert_eq!(base_stats.vm_stack, 0);

                // Regular anonymous mapping does not count toward vm_stack, even when adjacent to a
                // MAP_GROWSDOWN mapping.
                let _regular_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
                assert_eq!(mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack, 0);

                let growsdown_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack,
                    page_size
                );

                // Extend the MAP_GROWSDOWN mapping downward by 2 pages.
                let extended_low = (growsdown_addr - 2 * *PAGE_SIZE).unwrap();
                assert_matches!(
                    mm.extend_growsdown_mapping_to_address(extended_low, false),
                    Ok(true)
                );
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack,
                    3 * page_size
                );
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::BypassForSelf).vm_stack,
                    3 * page_size
                );

                // Forking preserves stack_usage via `Mappings::append_non_overlapping` and
                // unmapping in the child decrements it back to 0.
                let child = current_task.clone_task_for_test(0, None);
                let child_mm = child.mm().unwrap();
                assert_eq!(
                    child_mm.get_stats(&child, StatsCacheMode::AllowCached).vm_stack,
                    3 * page_size
                );
                child_mm.unmap(extended_low, 3 * page_size).unwrap();
                assert_eq!(child_mm.get_stats(&child, StatsCacheMode::AllowCached).vm_stack, 0);
                assert_eq!(child_mm.get_stats(&child, StatsCacheMode::BypassForSelf).vm_stack, 0);

                // Partial unmap: unmap the lowest page of the 3-page MAP_GROWSDOWN region.
                mm.unmap(extended_low, page_size).unwrap();
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack,
                    2 * page_size
                );
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::BypassForSelf).vm_stack,
                    2 * page_size
                );

                // Partial overwrite: replace the middle page with a non-GROWSDOWN mapping via
                // MAP_FIXED (`Mappings::insert` subtracting `removed_stack_len`), then restore it
                // as a GROWSDOWN mapping.
                let middle_page = (extended_low + page_size).unwrap();
                let vm_size_before_overwrite =
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_size;
                assert_eq!(
                    map_memory_with_flags(
                        &current_task,
                        middle_page,
                        *PAGE_SIZE,
                        MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED,
                    ),
                    middle_page
                );
                let after_non_stack_overwrite =
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached);
                assert_eq!(after_non_stack_overwrite.vm_size, vm_size_before_overwrite);
                assert_eq!(after_non_stack_overwrite.vm_stack, page_size);
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::BypassForSelf).vm_stack,
                    page_size
                );

                assert_eq!(
                    map_memory_with_flags(
                        &current_task,
                        middle_page,
                        *PAGE_SIZE,
                        MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED | MAP_GROWSDOWN,
                    ),
                    middle_page
                );
                assert_eq!(
                    mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack,
                    2 * page_size
                );

                // Unmap the remaining 2-page MAP_GROWSDOWN region.
                mm.unmap(middle_page, 2 * page_size).unwrap();
                assert_eq!(mm.get_stats(&current_task, StatsCacheMode::AllowCached).vm_stack, 0);
                assert_eq!(mm.get_stats(&current_task, StatsCacheMode::BypassForSelf).vm_stack, 0);
            },
            // Production containers configure `cached_zx_map_info_bytes` in
            // `container_config.shard.cml`, whereas `KernelFeatures::default()` in unit tests sets
            // it to 0 (which would cause `MapInfoCache::get_or_init` in `get_stats` to fail when
            // allocating a 0-length `PageBuf`).
            KernelFeatures { cached_zx_map_info_bytes: *PAGE_SIZE as u32, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_above_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let addr = map_memory_growsdown(&current_task, *PAGE_SIZE) + *PAGE_SIZE;

            assert_matches!(
                mm.extend_growsdown_mapping_to_address(addr.unwrap(), false),
                Ok(false)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_write_fault_below_read_only_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let mapped_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);

            mm.protect(&current_task, mapped_addr, *PAGE_SIZE as usize, ProtectionFlags::READ)
                .unwrap();

            assert_matches!(
                mm.extend_growsdown_mapping_to_address((mapped_addr - *PAGE_SIZE).unwrap(), true),
                Ok(false)
            );

            assert_eq!(mm.get_mapping_count(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_grow_fault_below_prot_none_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let mapped_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);

            mm.protect(&current_task, mapped_addr, *PAGE_SIZE as usize, ProtectionFlags::empty())
                .unwrap();

            assert_matches!(
                mm.extend_growsdown_mapping_to_address((mapped_addr - *PAGE_SIZE).unwrap(), false),
                Ok(false)
            );
            assert_matches!(
                mm.extend_growsdown_mapping_to_address((mapped_addr - *PAGE_SIZE).unwrap(), true),
                Ok(false)
            );

            assert_eq!(mm.get_mapping_count(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_usercopy_growsdown_write_and_read() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);
            let read_addr = (mapped_addr - 100usize).unwrap();

            // Reading below a growsdown mapping should grow it and yield zeroes.
            let mut read_buf = [std::mem::MaybeUninit::uninit(); 24];
            let read_data = current_task.read_memory(read_addr, &mut read_buf).unwrap();
            assert_eq!(read_data, &[0u8; 24]);

            // Writing further down below the expanded mapping should grow it again.
            let write_addr = (read_addr - *PAGE_SIZE).unwrap();
            let test_data = b"hello growsdown usercopy";
            assert_matches!(
                current_task.write_memory(write_addr, test_data),
                Ok(len) if len == test_data.len()
            );

            let mut read_buf = [std::mem::MaybeUninit::uninit(); 24];
            let read_data = current_task.read_memory(write_addr, &mut read_buf).unwrap();
            assert_eq!(read_data, test_data);

            // Accessing an address below `mm.base_addr` should not grow the mapping and should
            // return EFAULT.
            let mm = current_task.mm().unwrap();
            assert_matches!(
                mm.extend_growsdown_mapping_to_address(UserAddress::NULL, false),
                Ok(false)
            );
            assert_eq!(current_task.read_memory(UserAddress::NULL, &mut read_buf), error!(EFAULT));
            assert_eq!(current_task.write_memory(UserAddress::NULL, test_data), error!(EFAULT));
            assert_eq!(current_task.zero(UserAddress::NULL, 16), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_syscall_growsdown_write_and_read() {
        spawn_kernel_and_run(async |current_task| {
            let task_ma: &Task = &current_task.task;
            let mapped_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);
            let read_addr = (mapped_addr - 100usize).unwrap();

            // Reading below a growsdown mapping via syscall_read_memory should grow it and yield zeroes.
            let mut read_buf = [std::mem::MaybeUninit::uninit(); 24];
            let read_data = task_ma.read_memory(read_addr, &mut read_buf).unwrap();
            assert_eq!(read_data, &[0u8; 24]);

            // Writing further down below the expanded mapping via syscall_write_memory should grow it again.
            let write_addr = (read_addr - *PAGE_SIZE).unwrap();
            let test_data = b"hello growsdown syscall\0";
            assert_matches!(
                task_ma.write_memory(write_addr, test_data),
                Ok(len) if len == test_data.len()
            );

            let mut read_buf = [std::mem::MaybeUninit::uninit(); 32];
            let read_cstr =
                task_ma.read_memory_partial_until_null_byte(write_addr, &mut read_buf).unwrap();
            assert_eq!(read_cstr, test_data);

            // Zeroing further down below the expanded mapping via syscall_zero should grow it again.
            let zero_addr = (write_addr - *PAGE_SIZE).unwrap();
            assert_eq!(task_ma.zero(zero_addr, 16), Ok(16));

            // Accessing an address below `mm.base_addr` should not grow the mapping and should
            // return EFAULT.
            assert_eq!(task_ma.read_memory(UserAddress::NULL, &mut read_buf), error!(EFAULT));
            assert_eq!(task_ma.write_memory(UserAddress::NULL, test_data), error!(EFAULT));
            assert_eq!(task_ma.zero(UserAddress::NULL, 16), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_snapshot_paged_memory() {
        use zx::sys::zx_page_request_command_t::ZX_PAGER_VMO_READ;

        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();

            let port = Arc::new(zx::Port::create());
            let port_clone = port.clone();
            let pager =
                Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("create failed"));
            let pager_clone = pager.clone();

            const VMO_SIZE: u64 = 128 * 1024;
            let vmo = Arc::new(
                pager
                    .create_vmo(zx::VmoOptions::RESIZABLE, &port, 1, VMO_SIZE)
                    .expect("create_vmo failed"),
            );
            let vmo_clone = vmo.clone();

            // Create a thread to service the port where we will receive pager requests.
            let thread = std::thread::spawn(move || {
                loop {
                    let packet =
                        port_clone.wait(zx::MonotonicInstant::INFINITE).expect("wait failed");
                    match packet.contents() {
                        zx::PacketContents::Pager(contents) => {
                            if contents.command() == ZX_PAGER_VMO_READ {
                                let range = contents.range();
                                let source_vmo = zx::Vmo::create(range.end - range.start)
                                    .expect("create failed");
                                pager_clone
                                    .supply_pages(&vmo_clone, range, &source_vmo, 0)
                                    .expect("supply_pages failed");
                            }
                        }
                        zx::PacketContents::User(_) => break,
                        _ => {}
                    }
                }
            });

            let child_vmo = vmo
                .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, VMO_SIZE)
                .unwrap();

            // Write something to the source VMO.
            vmo.write(b"foo", 0).expect("write failed");

            let prot_flags = ProtectionFlags::READ | ProtectionFlags::WRITE;
            let addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    Arc::new(MemoryObject::from(child_vmo)),
                    0,
                    VMO_SIZE as usize,
                    prot_flags,
                    MappingOptions::empty(),
                    MappingName::None,
                )
                .expect("map failed");

            let target = current_task.clone_task_for_test(0, None);

            // Make sure target has what was in the source VMO.
            let buf = target.read_memory_to_vec(addr, 3).expect("read_memory failed");
            assert_eq!(buf, b"foo");

            let buf = current_task.deref().read_memory_to_vec(addr, 3).expect("read_memory failed");
            assert_eq!(buf, b"foo");

            port.queue(&zx::Packet::from_user_packet(0, 0, zx::UserPacket::from_u8_array([0; 32])))
                .unwrap();
            thread.join().unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remap_preserves_cow_modified() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let has_cow_modifications = |addr: UserAddress| {
                let state = mm.state.read();
                let (_, mapping) = state.mappings.get(addr).expect("mapping");
                mapping.has_cow_modifications()
            };

            // Map one page of a private file, leaving room for growing it in place.
            let file =
                new_memfd(&current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            let vmo = zx::Vmo::create(4 * page_size as u64).expect("create VMO");
            let addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    Arc::new(MemoryObject::from(vmo)),
                    0,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::empty(),
                    MappingName::File(file.to_mapping(None).expect("to_mapping")),
                )
                .expect("map failed");
            mm.unmap((addr + page_size).unwrap(), 2 * page_size).expect("unmap failed");
            assert!(!has_cow_modifications(addr));

            // Record that the memory of the mapping holds pages modified via copy-on-write.
            {
                let mut state = mm.state.write();
                let (range, mapping) = state.mappings.get(addr).expect("mapping");
                let (range, mut mapping) = (range.clone(), mapping.clone());
                mapping.set_cow_modified();
                let _released = state.mappings.insert(range, mapping);
            }
            assert!(has_cow_modifications(addr));

            // Grow the mapping in place.
            let grown_addr = mm
                .remap(
                    &current_task,
                    addr,
                    page_size,
                    2 * page_size,
                    MremapFlags::empty(),
                    UserAddress::default(),
                )
                .expect("remap in place failed");
            assert_eq!(grown_addr, addr);
            assert!(has_cow_modifications(addr));

            // Find a free range, then move and grow the mapping into it.
            let dst_addr = map_memory(&current_task, UserAddress::default(), 3 * page_size as u64);
            mm.unmap(dst_addr, 3 * page_size).expect("unmap failed");
            let moved_addr = mm
                .remap(
                    &current_task,
                    addr,
                    2 * page_size,
                    3 * page_size,
                    MremapFlags::MAYMOVE | MremapFlags::FIXED,
                    dst_addr,
                )
                .expect("remap move failed");
            assert_eq!(moved_addr, dst_addr);
            assert!(has_cow_modifications(dst_addr));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name() {
        spawn_kernel_and_run(async |current_task| {
            let vma_name = "vma name";
            let mapping_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            current_task
                .mm()
                .unwrap()
                .set_mapping_name(mapping_addr, *PAGE_SIZE as usize, Some(vma_name.into()))
                .unwrap();

            assert_eq!(
                *current_task.mm().unwrap().get_mapping_name(mapping_addr).unwrap().unwrap(),
                vma_name
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_adjacent_mappings() {
        spawn_kernel_and_run(async |current_task| {
            let first_mapping_addr =
                map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
            let second_mapping_addr = map_memory_with_flags(
                &current_task,
                (first_mapping_addr + *PAGE_SIZE).unwrap(),
                *PAGE_SIZE,
                MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS,
            );

            assert_eq!((first_mapping_addr + *PAGE_SIZE).unwrap(), second_mapping_addr);

            current_task
                .mm()
                .unwrap()
                .set_mapping_name(first_mapping_addr, (2 * *PAGE_SIZE) as usize, Some("foo".into()))
                .unwrap();

            {
                let mm = current_task.mm().unwrap();
                let state = mm.state.read();

                // The name should apply to both mappings.
                let (_, mapping) = state.mappings.get(first_mapping_addr).unwrap();
                assert_eq!(mapping.name(), MappingName::Vma("foo".into()));

                let (_, mapping) = state.mappings.get(second_mapping_addr).unwrap();
                assert_eq!(mapping.name(), MappingName::Vma("foo".into()));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_beyond_end() {
        spawn_kernel_and_run(async |current_task| {
            let mapping_addr = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);

            let second_page = (mapping_addr + *PAGE_SIZE).unwrap();
            current_task.mm().unwrap().unmap(second_page, *PAGE_SIZE as usize).unwrap();

            // This should fail with ENOMEM since it extends past the end of the mapping into unmapped memory.
            assert_eq!(
                current_task.mm().unwrap().set_mapping_name(
                    mapping_addr,
                    (2 * *PAGE_SIZE) as usize,
                    Some("foo".into()),
                ),
                error!(ENOMEM)
            );

            // Despite returning an error, set_mapping_name should still assign a name to the region at the start of the region.
            {
                let mm = current_task.mm().unwrap();
                let state = mm.state.read();

                let (_, mapping) = state.mappings.get(mapping_addr).unwrap();
                assert_eq!(mapping.name(), MappingName::Vma("foo".into()));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_before_start() {
        spawn_kernel_and_run(async |current_task| {
            let mapping_addr = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);

            let second_page = (mapping_addr + *PAGE_SIZE).unwrap();
            current_task.mm().unwrap().unmap(mapping_addr, *PAGE_SIZE as usize).unwrap();

            // This should fail with ENOMEM since the start of the range is in unmapped memory.
            assert_eq!(
                current_task.mm().unwrap().set_mapping_name(
                    mapping_addr,
                    (2 * *PAGE_SIZE) as usize,
                    Some("foo".into()),
                ),
                error!(ENOMEM)
            );

            // Unlike a range which starts within a mapping and extends past the end, this should not assign
            // a name to any mappings.
            {
                let mm = current_task.mm().unwrap();
                let state = mm.state.read();

                let (_, mapping) = state.mappings.get(second_page).unwrap();
                assert_eq!(mapping.name(), MappingName::None);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_preserve_name_snapshot() {
        spawn_kernel_and_run(async |current_task| {
            let mapping_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            assert_eq!(
                current_task.mm().unwrap().set_mapping_name(
                    mapping_addr,
                    *PAGE_SIZE as usize,
                    Some("foo".into()),
                ),
                Ok(())
            );

            let target = current_task.clone_task_for_test(0, None);

            {
                let mm = target.mm().unwrap();
                let state = mm.state.read();

                let (_, mapping) = state.mappings.get(mapping_addr).unwrap();
                assert_eq!(mapping.name(), MappingName::Vma("foo".into()));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_splits_and_merges() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let base = map_memory(&current_task, UserAddress::default(), 3 * *PAGE_SIZE);

            // Split into named segments, then rename one of them to the name it already has.
            mm.set_mapping_name(base, page_size, Some("seg-a".into())).unwrap();
            mm.set_mapping_name((base + page_size).unwrap(), page_size, Some("seg-b".into()))
                .unwrap();
            mm.set_mapping_name((base + 2 * page_size).unwrap(), page_size, Some("seg-b".into()))
                .unwrap();
            mm.set_mapping_name((base + page_size).unwrap(), page_size, Some("seg-b".into()))
                .unwrap();
            {
                let state = mm.state.read();
                let (range, mapping) = state.mappings.get((base + page_size).unwrap()).unwrap();
                assert_eq!(range.start, (base + page_size).unwrap());
                assert_eq!(mapping.name(), MappingName::Vma("seg-b".into()));
            }

            // Renaming all 3 pages to the same name coalesces the split RangeMap entries back into
            // a single 3-page mapping.
            mm.set_mapping_name(base, 3 * page_size, Some("merged".into())).unwrap();
            {
                let state = mm.state.read();
                let (range, mapping) = state.mappings.get(base).unwrap();
                assert_eq!(range.start, base);
                assert_eq!(range.end, (base + 3 * page_size).unwrap());
                assert_eq!(mapping.name(), MappingName::Vma("merged".into()));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmap_coalesces_split_private_anonymous_ranges() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let base = map_memory(&current_task, UserAddress::default(), 5 * *PAGE_SIZE);

            for idx in 0..5 {
                let page_addr = (base + idx * page_size).unwrap();
                current_task.write_memory(page_addr, &[0xaau8; 8]).unwrap();
                mm.set_mapping_name(page_addr, page_size, Some(format!("split-{idx}").into()))
                    .unwrap();
            }

            // Create a gap at page 1 so pages [0] and [2, 3] form two separate runs when unmapping
            // the first 4 pages, while page 4 remains mapped and intact.
            mm.unmap((base + page_size).unwrap(), page_size).unwrap();
            mm.unmap(base, 4 * page_size).unwrap();

            for idx in 0..4 {
                let page_addr = (base + idx * page_size).unwrap();
                let mut raw = [MaybeUninit::uninit(); 8];
                let bytes =
                    mm.mapping_context.private_anonymous.read_memory(page_addr, &mut raw).unwrap();
                assert_eq!(bytes, &[0u8; 8], "page {idx} should be zeroed in backing VMO");
            }

            let kept_addr = (base + 4 * page_size).unwrap();
            assert_eq!(current_task.read_memory_to_array::<8>(kept_addr).unwrap(), [0xaau8; 8]);
        })
        .await;
    }

    /// Returns the koid of the memory backing the mapping at `addr`.
    fn mapping_memory_koid(mm: &MemoryManager, addr: UserAddress) -> zx::Koid {
        let state = mm.state.read();
        let (_, mapping) = state.mappings.get(addr).expect("address should be mapped");
        let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
            panic!("mapping should have Memory backing");
        };
        backing.memory().get_koid()
    }

    fn mlock_features(flavor: MlockPinFlavor) -> KernelFeatures {
        let mut features = KernelFeatures::default();
        features.mlock_pin_flavor = flavor;
        features
    }

    #[::fuchsia::test]
    async fn test_force_write_memory_moves_shadow_process_mlock_pin() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let file = new_memfd(
                    current_task,
                    b"test_memfd".into(),
                    SealFlags::empty(),
                    OpenFlags::RDWR,
                )
                .unwrap();
                file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE).unwrap();
                let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
                let addr = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size,
                    PROT_READ,
                    MAP_PRIVATE,
                    fd,
                    0,
                )
                .expect("mmap failed");
                let mm = current_task.mm().unwrap();

                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                let original_koid = mapping_memory_koid(&mm, addr);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [original_koid]
                );

                // The mapping isn't writable, so the write goes to a new copy-on-write child and
                // the pin must move with it.
                mm.force_write_memory(current_task.kernel(), addr, b"poke")
                    .expect("force_write_memory failed");
                assert_eq!(&current_task.read_memory_to_vec(addr, 4).unwrap(), b"poke");

                let child_koid = mapping_memory_koid(&mm, addr);
                assert_ne!(child_koid, original_koid);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [child_koid]
                );
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlockall_pins_exactly_the_locked_mappings() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let mut addrs = vec![];
                for prot in [PROT_READ | PROT_WRITE, PROT_NONE, PROT_READ] {
                    addrs.push(
                        do_mmap(
                            current_task,
                            UserAddress::default(),
                            page_size * 2,
                            prot,
                            MAP_PRIVATE | MAP_ANONYMOUS,
                            FdNumber::from_raw(-1),
                            0,
                        )
                        .expect("mmap failed"),
                    );
                }
                // Mappings that are already locked aren't pinned again.
                mm.mlock(current_task, addrs[0], page_size * 2, false).expect("mlock failed");

                mm.mlockall(current_task, MlockallFlags::CURRENT).expect("mlockall failed");
                {
                    let state = mm.state.read();
                    let mut locked_bytes = 0;
                    for (range, mapping) in state.mappings.iter() {
                        let is_special =
                            matches!(mapping.name(), MappingNameRef::Vdso | MappingNameRef::Vvar);
                        assert_eq!(
                            mapping.flags().contains(MappingFlags::LOCKED),
                            !is_special,
                            "{range:?}"
                        );
                        if !is_special {
                            locked_bytes += range.end - range.start;
                        }
                    }
                    // Every locked byte is pinned exactly once.
                    let pinned_bytes: usize = state
                        .shadow_mappings_for_mlock
                        .iter()
                        .map(|(range, _)| range.end - range.start)
                        .sum();
                    assert!(locked_bytes > 0);
                    assert_eq!(pinned_bytes, locked_bytes);
                    for (range, _) in state.shadow_mappings_for_mlock.iter() {
                        assert!(
                            state
                                .mappings
                                .range(range.clone())
                                .all(|(_, m)| m.flags().contains(MappingFlags::LOCKED)),
                            "{range:?}"
                        );
                    }
                }

                assert!(!MlockShadowProcess::pinned_vmo_koids(current_task.kernel()).is_empty());

                mm.munlockall();
                let state = mm.state.read();
                assert!(
                    state
                        .mappings
                        .iter()
                        .all(|(_, mapping)| !mapping.flags().contains(MappingFlags::LOCKED))
                );
                assert_eq!(state.shadow_mappings_for_mlock.iter().count(), 0);
                assert!(MlockShadowProcess::pinned_vmo_koids(current_task.kernel()).is_empty());
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    /// Maps a 3-page memfd read-only and `MAP_PRIVATE`, returning the fd and mapping address.
    fn map_private_read_only_memfd(current_task: &CurrentTask) -> (FdNumber, UserAddress) {
        let file =
            new_memfd(current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                .unwrap();
        file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE * 3).unwrap();
        let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
        let addr = do_mmap(
            current_task,
            UserAddress::default(),
            *PAGE_SIZE as usize * 3,
            PROT_READ,
            MAP_PRIVATE,
            fd,
            0,
        )
        .expect("mmap failed");
        (fd, addr)
    }

    /// Checks that the first page of the file behind `fd` is still all zeroes.
    fn check_file_unmodified(current_task: &CurrentTask, fd: FdNumber) {
        let addr = do_mmap(
            current_task,
            UserAddress::default(),
            *PAGE_SIZE as usize,
            PROT_READ,
            MAP_SHARED,
            fd,
            0,
        )
        .expect("shared mmap failed");
        check_page_eq(current_task, addr, '\0');
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_mprotect_write_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (fd, addr) = map_private_read_only_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let last_page = (addr + *PAGE_SIZE * 2).unwrap();
            let mm = current_task.mm().unwrap();

            // Make only the middle page writable and write to it.
            mm.protect(
                current_task,
                middle_page,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
            )
            .expect("mprotect(PROT_READ | PROT_WRITE) failed");
            fill_page(current_task, middle_page, 'b');

            // Once protections match again, the split mappings merge back into a single mapping,
            // and writes survive toggling the protection off and on again.
            let end_addr = (addr + *PAGE_SIZE * 3).unwrap();
            mm.protect(current_task, middle_page, page_size, ProtectionFlags::READ).unwrap();
            assert_eq!(mm.state.read().mappings.get(addr).unwrap().0, &(addr..end_addr));
            mm.protect(
                current_task,
                middle_page,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
            )
            .unwrap();
            check_page_eq(current_task, middle_page, 'b');

            // The write is private: other pages and the file are unchanged.
            check_page_eq(current_task, addr, '\0');
            check_page_eq(current_task, last_page, '\0');
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_force_write_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (fd, addr) = map_private_read_only_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let end_addr = (addr + *PAGE_SIZE * 3).unwrap();
            let mm = current_task.mm().unwrap();

            // Split the mapping, then write to it the way ptrace(PTRACE_POKEDATA) does.
            mm.protect(current_task, middle_page, page_size, ProtectionFlags::empty()).unwrap();
            mm.force_write_memory(current_task.kernel(), addr, b"poke")
                .expect("force_write_memory failed");
            assert_eq!(&current_task.read_memory_to_vec(addr, 4).unwrap(), b"poke");
            check_file_unmodified(current_task, fd);

            // Once the protections match again, the pieces report as a single mapping.
            mm.protect(current_task, middle_page, page_size, ProtectionFlags::READ).unwrap();
            let state = mm.state.read();
            let (range, _) = state.mappings.get(addr).unwrap();
            assert_eq!(range, &(addr..end_addr));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_without_exec_rights_mprotect_write_exec() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let file =
                current_task.open_file("data/testfile.txt".into(), OpenFlags::RDONLY).unwrap();
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                *PAGE_SIZE as usize,
                PROT_READ,
                MAP_PRIVATE,
                fd,
                0,
            )
            .expect("mmap failed");

            current_task
                .mm()
                .unwrap()
                .protect(
                    current_task,
                    addr,
                    *PAGE_SIZE as usize,
                    ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::EXEC,
                )
                .expect("mprotect(PROT_WRITE | PROT_EXEC) failed");

            // The mapping was moved to a copy-on-write child of the file's memory, which is
            // mapped through an executable handle.
            let mm = current_task.mm().unwrap();
            let state = mm.state.read();
            let (_, mapping) = state.mappings.get(addr).expect("mapping");
            assert!(!mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
            assert!(mapping.can_exec());
            let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
                panic!("mapping should be backed by memory");
            };
            assert!(backing.memory().get_rights().contains(zx::Rights::EXECUTE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mprotect_exec_reuses_probed_handle() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let file =
                new_memfd(current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE).unwrap();
            let fd = current_task.add_file(file.clone(), FdFlags::empty()).unwrap();
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size,
                PROT_READ,
                MAP_PRIVATE,
                fd,
                0,
            )
            .expect("mmap failed");

            let mm = current_task.mm().unwrap();
            mm.protect(
                current_task,
                addr,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect(PROT_READ | PROT_EXEC) failed");

            let expected_exec = file
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory failed");
            let state = mm.state.read();
            let (_, mapping) = state.mappings.get(addr).expect("mapping");
            let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
                panic!("mapping should be backed by memory");
            };
            assert!(Arc::ptr_eq(backing.memory(), &expected_exec));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mprotect_exec_preserves_write_right_on_rw_shared_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let file =
                new_memfd(current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE).unwrap();
            let fd = current_task.add_file(file.clone(), FdFlags::empty()).unwrap();
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size,
                PROT_READ,
                MAP_SHARED,
                fd,
                0,
            )
            .expect("mmap failed");

            let mm = current_task.mm().unwrap();
            mm.protect(
                current_task,
                addr,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect(PROT_READ | PROT_EXEC) failed");

            // Probing READ | EXEC on a MemoryRegularNode returns a non-writable handle with the
            // same KOID. Because the O_RDWR shared mapping already held zx::Rights::WRITE,
            // executable_memory_for_mapping must not swap in the non-writable probed handle.
            let probed_exec = file
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory failed");
            {
                let state = mm.state.read();
                let (_, mapping) = state.mappings.get(addr).expect("mapping");
                let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
                    panic!("mapping should be backed by memory");
                };
                assert!(!Arc::ptr_eq(backing.memory(), &probed_exec));
                assert_eq!(backing.memory().get_koid(), probed_exec.get_koid());
                assert!(
                    backing.memory().get_rights().contains(zx::Rights::EXECUTE | zx::Rights::WRITE)
                );
            }

            mm.protect(
                current_task,
                addr,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
            )
            .expect("mprotect(PROT_READ | PROT_WRITE) failed");
            current_task.write_memory(addr, b"writable").expect("write_memory failed");
            assert_eq!(current_task.read_memory_to_vec(addr, 8).unwrap(), b"writable");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mprotect_exec_does_not_reuse_probed_handle_with_different_koid() {
        struct SplitMemoryTestFile {
            read_memory: Arc<MemoryObject>,
            exec_memory: Arc<MemoryObject>,
        }

        impl FileOps for SplitMemoryTestFile {
            fileops_impl_dataless!();
            fileops_impl_seekless!();
            fileops_impl_noop_sync!();

            fn get_memory(
                &self,
                _file: &FileObject,
                _current_task: &CurrentTask,
                _length: Option<usize>,
                prot: ProtectionFlags,
            ) -> Result<Arc<MemoryObject>, Errno> {
                Ok(if prot.contains(ProtectionFlags::EXEC) {
                    Arc::clone(&self.exec_memory)
                } else {
                    Arc::clone(&self.read_memory)
                })
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let read_rights = zx::Rights::VMO_DEFAULT - zx::Rights::WRITE;

            let read_vmo = zx::Vmo::create(*PAGE_SIZE).unwrap();
            read_vmo.write(b"mapped!", 0).unwrap();
            let read_memory =
                Arc::new(MemoryObject::from(read_vmo.replace_handle(read_rights).unwrap()));

            let exec_vmo = zx::Vmo::create(*PAGE_SIZE).unwrap();
            exec_vmo.write(b"probed!", 0).unwrap();
            let exec_memory = Arc::new(MemoryObject::from(
                exec_vmo
                    .replace_handle(read_rights)
                    .unwrap()
                    .replace_as_executable(&VMEX_RESOURCE)
                    .unwrap(),
            ));

            // Probed handle has the exact rights expected for reuse, but a distinct KOID.
            assert_ne!(read_memory.get_koid(), exec_memory.get_koid());
            assert_eq!(exec_memory.get_rights(), read_memory.get_rights() | zx::Rights::EXECUTE);

            let file = anon_test_file(
                current_task,
                Box::new(SplitMemoryTestFile {
                    read_memory: Arc::clone(&read_memory),
                    exec_memory: Arc::clone(&exec_memory),
                }),
                OpenFlags::RDONLY,
            );
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size,
                PROT_READ,
                MAP_SHARED,
                fd,
                0,
            )
            .expect("mmap failed");

            let mm = current_task.mm().unwrap();
            mm.protect(
                current_task,
                addr,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect(PROT_READ | PROT_EXEC) failed");

            let state = mm.state.read();
            let (_, mapping) = state.mappings.get(addr).expect("mapping");
            let MappingBacking::Memory(backing) = mapping.get_backing_internal() else {
                panic!("mapping should be backed by memory");
            };
            assert!(!Arc::ptr_eq(backing.memory(), &exec_memory));
            assert_eq!(backing.memory().get_koid(), read_memory.get_koid());
            assert!(backing.memory().get_rights().contains(zx::Rights::EXECUTE));
            drop(state);

            assert_eq!(current_task.read_memory_to_vec(addr, 7).unwrap(), b"mapped!");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_write_after_fork_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let read_write = ProtectionFlags::READ | ProtectionFlags::WRITE;
            let (fd, addr) = map_private_read_only_memfd(current_task);
            let writing_child = current_task.clone_task_for_test(0, None);
            let idle_child = current_task.clone_task_for_test(0, None);

            // One child makes its mapping writable and writes to it.
            writing_child
                .mm()
                .unwrap()
                .protect(&writing_child, addr, page_size, read_write)
                .expect("child mprotect failed");
            Task::write_memory(&writing_child, addr, b"childmod").unwrap();
            assert_eq!(&Task::read_memory_to_vec(&writing_child, addr, 8).unwrap(), b"childmod");

            // Neither the parent nor the file see the write.
            check_page_eq(current_task, addr, '\0');
            check_file_unmodified(current_task, fd);

            // The parent then makes its own mapping writable and writes to it.
            current_task
                .mm()
                .unwrap()
                .protect(current_task, addr, page_size, read_write)
                .expect("parent mprotect failed");
            current_task.write_memory(addr, b"parentmod").unwrap();
            assert_eq!(&current_task.read_memory_to_vec(addr, 9).unwrap(), b"parentmod");

            // The parent's write is isolated from both children and the file.
            assert_eq!(&Task::read_memory_to_vec(&writing_child, addr, 8).unwrap(), b"childmod");
            assert_eq!(Task::read_memory_to_vec(&idle_child, addr, 9).unwrap(), vec![0u8; 9]);
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_mprotect_partial_failure() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (_fd, addr) = map_private_read_only_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let last_page = (addr + *PAGE_SIZE * 2).unwrap();
            let mm = current_task.mm().unwrap();

            // Leave a hole in the middle of the mapping.
            mm.unmap(middle_page, page_size).expect("munmap failed");

            // mprotect across the hole fails, but only after updating the first page.
            assert_eq!(
                mm.protect(
                    current_task,
                    addr,
                    page_size * 3,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(ENOMEM)
            );

            let state = mm.state.read();
            let (_, first) = state.mappings.get(addr).expect("first page should be mapped");
            assert!(first.flags().contains(MappingFlags::WRITE));
            assert!(!first.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));

            // The page after the hole is neither made writable nor moved onto a child VMO.
            let (_, last) = state.mappings.get(last_page).expect("last page should be mapped");
            assert!(!last.flags().contains(MappingFlags::WRITE));
            assert!(last.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_mprotect_partial_failure_after_fork() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (_fd, addr) = map_private_read_only_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let last_page = (addr + *PAGE_SIZE * 2).unwrap();

            // The child's mappings start out lazily mapped.
            let child = current_task.clone_task_for_test(0, None);
            let mm = child.mm().unwrap();
            mm.unmap(middle_page, page_size).expect("munmap failed");

            assert_eq!(
                mm.protect(
                    &child,
                    addr,
                    page_size * 3,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(ENOMEM)
            );

            let state = mm.state.read();
            let (_, first) = state.mappings.get(addr).expect("first page should be mapped");
            assert!(first.flags().contains(MappingFlags::WRITE));
            assert!(!first.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
            assert_eq!(first.mapping_mode(), MappingMode::Eager);

            // The page after the hole is left untouched, including not being mapped in the user
            // VMAR.
            let (_, last) = state.mappings.get(last_page).expect("last page should be mapped");
            assert!(!last.flags().contains(MappingFlags::WRITE));
            assert!(last.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
            assert_eq!(last.mapping_mode(), MappingMode::Lazy);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_force_write_after_fork_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (fd, addr) = map_private_read_only_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let end_addr = (addr + *PAGE_SIZE * 3).unwrap();

            // Split the mapping before forking so the child gets 3 lazily-mapped pieces.
            current_task
                .mm()
                .unwrap()
                .protect(current_task, middle_page, page_size, ProtectionFlags::empty())
                .unwrap();

            // Write to the child's lazily mapped mapping the way ptrace(PTRACE_POKEDATA) does.
            let child = current_task.clone_task_for_test(0, None);
            let child_mm = child.mm().unwrap();
            child_mm
                .force_write_memory(child.kernel(), addr, b"poke")
                .expect("force_write_memory failed");
            assert_eq!(&Task::read_memory_to_vec(&child, addr, 4).unwrap(), b"poke");

            // Neither the parent nor the file see the write.
            check_page_eq(current_task, addr, '\0');
            check_file_unmodified(current_task, fd);

            // Restoring the middle page's protection merges it back with the lazily-mapped
            // neighbors that were promoted along with `addr`.
            child_mm.protect(&child, middle_page, page_size, ProtectionFlags::READ).unwrap();
            let state = child_mm.state.read();
            let (range, _) = state.mappings.get(addr).unwrap();
            assert_eq!(range, &(addr..end_addr));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_mprotect_write_moves_shadow_process_pin() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let (_fd, addr) = map_private_read_only_memfd(current_task);
                let mm = current_task.mm().unwrap();

                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                let file_koid = mapping_memory_koid(&mm, addr);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [file_koid]
                );

                mm.protect(
                    current_task,
                    addr,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                )
                .expect("mprotect failed");

                // The mapping moved onto a child VMO and the pin moved with it.
                let child_koid = mapping_memory_koid(&mm, addr);
                assert_ne!(child_koid, file_koid);
                assert!(
                    mm.state
                        .read()
                        .mappings
                        .get(addr)
                        .unwrap()
                        .1
                        .flags()
                        .contains(MappingFlags::LOCKED)
                );
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [child_koid]
                );
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_file_mapping_mprotect_write_vmar_always_need_mlock() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let (_fd, addr) = map_private_read_only_memfd(current_task);
                let mm = current_task.mm().unwrap();

                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                mm.protect(
                    current_task,
                    addr,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                )
                .expect("mprotect failed");
                fill_page(current_task, addr, 'a');
                check_page_eq(current_task, addr, 'a');

                let state = mm.state.read();
                let (_, mapping) = state.mappings.get(addr).unwrap();
                assert!(mapping.flags().contains(MappingFlags::LOCKED));
                assert!(!mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
            },
            mlock_features(MlockPinFlavor::VmarAlwaysNeed),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_locked_usage_tracks_locked_mappings() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let check_locked_usage = |expected: usize| {
                let state = mm.state.read();
                assert_eq!(state.mappings.locked_usage, expected);
                let full_range = UserAddress::NULL..UserAddress::from(u64::MAX);
                assert_eq!(state.mappings.usage_in_range(&full_range).2, expected);
            };
            // Map 16 pages and keep the first 8, so that the last 8 are free to move pages to.
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size * 16,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("mmap failed");
            let page = |i: usize| (addr + page_size * i).unwrap();
            mm.unmap(page(8), page_size * 8).expect("munmap failed");

            mm.mlock(current_task, addr, page_size * 8, false).expect("mlock failed");
            check_locked_usage(page_size * 8);

            mm.munlock(current_task, page(2), page_size * 2).expect("munlock failed");
            check_locked_usage(page_size * 6);

            mm.unmap(page(6), page_size * 2).expect("munmap failed");
            check_locked_usage(page_size * 4);

            // Moving the first two locked pages keeps them locked.
            mm.remap(
                current_task,
                addr,
                page_size * 2,
                page_size * 2,
                MremapFlags::MAYMOVE | MremapFlags::FIXED,
                page(10),
            )
            .expect("mremap failed");
            check_locked_usage(page_size * 4);

            mm.unmap(addr, page_size * 16).expect("munmap failed");
            check_locked_usage(0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_bypasses_cache_with_unmapped_locked_memory() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            // Unpopulated memory that stays mapped, so that `vm_size` stays above the cached
            // `vm_rss` once the locked memory is unmapped.
            let _unlocked = do_mmap(
                current_task,
                UserAddress::default(),
                page_size * 4,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("mmap failed");
            let addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size * 2,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("mmap failed");
            mm.mlock(current_task, addr, page_size * 2, false).expect("mlock failed");
            let stats = mm.get_stats(current_task, StatsCacheMode::AllowCached);
            assert!(stats.rss_locked > 0);
            // Keep the cached stats within STATS_CACHE_TTL deterministically without pinning a
            // future timestamp (which `get_stats_locked_at` treats as a miss before checking
            // `rss_locked`).
            let fake_ts = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);
            let hit_now = fake_ts + zx::MonotonicDuration::from_millis(500);
            mm.cached_stats.lock().as_mut().unwrap().0 = fake_ts;

            // munmap() doesn't invalidate the cached stats, but they are no longer used once their
            // locked resident memory exceeds the locked memory.
            mm.unmap(addr, page_size * 2).expect("munmap failed");
            assert!(stats.vm_rss <= mm.state.read().mappings.total_usage);
            let stats = mm.get_stats_locked_at(
                current_task,
                mm.state.read(),
                StatsCacheMode::AllowCached,
                hit_now,
            );
            assert_eq!(stats.vm_lck, 0);
            assert_eq!(stats.rss_locked, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlock_always_onfault_feature_does_not_prefault() {
        let mut features = KernelFeatures::default();
        features.cached_zx_map_info_bytes = *PAGE_SIZE as u32;
        features.mlock_always_onfault = true;
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let addr = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size * 2,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
                .expect("mmap failed");
                let mm = current_task.mm().unwrap();

                // Even with on_fault: false, the kernel feature forces on-fault behavior.
                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");

                let stats = mm.get_stats(current_task, StatsCacheMode::AllowCached);
                assert_eq!(stats.vm_rss, 0);
                assert_eq!(stats.rss_locked, 0);
                assert_eq!(stats.vm_lck, page_size);
            },
            features,
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlock_prot_none() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let addr = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size * 3,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
                .expect("mmap failed");
                let mm = current_task.mm().unwrap();
                mm.protect(
                    current_task,
                    (addr + page_size).unwrap(),
                    page_size,
                    ProtectionFlags::empty(),
                )
                .expect("mprotect failed");

                // mlock on a standalone PROT_NONE mapping returns ENOMEM without panicking.
                assert_eq!(
                    mm.mlock(current_task, (addr + page_size).unwrap(), page_size, false),
                    error!(ENOMEM)
                );

                // [RW, PROT_NONE, RW] returns ENOMEM and only commits the first RW page, but
                // locks all three.
                assert_eq!(mm.mlock(current_task, addr, page_size * 3, false), error!(ENOMEM));
                let stats = mm.get_stats(current_task, StatsCacheMode::AllowCached);
                assert_eq!(stats.vm_rss, page_size);
                assert_eq!(stats.rss_locked, page_size);
                assert_eq!(stats.vm_lck, page_size * 3);
            },
            KernelFeatures { cached_zx_map_info_bytes: *PAGE_SIZE as u32, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlock_vmo_without_read_right() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();

                // A VMO handle lacking `ZX_RIGHT_READ` can be mapped `PROT_NONE` and pinned in
                // `ShadowProcess` via `mlock2(..., MLOCK_ONFAULT)`. `PROT_NONE` mappings report
                // `ENOMEM` from `mlock()`/`mlock2()` while still being locked and pinned.
                let map_only_vmo = zx::Vmo::create(*PAGE_SIZE)
                    .unwrap()
                    .replace_handle(
                        zx::Rights::MAP | zx::Rights::DUPLICATE | zx::Rights::GET_PROPERTY,
                    )
                    .unwrap();
                let map_only_koid = map_only_vmo.koid().unwrap();
                let prot_none_addr = mm
                    .map_memory(
                        DesiredAddress::Any,
                        Arc::new(MemoryObject::from(map_only_vmo)),
                        0,
                        page_size,
                        ProtectionFlags::empty(),
                        MappingOptions::SHARED,
                        MappingName::None,
                    )
                    .expect("map_memory PROT_NONE failed");
                assert_eq!(mm.mlock(current_task, prot_none_addr, page_size, true), error!(ENOMEM));
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    vec![map_only_koid]
                );
                let stats = mm.get_stats(current_task, StatsCacheMode::AllowCached);
                assert_eq!(stats.vm_lck, page_size);
                assert_eq!(mm.munlock(current_task, prot_none_addr, page_size), Ok(()));
                assert!(MlockShadowProcess::pinned_vmo_koids(current_task.kernel()).is_empty());

                // Map a `ZX_RIGHT_MAP`-only VMO (lacking `ZX_RIGHT_READ`) as `PROT_NONE` at page 0
                // so the underlying Zircon mapping lacks `CAN_MAP_READ` on all architectures, then
                // mark page 0's Starnix flags with `MappingFlags::EXEC` and place a pager-backed
                // `PROT_READ | MAP_SHARED` mapping at page 1. Both pages select
                // `ZX_VMAR_OP_PREFETCH` and coalesce into a single `op_range(PREFETCH, ...)` call;
                // `mlock()` must tolerate `ACCESS_DENIED` on page 0 and fall back to prefetching
                // page 1 (triggering the pager request and populating it).
                let prefetch_vmo = zx::Vmo::create(*PAGE_SIZE)
                    .unwrap()
                    .replace_handle(
                        zx::Rights::MAP | zx::Rights::DUPLICATE | zx::Rights::GET_PROPERTY,
                    )
                    .unwrap();
                let range_base = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size * 2,
                    PROT_NONE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
                .expect("mmap reservation failed");
                mm.map_memory(
                    DesiredAddress::FixedOverwrite(range_base),
                    Arc::new(MemoryObject::from(prefetch_vmo)),
                    0,
                    page_size,
                    ProtectionFlags::empty(),
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map_memory map-only VMO failed");
                mm.state
                    .write()
                    .mappings
                    .update_exact(&(range_base..(range_base + page_size).unwrap()), |mapping| {
                        mapping.set_flags(mapping.flags() | MappingFlags::EXEC);
                        Ok::<_, Errno>(())
                    })
                    .expect("update_exact failed");

                let pager = zx::Pager::create(zx::PagerOptions::empty()).unwrap();
                let port = zx::Port::create();
                let pager_vmo =
                    pager.create_vmo(zx::VmoOptions::empty(), &port, 1, *PAGE_SIZE).unwrap();
                let pager_child =
                    pager_vmo.create_child(zx::VmoChildOptions::REFERENCE, 0, 0).unwrap();
                mm.map_memory(
                    DesiredAddress::FixedOverwrite((range_base + page_size).unwrap()),
                    Arc::new(MemoryObject::from(pager_child)),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map_memory pager VMO failed");

                let pager_vmo_for_thread =
                    pager_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let pager_thread = std::thread::spawn(move || {
                    let packet = port
                        .wait(zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(10)))
                        .expect("expected pager request from PREFETCH fallback");
                    assert_eq!(packet.key(), 1);
                    let aux_vmo = zx::Vmo::create(*PAGE_SIZE).unwrap();
                    aux_vmo.write(&[0x42; 16], 0).unwrap();
                    pager.supply_pages(&pager_vmo_for_thread, 0..*PAGE_SIZE, &aux_vmo, 0).unwrap();
                });

                assert_eq!(mm.mlock(current_task, range_base, page_size * 2, false), Ok(()));
                pager_thread.join().expect("pager thread panicked");
                assert_eq!(pager_vmo.info().unwrap().committed_bytes, *PAGE_SIZE);
                let stats = mm.get_stats(current_task, StatsCacheMode::AllowCached);
                assert_eq!(stats.vm_lck, page_size * 2);
                assert_eq!(mm.munlock(current_task, range_base, page_size * 2), Ok(()));
            },
            KernelFeatures {
                mlock_pin_flavor: MlockPinFlavor::ShadowProcess,
                cached_zx_map_info_bytes: *PAGE_SIZE as u32,
                ..Default::default()
            },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlockall_recovers_from_coalesced_prefetch_error() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();

                // Place a detached pager-backed VMO (whose `PREFETCH` fails with `BAD_STATE`)
                // immediately before an attached pager-backed `PROT_READ | MAP_SHARED` mapping so
                // `mlockall()` coalesces both into a single `ZX_VMAR_OP_PREFETCH` call. When that
                // call fails, the best-effort per-mapping recovery loop must still populate the
                // subsequent mapping.
                let pager = zx::Pager::create(zx::PagerOptions::empty()).unwrap();
                let detach_port = zx::Port::create();
                let detached_vmo =
                    pager.create_vmo(zx::VmoOptions::empty(), &detach_port, 0, *PAGE_SIZE).unwrap();
                pager.detach_vmo(&detached_vmo).unwrap();
                let detached_child =
                    detached_vmo.create_child(zx::VmoChildOptions::REFERENCE, 0, 0).unwrap();

                let port = zx::Port::create();
                let pager_vmo =
                    pager.create_vmo(zx::VmoOptions::empty(), &port, 1, *PAGE_SIZE).unwrap();
                let pager_child =
                    pager_vmo.create_child(zx::VmoChildOptions::REFERENCE, 0, 0).unwrap();

                let range_base = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size * 2,
                    PROT_NONE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
                .expect("mmap reservation failed");
                mm.map_memory(
                    DesiredAddress::FixedOverwrite(range_base),
                    Arc::new(MemoryObject::from(detached_child)),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map_memory detached VMO failed");
                mm.map_memory(
                    DesiredAddress::FixedOverwrite((range_base + page_size).unwrap()),
                    Arc::new(MemoryObject::from(pager_child)),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map_memory pager VMO failed");

                let pager_vmo_for_thread =
                    pager_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let pager_thread = std::thread::spawn(move || {
                    let packet = port
                        .wait(zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(10)))
                        .expect("expected pager request from mlockall PREFETCH recovery");
                    assert_eq!(packet.key(), 1);
                    let aux_vmo = zx::Vmo::create(*PAGE_SIZE).unwrap();
                    aux_vmo.write(&[0x42; 16], 0).unwrap();
                    pager.supply_pages(&pager_vmo_for_thread, 0..*PAGE_SIZE, &aux_vmo, 0).unwrap();
                });

                assert_eq!(mm.mlockall(current_task, MlockallFlags::CURRENT), Ok(()));
                pager_thread.join().expect("pager thread panicked");
                assert_eq!(pager_vmo.info().unwrap().committed_bytes, *PAGE_SIZE);
                mm.munlockall();
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlock_unmodified_private_file() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let file = new_memfd(
                    current_task,
                    b"test_memfd".into(),
                    SealFlags::empty(),
                    OpenFlags::RDWR,
                )
                .unwrap();
                file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE * 2).unwrap();
                let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
                let page_size = *PAGE_SIZE as usize;
                let addr = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size * 2,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE,
                    fd,
                    0,
                )
                .expect("mmap failed");
                let mm = current_task.mm().unwrap();
                // Must be prefetched, not committed, so that it stays unmodified.
                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                let state = mm.state.read();
                let (_, mapping) = state.mappings.get(addr).expect("mapping");
                assert!(mapping.flags().contains(MappingFlags::LOCKED));
                assert!(mapping.is_unmodified_private_file());
            },
            KernelFeatures { cached_zx_map_info_bytes: *PAGE_SIZE as u32, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_read_only_and_exec_file_mappings_fork() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (fd, read_addr) = map_private_read_only_memfd(current_task);

            // Map the second page of the same file again with PROT_EXEC. Both mappings share the
            // file VMO but through handles with different rights.
            let exec_addr = (read_addr + *PAGE_SIZE).unwrap();
            do_mmap(
                current_task,
                exec_addr,
                page_size,
                PROT_READ | PROT_EXEC,
                MAP_PRIVATE | MAP_FIXED,
                fd,
                *PAGE_SIZE,
            )
            .expect("exec mmap failed");

            // Both mappings must still be usable in a forked child.
            let child_task = current_task.clone_task_for_test(0, None);
            let child_mm = child_task.mm().unwrap();
            assert!(child_mm.ensure_range_mapped_in_user_vmar(read_addr, Some(page_size)).unwrap());
            assert!(child_mm.ensure_range_mapped_in_user_vmar(exec_addr, Some(page_size)).unwrap());
        })
        .await;
    }

    /// Maps a 3-page memfd read-write and `MAP_PRIVATE`, returning the fd and mapping address.
    fn map_private_writable_memfd(current_task: &CurrentTask) -> (FdNumber, UserAddress) {
        let file =
            new_memfd(current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                .unwrap();
        file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE * 3).unwrap();
        let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
        let addr = do_mmap(
            current_task,
            UserAddress::default(),
            *PAGE_SIZE as usize * 3,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE,
            fd,
            0,
        )
        .expect("mmap failed");
        (fd, addr)
    }

    /// Returns the koid of the memory of the file behind `fd`.
    fn file_memory_koid(current_task: &CurrentTask, fd: FdNumber) -> zx::Koid {
        let addr = do_mmap(
            current_task,
            UserAddress::default(),
            *PAGE_SIZE as usize,
            PROT_READ,
            MAP_SHARED,
            fd,
            0,
        )
        .expect("shared mmap failed");
        let koid = mapping_memory_koid(&current_task.mm().unwrap(), addr);
        current_task.mm().unwrap().unmap(addr, *PAGE_SIZE as usize).expect("munmap failed");
        koid
    }

    /// Returns whether the mapping at `addr` is a `LAZY_PRIVATE_FILE` mapping.
    fn is_lazy_private_file(mm: &MemoryManager, addr: UserAddress) -> bool {
        let state = mm.state.read();
        let (_, mapping) = state.mappings.get(addr).expect("address should be mapped");
        mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE)
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_write_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let (fd, addr) = map_private_writable_memfd(current_task);
            let last_page = (addr + *PAGE_SIZE * 2).unwrap();
            let mm = current_task.mm().unwrap();

            // The unwritten mapping is backed directly by the file's memory.
            assert!(is_lazy_private_file(&mm, addr));
            let file_koid = file_memory_koid(current_task, fd);
            assert_eq!(mapping_memory_koid(&mm, addr), file_koid);

            // The first write moves the mapping onto a private copy-on-write child.
            fill_page(current_task, addr, 'a');
            check_page_eq(current_task, addr, 'a');
            assert!(!is_lazy_private_file(&mm, addr));
            assert_ne!(mapping_memory_koid(&mm, addr), file_koid);
            assert!(mm.state.read().mappings.get(addr).unwrap().1.has_cow_modifications());

            // The write is private: other pages and the file are unchanged.
            check_page_eq(current_task, last_page, '\0');
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_syscall_write_and_zero_are_private() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let (fd, addr) = map_private_writable_memfd(current_task);
            let middle_page = (addr + *PAGE_SIZE).unwrap();
            let mm = current_task.mm().unwrap();

            // Write to the file through a shared mapping, so that zeroing is observable.
            let shared_addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size * 3,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                0,
            )
            .expect("shared mmap failed");
            let shared_middle_page = (shared_addr + *PAGE_SIZE).unwrap();
            fill_page(current_task, shared_middle_page, 'f');
            check_page_eq(current_task, middle_page, 'f');
            assert!(is_lazy_private_file(&mm, addr));

            // Writes from Starnix, e.g. for process_vm_writev(), move the mapping onto a private
            // copy-on-write child.
            assert_eq!(mm.syscall_write_memory(addr, b"private"), Ok(7));
            assert!(!is_lazy_private_file(&mm, addr));
            assert_eq!(&current_task.read_memory_to_vec(addr, 7).unwrap(), b"private");
            assert_eq!(mm.syscall_zero(middle_page, page_size), Ok(page_size));
            check_page_eq(current_task, middle_page, '\0');

            // The file is unchanged.
            check_page_eq(current_task, shared_addr, '\0');
            check_page_eq(current_task, shared_middle_page, 'f');
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_write_fault_is_private() {
        spawn_kernel_and_run(async |current_task| {
            let (fd, addr) = map_private_writable_memfd(current_task);
            let mm = current_task.mm().unwrap();
            assert!(is_lazy_private_file(&mm, addr));

            // The mapping is read-only in the user VMAR, so the first write faults.
            let report = PageFaultExceptionReport {
                faulting_address: addr.ptr() as u64,
                not_present: false,
                is_write: true,
                is_execute: false,
            };
            assert!(matches!(
                mm.handle_page_fault(report, zx::Status::ACCESS_DENIED),
                ExceptionResult::Handled
            ));
            {
                let state = mm.state.read();
                let (_, mapping) = state.mappings.get(addr).unwrap();
                assert!(!mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
                assert!(mapping.vmar_flags().contains(MappingFlags::WRITE));
            }
            fill_page(current_task, addr, 'w');
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_memory_is_stable_across_write() {
        spawn_kernel_and_run(async |current_task| {
            let (fd, addr) = map_private_writable_memfd(current_task);
            let file_koid = file_memory_koid(current_task, fd);
            let mm = current_task.mm().unwrap();
            assert!(is_lazy_private_file(&mm, addr));

            // Requesting disallowed permissions fails without promoting the mapping.
            assert_eq!(mm.get_mapping_memory(addr, ProtectionFlags::EXEC), error!(EACCES));
            assert!(is_lazy_private_file(&mm, addr));
            assert_eq!(mapping_memory_koid(&mm, addr), file_koid);

            // Shared futexes are keyed on the memory returned here, so it must not change when
            // the mapping is first written. Getting it moves the mapping onto its copy-on-write
            // child, even for reading, without marking the mapping modified until it is written.
            let (memory, offset) =
                mm.get_mapping_memory(addr, ProtectionFlags::READ).expect("get_mapping_memory");
            assert_eq!(offset, 0);
            assert!(!is_lazy_private_file(&mm, addr));
            assert_ne!(memory.get_koid(), file_koid);
            assert_eq!(memory.get_koid(), mapping_memory_koid(&mm, addr));
            assert!(!mm.state.read().mappings.get(addr).unwrap().1.has_cow_modifications());

            current_task.write_memory(addr, b"futex").unwrap();
            assert!(mm.state.read().mappings.get(addr).unwrap().1.has_cow_modifications());
            let (memory_after_write, _) =
                mm.get_mapping_memory(addr, ProtectionFlags::READ).expect("get_mapping_memory");
            assert_eq!(memory_after_write.get_koid(), memory.get_koid());
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_fork_shares_file_memory() {
        spawn_kernel_and_run(async |current_task| {
            let (fd, addr) = map_private_writable_memfd(current_task);
            let file_koid = file_memory_koid(current_task, fd);
            let writing_child = current_task.clone_task_for_test(0, None);
            let idle_child = current_task.clone_task_for_test(0, None);

            // Forking doesn't clone the memory of the unwritten mapping.
            assert_eq!(mapping_memory_koid(&writing_child.mm().unwrap(), addr), file_koid);
            assert_eq!(mapping_memory_koid(&idle_child.mm().unwrap(), addr), file_koid);
            assert!(is_lazy_private_file(&writing_child.mm().unwrap(), addr));

            // One child writes to its mapping.
            Task::write_memory(&writing_child, addr, b"childmod").unwrap();
            assert_eq!(&Task::read_memory_to_vec(&writing_child, addr, 8).unwrap(), b"childmod");
            assert_ne!(mapping_memory_koid(&writing_child.mm().unwrap(), addr), file_koid);

            // Neither the parent nor the file see the write.
            check_page_eq(current_task, addr, '\0');
            check_file_unmodified(current_task, fd);

            // The parent then writes to its own mapping.
            current_task.write_memory(addr, b"parentmod").unwrap();
            assert_eq!(&current_task.read_memory_to_vec(addr, 9).unwrap(), b"parentmod");

            // The parent's write is isolated from both children and the file.
            assert_eq!(&Task::read_memory_to_vec(&writing_child, addr, 8).unwrap(), b"childmod");
            assert_eq!(Task::read_memory_to_vec(&idle_child, addr, 9).unwrap(), vec![0u8; 9]);
            assert_eq!(mapping_memory_koid(&idle_child.mm().unwrap(), addr), file_koid);
            check_file_unmodified(current_task, fd);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_mlock_moves_shadow_process_pin() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let (fd, addr) = map_private_writable_memfd(current_task);
                let file_koid = file_memory_koid(current_task, fd);
                let mm = current_task.mm().unwrap();

                // A failing mlock (extending past the 3-page mapping into an unmapped gap) must
                // validate the range before promoting the mapping.
                assert_eq!(mm.mlock(current_task, addr, page_size * 4, false), error!(ENOMEM));
                assert!(is_lazy_private_file(&mm, addr));
                assert_eq!(mapping_memory_koid(&mm, addr), file_koid);

                // Locking the mapping moves it onto a child first, so that writing to it later
                // doesn't need to move the pin.
                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                assert!(!is_lazy_private_file(&mm, addr));
                let child_koid = mapping_memory_koid(&mm, addr);
                assert_ne!(child_koid, file_koid);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [child_koid]
                );

                assert_eq!(mm.syscall_write_memory(addr, b"locked"), Ok(6));
                assert_eq!(mapping_memory_koid(&mm, addr), child_koid);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [child_koid]
                );
                check_file_unmodified(current_task, fd);
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_private_writable_file_mapping_write_skips_locked_read_only_neighbor() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let (fd, addr) = map_private_writable_memfd(current_task);
                let second_page = (addr + *PAGE_SIZE).unwrap();
                let third_page = (addr + *PAGE_SIZE * 2).unwrap();
                let file_koid = file_memory_koid(current_task, fd);
                let mm = current_task.mm().unwrap();

                // Split the first page into a locked read-only neighbor that stays backed by the
                // file VMO, and split the third page so that pages 1 and 2 are separate entries.
                mm.protect(current_task, addr, page_size, ProtectionFlags::READ)
                    .expect("protect first page failed");
                mm.mlock(current_task, addr, page_size, false).expect("mlock first page failed");
                mm.protect(current_task, third_page, page_size, ProtectionFlags::READ)
                    .expect("protect third page failed");
                assert!(is_lazy_private_file(&mm, addr));
                assert!(is_lazy_private_file(&mm, second_page));
                assert!(is_lazy_private_file(&mm, third_page));
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [file_koid]
                );

                // Writing to the middle page promotes unlocked neighbors onto a shared child VMO,
                // while leaving the locked read-only first page on the file VMO.
                fill_page(current_task, second_page, 'b');
                assert!(is_lazy_private_file(&mm, addr));
                assert_eq!(mapping_memory_koid(&mm, addr), file_koid);
                assert_eq!(
                    MlockShadowProcess::pinned_vmo_koids(current_task.kernel()),
                    [file_koid]
                );

                assert!(!is_lazy_private_file(&mm, second_page));
                assert!(!is_lazy_private_file(&mm, third_page));
                let child_koid = mapping_memory_koid(&mm, second_page);
                assert_ne!(child_koid, file_koid);
                assert_eq!(mapping_memory_koid(&mm, third_page), child_koid);
                check_file_unmodified(current_task, fd);
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    /// Merges adjacent pinned ranges on the same VMO in `MlockShadowProcess` into sorted
    /// `(vmo_koid, start_offset, end_offset)` tuples.
    fn coalesced_pinned_ranges(kernel: &Kernel) -> Vec<(zx::Koid, u64, u64)> {
        let mut ranges: Vec<(zx::Koid, u64, u64)> = Vec::new();
        for (koid, offset, size) in MlockShadowProcess::pinned_mappings(kernel) {
            let end = offset + size as u64;
            if let Some(last) = ranges.last_mut()
                && last.0 == koid
                && last.2 == offset
            {
                last.2 = end;
            } else {
                ranges.push((koid, offset, end));
            }
        }
        ranges
    }

    /// Reserves 8 pages, leaves the upper 7 pages unmapped, and maps the first page either as
    /// `PROT_READ | PROT_WRITE` private anonymous memory or as page 0 of a 4-page read-only
    /// private memfd.
    fn map_page_with_free_space(current_task: &CurrentTask, file_backed: bool) -> UserAddress {
        let page_size = *PAGE_SIZE as usize;
        let mm = current_task.mm().unwrap();
        let base = do_mmap(
            current_task,
            UserAddress::default(),
            page_size * 8,
            PROT_NONE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            FdNumber::from_raw(-1),
            0,
        )
        .expect("reserve failed");
        mm.unmap((base + page_size).unwrap(), page_size * 7).expect("unmap failed");

        if file_backed {
            let file =
                new_memfd(current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            file.node().truncate(current_task, &file.name.mount, (page_size * 4) as u64).unwrap();
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
            do_mmap(current_task, base, page_size, PROT_READ, MAP_PRIVATE | MAP_FIXED, fd, 0)
                .expect("file mmap failed")
        } else {
            do_mmap(
                current_task,
                base,
                page_size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("anon mmap failed")
        }
    }

    #[test_case(false ; "private_anonymous")]
    #[test_case(true ; "file_backed")]
    #[::fuchsia::test]
    async fn test_mremap_locked_synchronizes_shadow_process_pins(file_backed: bool) {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();

                let addr = map_page_with_free_space(current_task, file_backed);

                let expected_range =
                    |mapped_addr: UserAddress, len: usize| -> (zx::Koid, u64, u64) {
                        let koid = if file_backed {
                            mapping_memory_koid(&mm, mapped_addr)
                        } else {
                            mm.mapping_context.private_anonymous.backing.get_koid()
                        };
                        let offset = if file_backed { 0 } else { mapped_addr.ptr() as u64 };
                        (koid, offset, offset + len as u64)
                    };

                // Initial 1-page mlock.
                mm.mlock(current_task, addr, page_size, false).expect("mlock failed");
                assert_eq!(mm.state.read().mappings.locked_usage, page_size);
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [expected_range(addr, page_size)]
                );

                // In-place grow 1p -> 2p must extend the shadow pin to 2 pages.
                let grown = mm
                    .remap(
                        current_task,
                        addr,
                        page_size,
                        page_size * 2,
                        MremapFlags::empty(),
                        UserAddress::NULL,
                    )
                    .expect("in-place grow failed");
                assert_eq!(grown, addr);
                assert_eq!(mm.state.read().mappings.locked_usage, page_size * 2);
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [expected_range(addr, page_size * 2)]
                );

                // Relocating grow 2p -> 3p must move the shadow pin to the destination offset.
                let moved_target = (addr + page_size * 4).unwrap();
                let moved = mm
                    .remap(
                        current_task,
                        addr,
                        page_size * 2,
                        page_size * 3,
                        MremapFlags::MAYMOVE | MremapFlags::FIXED,
                        moved_target,
                    )
                    .expect("move+grow failed");
                assert_eq!(moved, moved_target);
                assert_eq!(mm.state.read().mappings.locked_usage, page_size * 3);
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [expected_range(moved, page_size * 3)]
                );

                // Shrinking 3p -> 2p must unpin the trailing page and trim the shadow pin.
                let shrunk = mm
                    .remap(
                        current_task,
                        moved,
                        page_size * 3,
                        page_size * 2,
                        MremapFlags::empty(),
                        UserAddress::NULL,
                    )
                    .expect("in-place shrink failed");
                assert_eq!(shrunk, moved);
                assert_eq!(mm.state.read().mappings.locked_usage, page_size * 2);
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [expected_range(moved, page_size * 2)]
                );

                // MREMAP_DONTUNMAP must clear LOCKED and unpin the source, keeping only the
                // destination pinned without doubling locked_usage.
                let dontunmap_dst = mm
                    .remap(
                        current_task,
                        moved,
                        page_size * 2,
                        page_size * 2,
                        MremapFlags::MAYMOVE | MremapFlags::DONTUNMAP,
                        UserAddress::NULL,
                    )
                    .expect("MREMAP_DONTUNMAP failed");
                assert_ne!(dontunmap_dst, moved);
                {
                    let state = mm.state.read();
                    assert_eq!(state.mappings.locked_usage, page_size * 2);
                    assert!(
                        !state
                            .mappings
                            .get(moved)
                            .unwrap()
                            .1
                            .flags()
                            .contains(MappingFlags::LOCKED)
                    );
                    assert!(
                        state
                            .mappings
                            .get(dontunmap_dst)
                            .unwrap()
                            .1
                            .flags()
                            .contains(MappingFlags::LOCKED)
                    );
                }
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [expected_range(dontunmap_dst, page_size * 2)]
                );

                mm.unmap(dontunmap_dst, page_size * 2).expect("unmap dst failed");
                assert_eq!(mm.state.read().mappings.locked_usage, 0);
                assert_eq!(MlockShadowProcess::pinned_mappings(current_task.kernel()), []);
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mremap_locked_shared_copy_pins_both_mappings() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let src = do_mmap(
                    current_task,
                    UserAddress::default(),
                    page_size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
                .expect("shared mmap failed");
                let koid = mapping_memory_koid(&mm, src);

                mm.mlock(current_task, src, page_size, false).expect("mlock failed");
                let copy = mm
                    .remap(current_task, src, 0, page_size, MremapFlags::MAYMOVE, UserAddress::NULL)
                    .expect("shared copy mremap failed");
                assert_ne!(copy, src);
                assert_eq!(mm.state.read().mappings.locked_usage, page_size * 2);
                assert_eq!(
                    MlockShadowProcess::pinned_mappings(current_task.kernel()),
                    [(koid, 0, page_size), (koid, 0, page_size)]
                );

                mm.unmap(copy, page_size).expect("unmap copy failed");
                assert_eq!(mm.state.read().mappings.locked_usage, page_size);
                assert_eq!(
                    MlockShadowProcess::pinned_mappings(current_task.kernel()),
                    [(koid, 0, page_size)]
                );
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mremap_locked_split_in_place_grow_trims_shadow_pin() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let addr = map_page_with_free_space(current_task, false);
                let addr = mm
                    .remap(
                        current_task,
                        addr,
                        page_size,
                        page_size * 2,
                        MremapFlags::empty(),
                        UserAddress::NULL,
                    )
                    .expect("initial grow failed");
                mm.mlock(current_task, addr, page_size * 2, false).expect("mlock failed");

                // Splitting the locked mapping with `mprotect` keeps one merged 2-page shadow pin;
                // growing the second half in-place must trim the surviving first-half pin so
                // unmapping the grown half does not leave the second page pinned.
                mm.protect(current_task, addr, page_size, ProtectionFlags::READ)
                    .expect("protect split failed");
                let second_half = (addr + page_size).unwrap();
                let grown = mm
                    .remap(
                        current_task,
                        second_half,
                        page_size,
                        page_size * 2,
                        MremapFlags::empty(),
                        UserAddress::NULL,
                    )
                    .expect("split in-place grow failed");
                assert_eq!(grown, second_half);

                mm.unmap(second_half, page_size * 2).expect("unmap grown half failed");
                let koid = mm.mapping_context.private_anonymous.backing.get_koid();
                let offset = addr.ptr() as u64;
                assert_eq!(mm.state.read().mappings.locked_usage, page_size);
                assert_eq!(
                    coalesced_pinned_ranges(current_task.kernel()),
                    [(koid, offset, offset + page_size as u64)]
                );
            },
            mlock_features(MlockPinFlavor::ShadowProcess),
        )
        .await;
    }

    struct PagerTestFile(Arc<MemoryObject>);
    impl FileOps for PagerTestFile {
        fileops_impl_memory!(self, &self.0);
        fileops_impl_noop_sync!();
    }

    #[test_case(MAP_PRIVATE)]
    #[test_case(MAP_SHARED)]
    #[::fuchsia::test]
    async fn test_madvise_background_thread_pool(flags: u32) {
        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE;
            let pager = zx::Pager::create(zx::PagerOptions::empty()).unwrap();
            let port = zx::Port::create();
            let vmo = pager.create_vmo(zx::VmoOptions::empty(), &port, 1, page_size).unwrap();
            let child_vmo = vmo.create_child(zx::VmoChildOptions::REFERENCE, 0, 0).unwrap();
            let memory = Arc::new(MemoryObject::from(child_vmo));

            let file =
                anon_test_file(&current_task, Box::new(PagerTestFile(memory)), OpenFlags::RDWR);
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
            let addr = do_mmap(
                &current_task,
                UserAddress::default(),
                page_size as usize,
                PROT_READ | PROT_WRITE,
                flags,
                fd,
                0,
            )
            .unwrap();

            // `madvise(MADV_WILLNEED)` returns immediately while the blocking `PREFETCH` runs on
            // the background thread pool.
            assert_eq!(
                current_task.mm().unwrap().madvise(
                    &current_task,
                    addr,
                    page_size as usize,
                    MADV_WILLNEED
                ),
                Ok(())
            );

            // Wait for the pager request triggered by the background worker's PREFETCH.
            let packet = port.wait(zx::MonotonicInstant::INFINITE).unwrap();
            assert_eq!(packet.key(), 1);

            let aux_vmo = zx::Vmo::create(page_size).unwrap();
            aux_vmo.write(&[0x42; 16], 0).unwrap();
            pager.supply_pages(&vmo, 0..page_size, &aux_vmo, 0).unwrap();

            let read_buf: [u8; 16] = current_task.read_memory_to_array(addr).unwrap();
            assert_eq!(&read_buf, &[0x42; 16]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_linear_scan() {
        use crate::task::KernelFeatures;
        use crate::testing::spawn_kernel_with_features_and_run;

        spawn_kernel_with_features_and_run(
            async |current_task| {
                let mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
                let page_size = *PAGE_SIZE as usize;
                let stats_before = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);

                let insert_lazy_mapping = |lazy_addr: UserAddress| {
                    let lazy_memory = create_anonymous_mapping_memory(page_size as u64).unwrap();
                    let lazy_flags = MappingFlags::from_access_flags_and_options(
                        ProtectionFlags::empty(),
                        MappingOptions::ANONYMOUS,
                    );
                    let lazy_mapping = Mapping::with_name(
                        MappingBacking::Memory(MappingBackingMemory::new(
                            lazy_addr,
                            lazy_memory,
                            0,
                        )),
                        lazy_flags,
                        MappingName::None,
                        MappingMode::Lazy,
                    );
                    let mut state = mm.state.write();
                    state
                        .mappings
                        .insert(lazy_addr..(lazy_addr + page_size).unwrap(), lazy_mapping);
                };

                // 1. Lazy mapping before active mappings (no corresponding Zircon VMAR mapping).
                insert_lazy_mapping((mm.base_addr + 4 * page_size).unwrap());

                // 2. 1-to-1 split: map 3 pages, commit the first page, and split protections on the
                // middle page so both Starnix's RangeMap and Zircon's VMAR have 3 entries.
                let addr_a = (mm.base_addr + 10 * page_size).unwrap();
                assert_eq!(map_memory(&current_task, addr_a, 3 * *PAGE_SIZE), addr_a);
                current_task.write_memory(addr_a, &[1u8; 16]).unwrap();
                mm.protect(
                    &current_task,
                    (addr_a + page_size).unwrap(),
                    page_size,
                    ProtectionFlags::READ,
                )
                .unwrap();

                // 3. Lazy mapping between active mappings.
                insert_lazy_mapping((mm.base_addr + 14 * page_size).unwrap());

                // 4. N-to-1 split (2 Starnix RangeMap entries -> 1 Zircon VMAR mapping): map 2 pages,
                // commit the second page, and name only the first page in Starnix.
                let addr_b = (mm.base_addr + 16 * page_size).unwrap();
                assert_eq!(map_memory(&current_task, addr_b, 2 * *PAGE_SIZE), addr_b);
                current_task.write_memory((addr_b + page_size).unwrap(), &[2u8; 16]).unwrap();
                mm.set_mapping_name(addr_b, page_size, Some("first_half".into())).unwrap();

                // 5. 1-to-N split (1 Starnix RangeMap entry -> 2 Zircon VMAR mappings): map 2 pages,
                // commit the first page, and split protections on the first page directly in user_vmar.
                let addr_c = (mm.base_addr + 20 * page_size).unwrap();
                assert_eq!(map_memory(&current_task, addr_c, 2 * *PAGE_SIZE), addr_c);
                current_task.write_memory(addr_c, &[3u8; 16]).unwrap();
                // SAFETY: This is safe because it's performed on the restricted vmar.
                unsafe {
                    mm.mapping_context.user_vmar.protect(
                        addr_c.ptr(),
                        page_size,
                        zx::VmarFlags::PERM_READ,
                    )
                }
                .unwrap();

                // 6. Lazy mapping after active mappings.
                insert_lazy_mapping((mm.base_addr + 24 * page_size).unwrap());

                let stats_after = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);
                // 7 pages of active mappings (3 + 2 + 2) plus 3 single-page lazy mappings.
                assert_eq!(stats_after.vm_size - stats_before.vm_size, 10 * page_size);
                assert_eq!(stats_after.vm_rss - stats_before.vm_rss, 3 * page_size);
                assert_eq!(stats_after.rss_anonymous - stats_before.rss_anonymous, 3 * page_size);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_ttl_depends_on_mode_and_reader() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let other = current_task.clone_task_for_test(0, None);
                let addr = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
                current_task.write_memory(addr, &[1u8; 8]).unwrap();

                // A resident size the live walk cannot produce: only one of the two pages is
                // resident, and the cache is only used while `vm_rss <= vm_size`, so use
                // `vm_size`. Entries are older than `STATS_CACHE_TTL` but younger than
                // `OTHER_READER_STATS_CACHE_TTL`.
                let synthetic_rss =
                    mm.get_stats(&current_task, StatsCacheMode::BypassForSelf).vm_size;
                assert!(synthetic_rss > page_size);
                let age = STATS_CACHE_TTL + zx::MonotonicDuration::from_millis(100);
                let (this, other): (&CurrentTask, &CurrentTask) = (&current_task, &other);

                for (mode, reader, is_self, want_cached) in [
                    (StatsCacheMode::AllowCached, this, true, false),
                    (StatsCacheMode::AllowCached, other, false, false),
                    (StatsCacheMode::AllowStaleForOthers, this, true, false),
                    (StatsCacheMode::AllowStaleForOthers, other, false, true),
                    (StatsCacheMode::BypassForSelf, this, true, false),
                    (StatsCacheMode::BypassForSelf, other, false, false),
                ] {
                    *mm.cached_stats.lock() = Some((
                        zx::MonotonicInstant::get() - age,
                        MemoryStats { vm_rss: synthetic_rss, ..Default::default() },
                    ));
                    let vm_rss = mm.get_stats(reader, mode).vm_rss;
                    assert_eq!(
                        vm_rss == synthetic_rss,
                        want_cached,
                        "{mode:?}, self-read {is_self}: vm_rss {vm_rss}, cached {synthetic_rss}"
                    );
                }
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_caching() {
        use crate::task::KernelFeatures;
        use crate::testing::spawn_kernel_with_features_and_run;

        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let reader = current_task.clone_task_for_test(0, None);
                assert!(mm.cached_stats.lock().is_none());

                // 1. Natural cache population on a non-self get_stats call.
                let addr1 = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
                current_task.write_memory(addr1, &[42u8; 8]).unwrap();

                let initial_stats = mm.get_stats(&reader, StatsCacheMode::AllowCached);
                assert!(mm.cached_stats.lock().is_some());
                assert!(initial_stats.vm_size >= 2 * page_size);
                assert!(initial_stats.vm_rss >= page_size);

                // Use an injected negative timestamp for deterministic within-TTL cache-hit checks
                // so the test cannot flake even under >2s scheduler preemption, while keeping
                // `timestamp <= MonotonicInstant::get()` (`get_stats_locked_at` rejects `now < timestamp`).
                let fake_ts = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);
                let hit_now = fake_ts + zx::MonotonicDuration::from_millis(500);
                mm.cached_stats.lock().as_mut().unwrap().0 = fake_ts;

                // Commit the second page of addr1 in-place (without changing mappings.generation)
                // and verify a subsequent read within the TTL hits the cache.
                current_task.write_memory((addr1 + page_size).unwrap(), &[1u8; 8]).unwrap();

                let cached_hit = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    hit_now,
                );
                assert_eq!(
                    (cached_hit.vm_size, cached_hit.vm_rss),
                    (initial_stats.vm_size, initial_stats.vm_rss)
                );

                // 2. Cache expiration once now - timestamp >= STATS_CACHE_TTL, O(1) vm_size and
                // vm_stack updates across non-POPULATE VMA churn within the TTL, and immediate
                // invalidation on MAP_POPULATE.
                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::get()
                        - STATS_CACHE_TTL
                        - zx::MonotonicDuration::from_millis(1),
                    initial_stats,
                ));
                let expired_stats = mm.get_stats(&reader, StatsCacheMode::AllowCached);
                assert_eq!(expired_stats.vm_size, initial_stats.vm_size);
                assert_eq!(expired_stats.vm_rss - initial_stats.vm_rss, page_size);
                mm.cached_stats.lock().as_mut().unwrap().0 = fake_ts;

                let addr2 = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
                current_task.write_memory(addr2, &[1u8; 8]).unwrap();
                current_task.write_memory((addr2 + page_size).unwrap(), &[2u8; 8]).unwrap();
                let stack_addr = map_memory_growsdown(&current_task, *PAGE_SIZE);

                // Within the TTL, non-POPULATE VMA churn updates vm_size and vm_stack in O(1)
                // without walking Zircon mappings (so vm_rss remains the cached value).
                let churn_cached_stats = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    hit_now,
                );
                assert_eq!(churn_cached_stats.vm_size - initial_stats.vm_size, 3 * page_size);
                assert_eq!(churn_cached_stats.vm_stack - initial_stats.vm_stack, page_size);
                assert_eq!(churn_cached_stats.vm_rss, expired_stats.vm_rss);

                mm.unmap(stack_addr, page_size).unwrap();
                let unmapped_stack_stats = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    hit_now,
                );
                assert_eq!(unmapped_stack_stats.vm_size - initial_stats.vm_size, 2 * page_size);
                assert_eq!(unmapped_stack_stats.vm_stack, initial_stats.vm_stack);
                assert_eq!(unmapped_stack_stats.vm_rss, expired_stats.vm_rss);

                // MappingOptions::POPULATE with PROT_NONE does not commit pages or invalidate
                // cached_stats.
                let prot_none_populated = mm
                    .map_anonymous(
                        DesiredAddress::Any,
                        page_size,
                        ProtectionFlags::empty(),
                        MappingOptions::ANONYMOUS | MappingOptions::POPULATE,
                        MappingName::None,
                    )
                    .unwrap();
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(fake_ts));
                mm.unmap(prot_none_populated, page_size).unwrap();

                // Accessible MappingOptions::POPULATE invalidates cached_stats so an immediate
                // AllowCached read reflects all newly committed pages; unmapping a large populated
                // region that reduces total_usage below the cached vm_rss bypasses the stale cache.
                let bulk_populated_len = initial_stats.vm_size + 8 * page_size;
                let bulk_populated_addr = mm
                    .map_anonymous(
                        DesiredAddress::Any,
                        bulk_populated_len,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        MappingOptions::ANONYMOUS | MappingOptions::POPULATE,
                        MappingName::None,
                    )
                    .unwrap();
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, _)| ts),
                    Some(zx::MonotonicInstant::INFINITE_PAST)
                );
                let bulk_populated_stats = mm.get_stats(&current_task, StatsCacheMode::AllowCached);
                assert_eq!(
                    bulk_populated_stats.vm_rss - initial_stats.vm_rss,
                    3 * page_size + bulk_populated_len
                );
                mm.cached_stats.lock().as_mut().unwrap().0 = fake_ts;
                mm.unmap(bulk_populated_addr, bulk_populated_len).unwrap();
                let after_bulk_unmap_stats = mm.get_stats_locked_at(
                    &current_task,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    hit_now,
                );
                assert_eq!(after_bulk_unmap_stats.vm_rss - initial_stats.vm_rss, 3 * page_size);

                let _populated_addr = mm
                    .map_anonymous(
                        DesiredAddress::Any,
                        page_size,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        MappingOptions::ANONYMOUS | MappingOptions::POPULATE,
                        MappingName::None,
                    )
                    .unwrap();
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, _)| ts),
                    Some(zx::MonotonicInstant::INFINITE_PAST)
                );

                let refreshed_stats = mm.get_stats(&reader, StatsCacheMode::AllowCached);
                assert_eq!(refreshed_stats.vm_size - initial_stats.vm_size, 3 * page_size);
                assert_eq!(refreshed_stats.vm_rss - initial_stats.vm_rss, 4 * page_size);

                // 3. Kernel thread (mm() == Err, is_self_read == false) uses cached_stats, whereas a
                // CLONE_VM sibling thread (is_self_read == true) bypasses stale cached_stats when
                // StatsCacheMode::BypassForSelf is requested.
                let sibling = current_task.clone_task_for_test(
                    (starnix_uapi::CLONE_THREAD
                        | starnix_uapi::CLONE_VM
                        | starnix_uapi::CLONE_SIGHAND) as u64,
                    None,
                );
                assert!(Arc::ptr_eq(&sibling.mm().unwrap(), &mm));

                let synthetic_cached_rss = refreshed_stats.vm_size;
                *mm.cached_stats.lock() = Some((
                    fake_ts,
                    MemoryStats { vm_rss: synthetic_cached_rss, ..Default::default() },
                ));

                let (kthread_result_fn, req) =
                    crate::task::dynamic_thread_spawner::SpawnRequestBuilder::new()
                        .with_sync_closure({
                            let mm = Arc::clone(&mm);
                            move |kthread| {
                                assert!(kthread.mm().is_err());
                                mm.get_stats_locked_at(
                                    kthread,
                                    mm.state.read(),
                                    StatsCacheMode::BypassForSelf,
                                    hit_now,
                                )
                            }
                        })
                        .build_with_sync_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(req);
                let kthread_stats = kthread_result_fn().expect("kthread get_stats");
                assert_eq!(
                    (kthread_stats.vm_size, kthread_stats.vm_rss),
                    (refreshed_stats.vm_size, synthetic_cached_rss)
                );

                let sibling_cached = mm.get_stats_locked_at(
                    &sibling,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    hit_now,
                );
                assert_eq!(
                    (sibling_cached.vm_size, sibling_cached.vm_rss),
                    (refreshed_stats.vm_size, synthetic_cached_rss)
                );
                let sibling_stats = mm.get_stats(&sibling, StatsCacheMode::BypassForSelf);
                assert_eq!(
                    (sibling_stats.vm_size, sibling_stats.vm_rss),
                    (refreshed_stats.vm_size, refreshed_stats.vm_rss)
                );

                // Calling `get_stats_locked_at` with `now < cached_ts` must NOT false-hit via
                // negative saturating `zx::Duration` subtraction, and must NOT overwrite the
                // strictly newer valid cached entry with the older `fake_ts`.
                *mm.cached_stats.lock() =
                    Some((hit_now, MemoryStats { vm_rss: 123, ..Default::default() }));
                let earlier_now_stats = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    fake_ts,
                );
                assert_ne!(earlier_now_stats.vm_rss, 123);
                assert!(earlier_now_stats.vm_rss >= refreshed_stats.vm_rss);
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, s)| (ts, s.vm_rss)),
                    Some((hit_now, 123))
                );

                // An INFINITE_PAST cache entry must be treated as expired even if `now` is also
                // INFINITE_PAST, and a miss at `INFINITE_PAST` must not store `INFINITE_PAST`.
                *mm.cached_stats.lock() = None;
                let inf_past_miss = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    zx::MonotonicInstant::INFINITE_PAST,
                );
                assert!(inf_past_miss.vm_rss >= refreshed_stats.vm_rss);
                assert!(mm.cached_stats.lock().is_none());

                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::INFINITE_PAST,
                    MemoryStats { vm_rss: 123, ..Default::default() },
                ));
                let inf_past_stats = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    zx::MonotonicInstant::INFINITE_PAST,
                );
                assert_ne!(inf_past_stats.vm_rss, 123);
                assert!(inf_past_stats.vm_rss >= refreshed_stats.vm_rss);

                // Calling `get_stats_locked_at` with a future timestamp clamps `now` to
                // `MonotonicInstant::get()` instead of caching a future timestamp. This also
                // repopulates `cached_stats` with a valid timestamp before the `madvise` check.
                let future_now = zx::MonotonicInstant::get() + zx::MonotonicDuration::from_hours(1);
                let clamped_stats = mm.get_stats_locked_at(
                    &reader,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    future_now,
                );
                assert!(clamped_stats.vm_rss >= refreshed_stats.vm_rss);
                let after_clamped_now = zx::MonotonicInstant::get();
                assert!(mm.cached_stats.lock().is_some_and(|(ts, _)| {
                    ts != zx::MonotonicInstant::INFINITE_PAST && ts <= after_clamped_now
                }));

                // 4. `madvise(MADV_DONTNEED | MADV_FREE)` preserves `cached_stats` so allocator
                // and thread-stack reclaim do not force VMAR walks; `mrelease()` clears
                // `cached_stats` to `None`.
                let pre_madvise_ts = mm.cached_stats.lock().as_ref().map(|c| c.0);
                assert!(pre_madvise_ts.is_some_and(|ts| ts != zx::MonotonicInstant::INFINITE_PAST));
                mm.madvise(&current_task, addr2, page_size, starnix_uapi::MADV_DONTNEED).unwrap();
                assert_eq!(mm.cached_stats.lock().as_ref().map(|c| c.0), pre_madvise_ts);
                mm.madvise(
                    &current_task,
                    (addr2 + page_size).unwrap(),
                    page_size,
                    starnix_uapi::MADV_FREE,
                )
                .unwrap();
                assert_eq!(mm.cached_stats.lock().as_ref().map(|c| c.0), pre_madvise_ts);

                let pre_release_stats = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);
                mm.mrelease().unwrap();
                assert!(mm.cached_stats.lock().is_none());
                let post_release_stats = mm.get_stats(&reader, StatsCacheMode::AllowCached);
                assert_eq!(post_release_stats.vm_size, refreshed_stats.vm_size);
                assert!(post_release_stats.vm_rss + 3 * page_size <= pre_release_stats.vm_rss);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    fn test_seed_child_cached_stats() {
        let now = zx::MonotonicInstant::get();
        let large = MIN_FORK_SEED_TOTAL_USAGE;
        let stats = MemoryStats { vm_rss: 4096, rss_locked: 4096, ..Default::default() };

        // Small children and parents without an entry are not seeded.
        assert!(seed_child_cached_stats(Some((now, stats)), large - 1, now).is_none());
        assert!(seed_child_cached_stats(None, large, now).is_none());
        // Nor are entries that `get_stats` would not use.
        let expired = now - OTHER_READER_STATS_CACHE_TTL;
        assert!(seed_child_cached_stats(Some((expired, stats)), large, now).is_none());
        assert!(
            seed_child_cached_stats(Some((zx::MonotonicInstant::INFINITE_PAST, stats)), large, now)
                .is_none()
        );
        assert!(
            seed_child_cached_stats(
                Some((zx::MonotonicInstant::INFINITE_PAST, stats)),
                large,
                zx::MonotonicInstant::INFINITE_PAST,
            )
            .is_none()
        );
        let future = now + zx::MonotonicDuration::from_seconds(1);
        assert!(seed_child_cached_stats(Some((future, stats)), large, now).is_none());
        let too_resident = MemoryStats { vm_rss: large + 1, ..stats };
        assert!(seed_child_cached_stats(Some((now, too_resident)), large, now).is_none());

        // A fresh entry is backdated past the self-read TTL, without locked memory.
        let (timestamp, seeded) = seed_child_cached_stats(Some((now, stats)), large, now).unwrap();
        assert_eq!(timestamp, now - STATS_CACHE_TTL);
        assert_eq!((seeded.vm_rss, seeded.rss_locked), (4096, 0));
        // An entry older than the backdating target keeps its timestamp, so fork chains cannot
        // extend it.
        let older = now - STATS_CACHE_TTL - zx::MonotonicDuration::from_seconds(1);
        let (timestamp, _) = seed_child_cached_stats(Some((older, stats)), large, now).unwrap();
        assert_eq!(timestamp, older);
    }

    #[::fuchsia::test]
    async fn test_snapshot_of_seeds_cached_stats_for_other_readers() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                let addr = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
                current_task.write_memory(addr, &[7u8; 8]).unwrap();
                let parent_stats = MemoryStats {
                    vm_rss: 2 * page_size,
                    rss_locked: page_size,
                    ..Default::default()
                };
                *mm.cached_stats.lock() = Some((zx::MonotonicInstant::get(), parent_stats));

                let small_child = current_task.clone_task_for_test(0, None);
                assert!(small_child.mm().unwrap().cached_stats.lock().is_none());

                let _reservation = mm
                    .map_anonymous(
                        DesiredAddress::Any,
                        MIN_FORK_SEED_TOTAL_USAGE,
                        ProtectionFlags::empty(),
                        MappingOptions::ANONYMOUS,
                        MappingName::None,
                    )
                    .unwrap();
                let large_child = current_task.clone_task_for_test(0, None);
                let child_mm = large_child.mm().unwrap();

                // Other processes reading `/proc/<pid>/{stat,status}` get the parent's resident
                // stats.
                let other_stats =
                    child_mm.get_stats(&current_task, StatsCacheMode::AllowStaleForOthers);
                assert_eq!(other_stats.vm_rss, 2 * page_size);
                // Memory locks are not inherited, so the seed drops `rss_locked` and stays usable.
                assert_eq!(other_stats.rss_locked, 0);

                // The child itself gets live stats. Its forked mappings are not yet in its VMAR.
                let self_stats =
                    child_mm.get_stats(&large_child, StatsCacheMode::AllowStaleForOthers);
                assert_eq!(self_stats.vm_rss, 0);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_without_map_info_cache() {
        use crate::task::KernelFeatures;
        use crate::testing::spawn_kernel_with_features_and_run;

        spawn_kernel_with_features_and_run(
            async |current_task| {
                let mm = current_task.mm().unwrap();
                let page_size = *PAGE_SIZE as usize;
                let _addr = mm
                    .map_anonymous(
                        DesiredAddress::Any,
                        page_size,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        MappingOptions::ANONYMOUS | MappingOptions::POPULATE,
                        MappingName::None,
                    )
                    .unwrap();

                let stats = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);
                assert!(stats.vm_size >= page_size);
                assert!(stats.vm_rss >= page_size);
            },
            KernelFeatures { cached_zx_map_info_bytes: 0, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_skips_untracked_zircon_mappings() {
        use crate::task::KernelFeatures;
        use crate::testing::spawn_kernel_with_features_and_run;

        spawn_kernel_with_features_and_run(
            async |current_task| {
                let mm = current_task.mm().unwrap();
                let page_size = *PAGE_SIZE as usize;
                let stats_before = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);

                // Map and commit a tracked page before and after the untracked one below, so that
                // matching the Zircon mappings against the snapshot has to skip the untracked
                // mapping and still attribute the tracked mapping after it.
                let addr_before = (mm.base_addr + 30 * page_size).unwrap();
                let addr_after = (mm.base_addr + 34 * page_size).unwrap();
                for addr in [addr_before, addr_after] {
                    assert_eq!(map_memory(&current_task, addr, *PAGE_SIZE), addr);
                    current_task.write_memory(addr, &[1u8; 16]).unwrap();
                }

                // `get_stats` walks the Zircon mappings without holding the state lock, so it can
                // find Zircon mappings that are missing from its snapshot of the mappings, e.g. if
                // they were created during the walk. Simulate this with a committed page that is
                // mapped directly in the user VMAR, without a corresponding Starnix mapping.
                let vmo = zx::Vmo::create(page_size as u64).unwrap();
                vmo.write(&[1u8; 16], 0).unwrap();
                let untracked_addr = mm
                    .mapping_context
                    .user_vmar
                    .map(
                        32 * page_size,
                        &vmo,
                        0,
                        page_size,
                        zx::VmarFlags::SPECIFIC | zx::VmarFlags::PERM_READ,
                    )
                    .unwrap();

                // Only the two tracked pages are counted.
                let stats_after = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);
                assert_eq!(stats_after.vm_size - stats_before.vm_size, 2 * page_size);
                assert_eq!(stats_after.vm_rss - stats_before.vm_rss, 2 * page_size);
                assert_eq!(stats_after.rss_anonymous - stats_before.rss_anonymous, 2 * page_size);

                // SAFETY: This only unmaps the page mapped above, which Starnix does not track.
                unsafe { mm.mapping_context.user_vmar.unmap(untracked_addr, page_size) }.unwrap();
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_stats_clamps_rss_to_vm_size() {
        use crate::task::KernelFeatures;
        use crate::testing::spawn_kernel_with_features_and_run;

        spawn_kernel_with_features_and_run(
            async |current_task| {
                let mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
                let page_size = *PAGE_SIZE as usize;
                let stats_before = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);

                // Simulate a mapping that grew after `get_stats` took its snapshot of the
                // mappings: Starnix tracks a single page at `addr`, but Zircon maps more committed
                // bytes there than the snapshot accounts for in total.
                let addr = (mm.base_addr + 32 * page_size).unwrap();
                let zx_len = stats_before.vm_size + 2 * page_size;
                let vmo = zx::Vmo::create(zx_len as u64).unwrap();
                vmo.write(&vec![1u8; zx_len], 0).unwrap();
                let zx_addr = mm
                    .mapping_context
                    .user_vmar
                    .map(
                        32 * page_size,
                        &vmo,
                        0,
                        zx_len,
                        zx::VmarFlags::SPECIFIC | zx::VmarFlags::PERM_READ,
                    )
                    .unwrap();
                let mapping = Mapping::with_name(
                    MappingBacking::Memory(MappingBackingMemory::new(
                        addr,
                        create_anonymous_mapping_memory(page_size as u64).unwrap(),
                        0,
                    )),
                    MappingFlags::from_access_flags_and_options(
                        ProtectionFlags::READ,
                        MappingOptions::ANONYMOUS,
                    ),
                    MappingName::None,
                    MappingMode::Lazy,
                );
                mm.state.write().mappings.insert(addr..(addr + page_size).unwrap(), mapping);

                let stats = mm.get_stats(&current_task, StatsCacheMode::BypassForSelf);
                assert_eq!(stats.vm_size, stats_before.vm_size + page_size);
                assert_eq!(stats.vm_rss, stats.vm_size);
                assert_eq!(stats.rss_anonymous, stats.vm_rss);

                // SAFETY: This only unmaps the memory mapped above directly in the user VMAR.
                unsafe { mm.mapping_context.user_vmar.unmap(zx_addr, zx_len) }.unwrap();
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_materialize_all_lazy_mappings_for_stats_invalidates_cached_stats() {
        spawn_kernel_and_run(async |current_task| {
            let mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
            let page_size = *PAGE_SIZE as usize;

            let memory = create_anonymous_mapping_memory(page_size as u64).unwrap();
            memory.write(&[0x42; 16], 0).unwrap();
            let addr = (mm.base_addr + 8 * page_size).unwrap();
            let mapping = Mapping::with_name(
                MappingBacking::Memory(MappingBackingMemory::new(addr, memory, 0)),
                MappingFlags::from_access_flags_and_options(
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                ),
                MappingName::None,
                MappingMode::Lazy,
            );
            mm.state.write().mappings.insert(addr..(addr + page_size).unwrap(), mapping);

            // Before materializing lazy mappings, `get_stats` caches `vm_rss == 0`.
            let before = mm.get_stats(current_task, StatsCacheMode::BypassForSelf);
            assert_eq!(before.vm_rss, 0);
            assert!(mm.cached_stats.lock().is_some());

            // `materialize_all_lazy_mappings_for_stats()` materializes the mapping and expires
            // `cached_stats` so a cached read immediately observes the newly mapped resident page.
            mm.materialize_all_lazy_mappings_for_stats()
                .expect("materialize_all_lazy_mappings_for_stats");
            assert_eq!(
                mm.cached_stats.lock().map(|(ts, _)| ts),
                Some(zx::MonotonicInstant::INFINITE_PAST)
            );
            let after = mm.get_stats(current_task, StatsCacheMode::AllowCached);
            assert!(after.vm_rss >= page_size);
            let cached_ts = mm.cached_stats.lock().map(|(ts, _)| ts);
            assert!(cached_ts.is_some_and(|ts| ts != zx::MonotonicInstant::INFINITE_PAST));

            // A second call when no lazy mappings remain takes the no-op fast path and leaves
            // `cached_stats` valid.
            mm.materialize_all_lazy_mappings_for_stats()
                .expect("no-op materialize_all_lazy_mappings_for_stats");
            assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), cached_ts);

            // Single-range fault/usercopy materialization leaves `cached_stats` valid.
            let memory2 = create_anonymous_mapping_memory(page_size as u64).unwrap();
            memory2.write(&[0x43; 16], 0).unwrap();
            let addr2 = (mm.base_addr + 12 * page_size).unwrap();
            let mapping2 = Mapping::with_name(
                MappingBacking::Memory(MappingBackingMemory::new(addr2, memory2, 0)),
                MappingFlags::from_access_flags_and_options(
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                ),
                MappingName::None,
                MappingMode::Lazy,
            );
            mm.state.write().mappings.insert(addr2..(addr2 + page_size).unwrap(), mapping2);
            assert_eq!(mm.ensure_range_mapped_in_user_vmar(addr2, Some(page_size)), Ok(true));
            assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), cached_ts);

            // A writable unmodified `LAZY_PRIVATE_FILE` mapping inherited as `MappingMode::Lazy`
            // across `fork()` must materialize as `MappingMode::Eager` without being CoW-promoted
            // onto a child VMO.
            let file = new_memfd(
                current_task,
                b"lazy_private_file_stats".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .unwrap();
            file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE).unwrap();
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();
            let file_addr = do_mmap(
                current_task,
                UserAddress::default(),
                page_size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE,
                fd,
                0,
            )
            .expect("mmap private file");
            let child = current_task.clone_task_for_test(0, None);
            let child_mm = child.mm().unwrap();
            let orig_koid = {
                let state = child_mm.state.read();
                let (_, m) = state.mappings.get(file_addr).expect("lazy private file present");
                assert_eq!(m.mapping_mode(), MappingMode::Lazy);
                assert!(m.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
                assert!(m.is_unmodified_private_file());
                state
                    .get_mapping_backing(m)
                    .as_memory()
                    .expect("memory backing")
                    .memory()
                    .get_koid()
            };
            child_mm
                .materialize_all_lazy_mappings_for_stats()
                .expect("materialize child lazy mappings");
            {
                let state = child_mm.state.read();
                let (_, m) = state.mappings.get(file_addr).expect("eager private file present");
                assert_eq!(m.mapping_mode(), MappingMode::Eager);
                assert!(m.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
                assert!(m.is_unmodified_private_file());
                assert_eq!(
                    state
                        .get_mapping_backing(m)
                        .as_memory()
                        .expect("memory backing")
                        .memory()
                        .get_koid(),
                    orig_koid,
                );
            }
            drop(child);

            // A torn-down `MemoryManager` has its mappings cleared by `exec_internal`, so
            // `materialize_all_lazy_mappings_for_stats()` returns `Ok(())` without touching the
            // destroyed VMAR.
            let _replacement_mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
            assert!(mm.is_torn_down());
            mm.materialize_all_lazy_mappings_for_stats()
                .expect("torn-down materialize_all_lazy_mappings_for_stats");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_lazy_memory_mapping_coalescing() {
        spawn_kernel_and_run(async |current_task| {
            let mm = MemoryManager::enable_lazy_mappings_for_test(current_task);
            let page_size = *PAGE_SIZE as usize;

            let memory1 = create_anonymous_mapping_memory(4 * *PAGE_SIZE).unwrap();
            memory1.write(&[0x11; 4], 0).unwrap();
            memory1.write(&[0x22; 4], page_size as u64).unwrap();
            memory1.write(&[0x33; 4], 2 * page_size as u64).unwrap();
            memory1.write(&[0x44; 4], 3 * page_size as u64).unwrap();

            let rw_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
            );
            let r_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::SHARED,
            );

            let base = (mm.base_addr + 4 * page_size).unwrap();
            let insert_lazy_memory = |addr: UserAddress,
                                      memory: Arc<MemoryObject>,
                                      offset: u64,
                                      flags: MappingFlags,
                                      name: &'static str| {
                let mapping = Mapping::with_name(
                    MappingBacking::Memory(MappingBackingMemory::new(addr, memory, offset)),
                    flags,
                    MappingName::Vma(name.into()),
                    MappingMode::Lazy,
                );
                let mut state = mm.state.write();
                state.mappings.insert(addr..(addr + page_size).unwrap(), mapping);
            };
            let vmar_mappings_in =
                |target_mm: &MemoryManager, range: Range<UserAddress>| -> Vec<_> {
                    target_mm
                        .mapping_context
                        .user_vmar
                        .maps_vec()
                        .unwrap()
                        .into_iter()
                        .filter(|info| {
                            info.details().as_mapping().is_some()
                                && info.base < range.end.ptr()
                                && info.base + info.size > range.start.ptr()
                        })
                        .collect()
                };

            // 1. Insert 3 contiguous lazy MappingBacking::Memory entries sharing `memory1` with
            // contiguous offsets and matching access flags, separated in RangeMap only by name.
            insert_lazy_memory(base, Arc::clone(&memory1), 0, rw_flags, "vma_a");
            insert_lazy_memory(
                (base + page_size).unwrap(),
                Arc::clone(&memory1),
                page_size as u64,
                rw_flags,
                "vma_b",
            );
            insert_lazy_memory(
                (base + 2 * page_size).unwrap(),
                Arc::clone(&memory1),
                2 * page_size as u64,
                rw_flags,
                "vma_c",
            );

            let end3 = (base + 3 * page_size).unwrap();
            assert_eq!(mm.state.read().mappings.range(base..end3).count(), 3);
            assert!(vmar_mappings_in(&mm, base..end3).is_empty());

            // Faulting on `base` batch-materializes all 3 lazy entries into a single Zircon VMAR
            // mapping covering `[base, base + 3 * page_size)`.
            assert_eq!(current_task.read_memory_to_array::<4>(base).unwrap(), [0x11; 4]);
            assert_eq!(
                current_task.read_memory_to_array::<4>((base + page_size).unwrap()).unwrap(),
                [0x22; 4]
            );
            assert_eq!(
                current_task.read_memory_to_array::<4>((base + 2 * page_size).unwrap()).unwrap(),
                [0x33; 4]
            );

            {
                let state = mm.state.read();
                let entries: Vec<_> = state.mappings.range(base..end3).collect();
                assert_eq!(entries.len(), 3);
                for (_, m) in entries {
                    assert_eq!(m.mapping_mode(), MappingMode::Eager);
                }
            }

            let maps_after = vmar_mappings_in(&mm, base..end3);
            assert_eq!(maps_after.len(), 1);
            assert_eq!(maps_after[0].base, base.ptr());
            assert_eq!(maps_after[0].size, 3 * page_size);
            let map_details = maps_after[0].details();
            let details = map_details.as_mapping().unwrap();
            assert_eq!(details.vmo_koid, memory1.get_koid());
            assert_eq!(details.vmo_offset, 0);

            // 2. Insert a 4th contiguous lazy entry matching the 3rd entry's backing, flags, and
            // name ("vma_c"). Once faulted in to MappingMode::Eager, RangeMap merges the 3rd and
            // 4th entries into a single RangeMap entry covering `[base + 2 * page_size, base + 4 * page_size)`.
            let end4 = (base + 4 * page_size).unwrap();
            insert_lazy_memory(end3, Arc::clone(&memory1), 3 * page_size as u64, rw_flags, "vma_c");
            assert_eq!(mm.state.read().mappings.range(base..end4).count(), 4);

            assert_eq!(current_task.read_memory_to_array::<4>(end3).unwrap(), [0x44; 4]);
            {
                let state = mm.state.read();
                let entries: Vec<_> = state.mappings.range(base..end4).collect();
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[2].0, &((base + 2 * page_size).unwrap()..end4));
                assert_eq!(entries[2].1.mapping_mode(), MappingMode::Eager);
            }

            // 3. Verify that adjacent lazy MappingBacking::Memory entries with non-contiguous VMO
            // offsets, different access flags, or different MemoryObjects do NOT coalesce into a
            // single Zircon VMAR mapping.
            let memory2 = create_anonymous_mapping_memory(*PAGE_SIZE).unwrap();
            memory2.write(&[0x55; 4], 0).unwrap();

            let base2 = (mm.base_addr + 16 * page_size).unwrap();
            let end2 = (base2 + 4 * page_size).unwrap();
            insert_lazy_memory(base2, Arc::clone(&memory1), 0, rw_flags, "nc_0");
            insert_lazy_memory(
                (base2 + page_size).unwrap(),
                Arc::clone(&memory1),
                2 * page_size as u64,
                rw_flags,
                "nc_1",
            );
            insert_lazy_memory(
                (base2 + 2 * page_size).unwrap(),
                Arc::clone(&memory1),
                3 * page_size as u64,
                r_flags,
                "nc_2",
            );
            insert_lazy_memory(
                (base2 + 3 * page_size).unwrap(),
                Arc::clone(&memory2),
                0,
                r_flags,
                "nc_3",
            );

            assert_eq!(current_task.read_memory_to_array::<4>(base2).unwrap(), [0x11; 4]);
            assert_eq!(
                current_task.read_memory_to_array::<4>((base2 + page_size).unwrap()).unwrap(),
                [0x33; 4]
            );
            assert_eq!(
                current_task.read_memory_to_array::<4>((base2 + 2 * page_size).unwrap()).unwrap(),
                [0x44; 4]
            );
            assert_eq!(
                current_task.read_memory_to_array::<4>((base2 + 3 * page_size).unwrap()).unwrap(),
                [0x55; 4]
            );

            let nc_maps = vmar_mappings_in(&mm, base2..end2);
            assert_eq!(nc_maps.len(), 4);
            assert_eq!(nc_maps[0].details().as_mapping().unwrap().vmo_offset, 0);
            assert_eq!(nc_maps[1].details().as_mapping().unwrap().vmo_offset, 2 * page_size as u64);
            assert_eq!(nc_maps[2].details().as_mapping().unwrap().vmo_offset, 3 * page_size as u64);
            assert_eq!(nc_maps[3].details().as_mapping().unwrap().vmo_koid, memory2.get_koid());

            // 4. Fork via `clone_task_for_test` (`snapshot_of`) and verify:
            //    (a) Forked `MappingMode::Lazy` `MappingBacking::Memory` entries coalesce into a
            //        single Zircon VMAR mapping in the child on fault-in.
            //    (b) Write-faulting across two adjacent `MappingMode::Lazy` private file mappings
            //        where `set_private_file_cow_modified` merges them while still `Lazy` refreshes
            //        and deduplicates `ranges_to_update` cleanly.
            let file =
                new_memfd(&current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            let file_mapping = file.to_mapping(None).expect("to_mapping");
            let private_mem = create_anonymous_mapping_memory(2 * *PAGE_SIZE).unwrap();
            let private_file_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::empty(),
            );
            let base3 = (mm.base_addr + 24 * page_size).unwrap();
            let end3_priv = (base3 + 2 * page_size).unwrap();
            {
                let mut state = mm.state.write();
                let backing0 = MappingBackingMemory::new(base3, Arc::clone(&private_mem), 0);
                state.mappings.insert(
                    base3..(base3 + page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::Memory(backing0),
                        private_file_flags,
                        MappingName::File(Arc::clone(&file_mapping)),
                        MappingMode::Lazy,
                    ),
                );
                let mut backing1 = MappingBackingMemory::new(
                    (base3 + page_size).unwrap(),
                    Arc::clone(&private_mem),
                    page_size as u64,
                );
                backing1.set_cow_modified();
                state.mappings.insert(
                    (base3 + page_size).unwrap()..end3_priv,
                    Mapping::with_name(
                        MappingBacking::Memory(backing1),
                        private_file_flags,
                        MappingName::File(file_mapping),
                        MappingMode::Lazy,
                    ),
                );
            }

            let child_task = current_task.clone_task_for_test(0, None);
            let child_mm = child_task.mm().unwrap();
            assert_eq!(child_mm.state.read().mappings.range(base..end4).count(), 3);
            assert_eq!(child_mm.state.read().mappings.range(base3..end3_priv).count(), 2);

            assert_eq!(child_mm.ensure_range_mapped_in_user_vmar(base, None), Ok(true));
            let child_maps = vmar_mappings_in(&child_mm, base..end4);
            assert_eq!(child_maps.len(), 1);
            assert_eq!(child_maps[0].base, base.ptr());
            assert_eq!(child_maps[0].size, 4 * page_size);

            current_task.write_memory((base3 + (page_size - 2)).unwrap(), &[0x77u8; 4]).unwrap();
            assert_eq!(mm.state.read().mappings.range(base3..end3_priv).count(), 1);
            let priv_maps = vmar_mappings_in(&mm, base3..end3_priv);
            assert_eq!(priv_maps.len(), 1);
            assert_eq!(priv_maps[0].base, base3.ptr());
            assert_eq!(priv_maps[0].size, 2 * page_size);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_vdso_base() {
        spawn_kernel_and_run(async |current_task| {
            let mm = Arc::clone(current_task.mm().expect("task has mm"));
            assert_eq!(mm.vdso_base(), UserAddress::default());

            let vdso_base = UserAddress::from_ptr(0x1234_0000);
            mm.set_vdso_base(vdso_base, &mm.state.write());
            {
                // Reading `vdso_base` must not acquire `mm.state`.
                let _state_write_guard = mm.state.write();
                assert_eq!(mm.vdso_base(), vdso_base);
            }

            // `snapshot_of()` (fork) inherits `vdso_base` into an independent cell.
            {
                let child_task = current_task.clone_task_for_test(0, None);
                let child_mm = child_task.mm().expect("child task has mm");
                assert_eq!(child_mm.vdso_base(), vdso_base);
                child_mm.set_vdso_base(UserAddress::from_ptr(0x5678_0000), &child_mm.state.write());
                assert_eq!(mm.vdso_base(), vdso_base);
            }

            // `MemoryManager::exec()` resets `vdso_base` in the new address space.
            let node = current_task.lookup_path_from_root("/".into()).unwrap();
            let mut _old_mappings = None;
            let new_mm = MemoryManager::exec(
                current_task.thread_group().root_vmar.unowned(),
                current_task.running_state().mm.upgrade(),
                node,
                &mut _old_mappings,
            )
            .expect("failed to exec memory manager");
            assert_eq!(new_mm.vdso_base(), UserAddress::default());
            current_task.set_mm_for_test(new_mm);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_vdso_base_cleared_on_dontfork() {
        spawn_kernel_and_run(async |current_task| {
            let mm = Arc::clone(current_task.mm().expect("task has mm"));
            let page_size = *PAGE_SIZE as usize;
            let vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create(*PAGE_SIZE).unwrap().replace_as_executable(&VMEX_RESOURCE).unwrap(),
            ));
            let vdso_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    vmo,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                    MappingOptions::DONT_SPLIT | MappingOptions::DONT_EXPAND,
                    MappingName::Vdso,
                )
                .unwrap();
            assert_eq!(mm.vdso_base(), vdso_addr);

            // Forking before `MADV_DONTFORK` inherits both the mapping and `vdso_base`.
            {
                let child_task = current_task.clone_task_for_test(0, None);
                let child_mm = child_task.mm().expect("child task has mm");
                assert_eq!(child_mm.vdso_base(), vdso_addr);
                assert!(child_mm.state.read().mappings.get(vdso_addr).is_some());
            }

            // Marking `[vdso]` `MADV_DONTFORK` clears `vdso_base` in the forked child while
            // keeping the parent's `vdso_base` intact.
            mm.madvise(current_task, vdso_addr, page_size, MADV_DONTFORK)
                .expect("madvise MADV_DONTFORK");
            assert_eq!(mm.vdso_base(), vdso_addr);
            {
                let child_task = current_task.clone_task_for_test(0, None);
                let child_mm = child_task.mm().expect("child task has mm");
                assert_eq!(child_mm.vdso_base(), UserAddress::NULL);
                assert!(child_mm.state.read().mappings.get(vdso_addr).is_none());
            }
            assert_eq!(mm.vdso_base(), vdso_addr);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remap_move_grow_private_anonymous_single_vmar_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let src_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(src_addr, b"hello").expect("write src");

            let dst_addr = map_memory(&current_task, UserAddress::default(), 2 * *PAGE_SIZE);
            mm.unmap(dst_addr, 2 * page_size).expect("unmap dst");
            let dst_end = (dst_addr + 2 * page_size).unwrap();

            assert_eq!(
                mm.state.read().mappings.get(src_addr).unwrap().1.mapping_mode(),
                MappingMode::Eager
            );
            assert_eq!(
                mm.remap(
                    &current_task,
                    src_addr,
                    page_size,
                    2 * page_size,
                    MremapFlags::MAYMOVE | MremapFlags::FIXED,
                    dst_addr,
                ),
                Ok(dst_addr)
            );
            {
                let state = mm.state.read();
                let (range, mapping) = state.mappings.get(dst_addr).expect("moved eager mapping");
                assert_eq!(range, &(dst_addr..dst_end));
                assert_eq!(mapping.mapping_mode(), MappingMode::Eager);
            }
            let maps: Vec<_> = mm
                .mapping_context
                .user_vmar
                .maps_vec()
                .unwrap()
                .into_iter()
                .filter(|info| {
                    info.details().as_mapping().is_some()
                        && info.base < dst_end.ptr()
                        && info.base + info.size > dst_addr.ptr()
                })
                .collect();
            assert_eq!(maps.len(), 1);
            assert_eq!(maps[0].base, dst_addr.ptr());
            assert_eq!(maps[0].size, 2 * page_size);
            assert_eq!(current_task.read_memory_to_array::<5>(dst_addr).unwrap(), *b"hello");
            assert_eq!(
                current_task.read_memory_to_array::<4>((dst_addr + page_size).unwrap()).unwrap(),
                [0; 4]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_vvar_max_access_skips_clock_get_rights() {
        // Using an invalid clock handle verifies `Vvar` short-circuits before `get_rights()`
        // (which would panic calling `basic_info()` on the invalid clock handle).
        let vvar_clock_mapping = Mapping::with_name(
            MappingBacking::Memory(MappingBackingMemory::new(
                UserAddress::from(0x10000),
                Arc::new(MemoryObject::MemoryMappedClock {
                    koid: zx::Koid::from_raw(1),
                    utc_clock: zx::NullableHandle::invalid().into(),
                }),
                0,
            )),
            MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::empty(),
            ),
            MappingName::Vvar,
            MappingMode::Lazy,
        );
        assert!(vvar_clock_mapping.may_read());
        assert!(!vvar_clock_mapping.may_write());
        assert!(!vvar_clock_mapping.may_exec());
        let mut vvar_sink = DynamicFileBuf::default();
        vvar_clock_mapping.write_vm_flags(&mut vvar_sink);
        let vvar_bytes: Vec<u8> = vvar_sink.into();
        assert_eq!(std::str::from_utf8(&vvar_bytes).unwrap(), "rd mr ac ");
    }

    #[::fuchsia::test]
    async fn test_map_memory_write_rejects_readonly_handle() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let memory = MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap());
            let ro_memory =
                Arc::new(memory.duplicate_handle(memory.get_rights() - zx::Rights::WRITE).unwrap());

            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    ro_memory.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::SHARED,
                    MappingName::None,
                ),
                error!(EPERM),
            );

            // Also reject private file mappings where `vmar_flags()` omits `WRITE` until the first
            // CoW write, so `force_write_memory` never observes a writable non-lazy mapping backed
            // by a read-only handle.
            let file =
                new_memfd(&current_task, b"test_memfd".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    ro_memory,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::empty(),
                    MappingName::File(file.to_mapping(None).expect("to_mapping")),
                ),
                error!(EPERM),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_map_memory_no_may_read_rejects_read_and_mprotect_read() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap()));
            let no_read_memory =
                Arc::new(memory.duplicate_handle(memory.get_rights() - zx::Rights::READ).unwrap());

            // Mapping `PROT_READ` with `NO_MAY_READ` or a handle lacking `Rights::READ` fails,
            // including private and shared anonymous mappings.
            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    memory.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED | MappingOptions::NO_MAY_READ,
                    MappingName::None,
                ),
                error!(EPERM),
            );
            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    no_read_memory.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                ),
                error!(EPERM),
            );
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::NO_MAY_READ,
                    MappingName::None,
                ),
                error!(EPERM),
            );
            assert_eq!(
                mm.map_shared_anonymous(
                    current_task.kernel(),
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED | MappingOptions::NO_MAY_READ,
                    MappingName::None,
                ),
                error!(EPERM),
            );

            // Private anonymous `PROT_WRITE` with `NO_MAY_READ` succeeds while disallowing
            // `mprotect(PROT_READ)`.
            let anon_addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::WRITE,
                    MappingOptions::NO_MAY_READ,
                    MappingName::None,
                )
                .unwrap();
            assert!(!mm.state.read().mappings.get(anon_addr).unwrap().1.may_read());
            assert_eq!(
                mm.protect(&current_task, anon_addr, page_size, ProtectionFlags::READ),
                error!(EACCES),
            );

            // Mapping a handle lacking `Rights::READ` as `PROT_NONE` clears `may_read()` and
            // rejects `mprotect(PROT_READ)` with `EACCES`.
            let no_read_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    no_read_memory,
                    0,
                    page_size,
                    ProtectionFlags::empty(),
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .unwrap();
            assert!(!mm.state.read().mappings.get(no_read_addr).unwrap().1.may_read());
            assert_eq!(
                mm.protect(&current_task, no_read_addr, page_size, ProtectionFlags::READ),
                error!(EACCES),
            );

            // Mapping `PROT_WRITE` with `NO_MAY_READ` succeeds while disallowing `mprotect(READ)`.
            let addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    memory,
                    0,
                    page_size,
                    ProtectionFlags::WRITE,
                    MappingOptions::SHARED | MappingOptions::NO_MAY_READ,
                    MappingName::Ashmem("write_only".into()),
                )
                .unwrap();
            assert!(!mm.state.read().mappings.get(addr).unwrap().1.may_read());
            assert_eq!(
                mm.protect(&current_task, addr, page_size, ProtectionFlags::READ),
                error!(EACCES)
            );
            assert_eq!(
                mm.protect(
                    &current_task,
                    addr,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES),
            );
            mm.protect(&current_task, addr, page_size, ProtectionFlags::empty()).unwrap();
            assert_eq!(
                mm.protect(&current_task, addr, page_size, ProtectionFlags::READ),
                error!(EACCES)
            );
            mm.protect(&current_task, addr, page_size, ProtectionFlags::WRITE).unwrap();

            // TODO(https://fxbug.dev/418975186): Re-enable execute-only `PROT_EXEC` testing once
            // Zircon either supports execute-only mappings on `riscv64` or stops reporting
            // `ZX_VM_FEATURE_CAN_MAP_XOM`.
            #[cfg(not(target_arch = "riscv64"))]
            let exec_addr = {
                let exec_memory = Arc::new(MemoryObject::from(
                    zx::Vmo::create(page_size as u64)
                        .unwrap()
                        .replace_as_executable(&VMEX_RESOURCE)
                        .unwrap(),
                ));
                // Mapping `PROT_EXEC` with `NO_MAY_READ` succeeds while disallowing
                // `mprotect(READ)`.
                let exec_addr = mm
                    .map_memory(
                        DesiredAddress::Any,
                        exec_memory,
                        0,
                        page_size,
                        ProtectionFlags::EXEC,
                        MappingOptions::SHARED | MappingOptions::NO_MAY_READ,
                        MappingName::Ashmem("exec_only".into()),
                    )
                    .unwrap();
                {
                    let state = mm.state.read();
                    let mapping = state.mappings.get(exec_addr).unwrap().1;
                    assert!(!mapping.may_read());
                    assert!(mapping.may_exec());
                }
                assert_eq!(
                    mm.protect(&current_task, exec_addr, page_size, ProtectionFlags::READ),
                    error!(EACCES),
                );
                assert_eq!(
                    mm.protect(
                        &current_task,
                        exec_addr,
                        page_size,
                        ProtectionFlags::READ | ProtectionFlags::EXEC,
                    ),
                    error!(EACCES),
                );
                mm.protect(&current_task, exec_addr, page_size, ProtectionFlags::empty()).unwrap();
                mm.protect(&current_task, exec_addr, page_size, ProtectionFlags::EXEC).unwrap();
                exec_addr
            };

            // Fork (`snapshot_of`) preserves `!may_read()` and `mprotect(PROT_READ)` rejection
            // across private anonymous, shared `NO_MAY_READ`, and no-read-handle mappings.
            let child = current_task.clone_task_for_test(0, None);
            let child_mm = child.mm().unwrap();
            let targets = [
                ("private_anon", anon_addr),
                ("no_read_handle", no_read_addr),
                ("shared_write", addr),
                #[cfg(not(target_arch = "riscv64"))]
                ("shared_exec", exec_addr),
            ];
            for (label, target) in targets {
                assert!(
                    !child_mm.state.read().mappings.get(target).unwrap().1.may_read(),
                    "{label}: expected child may_read to be false"
                );
                assert_eq!(
                    child_mm.protect(&child, target, page_size, ProtectionFlags::READ),
                    error!(EACCES),
                    "{label}: expected child mprotect(PROT_READ) to fail with EACCES"
                );
            }

            // With `READ_IMPLIES_EXEC`, `mprotect(PROT_READ)` still returns `EACCES` even when
            // `effective_prot_flags()` implies `PROT_EXEC`.
            current_task.write().personality.insert(PersonalityFlags::READ_IMPLIES_EXEC);
            for (label, target) in targets {
                assert_eq!(
                    mm.protect(&current_task, target, page_size, ProtectionFlags::READ),
                    error!(EACCES),
                    "{label}: expected READ_IMPLIES_EXEC mprotect(PROT_READ) to fail with EACCES"
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_map_memory_no_may_write_and_no_may_exec_reject_and_mprotect() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let memory = Arc::new(MemoryObject::from(
                zx::Vmo::create(page_size as u64)
                    .unwrap()
                    .replace_as_executable(&VMEX_RESOURCE)
                    .unwrap(),
            ));

            // Initial `PROT_WRITE` with `NO_MAY_WRITE` and `PROT_EXEC` with `NO_MAY_EXEC` fail
            // with `EPERM` across `map_memory`, private anonymous, and shared anonymous mappings.
            for (prot, opt) in [
                (ProtectionFlags::WRITE, MappingOptions::NO_MAY_WRITE),
                (ProtectionFlags::READ | ProtectionFlags::WRITE, MappingOptions::NO_MAY_WRITE),
                (ProtectionFlags::EXEC, MappingOptions::NO_MAY_EXEC),
                (ProtectionFlags::READ | ProtectionFlags::EXEC, MappingOptions::NO_MAY_EXEC),
            ] {
                assert_eq!(
                    mm.map_memory(
                        DesiredAddress::Any,
                        memory.clone(),
                        0,
                        page_size,
                        prot,
                        MappingOptions::SHARED | opt,
                        MappingName::None,
                    ),
                    error!(EPERM),
                );
                assert_eq!(
                    mm.map_anonymous(DesiredAddress::Any, page_size, prot, opt, MappingName::None),
                    error!(EPERM),
                );
                assert_eq!(
                    mm.map_shared_anonymous(
                        current_task.kernel(),
                        DesiredAddress::Any,
                        page_size,
                        prot,
                        MappingOptions::SHARED | opt,
                        MappingName::None,
                    ),
                    error!(EPERM),
                );
            }

            // Private anonymous `PROT_READ` with `NO_MAY_WRITE | NO_MAY_EXEC` succeeds, clears
            // `may_write()` / `may_exec()`, and rejects `mprotect` upgrades with `EACCES`.
            let anon_addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::NO_MAY_WRITE | MappingOptions::NO_MAY_EXEC,
                    MappingName::None,
                )
                .unwrap();
            {
                let state = mm.state.read();
                let mapping = state.mappings.get(anon_addr).unwrap().1;
                assert!(!mapping.may_write());
                assert!(!mapping.may_exec());
            }
            assert_eq!(
                mm.protect(
                    &current_task,
                    anon_addr,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES),
            );
            assert_eq!(
                mm.protect(
                    &current_task,
                    anon_addr,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                ),
                error!(EACCES),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_vdso_base_updated_on_mremap_and_unmap() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let sigreturn_offset = 0x180u64;

            let vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create(3 * *PAGE_SIZE)
                    .unwrap()
                    .replace_as_executable(&VMEX_RESOURCE)
                    .unwrap(),
            ));
            let mem_region = mm.state.read().find_next_unused_range(4 * page_size).unwrap();
            let mem_vdso = mm
                .map_memory(
                    DesiredAddress::Fixed(mem_region),
                    vmo.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                    MappingOptions::empty(),
                    MappingName::Vdso,
                )
                .unwrap();
            assert_eq!(mm.vdso_base(), mem_vdso);
            let mem_blocker = mm
                .map_anonymous(
                    DesiredAddress::Fixed((mem_region + 2 * page_size).unwrap()),
                    page_size,
                    ProtectionFlags::empty(),
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();

            // In-place growth (`1 -> 2` pages) preserves `vdso_base`.
            let grown_in_place = mm
                .remap(
                    current_task,
                    mem_vdso,
                    page_size,
                    2 * page_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::default(),
                )
                .unwrap();
            assert_eq!(grown_in_place, mem_vdso);
            assert_eq!(mm.vdso_base(), mem_vdso);

            // Non-fixed `MREMAP_MAYMOVE` growth (`2 -> 3` pages, blocked by `mem_blocker`)
            // relocates `vdso_base`.
            let nonfixed_mem = mm
                .remap(
                    current_task,
                    mem_vdso,
                    2 * page_size,
                    3 * page_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::default(),
                )
                .unwrap();
            assert_ne!(nonfixed_mem, mem_vdso);
            assert_eq!(mm.vdso_base(), nonfixed_mem);
            mm.unmap(mem_blocker, page_size).unwrap();

            // Fixed `MREMAP_MAYMOVE` updates `vdso_base`.
            let mem_dst = mm.state.read().find_next_unused_range(3 * page_size).unwrap();
            let moved_mem = mm
                .remap(
                    current_task,
                    nonfixed_mem,
                    3 * page_size,
                    3 * page_size,
                    MremapFlags::FIXED | MremapFlags::MAYMOVE,
                    mem_dst,
                )
                .unwrap();
            assert_eq!(moved_mem, mem_dst);
            assert_eq!(mm.vdso_base(), mem_dst);
            assert_eq!(
                compute_vdso_sigreturn_address(mm.vdso_base(), sigreturn_offset),
                mem_dst.ptr() as u64 + sigreturn_offset
            );

            // Overwriting `[vdso]` via `FixedOverwrite` (`MAP_FIXED`) clears `vdso_base`.
            mm.map_anonymous(
                DesiredAddress::FixedOverwrite(mem_dst),
                3 * page_size,
                ProtectionFlags::empty(),
                MappingOptions::ANONYMOUS,
                MappingName::None,
            )
            .unwrap();
            assert_eq!(mm.vdso_base(), UserAddress::NULL);
            assert_eq!(compute_vdso_sigreturn_address(mm.vdso_base(), sigreturn_offset), 0);
            mm.unmap(mem_dst, 3 * page_size).unwrap();

            // Unmapping `[vdso]` directly via `munmap` clears `vdso_base`.
            let unmapped_vdso = mm
                .map_memory(
                    DesiredAddress::Any,
                    vmo.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                    MappingOptions::DONT_SPLIT,
                    MappingName::Vdso,
                )
                .unwrap();
            assert_eq!(mm.vdso_base(), unmapped_vdso);
            mm.unmap(unmapped_vdso, page_size).unwrap();
            assert_eq!(mm.vdso_base(), UserAddress::NULL);
            assert_eq!(compute_vdso_sigreturn_address(mm.vdso_base(), sigreturn_offset), 0);

            // Overwriting `[vdso]` via `mremap(..., MREMAP_FIXED, vdso)` also clears `vdso_base`.
            let target_vdso = mm
                .map_memory(
                    DesiredAddress::Any,
                    vmo,
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::EXEC,
                    MappingOptions::DONT_SPLIT,
                    MappingName::Vdso,
                )
                .unwrap();
            assert_eq!(mm.vdso_base(), target_vdso);
            let other = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();
            mm.remap(
                current_task,
                other,
                page_size,
                page_size,
                MremapFlags::FIXED | MremapFlags::MAYMOVE,
                target_vdso,
            )
            .unwrap();
            assert_eq!(mm.vdso_base(), UserAddress::NULL);
            mm.unmap(target_vdso, page_size).unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_map_fixed_noreplace_over_dont_split_mapping() {
        spawn_kernel_and_run(async |current_task| {
            // `DesiredAddress::Fixed` (`MAP_FIXED_NOREPLACE`) partially overlapping a `DONT_SPLIT`
            // mapping must return `EEXIST` rather than `ENOMEM`.
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let dont_split_addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS | MappingOptions::DONT_SPLIT,
                    MappingName::None,
                )
                .expect("map DONT_SPLIT");
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::Fixed(dont_split_addr),
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                ),
                error!(EEXIST)
            );
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::FixedOverwrite(dont_split_addr),
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                ),
                error!(ENOMEM)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_subpage_length_rounded_before_range_checks() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let dont_split_addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS | MappingOptions::DONT_SPLIT,
                    MappingName::None,
                )
                .expect("map DONT_SPLIT");

            assert_eq!(
                mm.protect(&current_task, dont_split_addr, page_size, ProtectionFlags::READ),
                error!(EINVAL)
            );
            assert_eq!(
                mm.protect(
                    &current_task,
                    dont_split_addr,
                    2 * page_size - 1,
                    ProtectionFlags::READ,
                ),
                Ok(())
            );
            assert_eq!(
                mm.map_anonymous(
                    DesiredAddress::FixedOverwrite(dont_split_addr),
                    2 * page_size - 1,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                ),
                Ok(dont_split_addr)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_madvise_dont_split() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            // Reserve 3 contiguous pages: 1 normal page followed by a 2-page `DONT_SPLIT` mapping.
            let base = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .expect("reserve 3 pages");
            let dont_split_addr = (base + page_size).unwrap();
            mm.map_anonymous(
                DesiredAddress::FixedOverwrite(dont_split_addr),
                2 * page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::ANONYMOUS | MappingOptions::DONT_SPLIT,
                MappingName::None,
            )
            .expect("map 2-page DONT_SPLIT");

            // Spanning the normal page and half of the `DONT_SPLIT` mapping applies the update
            // to the normal page before failing with EINVAL on the partial `DONT_SPLIT` split.
            assert_eq!(
                mm.madvise(current_task, base, 2 * page_size, MADV_DONTFORK),
                error!(EINVAL)
            );
            {
                let state = mm.state.read();
                let (_, normal_mapping) = state.mappings.get(base).expect("normal mapping");
                assert!(normal_mapping.flags().contains(MappingFlags::DONTFORK));
                let (ds_range, ds_mapping) =
                    state.mappings.get(dont_split_addr).expect("DONT_SPLIT mapping");
                assert_eq!(ds_range.end - ds_range.start, 2 * page_size);
                assert!(!ds_mapping.flags().contains(MappingFlags::DONTFORK));
            }

            // Full update succeeds, and a subsequent partial call with the same flag is a no-op.
            assert_eq!(
                mm.madvise(current_task, dont_split_addr, 2 * page_size, MADV_DONTFORK),
                Ok(())
            );
            assert_eq!(mm.madvise(current_task, dont_split_addr, page_size, MADV_DONTFORK), Ok(()));
            {
                let state = mm.state.read();
                let (ds_range, ds_mapping) =
                    state.mappings.get(dont_split_addr).expect("DONT_SPLIT mapping");
                assert_eq!(ds_range.end - ds_range.start, 2 * page_size);
                assert!(ds_mapping.flags().contains(MappingFlags::DONTFORK));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_preserves_ashmem_zx_name() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            let ashmem_vmo = zx::Vmo::create(page_size as u64).unwrap();
            let ashmem_mem =
                Arc::new(MemoryObject::from(ashmem_vmo).with_zx_name(b"starnix:ashmem"));
            let ashmem_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    ashmem_mem.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::SHARED,
                    MappingName::Ashmem("region".into()),
                )
                .unwrap();
            assert_eq!(
                mm.set_mapping_name(ashmem_addr, page_size, Some("renamed".into())),
                error!(EBADF)
            );
            assert_eq!(
                ashmem_mem.as_vmo().unwrap().get_name().unwrap(),
                zx::Name::new_lossy("starnix:ashmem")
            );
        })
        .await;
    }

    // Verifies backing Zircon VMO name preservation (unobservable from Linux syscall tests) and
    // multi-page `[vvar]` partial-rename rejection (loader-mapped `[vvar]` entries are 1 page).
    #[::fuchsia::test]
    async fn test_set_vma_name_preserves_vdso_and_vvar() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            for (name, options, zx_name) in [
                (MappingName::Vdso, MappingOptions::DONT_SPLIT, "starnix:vdso"),
                (MappingName::Vvar, MappingOptions::empty(), "starnix:vvar"),
            ] {
                let vmo = zx::Vmo::create((2 * page_size) as u64).unwrap();
                let mem = Arc::new(MemoryObject::from(vmo).with_zx_name(zx_name.as_bytes()));
                let addr = mm
                    .map_memory(
                        DesiredAddress::Any,
                        mem.clone(),
                        0,
                        2 * page_size,
                        ProtectionFlags::READ,
                        options,
                        name.clone(),
                    )
                    .unwrap();
                assert_eq!(
                    mm.set_mapping_name(addr, page_size, Some("partial".into())),
                    error!(EINVAL)
                );
                mm.set_mapping_name(addr, 2 * page_size, Some("renamed".into())).unwrap();
                assert_eq!(mm.state.read().mappings.get(addr).unwrap().1.name(), name);
                assert_eq!(mem.as_vmo().unwrap().get_name().unwrap(), zx::Name::new_lossy(zx_name));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_memory_mapped_clock_mremap_and_invalid_map() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let clock = fuchsia_runtime::UtcClock::create(
                zx::ClockOpts::MAPPABLE | zx::ClockOpts::MONOTONIC,
                None,
            )
            .expect("create mappable clock");
            let clock_mem = Arc::new(MemoryObject::from(clock));
            let clock_size = clock_mem.get_size() as usize;

            // Invalid offsets and lengths must return EINVAL without panicking.
            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    clock_mem.clone(),
                    clock_mem.get_size(),
                    clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::DONT_EXPAND | MappingOptions::DONT_SPLIT,
                    MappingName::Vvar,
                ),
                error!(EINVAL)
            );
            assert_eq!(
                mm.map_memory(
                    DesiredAddress::Any,
                    clock_mem.clone(),
                    0,
                    2 * clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::DONT_EXPAND | MappingOptions::DONT_SPLIT,
                    MappingName::Vvar,
                ),
                error!(EINVAL)
            );

            // Map a `DONT_EXPAND | DONT_SPLIT` clock immediately before an adjacent mapping so
            // in-place growth has no free space.
            let region = mm.state.read().find_next_unused_range(3 * clock_size).unwrap();
            let clock_addr = mm
                .map_memory(
                    DesiredAddress::Fixed(region),
                    clock_mem.clone(),
                    0,
                    clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::DONT_EXPAND | MappingOptions::DONT_SPLIT,
                    MappingName::Vvar,
                )
                .unwrap();
            let neighbor_addr = mm
                .map_anonymous(
                    DesiredAddress::Fixed((region + clock_size).unwrap()),
                    clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();

            // Expanding a `DONT_EXPAND` mapping fails with EFAULT even without MREMAP_MAYMOVE and
            // when blocked by an adjacent mapping.
            assert_eq!(
                mm.remap(
                    current_task,
                    clock_addr,
                    clock_size,
                    2 * clock_size,
                    MremapFlags::empty(),
                    UserAddress::default(),
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.remap(
                    current_task,
                    clock_addr,
                    clock_size,
                    2 * clock_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::default(),
                ),
                error!(EFAULT)
            );

            // MREMAP_DONTUNMAP on a `DONT_EXPAND` mapping fails with EINVAL without unmapping a
            // fixed destination range.
            let dst_addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();
            assert_eq!(
                mm.remap(
                    current_task,
                    clock_addr,
                    clock_size,
                    clock_size,
                    MremapFlags::MAYMOVE | MremapFlags::DONTUNMAP | MremapFlags::FIXED,
                    dst_addr,
                ),
                error!(EINVAL)
            );
            assert!(mm.state.read().mappings.get(dst_addr).is_some());

            // Same-size fixed move succeeds and preserves `DONT_EXPAND` / `DONT_SPLIT`.
            assert_eq!(
                mm.remap(
                    current_task,
                    clock_addr,
                    clock_size,
                    clock_size,
                    MremapFlags::MAYMOVE | MremapFlags::FIXED,
                    dst_addr,
                ),
                Ok(dst_addr)
            );
            assert!(
                mm.state
                    .read()
                    .mappings
                    .get(dst_addr)
                    .unwrap()
                    .1
                    .flags()
                    .contains(MappingFlags::DONT_EXPAND | MappingFlags::DONT_SPLIT)
            );
            assert_eq!(
                mm.remap(
                    current_task,
                    dst_addr,
                    clock_size,
                    2 * clock_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::default(),
                ),
                error!(EFAULT)
            );
            mm.unmap(dst_addr, clock_size).unwrap();
            mm.unmap(neighbor_addr, clock_size).unwrap();

            // Defense in depth: even if a `MemoryMappedClock` were mapped without `DONT_EXPAND`,
            // attempting to expand it via `mremap` fails cleanly with EINVAL from `map_in_vmar`
            // without expanding the VMA or panicking.
            let raw_clock_addr = mm
                .map_memory(
                    DesiredAddress::Fixed(region),
                    clock_mem,
                    0,
                    clock_size,
                    ProtectionFlags::READ,
                    MappingOptions::empty(),
                    MappingName::Vvar,
                )
                .unwrap();
            assert_eq!(
                mm.remap(
                    current_task,
                    raw_clock_addr,
                    clock_size,
                    2 * clock_size,
                    MremapFlags::MAYMOVE,
                    UserAddress::default(),
                ),
                error!(EINVAL)
            );
            {
                let state = mm.state.read();
                let (range, _) = state.mappings.get(raw_clock_addr).expect("clock still mapped");
                assert_eq!(range.end - range.start, clock_size);
            }
            mm.unmap(raw_clock_addr, clock_size).unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_single_and_split() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create((4 * page_size) as u64).expect("create VMO"),
            ));

            // Zero length returns EINVAL even on an unmapped address.
            let base = (mm.base_addr + 10 * page_size).unwrap();
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    0,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EINVAL)
            );
            // Overflow and past-max-address ranges return EFAULT.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    UserAddress::from(100),
                    usize::MAX,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    mm.mapping_context.max_address(),
                    page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            // Unmapped range returns EFAULT.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );

            // Map a single 2-page region starting at a non-zero VMO offset.
            let mapped = mm
                .map_memory(
                    DesiredAddress::Fixed(base),
                    Arc::clone(&vmo),
                    page_size as u64,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map single memory");
            assert_eq!(mapped, base);

            // Zero length on a mapped address still returns EINVAL.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    0,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EINVAL)
            );

            // Full single-mapping range succeeds with expected VMO and offset.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("single contiguous mapping");
            assert!(Arc::ptr_eq(&ret_mem, &vmo));
            assert_eq!(ret_offset, page_size as u64);

            // Unaligned sub-range within the single mapping succeeds.
            let unaligned = (base + 128usize).unwrap();
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    unaligned,
                    page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("unaligned single mapping");
            assert!(Arc::ptr_eq(&ret_mem, &vmo));
            assert_eq!(ret_offset, (page_size + 128) as u64);

            // Extending past the mapped span into unmapped memory returns EFAULT.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );

            // Split contiguous mappings over the same VMO at contiguous offsets: use distinct
            // VMA names so RangeMap keeps them as two separate mapping entries.
            let split_base = (mm.base_addr + 20 * page_size).unwrap();
            let split_second = (split_base + page_size).unwrap();
            mm.map_memory(
                DesiredAddress::Fixed(split_base),
                Arc::clone(&vmo),
                page_size as u64,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
                MappingName::Vma("part1".into()),
            )
            .expect("map first split segment");
            mm.map_memory(
                DesiredAddress::Fixed(split_second),
                Arc::clone(&vmo),
                (2 * page_size) as u64,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
                MappingName::Vma("part2".into()),
            )
            .expect("map second split segment");
            assert_eq!(
                mm.state
                    .read()
                    .mappings
                    .range(split_base..(split_base + 2 * page_size).unwrap())
                    .count(),
                2
            );

            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    split_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("split contiguous mappings");
            assert!(Arc::ptr_eq(&ret_mem, &vmo));
            assert_eq!(ret_offset, page_size as u64);

            // Unaligned range crossing the boundary between the two split mappings succeeds.
            let cross_addr = (split_base + page_size / 2).unwrap();
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    cross_addr,
                    page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("cross-boundary split mappings");
            assert!(Arc::ptr_eq(&ret_mem, &vmo));
            assert_eq!(ret_offset, (page_size + page_size / 2) as u64);

            // An internal unmapped gap `[mapped, hole, mapped]` over the same VMO returns EFAULT.
            let hole_base = (mm.base_addr + 30 * page_size).unwrap();
            mm.map_memory(
                DesiredAddress::Fixed(hole_base),
                Arc::clone(&vmo),
                0,
                3 * page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map 3 pages before punching hole");
            mm.unmap((hole_base + page_size).unwrap(), page_size).expect("unmap middle hole");
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    hole_base,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    hole_base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_permissions() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create((2 * page_size) as u64).expect("create VMO"),
            ));

            let base = (mm.base_addr + 10 * page_size).unwrap();
            let second = (base + page_size).unwrap();
            mm.map_memory(
                DesiredAddress::Fixed(base),
                Arc::clone(&vmo),
                0,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map first rw segment");
            mm.map_memory(
                DesiredAddress::Fixed(second),
                Arc::clone(&vmo),
                page_size as u64,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map second ro segment");

            // Requesting WRITE on the read-only mapping alone returns EACCES.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    second,
                    page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            // Requesting READ | WRITE across RW + R segments returns EACCES.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            // An unmapped tail takes precedence over an earlier permission failure (EFAULT before
            // EACCES).
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    second,
                    2 * page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    base,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            // Requesting READ across both segments succeeds.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read across rw + r");
            assert!(Arc::ptr_eq(&ret_mem, &vmo));
            assert_eq!(ret_offset, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_disjoint_and_non_contiguous() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let vmo_a = Arc::new(MemoryObject::from(
                zx::Vmo::create((3 * page_size) as u64).expect("create VMO A"),
            ));
            let vmo_b = Arc::new(MemoryObject::from(
                zx::Vmo::create(page_size as u64).expect("create VMO B"),
            ));

            // Adjacent mappings backed by two different VMOs return ENOTSUP.
            let disjoint_base = (mm.base_addr + 10 * page_size).unwrap();
            mm.map_memory(
                DesiredAddress::Fixed(disjoint_base),
                Arc::clone(&vmo_a),
                0,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map vmo_a");
            mm.map_memory(
                DesiredAddress::Fixed((disjoint_base + page_size).unwrap()),
                Arc::clone(&vmo_b),
                0,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map vmo_b");
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    disjoint_base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(ENOTSUP)
            );
            // Permission checks take precedence over disjoint-VMO ENOTSUP, and unmapped tail
            // takes precedence over both.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    disjoint_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    disjoint_base,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );

            // Adjacent mappings backed by the same VMO with non-contiguous offsets (a gap,
            // repeated offset, or reversed offset order) return ENOTSUP.
            for (label, page_offset, first_vmo_offset, second_vmo_offset) in [
                ("gap", 20usize, 0u64, (2 * page_size) as u64),
                ("duplicate", 30usize, 0u64, 0u64),
                ("reversed", 40usize, page_size as u64, 0u64),
            ] {
                let base = (mm.base_addr + page_offset * page_size).unwrap();
                mm.map_memory(
                    DesiredAddress::Fixed(base),
                    Arc::clone(&vmo_a),
                    first_vmo_offset,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .unwrap_or_else(|e| panic!("map first {label} segment: {e:?}"));
                mm.map_memory(
                    DesiredAddress::Fixed((base + page_size).unwrap()),
                    Arc::clone(&vmo_a),
                    second_vmo_offset,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .unwrap_or_else(|e| panic!("map second {label} segment: {e:?}"));
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        base,
                        2 * page_size,
                        ProtectionFlags::READ,
                        PrivateAnonymousBehavior::Disallow,
                    ),
                    error!(ENOTSUP),
                    "expected ENOTSUP for {label} offsets"
                );
            }

            // Adjacent mappings of the same underlying VMO KOID at contiguous offsets held through
            // distinct Arc<MemoryObject> handles return ENOTSUP.
            let vmo_a_ro = Arc::new(
                vmo_a
                    .duplicate_handle(vmo_a.get_rights() - zx::Rights::WRITE)
                    .expect("duplicate VMO handle with reduced rights"),
            );
            assert_eq!(vmo_a_ro.get_koid(), vmo_a.get_koid());
            assert!(!Arc::ptr_eq(&vmo_a, &vmo_a_ro));
            let dup_handle_base = (mm.base_addr + 50 * page_size).unwrap();
            mm.map_memory(
                DesiredAddress::Fixed(dup_handle_base),
                Arc::clone(&vmo_a),
                0,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map original VMO handle");
            mm.map_memory(
                DesiredAddress::Fixed((dup_handle_base + page_size).unwrap()),
                vmo_a_ro,
                page_size as u64,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map duplicated VMO handle");
            assert_eq!(
                mm.state
                    .read()
                    .mappings
                    .range(dup_handle_base..(dup_handle_base + 2 * page_size).unwrap())
                    .count(),
                2
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    dup_handle_base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(ENOTSUP)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_private_anonymous() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;

            let anon_base = (mm.base_addr + 10 * page_size).unwrap();
            mm.map_anonymous(
                DesiredAddress::Fixed(anon_base),
                2 * page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::ANONYMOUS,
                MappingName::None,
            )
            .expect("map private anonymous");

            // Disallowed when PrivateAnonymousBehavior::Disallow is passed.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    anon_base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(ENOTSUP)
            );
            // Coverage (EFAULT) and permissions (EACCES) take precedence over disallowed
            // PrivateAnonymous (ENOTSUP).
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    anon_base,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    anon_base,
                    2 * page_size,
                    ProtectionFlags::EXEC,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );

            // Succeeds when PrivateAnonymousBehavior::Allow is passed.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    anon_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                )
                .expect("private anonymous allowed");
            assert!(Arc::ptr_eq(&ret_mem, &mm.mapping_context.private_anonymous.backing));
            assert_eq!(ret_offset, anon_base.ptr() as u64);

            // Split private anonymous mappings via MADV_DONTFORK still share the same backing at
            // contiguous offsets.
            mm.madvise(current_task, (anon_base + page_size).unwrap(), page_size, MADV_DONTFORK)
                .expect("madvise MADV_DONTFORK");
            assert_eq!(
                mm.state
                    .read()
                    .mappings
                    .range(anon_base..(anon_base + 2 * page_size).unwrap())
                    .count(),
                2
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    anon_base,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(ENOTSUP)
            );
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    anon_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                )
                .expect("split private anonymous allowed");
            assert!(Arc::ptr_eq(&ret_mem, &mm.mapping_context.private_anonymous.backing));
            assert_eq!(ret_offset, anon_base.ptr() as u64);

            // Permission check applies for both PrivateAnonymousBehavior::Allow and Disallow.
            let ro_anon = (mm.base_addr + 20 * page_size).unwrap();
            mm.map_anonymous(
                DesiredAddress::Fixed(ro_anon),
                page_size,
                ProtectionFlags::READ,
                MappingOptions::ANONYMOUS,
                MappingName::None,
            )
            .expect("map ro private anonymous");
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    ro_anon,
                    page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                ),
                error!(EACCES)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    ro_anon,
                    page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );

            // Mixing a Memory-backed mapping and a PrivateAnonymous mapping returns ENOTSUP even
            // when PrivateAnonymousBehavior::Allow is passed.
            let vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create(page_size as u64).expect("create VMO"),
            ));
            mm.map_memory(
                DesiredAddress::Fixed((ro_anon + page_size).unwrap()),
                vmo,
                0,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map adjacent memory");
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    ro_anon,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Allow,
                ),
                error!(ENOTSUP)
            );

            // An RW PrivateAnonymous prefix followed by an RO Memory segment returns EACCES for
            // WRITE even when PrivateAnonymousBehavior::Disallow is passed, and EFAULT if
            // extending into an unmapped tail.
            let mixed_base = (mm.base_addr + 30 * page_size).unwrap();
            mm.map_anonymous(
                DesiredAddress::Fixed(mixed_base),
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::ANONYMOUS,
                MappingName::None,
            )
            .expect("map rw private anonymous prefix");
            let ro_vmo = Arc::new(MemoryObject::from(
                zx::Vmo::create(page_size as u64).expect("create RO VMO"),
            ));
            mm.map_memory(
                DesiredAddress::Fixed((mixed_base + page_size).unwrap()),
                ro_vmo,
                0,
                page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map ro memory suffix");
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    mixed_base,
                    2 * page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    mixed_base,
                    3 * page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_cow_write_promotion() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            // 1. Single LAZY_PRIVATE_FILE writable mapping (2 mapped pages followed by a
            // guaranteed unmapped tail page): READ promotes first, then WRITE records CoW
            // modification.
            let (fd, addr) = map_private_writable_memfd(current_task);
            let file_koid = file_memory_koid(current_task, fd);
            mm.unmap((addr + 2 * page_size).unwrap(), page_size)
                .expect("unmap third page to guarantee an unmapped tail");
            assert!(is_lazy_private_file(&mm, addr));

            // Extending past the mapping into the unmapped tail page fails with EFAULT without
            // promoting.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert!(is_lazy_private_file(&mm, addr));

            // Disallowed permissions fail with EACCES without promoting.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr,
                    2 * page_size,
                    ProtectionFlags::EXEC,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(is_lazy_private_file(&mm, addr));

            // Single-mapping READ promotes onto a private CoW child without marking CoW-modified.
            let (child_mem, offset) = mm
                .get_contiguous_mapping_memory(
                    addr,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("single lazy private read promotion");
            assert_eq!(offset, 0);
            assert!(!is_lazy_private_file(&mm, addr));
            assert_ne!(child_mem.get_koid(), file_koid);
            assert!(!mm.state.read().mappings.get(addr).unwrap().1.has_cow_modifications());

            // Single-mapping WRITE on an already-promoted, unmodified private file mapping records
            // CoW modification under the state write lock.
            let (child_mem_w, offset_w) = mm
                .get_contiguous_mapping_memory(
                    (addr + 128usize).unwrap(),
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("single promoted private write");
            assert!(Arc::ptr_eq(&child_mem_w, &child_mem));
            assert_eq!(offset_w, 128);
            assert!(mm.state.read().mappings.get(addr).unwrap().1.has_cow_modifications());
            check_file_unmodified(current_task, fd);

            // 2. Direct READ | WRITE on an unpromoted single LAZY_PRIVATE_FILE writable mapping
            // promotes onto a private CoW child and marks it CoW-modified in one call.
            let (fd_direct, addr_direct) = map_private_writable_memfd(current_task);
            let file_koid_direct = file_memory_koid(current_task, fd_direct);
            assert!(is_lazy_private_file(&mm, addr_direct));

            let (direct_mem, direct_offset) = mm
                .get_contiguous_mapping_memory(
                    (addr_direct + 128usize).unwrap(),
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("direct read+write on unpromoted lazy private mapping");
            assert_eq!(direct_offset, 128);
            assert!(!is_lazy_private_file(&mm, addr_direct));
            assert_ne!(direct_mem.get_koid(), file_koid_direct);
            assert_eq!(direct_mem.get_koid(), mapping_memory_koid(&mm, addr_direct));
            assert!(mm.state.read().mappings.get(addr_direct).unwrap().1.has_cow_modifications());
            check_file_unmodified(current_task, fd_direct);

            // 3. Read-only (`!can_write()`) LAZY_PRIVATE_FILE mapping with READ stays unpromoted
            // on the file VMO.
            let (fd_ro, addr_ro) = map_private_read_only_memfd(current_task);
            let file_koid_ro = file_memory_koid(current_task, fd_ro);
            assert!(is_lazy_private_file(&mm, addr_ro));
            assert!(!mm.state.read().mappings.get(addr_ro).unwrap().1.can_write());

            let (ro_mem, ro_offset) = mm
                .get_contiguous_mapping_memory(
                    addr_ro,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read on read-only lazy private mapping");
            assert_eq!(ro_offset, 0);
            assert_eq!(ro_mem.get_koid(), file_koid_ro);
            assert!(is_lazy_private_file(&mm, addr_ro));
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr_ro,
                    3 * page_size,
                    ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(is_lazy_private_file(&mm, addr_ro));

            // Splitting the read-only LAZY_PRIVATE_FILE mapping still allows READ across both
            // segments without promoting.
            mm.madvise(current_task, (addr_ro + page_size).unwrap(), page_size, MADV_DONTFORK)
                .expect("split read-only lazy private mapping");
            let (ro_split_mem, ro_split_offset) = mm
                .get_contiguous_mapping_memory(
                    addr_ro,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read across split read-only lazy private mappings");
            assert!(Arc::ptr_eq(&ro_split_mem, &ro_mem));
            assert_eq!(ro_split_offset, 0);
            assert!(is_lazy_private_file(&mm, addr_ro));
            assert!(is_lazy_private_file(&mm, (addr_ro + page_size).unwrap()));

            // 4. Multi-mapping LAZY_PRIVATE_FILE writable span: EFAULT and EACCES fail without
            // promoting, then READ promotes all segments in the run onto a single CoW child VMO
            // and subsequent WRITE marks all segments CoW-modified.
            let (fd2, addr2) = map_private_writable_memfd(current_task);
            let file_koid2 = file_memory_koid(current_task, fd2);
            mm.unmap((addr2 + 2 * page_size).unwrap(), page_size)
                .expect("unmap third page to guarantee an unmapped tail");
            mm.madvise(current_task, (addr2 + page_size).unwrap(), page_size, MADV_DONTFORK)
                .expect("split lazy private mapping");
            assert_eq!(
                mm.state.read().mappings.range(addr2..(addr2 + 2 * page_size).unwrap()).count(),
                2
            );
            assert!(is_lazy_private_file(&mm, addr2));
            assert!(is_lazy_private_file(&mm, (addr2 + page_size).unwrap()));

            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr2,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr2,
                    2 * page_size,
                    ProtectionFlags::EXEC,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(is_lazy_private_file(&mm, addr2));
            assert!(is_lazy_private_file(&mm, (addr2 + page_size).unwrap()));

            let (promoted_mem, promoted_offset) = mm
                .get_contiguous_mapping_memory(
                    addr2,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read across unpromoted split writable mappings");
            assert_eq!(promoted_offset, 0);
            assert_ne!(promoted_mem.get_koid(), file_koid2);
            assert!(!is_lazy_private_file(&mm, addr2));
            assert!(!is_lazy_private_file(&mm, (addr2 + page_size).unwrap()));
            assert_eq!(mapping_memory_koid(&mm, addr2), promoted_mem.get_koid());
            assert_eq!(
                mapping_memory_koid(&mm, (addr2 + page_size).unwrap()),
                promoted_mem.get_koid()
            );
            assert!(!mm.state.read().mappings.get(addr2).unwrap().1.has_cow_modifications());
            assert!(
                !mm.state
                    .read()
                    .mappings
                    .get((addr2 + page_size).unwrap())
                    .unwrap()
                    .1
                    .has_cow_modifications()
            );

            // Extending into the unmapped tail or requesting EXEC on already-promoted unmodified
            // split mappings fails without marking CoW-modified.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr2,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EFAULT)
            );
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr2,
                    2 * page_size,
                    ProtectionFlags::EXEC,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(!mm.state.read().mappings.get(addr2).unwrap().1.has_cow_modifications());
            assert!(
                !mm.state
                    .read()
                    .mappings
                    .get((addr2 + page_size).unwrap())
                    .unwrap()
                    .1
                    .has_cow_modifications()
            );

            // Requesting READ | WRITE across already-promoted unmodified split mappings marks both
            // CoW-modified and returns the same child VMO.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    addr2,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("write across promoted unmodified split mappings");
            assert!(Arc::ptr_eq(&ret_mem, &promoted_mem));
            assert_eq!(ret_offset, 0);
            assert!(mm.state.read().mappings.get(addr2).unwrap().1.has_cow_modifications());
            assert!(
                mm.state
                    .read()
                    .mappings
                    .get((addr2 + page_size).unwrap())
                    .unwrap()
                    .1
                    .has_cow_modifications()
            );
            check_file_unmodified(current_task, fd2);

            // 5. Direct READ | WRITE on a fresh unpromoted 3-segment split writable
            // LAZY_PRIVATE_FILE span promotes all segments onto one CoW child VMO and marks all
            // segments CoW-modified in one call.
            let (fd3, addr3) = map_private_writable_memfd(current_task);
            let file_koid3 = file_memory_koid(current_task, fd3);
            mm.madvise(current_task, (addr3 + page_size).unwrap(), page_size, MADV_DONTFORK)
                .expect("split middle page of 3-page lazy private mapping");
            assert_eq!(
                mm.state.read().mappings.range(addr3..(addr3 + 3 * page_size).unwrap()).count(),
                3
            );

            let (split_direct_mem, split_direct_offset) = mm
                .get_contiguous_mapping_memory(
                    addr3,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("direct read+write across unpromoted 3-way split lazy private mapping");
            assert_eq!(split_direct_offset, 0);
            assert_ne!(split_direct_mem.get_koid(), file_koid3);
            for page_idx in 0..3 {
                let page_addr = (addr3 + page_idx * page_size).unwrap();
                assert!(!is_lazy_private_file(&mm, page_addr));
                assert_eq!(mapping_memory_koid(&mm, page_addr), split_direct_mem.get_koid());
                assert!(mm.state.read().mappings.get(page_addr).unwrap().1.has_cow_modifications());
            }
            // Userspace writes across the split boundary land in the returned CoW child VMO without
            // modifying the underlying file.
            let cross_boundary = (addr3 + (page_size - 2)).unwrap();
            current_task.write_memory(cross_boundary, b"abCD").expect("write across boundary");
            let mut vmo_bytes = [0u8; 4];
            split_direct_mem
                .read(&mut vmo_bytes, (page_size - 2) as u64)
                .expect("read from CoW child VMO");
            assert_eq!(&vmo_bytes, b"abCD");
            check_file_unmodified(current_task, fd3);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_mixed_cow_split() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            // 1. Read-only prefix followed by writable suffix (`[RO, RW]` via `mprotect(PROT_READ)`):
            // `READ | WRITE` returns EACCES without promoting, while `READ` does not stop at the
            // leading non-writable mapping and promotes both pieces together onto one CoW child.
            let (fd_ro_rw, addr_ro_rw) = map_private_writable_memfd(current_task);
            let file_koid_ro_rw = file_memory_koid(current_task, fd_ro_rw);
            mm.unmap((addr_ro_rw + 2 * page_size).unwrap(), page_size).expect("unmap third page");
            mm.protect(current_task, addr_ro_rw, page_size, ProtectionFlags::READ)
                .expect("mprotect first page read-only");
            let second_page = (addr_ro_rw + page_size).unwrap();
            assert_eq!(
                mm.state
                    .read()
                    .mappings
                    .range(addr_ro_rw..(addr_ro_rw + 2 * page_size).unwrap())
                    .count(),
                2
            );
            assert!(is_lazy_private_file(&mm, addr_ro_rw));
            assert!(is_lazy_private_file(&mm, second_page));
            assert!(!mm.state.read().mappings.get(addr_ro_rw).unwrap().1.can_write());
            assert!(mm.state.read().mappings.get(second_page).unwrap().1.can_write());

            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr_ro_rw,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(is_lazy_private_file(&mm, addr_ro_rw));
            assert!(is_lazy_private_file(&mm, second_page));

            let (ro_rw_mem, ro_rw_offset) = mm
                .get_contiguous_mapping_memory(
                    addr_ro_rw,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read across [RO, RW] split lazy private mapping");
            assert_eq!(ro_rw_offset, 0);
            assert_ne!(ro_rw_mem.get_koid(), file_koid_ro_rw);
            assert!(!is_lazy_private_file(&mm, addr_ro_rw));
            assert!(!is_lazy_private_file(&mm, second_page));
            assert_eq!(mapping_memory_koid(&mm, addr_ro_rw), ro_rw_mem.get_koid());
            assert_eq!(mapping_memory_koid(&mm, second_page), ro_rw_mem.get_koid());
            assert!(!mm.state.read().mappings.get(addr_ro_rw).unwrap().1.has_cow_modifications());
            assert!(!mm.state.read().mappings.get(second_page).unwrap().1.has_cow_modifications());
            assert!(!mm.state.read().mappings.get(addr_ro_rw).unwrap().1.can_write());
            assert!(mm.state.read().mappings.get(second_page).unwrap().1.can_write());

            // Requesting WRITE across both still fails with EACCES without marking CoW-modified,
            // while WRITE on the writable suffix marks CoW-modified on the same child VMO.
            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr_ro_rw,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );
            assert!(!mm.state.read().mappings.get(second_page).unwrap().1.has_cow_modifications());

            let (rw_suffix_mem, rw_suffix_offset) = mm
                .get_contiguous_mapping_memory(
                    second_page,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("write on writable suffix of promoted [RO, RW] split");
            assert!(Arc::ptr_eq(&rw_suffix_mem, &ro_rw_mem));
            assert_eq!(rw_suffix_offset, page_size as u64);
            assert!(mm.state.read().mappings.get(second_page).unwrap().1.has_cow_modifications());
            check_file_unmodified(current_task, fd_ro_rw);

            // 2. Writable, read-only middle, writable suffix (`[RW, RO, RW]` via `mprotect`):
            // `READ` across all 3 pages promotes all 3 pieces onto one CoW child VMO.
            let (fd_rw_ro_rw, addr_rw_ro_rw) = map_private_writable_memfd(current_task);
            let file_koid_rw_ro_rw = file_memory_koid(current_task, fd_rw_ro_rw);
            mm.protect(
                current_task,
                (addr_rw_ro_rw + page_size).unwrap(),
                page_size,
                ProtectionFlags::READ,
            )
            .expect("mprotect middle page read-only");
            assert_eq!(
                mm.state
                    .read()
                    .mappings
                    .range(addr_rw_ro_rw..(addr_rw_ro_rw + 3 * page_size).unwrap())
                    .count(),
                3
            );

            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr_rw_ro_rw,
                    3 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(EACCES)
            );

            let (tri_mem, tri_offset) = mm
                .get_contiguous_mapping_memory(
                    addr_rw_ro_rw,
                    3 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                )
                .expect("read across [RW, RO, RW] split lazy private mapping");
            assert_eq!(tri_offset, 0);
            assert_ne!(tri_mem.get_koid(), file_koid_rw_ro_rw);
            for page_idx in 0..3 {
                let page_addr = (addr_rw_ro_rw + page_idx * page_size).unwrap();
                assert!(!is_lazy_private_file(&mm, page_addr));
                assert_eq!(mapping_memory_koid(&mm, page_addr), tri_mem.get_koid());
                assert!(
                    !mm.state.read().mappings.get(page_addr).unwrap().1.has_cow_modifications()
                );
            }
            check_file_unmodified(current_task, fd_rw_ro_rw);

            // 3. Locked read-only prefix followed by unlocked writable suffix (`[LOCKED RO, RW]`):
            // `collect_lazy_private_run` excludes the `LOCKED` prefix when promoting without a
            // `Kernel`, leaving the two segments on distinct backing objects so re-validation
            // returns ENOTSUP.
            let (_fd_locked, addr_locked) = map_private_writable_memfd(current_task);
            mm.unmap((addr_locked + 2 * page_size).unwrap(), page_size).expect("unmap third page");
            mm.protect(current_task, addr_locked, page_size, ProtectionFlags::READ)
                .expect("mprotect first page read-only");
            mm.mlock(current_task, addr_locked, page_size, false).expect("mlock read-only prefix");
            assert!(is_lazy_private_file(&mm, addr_locked));
            assert!(is_lazy_private_file(&mm, (addr_locked + page_size).unwrap()));

            assert_eq!(
                mm.get_contiguous_mapping_memory(
                    addr_locked,
                    2 * page_size,
                    ProtectionFlags::READ,
                    PrivateAnonymousBehavior::Disallow,
                ),
                error!(ENOTSUP)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_uffd() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;

            let uffd_base = mm
                .state
                .read()
                .find_next_unused_range(3 * page_size)
                .expect("unused range for uffd test");
            let uffd_page = (uffd_base + page_size).unwrap();
            mm.map_anonymous(
                DesiredAddress::Fixed(uffd_base),
                2 * page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::ANONYMOUS,
                MappingName::None,
            )
            .expect("map private anonymous");

            // Before UFFD registration, PrivateAnonymousBehavior::Allow succeeds.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    uffd_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                )
                .expect("private anonymous before uffd registration");
            assert!(Arc::ptr_eq(&ret_mem, &mm.mapping_context.private_anonymous.backing));
            assert_eq!(ret_offset, uffd_base.ptr() as u64);

            // Register the second page with userfaultfd.
            let uffd = Arc::new(UserFault::new(Arc::downgrade(&mm)));
            mm.register_uffd(&uffd);
            uffd.initialize(UserFaultFeatures::SIGBUS);
            uffd.op_register(uffd_page, page_size as u64, FaultRegisterMode::MISSING)
                .expect("register uffd");
            assert!(
                mm.state
                    .read()
                    .mappings
                    .get(uffd_page)
                    .unwrap()
                    .1
                    .flags()
                    .contains(MappingFlags::UFFD)
            );

            // Any range intersecting a UFFD-registered mapping returns ENOTSUP even when
            // PrivateAnonymousBehavior::Allow is passed, while EACCES and EFAULT still take
            // precedence.
            for private_anonymous in
                [PrivateAnonymousBehavior::Disallow, PrivateAnonymousBehavior::Allow]
            {
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        uffd_page,
                        page_size,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        private_anonymous,
                    ),
                    error!(ENOTSUP)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        uffd_base,
                        2 * page_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(ENOTSUP)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        uffd_page,
                        page_size,
                        ProtectionFlags::EXEC,
                        private_anonymous,
                    ),
                    error!(EACCES)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        uffd_page,
                        2 * page_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(EFAULT)
                );
            }

            // The unregistered first page still succeeds when PrivateAnonymousBehavior::Allow is
            // passed.
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    uffd_base,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                )
                .expect("unregistered first page");
            assert!(Arc::ptr_eq(&ret_mem, &mm.mapping_context.private_anonymous.backing));
            assert_eq!(ret_offset, uffd_base.ptr() as u64);

            // Unregistering UFFD restores access when PrivateAnonymousBehavior::Allow is passed.
            uffd.op_unregister(uffd_page, page_size as u64).expect("unregister uffd");
            let (ret_mem, ret_offset) = mm
                .get_contiguous_mapping_memory(
                    uffd_base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    PrivateAnonymousBehavior::Allow,
                )
                .expect("private anonymous after uffd unregistration");
            assert!(Arc::ptr_eq(&ret_mem, &mm.mapping_context.private_anonymous.backing));
            assert_eq!(ret_offset, uffd_base.ptr() as u64);
            uffd.cleanup();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_contiguous_mapping_memory_non_vmo_backing() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;

            // MemoryObject::RingBuf has as_vmo() == None and mirrored offsets past vmo_size.
            let ringbuf_vmo = zx::Vmo::create((3 * page_size) as u64).expect("create ringbuf VMO");
            let ringbuf_ro_slice = ringbuf_vmo
                .create_child(
                    zx::VmoChildOptions::SLICE | zx::VmoChildOptions::NO_WRITE,
                    0,
                    (3 * page_size) as u64,
                )
                .expect("create ringbuf slice");
            let ringbuf_mem = Arc::new(MemoryObject::RingBuf(ringbuf_ro_slice.into()));
            assert!(ringbuf_mem.as_vmo().is_none());

            let ringbuf_base = mm
                .state
                .read()
                .find_next_unused_range(5 * page_size)
                .expect("unused range for ringbuf");
            mm.map_memory(
                DesiredAddress::Fixed(ringbuf_base),
                ringbuf_mem,
                0,
                4 * page_size,
                ProtectionFlags::READ,
                MappingOptions::SHARED,
                MappingName::None,
            )
            .expect("map ringbuf");

            for private_anonymous in
                [PrivateAnonymousBehavior::Disallow, PrivateAnonymousBehavior::Allow]
            {
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        ringbuf_base,
                        page_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(ENOTSUP)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        ringbuf_base,
                        4 * page_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(ENOTSUP)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        ringbuf_base,
                        4 * page_size,
                        ProtectionFlags::WRITE,
                        private_anonymous,
                    ),
                    error!(EACCES)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        ringbuf_base,
                        5 * page_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(EFAULT)
                );
            }

            // MemoryObject::MemoryMappedClock has as_vmo() == None.
            let clock = fuchsia_runtime::UtcClock::create(
                zx::ClockOpts::MAPPABLE | zx::ClockOpts::MONOTONIC,
                None,
            )
            .expect("create mappable clock");
            let clock_mem = Arc::new(MemoryObject::from(clock));
            let clock_size = clock_mem.get_size() as usize;
            assert!(clock_mem.as_vmo().is_none());

            let clock_base = mm
                .state
                .read()
                .find_next_unused_range(2 * clock_size)
                .expect("unused range for clock");
            mm.map_memory(
                DesiredAddress::Fixed(clock_base),
                clock_mem,
                0,
                clock_size,
                ProtectionFlags::READ,
                MappingOptions::DONT_EXPAND | MappingOptions::DONT_SPLIT,
                MappingName::Vvar,
            )
            .expect("map clock");

            for private_anonymous in
                [PrivateAnonymousBehavior::Disallow, PrivateAnonymousBehavior::Allow]
            {
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        clock_base,
                        clock_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(ENOTSUP)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        clock_base,
                        clock_size,
                        ProtectionFlags::WRITE,
                        private_anonymous,
                    ),
                    error!(EACCES)
                );
                assert_eq!(
                    mm.get_contiguous_mapping_memory(
                        clock_base,
                        2 * clock_size,
                        ProtectionFlags::READ,
                        private_anonymous,
                    ),
                    error!(EFAULT)
                );
            }
        })
        .await;
    }

    fn count_zx_mappings_in(
        target_mm: &Arc<MemoryManager>,
        start: UserAddress,
        end: UserAddress,
    ) -> usize {
        target_mm
            .mapping_context
            .user_vmar
            .maps_vec()
            .unwrap()
            .into_iter()
            .filter(|info| {
                info.details().as_mapping().is_some()
                    && info.base < end.ptr()
                    && info.base + info.size > start.ptr()
            })
            .count()
    }

    #[::fuchsia::test]
    async fn test_growsdown_fault_ignores_unrelated_generation_bumps_and_coalesces() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let top_page = map_memory_growsdown(&current_task, *PAGE_SIZE);
            let stack_end = (top_page + page_size).unwrap();
            current_task.write_memory(top_page, &[0x5a; 8]).unwrap();
            let initial_count = mm.get_mapping_count();

            let minus1 = (top_page - page_size).unwrap();
            assert!(matches!(
                simulate_not_present_fault(&mm, minus1, true),
                ExceptionResult::Handled
            ));
            assert!(mm.state.read().mappings.get(minus1).is_some());

            let unrelated = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let minus2 = (top_page - 2 * page_size).unwrap();
            assert!(matches!(
                simulate_not_present_fault(&mm, minus2, false),
                ExceptionResult::Handled
            ));
            assert!(mm.state.read().mappings.get(minus2).is_some());
            mm.unmap(unrelated, page_size).unwrap();

            let minus3 = (top_page - 3 * page_size).unwrap();
            assert!(matches!(
                simulate_not_present_fault(&mm, minus3, true),
                ExceptionResult::Handled
            ));
            assert_eq!(mm.state.read().mappings.get(minus3).unwrap().0, &(minus3..stack_end));
            assert_eq!(mm.get_mapping_count(), initial_count);
            assert_eq!(count_zx_mappings_in(&mm, minus3, stack_end), 1);
            assert_eq!(current_task.read_memory_to_vec(top_page, 8).unwrap(), vec![0x5a; 8]);
        })
        .await;
    }

    fn vmar_mmu_flags_at(mm: &MemoryManager, addr: UserAddress) -> zx::VmarFlagsExtended {
        let addr_ptr = addr.ptr();
        mm.mapping_context
            .user_vmar
            .maps_vec()
            .unwrap()
            .into_iter()
            .find_map(|info| {
                let details = info.details();
                let mapping = details.as_mapping()?;
                (info.base <= addr_ptr && addr_ptr < info.base + info.size)
                    .then_some(mapping.mmu_flags)
            })
            .expect("expected VMAR mapping covering addr")
    }

    #[::fuchsia::test]
    async fn test_uffd_populate_cross_uffd_multipage_returns_enotsup() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            let addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();
            let page1 = (addr + page_size).unwrap();

            let uffd_a = Arc::new(UserFault::new(Arc::downgrade(&mm)));
            let uffd_b = Arc::new(UserFault::new(Arc::downgrade(&mm)));
            uffd_a.initialize(UserFaultFeatures::SIGBUS);
            uffd_b.initialize(UserFaultFeatures::SIGBUS);
            mm.register_uffd(&uffd_a);
            mm.register_uffd(&uffd_b);
            mm.register_with_uffd(addr, page_size, &uffd_a, FaultRegisterMode::MISSING).unwrap();
            mm.register_with_uffd(page1, page_size, &uffd_b, FaultRegisterMode::MISSING).unwrap();

            assert_eq!(mm.zero_from_uffd(addr, 2 * page_size, &uffd_a), error!(ENOTSUP));
            assert_eq!(vmar_mmu_flags_at(&mm, addr), zx::VmarFlagsExtended::empty());
            assert_eq!(vmar_mmu_flags_at(&mm, page1), zx::VmarFlagsExtended::empty());

            // Neither page was marked populated by the rejected cross-UFFD call.
            assert_eq!(mm.zero_from_uffd(addr, page_size, &uffd_a).unwrap(), page_size);
            assert_eq!(mm.zero_from_uffd(page1, page_size, &uffd_b).unwrap(), page_size);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_uffd_populate_concurrent_exclusion() {
        spawn_kernel_and_run(async |current_task| {
            const ITERATIONS: usize = 64;
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            let addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();

            let uffd = Arc::new(UserFault::new(Arc::downgrade(&mm)));
            uffd.initialize(UserFaultFeatures::SIGBUS);
            mm.register_uffd(&uffd);
            mm.register_with_uffd(addr, page_size, &uffd, FaultRegisterMode::MISSING).unwrap();

            let start_barrier = Arc::new(std::sync::Barrier::new(2));
            let (res_tx, res_rx) = std::sync::mpsc::channel();
            let mm_worker = Arc::clone(&mm);
            let uffd_worker = Arc::clone(&uffd);
            let worker_start = Arc::clone(&start_barrier);
            let worker = std::thread::spawn(move || {
                let payload_b = vec![b'B'; page_size];
                for _ in 0..ITERATIONS {
                    worker_start.wait();
                    let res = mm_worker.fill_from_uffd(addr, &payload_b, page_size, &uffd_worker);
                    res_tx.send(res).unwrap();
                }
            });

            let payload_a = vec![b'A'; page_size];
            for _ in 0..ITERATIONS {
                start_barrier.wait();
                let first = mm.fill_from_uffd(addr, &payload_a, page_size, &uffd);
                let second = res_rx.recv().unwrap();

                let expected_byte = match (first, second) {
                    (Ok(len), Err(err)) => {
                        assert_eq!(len, page_size);
                        assert_eq!(err, errno!(EEXIST));
                        b'A'
                    }
                    (Err(err), Ok(len)) => {
                        assert_eq!(len, page_size);
                        assert_eq!(err, errno!(EEXIST));
                        b'B'
                    }
                    other => panic!("expected one Ok and one EEXIST, got {other:?}"),
                };
                assert_eq!(
                    vmar_mmu_flags_at(&mm, addr),
                    zx::VmarFlagsExtended::PERM_READ | zx::VmarFlagsExtended::PERM_WRITE
                );
                let mut out = [0u8; 1];
                mm.read_memory_to_slice(addr, &mut out).unwrap();
                assert_eq!(out[0], expected_byte);

                mm.madvise(&current_task, addr, page_size, MADV_DONTNEED).unwrap();
                assert_eq!(vmar_mmu_flags_at(&mm, addr), zx::VmarFlagsExtended::empty());
            }
            worker.join().unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_uffd_concurrent_madvise_dontneed_and_populate() {
        spawn_kernel_and_run(async |current_task| {
            const ITERATIONS: usize = 64;
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            let addr = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .unwrap();

            let uffd = Arc::new(UserFault::new(Arc::downgrade(&mm)));
            uffd.initialize(UserFaultFeatures::SIGBUS);
            mm.register_uffd(&uffd);
            mm.register_with_uffd(addr, page_size, &uffd, FaultRegisterMode::MISSING).unwrap();

            let start_barrier = Arc::new(std::sync::Barrier::new(2));
            let end_barrier = Arc::new(std::sync::Barrier::new(2));
            let mm_worker = Arc::clone(&mm);
            let uffd_worker = Arc::clone(&uffd);
            let worker_start = Arc::clone(&start_barrier);
            let worker_end = Arc::clone(&end_barrier);
            let worker = std::thread::spawn(move || {
                let payload = vec![b'B'; page_size];
                for _ in 0..ITERATIONS {
                    worker_start.wait();
                    assert_eq!(
                        mm_worker.fill_from_uffd(addr, &payload, page_size, &uffd_worker),
                        Ok(page_size)
                    );
                    worker_end.wait();
                }
            });

            for _ in 0..ITERATIONS {
                start_barrier.wait();
                mm.madvise(&current_task, addr, page_size, MADV_DONTNEED).unwrap();
                end_barrier.wait();

                let flags = vmar_mmu_flags_at(&mm, addr);
                let mut byte = [0u8; 1];
                mm.read_memory_to_slice(addr, &mut byte).unwrap();
                if flags.is_empty() {
                    // `madvise` ran second: backing memory is zeroed and UFFD state is unpopulated.
                    assert_eq!(byte[0], 0);
                    assert_eq!(mm.zero_from_uffd(addr, page_size, &uffd), Ok(page_size));
                } else {
                    // `fill_from_uffd` ran second: VMAR permissions, bytes, and UFFD state match.
                    assert_eq!(
                        flags,
                        zx::VmarFlagsExtended::PERM_READ | zx::VmarFlagsExtended::PERM_WRITE
                    );
                    assert_eq!(byte[0], b'B');
                    assert_eq!(mm.zero_from_uffd(addr, page_size, &uffd), error!(EEXIST));
                }
                // Reset back to unpopulated before the next iteration.
                mm.madvise(&current_task, addr, page_size, MADV_DONTNEED).unwrap();
                assert_eq!(vmar_mmu_flags_at(&mm, addr), zx::VmarFlagsExtended::empty());
            }

            worker.join().unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ensure_mapped_errors_and_permissions() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let base = mm
                .map_anonymous(
                    DesiredAddress::Any,
                    4 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .expect("map 4 pages");
            let second_page = (base + page_size).unwrap();
            let third_page = (base + 2 * page_size).unwrap();
            let fourth_page = (base + 3 * page_size).unwrap();
            // Guarantee an unmapped page immediately after the 3-page test range.
            mm.unmap(fourth_page, page_size).expect("unmap trailing guard page");

            // Unaligned start address (including zero-length) -> EINVAL.
            assert_eq!(
                mm.ensure_mapped((base + 1usize).unwrap(), page_size, ProtectionFlags::READ),
                error!(EINVAL)
            );
            assert_eq!(
                mm.ensure_mapped((base + 1usize).unwrap(), 0, ProtectionFlags::READ),
                error!(EINVAL)
            );
            // Zero-length aligned request returns Ok(()) even for unmapped addresses.
            assert_eq!(mm.ensure_mapped(UserAddress::NULL, 0, ProtectionFlags::READ), Ok(()));
            // `round_up_to_system_page_size()` overflow -> EINVAL.
            assert_eq!(mm.ensure_mapped(base, usize::MAX, ProtectionFlags::READ), error!(EINVAL));
            // Overflowing end address -> EINVAL.
            assert_eq!(
                mm.ensure_mapped(base, usize::MAX - page_size + 1, ProtectionFlags::READ),
                error!(EINVAL)
            );
            // Sub-range strictly inside a larger mapping -> Ok(()).
            assert_eq!(
                mm.ensure_mapped(
                    second_page,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                Ok(())
            );

            // Split permissions on the second page: page 0 RW, page 1 RO, page 2 RW.
            mm.protect(current_task, second_page, page_size, ProtectionFlags::READ)
                .expect("protect second page RO");
            assert_eq!(
                mm.ensure_mapped(base, page_size, ProtectionFlags::READ | ProtectionFlags::WRITE),
                Ok(())
            );
            // Sub-page length rounds up to page boundary.
            assert_eq!(mm.ensure_mapped(base, 1, ProtectionFlags::READ), Ok(()));
            assert_eq!(
                mm.ensure_mapped(
                    base,
                    page_size + 1,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(mm.ensure_mapped(second_page, 1, ProtectionFlags::WRITE), error!(EACCES));
            // Single RO mapping lacking WRITE -> EACCES.
            assert_eq!(
                mm.ensure_mapped(
                    second_page,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            // Single RO mapping lacking EXEC -> EACCES.
            assert_eq!(
                mm.ensure_mapped(second_page, page_size, ProtectionFlags::EXEC),
                error!(EACCES)
            );
            // Multi-mapping span crossing from RW page into RO page -> EACCES.
            assert_eq!(
                mm.ensure_mapped(
                    base,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(EACCES)
            );
            assert_eq!(mm.ensure_mapped(base, 3 * page_size, ProtectionFlags::READ), Ok(()));

            // `PROT_NONE` mapping: `empty()` succeeds while `READ` returns `EACCES`.
            mm.protect(current_task, base, page_size, ProtectionFlags::empty())
                .expect("protect first page PROT_NONE");
            assert_eq!(mm.ensure_mapped(base, page_size, ProtectionFlags::empty()), Ok(()));
            assert_eq!(mm.ensure_mapped(base, page_size, ProtectionFlags::READ), error!(EACCES));
            // `EXEC` permission succeeds on a readable executable mapping (including `READ` avoids
            // execute-only `riscv64` rejection tracked in https://fxbug.dev/418975186).
            mm.protect(
                current_task,
                third_page,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("protect third page RX");
            assert_eq!(mm.ensure_mapped(third_page, page_size, ProtectionFlags::EXEC), Ok(()));
            // Restore page 0 RW for the gap precedence checks below.
            mm.protect(
                current_task,
                base,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
            )
            .expect("restore first page RW");

            // Unmap the middle page and probe unmapped gap, interior gap, leading gap, and
            // trailing gap -> ENOMEM.
            mm.unmap(second_page, page_size).expect("unmap middle page");
            assert_eq!(
                mm.ensure_mapped(second_page, page_size, ProtectionFlags::READ),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.ensure_mapped(base, 2 * page_size, ProtectionFlags::READ),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.ensure_mapped(base, 3 * page_size, ProtectionFlags::READ),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.ensure_mapped(second_page, 2 * page_size, ProtectionFlags::READ),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.ensure_mapped(third_page, 2 * page_size, ProtectionFlags::READ),
                error!(ENOMEM)
            );

            // Mixed unmapped + insufficient-permission ranges return `ENOMEM` regardless of order.
            assert_eq!(
                mm.ensure_mapped(
                    third_page,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(ENOMEM)
            );
            assert_eq!(
                mm.ensure_mapped(
                    second_page,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                ),
                error!(ENOMEM)
            );

            mm.unmap(base, 3 * page_size).expect("cleanup");
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_zxio_maybe_faultable_copy_out_of_range() {
        let initial = [0x5au8; 32];
        let mut kernel_buf = initial;
        let page_size = *PAGE_SIZE as usize;
        let shared_range = shared_aspace_range();

        let cases = [
            (0usize, 1usize),
            (RESTRICTED_ASPACE_BASE - 1, 1),
            (RESTRICTED_ASPACE_BASE - 4, 8),
            (RESTRICTED_ASPACE_HIGHEST_ADDRESS - 8, 16),
            (RESTRICTED_ASPACE_HIGHEST_ADDRESS - 1, 2),
            (RESTRICTED_ASPACE_HIGHEST_ADDRESS, 1),
            (RESTRICTED_ASPACE_HIGHEST_ADDRESS, page_size),
            (shared_range.start - 1, 2),
            (shared_range.end - 8, 16),
            (shared_range.end, 1),
            (shared_range.end + page_size, 1),
            (RESTRICTED_ASPACE_HIGHEST_ADDRESS - 8, usize::MAX),
            (usize::MAX - 4, 8),
            (usize::MAX, 1),
        ];

        for (faultable_addr, count) in cases {
            // SAFETY: Each `faultable_addr..faultable_addr + count` falls outside
            // `RESTRICTED_ASPACE_RANGE`, inside Zircon's 1-page guard gap, past
            // `shared_range.end`, or overflows `usize`, so `zxio_maybe_faultable_copy_impl`
            // returns `false` before accessing either pointer.
            let copy_in_ok = unsafe {
                zxio_maybe_faultable_copy_impl(
                    kernel_buf.as_mut_ptr(),
                    faultable_addr as *const u8,
                    count,
                    /*ret_dest=*/ false,
                )
            };
            assert!(
                !copy_in_ok,
                "expected copy-in rejection for addr={faultable_addr:#x} count={count}"
            );
            assert_eq!(kernel_buf, initial);

            // SAFETY: Same as above, with the out-of-range pointer as `dest`.
            let copy_out_ok = unsafe {
                zxio_maybe_faultable_copy_impl(
                    faultable_addr as *mut u8,
                    kernel_buf.as_ptr(),
                    count,
                    /*ret_dest=*/ true,
                )
            };
            assert!(
                !copy_out_ok,
                "expected copy-out rejection for addr={faultable_addr:#x} count={count}"
            );
        }

        // Zero-length copies always succeed without accessing either pointer.
        // SAFETY: `count == 0` returns `true` immediately without dereferencing either pointer.
        assert!(unsafe {
            zxio_maybe_faultable_copy_impl(
                kernel_buf.as_mut_ptr(),
                RESTRICTED_ASPACE_HIGHEST_ADDRESS as *const u8,
                0,
                /*ret_dest=*/ false,
            )
        });
        // SAFETY: Same as above, with `ret_dest = true`.
        assert!(unsafe {
            zxio_maybe_faultable_copy_impl(
                RESTRICTED_ASPACE_HIGHEST_ADDRESS as *mut u8,
                kernel_buf.as_ptr(),
                0,
                /*ret_dest=*/ true,
            )
        });
    }

    #[::fuchsia::test]
    fn test_zxio_maybe_faultable_copy_normal_aspace() {
        let shared_range = shared_aspace_range();
        let assert_in_shared = |buf: &[u8]| {
            let start = buf.as_ptr() as usize;
            let end = start + buf.len();
            assert!(start >= shared_range.start, "{start:#x} < {:#x}", shared_range.start);
            assert!(end <= shared_range.end, "{end:#x} > {:#x}", shared_range.end);
        };

        let payload = b"normal-aspace-payload";
        let mut buf_a = payload.to_vec();
        let mut buf_b = vec![0u8; payload.len()];
        assert_in_shared(&buf_a);
        assert_in_shared(&buf_b);

        // SAFETY: `buf_a` and `buf_b` are valid, non-faulting, disjoint buffers inside
        // `shared_aspace_range()` of equal length.
        assert!(unsafe {
            zxio_maybe_faultable_copy_impl(
                buf_b.as_mut_ptr(),
                buf_a.as_ptr(),
                buf_a.len(),
                /*ret_dest=*/ true,
            )
        });
        assert_eq!(buf_b, payload);

        let reverse_payload = b"reverse-normal-string";
        assert_eq!(reverse_payload.len(), buf_b.len());
        buf_b.copy_from_slice(reverse_payload);
        // SAFETY: `buf_a` and `buf_b` are valid, non-faulting, disjoint buffers inside
        // `shared_aspace_range()` of equal length.
        assert!(unsafe {
            zxio_maybe_faultable_copy_impl(
                buf_a.as_mut_ptr(),
                buf_b.as_ptr(),
                buf_b.len(),
                /*ret_dest=*/ false,
            )
        });
        assert_eq!(buf_a, reverse_payload);
    }

    #[::fuchsia::test]
    async fn test_unified_transfer_straddling_ceiling_does_not_materialize_or_promote() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let file = new_memfd(
                current_task,
                b"top_page_memfd".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .unwrap();
            file.node().truncate(current_task, &file.name.mount, *PAGE_SIZE).unwrap();
            let fd = current_task.add_file(file, FdFlags::empty()).unwrap();

            let mm = current_task.mm().unwrap();
            let top_page = (mm.maximum_valid_user_address - *PAGE_SIZE).unwrap();
            let mapped = do_mmap(
                current_task,
                top_page,
                page_size,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_FIXED,
                fd,
                0,
            )
            .expect("mmap top page");
            assert_eq!(mapped, top_page);

            // Fork so the child's mapping is both `MappingMode::Lazy` and `LAZY_PRIVATE_FILE`.
            let child = current_task.clone_task_for_test(0, None);
            let child_mm = child.mm().unwrap();
            {
                let state = child_mm.state.read();
                let (_, mapping) = state.mappings.get(top_page).expect("top page mapped");
                assert_eq!(mapping.mapping_mode(), MappingMode::Lazy);
                assert!(mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
            }

            let straddle = (top_page + (page_size - 8)).unwrap();
            let mut read_buf = [MaybeUninit::<u8>::uninit(); 16];
            assert_eq!(
                child_mm.unified_read_memory_partial(&child, straddle, &mut read_buf).unwrap_err(),
                errno!(EFAULT)
            );
            assert_eq!(
                child_mm.unified_write_memory_partial(&child, straddle, &[0xaa; 16]),
                error!(EFAULT)
            );
            assert_eq!(child_mm.unified_zero(&child, straddle, 16), error!(EFAULT));

            // Below `base_addr` and overflowing ranges also return `EFAULT` upfront.
            let below_base = (child_mm.base_addr - 8usize).unwrap();
            let overflow = UserAddress::from_ptr(usize::MAX - 4);
            assert_eq!(
                child_mm.unified_write_memory_partial(&child, below_base, &[1; 16]),
                error!(EFAULT)
            );
            assert_eq!(child_mm.unified_zero(&child, overflow, 16), error!(EFAULT));

            // The failing transfers must not materialize the lazy mapping or CoW-promote it.
            let state = child_mm.state.read();
            let (_, mapping) = state.mappings.get(top_page).expect("top page still mapped");
            assert_eq!(mapping.mapping_mode(), MappingMode::Lazy);
            assert!(mapping.flags().contains(MappingFlags::LAZY_PRIVATE_FILE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mlock_shadow_process_is_vmo_pinned() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let vmo = zx::Vmo::create(2 * page_size as u64).expect("vmo");
            let koid = vmo.koid().expect("koid");

            assert!(MlockShadowProcess::peek(kernel).is_none());

            let shadow = MlockShadowProcess::get_or_try_init(kernel).expect("shadow");
            assert!(!shadow.is_vmo_pinned(koid));

            let pin1 = shadow.pin_pages(&vmo, 0, page_size).expect("pin1");
            {
                // Verify LockDep ordering: `peek` and `is_vmo_pinned` are safe while holding
                // `mm.state.read()`.
                let _state = mm.state.read();
                let peeked = MlockShadowProcess::peek(kernel).expect("peeked shadow");
                assert!(peeked.is_vmo_pinned(koid));
            }

            let pin2 = pin1.pin_in_same_vmar(&vmo, page_size as u64, page_size).expect("pin2");
            assert!(shadow.is_vmo_pinned(koid));

            drop(pin1);
            assert!(shadow.is_vmo_pinned(koid));

            drop(pin2);
            assert!(!shadow.is_vmo_pinned(koid));
        })
        .await;
    }
}
