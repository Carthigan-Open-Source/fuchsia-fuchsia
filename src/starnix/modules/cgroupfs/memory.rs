// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stubbed implementation of cgroup v2 `memory.*` interface files.
//!
//! Full details at https://docs.kernel.org/admin-guide/cgroup-v2.html#memory

use std::borrow::Cow;
use std::sync::Weak;
use std::sync::atomic::{AtomicU64, Ordering};

use starnix_core::task::{CgroupOps, CurrentTask, EventHandler, WaitCanceler, Waiter};
use starnix_core::vfs::pseudo::simple_file::{BytesFile, BytesFileOps, SimpleFileNode};
use starnix_core::vfs::{FileObject, FileOps, FsNodeOps, InputBuffer, OutputBuffer};
use starnix_core::{fileops_impl_noop_sync, fileops_impl_seekable};
use starnix_logging::track_stub;
use starnix_types::math::round_down_to_system_page_size;
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{errno, error};

const MEMORY_EVENTS_ZERO: &[u8] = b"low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n";

fn check_alive(cgroup: &Weak<dyn CgroupOps>) -> Result<(), Errno> {
    cgroup.upgrade().ok_or_else(|| errno!(ENODEV))?;
    Ok(())
}

/// Read-only `0o444` `memory.current` interface file returning `0\n`.
pub struct MemoryCurrentFile {
    cgroup: Weak<dyn CgroupOps>,
}

impl MemoryCurrentFile {
    pub fn new_node(cgroup: Weak<dyn CgroupOps>) -> impl FsNodeOps {
        BytesFile::new_node(Self { cgroup })
    }
}

impl BytesFileOps for MemoryCurrentFile {
    fn open(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/568892309"), "memory.current");
        Ok(())
    }

    fn write(&self, _current_task: &CurrentTask, _data: Vec<u8>) -> Result<(), Errno> {
        check_alive(&self.cgroup)?;
        error!(EINVAL)
    }

    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        check_alive(&self.cgroup)?;
        Ok(Cow::Borrowed(b"0\n"))
    }
}

/// Read-only `0o444` memory event file (`memory.events`, `memory.events.local`) supporting
/// `inotify` and `epoll`.
pub struct MemoryEventFile {
    cgroup: Weak<dyn CgroupOps>,
    stub_name: &'static str,
    wait_stub_name: &'static str,
}

impl MemoryEventFile {
    pub fn new_node(
        cgroup: Weak<dyn CgroupOps>,
        stub_name: &'static str,
        wait_stub_name: &'static str,
    ) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self { cgroup: cgroup.clone(), stub_name, wait_stub_name }))
    }
}

// Intentionally inherits the default `FileOps::query_events` (`POLLIN | POLLOUT`) rather than
// reporting `POLLPRI | POLLERR`, so `epoll_ctl` + `epoll_wait` on `EPOLLPRI | EPOLLET` succeeds
// with zero ready events until memory events are generated.
impl FileOps for MemoryEventFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn open(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/568892309"), self.stub_name);
        Ok(())
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        check_alive(&self.cgroup)?;
        error!(EINVAL)
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        check_alive(&self.cgroup)?;
        data.write_tail(MEMORY_EVENTS_ZERO, offset)
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        _events: FdEvents,
        _handler: EventHandler,
    ) -> Option<WaitCanceler> {
        track_stub!(TODO("https://fxbug.dev/568892309"), self.wait_stub_name);
        Some(waiter.fake_wait())
    }
}

/// Read-write `0o644` memory limit file (`memory.{min,high,max}`, `memory.swap.max`) storing the
/// configured limit in bytes without enforcing it (`u64::MAX` represents `"max"`).
pub struct MemoryLimitFile {
    cgroup: Weak<dyn CgroupOps>,
    limit: AtomicU64,
    stub_name: &'static str,
}

impl MemoryLimitFile {
    pub fn new_node(
        cgroup: Weak<dyn CgroupOps>,
        initial_limit: u64,
        stub_name: &'static str,
    ) -> impl FsNodeOps {
        BytesFile::new_node(Self { cgroup, limit: AtomicU64::new(initial_limit), stub_name })
    }
}

impl BytesFileOps for MemoryLimitFile {
    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        check_alive(&self.cgroup)?;
        // An empty write (`b""`) is a no-op; whitespace-only input (e.g. `b"\n"`) resets to `0`.
        if data.is_empty() {
            return Ok(());
        }
        let limit = parse_memory_limit(&data)?;
        self.limit.store(limit, Ordering::Relaxed);
        track_stub!(TODO("https://fxbug.dev/568892309"), self.stub_name);
        Ok(())
    }

    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        check_alive(&self.cgroup)?;
        let value = self.limit.load(Ordering::Relaxed);
        if value == u64::MAX {
            Ok(Cow::Borrowed(b"max\n"))
        } else {
            Ok(format!("{value}\n").into_bytes().into())
        }
    }
}

