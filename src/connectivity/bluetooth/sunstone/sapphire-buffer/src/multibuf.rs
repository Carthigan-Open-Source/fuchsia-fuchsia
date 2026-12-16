// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Logical byte sequences backed by queues of non-contiguous buffer chunks.

use sapphire_collections::AllocError;
use sapphire_collections::deque::Deque;
use sapphire_collections::storage::{DefaultStorageFamily, StorageFamily};

use crate::buffer::{Buffer, BufferView, OutOfBounds};

/// Error returned when splitting a [`MultiBuf`] fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SplitError {
    /// The requested split offset exceeded the total byte length of the multi-buf.
    #[error(transparent)]
    OutOfBounds(#[from] OutOfBounds),
    /// Backing chunk-queue storage failed to allocate space for the split half.
    #[error("backing chunk queue allocation failed")]
    Alloc,
}

impl From<AllocError> for SplitError {
    fn from(_: AllocError) -> Self {
        Self::Alloc
    }
}

/// A logical byte sequence backed by a [`Deque`] of non-contiguous chunks.
///
/// Works with any [`BufferView`] chunk type such as [`Buffer`] or [`BufferMut`](crate::BufferMut).
/// When instantiated with shared [`Buffer`] chunks, `MultiBuf` also provides zero-copy stream
/// splitting via [`split_to`](Self::split_to), [`split_off`](Self::split_off), and
/// [`take_chunk`](Self::take_chunk).
///
/// # Examples
///
/// ```
/// use sapphire_buffer::{Buffer, MultiBuf};
/// # use sapphire_collections::storage::ArrayStorage;
///
/// let a = [1u8, 2, 3];
/// let b = [4u8, 5];
/// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
/// mb.push_back(Buffer::new(&a[..])).unwrap();
/// mb.push_back(Buffer::new(&b[..])).unwrap();
/// let head = mb.split_to(4).unwrap();
/// assert_eq!(head.len(), 4);
/// assert_eq!(mb.len(), 1);
/// ```
pub struct MultiBuf<B, S: StorageFamily> {
    chunks: Deque<B, S>,
}

impl<B: BufferView, S: DefaultStorageFamily> Default for MultiBuf<B, S> {
    fn default() -> Self {
        Self::new_in(S::default_storage())
    }
}

impl<B: BufferView, S: StorageFamily> MultiBuf<B, S> {
    /// Creates an empty `MultiBuf` backed by `storage`.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::{ArrayStorage, DefaultStorageFamily};
    ///
    /// let storage = ArrayStorage::<4>::default_storage();
    /// let mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new_in(storage);
    /// assert!(mb.is_empty());
    /// ```
    pub fn new_in(storage: S::Storage<B>) -> Self {
        Self { chunks: Deque::new_in(storage) }
    }

    /// Creates an empty `MultiBuf` using default storage initialization.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
    /// assert!(mb.is_empty());
    /// ```
    pub fn new() -> Self
    where
        S: DefaultStorageFamily,
    {
        Self::default()
    }

