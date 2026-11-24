// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Sources for the memory-related `/proc/[pid]` files: `maps`, `smaps`, `smaps_rollup` and
//! `pagemap`.

use crate::mm::memory_manager::ReleasedMappings;
use crate::mm::{
    Mapping, MappingAccess, MappingBacking, MappingFlags, MappingMode, MappingNameRef,
    MemoryManager, MemoryManagerState, PAGE_SIZE, SelfStatsCacheMode,
};
use crate::security;
use crate::task::{CurrentTask, Task, TaskContainer};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::pseudo::dynamic_file::{
    DynamicFile, DynamicFileBuf, DynamicFileSource, SequenceFileSource,
};
use crate::vfs::{
    FileObject, FileOps, FsContext, FsString, fileops_impl_noop_sync, fileops_impl_seekable,
};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use starnix_logging::track_stub;
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::user_address::UserAddress;
use std::hash::Hasher;
use std::ops::Range;
use std::sync::{Arc, Weak};
use zerocopy::IntoBytes;

/// Caches the most recently resolved file path while formatting `/proc/[pid]/maps` or `smaps`.
///
/// Mapped files (such as shared libraries) are typically split into several adjacent mappings
/// (`r--p`, `r-xp`, `r--p`, `rw-p`) backed by separate `FileMapping` instances that reference the
/// same `NamespaceNode`. Caching the last resolved path avoids repeating the `DirEntry` parent
/// walk and `FsString` allocation for each segment.
///
/// Entries are keyed by the `Arc` pointers of `NamespaceNode::mount` and `NamespaceNode::entry`.
/// Comparing raw pointer addresses is sound because the caller holds the `MemoryManagerState`
/// read lock for the lifetime of the cache, keeping all mappings and their `NamespaceNode` `Arc`s
/// alive so their addresses cannot be freed or reused.
#[derive(Default)]
struct FilePathCache {
    last: Option<((Option<usize>, usize), FsString)>,
}

impl FilePathCache {
    fn key(file: &crate::vfs::FileMapping) -> (Option<usize>, usize) {
        let name = file.name();
        (name.mount.as_ref().map(|m| Arc::as_ptr(m) as usize), Arc::as_ptr(&name.entry) as usize)
    }

    fn get_or_resolve(
        &mut self,
        file: &crate::vfs::FileMapping,
        task: &Task,
        fs_context: Option<&FsContext>,
    ) -> Result<&[u8], Errno> {
        let key = Self::key(file);
        if self.last.as_ref().is_none_or(|(cached_key, _)| *cached_key != key) {
            let name = file.name();
            let path = if let Some(fs_context) = fs_context {
                name.path(fs_context)
            } else {
                name.path(&*task.fs()?)
            };
            self.last = Some((key, path));
        }
        Ok(self.last.as_ref().unwrap().1.as_slice())
    }
}

/// Write one line of the memory map intended for adding to `/proc/self/maps`.
fn write_map(
    task: &Task,
    fs_context: Option<&FsContext>,
    sink: &mut DynamicFileBuf,
    state: &MemoryManagerState,
    range: &Range<UserAddress>,
    map: &Mapping,
    file_path_cache: &mut FilePathCache,
) -> Result<(), Errno> {
    let line_length = write!(
        sink,
        "{:08x}-{:08x} {}{}{}{} {:08x} 00:00 {} ",
        range.start.ptr(),
        range.end.ptr(),
        if map.can_read() { 'r' } else { '-' },
        if map.can_write() { 'w' } else { '-' },
        if map.can_exec() { 'x' } else { '-' },
        if map.flags().contains(MappingFlags::SHARED) { 's' } else { 'p' },
        match state.get_mapping_backing(map) {
            MappingBacking::Memory(backing) => backing.address_to_offset(range.start),
            MappingBacking::PrivateAnonymous => 0,
        },
        if let MappingNameRef::File(file) = &map.name() { file.node().ino } else { 0 }
    )?;
    let fill_to_name = |sink: &mut DynamicFileBuf| {
        // The filename goes at >= the 74th column (73rd when zero indexed)
        const SPACES: [u8; 73] = [b' '; 73];
        if line_length < SPACES.len() {
            sink.write(&SPACES[line_length..]);
        }
    };
    match &map.name() {
        MappingNameRef::None | MappingNameRef::AioContext(_) => {
            if map.flags().contains(MappingFlags::SHARED)
                && map.flags().contains(MappingFlags::ANONYMOUS)
            {
                // See proc(5), "/proc/[pid]/map_files/"
                fill_to_name(sink);
                sink.write(b"/dev/zero (deleted)");
            }
        }
        MappingNameRef::Stack => {
            fill_to_name(sink);
            sink.write(b"[stack]");
        }
        MappingNameRef::Heap => {
            fill_to_name(sink);
            sink.write(b"[heap]");
        }
        MappingNameRef::Vdso => {
            fill_to_name(sink);
            sink.write(b"[vdso]");
        }
        MappingNameRef::Vvar => {
            fill_to_name(sink);
            sink.write(b"[vvar]");
        }
        MappingNameRef::File(file) => {
            fill_to_name(sink);
            // File names can have newlines that need to be escaped before printing.
            // According to https://man7.org/linux/man-pages/man5/proc.5.html the only
            // escaping applied to paths is replacing newlines with an octal sequence.
            let path = file_path_cache.get_or_resolve(file, task, fs_context)?;
            if !path.contains(&b'\n') {
                sink.write(path);
            } else {
                sink.write_iter(
                    path.iter()
                        .flat_map(|b| if *b == b'\n' { b"\\012" } else { std::slice::from_ref(b) })
                        .copied(),
                );
            }
        }
        MappingNameRef::Vma(name) => {
            fill_to_name(sink);
            if map.flags().contains(MappingFlags::SHARED) {
                sink.write(b"[anon_shmem:");
            } else {
                sink.write(b"[anon:");
            }
            sink.write(name.as_bytes());
            sink.write(b"]");
        }
        MappingNameRef::Ashmem(name) => {
            fill_to_name(sink);
            sink.write(b"/dev/ashmem/");
            sink.write(name.as_bytes());
        }
    }
    sink.write(b"\n");
    Ok(())
}

