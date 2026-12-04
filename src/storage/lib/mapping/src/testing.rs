// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{DeliveryHandler, PageRequest};
use delivery_blob::compression::{ChunkedArchiveError, DataBuffer};
use fsverity_merkle::{FsVerityHasher, FsVerityHasherOptions};
use fuchsia_sync::{Condvar, Mutex};
use std::num::NonZero;
use std::ops::{Deref, DerefMut, Range};
use std::sync::Arc;
use storage_ptr_slice::MutPtrByteSlice;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

#[derive(Clone, Copy, IntoBytes, FromBytes, KnownLayout, Immutable)]
#[repr(C, align(64))]
struct Block([u8; 64]);

impl Default for Block {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

/// A byte buffer aligned to 64 bytes, ensuring compatibility with cryptographic and DMA operations.
#[derive(Clone, Default)]
pub struct AlignedBuffer {
    blocks: Vec<Block>,
    len: usize,
}

impl AlignedBuffer {
    pub fn new(len: usize) -> Self {
        let block_count = len.div_ceil(64);
        Self { blocks: vec![Block::default(); block_count], len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn resize(&mut self, new_len: usize, val: u8) {
        let block_count = new_len.div_ceil(64);
        if block_count > self.blocks.len() {
            self.blocks.resize(block_count, Block::default());
        } else {
            self.blocks.truncate(block_count);
        }
        if new_len > self.len {
            self.blocks.as_mut_bytes()[self.len..new_len].fill(val);
        }
        self.len = new_len;
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.blocks.as_bytes()[..self.len]
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.blocks.as_mut_bytes()[..self.len]
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }
}

impl Deref for AlignedBuffer {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for AlignedBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

#[derive(Default)]
pub struct TestVecBufferInner {
    pub commits: Vec<(u64, usize)>,
    pub output: Vec<u8>,
    pub failure_status: Option<zx::Status>,
}

#[derive(Clone)]
pub struct TestVecBufferReceiver {
    pub inner: Arc<Mutex<TestVecBufferInner>>,
    on_commit: Arc<Condvar>,
}

impl Default for TestVecBufferReceiver {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TestVecBufferInner::default())),
            on_commit: Arc::new(Condvar::new()),
        }
    }
}

impl TestVecBufferReceiver {
    pub fn commits(&self) -> Vec<(u64, usize)> {
        self.inner.lock().commits.clone()
    }

    pub fn wait_for_commits(&self, count: usize) -> Vec<(u64, usize)> {
        let mut inner = self.inner.lock();
        while inner.commits.len() < count {
            self.on_commit.wait(&mut inner);
        }
        inner.commits.clone()
    }

    pub fn output(&self) -> Vec<u8> {
        self.inner.lock().output.clone()
    }

    pub fn failure_status(&self) -> Option<zx::Status> {
        self.inner.lock().failure_status
    }
}

pub struct TestVecBuffer {
    pub data: AlignedBuffer,
    pub range: Range<u64>,
    pub committed_len: usize,
    pub offset: u64,
    pub receiver: TestVecBufferReceiver,
}

impl TestVecBuffer {
    pub fn new(size: usize) -> (Self, TestVecBufferReceiver) {
        Self::new_with_offset(size, 0)
    }

    pub fn new_with_offset(size: usize, offset: u64) -> (Self, TestVecBufferReceiver) {
        let receiver = TestVecBufferReceiver::default();
        let range = offset..offset + size as u64;
        let buf = Self {
            data: AlignedBuffer::new(size),
            range,
            committed_len: 0,
            offset,
            receiver: receiver.clone(),
        };
        (buf, receiver)
    }

    pub fn new_with_range(range: Range<u64>) -> (Self, TestVecBufferReceiver) {
        let size = (range.end - range.start) as usize;
        let receiver = TestVecBufferReceiver::default();
        let buf = Self {
            data: AlignedBuffer::new(size),
            offset: range.start,
            range,
            committed_len: 0,
            receiver: receiver.clone(),
        };
        (buf, receiver)
    }

    pub fn new_unprepared_with_range(range: Range<u64>) -> (Self, TestVecBufferReceiver) {
        let receiver = TestVecBufferReceiver::default();
        let buf = Self {
            data: AlignedBuffer::default(),
            range,
            committed_len: 0,
            offset: 0,
            receiver: receiver.clone(),
        };
        (buf, receiver)
    }
}

impl DataBuffer for TestVecBuffer {
    fn range(&self) -> Range<u64> {
        self.range.clone()
    }

    fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
        let remaining = &mut self.data[self.committed_len..];
        MutPtrByteSlice::from(remaining)
    }

    fn commit(&mut self, size: usize) -> Result<(), ChunkedArchiveError> {
        let mut inner = self.receiver.inner.lock();
        inner.commits.push((self.offset, size));
        inner.output = self.data.to_vec();
        self.offset += size as u64;
        self.committed_len += size;
        self.receiver.on_commit.notify_all();
        Ok(())
    }
}