/// Parses an unsigned byte count with optional `0`/`0x` base prefixes and `K`-`E` suffixes.
fn parse_memory_bytes(s: &str) -> Result<u64, Errno> {
    let (base, digits_and_suffix) =
        if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            (16, rest)
        } else if s.starts_with('0') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
            (8, &s[1..])
        } else {
            (10, s)
        };

    let digit_end =
        digits_and_suffix.find(|c: char| !c.is_digit(base)).unwrap_or(digits_and_suffix.len());
    if digit_end == 0 {
        return error!(EINVAL);
    }
    let (digits, suffix) = digits_and_suffix.split_at(digit_end);
    let value = u64::from_str_radix(digits, base).map_err(|_| errno!(EINVAL))?;

    let shift = match suffix {
        "" => 0,
        "k" | "K" => 10,
        "m" | "M" => 20,
        "g" | "G" => 30,
        "t" | "T" => 40,
        "p" | "P" => 50,
        "e" | "E" => 60,
        _ => return error!(EINVAL),
    };
    value.checked_mul(1u64 << shift).ok_or_else(|| errno!(EINVAL))
}

fn parse_memory_limit(bytes: &[u8]) -> Result<u64, Errno> {
    let s = std::str::from_utf8(bytes).map_err(|_| errno!(EINVAL))?.trim_ascii();
    if s.is_empty() {
        return Ok(0);
    }
    if s == "max" {
        return Ok(u64::MAX);
    }
    let raw = parse_memory_bytes(s)?;
    let max_page_aligned_limit = round_down_to_system_page_size(i64::MAX as u64)?;
    if raw >= max_page_aligned_limit { Ok(u64::MAX) } else { round_down_to_system_page_size(raw) }
}

#[cfg(test)]
mod test {
    use super::*;

    use std::sync::Arc;

    use starnix_core::task::CgroupRoot;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::{Anon, FileHandle, VecInputBuffer, VecOutputBuffer};
    use starnix_types::PAGE_SIZE;
    use starnix_uapi::open_flags::OpenFlags;

    fn dead_cgroup() -> Weak<dyn CgroupOps> {
        Weak::<CgroupRoot>::new()
    }

    fn live_cgroup(current_task: &CurrentTask) -> Weak<dyn CgroupOps> {
        Arc::downgrade(&current_task.kernel().cgroups.cgroup2) as Weak<dyn CgroupOps>
    }

    fn limit_file(cgroup: Weak<dyn CgroupOps>, initial: u64) -> MemoryLimitFile {
        MemoryLimitFile { cgroup, limit: AtomicU64::new(initial), stub_name: "memory.max" }
    }