/// Implements `/proc/self/maps`.
#[derive(Clone)]
pub struct ProcMapsFile {
    mm: Weak<MemoryManager>,
    target: TaskContainer,
}
impl ProcMapsFile {
    pub fn new(task: Arc<Task>, target: TaskContainer) -> DynamicFile<Self> {
        // "maps" is empty for kthreads, rather than inaccessible.
        let mm = task.mm().map_or_else(|_| Weak::default(), |mm| Arc::downgrade(&mm));
        DynamicFile::new(Self { mm, target })
    }
}

const MAPS_BATCH_SLACK_BYTES: usize = 256;

impl SequenceFileSource for ProcMapsFile {
    type Cursor = UserAddress;

    fn next(
        &self,
        _current_task: &CurrentTask,
        cursor: UserAddress,
        sink: &mut DynamicFileBuf,
    ) -> Result<Option<UserAddress>, Errno> {
        let task = self.target.get_task()?;
        // /proc/<pid>/maps is empty for kthreads and tasks whose memory manager has changed.
        let Some(mm) = self.mm.upgrade() else {
            return Ok(None);
        };
        let fs_context = task.fs().ok();
        let page_size = *PAGE_SIZE as usize;
        sink.reserve(page_size.saturating_add(MAPS_BATCH_SLACK_BYTES));
        let state = mm.state.read();
        let fs_context_ref = fs_context.as_deref();
        let target_len = sink.len().saturating_add(page_size);
        let mut file_path_cache = FilePathCache::default();

        for (range, map) in
            state.mappings.range(cursor..).filter(|(range, _)| cursor <= range.start)
        {
            write_map(&task, fs_context_ref, sink, &state, range, map, &mut file_path_cache)?;
            if sink.len() >= target_len {
                return Ok(Some(range.end));
            }
        }
        Ok(None)
    }
}

#[derive(Clone)]
pub struct ProcSmapsFile {
    mm: Weak<MemoryManager>,
    target: TaskContainer,
}
impl ProcSmapsFile {
    pub fn new(task: Arc<Task>, target: TaskContainer) -> DynamicFile<Self> {
        // "smaps" is empty for kthreads, rather than inaccessible.
        let mm = task.mm().map_or_else(|_| Weak::default(), |mm| Arc::downgrade(&mm));
        DynamicFile::new(Self { mm, target })
    }

    /// Compute the commited bytes in each memory mapping, using the `zx_mappings`.
    /// `zx_mappings` must be in base-pointer order, which is guaranteed if obtained from
    /// ZX_INFO_VMAR_MAPS from
    /// [zx_object_get_info](https://fuchsia.dev/reference/syscalls/object_get_info).
    fn compute_committed_bytes(
        mm: &MemoryManager,
        state: &MemoryManagerState,
        zx_mappings: &[zx::MapInfo],
    ) -> Vec<u64> {
        let mut committed_bytes_vec = Vec::with_capacity(zx_mappings.len());
        let mut zx_idx = 0;
        for (mm_range, mm_mapping) in state.mappings.iter() {
            let mm_start = mm_range.start.ptr();
            let mm_end = mm_range.end.ptr();
            let mut committed_bytes = 0;
            while let Some(zx_mapping) = zx_mappings.get(zx_idx) {
                let details = zx_mapping.details();
                // Non-mappings have no committed bytes, we can skip.
                let Some(zx_details) = details.as_mapping() else {
                    zx_idx += 1;
                    continue;
                };
                let zx_start = zx_mapping.base;
                let zx_end = zx_start + zx_mapping.size;
                assert!(
                    zx_end > mm_start,
                    "Zircon mapping that isn't mapped from starnix: {zx_details:?}"
                );
                if zx_start >= mm_end {
                    // This mapping starts in a later MemoryManager mapping
                    break;
                }

                // TODO(https://fxbug.dev/419882465): It can happen that the same Zircon mapping
                // is covered by more than one Starnix mapping. In this case we don't have
                // enough granularity to answer the question of how many committed bytes belong
                // to one mapping or another. Make a best-effort approximation by dividing the
                // committed bytes of a Zircon mapping proportionally.
                let intersect_size =
                    std::cmp::min(mm_end, zx_end) - std::cmp::max(mm_start, zx_start);
                committed_bytes += if intersect_size != zx_mapping.size {
                    let part = intersect_size as f32 / zx_mapping.size as f32;
                    (part * zx_details.committed_bytes as f32) as u64
                } else {
                    zx_details.committed_bytes as u64
                };
                assert_eq!(
                    match state.get_mapping_backing(mm_mapping) {
                        MappingBacking::Memory(m) => m.memory().get_koid(),
                        MappingBacking::PrivateAnonymous =>
                            mm.mapping_context.private_anonymous.backing.get_koid(),
                    },
                    zx_details.vmo_koid,
                    "MemoryManager and Zircon must agree on which VMO is mapped in this range",
                );
                if zx_end <= mm_end {
                    zx_idx += 1;
                } else {
                    break;
                }
            }
            committed_bytes_vec.push(committed_bytes);
        }
        committed_bytes_vec
    }
}

const ESTIMATED_SMAPS_ENTRY_BYTES: usize = 512;

