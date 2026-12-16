// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_kernel as fkernel;
use starnix_core::mm::memory::ShmemRegistry;
use starnix_core::task::{CurrentTask, KernelStats};
use starnix_core::vfs::FsNodeOps;
use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
use starnix_logging::log_error;
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use std::sync::Arc;

#[derive(Clone)]
pub struct MeminfoFile {
    kernel_stats: Arc<KernelStats>,
    shmem_registry: Arc<ShmemRegistry>,
}

impl MeminfoFile {
    pub fn new_node(
        kernel_stats: &Arc<KernelStats>,
        shmem_registry: &Arc<ShmemRegistry>,
    ) -> impl FsNodeOps {
        DynamicFile::new_node(Self {
            kernel_stats: kernel_stats.clone(),
            shmem_registry: shmem_registry.clone(),
        })
    }
}

struct DynamicBufWriter<'a>(&'a mut DynamicFileBuf);

impl std::fmt::Write for DynamicBufWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.write(s.as_bytes());
        Ok(())
    }
}

fn format_meminfo(
    sink: &mut impl std::fmt::Write,
    memory_stats: &fkernel::MemoryStats,
    compression_stats: &fkernel::MemoryStatsCompression,
    shmem_bytes: u64,
) -> std::fmt::Result {
    let mem_total = memory_stats.total_bytes.unwrap_or_default() / 1024;
    let free_bytes = memory_stats
        .free_bytes
        .unwrap_or_default()
        .saturating_add(memory_stats.free_loaned_bytes.unwrap_or_default());
    // Zircon samples per-CPU page-state counters non-atomically (`zircon/kernel/vm/memory_stats.rs`),
    // so clamp each slice against the remaining total to preserve disjointness invariants.
    let mem_free = (free_bytes / 1024).min(mem_total);
    let mem_available = (free_bytes
        .saturating_add(memory_stats.vmo_reclaim_oldest_bytes.unwrap_or_default())
        .saturating_add(memory_stats.vmo_discardable_unlocked_bytes.unwrap_or_default())
        / 1024)
        .min(mem_total);

    let vmo_kb =
        (memory_stats.vmo_bytes.unwrap_or_default() / 1024).min(mem_total.saturating_sub(mem_free));

    // `fuchsia.kernel.Stats/GetMemoryStats` does not split `vmo_reclaim_total_bytes` between
    // pager-backed and anonymous queues (`zircon/kernel/vm/page_queues.rs`). Report reclaimable
    // VMO pages as `Active(file)` + `Inactive(file)` and the remaining VMO pages as
    // `Active(anon)`. Omit `AnonPages`, `Active`, and `Inactive` because anonymous and
    // file-backed reclaimable memory cannot be separated when anonymous reclamation is enabled.
    let userpager_total =
        (memory_stats.vmo_reclaim_total_bytes.unwrap_or_default() / 1024).min(vmo_kb);
    let userpager_active =
        (memory_stats.vmo_reclaim_newest_bytes.unwrap_or_default() / 1024).min(userpager_total);
    let userpager_inactive = userpager_total.saturating_sub(userpager_active);
    let anonymous_total = vmo_kb.saturating_sub(userpager_total);
    let anonymous_inactive: u64 = 0;
    let anonymous_active = anonymous_total;

    let swap_used = compression_stats.uncompressed_storage_bytes.unwrap_or_default() / 1024;
    // Fuchsia doesn't have a limit on the size of its swap file, but a common value is 75% of
    // the total memory.
    let swap_total = 3 * mem_total / 4;
    let swap_free = swap_total.saturating_sub(swap_used);

    // Committed pages of tmpfs/memfd files, ashmem regions, and shared anonymous mappings.
    // In `proc(5)`, `Cached` includes `Shmem`. Zircon's `GetMemoryStatsCompression` sets
    // `pages_decompressed_unit_ns > 0` iff page compression (`reclaim_anonymous=true`) is active
    // (`zircon/kernel/vm/memory_stats.rs`). When `reclaim_anonymous` is active, evictable shmem
    // VMOs already reside in `vmo_reclaim_total_bytes` (`userpager_total`), so clamp `shmem` to
    // `userpager_total` and leave `Cached` equal to `userpager_total`; when disabled, shmem pages
    // live inside `anonymous_total`, so clamp `shmem` to `vmo_kb` and add
    // `shmem.min(anonymous_total)` to `Cached`.
    let compression_enabled = compression_stats.pages_decompressed_unit_ns.unwrap_or_default() > 0;
    let max_shmem = if compression_enabled { userpager_total } else { vmo_kb };
    let shmem = (shmem_bytes / 1024).min(max_shmem);
    let shmem_from_anon = if compression_enabled { 0 } else { shmem.min(anonymous_total) };
    let cached = userpager_total.saturating_add(shmem_from_anon);

    // Fields are written in the order documented in `proc(5)`. Fuchsia has no separate block
    // buffer cache or swap cache, so `Buffers` and `SwapCached` are reported as zero rather than
    // omitted, as parsers expect them.
    write!(
        sink,
        "MemTotal:       {mem_total:8} kB\n\
         MemFree:        {mem_free:8} kB\n\
         MemAvailable:   {mem_available:8} kB\n\
         Buffers:               0 kB\n\
         Cached:         {cached:8} kB\n\
         SwapCached:            0 kB\n\
         Active(anon):   {anonymous_active:8} kB\n\
         Inactive(anon): {anonymous_inactive:8} kB\n\
         Active(file):   {userpager_active:8} kB\n\
         Inactive(file): {userpager_inactive:8} kB\n\
         SwapTotal:      {swap_total:8} kB\n\
         SwapFree:       {swap_free:8} kB\n\
         Shmem:          {shmem:8} kB\n",
    )
}