    /// Returns `true` if the multi-buf contains no chunks.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// assert!(mb.is_empty());
    /// mb.push_back(Buffer::new(&[1u8][..])).unwrap();
    /// assert!(!mb.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Returns the number of chunks currently stored in the multi-buf.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2][..])).unwrap();
    /// assert_eq!(mb.chunk_count(), 1);
    /// ```
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Returns the total number of active bytes across all chunks.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2][..])).unwrap();
    /// mb.push_back(Buffer::new(&[3u8, 4, 5][..])).unwrap();
    /// assert_eq!(mb.len(), 5);
    /// ```
    pub fn len(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.as_ref().len()).sum()
    }

    /// Prepends `chunk` to the front of the multi-buf.
    ///
    /// # Errors
    ///
    /// Returns `Err(chunk)` if the backing chunk queue cannot grow to hold another chunk.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[2u8][..])).unwrap();
    /// mb.push_front(Buffer::new(&[1u8][..])).unwrap();
    /// let mut out = [0u8; 2];
    /// mb.copy_to(&mut out, 0);
    /// assert_eq!(out, [1, 2]);
    /// ```
    pub fn push_front(&mut self, chunk: B) -> Result<(), B> {
        self.chunks.push_front(chunk)
    }

    /// Appends `chunk` to the back of the multi-buf.
    ///
    /// # Errors
    ///
    /// Returns `Err(chunk)` if the backing chunk queue cannot grow to hold another chunk.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<1>>::new();
    /// mb.push_back(Buffer::new(&[1u8][..])).unwrap();
    /// assert!(mb.push_back(Buffer::new(&[2u8][..])).is_err());
    /// ```
    pub fn push_back(&mut self, chunk: B) -> Result<(), B> {
        self.chunks.push_back(chunk)
    }

    /// Removes and returns the front chunk, if any.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[7u8, 8][..])).unwrap();
    /// assert_eq!(mb.pop_front().unwrap().as_slice(), &[7, 8]);
    /// assert!(mb.pop_front().is_none());
    /// ```
    pub fn pop_front(&mut self) -> Option<B> {
        self.chunks.pop_front()
    }

    /// Removes and returns the back chunk, if any.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8][..])).unwrap();
    /// mb.push_back(Buffer::new(&[2u8][..])).unwrap();
    /// assert_eq!(mb.pop_back().unwrap().as_slice(), &[2]);
    /// ```
    pub fn pop_back(&mut self) -> Option<B> {
        self.chunks.pop_back()
    }

    /// Moves all chunks from `other` to the back of `self`, leaving `other` empty.
    ///
    /// Reserves space before moving any chunks so both multi-bufs stay unchanged on error.
    ///
    /// # Errors
    ///
    /// Returns [`AllocError`] if `self` cannot reserve capacity for `other.chunk_count()` chunks.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut a = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
    /// let mut b = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
    /// a.push_back(Buffer::new(&[1u8, 2][..])).unwrap();
    /// b.push_back(Buffer::new(&[3u8, 4][..])).unwrap();
    /// a.append(&mut b).unwrap();
    /// assert!(b.is_empty());
    /// assert_eq!(a.len(), 4);
    /// ```
    pub fn append(&mut self, other: &mut Self) -> Result<(), AllocError> {
        if other.chunks.is_empty() {
            return Ok(());
        }
        self.chunks.try_reserve(other.chunks.len())?;
        while let Some(chunk) = other.chunks.pop_front() {
            self.chunks.push_back(chunk).ok().expect("reserved capacity");
        }
        Ok(())
    }

    /// Discards up to `count` bytes from the front of the sequence.
    ///
    /// Drops fully consumed leading chunks and truncates a partially consumed chunk in place.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2, 3][..])).unwrap();
    /// mb.truncate_front(2);
    /// let mut out = [0u8; 1];
    /// assert_eq!(mb.copy_to(&mut out, 0), 1);
    /// assert_eq!(out, [3]);
    /// ```
    pub fn truncate_front(&mut self, mut count: usize) {
        while count > 0 {
            let Some(front) = self.chunks.peek_front_mut() else {
                break;
            };
            let chunk_len = front.as_ref().len();
            if count >= chunk_len {
                count -= chunk_len;
                let _ = self.chunks.pop_front();
            } else {
                front.truncate_front(count).expect("count < chunk_len");
                break;
            }
        }
    }

    /// Discards up to `count` bytes from the back of the sequence.
    ///
    /// Drops fully consumed trailing chunks and truncates a partially consumed chunk in place.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2, 3][..])).unwrap();
    /// mb.truncate_back(2);
    /// let mut out = [0u8; 1];
    /// assert_eq!(mb.copy_to(&mut out, 0), 1);
    /// assert_eq!(out, [1]);
    /// ```
    pub fn truncate_back(&mut self, mut count: usize) {
        while count > 0 {
            let Some(back) = self.chunks.peek_back_mut() else {
                break;
            };
            let chunk_len = back.as_ref().len();
            if count >= chunk_len {
                count -= chunk_len;
                let _ = self.chunks.pop_back();
            } else {
                back.truncate_back(count).expect("count < chunk_len");
                break;
            }
        }
    }

    /// Returns an iterator over the active byte slice of each chunk in order.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2][..])).unwrap();
    /// mb.push_back(Buffer::new(&[3u8][..])).unwrap();
    /// let mut it = mb.chunks();
    /// assert_eq!(it.next(), Some(&[1u8, 2][..]));
    /// assert_eq!(it.next(), Some(&[3u8][..]));
    /// assert_eq!(it.next(), None);
    /// ```
    pub fn chunks(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.chunks.iter().map(AsRef::as_ref)
    }

    /// Copies bytes starting at logical `offset` into `dst`, returning the number of bytes copied.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2][..])).unwrap();
    /// mb.push_back(Buffer::new(&[3u8, 4][..])).unwrap();
    /// let mut out = [0u8; 2];
    /// assert_eq!(mb.copy_to(&mut out, 1), 2);
    /// assert_eq!(out, [2, 3]);
    /// ```
    pub fn copy_to(&self, dst: &mut [u8], mut offset: usize) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let mut dst_offset = 0;

        for chunk in self.chunks() {
            if offset >= chunk.len() {
                offset -= chunk.len();
                continue;
            }

            let avail = &chunk[offset..];
            offset = 0;

            let to_copy = core::cmp::min(avail.len(), dst.len() - dst_offset);
            dst[dst_offset..dst_offset + to_copy].copy_from_slice(&avail[..to_copy]);
            dst_offset += to_copy;

            if dst_offset >= dst.len() {
                break;
            }
        }
        dst_offset
    }
}

