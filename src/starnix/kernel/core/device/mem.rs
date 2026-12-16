// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::kobject::DeviceMetadata;
use crate::device::{DeviceMode, simple_device_ops};
use crate::mm::{DesiredAddress, MappingName, MappingOptions, MemoryAccessorExt, ProtectionFlags};
use crate::task::syslog::{self, KmsgLevel, LogSubscription, SyslogRecord};
use crate::task::{CurrentTask, EventHandler, Kernel, Syslog, SyslogAccess, WaitCanceler, Waiter};
use crate::vfs::buffers::{InputBuffer, InputBufferExt as _, OutputBuffer};
use crate::vfs::{
    Anon, FileHandle, FileObject, FileOps, NamespaceNode, SeekTarget, fileops_impl_noop_sync,
    fileops_impl_seekless,
};
use starnix_logging::Level;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::error;
use starnix_uapi::errors::{Errno, errno};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::vfs::FdEvents;
use std::io::Write as _;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub struct DevNull;

pub fn new_null_file(current_task: &CurrentTask, flags: OpenFlags) -> FileHandle {
    Anon::new_private_file(current_task, Box::new(DevNull), flags, "[fuchsia:null]")
}

impl FileOps for DevNull {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        // TODO(https://fxbug.dev/453758455) align /dev/null behavior with Linux
        // Writes to /dev/null on Linux treat the input buffer in an unconventional way. The actual
        // data is not touched and if the input parameters are plausible the device claims to
        // successfully write up to MAX_RW_COUNT bytes.  If the input parameters are outside of the
        // user accessible address space, writes will return EFAULT.
        let bytes_logged = match data.read_to_vec_limited(data.available()) {
            Ok(bytes) => bytes.len(),
            Err(_) => 0,
        };

        Ok(bytes_logged + data.drain())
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

    fn to_handle(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        Ok(None)
    }

    fn can_query_events_without_wait(&self) -> bool {
        // Always ready: `wait_async` and `query_events` are the stateless defaults.
        true
    }
}

#[derive(Default)]
pub struct DevZero;
impl FileOps for DevZero {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn mmap(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        _memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        mut options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        // All /dev/zero mappings behave as anonymous mappings: `MAP_PRIVATE` uses private
        // zero-filled copy-on-write memory, while `MAP_SHARED` allocates a fresh zero-filled VMO
        // shared only with forked children (and never between separate `mmap` calls).
        options |= MappingOptions::ANONYMOUS;

        let mm = current_task.mm()?;
        // We set the filename here, even though we are creating what is
        // functionally equivalent to an anonymous mapping. Doing so affects
        // the output of `/proc/self/maps` and identifies this mapping as
        // `/dev/zero`.
        let name = MappingName::File(file.to_mapping(None)?);
        if options.contains(MappingOptions::SHARED) {
            mm.map_shared_anonymous(current_task.kernel(), addr, length, prot_flags, options, name)
        } else {
            mm.map_anonymous(addr, length, prot_flags, options, name)
        }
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

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        data.zero()
    }
}

#[derive(Default)]
struct DevFull;
impl FileOps for DevFull {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENOSPC)
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        data.write_each(&mut |bytes| {
            bytes.fill(MaybeUninit::new(0));
            Ok(bytes.len())
        })
    }
}

struct ZeroOnDropBuffer {
    buf: Vec<u8>,
}

impl ZeroOnDropBuffer {
    fn new(size: usize) -> Self {
        Self { buf: vec![0u8; size] }
    }
}

impl Drop for ZeroOnDropBuffer {
    fn drop(&mut self) {
        // SAFETY: The pointers constructed here are bounded by the lifetime of self.buf.
        unsafe {
            for i in 0..self.buf.len() {
                std::ptr::write_volatile(self.buf.as_mut_ptr().add(i), 0);
            }
        }
    }
}

