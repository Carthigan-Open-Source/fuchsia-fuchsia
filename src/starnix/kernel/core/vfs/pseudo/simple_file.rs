// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::PAGE_SIZE;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::{
    AppendLockWriteGuard, FileObject, FileOps, FsNode, FsNodeOps, fileops_impl_seekable,
    fs_node_impl_not_dir,
};

use crate::vfs::fileops_impl_noop_sync;

use starnix_uapi::as_any::AsAny;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{errno, error};
use std::borrow::Cow;
use std::fmt::Display;
use std::sync::{Arc, Weak};

pub struct SimpleFileNode<F, O>
where
    F: Fn(&CurrentTask) -> Result<O, Errno>,
    O: FileOps,
{
    create_file_ops: F,
}

impl<F, O> SimpleFileNode<F, O>
where
    F: Fn(&CurrentTask) -> Result<O, Errno> + Send + Sync + 'static,
    O: FileOps,
{
    pub fn new(create_file_ops: F) -> Self {
        Self { create_file_ops }
    }
}

impl<F, O> FsNodeOps for SimpleFileNode<F, O>
where
    F: Fn(&CurrentTask) -> Result<O, Errno> + Send + Sync + 'static,
    O: FileOps,
{
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new((self.create_file_ops)(current_task)?))
    }

    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _file: Option<&FileObject>,
        _length: u64,
    ) -> Result<(), Errno> {
        // TODO(tbodt): Is this right? This is the minimum to handle O_TRUNC
        Ok(())
    }
}

pub fn parse_unsigned_file<T: Into<u64> + std::str::FromStr>(buf: &[u8]) -> Result<T, Errno> {
    let i = buf.iter().position(|c| !char::from(*c).is_ascii_digit()).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..i]).unwrap().parse::<T>().map_err(|_| errno!(EINVAL))
}

pub fn parse_i32_file(buf: &[u8]) -> Result<i32, Errno> {
    let i = buf
        .iter()
        .position(|c| {
            let ch = char::from(*c);
            !(ch.is_ascii_digit() || ch == '-')
        })
        .unwrap_or(buf.len());
    std::str::from_utf8(&buf[..i]).unwrap().parse::<i32>().map_err(|_| errno!(EINVAL))
}

pub fn serialize_for_file<T: Display>(value: T) -> Vec<u8> {
    let string = format!("{}\n", value);
    string.into_bytes()
}

pub struct BytesFile<Ops>(Arc<Ops>);

impl<Ops: BytesFileOps> BytesFile<Ops> {
    pub fn new(data: Ops) -> Self {
        Self(Arc::new(data))
    }

    pub fn new_node(data: Ops) -> impl FsNodeOps {
        let data = Arc::new(data);
        SimpleFileNode::new(move |_| Ok(BytesFile(Arc::clone(&data))))
    }
}

// Hand-written to avoid an unnecessary `Ops: Clone` bound which the derive would emit.
impl<Ops> std::clone::Clone for BytesFile<Ops> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<Ops: BytesFileOps> FileOps for BytesFile<Ops> {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn open(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        self.0.open(file, current_task)
    }

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let content = self.0.read(current_task)?;
        data.write_tail(&content, offset)
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if data.available() > self.0.max_write_bytes() {
            return error!(EINVAL);
        }
        let data = data.read_all()?;
        let len = data.len();
        self.0.write(current_task, data)?;
        Ok(len)
    }
}

pub trait BytesFileOps: Send + Sync + AsAny + 'static {
    /// Maximum number of bytes accepted by [`BytesFile::write`]. Writes whose available length
    /// exceeds this limit return `EINVAL` before reading from the input buffer.
    fn max_write_bytes(&self) -> usize {
        *PAGE_SIZE as usize
    }

    fn write(&self, _current_task: &CurrentTask, _data: Vec<u8>) -> Result<(), Errno> {
        error!(ENOSYS)
    }
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        error!(ENOSYS)
    }
    fn open(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        Ok(())
    }
}

