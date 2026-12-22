// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::PAGE_SIZE;
use crate::task::CurrentTask;
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::pseudo::simple_file::SimpleFileNode;
use crate::vfs::{FileObject, FileOps, FsNodeOps, fileops_impl_noop_sync, fileops_impl_seekable};
use bstr::ByteSlice;
use starnix_logging::BugRef;
use starnix_sync::{LockDepMutex, StubBytesFileStateLock};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use std::panic::Location;
use std::sync::Arc;

enum StubBytesData {
    ReadOnly(Box<[u8]>),
    Writable(LockDepMutex<Vec<u8>, StubBytesFileStateLock>),
}

struct StubBytesFileInner {
    data: StubBytesData,
    bug: BugRef,
    location: &'static Location<'static>,
}

pub struct StubBytesFile(Arc<StubBytesFileInner>);

impl StubBytesFile {
    /// Creates a writable empty stub file node that stores written bytes in memory.
    #[track_caller]
    pub fn new_node(bug: BugRef) -> impl FsNodeOps {
        Self::new_node_with_data(bug, vec![])
    }

    /// Creates a writable stub file node initialized with `initial_data` that stores written
    /// bytes in memory.
    #[track_caller]
    pub fn new_node_with_data(bug: BugRef, initial_data: impl Into<Vec<u8>>) -> impl FsNodeOps {
        Self::new_node_internal(
            bug,
            StubBytesData::Writable(LockDepMutex::new(initial_data.into())),
        )
    }

    /// Creates a read-only stub file node initialized with `initial_data` that rejects writes
    /// with `EINVAL`, suitable for read-only or empty procfs, sysfs, and debugfs stub nodes as
    /// well as unwritable control files when the underlying feature is unsupported.
    #[track_caller]
    pub fn new_node_read_only(bug: BugRef, initial_data: impl Into<Vec<u8>>) -> impl FsNodeOps {
        Self::new_node_internal(
            bug,
            StubBytesData::ReadOnly(initial_data.into().into_boxed_slice()),
        )
    }

    #[track_caller]
    fn new_node_internal(bug: BugRef, data: StubBytesData) -> impl FsNodeOps {
        let inner = Arc::new(StubBytesFileInner { data, bug, location: Location::caller() });
        SimpleFileNode::new(move |_| Ok(Self(Arc::clone(&inner))))
    }
}