impl<B: BufferView + AsMut<[u8]>, S: StorageFamily> MultiBuf<B, S> {
    /// Returns an iterator over the active mutable byte slice of each chunk in order.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{BufferMut, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut a = [0u8; 2];
    /// let mut b = [0u8; 2];
    /// let mut mb = MultiBuf::<BufferMut<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(BufferMut::new(&mut a[..])).unwrap();
    /// mb.push_back(BufferMut::new(&mut b[..])).unwrap();
    /// for chunk in mb.chunks_mut() {
    ///     chunk.fill(7);
    /// }
    /// let mut out = [0u8; 4];
    /// mb.copy_to(&mut out, 0);
    /// assert_eq!(out, [7, 7, 7, 7]);
    /// ```
    pub fn chunks_mut(&mut self) -> impl ExactSizeIterator<Item = &mut [u8]> {
        self.chunks.iter_mut().map(AsMut::as_mut)
    }

    /// Copies bytes from `src` starting at logical `offset`, returning the number of bytes written.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{BufferMut, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut a = [0u8; 2];
    /// let mut b = [0u8; 2];
    /// let mut mb = MultiBuf::<BufferMut<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(BufferMut::new(&mut a[..])).unwrap();
    /// mb.push_back(BufferMut::new(&mut b[..])).unwrap();
    /// assert_eq!(mb.copy_from(&[9, 8], 1), 2);
    /// let mut out = [0u8; 4];
    /// mb.copy_to(&mut out, 0);
    /// assert_eq!(out, [0, 9, 8, 0]);
    /// ```
    pub fn copy_from(&mut self, src: &[u8], mut offset: usize) -> usize {
        if src.is_empty() {
            return 0;
        }
        let mut src_offset = 0;

        for chunk in self.chunks_mut() {
            if offset >= chunk.len() {
                offset -= chunk.len();
                continue;
            }

            let avail = &mut chunk[offset..];
            offset = 0;

            let to_copy = core::cmp::min(avail.len(), src.len() - src_offset);
            avail[..to_copy].copy_from_slice(&src[src_offset..src_offset + to_copy]);
            src_offset += to_copy;

            if src_offset >= src.len() {
                break;
            }
        }
        src_offset
    }
}