impl DynamicFileSource for ProcSmapsFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let page_size_kb = *PAGE_SIZE / 1024;
        let task = self.target.get_task()?;
        // /proc/<pid>/smaps is empty for kthreads and tasks whose memory manager has changed.
        let Some(mm) = self.mm.upgrade() else {
            return Ok(());
        };

        // Ensure any lazy mappings are mapped into the user vmar so their committed
        // bytes can be discovered through Zircon map info. We only map actual mappings
        // in `state.mappings` rather than the entire 48-bit address space.
        let lazy_ranges: SmallVec<[_; 4]> = {
            let state = mm.state.read();
            state
                .mappings
                .iter()
                .filter(|(_, m)| m.mapping_mode() == MappingMode::Lazy)
                .map(|(range, _)| (range.start, Some(range.end - range.start)))
                .collect()
        };
        if !lazy_ranges.is_empty() {
            let mut state = mm.state.write();
            let mut released_mappings = ReleasedMappings::default();
            let result = state.ensure_ranges_mapped_in_user_vmar_for_access(
                lazy_ranges,
                MappingAccess::ForReading,
                &mm.mapping_context,
                &mut released_mappings,
            );
            released_mappings.finalize(state);
            result?;
        }

        let fs_context = task.fs().ok();
        let fs_context_ref = fs_context.as_deref();

        let state = mm.state.read();
        let committed_bytes_vec = mm.with_zx_mappings(current_task, |zx_mappings| {
            Self::compute_committed_bytes(&mm, &state, zx_mappings)
        });
        sink.reserve(committed_bytes_vec.len() * ESTIMATED_SMAPS_ENTRY_BYTES);

        let mut share_count_cache: FxHashMap<zx::Koid, u64> = FxHashMap::default();
        let mut file_path_cache = FilePathCache::default();

        for ((mm_range, mm_mapping), committed_bytes) in
            state.mappings.iter().zip(committed_bytes_vec.into_iter())
        {
            write_map(
                &task,
                fs_context_ref,
                sink,
                &state,
                mm_range,
                mm_mapping,
                &mut file_path_cache,
            )?;

            let size_kb = (mm_range.end.ptr() - mm_range.start.ptr()) / 1024;
            let rss_kb = committed_bytes / 1024;

            if rss_kb == 0 {
                // Keep the zeroed fields in the format string literal so `write!` copies them as
                // static slices instead of formatting and padding 8 separate zero integers at
                // runtime.
                write!(
                    sink,
                    "Size:           {size_kb:>8} kB\n\
                     Rss:                   0 kB\n\
                     Pss:                   0 kB\n\
                     Shared_Clean:          0 kB\n\
                     Shared_Dirty:          0 kB\n\
                     Private_Clean:         0 kB\n\
                     Private_Dirty:         0 kB\n\
                     Anonymous:             0 kB\n\
                     KernelPageSize: {page_size_kb:>8} kB\n\
                     MMUPageSize:    {page_size_kb:>8} kB\n\
                     Locked:                0 kB\n\
                     VmFlags: "
                )?;
            } else {
                // TODO(https://fxbug.dev/419882465): With the shadow process pin flavor, the mlock
                // shadow process maps the VMOs it pins, which adds one to their share count, and
                // so lowers the PSS (and `Locked:`) of the locked mappings. Don't count it.
                let share_count = match state.get_mapping_backing(mm_mapping) {
                    MappingBacking::Memory(backing) => {
                        let memory = backing.memory();
                        let koid = memory.get_koid();
                        if let Some(count) = share_count_cache.get(&koid) {
                            *count
                        } else {
                            let count = if memory.is_clock() {
                                // Clock memory mappings are not shared in a meaningful way.
                                1
                            } else {
                                let memory_info = memory.info()?;
                                memory_info.share_count as u64
                            };
                            let _ = share_count_cache.insert(koid, count);
                            count
                        }
                    }
                    MappingBacking::PrivateAnonymous => {
                        1 // Private mapping
                    }
                };

                let is_shared = share_count > 1;

                let pss_kb = if is_shared { rss_kb / share_count } else { rss_kb };

                track_stub!(TODO("https://fxbug.dev/322874967"), "smaps dirty pages");
                let (shared_dirty_kb, private_dirty_kb) = (0, 0);
                let shared_clean_kb = if is_shared { rss_kb } else { 0 };
                let private_clean_kb = if is_shared { 0 } else { rss_kb };

                let anonymous_kb = if mm_mapping.private_anonymous() { rss_kb } else { 0 };
                let locked_kb =
                    if mm_mapping.flags().contains(MappingFlags::LOCKED) { pss_kb } else { 0 };
                write!(
                    sink,
                    "Size:           {size_kb:>8} kB\n\
                     Rss:            {rss_kb:>8} kB\n\
                     Pss:            {pss_kb:>8} kB\n\
                     Shared_Clean:   {shared_clean_kb:>8} kB\n\
                     Shared_Dirty:   {shared_dirty_kb:>8} kB\n\
                     Private_Clean:  {private_clean_kb:>8} kB\n\
                     Private_Dirty:  {private_dirty_kb:>8} kB\n\
                     Anonymous:      {anonymous_kb:>8} kB\n\
                     KernelPageSize: {page_size_kb:>8} kB\n\
                     MMUPageSize:    {page_size_kb:>8} kB\n\
                     Locked:         {locked_kb:>8} kB\n\
                     VmFlags: "
                )?;
            }

            mm_mapping.write_vm_flags(sink);
            sink.write(b"\n");

            track_stub!(TODO("https://fxbug.dev/297444691"), "optional smaps fields");
        }

        Ok(())
    }
}