impl PageRequest for TestVecBuffer {
    fn prepare(
        &mut self,
        read_range: Range<u64>,
        _flush_alignment: Option<NonZero<usize>>,
    ) -> Result<(), ChunkedArchiveError> {
        let size = (read_range.end - read_range.start) as usize;
        if self.data.len() < size {
            self.data.resize(size, 0);
        }
        self.range = read_range.clone();
        self.offset = read_range.start;
        Ok(())
    }

    fn split_at(&mut self, mid: u64) -> Self {
        assert_eq!(self.committed_len, 0, "split_at must be called before commit");
        assert!(mid > self.range.start && mid < self.range.end);
        let head_range = self.range.start..mid;
        self.range.start = mid;
        self.offset = mid;
        Self {
            data: AlignedBuffer::default(),
            range: head_range.clone(),
            committed_len: 0,
            offset: head_range.start,
            receiver: self.receiver.clone(),
        }
    }

    fn set_failure_status(&mut self, status: zx::Status) {
        self.receiver.inner.lock().failure_status = Some(status);
    }
}

/// A [`DeliveryHandler`] test adapter that implements `get_page_request` via a closure.
///
/// The closure takes `(key: u64, range: Range<u64>)` where:
/// - `key`: The pager port key identifying the mapped file.
/// - `range`: The byte range requested to be paged in.
///
/// And returns `R: PageRequest` (any type implementing [`PageRequest`]) to receive the paged data.
///
/// [`DeliveryHandler::prepare_register_blob`] defaults to a no-op `Ok(())`.
pub struct TestDeliveryHandler<F>(pub F);

impl<F, R: PageRequest> DeliveryHandler for TestDeliveryHandler<F>
where
    F: Fn(u64, Range<u64>) -> R + Send + Sync + 'static,
{
    type Request = R;
    type BlobRegistration = ();

    fn get_page_request(self: &Arc<Self>, key: u64, range: Range<u64>) -> Self::Request {
        (self.0)(key, range)
    }

    fn prepare_register_blob(
        &self,
        _key: u64,
        _max_leaf_bytes: usize,
    ) -> Result<Self::BlobRegistration, anyhow::Error> {
        Ok(())
    }
}

/// Serializes an on-disk `AttributeId::FSVERITY_MERKLE` buffer (non-root SHA-256 Merkle layers
/// padded to [`crate::BLOCK_SIZE`], followed by a trailing [`crate::BLOCK_SIZE`] block starting
/// with a 256-byte `FsVerityDescriptorRaw` header) for testing.
pub fn serialize_fsverity_metadata(
    file_data: &[u8],
    descriptor_file_size: u64,
    salt: &[u8],
) -> Vec<u8> {
    serialize_fsverity_metadata_with_algorithm(file_data, descriptor_file_size, salt, 1)
}

/// Serializes an on-disk `AttributeId::FSVERITY_MERKLE` buffer using fsverity hash `algorithm`
/// (`1` = SHA-256, `2` = SHA-512) for testing.
pub fn serialize_fsverity_metadata_with_algorithm(
    file_data: &[u8],
    descriptor_file_size: u64,
    salt: &[u8],
    algorithm: u8,
) -> Vec<u8> {
    assert!(salt.len() <= 32, "fsverity salt must be at most 32 bytes");
    let block_size = crate::BLOCK_SIZE as usize;
    let hasher = match algorithm {
        1 => FsVerityHasher::Sha256(FsVerityHasherOptions::new(salt.to_vec(), block_size)),
        2 => FsVerityHasher::Sha512(FsVerityHasherOptions::new(salt.to_vec(), block_size)),
        _ => panic!("unsupported fsverity algorithm {algorithm}"),
    };
    let tree = fsverity_merkle::from_slice(file_data, hasher.clone());

    let mut merkle_attr = Vec::new();
    for layer in tree.levels().iter().rev() {
        if layer.len() <= hasher.hash_size() {
            continue;
        }
        merkle_attr.extend_from_slice(layer);
        merkle_attr.resize(merkle_attr.len().next_multiple_of(block_size), 0);
    }

    let desc_offset = merkle_attr.len();
    merkle_attr.resize(desc_offset + block_size, 0);
    let desc = &mut merkle_attr[desc_offset..desc_offset + 256];
    desc[0] = 1; // version = 1
    desc[1] = algorithm;
    desc[2] = crate::BLOCK_SIZE.trailing_zeros() as u8;
    desc[3] = salt.len() as u8;
    desc[8..16].copy_from_slice(&descriptor_file_size.to_le_bytes());
    desc[16..16 + tree.root().len()].copy_from_slice(tree.root());
    desc[80..80 + salt.len()].copy_from_slice(salt);
    merkle_attr
}