impl<'a, S: StorageFamily> MultiBuf<Buffer<'a>, S> {
    /// Splits the multi-buf at byte offset `at`, returning `[0..at]` and leaving `[at..len]` in
    /// `self`.
    ///
    /// Moves whole leading chunks and splits a boundary chunk in O(1) without copying payload
    /// bytes. Leaves `self` unchanged if an error occurs.
    ///
    /// # Errors
    ///
    /// Returns [`SplitError::OutOfBounds`] if `at` exceeds [`len`](Self::len), or
    /// [`SplitError::Alloc`] if the returned `MultiBuf` cannot reserve space for its chunks.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2, 3][..])).unwrap();
    /// mb.push_back(Buffer::new(&[4u8, 5][..])).unwrap();
    /// let head = mb.split_to(4).unwrap();
    /// let mut out = [0u8; 4];
    /// head.copy_to(&mut out, 0);
    /// assert_eq!(out, [1, 2, 3, 4]);
    /// assert_eq!(mb.len(), 1);
    /// ```
    pub fn split_to(&mut self, at: usize) -> Result<Self, SplitError>
    where
        S: DefaultStorageFamily,
    {
        let mut remaining = at;
        let mut whole_chunks = 0;
        let mut partial = 0;

        for chunk in self.chunks.iter() {
            if remaining == 0 {
                break;
            }
            let chunk_len = chunk.len();
            if remaining >= chunk_len {
                remaining -= chunk_len;
                whole_chunks += 1;
            } else {
                partial = remaining;
                remaining = 0;
                break;
            }
        }

        if remaining > 0 {
            return Err(OutOfBounds.into());
        }

        let head_chunk_count = whole_chunks + usize::from(partial > 0);
        let mut head = Self::new();
        if head_chunk_count > 0 {
            head.chunks.try_reserve(head_chunk_count)?;
        }

        for _ in 0..whole_chunks {
            let chunk = self.chunks.pop_front().expect("counted leading chunk exists");
            head.chunks.push_back(chunk).ok().expect("reserved capacity");
        }
        if partial > 0 {
            let front = self.chunks.peek_front_mut().expect("boundary chunk exists");
            let split = front.split_to(partial).expect("partial < front.len()");
            head.chunks.push_back(split).ok().expect("reserved capacity");
        }

        Ok(head)
    }

    /// Splits the multi-buf at byte offset `at`, leaving `[0..at]` in `self` and returning
    /// `[at..len]`.
    ///
    /// Moves whole trailing chunks and splits a boundary chunk in O(1) without copying payload
    /// bytes. Leaves `self` unchanged if an error occurs.
    ///
    /// # Errors
    ///
    /// Returns [`SplitError::OutOfBounds`] if `at` exceeds [`len`](Self::len), or
    /// [`SplitError::Alloc`] if the returned `MultiBuf` cannot reserve space for its chunks.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2, 3][..])).unwrap();
    /// mb.push_back(Buffer::new(&[4u8, 5][..])).unwrap();
    /// let tail = mb.split_off(2).unwrap();
    /// let mut out = [0u8; 3];
    /// tail.copy_to(&mut out, 0);
    /// assert_eq!(out, [3, 4, 5]);
    /// assert_eq!(mb.len(), 2);
    /// ```
    pub fn split_off(&mut self, at: usize) -> Result<Self, SplitError>
    where
        S: DefaultStorageFamily,
    {
        let mut remaining = at;
        let mut kept_chunks = 0;
        let mut partial = 0;

        for chunk in self.chunks.iter() {
            if remaining == 0 {
                break;
            }
            let chunk_len = chunk.len();
            if remaining >= chunk_len {
                remaining -= chunk_len;
                kept_chunks += 1;
            } else {
                partial = remaining;
                remaining = 0;
                break;
            }
        }

        if remaining > 0 {
            return Err(OutOfBounds.into());
        }

        let tail_chunk_count = self.chunks.len() - kept_chunks;
        let mut tail = Self::new();
        if tail_chunk_count > 0 {
            tail.chunks.try_reserve(tail_chunk_count)?;
        }

        let trailing_whole = self.chunks.len() - kept_chunks - usize::from(partial > 0);
        for _ in 0..trailing_whole {
            let chunk = self.chunks.pop_back().expect("counted trailing chunk exists");
            tail.chunks.push_front(chunk).ok().expect("reserved capacity");
        }
        if partial > 0 {
            let back = self.chunks.peek_back_mut().expect("boundary chunk exists");
            let split = back.split_off(partial).expect("partial < back.len()");
            tail.chunks.push_front(split).ok().expect("reserved capacity");
        }

        Ok(tail)
    }