/// Implements `/proc/<pid>/smaps_rollup`.
#[derive(Clone)]
pub struct ProcSmapsRollupFile {
    mm: Weak<MemoryManager>,
    target: TaskContainer,
}
impl ProcSmapsRollupFile {
    // Linux 6.6 allows open() without an mm and fails with ESRCH on read(). Linux 6.11+
    // fails with ESRCH on open(). Match Linux 6.6 since Starnix targets 6.6.
    pub fn new(task: Arc<Task>, target: TaskContainer) -> DynamicFile<Self> {
        let mm = task.mm().map_or_else(|_| Weak::default(), |mm| Arc::downgrade(&mm));
        DynamicFile::new(Self { mm, target })
    }
}
impl DynamicFileSource for ProcSmapsRollupFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let _task = self.target.get_task()?;
        let Some(mm) = self.mm.upgrade() else {
            return error!(ESRCH);
        };

        let mem_stats = mm.get_stats(current_task, SelfStatsCacheMode::AllowCached);
        let rss_kb = mem_stats.vm_rss / 1024;
        let anon_kb = mem_stats.rss_anonymous / 1024;
        let file_kb = mem_stats.rss_file / 1024;
        let shmem_kb = mem_stats.rss_shared / 1024;
        let swap_kb = mem_stats.vm_swap / 1024;
        // TODO(https://fxbug.dev/419882465): Report the PSS of the locked mappings, not their RSS.
        let locked_kb = mem_stats.rss_locked / 1024;

        // Anonymous memory is private dirty (heap/stack/anon).
        let private_dirty_kb = anon_kb;
        // File-backed and shared memory are clean pages shared across processes.
        let shared_clean_kb = file_kb + shmem_kb;
        let private_clean_kb = 0;
        // Proportional Set Size: private memory + proportional share of shared clean pages.
        // Assuming an average sharing factor of ~5 across system processes for file mappings.
        let pss_file_kb = file_kb / 5;
        let pss_shmem_kb = shmem_kb / 5;
        let pss_kb = anon_kb + pss_file_kb + pss_shmem_kb;

        writeln!(sink, "00000000-ffffffffffffffff ---p 00000000 00:00 0 [rollup]")?;
        writeln!(sink, "Rss:            {rss_kb:>8} kB")?;
        writeln!(sink, "Pss:            {pss_kb:>8} kB")?;
        writeln!(sink, "Pss_Dirty:             0 kB")?;
        writeln!(sink, "Pss_Anon:       {anon_kb:>8} kB")?;
        writeln!(sink, "Pss_File:       {pss_file_kb:>8} kB")?;
        writeln!(sink, "Pss_Shmem:      {pss_shmem_kb:>8} kB")?;
        writeln!(sink, "Shared_Clean:   {shared_clean_kb:>8} kB")?;
        writeln!(sink, "Shared_Dirty:          0 kB")?;
        writeln!(sink, "Private_Clean:  {private_clean_kb:>8} kB")?;
        writeln!(sink, "Private_Dirty:  {private_dirty_kb:>8} kB")?;
        writeln!(sink, "Referenced:     {rss_kb:>8} kB")?;
        writeln!(sink, "Anonymous:      {anon_kb:>8} kB")?;
        writeln!(sink, "KSM:                   0 kB")?;
        writeln!(sink, "LazyFree:              0 kB")?;
        writeln!(sink, "AnonHugePages:         0 kB")?;
        writeln!(sink, "ShmemPmdMapped:        0 kB")?;
        writeln!(sink, "FilePmdMapped:         0 kB")?;
        writeln!(sink, "Shared_Hugetlb:        0 kB")?;
        writeln!(sink, "Private_Hugetlb:       0 kB")?;
        writeln!(sink, "Swap:           {swap_kb:>8} kB")?;
        writeln!(sink, "SwapPss:        {swap_kb:>8} kB")?;
        writeln!(sink, "Locked:         {locked_kb:>8} kB")?;
        Ok(())
    }
}

const PAGEMAP_PFN_MASK: u64 = (1u64 << 55) - 1;

/// Computes a synthetic 55-bit Page Frame Number (PFN) for `/proc/<pid>/pagemap`.
///
/// Linux pagemap entries reserve bits 0..54 for the physical page frame number.
/// Because Zircon does not expose physical RAM addresses to userspace, Starnix
/// synthesizes pseudo-PFNs by hashing the backing Zircon VMO's KOID to generate a
/// 55-bit base address and adding the page offset within that VMO.
///
/// Tradeoffs:
/// - Mappings in different processes that share the same underlying VMO at the same offset
///   (such as shared libraries like `libc.so` or shared ashmem) produce identical pseudo-PFNs,
///   allowing memory tools (e.g. `procrank`, `librank`) to accurately compute proportional set
///   sizes (PSS).
/// - Unrelated processes with private memory at identical virtual addresses have distinct
///   private VMO KOIDs and will not falsely collide.
/// - Consecutive virtual pages within the same VMO mapping have strictly adjacent pseudo-PFNs
///   (`pfn + 1`).
/// - On `fork()`, Zircon creates a child snapshot VMO with a new KOID for private memory,
///   meaning parent and child private pages will have different pseudo-PFNs immediately
///   rather than waiting for Copy-on-Write modifications. As a result, memory might end up
///   significantly bigger in accounting tools (in particular, RELRO pages will be over-counted
///   for processes forked from the zygote).
fn compute_pseudo_pfn(koid: zx::Koid, vmo_page_idx: u64) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write_u64(koid.raw_koid());
    hasher.finish().wrapping_add(vmo_page_idx) & PAGEMAP_PFN_MASK
}

/// Implements `/proc/<pid>/pagemap`.
#[derive(Clone)]
pub struct ProcPagemapFile {
    mm: Weak<MemoryManager>,
    can_read_pfn: bool,
}

impl ProcPagemapFile {
    pub fn new(current_task: &CurrentTask, task: &Task) -> Self {
        let mm = task.mm().map_or_else(|_| Weak::default(), |mm| Arc::downgrade(&mm));
        let can_read_pfn =
            security::is_task_capable_noaudit(current_task, starnix_uapi::auth::CAP_SYS_ADMIN);
        Self { mm, can_read_pfn }
    }

    // Bit 63 indicates the page is present in RAM, bit 61 indicates file-page or
    // shared-anon, and bit 57 indicates an exclusively mapped page (anonymous private).
    //
    // On Linux, bit 63 indicates physical hardware residency in CPU page tables. Zircon
    // uses demand paging and does not expose per-page commit/PTE status to userspace
    // without faulting in the page. We treat all registered mappings as present so tools
    // (e.g. procrank, librank, showmap) can query page sharing, while aggregate resident
    // sizes (RSS) are obtained from /proc/<pid>/smaps.
    #[inline]
    fn compute_entry_flags(mm_mapping: &Mapping) -> u64 {
        let is_shared = mm_mapping.flags().contains(MappingFlags::SHARED);
        let is_file = matches!(mm_mapping.name(), MappingNameRef::File(_));
        (1u64 << 63) | if is_shared || is_file { 1u64 << 61 } else { 1u64 << 57 }
    }

    #[inline]
    fn compute_start_pfn(
        mm: &MemoryManager,
        state: &MemoryManagerState,
        mm_mapping: &Mapping,
        addr: UserAddress,
        page_size: usize,
    ) -> u64 {
        let (koid, vmo_offset) = match state.get_mapping_backing(mm_mapping) {
            MappingBacking::Memory(backing) => {
                (backing.memory().get_koid(), backing.address_to_offset(addr))
            }
            MappingBacking::PrivateAnonymous => {
                (mm.mapping_context.private_anonymous.backing.get_koid(), addr.ptr() as u64)
            }
        };
        compute_pseudo_pfn(koid, vmo_offset / page_size as u64)
    }