impl DynamicFileSource for MeminfoFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let stats = self.kernel_stats.get();
        let memory_stats = stats.get_memory_stats(zx::MonotonicInstant::INFINITE).map_err(|e| {
            log_error!("FIDL error getting memory stats: {e}");
            errno!(EIO)
        })?;
        let compression_stats =
            stats.get_memory_stats_compression(zx::MonotonicInstant::INFINITE).map_err(|e| {
                log_error!("FIDL error getting memory compression stats: {e}");
                errno!(EIO)
            })?;
        let shmem_bytes = self.shmem_registry.committed_bytes();
        sink.reserve(512);
        format_meminfo(&mut DynamicBufWriter(sink), &memory_stats, &compression_stats, shmem_bytes)
            .map_err(|_| errno!(EINVAL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_args::MountParams;
    use starnix_core::device::mem::DevZero;
    use starnix_core::fs::tmpfs::TmpFs;
    use starnix_core::mm::syscalls::do_mmap;
    use starnix_core::mm::{MemoryAccessor, PAGE_SIZE};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use starnix_core::vfs::syscalls::sys_close;
    use starnix_core::vfs::{
        Anon, DirectoryMode, FdFlags, FdNumber, FileSystemOptions, LookupContext, Namespace,
        OpenAccessCheck, UnlinkKind, new_memfd,
    };
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{MAP_ANONYMOUS, MAP_SHARED, PROT_READ, PROT_WRITE};
    use std::collections::HashMap;

    const EXPECTED_KEYS: [&str; 13] = [
        "MemTotal",
        "MemFree",
        "MemAvailable",
        "Buffers",
        "Cached",
        "SwapCached",
        "Active(anon)",
        "Inactive(anon)",
        "Active(file)",
        "Inactive(file)",
        "SwapTotal",
        "SwapFree",
        "Shmem",
    ];

    fn parse_meminfo(content: &str) -> (Vec<String>, HashMap<String, u64>) {
        let mut keys = vec![];
        let mut fields = HashMap::new();
        for line in content.lines() {
            // Every line must be `<Key>: <value> kB`, like Linux.
            let (key, rest) = line.split_once(':').expect("line has a key");
            let mut parts = rest.split_whitespace();
            let value = parts.next().expect("line has a value").parse::<u64>().expect("number");
            assert_eq!(parts.next(), Some("kB"), "line {line:?} has a kB unit");
            assert_eq!(parts.next(), None, "line {line:?} has no trailing fields");
            keys.push(key.to_string());
            fields.insert(key.to_string(), value);
        }
        (keys, fields)
    }

    fn read_meminfo(current_task: &CurrentTask) -> (Vec<String>, HashMap<String, u64>) {
        let proc_fs =
            crate::proc_fs(current_task, FileSystemOptions::default()).expect("create procfs");
        let ns = Namespace::new(proc_fs);
        let node = ns
            .root()
            .lookup_child(current_task, &mut LookupContext::default(), "meminfo".into())
            .expect("lookup meminfo");
        let file = node
            .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
            .expect("open meminfo");
        let mut buffer = VecOutputBuffer::new(*PAGE_SIZE as usize);
        let bytes_read = file.read(current_task, &mut buffer).expect("read meminfo");
        let content = std::str::from_utf8(&buffer.data()[..bytes_read]).expect("valid utf8");
        parse_meminfo(content)
    }

    fn assert_meminfo_invariants(fields: &HashMap<String, u64>) {
        assert!(fields["MemTotal"] > 0);
        assert!(fields["MemFree"] <= fields["MemTotal"]);
        assert!(fields["MemAvailable"] <= fields["MemTotal"]);
        assert_eq!(fields["Buffers"], 0);
        assert_eq!(fields["SwapCached"], 0);
        assert!(fields["Cached"] >= fields["Shmem"], "{fields:?}");
        assert!(
            fields["Cached"] <= fields["Active(file)"] + fields["Inactive(file)"] + fields["Shmem"],
            "{fields:?}"
        );
        assert!(fields["SwapFree"] <= fields["SwapTotal"]);
        let vmo_partition = fields["MemFree"]
            + fields["Active(anon)"]
            + fields["Inactive(anon)"]
            + fields["Active(file)"]
            + fields["Inactive(file)"];
        assert!(vmo_partition <= fields["MemTotal"], "{fields:?}");
    }

    #[::fuchsia::test]
    async fn test_meminfo_reports_linux_fields() {
        spawn_kernel_and_run(async move |current_task| {
            // Ensure `Shmem > 0` so `Cached >= Shmem` and disjoint-sum invariants are actively
            // exercised on a live kernel read.
            let memfd =
                new_memfd(current_task, "fields_test".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let data = vec![0x42u8; 64 * 1024];
            memfd.write(current_task, &mut VecInputBuffer::new(&data)).expect("write memfd");
            let (keys, fields) = read_meminfo(current_task);
            assert_eq!(keys, EXPECTED_KEYS);
            assert_eq!(keys.len(), fields.len(), "no duplicated keys in {keys:?}");
            assert!(fields["Shmem"] >= 64, "{fields:?}");
            assert_meminfo_invariants(&fields);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_meminfo_from_fake_stats() {
        const MIB: u64 = 1024 * 1024;
        let memory_stats = fkernel::MemoryStats {
            total_bytes: Some(1024 * MIB),
            free_bytes: Some(100 * MIB),
            free_loaned_bytes: Some(28 * MIB),
            vmo_bytes: Some(600 * MIB),
            vmo_reclaim_total_bytes: Some(200 * MIB),
            vmo_reclaim_newest_bytes: Some(120 * MIB),
            vmo_reclaim_oldest_bytes: Some(30 * MIB),
            vmo_discardable_unlocked_bytes: Some(10 * MIB),
            ..Default::default()
        };
        let compression_stats = fkernel::MemoryStatsCompression {
            uncompressed_storage_bytes: Some(64 * MIB),
            ..Default::default()
        };

        let mut content = String::new();
        format_meminfo(&mut content, &memory_stats, &compression_stats, 40 * MIB)
            .expect("format_meminfo");
        let (keys, fields) = parse_meminfo(&content);

        assert_eq!(keys, EXPECTED_KEYS);
        assert_eq!(fields["MemTotal"], 1024 * 1024);
        assert_eq!(fields["MemFree"], 128 * 1024);
        assert_eq!(fields["MemAvailable"], 168 * 1024);
        assert_eq!(fields["Buffers"], 0);
        assert_eq!(fields["Cached"], 240 * 1024);
        assert_eq!(fields["SwapCached"], 0);
        assert_eq!(fields["Active(anon)"], 400 * 1024);
        assert_eq!(fields["Inactive(anon)"], 0);
        assert_eq!(fields["Active(file)"], 120 * 1024);
        assert_eq!(fields["Inactive(file)"], 80 * 1024);
        assert_eq!(fields["SwapTotal"], 768 * 1024);
        assert_eq!(fields["SwapFree"], 704 * 1024);
        assert_eq!(fields["Shmem"], 40 * 1024);
        assert_meminfo_invariants(&fields);

        // When `Shmem == 0`, `Cached` equals `userpager_total`.
        let mut zero_shmem = String::new();
        format_meminfo(&mut zero_shmem, &memory_stats, &compression_stats, 0)
            .expect("format_meminfo");
        let (_, zero_fields) = parse_meminfo(&zero_shmem);
        assert_eq!(zero_fields["Shmem"], 0);
        assert_eq!(zero_fields["Cached"], 200 * 1024);
        assert_meminfo_invariants(&zero_fields);
    }

    #[::fuchsia::test]
    fn test_meminfo_reclaim_anonymous_true() {
        const MIB: u64 = 1024 * 1024;
        // Zircon sets `pages_decompressed_unit_ns = 1_000_000_000` when page compression
        // (`reclaim_anonymous = true`) is active. Evictable shmem already lives inside
        // `vmo_reclaim_total_bytes` (`userpager_total`), while `anonymous_total` (`150 MiB`)
        // holds non-reclaimable VMO pages: `Cached` must not double-count `Shmem`.
        let compression_stats = fkernel::MemoryStatsCompression {
            pages_decompressed_unit_ns: Some(1_000_000_000),
            ..Default::default()
        };
        let stats_with_residual = fkernel::MemoryStats {
            total_bytes: Some(1024 * MIB),
            free_bytes: Some(300 * MIB),
            vmo_bytes: Some(650 * MIB),
            vmo_reclaim_total_bytes: Some(500 * MIB),
            vmo_reclaim_newest_bytes: Some(300 * MIB),
            ..Default::default()
        };
        let mut content = String::new();
        format_meminfo(&mut content, &stats_with_residual, &compression_stats, 40 * MIB)
            .expect("format_meminfo");
        let (keys, fields) = parse_meminfo(&content);
        assert_eq!(keys, EXPECTED_KEYS);
        assert_eq!(fields["Shmem"], 40 * 1024);
        assert_eq!(fields["Cached"], 500 * 1024);
        assert_eq!(fields["Active(anon)"], 150 * 1024);
        assert_meminfo_invariants(&fields);

        // Stale `shmem_bytes` exceeding `userpager_total` under compression clamps to
        // `userpager_total` so `Cached >= Shmem` still holds.
        let mut clamped_content = String::new();
        format_meminfo(&mut clamped_content, &stats_with_residual, &compression_stats, 550 * MIB)
            .expect("format_meminfo");
        let (_, clamped_fields) = parse_meminfo(&clamped_content);
        assert_eq!(clamped_fields["Shmem"], 500 * 1024);
        assert_eq!(clamped_fields["Cached"], 500 * 1024);
        assert_meminfo_invariants(&clamped_fields);
    }

    #[::fuchsia::test]
    fn test_meminfo_clamps_inconsistent_stats() {
        const MIB: u64 = 1024 * 1024;
        // Simulate non-atomic Zircon / ShmemRegistry reads where free + vmo exceeds total, reclaim
        // queues momentarily exceed vmo_bytes, and shmem exceeds vmo_kb (sub-second free).
        let memory_stats = fkernel::MemoryStats {
            total_bytes: Some(512 * MIB),
            free_bytes: Some(300 * MIB),
            free_loaned_bytes: Some(100 * MIB),
            vmo_bytes: Some(200 * MIB),
            vmo_reclaim_total_bytes: Some(150 * MIB),
            vmo_reclaim_newest_bytes: Some(200 * MIB),
            vmo_reclaim_oldest_bytes: Some(200 * MIB),
            vmo_discardable_unlocked_bytes: Some(50 * MIB),
            ..Default::default()
        };
        let compression_stats = fkernel::MemoryStatsCompression {
            uncompressed_storage_bytes: Some(900 * MIB),
            ..Default::default()
        };

        let mut content = String::new();
        format_meminfo(&mut content, &memory_stats, &compression_stats, 300 * MIB)
            .expect("format_meminfo");
        let (_, fields) = parse_meminfo(&content);

        assert_meminfo_invariants(&fields);
        assert_eq!(fields["Shmem"], 112 * 1024);
        assert_eq!(fields["Cached"], 112 * 1024);
        assert_eq!(fields["SwapFree"], 0);

        // Non-zero `anonymous_total` (200 MiB) with larger stale `shmem` (250 MiB <= vmo_kb = 312
        // MiB): `Cached` only adds `shmem_from_anon = 200 MiB` (`112 + 200 = 312 MiB`).
        let stats_partial = fkernel::MemoryStats {
            total_bytes: Some(512 * MIB),
            free_bytes: Some(200 * MIB),
            vmo_bytes: Some(312 * MIB),
            vmo_reclaim_total_bytes: Some(112 * MIB),
            ..Default::default()
        };
        let mut content_partial = String::new();
        format_meminfo(&mut content_partial, &stats_partial, &compression_stats, 250 * MIB)
            .expect("format_meminfo");
        let (_, fields_partial) = parse_meminfo(&content_partial);
        assert_meminfo_invariants(&fields_partial);
        assert_eq!(fields_partial["Shmem"], 250 * 1024);
        assert_eq!(fields_partial["Cached"], 312 * 1024);
    }

    #[::fuchsia::test]
    async fn test_meminfo_tracks_shmem_allocations_and_frees() {
        spawn_kernel_and_run(async move |current_task| {
            const ALLOC_BYTES: usize = 256 * 1024;
            const ALLOC_KB: u64 = (ALLOC_BYTES / 1024) as u64;
            let data = vec![0xABu8; ALLOC_BYTES];

            // 1. memfd allocation + immediate free (no cache delay).
            let (_, before) = read_meminfo(current_task);
            let memfd =
                new_memfd(current_task, "shmem_test".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            memfd.write(current_task, &mut VecInputBuffer::new(&data)).expect("write memfd");
            let (_, after_memfd) = read_meminfo(current_task);
            assert!(
                after_memfd["Shmem"] >= before["Shmem"] + ALLOC_KB,
                "before={before:?} after_memfd={after_memfd:?}"
            );
            assert_meminfo_invariants(&after_memfd);
            drop(memfd);
            current_task.trigger_delayed_releaser();
            let (_, after_memfd_free) = read_meminfo(current_task);
            assert!(
                after_memfd_free["Shmem"] <= before["Shmem"],
                "before={before:?} after_memfd_free={after_memfd_free:?}"
            );
            assert_meminfo_invariants(&after_memfd_free);

            // 2. tmpfs -o noswap file allocation + unlink.
            let noswap_fs = TmpFs::new_fs_with_options(
                current_task.kernel(),
                FileSystemOptions {
                    params: MountParams::parse(b"noswap".into()).expect("parse noswap"),
                    ..Default::default()
                },
            )
            .expect("TmpFs noswap");
            let noswap_ns = Namespace::new(noswap_fs);
            let tmp_node = noswap_ns
                .root()
                .create_node(current_task, "pinned.bin".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create pinned.bin");
            let tmp_file = tmp_node
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR))
                .expect("open pinned.bin");
            let (_, before_tmpfs) = read_meminfo(current_task);
            tmp_file
                .write(current_task, &mut VecInputBuffer::new(&data))
                .expect("write pinned.bin");
            let (_, after_tmpfs) = read_meminfo(current_task);
            assert!(
                after_tmpfs["Shmem"] >= before_tmpfs["Shmem"] + ALLOC_KB,
                "before_tmpfs={before_tmpfs:?} after_tmpfs={after_tmpfs:?}"
            );
            assert_meminfo_invariants(&after_tmpfs);
            drop(tmp_file);
            drop(tmp_node);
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
            let (_, after_tmpfs_free) = read_meminfo(current_task);
            assert!(
                after_tmpfs_free["Shmem"] <= before_tmpfs["Shmem"],
                "before_tmpfs={before_tmpfs:?} after_tmpfs_free={after_tmpfs_free:?}"
            );
            assert_meminfo_invariants(&after_tmpfs_free);

            // 3. `do_mmap` with `MAP_SHARED | MAP_ANONYMOUS` + `sys_munmap`.
            let (_, before_mmap) = read_meminfo(current_task);
            let addr = do_mmap(
                current_task,
                UserAddress::NULL,
                ALLOC_BYTES,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("do_mmap MAP_SHARED|MAP_ANONYMOUS");
            current_task.write_memory(addr, &data).expect("write_memory");
            let (_, after_mmap) = read_meminfo(current_task);
            assert!(
                after_mmap["Shmem"] >= before_mmap["Shmem"] + ALLOC_KB,
                "before_mmap={before_mmap:?} after_mmap={after_mmap:?}"
            );
            assert_meminfo_invariants(&after_mmap);
            current_task.mm().expect("mm").unmap(addr, ALLOC_BYTES).expect("unmap");
            let (_, after_mmap_free) = read_meminfo(current_task);
            assert!(
                after_mmap_free["Shmem"] <= before_mmap["Shmem"],
                "before_mmap={before_mmap:?} after_mmap_free={after_mmap_free:?}"
            );
            assert_meminfo_invariants(&after_mmap_free);

            // 4. `/dev/zero` `MAP_SHARED` vs `MAP_PRIVATE` via `do_mmap` + `sys_munmap`.
            let zero_file = Anon::new_private_file(
                current_task,
                Box::new(DevZero),
                OpenFlags::RDWR,
                "[fuchsia:zero]",
            );
            let zero_fd =
                current_task.add_file(zero_file, FdFlags::empty()).expect("add DevZero fd");
            let (_, before_zero) = read_meminfo(current_task);
            let zero_priv_addr = do_mmap(
                current_task,
                UserAddress::NULL,
                ALLOC_BYTES,
                PROT_READ | PROT_WRITE,
                starnix_uapi::MAP_PRIVATE,
                zero_fd,
                0,
            )
            .expect("do_mmap DevZero MAP_PRIVATE");
            current_task.write_memory(zero_priv_addr, &data).expect("write_memory DevZero priv");
            let (_, after_zero_priv) = read_meminfo(current_task);
            assert!(
                after_zero_priv["Shmem"] < before_zero["Shmem"] + ALLOC_KB,
                "MAP_PRIVATE /dev/zero must not count in Shmem: before={before_zero:?} after={after_zero_priv:?}"
            );
            current_task
                .mm()
                .expect("mm")
                .unmap(zero_priv_addr, ALLOC_BYTES)
                .expect("unmap DevZero priv");

            let zero_addr = do_mmap(
                current_task,
                UserAddress::NULL,
                ALLOC_BYTES,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                zero_fd,
                0,
            )
            .expect("do_mmap DevZero MAP_SHARED");
            sys_close(current_task, zero_fd).expect("close DevZero fd");
            current_task.write_memory(zero_addr, &data).expect("write_memory DevZero");
            let (_, after_zero) = read_meminfo(current_task);
            assert!(
                after_zero["Shmem"] >= before_zero["Shmem"] + ALLOC_KB,
                "before_zero={before_zero:?} after_zero={after_zero:?}"
            );
            assert_meminfo_invariants(&after_zero);
            current_task.mm().expect("mm").unmap(zero_addr, ALLOC_BYTES).expect("unmap DevZero");
            let (_, after_zero_free) = read_meminfo(current_task);
            assert!(
                after_zero_free["Shmem"] <= before_zero["Shmem"],
                "before_zero={before_zero:?} after_zero_free={after_zero_free:?}"
            );
            assert_meminfo_invariants(&after_zero_free);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_meminfo_shmem_isolated_between_kernels() {
        let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<()>();
        let (done_tx, done_rx) = futures::channel::oneshot::channel::<()>();

        let kernel_a = spawn_kernel_and_run(async move |current_task| {
            let data = vec![0xCDu8; 256 * 1024];
            let memfd =
                new_memfd(current_task, "isolated".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            memfd.write(current_task, &mut VecInputBuffer::new(&data)).expect("write memfd");

            let mmap_addr = do_mmap(
                current_task,
                UserAddress::NULL,
                data.len(),
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            )
            .expect("do_mmap MAP_SHARED|MAP_ANONYMOUS");
            current_task.write_memory(mmap_addr, &data).expect("write_memory mmap");

            let zero_file = Anon::new_private_file(
                current_task,
                Box::new(DevZero),
                OpenFlags::RDWR,
                "[fuchsia:zero]",
            );
            let zero_fd =
                current_task.add_file(zero_file, FdFlags::empty()).expect("add DevZero fd");
            let zero_addr = do_mmap(
                current_task,
                UserAddress::NULL,
                data.len(),
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                zero_fd,
                0,
            )
            .expect("do_mmap DevZero MAP_SHARED");
            current_task.write_memory(zero_addr, &data).expect("write_memory zero");

            let (_, fields) = read_meminfo(current_task);
            assert!(fields["Shmem"] >= 768, "kernel_a Shmem should reflect all paths: {fields:?}");
            assert_meminfo_invariants(&fields);
            ready_tx.send(()).expect("signal ready");
            done_rx.await.expect("wait done");
        });

        let kernel_b = spawn_kernel_and_run(async move |current_task| {
            ready_rx.await.expect("wait ready");
            let (_, fields) = read_meminfo(current_task);
            assert_eq!(fields["Shmem"], 0, "kernel_b must not see kernel_a's Shmem: {fields:?}");
            assert_meminfo_invariants(&fields);
            done_tx.send(()).expect("signal done");
        });

        futures::join!(kernel_a, kernel_b);
    }
}