    /// Takes the next non-empty chunk of at most `max_len` bytes from the front without allocating.
    ///
    /// Pops the front chunk directly if its length is at most `max_len`, or splits the first
    /// `max_len` bytes off the front chunk in O(1) if it is longer. Skips leading zero-length
    /// chunks and returns `None` when `max_len == 0` or no non-empty chunks remain.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, MultiBuf};
    /// # use sapphire_collections::storage::ArrayStorage;
    ///
    /// let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
    /// mb.push_back(Buffer::new(&[1u8, 2, 3, 4][..])).unwrap();
    /// let first = mb.take_chunk(3).unwrap();
    /// let second = mb.take_chunk(3).unwrap();
    /// assert_eq!(&*first, &[1, 2, 3]);
    /// assert_eq!(&*second, &[4]);
    /// assert!(mb.take_chunk(3).is_none());
    /// ```
    pub fn take_chunk(&mut self, max_len: usize) -> Option<Buffer<'a>> {
        if max_len == 0 {
            return None;
        }
        while let Some(front) = self.chunks.peek_front_mut() {
            if front.is_empty() {
                let _ = self.chunks.pop_front();
                continue;
            }
            if front.len() <= max_len {
                return self.chunks.pop_front();
            }
            return Some(front.split_to(max_len).expect("max_len < front.len()"));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferMut;
    use core::alloc::Layout;
    use sapphire_collections::storage::{ArrayStorage, Storage};

    /// Verifies pushing, copying, mutating via `chunks_mut`, and truncating a mutable `MultiBuf`.
    #[test]
    fn multibuf_mutable_basic_ops() {
        let mut a = [1u8; 10];
        let mut b = [2u8; 20];
        let mut c = [3u8; 30];

        let mut multibuf = MultiBuf::<BufferMut<'_>, ArrayStorage<4>>::new();
        assert!(multibuf.is_empty());
        assert_eq!(multibuf.chunk_count(), 0);
        assert_eq!(multibuf.len(), 0);

        multibuf.push_back(BufferMut::new(&mut a[..])).unwrap();
        multibuf.push_back(BufferMut::new(&mut b[..])).unwrap();
        multibuf.push_back(BufferMut::new(&mut c[..])).unwrap();

        assert_eq!(multibuf.chunk_count(), 3);
        assert_eq!(multibuf.len(), 60);

        let mut out = [0u8; 60];
        assert_eq!(multibuf.copy_to(&mut out, 0), 60);
        assert_eq!(&out[0..10], &[1u8; 10]);
        assert_eq!(&out[10..30], &[2u8; 20]);
        assert_eq!(&out[30..60], &[3u8; 30]);

        assert_eq!(multibuf.copy_from(&[9u8; 15], 5), 15);
        let mut out_modified = [0u8; 60];
        multibuf.copy_to(&mut out_modified, 0);
        assert_eq!(&out_modified[0..5], &[1u8; 5]);
        assert_eq!(&out_modified[5..20], &[9u8; 15]);
        assert_eq!(&out_modified[20..30], &[2u8; 10]);
        assert_eq!(&out_modified[30..60], &[3u8; 30]);

        multibuf.truncate_front(15);
        assert_eq!(multibuf.chunk_count(), 2);
        assert_eq!(multibuf.len(), 45);

        let mut expected = [2u8; 15];
        expected[0..5].fill(9);
        let mut out2 = [0u8; 45];
        multibuf.copy_to(&mut out2, 0);
        assert_eq!(&out2[0..15], &expected);
        assert_eq!(&out2[15..45], &[3u8; 30]);

        multibuf.truncate_back(20);
        assert_eq!(multibuf.chunk_count(), 2);
        assert_eq!(multibuf.len(), 25);

        let mut out3 = [0u8; 25];
        multibuf.copy_to(&mut out3, 0);
        assert_eq!(&out3[0..15], &expected);
        assert_eq!(&out3[15..25], &[3u8; 10]);

        for chunk in multibuf.chunks_mut() {
            chunk[0] = 0xFF;
        }
        let mut iter = multibuf.chunks();
        assert_eq!(iter.len(), 2);
        assert_eq!(iter.next().unwrap()[0], 0xFF);
        assert_eq!(iter.next().unwrap()[0], 0xFF);
    }

    /// Verifies `push_front`, `pop_front`, `pop_back`, and atomic `append` behavior.
    #[test]
    fn multibuf_push_pop_and_append() {
        let a = [1u8; 10];
        let b = [2u8; 20];
        let c = [3u8; 5];

        let mut mb1 = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
        mb1.push_back(Buffer::new(&b[..])).unwrap();
        mb1.push_front(Buffer::new(&a[..])).unwrap();
        assert_eq!(mb1.len(), 30);

        // Appending into a full fixed-capacity MultiBuf fails atomically.
        let mut mb2 = MultiBuf::<Buffer<'_>, ArrayStorage<2>>::new();
        mb2.push_back(Buffer::new(&c[..])).unwrap();
        assert!(mb1.append(&mut mb2).is_err());
        assert_eq!(mb1.chunk_count(), 2);
        assert_eq!(mb2.chunk_count(), 1);

        let popped_front = mb1.pop_front().unwrap();
        assert_eq!(popped_front.len(), 10);
        mb1.append(&mut mb2).unwrap();
        assert!(mb2.is_empty());
        assert_eq!(mb1.chunk_count(), 2);
        assert_eq!(mb1.len(), 25);

        let popped_back = mb1.pop_back().unwrap();
        assert_eq!(&*popped_back, &[3u8; 5]);
        assert_eq!(mb1.pop_back().unwrap().len(), 20);
        assert!(mb1.is_empty());
    }

    /// Verifies zero-copy `split_to`, `split_off`, and `take_chunk` across chunk boundaries.
    #[test]
    fn multibuf_shared_split_and_take_chunk() {
        let a = [1u8, 2, 3, 4];
        let b = [5u8, 6, 7, 8];
        let c = [9u8, 10];

        let mut mb = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
        mb.push_back(Buffer::new(&a[..])).unwrap();
        mb.push_back(Buffer::new(&b[..])).unwrap();
        mb.push_back(Buffer::new(&c[..])).unwrap();

        assert_eq!(mb.split_to(11).err(), Some(SplitError::OutOfBounds(OutOfBounds)));
        assert_eq!(mb.split_off(11).err(), Some(SplitError::OutOfBounds(OutOfBounds)));
        assert_eq!(mb.len(), 10);

        let head = mb.split_to(6).unwrap();
        let mut head_bytes = [0u8; 6];
        head.copy_to(&mut head_bytes, 0);
        assert_eq!(head_bytes, [1, 2, 3, 4, 5, 6]);
        assert_eq!(mb.len(), 4);

        let tail = mb.split_off(1).unwrap();
        let mut mid_bytes = [0u8; 1];
        mb.copy_to(&mut mid_bytes, 0);
        assert_eq!(mid_bytes, [7]);

        let mut tail_bytes = [0u8; 3];
        tail.copy_to(&mut tail_bytes, 0);
        assert_eq!(tail_bytes, [8, 9, 10]);

        let mut stream = MultiBuf::<Buffer<'_>, ArrayStorage<4>>::new();
        stream.push_back(Buffer::new(&[][..])).unwrap();
        stream.push_back(Buffer::new(&a[..])).unwrap();
        stream.push_back(Buffer::new(&c[..])).unwrap();

        assert!(stream.take_chunk(0).is_none());
        assert_eq!(&*stream.take_chunk(3).unwrap(), &[1, 2, 3]);
        assert_eq!(&*stream.take_chunk(3).unwrap(), &[4]);
        assert_eq!(&*stream.take_chunk(3).unwrap(), &[9, 10]);
        assert!(stream.take_chunk(3).is_none());
        assert!(stream.is_empty());
    }

    /// Verifies `split_to` and `split_off` leave `self` unchanged when allocating the split half
    /// fails.
    #[test]
    fn multibuf_split_alloc_failure_is_atomic() {
        struct ExhaustedDefaultFamily;

        impl StorageFamily for ExhaustedDefaultFamily {
            type Storage<T> = sapphire_collections::storage::InlineStorage<[T; 2]>;
        }

        impl DefaultStorageFamily for ExhaustedDefaultFamily {
            fn default_storage<T>() -> sapphire_collections::storage::InlineStorage<[T; 2]> {
                let mut storage = sapphire_collections::storage::InlineStorage::new();
                let _ = storage.allocate(Layout::new::<()>());
                storage
            }
        }

        let mut mb = MultiBuf::<Buffer<'static>, ExhaustedDefaultFamily>::new_in(
            sapphire_collections::storage::InlineStorage::new(),
        );
        mb.push_back(Buffer::new(&b"hello"[..])).unwrap();
        mb.push_back(Buffer::new(&b"world"[..])).unwrap();

        assert_eq!(mb.split_to(7).err(), Some(SplitError::Alloc));
        assert_eq!(mb.split_off(3).err(), Some(SplitError::Alloc));
        assert_eq!(mb.chunk_count(), 2);
        assert_eq!(mb.len(), 10);
        let mut out = [0u8; 10];
        mb.copy_to(&mut out, 0);
        assert_eq!(&out, b"helloworld");
    }
}