#[derive(Default)]
pub struct DevRandom;
impl FileOps for DevRandom {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        Ok(data.drain())
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        // Zero out the memory where we stored the random values as they may be used to seed keys
        // or other cryptographic data structures and we do not want to accidentally leak the data.
        let mut rdm = ZeroOnDropBuffer::new(data.available());
        starnix_crypto::cprng_draw(&mut rdm.buf);
        data.write(&rdm.buf)
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: starnix_syscalls::SyscallArg,
    ) -> Result<starnix_syscalls::SyscallResult, Errno> {
        match request {
            starnix_uapi::RNDGETENTCNT => {
                let addr = starnix_uapi::user_address::UserRef::<i32>::new(UserAddress::from(arg));
                // Linux just returns 256 no matter what (as observed on 6.5.6).
                let result = 256;
                current_task.write_object(addr, &result).map(|_| starnix_syscalls::SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }
}

/// Maximum length in bytes of a formatted `/dev/kmsg` record, including the trailing `\n`.
///
/// Fuchsia FXT records can reach 32 KiB, whereas Linux `/dev/kmsg` records fit within a 4 KiB
/// page and userspace readers (such as 4 KiB and 8 KiB `dmesg` buffers) treat `EINVAL` as fatal or
/// fall back to `syslog(2)`.
const KMSG_RECORD_MAX: usize = 4095;

struct DevKmsgReader {
    subscription: LogSubscription,
    /// Monotonic per-FD sequence number preserved across seeks.
    sequence: AtomicU64,
}

pub fn open_kmsg(
    current_task: &CurrentTask,
    _id: DeviceId,
    _node: &NamespaceNode,
    flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    let reader = if flags.can_read() {
        Syslog::validate_access(current_task, SyslogAccess::DevKmsgRead)?;
        Some(DevKmsgReader {
            subscription: LogSubscription::new_snapshot_then_subscribe(current_task.kernel())?,
            sequence: AtomicU64::new(0),
        })
    } else {
        None
    };
    Ok(Box::new(DevKmsg(reader)))
}

struct DevKmsg(Option<DevKmsgReader>);

/// Formats a [`SyslogRecord`] as a Linux `/dev/kmsg` record
/// (`level,sequence,microseconds,-;message\n`, per `Documentation/ABI/testing/dev-kmsg`),
/// hex-escaping non-printable ASCII, non-ASCII, and `\` bytes and capping the record at
/// [`KMSG_RECORD_MAX`] bytes.
fn format_kmsg_record(record: &SyslogRecord, sequence: u64) -> Vec<u8> {
    let level = record.level as u8;
    let micros = record.timestamp_us;
    let mut out = Vec::with_capacity(record.message.len().saturating_add(32).min(KMSG_RECORD_MAX));
    write!(out, "{level},{sequence},{micros},-;").expect("writing to Vec<u8> cannot fail");
    for &byte in &record.message {
        let escaped_len = if byte < 0x20 || byte >= 0x7f || byte == b'\\' { 4 } else { 1 };
        if out.len() + escaped_len + 1 > KMSG_RECORD_MAX {
            break;
        }
        if escaped_len == 4 {
            write!(out, "\\x{byte:02x}").expect("writing to Vec<u8> cannot fail");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\n');
    out
}

impl FileOps for DevKmsg {
    fileops_impl_noop_sync!();

    fn has_persistent_offsets(&self) -> bool {
        false
    }

    fn is_seekable(&self) -> bool {
        true
    }

    fn seek(
        &self,
        _file: &crate::vfs::FileObject,
        current_task: &crate::task::CurrentTask,
        _current_offset: starnix_uapi::off_t,
        target: crate::vfs::SeekTarget,
    ) -> Result<starnix_uapi::off_t, starnix_uapi::errors::Errno> {
        let seek_to_end = match target {
            // `SEEK_DATA,0` rewinds to start because `SYSLOG_ACTION_CLEAR` is currently a no-op
            // stub (https://fxbug.dev/322893673).
            SeekTarget::Set(0) | SeekTarget::Data(0) => false,
            SeekTarget::End(0) => true,
            // The following are implemented as documented on:
            // https://www.kernel.org/doc/Documentation/ABI/testing/dev-kmsg
            // The only accepted seek targets are "SEEK_END,0", "SEEK_SET,0" and "SEEK_DATA,0".
            // When given an invalid offset, ESPIPE is expected.
            SeekTarget::End(_) | SeekTarget::Set(_) | SeekTarget::Data(_) => {
                return error!(ESPIPE, "Unsupported offset");
            }
            // According to the docs above and observations, this should be EINVAL, but dprintf
            // fails if we make it EINVAL.
            SeekTarget::Cur(_) => return error!(ESPIPE),
            SeekTarget::Hole(_) => return error!(EINVAL, "Unsupported seek target"),
        };
        let Some(reader) = self.0.as_ref() else {
            return Ok(0);
        };
        if seek_to_end {
            reader.subscription.replace_subscribe(current_task.kernel())?;
        } else {
            reader.subscription.replace_snapshot_then_subscribe(current_task.kernel())?;
        }
        Ok(0)
    }

    fn supports_epoll(&self) -> bool {
        // Matches current `wait_async` behavior; on Linux `O_WRONLY` `/dev/kmsg` is still
        // epollable.
        self.0.is_some()
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        self.0.as_ref().map(|reader| reader.subscription.wait(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.0.as_ref().map_or(FdEvents::empty(), |reader| reader.subscription.peek_events()))
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let reader = self.0.as_ref().ok_or_else(|| errno!(EBADF))?;
        let mut try_read = || {
            // Assign the sequence number while popping the record under `SyslogSubscriptionLock`
            // so concurrent readers on the same FD cannot invert sequence order, and still advance
            // the cursor when a short buffer returns `EINVAL` (verified on Linux by
            // `DevKmsgShortBufferReturnsEinval`).
            let Some((record, sequence)) = reader
                .subscription
                .try_next_with(|| reader.sequence.fetch_add(1, Ordering::Relaxed))?
            else {
                return Ok(0);
            };
            let formatted = format_kmsg_record(&record, sequence);
            if data.available() < formatted.len() {
                return error!(EINVAL);
            }
            data.write(&formatted)
        };
        // Check `NONBLOCK` directly and wait via `LogSubscription::blocking_op` rather than
        // `file.blocking_op`, because `wait_async` masks `POLLHUP` from `poll`/`epoll` while
        // blocking reads must still wake on `POLLHUP` when the Archivist stream closes.
        if file.flags().contains(OpenFlags::NONBLOCK) {
            try_read()
        } else {
            reader.subscription.blocking_op(current_task, try_read)
        }
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let bytes = data.read_all()?;
        let extract_result = syslog::extract_level(&bytes);
        let (level, msg_bytes) = match extract_result {
            None => (Level::Info, bytes.as_slice()),
            Some((level, bytes_after_level)) => match level {
                // An error but keep the <level> str.
                KmsgLevel::Emergency | KmsgLevel::Alert | KmsgLevel::Critical => {
                    (Level::Error, bytes.as_slice())
                }
                KmsgLevel::Error => (Level::Error, bytes_after_level),
                KmsgLevel::Warning => (Level::Warn, bytes_after_level),
                // Log as info but show the <level>.
                KmsgLevel::Notice => (Level::Info, bytes.as_slice()),
                KmsgLevel::Info => (Level::Info, bytes_after_level),
                KmsgLevel::Debug => (Level::Debug, bytes_after_level),
            },
        };

        // We need to create and emit our own log record here, because the log macros will include
        // a file and line by default if the log message is ERROR level. This file/line is not
        // relevant to log messages forwarded from userspace, and the kmsg tag is hopefully enough
        // to distinguish messages forwarded this way.
        starnix_logging::with_current_task_info(|info| {
            starnix_logging::logger().log(
                // The log::RecordBuilder API only allows providing the body of a log message as
                // format_args!(), which cannot be assigned to bindings if it captures values
                // (https://doc.rust-lang.org/std/macro.format_args.html#lifetime-limitation).
                // So this creates the record in the same expression where it is used.
                &starnix_logging::Record::builder()
                    .level(level)
                    .key_values(&[
                        ("tag", LogOutputTag::Str("kmsg")),
                        ("tag", LogOutputTag::Display(info)),
                    ])
                    .args(format_args!(
                        "{}",
                        String::from_utf8_lossy(msg_bytes).trim_end_matches('\n')
                    ))
                    .build(),
            );
        });
        Ok(bytes.len())
    }
}

enum LogOutputTag<'a> {
    Str(&'a str),
    Display(&'a dyn std::fmt::Display),
}

impl<'a> starnix_logging::ToValue for LogOutputTag<'a> {
    fn to_value(&self) -> starnix_logging::Value<'_> {
        match self {
            Self::Str(s) => starnix_logging::Value::from_display(s),
            Self::Display(d) => starnix_logging::Value::from_dyn_display(d),
        }
    }
}

pub fn mem_device_init(kernel: &Kernel) -> Result<(), Errno> {
    let registry = &kernel.device_registry;

    let mem_class = registry.objects.mem_class();
    registry.add_device(
        kernel,
        "null".into(),
        DeviceMetadata::new("null".into(), DeviceId::NULL, DeviceMode::Char),
        mem_class.clone(),
        simple_device_ops::<DevNull>,
    )?;
    registry.add_device(
        kernel,
        "zero".into(),
        DeviceMetadata::new("zero".into(), DeviceId::ZERO, DeviceMode::Char),
        mem_class.clone(),
        simple_device_ops::<DevZero>,
    )?;
    registry.add_device(
        kernel,
        "full".into(),
        DeviceMetadata::new("full".into(), DeviceId::FULL, DeviceMode::Char),
        mem_class.clone(),
        simple_device_ops::<DevFull>,
    )?;
    registry.add_device(
        kernel,
        "random".into(),
        DeviceMetadata::new("random".into(), DeviceId::RANDOM, DeviceMode::Char),
        mem_class.clone(),
        simple_device_ops::<DevRandom>,
    )?;
    registry.add_device(
        kernel,
        "urandom".into(),
        DeviceMetadata::new("urandom".into(), DeviceId::URANDOM, DeviceMode::Char),
        mem_class.clone(),
        simple_device_ops::<DevRandom>,
    )?;
    registry.add_device(
        kernel,
        "kmsg".into(),
        DeviceMetadata::new("kmsg".into(), DeviceId::KMSG, DeviceMode::Char),
        mem_class,
        open_kmsg,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{MemoryAccessor, PAGE_SIZE};
    use crate::testing::spawn_kernel_and_run;
    use starnix_uapi::MADV_WIPEONFORK;

    #[::fuchsia::test]
    async fn test_dev_zero_private_wipe_on_fork() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let file = Anon::new_private_file(
                current_task,
                Box::new(DevZero),
                OpenFlags::RDWR,
                "[fuchsia:zero]",
            );
            let addr = file
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::empty(),
                )
                .expect("mmap dev/zero");

            let mm = current_task.mm().expect("task has mm");
            mm.write_memory(addr, &[0xaa; 4]).expect("write page 0");
            let page1 = (addr + page_size).unwrap();
            mm.write_memory(page1, &[0xbb; 4]).expect("write page 1");
            mm.madvise(current_task, page1, page_size, MADV_WIPEONFORK)
                .expect("madvise wipeonfork");

            let child_task = current_task.clone_task_for_test(0, None);
            let child_mm = child_task.mm().expect("child task has mm");
            assert_eq!(child_mm.read_memory_to_array::<4>(addr).unwrap(), [0xaa; 4]);
            assert_eq!(child_mm.read_memory_to_array::<4>(page1).unwrap(), [0; 4]);
            assert_eq!(mm.read_memory_to_array::<4>(page1).unwrap(), [0xbb; 4]);
        })
        .await;
    }
}

#[cfg(test)]
mod kmsg_tests {
    use super::{DevKmsg, KMSG_RECORD_MAX, format_kmsg_record, open_kmsg};
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::task::syslog::test_support::{
        MockArchiveAccessor, MockFxtRecord, MockSnapshotBatch, handle_wait_for_ready,
        wait_for_condition,
    };
    use crate::task::syslog::{KmsgLevel, SyslogRecord};
    use crate::task::{CurrentTask, EventHandler, Waiter};
    use crate::testing::{anon_test_file, spawn_kernel_and_run};
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::{EpollFileObject, SeekTarget};
    use diagnostics_data::Severity;
    use fidl::endpoints::RequestStream as _;
    use fidl_fuchsia_diagnostics as fdiagnostics;
    use futures::{FutureExt as _, StreamExt as _};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::error;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::vfs::{EpollEvent, FdEvents};

    #[::fuchsia::test]
    fn test_format_kmsg_record_escaping_and_cap() {
        let mk = |message: &[u8]| SyslogRecord {
            level: KmsgLevel::Info,
            timestamp_us: 1_000_000,
            message: message.to_vec(),
        };
        // Raw NUL and non-UTF-8 bytes (which cannot round-trip through `DevKmsg::write`) are
        // \xHH-escaped.
        assert_eq!(
            format_kmsg_record(&mk(b"hi\x00\x80\xff"), 2),
            b"6,2,1000000,-;hi\\x00\\x80\\xff\n"
        );

        // Oversized FXT records cap cleanly at `KMSG_RECORD_MAX` bytes without splitting a
        // 4-byte \xHH escape sequence and always end with `\n`.
        let capped = format_kmsg_record(&mk(&vec![b'\\'; 12_000]), 0);
        assert_eq!(capped.len(), KMSG_RECORD_MAX);
        assert!(capped.ends_with(b"\\x5c\n"));

        // Non-multiple-of-4 remaining space (`6,10,1000000,-;` is 15 bytes -> 4079 payload bytes
        // before `\n`, leaving 3 spare bytes after 1019 `\x5c` escapes) must break without
        // splitting the next escape or emitting a trailing printable byte into the spare bytes.
        let mut escaped_then_ascii = vec![b'\\'; 1_020];
        escaped_then_ascii.push(b'a');
        let capped_rem = format_kmsg_record(&mk(&escaped_then_ascii), 10);
        assert_eq!(capped_rem.len(), KMSG_RECORD_MAX - 3);
        assert!(capped_rem.ends_with(b"\\x5c\n"));

        let capped_ascii = format_kmsg_record(&mk(&vec![b'a'; 5_000]), 0);
        assert_eq!(capped_ascii.len(), KMSG_RECORD_MAX);
        assert_eq!(capped_ascii.last(), Some(&b'\n'));
    }

    #[::fuchsia::test]
    async fn test_dev_kmsg_closed_stream_does_not_report_pollhup() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let root = current_task.fs().root();
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, OpenFlags::RDWR)
                .expect("open_kmsg");
            let file = anon_test_file(&current_task, ops, OpenFlags::RDWR);

            let epoll_handle = EpollFileObject::new_file(&current_task);
            let epoll = epoll_handle.downcast_file::<EpollFileObject>().expect("EpollFileObject");
            epoll
                .add(
                    &current_task,
                    &file,
                    &epoll_handle,
                    EpollEvent::new(FdEvents::POLLIN | FdEvents::POLLHUP, 42),
                )
                .expect("epoll add /dev/kmsg");

            // Spawn a blocking `read` and wait for it to park on `POLLHUP` before closing the
            // stream so we verify `DevKmsg::read` wakes blocked readers on closure while
            // `query_events` and `epoll` never observe `POLLHUP`.
            let dev_kmsg = file.downcast_file::<DevKmsg>().expect("DevKmsg");
            let base_waiters = dev_kmsg.0.as_ref().expect("reader").subscription.waiter_count();
            let read_file = file.clone();
            let (read_join, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    read_file.read(worker_task, &mut VecOutputBuffer::new(128))
                })
                .build_with_sync_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req);
            wait_for_condition(std::time::Duration::from_secs(5), || {
                dev_kmsg.0.as_ref().expect("reader").subscription.waiter_count() > base_waiters
            });

            mock.close_live();
            assert_eq!(read_join().expect("read worker"), Ok(0));
            assert_eq!(
                dev_kmsg.0.as_ref().expect("reader").subscription.waiter_count(),
                base_waiters
            );
            assert_eq!(file.query_events(&current_task), Ok(FdEvents::empty()));
            assert!(
                epoll
                    .wait(&current_task, 1, zx::MonotonicInstant::ZERO)
                    .expect("epoll after close")
                    .is_empty()
            );
            file.update_file_flags(OpenFlags::NONBLOCK, OpenFlags::NONBLOCK);
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), Ok(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dev_kmsg_epoll_reports_pollin_on_buffered_error() {
        spawn_kernel_and_run(async |current_task| {
            let _mock = MockArchiveAccessor::install_batches(
                &current_task.kernel().syslog,
                (0..16)
                    .map(|_| MockSnapshotBatch::ReaderError(fdiagnostics::ReaderError::Io))
                    .collect(),
            );
            let subscription =
                super::LogSubscription::new_async_snapshot_then_subscribe(current_task.kernel())
                    .expect("new_async_snapshot_then_subscribe");
            let flags = OpenFlags::RDONLY | OpenFlags::NONBLOCK;
            let file = anon_test_file(
                &current_task,
                Box::new(DevKmsg(Some(super::DevKmsgReader {
                    subscription,
                    sequence: std::sync::atomic::AtomicU64::new(0),
                }))),
                flags,
            );

            let epoll_handle = EpollFileObject::new_file(&current_task);
            let epoll = epoll_handle.downcast_file::<EpollFileObject>().expect("EpollFileObject");
            epoll
                .add(
                    &current_task,
                    &file,
                    &epoll_handle,
                    EpollEvent::new(FdEvents::POLLIN | FdEvents::POLLHUP, 1),
                )
                .expect("epoll add /dev/kmsg");

            let events = epoll
                .wait(
                    &current_task,
                    1,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                )
                .expect("epoll wait");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].events(), FdEvents::POLLIN);

            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(1024)), error!(EIO));
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(1024)), Ok(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dev_kmsg_error_epitaph_reports_pollin_and_eio() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    if !handle_wait_for_ready(&mut batch_stream).await {
                        return;
                    }
                    let _ = release_rx.await;
                    batch_stream.control_handle().shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                }
                .boxed()
            });

            let root = current_task.fs().root();
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, OpenFlags::RDWR)
                .expect("open_kmsg");
            let file = anon_test_file(&current_task, ops, OpenFlags::RDWR);

            let epoll_handle = EpollFileObject::new_file(&current_task);
            let epoll = epoll_handle.downcast_file::<EpollFileObject>().expect("EpollFileObject");
            epoll
                .add(
                    &current_task,
                    &file,
                    &epoll_handle,
                    EpollEvent::new(FdEvents::POLLIN | FdEvents::POLLHUP, 99),
                )
                .expect("epoll add /dev/kmsg");
            let _ = release_tx.send(());

            // Error epitaph wakes epoll with `POLLIN` (without `POLLHUP`/`POLLERR`), returns a
            // single-shot `EIO` from `read`, then transitions to clean EOF with no ready events.
            let ready = epoll
                .wait(
                    &current_task,
                    1,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                )
                .expect("epoll wait");
            assert_eq!(ready.len(), 1);
            assert_eq!(ready[0].data(), 99);
            assert!(ready[0].events().contains(FdEvents::POLLIN));
            assert!(!ready[0].events().intersects(FdEvents::POLLHUP | FdEvents::POLLERR));

            let events = file.query_events(&current_task).expect("query_events");
            assert!(events.contains(FdEvents::POLLIN));
            assert!(!events.intersects(FdEvents::POLLHUP | FdEvents::POLLERR));

            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), error!(EIO));
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), Ok(0));
            assert_eq!(file.query_events(&current_task), Ok(FdEvents::empty()));
            assert!(
                epoll
                    .wait(&current_task, 1, zx::MonotonicInstant::ZERO)
                    .expect("epoll after eio")
                    .is_empty()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kmsg_wronly_does_not_connect_to_archivist() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(
                &current_task.kernel().syslog,
                vec![MockFxtRecord::kmsg(Severity::Info, "boot")],
            );
            let root = current_task.fs().root();
            let ops =
                open_kmsg(&current_task, DeviceId::KMSG, &root, OpenFlags::WRONLY).expect("open");
            let file = anon_test_file(&current_task, ops, OpenFlags::WRONLY);
            assert_eq!(file.query_events(&current_task), Ok(FdEvents::empty()));
            assert!(
                file.wait_async(
                    &current_task,
                    &Waiter::new(),
                    FdEvents::POLLIN,
                    EventHandler::None
                )
                .is_none()
            );
            assert_eq!(file.seek(&current_task, SeekTarget::Set(0)), Ok(0));
            assert_eq!(file.seek(&current_task, SeekTarget::Data(0)), Ok(0));
            assert_eq!(file.seek(&current_task, SeekTarget::End(0)), Ok(0));
            let payload = b"<6>init: starting test\n";
            assert_eq!(
                file.write(&current_task, &mut VecInputBuffer::new(payload)),
                Ok(payload.len())
            );
            assert!(mock.stream_modes().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kmsg_open_and_seek_without_archive_accessor() {
        spawn_kernel_and_run(async |current_task| {
            // Without a routed `ArchiveAccessor`, opening `/dev/kmsg` with `O_RDWR` succeeds,
            // writes work, reads return clean EOF, and seeks stay cleanly closed.
            let root = current_task.fs().root();
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, OpenFlags::RDWR)
                .expect("open_kmsg without ArchiveAccessor");
            let file = anon_test_file(&current_task, ops, OpenFlags::RDWR);
            assert_eq!(file.query_events(&current_task), Ok(FdEvents::empty()));
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), Ok(0));
            let payload = b"<6>no-archivist write\n";
            let mut input = VecInputBuffer::new(payload);
            assert_eq!(file.write(&current_task, &mut input), Ok(payload.len()));
            assert_eq!(file.seek(&current_task, SeekTarget::Set(0)), Ok(0));
            assert_eq!(file.seek(&current_task, SeekTarget::Data(0)), Ok(0));
            assert_eq!(file.seek(&current_task, SeekTarget::End(0)), Ok(0));
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), Ok(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kmsg_seek_empty_snapshot_does_not_wake_waiters() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let root = current_task.fs().root();
            let flags = OpenFlags::RDWR | OpenFlags::NONBLOCK;
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, flags).expect("open_kmsg");
            let file = anon_test_file(&current_task, ops, flags);

            let waiter = Waiter::new();
            let _canceler = file
                .wait_async(&current_task, &waiter, FdEvents::POLLIN, EventHandler::None)
                .expect("wait_async");
            assert_eq!(file.seek(&current_task, SeekTarget::Set(0)), Ok(0));
            assert_eq!(
                waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // Confirm the preserved waiter still fires once a live record arrives.
            mock.push_live(MockFxtRecord::kmsg(Severity::Info, "after_empty_seek"));
            assert_eq!(
                waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let mut out = VecOutputBuffer::new(128);
            let n = file.read(&current_task, &mut out).expect("read live record");
            assert!(out.data()[..n].ends_with(b"after_empty_seek\n"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kmsg_stale_seek_does_not_overwrite_newer_seek() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mock = MockArchiveAccessor::install(&kernel.syslog, Vec::new());
            let root = current_task.fs().root();
            let flags = OpenFlags::RDWR | OpenFlags::NONBLOCK;
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, flags).expect("open_kmsg");
            let file = anon_test_file(&current_task, ops, flags);

            let poll_waiter = Waiter::new();
            let _poll_canceler = file
                .wait_async(&current_task, &poll_waiter, FdEvents::POLLIN, EventHandler::None)
                .expect("wait_async");

            // Pause an older `SEEK_END,0` inside `WaitForReady` so a newer concurrent `SEEK_END,0`
            // finishes first and fences the stale stream.
            let (ready_seen_tx, ready_seen_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            let (stale_closed_tx, stale_closed_rx) = std::sync::mpsc::channel();
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, move |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    let Some(Ok(fdiagnostics::BatchIteratorRequest::WaitForReady { responder })) =
                        batch_stream.next().await
                    else {
                        return;
                    };
                    let _ = ready_seen_tx.send(());
                    let _ = release_rx.await;
                    let _ = responder.send();
                    let saw_get_next = batch_stream.next().await.is_some();
                    let _ = stale_closed_tx.send(saw_get_next);
                }
                .boxed()
            });

            let stale_file = file.clone();
            let (stale_join, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    stale_file.seek(worker_task, SeekTarget::End(0))
                })
                .build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);
            ready_seen_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("stale seek must reach WaitForReady");

            // Concurrent seek completes without blocking on the stalled older seek.
            assert_eq!(file.seek(&current_task, SeekTarget::End(0)), Ok(0));

            // Releasing the stale seek must discard its stream without calling `GetNext` or
            // waking waiters registered on the newer stream.
            let _ = release_tx.send(());
            assert_eq!(stale_join().expect("stale seek worker"), Ok(0));
            assert_eq!(
                stale_closed_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("stale BatchIterator must close"),
                false,
                "stale seek stream must be discarded without issuing GetNext"
            );
            assert_eq!(
                poll_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert_eq!(file.read(&current_task, &mut VecOutputBuffer::new(128)), error!(EAGAIN));

            mock.push_live(MockFxtRecord::kmsg(Severity::Info, "after_seek"));
            assert_eq!(
                poll_waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let mut out = VecOutputBuffer::new(128);
            let n = file.read(&current_task, &mut out).expect("read live record");
            assert!(out.data()[..n].ends_with(b";after_seek\n"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kmsg_failed_seek_preserves_existing_subscription() {
        spawn_kernel_and_run(async |current_task| {
            // Seed and read one initial record so the initial stream's `live_senders` entry is
            // guaranteed registered before the failed seek and subsequent `push_live`.
            let mock = MockArchiveAccessor::install(
                &current_task.kernel().syslog,
                vec![MockFxtRecord::kmsg(Severity::Info, "initial")],
            );
            let root = current_task.fs().root();
            let flags = OpenFlags::RDWR;
            let ops = open_kmsg(&current_task, DeviceId::KMSG, &root, flags).expect("open_kmsg");
            let file = anon_test_file(&current_task, ops, flags);

            let mut initial = VecOutputBuffer::new(128);
            let n = file.read(&current_task, &mut initial).expect("read initial snapshot");
            assert!(initial.data()[..n].ends_with(b"initial\n"));

            let waiter = Waiter::new();
            let _canceler = file
                .wait_async(&current_task, &waiter, FdEvents::POLLIN, EventHandler::None)
                .expect("wait_async");
            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, |server_end| {
                async move {
                    drop(server_end);
                }
                .boxed()
            });
            assert_eq!(file.seek(&current_task, SeekTarget::Set(0)), error!(EIO));

            mock.push_live(MockFxtRecord::kmsg(Severity::Info, "after_failed_seek"));
            assert_eq!(
                waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let mut out = VecOutputBuffer::new(128);
            let n = file.read(&current_task, &mut out).expect("read after failed seek");
            assert!(out.data()[..n].ends_with(b";after_failed_seek\n"));
        })
        .await;
    }
}