impl BytesFileOps for Vec<u8> {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(self.into())
    }
}

impl<T> BytesFileOps for T
where
    T: Fn() -> Result<String, Errno> + Send + Sync + 'static,
{
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let data = self()?;
        Ok(data.into_bytes().into())
    }
}

pub fn create_bytes_file_with_handler<F>(kernel: Weak<Kernel>, kernel_handler: F) -> impl FsNodeOps
where
    F: Fn(Arc<Kernel>) -> String + Send + Sync + 'static,
{
    BytesFile::new_node(move || {
        if let Some(kernel) = kernel.upgrade() {
            Ok(kernel_handler(kernel) + "\n")
        } else {
            error!(ENOENT)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::MemoryAccessor as _;
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use crate::vfs::anon_node::anon_fs;
    use crate::vfs::buffers::{UserBuffersInputBuffer, VecInputBuffer};
    use crate::vfs::{FsNodeInfo, NamespaceNode};
    use starnix_sync::Mutex;
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::user_address::UserAddress;

    #[derive(Default)]
    struct DefaultRecordingBytesFile {
        writes: Mutex<Vec<Vec<u8>>>,
    }

    impl BytesFileOps for DefaultRecordingBytesFile {
        fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
            self.writes.lock().push(data);
            Ok(())
        }
    }

    struct LimitedBytesFile {
        max_bytes: usize,
    }

    impl BytesFileOps for LimitedBytesFile {
        fn max_write_bytes(&self) -> usize {
            self.max_bytes
        }

        fn write(&self, _current_task: &CurrentTask, _data: Vec<u8>) -> Result<(), Errno> {
            Ok(())
        }
    }

    #[::fuchsia::test]
    async fn bytes_file_write_enforces_default_page_size_limit_and_forwards_empty() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let fs = anon_fs(current_task.kernel());
            let ops = Arc::new(DefaultRecordingBytesFile::default());
            let node = fs.create_node_and_allocate_node_id(
                SimpleFileNode::new({
                    let ops = Arc::clone(&ops);
                    move |_| Ok(BytesFile(Arc::clone(&ops)))
                }),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let file = NamespaceNode::new_anonymous_unrooted(current_task, node)
                .open(current_task, OpenFlags::RDWR)
                .expect("open");

            // `count == 0` must still forward an empty `Vec` to `BytesFileOps::write`.
            let mut empty = VecInputBuffer::new(b"");
            assert_eq!(file.write(current_task, &mut empty), Ok(0));
            assert_eq!(ops.writes.lock().as_slice(), &[Vec::<u8>::new()]);

            // Exact `PAGE_SIZE` succeeds.
            let payload = vec![b'a'; page_size];
            let mut exact = VecInputBuffer::new(&payload);
            assert_eq!(file.write(current_task, &mut exact), Ok(page_size));
            assert_eq!(ops.writes.lock().len(), 2);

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
            assert_eq!(ops.writes.lock().len(), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn bytes_file_write_supports_custom_max_bytes() {
        spawn_kernel_and_run(async |current_task| {
            let fs = anon_fs(current_task.kernel());

            let limited_node = fs.create_node_and_allocate_node_id(
                BytesFile::new_node(LimitedBytesFile { max_bytes: 16 }),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let limited_file = NamespaceNode::new_anonymous_unrooted(current_task, limited_node)
                .open(current_task, OpenFlags::RDWR)
                .expect("open limited");
            let mut ok_input = VecInputBuffer::new(&[b'x'; 16]);
            assert_eq!(limited_file.write(current_task, &mut ok_input), Ok(16));
            let mut too_big = VecInputBuffer::new(&[b'x'; 17]);
            assert_eq!(limited_file.write(current_task, &mut too_big), Err(errno!(EINVAL)));
            assert_eq!(too_big.bytes_read(), 0);
        })
        .await;
    }
}