#[cfg(all(test, feature = "std"))]
mod proptests {
    extern crate alloc;
    use super::*;
    use crate::buffer::BufferMut;
    use proptest::prelude::*;
    use sapphire_collections::storage::Global;

    #[derive(Debug, Clone)]
    enum MutMultiBufOp {
        PushBack { size: usize },
        PushFront { size: usize },
        PopBack,
        PopFront,
        TruncateFront(usize),
        TruncateBack(usize),
        Write { offset: usize, val: u8, len: usize },
    }

    fn mut_op_strategy() -> impl Strategy<Value = MutMultiBufOp> {
        prop_oneof![
            (1usize..32).prop_map(|size| MutMultiBufOp::PushBack { size }),
            (1usize..32).prop_map(|size| MutMultiBufOp::PushFront { size }),
            Just(MutMultiBufOp::PopBack),
            Just(MutMultiBufOp::PopFront),
            (0usize..64).prop_map(MutMultiBufOp::TruncateFront),
            (0usize..128).prop_map(MutMultiBufOp::TruncateBack),
            (0usize..128, 0u8..255, 1usize..32)
                .prop_map(|(offset, val, len)| { MutMultiBufOp::Write { offset, val, len } }),
        ]
    }

    #[derive(Debug, Clone)]
    enum SharedMultiBufOp {
        PushBack(alloc::vec::Vec<u8>),
        PushFront(alloc::vec::Vec<u8>),
        SplitTo(usize),
        SplitOff(usize),
        TakeChunk(usize),
        TruncateFront(usize),
        TruncateBack(usize),
    }

