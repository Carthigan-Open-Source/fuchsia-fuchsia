// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::kobject::DeviceMetadata;
use crate::device::{DeviceMode, simple_device_ops};
use crate::mm::{DesiredAddress, MappingName, MappingOptions, MemoryAccessorExt, ProtectionFlags};
use crate::task::syslog::{self, KmsgLevel};
use crate::task::{
    CurrentTask, EventHandler, Kernel, LogSubscription, Syslog, SyslogAccess, WaitCanceler, Waiter,
};
use crate::vfs::buffers::{InputBuffer, InputBufferExt as _, OutputBuffer};
use crate::vfs::{
    Anon, FileHandle, FileObject, FileOps, NamespaceNode, SeekTarget, fileops_impl_noop_sync,
    fileops_impl_seekless,
};
use starnix_logging::{Level, track_stub};
use starnix_sync::{DevKmsgLock, LockDepMutex};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::vfs::FdEvents;
use std::mem::MaybeUninit;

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
struct DevZero;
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

        current_task.mm()?.map_anonymous(
            addr,
            length,
            prot_flags,
            options,
            // We set the filename here, even though we are creating what is
            // functionally equivalent to an anonymous mapping. Doing so affects
            // the output of `/proc/self/maps` and identifies this mapping as
            // `/dev/zero`.
            MappingName::File(file.to_mapping(None)?),
        )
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

pub fn open_kmsg(
    current_task: &CurrentTask,
    _id: DeviceId,
    _node: &NamespaceNode,
    flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    if flags.can_read() {
        Syslog::validate_access(current_task, SyslogAccess::DevKmsgRead)?;
    }
    let subscription = if flags.can_read() {
        Some(Syslog::snapshot_then_subscribe(current_task.kernel())?.into())
    } else {
        None
    };
    Ok(Box::new(DevKmsg(subscription)))
}

struct DevKmsg(Option<LockDepMutex<LogSubscription, DevKmsgLock>>);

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
        match target {
            SeekTarget::Set(0) => {
                let Some(ref subscription) = self.0 else {
                    return Ok(0);
                };
                let mut guard = subscription.lock();
                *guard = Syslog::snapshot_then_subscribe(current_task.kernel())?;
                Ok(0)
            }
            SeekTarget::End(0) => {
                let Some(ref subscription) = self.0 else {
                    return Ok(0);
                };
                let mut guard = subscription.lock();
                *guard = Syslog::subscribe(current_task.kernel())?;
                Ok(0)
            }
            SeekTarget::Data(0) => {
                track_stub!(TODO("https://fxbug.dev/322874315"), "/dev/kmsg: SEEK_DATA");
                Ok(0)
            }
            // The following are implemented as documented on:
            // https://www.kernel.org/doc/Documentation/ABI/testing/dev-kmsg
            // The only accepted seek targets are "SEEK_END,0", "SEEK_SET,0" and "SEEK_DATA,0"
            // When given an invalid offset, ESPIPE is expected.
            SeekTarget::End(_) | SeekTarget::Set(_) | SeekTarget::Data(_) => {
                error!(ESPIPE, "Unsupported offset")
            }
            // According to the docs above and observations, this should be EINVAL, but dprintf
            // fails if we make it EINVAL.
            SeekTarget::Cur(_) => error!(ESPIPE),
            SeekTarget::Hole(_) => error!(EINVAL, "Unsupported seek target"),
        }
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        self.0.as_ref().map(|subscription| subscription.lock().wait(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self
            .0
            .as_ref()
            .map_or(FdEvents::empty(), |subscription| subscription.lock().peek_events()))
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            let record = self.0.as_ref().unwrap().lock().try_next()?;
            match record {
                Some(record) => data.write(&record.format_syslog_line()),
                None => Ok(0),
            }
        })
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

    #[::fuchsia::test]
    async fn test_dev_kmsg_epoll_reports_pollin_on_buffered_error() {
        use crate::task::syslog::test_support::{MockArchiveAccessor, MockSnapshotBatch};
        use crate::vfs::EpollFileObject;
        use crate::vfs::buffers::VecOutputBuffer;
        use starnix_uapi::vfs::EpollEvent;

        spawn_kernel_and_run(async |current_task| {
            let _mock = MockArchiveAccessor::install_batches(
                &current_task.kernel().syslog,
                (0..16)
                    .map(|_| {
                        MockSnapshotBatch::ReaderError(fidl_fuchsia_diagnostics::ReaderError::Io)
                    })
                    .collect(),
            );
            let subscription =
                Syslog::snapshot_then_subscribe(current_task.kernel()).expect("subscribe");
            let file = Anon::new_private_file(
                current_task,
                Box::new(DevKmsg(Some(subscription.into()))),
                OpenFlags::RDONLY | OpenFlags::NONBLOCK,
                "[fuchsia:kmsg]",
            );
            let epoll_file = EpollFileObject::new_file(current_task);
            let epoll = epoll_file.downcast_file::<EpollFileObject>().expect("epoll");
            epoll
                .add(current_task, &file, &epoll_file, EpollEvent::new(FdEvents::POLLIN, 1))
                .expect("epoll_ctl ADD");

            let events = epoll
                .wait(
                    current_task,
                    1,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                )
                .expect("epoll_wait");
            assert_eq!(events.len(), 1);
            assert!(events[0].events().contains(FdEvents::POLLIN));

            let mut buf = VecOutputBuffer::new(1024);
            assert_eq!(file.read(current_task, &mut buf), error!(EIO));
        })
        .await;
    }
}