    #[inline]
    fn fill_contiguous_entries(slice: &mut [u64], flags: u64, start_pfn: u64, can_read_pfn: bool) {
        if !can_read_pfn {
            slice.fill(flags);
            return;
        }
        if start_pfn + (slice.len() as u64) <= PAGEMAP_PFN_MASK {
            let base_entry = flags | start_pfn;
            for (i, entry) in slice.iter_mut().enumerate() {
                *entry = base_entry + (i as u64);
            }
        } else {
            for (i, entry) in slice.iter_mut().enumerate() {
                let pfn = start_pfn.wrapping_add(i as u64) & PAGEMAP_PFN_MASK;
                *entry = flags | pfn;
            }
        }
    }

    // Avoid inlining into `read` so the 4 KiB `chunk_buf` stack frame is not allocated on the
    // single-page fast path.
    #[inline(never)]
    fn read_multi_page(
        &self,
        mm: &MemoryManager,
        offset: usize,
        to_read: usize,
        dst: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let entry_size = std::mem::size_of::<u64>();
        let page_size = *PAGE_SIZE as usize;

        let unaligned_offset = offset % entry_size;
        let start_page_idx = offset / entry_size;
        let total_bytes_needed = unaligned_offset + to_read;
        let num_pages = (total_bytes_needed + entry_size - 1) / entry_size;
        let can_read_pfn = self.can_read_pfn;

        let Some(start_addr) = start_page_idx.checked_mul(page_size) else {
            return Ok(0);
        };
        let read_start_vaddr = UserAddress::from(start_addr as u64);
        let read_end_vaddr = start_page_idx
            .checked_add(num_pages)
            .and_then(|end_page| end_page.checked_mul(page_size))
            .map_or_else(|| UserAddress::from(u64::MAX), |addr| UserAddress::from(addr as u64));

        const CHUNK_PAGES: usize = 512;
        let mut chunk_buf = SmallVec::<[u64; CHUNK_PAGES]>::new();
        let mut pages_processed = 0;
        let mut bytes_written_total = 0;

        // Fast path: the entire requested range is contained within a single mapping.
        // Perform only one B-tree lookup and one VMO KOID hash across all chunks, and release
        // `mm.state.read()` before `dst.write_all` which may need `mm.state.write()` to
        // materialize lazy mappings in the destination buffer.
        let single_mapping_info = {
            let state = mm.state.read();
            if let Some((mm_range, mm_mapping)) = state.mappings.get(read_start_vaddr)
                && mm_range.end >= read_end_vaddr
            {
                let flags = Self::compute_entry_flags(mm_mapping);
                let base_pfn = if can_read_pfn {
                    Self::compute_start_pfn(mm, &state, mm_mapping, read_start_vaddr, page_size)
                } else {
                    0
                };
                Some((flags, base_pfn))
            } else {
                None
            }
        };
        if let Some((flags, base_pfn)) = single_mapping_info {
            while pages_processed < num_pages && bytes_written_total < to_read {
                let current_chunk_pages = std::cmp::min(CHUNK_PAGES, num_pages - pages_processed);
                let chunk_start_pfn =
                    base_pfn.wrapping_add(pages_processed as u64) & PAGEMAP_PFN_MASK;

                chunk_buf.resize(current_chunk_pages, 0);
                let chunk_slice = &mut chunk_buf[..current_chunk_pages];
                Self::fill_contiguous_entries(chunk_slice, flags, chunk_start_pfn, can_read_pfn);

                let byte_slice = chunk_slice.as_bytes();
                let chunk_byte_offset = if pages_processed == 0 { unaligned_offset } else { 0 };
                let chunk_available_bytes = byte_slice.len().saturating_sub(chunk_byte_offset);
                let chunk_write_len =
                    std::cmp::min(to_read - bytes_written_total, chunk_available_bytes);

                dst.write_all(&byte_slice[chunk_byte_offset..chunk_byte_offset + chunk_write_len])?;
                bytes_written_total += chunk_write_len;
                pages_processed += current_chunk_pages;
            }

            return Ok(bytes_written_total);
        }

        // General path: spans multiple mappings or unmapped memory.
        while pages_processed < num_pages && bytes_written_total < to_read {
            let chunk_start_page = start_page_idx + pages_processed;
            let current_chunk_pages = std::cmp::min(CHUNK_PAGES, num_pages - pages_processed);

            let chunk_start_vaddr = match chunk_start_page.checked_mul(page_size) {
                Some(addr) => UserAddress::from(addr as u64),
                None => break,
            };
            let chunk_end_vaddr =
                match (chunk_start_page + current_chunk_pages).checked_mul(page_size) {
                    Some(addr) => UserAddress::from(addr as u64),
                    None => UserAddress::from(u64::MAX),
                };

            chunk_buf.clear();
            chunk_buf.resize(current_chunk_pages, 0);
            let chunk_slice = &mut chunk_buf[..current_chunk_pages];

            {
                // Hold `mm.state.read()` only while snapshotting the pagemap entries for this
                // chunk, and release it before `dst.write_all` which may need `mm.state.write()`
                // to materialize lazy mappings in the destination buffer.
                let state = mm.state.read();

                for (mm_range, mm_mapping) in
                    state.mappings.range(chunk_start_vaddr..chunk_end_vaddr)
                {
                    let flags = Self::compute_entry_flags(mm_mapping);

                    let map_start_page = (mm_range.start.ptr() as usize) / page_size;
                    let map_end_page = (mm_range.end.ptr() as usize) / page_size;

                    let first_page = std::cmp::max(chunk_start_page, map_start_page);
                    let last_page =
                        std::cmp::min(chunk_start_page + current_chunk_pages, map_end_page);

                    let first_page_vaddr = UserAddress::from((first_page * page_size) as u64);
                    let start_pfn = if can_read_pfn {
                        Self::compute_start_pfn(mm, &state, mm_mapping, first_page_vaddr, page_size)
                    } else {
                        0
                    };

                    let sub_slice = &mut chunk_slice
                        [first_page - chunk_start_page..last_page - chunk_start_page];
                    Self::fill_contiguous_entries(sub_slice, flags, start_pfn, can_read_pfn);
                }
            }

            let byte_slice = chunk_slice.as_bytes();
            let chunk_byte_offset = if pages_processed == 0 { unaligned_offset } else { 0 };
            let chunk_available_bytes = byte_slice.len().saturating_sub(chunk_byte_offset);
            let chunk_write_len =
                std::cmp::min(to_read - bytes_written_total, chunk_available_bytes);

            dst.write_all(&byte_slice[chunk_byte_offset..chunk_byte_offset + chunk_write_len])?;
            bytes_written_total += chunk_write_len;
            pages_processed += current_chunk_pages;
        }

        Ok(bytes_written_total)
    }
}