impl FileOps for StubBytesFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn open(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        let path = file.name.path(&current_task.fs());
        starnix_logging::__track_stub_inner(
            self.0.bug,
            path.to_str_lossy().as_ref(),
            None,
            self.0.location,
        );
        Ok(())
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        match &self.0.data {
            StubBytesData::ReadOnly(bytes) => data.write_tail(bytes, offset),
            StubBytesData::Writable(buf) => {
                let bytes = buf.lock().clone();
                data.write_tail(&bytes, offset)
            }
        }
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        match &self.0.data {
            StubBytesData::ReadOnly(_) => error!(EINVAL),
            StubBytesData::Writable(buf) => {
                if data.available() > *PAGE_SIZE as usize {
                    return error!(EINVAL);
                }
                let bytes = data.read_all()?;
                let len = bytes.len();
                *buf.lock() = bytes;
                Ok(len)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::MemoryAccessor as _;
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use crate::vfs::anon_node::anon_fs;
    use crate::vfs::buffers::{UserBuffersInputBuffer, VecInputBuffer, VecOutputBuffer};
    use crate::vfs::{FsNodeInfo, NamespaceNode, SeekTarget};
    use starnix_logging::bug_ref;
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::errno;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::user_address::UserAddress;

    #[::fuchsia::test]
    async fn stub_bytes_file_writable_and_read_only() {
        spawn_kernel_and_run(async |current_task| {
            let fs = anon_fs(current_task.kernel());
            let read_all = |file: &FileObject| {
                let mut buf = VecOutputBuffer::new(64);
                let n = file.read(current_task, &mut buf).expect("read");
                buf.data()[..n].to_vec()
            };

            let writable_node = fs.create_node_and_allocate_node_id(
                StubBytesFile::new_node_with_data(
                    bug_ref!("https://fxbug.dev/452096300"),
                    b"initial\n",
                ),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let writable_name = NamespaceNode::new_anonymous_unrooted(current_task, writable_node);
            let writer = writable_name.open(current_task, OpenFlags::RDWR).expect("open writer");
            let reader = writable_name.open(current_task, OpenFlags::RDONLY).expect("open reader");

            assert_eq!(read_all(&writer), b"initial\n");
            assert!(read_all(&writer).is_empty());
            let mut input = VecInputBuffer::new(b"updated\n");
            assert_eq!(writer.write(current_task, &mut input), Ok(b"updated\n".len()));
            // Verify a separate open handle observes the update through the shared `Arc`.
            assert_eq!(read_all(&reader), b"updated\n");
            assert!(read_all(&reader).is_empty());
            assert_eq!(reader.seek(current_task, SeekTarget::Set(2)), Ok(2));
            assert_eq!(read_all(&reader), b"dated\n");

            let read_only_node = fs.create_node_and_allocate_node_id(
                StubBytesFile::new_node_read_only(
                    bug_ref!("https://fxbug.dev/452096300"),
                    b"initial\n",
                ),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let read_only_name =
                NamespaceNode::new_anonymous_unrooted(current_task, read_only_node);
            let ro_file = read_only_name.open(current_task, OpenFlags::RDWR).expect("open ro");
            assert_eq!(read_all(&ro_file), b"initial\n");
            assert!(read_all(&ro_file).is_empty());
            assert_eq!(ro_file.seek(current_task, SeekTarget::Set(4)), Ok(4));
            assert_eq!(read_all(&ro_file), b"ial\n");
            let mut input = VecInputBuffer::new(b"updated\n");
            assert_eq!(ro_file.write(current_task, &mut input), Err(errno!(EINVAL)));
            assert_eq!(input.bytes_read(), 0);
            let ro_reopen = read_only_name.open(current_task, OpenFlags::RDONLY).expect("reopen");
            assert_eq!(read_all(&ro_reopen), b"initial\n");

            let empty_node = fs.create_node_and_allocate_node_id(
                StubBytesFile::new_node_read_only(bug_ref!("https://fxbug.dev/452096300"), b""),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let empty_name = NamespaceNode::new_anonymous_unrooted(current_task, empty_node);
            let empty_file = empty_name.open(current_task, OpenFlags::RDWR).expect("open empty");
            assert!(read_all(&empty_file).is_empty());
            assert_eq!(empty_file.seek(current_task, SeekTarget::Set(0)), Ok(0));
            assert!(read_all(&empty_file).is_empty());
            let mut input = VecInputBuffer::new(b"updated\n");
            assert_eq!(empty_file.write(current_task, &mut input), Err(errno!(EINVAL)));
            assert_eq!(input.bytes_read(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn stub_bytes_file_write_enforces_page_size_limit() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let fs = anon_fs(current_task.kernel());
            let node = fs.create_node_and_allocate_node_id(
                StubBytesFile::new_node_with_data(
                    bug_ref!("https://fxbug.dev/452096300"),
                    b"initial",
                ),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let file = NamespaceNode::new_anonymous_unrooted(current_task, node)
                .open(current_task, OpenFlags::RDWR)
                .expect("open");

            let exact_payload = vec![b'z'; page_size];
            let mut exact = VecInputBuffer::new(&exact_payload);
            assert_eq!(file.write(current_task, &mut exact), Ok(page_size));

            // `PAGE_SIZE + 1` spanning an unmapped guard page fails with `EINVAL` before reading.
            let addr = map_memory(current_task, UserAddress::default(), 2 * *PAGE_SIZE);
            let guard = (addr + page_size).expect("guard address");
            current_task.mm().unwrap().unmap(guard, page_size).expect("unmap guard page");
            current_task.write_memory(addr, b"hello").expect("write page 0");

            let mut oversized =
                UserBuffersInputBuffer::unified_new_at(current_task, addr, page_size + 1)
                    .expect("UserBuffersInputBuffer");
            assert_eq!(file.write(current_task, &mut oversized), Err(errno!(EINVAL)));
            assert_eq!(oversized.bytes_read(), 0);

            assert_eq!(file.seek(current_task, SeekTarget::Set(0)), Ok(0));
            let mut out = VecOutputBuffer::new(page_size + 1);
            assert_eq!(file.read(current_task, &mut out), Ok(page_size));
            assert_eq!(out.data(), exact_payload.as_slice());

            let mut empty = VecInputBuffer::new(b"");
            assert_eq!(file.write(current_task, &mut empty), Ok(0));
        })
        .await;
    }
}