    fn shared_op_strategy() -> impl Strategy<Value = SharedMultiBufOp> {
        prop_oneof![
            prop::collection::vec(any::<u8>(), 0..24).prop_map(SharedMultiBufOp::PushBack),
            prop::collection::vec(any::<u8>(), 0..24).prop_map(SharedMultiBufOp::PushFront),
            (0usize..80).prop_map(SharedMultiBufOp::SplitTo),
            (0usize..80).prop_map(SharedMultiBufOp::SplitOff),
            (0usize..32).prop_map(SharedMultiBufOp::TakeChunk),
            (0usize..40).prop_map(SharedMultiBufOp::TruncateFront),
            (0usize..40).prop_map(SharedMultiBufOp::TruncateBack),
        ]
    }

    proptest! {
        /// Verifies randomized mutable `MultiBuf` operations against a flat `Vec<u8>` model.
        #[test]
        fn multibuf_mut_differential(
            ops in prop::collection::vec(mut_op_strategy(), 1..100),
        ) {
            let mut multibuf = MultiBuf::<BufferMut<'static>, Global>::new();
            let mut reference = alloc::vec::Vec::<u8>::new();
            let mut chunk_counter = 0usize;

            for op in ops {
                match op {
                    MutMultiBufOp::PushBack { size } => {
                        let chunk_val = (chunk_counter % 256) as u8;
                        chunk_counter += 1;
                        let chunk = BufferMut::from(alloc::vec![chunk_val; size]);
                        multibuf.push_back(chunk).unwrap();
                        reference.extend(core::iter::repeat_n(chunk_val, size));
                    }
                    MutMultiBufOp::PushFront { size } => {
                        let chunk_val = (chunk_counter % 256) as u8;
                        chunk_counter += 1;
                        let chunk = BufferMut::from(alloc::vec![chunk_val; size]);
                        multibuf.push_front(chunk).unwrap();
                        let mut new_ref = alloc::vec::Vec::with_capacity(size + reference.len());
                        new_ref.extend(core::iter::repeat_n(chunk_val, size));
                        new_ref.extend(&reference);
                        reference = new_ref;
                    }
                    MutMultiBufOp::PopBack => {
                        if let Some(popped) = multibuf.pop_back() {
                            let new_len = reference.len().saturating_sub(popped.len());
                            reference.truncate(new_len);
                        }
                    }
                    MutMultiBufOp::PopFront => {
                        if let Some(popped) = multibuf.pop_front() {
                            let popped_len = popped.len();
                            if popped_len >= reference.len() {
                                reference.clear();
                            } else {
                                reference.drain(0..popped_len);
                            }
                        }
                    }
                    MutMultiBufOp::TruncateFront(amt) => {
                        multibuf.truncate_front(amt);
                        if amt >= reference.len() {
                            reference.clear();
                        } else {
                            reference.drain(0..amt);
                        }
                    }
                    MutMultiBufOp::TruncateBack(amt) => {
                        multibuf.truncate_back(amt);
                        let new_len = reference.len().saturating_sub(amt);
                        reference.truncate(new_len);
                    }
                    MutMultiBufOp::Write { offset, val, len } => {
                        if offset < reference.len() {
                            let src = alloc::vec![val; len];
                            let written = multibuf.copy_from(&src, offset);
                            let write_end = core::cmp::min(offset + written, reference.len());
                            reference[offset..write_end].fill(val);
                        }
                    }
                }

                assert_eq!(multibuf.len(), reference.len());
                let mut out = alloc::vec![0u8; reference.len()];
                multibuf.copy_to(&mut out, 0);
                assert_eq!(out, reference);
            }
        }

        /// Verifies randomized shared `MultiBuf` splitting and `take_chunk` against a flat `Vec<u8>`.
        #[test]
        fn multibuf_shared_split_differential(
            ops in prop::collection::vec(shared_op_strategy(), 1..80),
        ) {
            let mut multibuf = MultiBuf::<Buffer<'static>, Global>::new();
            let mut reference = alloc::vec::Vec::<u8>::new();

            for op in ops {
                match op {
                    SharedMultiBufOp::PushBack(bytes) => {
                        let rc = alloc::rc::Rc::<[u8]>::from(bytes.as_slice());
                        multibuf.push_back(Buffer::new(rc)).unwrap();
                        reference.extend_from_slice(&bytes);
                    }
                    SharedMultiBufOp::PushFront(bytes) => {
                        let rc = alloc::rc::Rc::<[u8]>::from(bytes.as_slice());
                        multibuf.push_front(Buffer::new(rc)).unwrap();
                        let mut new_ref = bytes;
                        new_ref.extend_from_slice(&reference);
                        reference = new_ref;
                    }
                    SharedMultiBufOp::SplitTo(at) => {
                        let res = multibuf.split_to(at);
                        if at <= reference.len() {
                            let head = res.unwrap();
                            let mut head_out = alloc::vec![0u8; at];
                            assert_eq!(head.copy_to(&mut head_out, 0), at);
                            assert_eq!(head_out, &reference[..at]);
                            reference.drain(..at);
                        } else {
                            assert_eq!(res.err(), Some(SplitError::OutOfBounds(OutOfBounds)));
                        }
                    }
                    SharedMultiBufOp::SplitOff(at) => {
                        let res = multibuf.split_off(at);
                        if at <= reference.len() {
                            let tail = res.unwrap();
                            let expected_tail = reference.split_off(at);
                            let mut tail_out = alloc::vec![0u8; expected_tail.len()];
                            assert_eq!(tail.copy_to(&mut tail_out, 0), expected_tail.len());
                            assert_eq!(tail_out, expected_tail);
                        } else {
                            assert_eq!(res.err(), Some(SplitError::OutOfBounds(OutOfBounds)));
                        }
                    }
                    SharedMultiBufOp::TakeChunk(max_len) => {
                        let taken = multibuf.take_chunk(max_len);
                        if max_len == 0 || reference.is_empty() {
                            assert!(taken.is_none());
                        } else {
                            let chunk = taken.unwrap();
                            assert!(!chunk.is_empty());
                            assert!(chunk.len() <= max_len);
                            assert_eq!(chunk.as_slice(), &reference[..chunk.len()]);
                            reference.drain(..chunk.len());
                        }
                    }
                    SharedMultiBufOp::TruncateFront(amt) => {
                        multibuf.truncate_front(amt);
                        let drop_len = core::cmp::min(amt, reference.len());
                        reference.drain(..drop_len);
                    }
                    SharedMultiBufOp::TruncateBack(amt) => {
                        multibuf.truncate_back(amt);
                        let new_len = reference.len().saturating_sub(amt);
                        reference.truncate(new_len);
                    }
                }

                assert_eq!(multibuf.len(), reference.len());
                let mut out = alloc::vec![0u8; reference.len()];
                multibuf.copy_to(&mut out, 0);
                assert_eq!(out, reference);
            }
        }
    }
}