impl FileOps for ProcPagemapFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        dst: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let Some(mm) = self.mm.upgrade() else {
            return Ok(0);
        };

        let to_read = std::cmp::min(dst.available(), 1024 * 1024);
        if to_read == 0 {
            return Ok(0);
        }

        let entry_size = std::mem::size_of::<u64>();
        let page_size = *PAGE_SIZE as usize;
        let unaligned_offset = offset % entry_size;

        // Ultra-fast path for single-page reads (the dominant case in procrank/smapinfo).
        if unaligned_offset + to_read <= entry_size {
            let start_page_idx = offset / entry_size;
            let Some(addr) = start_page_idx.checked_mul(page_size) else {
                return Ok(0);
            };
            let start_vaddr = UserAddress::from(addr as u64);
            let state = mm.state.read();
            let entry = if let Some((_, mm_mapping)) = state.mappings.get(start_vaddr) {
                let flags = Self::compute_entry_flags(mm_mapping);
                let pfn = if self.can_read_pfn {
                    Self::compute_start_pfn(&mm, &state, mm_mapping, start_vaddr, page_size)
                } else {
                    0
                };
                flags | pfn
            } else {
                0
            };
            drop(state);
            let bytes = entry.to_ne_bytes();
            dst.write_all(&bytes[unaligned_offset..unaligned_offset + to_read])?;
            return Ok(to_read);
        }

        self.read_multi_page(&mm, offset, to_read, dst)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        starnix_uapi::error!(EPERM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::memory_accessor::MemoryAccessor;
    use crate::mm::{MappingName, MappingOptions, ProtectionFlags};
    use crate::task::KernelFeatures;
    use crate::testing::*;
    use crate::vfs::{FileMapping, SeekTarget, VecOutputBuffer};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;

    #[::fuchsia::test]
    async fn test_pad_to_column_boundaries() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let state = mm.state.read();
            let fs_context = current_task.fs();
            let mapping_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::ANONYMOUS,
            );
            let range = UserAddress::from(0x10000)..UserAddress::from(0x20000);

            // Named mapping: verify name starts at column 74 (0-indexed byte 73).
            let mapping_vdso = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::Vdso,
                MappingMode::Eager,
            );
            let mut sink_named = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                Some(&fs_context),
                &mut sink_named,
                &state,
                &range,
                &mapping_vdso,
                &mut FilePathCache::default(),
            )
            .expect("write_map");
            let bytes_named: Vec<u8> = sink_named.into();
            assert_eq!(&bytes_named[..40], b"00010000-00020000 r--p 00000000 00:00 0 ");
            assert_eq!(&bytes_named[40..73], &[b' '; 33]);
            assert_eq!(&bytes_named[73..], b"[vdso]\n");

            // Anonymous unnamed mapping: verify trailing spaces omitted.
            let mapping_anon = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::None,
                MappingMode::Eager,
            );
            let mut sink = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                Some(&fs_context),
                &mut sink,
                &state,
                &range,
                &mapping_anon,
                &mut FilePathCache::default(),
            )
            .expect("write_map");
            let bytes: Vec<u8> = sink.into();
            let line = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(line, "00010000-00020000 r--p 00000000 00:00 0 \n");
            let trimmed = &line[..line.len() - 1];
            assert!(trimmed.len() < 73, "Anonymous mapping line should not be padded to column 73");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_smaps_file_path_caching() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let _ = root
                .create_node(
                    &current_task,
                    "file_a".into(),
                    FileMode::from_bits(0o777 | FileMode::IFREG.bits()),
                    DeviceId::NONE,
                )
                .expect("create file_a");
            let file_a =
                current_task.open_file("file_a".into(), OpenFlags::RDWR).expect("open file_a");
            let file_mapping_a = FileMapping::new(file_a.clone(), None).expect("file_mapping_a");
            let file_mapping_a2 = FileMapping::new(file_a, None).expect("file_mapping_a2");
            assert!(!Arc::ptr_eq(&file_mapping_a, &file_mapping_a2));

            let _ = root
                .create_node(
                    &current_task,
                    "file_b".into(),
                    FileMode::from_bits(0o777 | FileMode::IFREG.bits()),
                    DeviceId::NONE,
                )
                .expect("create file_b");
            let file_b =
                current_task.open_file("file_b".into(), OpenFlags::RDWR).expect("open file_b");
            let file_mapping_b = FileMapping::new(file_b, None).expect("file_mapping_b");

            let mm = current_task.mm().unwrap();
            let state = mm.state.read();
            let fs_context = current_task.fs();
            let fs_context_ref = Some(&*fs_context);

            let mapping_flags = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::empty(),
            );

            let mapping_a1 = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::File(file_mapping_a.clone()),
                MappingMode::Eager,
            );
            let mapping_a2 = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::File(file_mapping_a2.clone()),
                MappingMode::Eager,
            );
            let mapping_anon = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::None,
                MappingMode::Eager,
            );
            let mapping_b = Mapping::with_name(
                MappingBacking::PrivateAnonymous,
                mapping_flags,
                MappingName::File(file_mapping_b.clone()),
                MappingMode::Eager,
            );

            let mut file_path_cache = FilePathCache::default();

            // 1. Initial mapping with file_A: caches resolved path
            let range1 = UserAddress::from(0x10000)..UserAddress::from(0x20000);
            let mut sink1 = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                fs_context_ref,
                &mut sink1,
                &state,
                &range1,
                &mapping_a1,
                &mut file_path_cache,
            )
            .expect("write_map");
            let bytes1: Vec<u8> = sink1.into();
            let line1 = std::str::from_utf8(&bytes1).unwrap();
            assert!(line1.ends_with("/file_a\n"), "line1: {line1}");
            let expected_key_a = FilePathCache::key(&file_mapping_a);
            let (cached_key, cached_path) = file_path_cache.last.as_ref().expect("cached");
            assert_eq!(*cached_key, expected_key_a);
            assert_eq!(cached_path.as_slice(), b"/file_a");

            // 2. Adjacent mapping of a distinct FileMapping for the same file: verify cache hit
            let range2 = UserAddress::from(0x20000)..UserAddress::from(0x30000);
            let mut sink2 = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                fs_context_ref,
                &mut sink2,
                &state,
                &range2,
                &mapping_a2,
                &mut file_path_cache,
            )
            .expect("write_map");
            let bytes2: Vec<u8> = sink2.into();
            let line2 = std::str::from_utf8(&bytes2).unwrap();
            assert!(line2.ends_with("/file_a\n"), "line2: {line2}");
            assert_eq!(file_path_cache.last.as_ref().unwrap().0, expected_key_a);

            // 3. Interleaved mappings (file_A -> anonymous -> file_A):
            // Anonymous mapping does not touch or invalidate file_path_cache
            let range_anon = UserAddress::from(0x30000)..UserAddress::from(0x40000);
            let mut sink_anon = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                fs_context_ref,
                &mut sink_anon,
                &state,
                &range_anon,
                &mapping_anon,
                &mut file_path_cache,
            )
            .expect("write_map");
            let bytes_anon: Vec<u8> = sink_anon.into();
            let line_anon = std::str::from_utf8(&bytes_anon).unwrap();
            assert!(!line_anon.contains("file_a"), "anonymous line: {line_anon}");
            // Verify cache properly matches when returning to file_A
            assert_eq!(file_path_cache.last.as_ref().unwrap().0, expected_key_a);

            let range3 = UserAddress::from(0x40000)..UserAddress::from(0x50000);
            let mut sink3 = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                fs_context_ref,
                &mut sink3,
                &state,
                &range3,
                &mapping_a1,
                &mut file_path_cache,
            )
            .expect("write_map");
            let bytes3: Vec<u8> = sink3.into();
            let line3 = std::str::from_utf8(&bytes3).unwrap();
            assert!(line3.ends_with("/file_a\n"), "line3: {line3}");
            assert_eq!(file_path_cache.last.as_ref().unwrap().0, expected_key_a);

            // 4. Distinct files (file_A -> file_B): verify file_B is resolved and printed correctly without bleeding file_A's path
            let range_b = UserAddress::from(0x50000)..UserAddress::from(0x60000);
            let mut sink_b = DynamicFileBuf::default();
            write_map(
                &current_task.task,
                fs_context_ref,
                &mut sink_b,
                &state,
                &range_b,
                &mapping_b,
                &mut file_path_cache,
            )
            .expect("write_map");
            let bytes_b: Vec<u8> = sink_b.into();
            let line_b = std::str::from_utf8(&bytes_b).unwrap();
            assert!(line_b.ends_with("/file_b\n"), "line_b: {line_b}");
            assert!(!line_b.contains("file_a"), "line_b should not bleed file_a's path");
            let expected_key_b = FilePathCache::key(&file_mapping_b);
            assert_eq!(file_path_cache.last.as_ref().unwrap().0, expected_key_b);
            assert_eq!(file_path_cache.last.as_ref().unwrap().1.as_slice(), b"/file_b");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_smaps_generation() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                let _uncommitted = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
                let gap = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
                let committed = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
                current_task.mm().unwrap().unmap(gap, *PAGE_SIZE as usize).expect("unmap gap");
                current_task.write_memory(committed, &[0x42; 16]).expect("write committed page");
                let mm = current_task.mm().unwrap();
                assert_eq!(mm.get_mapping_count(), 2);
                let smaps = ProcSmapsFile {
                    mm: Arc::downgrade(&mm),
                    target: TaskContainer::from_task(&current_task.task),
                };
                let mut sink = DynamicFileBuf::default();
                smaps.generate(current_task, &mut sink).expect("generate");
                let bytes: Vec<u8> = sink.into();
                let content = std::str::from_utf8(&bytes).unwrap();
                let page_kb = *PAGE_SIZE / 1024;
                assert!(content.contains("Size:"));
                assert!(content.contains("Rss:                   0 kB"));
                assert!(content.contains(&format!("Rss:            {page_kb:>8} kB")));
                assert!(content.contains("VmFlags:"));
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    fn test_fill_contiguous_entries_vectorized() {
        let mut slice = [0u64; 512];
        let flags = 0x8000_0000_0000_0000;
        let start_pfn = 0x1000;
        ProcPagemapFile::fill_contiguous_entries(&mut slice, flags, start_pfn, true);
        for (i, &entry) in slice.iter().enumerate() {
            assert_eq!(entry, flags | (start_pfn + i as u64));
        }
    }

    #[::fuchsia::test]
    fn test_fill_contiguous_entries_overflow() {
        let mut slice = [0u64; 10];
        let flags = 0x8000_0000_0000_0000;
        let start_pfn = PAGEMAP_PFN_MASK - 5;
        ProcPagemapFile::fill_contiguous_entries(&mut slice, flags, start_pfn, true);
        for (i, &entry) in slice.iter().enumerate() {
            let expected_pfn = (start_pfn.wrapping_add(i as u64)) & PAGEMAP_PFN_MASK;
            assert_eq!(entry, flags | expected_pfn);
        }
        assert_eq!(slice[5], flags | PAGEMAP_PFN_MASK);
        assert_eq!(slice[6], flags | 0);
    }

    #[::fuchsia::test]
    fn test_fill_contiguous_entries_unprivileged() {
        let mut slice = [0u64; 10];
        let flags = 0x8000_0000_0000_0000;
        let start_pfn = 0x1000;
        ProcPagemapFile::fill_contiguous_entries(&mut slice, flags, start_pfn, false);
        for &entry in slice.iter() {
            assert_eq!(entry, flags);
        }
    }

    #[::fuchsia::test]
    async fn test_proc_maps_batched_next() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let _ = root
                .create_node(
                    &current_task,
                    "mapped_file_a".into(),
                    FileMode::from_bits(0o777 | FileMode::IFREG.bits()),
                    DeviceId::NONE,
                )
                .expect("create mapped_file_a");
            let file_a = current_task
                .open_file("mapped_file_a".into(), OpenFlags::RDWR)
                .expect("open mapped_file_a");
            let file_mapping_a = FileMapping::new(file_a, None).expect("file_mapping_a");

            let _ = root
                .create_node(
                    &current_task,
                    "mapped_file_b".into(),
                    FileMode::from_bits(0o777 | FileMode::IFREG.bits()),
                    DeviceId::NONE,
                )
                .expect("create mapped_file_b");
            let file_b = current_task
                .open_file("mapped_file_b".into(), OpenFlags::RDWR)
                .expect("open mapped_file_b");
            let file_mapping_b = FileMapping::new(file_b, None).expect("file_mapping_b");

            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let num_mappings = (3 * page_size) / 40;
            let base = mm
                .state
                .read()
                .find_next_unused_range((num_mappings + 10) * 2 * page_size)
                .unwrap();

            for i in 0..num_mappings {
                let addr = (base + (i * 2 * page_size)).unwrap();
                assert_eq!(map_memory(&current_task, addr, *PAGE_SIZE), addr);
            }

            // Insert adjacent split-protection mappings of the same FileMapping (file_mapping_a),
            // an interleaved anonymous mapping, and a distinct FileMapping (file_mapping_b) to
            // exercise cached_file_path hits, preservation across anonymous mappings, and misses.
            let file_base = (base + (num_mappings * 2 * page_size)).unwrap();
            let flags_ro = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::empty(),
            );
            let flags_rw = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ | ProtectionFlags::WRITE,
                MappingOptions::empty(),
            );
            let flags_anon = MappingFlags::from_access_flags_and_options(
                ProtectionFlags::READ,
                MappingOptions::ANONYMOUS,
            );
            {
                let mut state = mm.state.write();
                state.mappings.insert(
                    file_base..(file_base + page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::PrivateAnonymous,
                        flags_ro,
                        MappingName::File(file_mapping_a.clone()),
                        MappingMode::Eager,
                    ),
                );
                state.mappings.insert(
                    (file_base + page_size).unwrap()..(file_base + 2 * page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::PrivateAnonymous,
                        flags_rw,
                        MappingName::File(file_mapping_a.clone()),
                        MappingMode::Eager,
                    ),
                );
                state.mappings.insert(
                    (file_base + 2 * page_size).unwrap()..(file_base + 3 * page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::PrivateAnonymous,
                        flags_anon,
                        MappingName::None,
                        MappingMode::Eager,
                    ),
                );
                state.mappings.insert(
                    (file_base + 3 * page_size).unwrap()..(file_base + 4 * page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::PrivateAnonymous,
                        flags_ro,
                        MappingName::File(file_mapping_a.clone()),
                        MappingMode::Eager,
                    ),
                );
                state.mappings.insert(
                    (file_base + 4 * page_size).unwrap()..(file_base + 5 * page_size).unwrap(),
                    Mapping::with_name(
                        MappingBacking::PrivateAnonymous,
                        flags_ro,
                        MappingName::File(file_mapping_b),
                        MappingMode::Eager,
                    ),
                );
            }

            let source = ProcMapsFile {
                mm: Arc::downgrade(&mm),
                target: TaskContainer::from_task(&current_task.task),
            };

            let mut sink = DynamicFileBuf::default();
            let cursor = source
                .next(&current_task, UserAddress::default(), &mut sink)
                .expect("first next failed")
                .expect("expected remaining mappings after first batch");

            // A single next() call should batch multiple mappings up to >= PAGE_SIZE bytes.
            let first_len = sink.len();
            assert!(first_len >= page_size);

            // Calling next() again into a non-empty sink must batch another full PAGE_SIZE of
            // mappings rather than stopping after a single mapping.
            let second_cursor = source
                .next(&current_task, cursor, &mut sink)
                .expect("second next failed")
                .expect("expected remaining mappings after second batch");
            assert!(sink.len() >= first_len + page_size);
            let first_two_batches = Vec::<u8>::from(sink);
            let first_two_lines = first_two_batches.iter().filter(|&&b| b == b'\n').count();
            assert!(first_two_lines > 2);

            let mut all_batches_bytes = first_two_batches;
            let mut total_lines = first_two_lines;
            let mut next_cursor = Some(second_cursor);
            while let Some(c) = next_cursor {
                let mut batch_sink = DynamicFileBuf::default();
                next_cursor = source.next(&current_task, c, &mut batch_sink).expect("next failed");
                let batch_bytes = Vec::<u8>::from(batch_sink);
                total_lines += batch_bytes.iter().filter(|&&b| b == b'\n').count();
                all_batches_bytes.extend_from_slice(&batch_bytes);
            }

            assert_eq!(total_lines, mm.get_mapping_count());
            let all_maps_str = std::str::from_utf8(&all_batches_bytes).unwrap();
            assert_eq!(all_maps_str.lines().filter(|l| l.ends_with("/mapped_file_a")).count(), 3);
            assert_eq!(all_maps_str.lines().filter(|l| l.ends_with("/mapped_file_b")).count(), 1);

            // Verify small-buffer sequential reads and mid-batch seeks through DynamicFile
            // match the batched output byte-for-byte.
            let file = anon_test_file(
                &current_task,
                Box::new(ProcMapsFile::new(
                    current_task.task.clone(),
                    TaskContainer::from_task(&current_task.task),
                )),
                OpenFlags::RDONLY,
            );
            let mut small_reads_bytes = Vec::new();
            loop {
                let mut buf = VecOutputBuffer::new(128);
                let n = file.read(&current_task, &mut buf).expect("small read failed");
                if n == 0 {
                    break;
                }
                small_reads_bytes.extend_from_slice(&buf.data()[..n]);
            }
            assert_eq!(small_reads_bytes, all_batches_bytes);

            let seek_offset = page_size + 37;
            file.seek(&current_task, SeekTarget::Set(seek_offset as i64)).expect("seek failed");
            let mut seeked_bytes = Vec::new();
            loop {
                let mut buf = VecOutputBuffer::new(256);
                let n = file.read(&current_task, &mut buf).expect("seeked read failed");
                if n == 0 {
                    break;
                }
                seeked_bytes.extend_from_slice(&buf.data()[..n]);
            }
            assert_eq!(seeked_bytes, &all_batches_bytes[seek_offset..]);
        })
        .await;
    }
}
