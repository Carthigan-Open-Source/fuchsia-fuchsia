// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_kernel as fkernel;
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
}

impl MeminfoFile {
    pub fn new_node(kernel_stats: &Arc<KernelStats>) -> impl FsNodeOps {
        DynamicFile::new_node(Self { kernel_stats: kernel_stats.clone() })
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
    // VMO pages as `Cached` / `Active(file)` + `Inactive(file)` and the remaining VMO pages as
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

    // Fields are written in the order documented in `proc(5)`. Fuchsia has no separate block
    // buffer cache or swap cache, so `Buffers` and `SwapCached` are reported as zero rather than
    // omitted, as parsers expect them. `Shmem` is not reported yet: Starnix does not account
    // tmpfs / memfd / ashmem pages system-wide here, and a zero would look like a measurement.
    write!(
        sink,
        "MemTotal:       {mem_total:8} kB\n\
         MemFree:        {mem_free:8} kB\n\
         MemAvailable:   {mem_available:8} kB\n\
         Buffers:               0 kB\n\
         Cached:         {userpager_total:8} kB\n\
         SwapCached:            0 kB\n\
         Active(anon):   {anonymous_active:8} kB\n\
         Inactive(anon): {anonymous_inactive:8} kB\n\
         Active(file):   {userpager_active:8} kB\n\
         Inactive(file): {userpager_inactive:8} kB\n\
         SwapTotal:      {swap_total:8} kB\n\
         SwapFree:       {swap_free:8} kB\n",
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
        sink.reserve(512);
        format_meminfo(&mut DynamicBufWriter(sink), &memory_stats, &compression_stats)
            .map_err(|_| errno!(EINVAL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::PAGE_SIZE;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::VecOutputBuffer;
    use starnix_core::vfs::{FileSystemOptions, LookupContext, Namespace, OpenAccessCheck};
    use starnix_uapi::open_flags::OpenFlags;
    use std::collections::HashMap;

    const EXPECTED_KEYS: [&str; 12] = [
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

    #[::fuchsia::test]
    async fn test_meminfo_reports_linux_fields() {
        spawn_kernel_and_run(async move |current_task| {
            let (keys, fields) = read_meminfo(current_task);
            assert_eq!(keys, EXPECTED_KEYS);
            assert_eq!(keys.len(), fields.len(), "no duplicated keys in {keys:?}");
            assert!(fields["MemTotal"] > 0);
            assert!(fields["MemFree"] <= fields["MemTotal"]);
            assert!(fields["MemAvailable"] <= fields["MemTotal"]);
            assert_eq!(fields["Buffers"], 0);
            assert_eq!(fields["SwapCached"], 0);
            assert_eq!(fields["Cached"], fields["Active(file)"] + fields["Inactive(file)"]);
            assert!(fields["SwapFree"] <= fields["SwapTotal"]);
            let vmo_partition = fields["MemFree"]
                + fields["Active(anon)"]
                + fields["Inactive(anon)"]
                + fields["Active(file)"]
                + fields["Inactive(file)"];
            assert!(vmo_partition <= fields["MemTotal"], "{fields:?}");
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
        format_meminfo(&mut content, &memory_stats, &compression_stats).expect("format_meminfo");
        let (keys, fields) = parse_meminfo(&content);

        assert_eq!(keys, EXPECTED_KEYS);
        assert_eq!(fields["MemTotal"], 1024 * 1024);
        assert_eq!(fields["MemFree"], 128 * 1024);
        assert_eq!(fields["MemAvailable"], 168 * 1024);
        assert_eq!(fields["Buffers"], 0);
        assert_eq!(fields["Cached"], 200 * 1024);
        assert_eq!(fields["SwapCached"], 0);
        assert_eq!(fields["Active(anon)"], 400 * 1024);
        assert_eq!(fields["Inactive(anon)"], 0);
        assert_eq!(fields["Active(file)"], 120 * 1024);
        assert_eq!(fields["Inactive(file)"], 80 * 1024);
        assert_eq!(fields["SwapTotal"], 768 * 1024);
        assert_eq!(fields["SwapFree"], 704 * 1024);
    }

    #[::fuchsia::test]
    fn test_meminfo_clamps_inconsistent_stats() {
        const MIB: u64 = 1024 * 1024;
        // Simulate non-atomic Zircon counters where free + vmo exceeds total and reclaim queues
        // momentarily exceed vmo_bytes.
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
        format_meminfo(&mut content, &memory_stats, &compression_stats).expect("format_meminfo");
        let (_, fields) = parse_meminfo(&content);

        assert!(fields["MemFree"] <= fields["MemTotal"]);
        assert!(fields["MemAvailable"] <= fields["MemTotal"]);
        assert_eq!(fields["Cached"], fields["Active(file)"] + fields["Inactive(file)"]);
        assert_eq!(fields["SwapFree"], 0);
        let vmo_partition = fields["MemFree"]
            + fields["Active(anon)"]
            + fields["Inactive(anon)"]
            + fields["Active(file)"]
            + fields["Inactive(file)"];
        assert!(vmo_partition <= fields["MemTotal"], "{fields:?}");
    }
}