    fn event_file(current_task: &CurrentTask, cgroup: Weak<dyn CgroupOps>) -> FileHandle {
        let ops = MemoryEventFile {
            cgroup,
            stub_name: "memory.events",
            wait_stub_name: "memory.events wait_async",
        };
        Anon::new_private_file(current_task, Box::new(ops), OpenFlags::RDWR, "memory.events")
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_zero() {
        assert_eq!(parse_memory_bytes("0"), Ok(0));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_decimal() {
        assert_eq!(parse_memory_bytes("4096"), Ok(4096));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_octal() {
        assert_eq!(parse_memory_bytes("010"), Ok(8));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_octal_invalid_leading_digit() {
        assert_eq!(parse_memory_bytes("08"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_hex() {
        assert_eq!(parse_memory_bytes("0x1000"), Ok(4096));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_hex_uppercase_with_suffix() {
        assert_eq!(parse_memory_bytes("0X10k"), Ok(16 * 1024));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_hex_e_is_digit() {
        assert_eq!(parse_memory_bytes("0x1e"), Ok(0x1e));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_hex_empty() {
        assert_eq!(parse_memory_bytes("0x"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_suffix_t() {
        assert_eq!(parse_memory_bytes("1t"), Ok(1 << 40));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_suffix_p() {
        assert_eq!(parse_memory_bytes("1P"), Ok(1 << 50));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_suffix_e() {
        assert_eq!(parse_memory_bytes("8E"), Ok(8 << 60));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_suffix_overflow() {
        assert_eq!(parse_memory_bytes("16E"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_u64_overflow() {
        assert_eq!(parse_memory_bytes("18446744073709551616"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_empty() {
        assert_eq!(parse_memory_bytes(""), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_bytes_trailing_token() {
        assert_eq!(parse_memory_bytes("4096 extra"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_limit_invalid_utf8() {
        assert_eq!(parse_memory_limit(b"\xff"), error!(EINVAL));
    }

    #[::fuchsia::test]
    fn parse_memory_limit_below_max_aligned_rounds_down() {
        let max_aligned = round_down_to_system_page_size(i64::MAX as u64).unwrap();
        assert_eq!(
            parse_memory_limit(format!("{}\n", max_aligned - 1).as_bytes()),
            Ok(max_aligned - *PAGE_SIZE)
        );
    }

    #[::fuchsia::test]
    fn parse_memory_limit_at_max_aligned_clamps_to_max() {
        let max_aligned = round_down_to_system_page_size(i64::MAX as u64).unwrap();
        assert_eq!(parse_memory_limit(format!("{max_aligned}\n").as_bytes()), Ok(u64::MAX));
    }

    #[::fuchsia::test]
    fn parse_memory_limit_u64_max_clamps_to_max() {
        assert_eq!(parse_memory_limit(format!("{}\n", u64::MAX).as_bytes()), Ok(u64::MAX));
    }

    #[::fuchsia::test]
    fn parse_memory_limit_one_tib_exact() {
        assert_eq!(parse_memory_limit(b"1099511627776"), Ok(1 << 40));
    }

    #[::fuchsia::test]
    async fn memory_limit_default_max() {
        spawn_kernel_and_run(async move |current_task| {
            let file = limit_file(live_cgroup(current_task), u64::MAX);
            assert_eq!(file.read(current_task), Ok(Cow::Borrowed(b"max\n".as_slice())));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_limit_default_zero() {
        spawn_kernel_and_run(async move |current_task| {
            let file = limit_file(live_cgroup(current_task), 0);
            assert_eq!(file.read(current_task), Ok(Cow::Borrowed(b"0\n".as_slice())));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_limit_empty_write_preserves_value() {
        spawn_kernel_and_run(async move |current_task| {
            let file = limit_file(live_cgroup(current_task), u64::MAX);
            assert_eq!(file.write(current_task, Vec::new()), Ok(()));
            assert_eq!(file.read(current_task), Ok(Cow::Borrowed(b"max\n".as_slice())));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_limit_revoked_empty_write_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            assert_eq!(
                limit_file(dead_cgroup(), u64::MAX).write(current_task, Vec::new()),
                error!(ENODEV)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_limit_revoked_write_returns_enodev_before_parsing() {
        spawn_kernel_and_run(async move |current_task| {
            assert_eq!(
                limit_file(dead_cgroup(), u64::MAX).write(current_task, b"invalid\n".to_vec()),
                error!(ENODEV)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_limit_removed_child_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            let file = {
                let root = &current_task.kernel().cgroups.cgroup2;
                let child = root.new_child("child".into()).unwrap();
                let weak = Arc::downgrade(&child) as Weak<dyn CgroupOps>;
                root.remove_child("child".into()).unwrap();
                limit_file(weak, u64::MAX)
            };
            assert_eq!(file.read(current_task), error!(ENODEV));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_current_read_returns_zero() {
        spawn_kernel_and_run(async move |current_task| {
            let file = MemoryCurrentFile { cgroup: live_cgroup(current_task) };
            assert_eq!(file.read(current_task), Ok(Cow::Borrowed(b"0\n".as_slice())));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_current_write_returns_einval() {
        spawn_kernel_and_run(async move |current_task| {
            let file = MemoryCurrentFile { cgroup: live_cgroup(current_task) };
            assert_eq!(file.write(current_task, b"1\n".to_vec()), error!(EINVAL));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_current_revoked_read_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            assert_eq!(
                MemoryCurrentFile { cgroup: dead_cgroup() }.read(current_task),
                error!(ENODEV)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_current_revoked_write_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            assert_eq!(
                MemoryCurrentFile { cgroup: dead_cgroup() }.write(current_task, b"1\n".to_vec()),
                error!(ENODEV)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_event_supports_epoll() {
        spawn_kernel_and_run(async move |current_task| {
            assert!(event_file(current_task, live_cgroup(current_task)).supports_epoll());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_event_write_returns_einval() {
        spawn_kernel_and_run(async move |current_task| {
            let file = event_file(current_task, live_cgroup(current_task));
            assert_eq!(file.write(current_task, &mut VecInputBuffer::new(b"1")), error!(EINVAL));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_event_revoked_read_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            let file = event_file(current_task, dead_cgroup());
            assert_eq!(file.read(current_task, &mut VecOutputBuffer::new(64)), error!(ENODEV));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn memory_event_revoked_write_returns_enodev() {
        spawn_kernel_and_run(async move |current_task| {
            let file = event_file(current_task, dead_cgroup());
            assert_eq!(file.write(current_task, &mut VecInputBuffer::new(b"1")), error!(ENODEV));
        })
        .await;
    }
}
