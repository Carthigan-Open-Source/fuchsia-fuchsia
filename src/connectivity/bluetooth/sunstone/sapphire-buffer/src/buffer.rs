// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Type-erased shared and exclusive byte buffer views.
//!
//! [`Buffer`] is a shared, cloneable, read-only byte view supporting O(1) zero-copy splitting.
//! [`BufferMut`] is an exclusively owned mutable byte view. Backing handles for [`Buffer`]
//! implement [`Share`] so cloning a `Buffer` duplicates only the handle rather than copying
//! payload bytes.

#[cfg(feature = "alloc")]
extern crate alloc;

use core::fmt;
use core::ops::{Deref, DerefMut};

use crate::type_erase::{DynLike, Unsize};

/// Error returned when a buffer view operation exceeds the active slice bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("buffer view operation exceeded slice bounds")]
pub struct OutOfBounds;

/// Common byte-view operations shared by [`Buffer`] and [`BufferMut`].
///
/// Implementations expose their active bytes through [`AsRef<[u8]>`](AsRef) and allow shrinking
/// the active window from either end without reallocating or mutating the backing storage.
pub trait BufferView: AsRef<[u8]> {
    /// Advances the start of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds `self.as_ref().len()`, leaving the view
    /// unchanged.
    fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds>;

    /// Shrinks the end of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds `self.as_ref().len()`, leaving the view
    /// unchanged.
    fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds>;

    /// Shrinks the end of the active view to `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `len` exceeds `self.as_ref().len()`, leaving the view
    /// unchanged.
    fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        let excess = self.as_ref().len().checked_sub(len).ok_or(OutOfBounds)?;
        self.truncate_back(excess)
    }
}

/// Duplication trait for handles that share backing bytes without copying payload data.
///
/// Implementations must duplicate only the handle in O(1), such as bumping a reference count
/// or copying a slice reference, rather than cloning the underlying byte payload.
pub trait Share: Sized {
    /// Returns a new handle sharing the same backing bytes without copying the payload.
    fn share(&self) -> Self;
}

impl Share for &[u8] {
    fn share(&self) -> Self {
        *self
    }
}

impl Share for Buffer<'_> {
    fn share(&self) -> Self {
        Self::clone(self)
    }
}

#[cfg(feature = "alloc")]
impl Share for alloc::sync::Arc<[u8]> {
    fn share(&self) -> Self {
        Self::clone(self)
    }
}

#[cfg(feature = "alloc")]
impl Share for alloc::rc::Rc<[u8]> {
    fn share(&self) -> Self {
        Self::clone(self)
    }
}

type BufferData<'a> = DynLike<[usize; 2], dyn SharedBuf<'a> + 'a>;
type BufferMutData<'a> = DynLike<[usize; 2], dyn MutBuf + 'a>;

impl Clone for BufferData<'_> {
    fn clone(&self) -> Self {
        self.clone_as_buffer()
    }
}

/// Dyn-compatible backing interface for cloneable read-only buffers.
trait SharedBuf<'a>: AsRef<[u8]> {
    /// Duplicates the concrete backing handle into a new inline type-erased buffer.
    fn clone_as_buffer(&self) -> BufferData<'a>;
}

impl<'a, T: AsRef<[u8]> + Share + 'a> SharedBuf<'a> for T {
    fn clone_as_buffer(&self) -> BufferData<'a> {
        DynLike::new(self.share())
    }
}

// SAFETY: Standard unsizing coercion preserving pointer address and provenance without
// dereferencing `ptr`.
unsafe impl<'a, T: SharedBuf<'a> + 'a> Unsize<dyn SharedBuf<'a> + 'a> for T {
    fn unsize_ptr(ptr: *mut Self) -> *mut (dyn SharedBuf<'a> + 'a) {
        ptr as *mut (dyn SharedBuf<'a> + 'a)
    }
}

/// Dyn-compatible backing interface for exclusively owned mutable buffers.
trait MutBuf: AsRef<[u8]> + AsMut<[u8]> {}

impl<T: AsRef<[u8]> + AsMut<[u8]>> MutBuf for T {}

// SAFETY: Standard unsizing coercion preserving pointer address and provenance without
// dereferencing `ptr`.
unsafe impl<'a, T: MutBuf + 'a> Unsize<dyn MutBuf + 'a> for T {
    fn unsize_ptr(ptr: *mut Self) -> *mut (dyn MutBuf + 'a) {
        ptr as *mut (dyn MutBuf + 'a)
    }
}

/// Active window `[offset..offset + len]` over a slice-backed buffer `D`.
#[derive(Clone)]
struct Sliced<D> {
    data: D,
    // Invariant: `offset + len` never exceeds the backing slice length.
    offset: usize,
    len: usize,
}

impl<D> Sliced<D> {
    fn new<T>(data: D) -> Self
    where
        D: AsRef<[T]>,
    {
        let len = data.as_ref().len();
        Self { data, offset: 0, len }
    }

    fn offset(&self) -> usize {
        self.offset
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
        if count > self.len {
            return Err(OutOfBounds);
        }
        self.offset += count;
        self.len -= count;
        Ok(())
    }

    fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
        if count > self.len {
            return Err(OutOfBounds);
        }
        self.len -= count;
        Ok(())
    }

    fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        if len > self.len {
            return Err(OutOfBounds);
        }
        self.len = len;
        Ok(())
    }

    fn as_slice<T>(&self) -> &[T]
    where
        D: AsRef<[T]>,
    {
        &self.data.as_ref()[self.offset..self.offset + self.len]
    }

    fn as_mut_slice<T>(&mut self) -> &mut [T]
    where
        D: AsMut<[T]>,
    {
        &mut self.data.as_mut()[self.offset..self.offset + self.len]
    }
}

/// A shared, cloneable, read-only byte buffer view.
///
/// Cloning a `Buffer` duplicates its backing handle and active window bounds without copying
/// payload bytes.
///
/// # Examples
///
/// ```
/// use sapphire_buffer::Buffer;
///
/// let bytes = [10u8, 20, 30, 40];
/// let mut buf = Buffer::new(&bytes[..]);
/// let head = buf.split_to(2).unwrap();
/// assert_eq!(head.as_slice(), &[10, 20]);
/// assert_eq!(buf.as_slice(), &[30, 40]);
/// ```
#[derive(Clone)]
pub struct Buffer<'a> {
    inner: Sliced<BufferData<'a>>,
}

impl<'a> Buffer<'a> {
    /// Creates a `Buffer` backed by `backing`.
    ///
    /// `backing` must implement [`Share`] so clones share bytes without copying payload data, and
    /// must fit in two `usize` words with alignment at most `align_of::<usize>()` (enforced at
    /// compile time).
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [1u8, 2, 3];
    /// let buf = Buffer::new(&raw[..]);
    /// assert_eq!(buf.len(), 3);
    /// assert_eq!(buf.as_slice(), &[1, 2, 3]);
    /// ```
    ///
    /// Owned types that copy payload bytes on `Clone`, such as `Box<[u8]>`, do not implement
    /// [`Share`] and are rejected at compile time:
    ///
    /// ```compile_fail
    /// use sapphire_buffer::Buffer;
    ///
    /// let boxed: Box<[u8]> = vec![1u8, 2, 3].into_boxed_slice();
    /// let _buf = Buffer::new(boxed);
    /// ```
    pub fn new<T: AsRef<[u8]> + Share + 'a>(backing: T) -> Self {
        Self { inner: Sliced::new(DynLike::new(backing)) }
    }

    /// Returns the starting byte offset of the active view within the backing slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [1u8, 2, 3, 4];
    /// let mut buf = Buffer::new(&raw[..]);
    /// buf.truncate_front(2).unwrap();
    /// assert_eq!(buf.offset(), 2);
    /// ```
    pub fn offset(&self) -> usize {
        self.inner.offset()
    }

    /// Returns the number of bytes in the active view.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [1u8, 2, 3];
    /// let buf = Buffer::new(&raw[..]);
    /// assert_eq!(buf.len(), 3);
    /// ```
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the active view contains zero bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let buf = Buffer::new(&[][..]);
    /// assert!(buf.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the active view as a byte slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [4u8, 5, 6];
    /// let buf = Buffer::new(&raw[..]);
    /// assert_eq!(buf.as_slice(), &[4, 5, 6]);
    /// ```
    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    /// Advances the start of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, OutOfBounds};
    ///
    /// let raw = [1u8, 2, 3, 4];
    /// let mut buf = Buffer::new(&raw[..]);
    /// buf.truncate_front(1).unwrap();
    /// assert_eq!(buf.as_slice(), &[2, 3, 4]);
    /// assert_eq!(buf.truncate_front(4), Err(OutOfBounds));
    /// ```
    pub fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_front(count)
    }

    /// Shrinks the end of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, OutOfBounds};
    ///
    /// let raw = [1u8, 2, 3, 4];
    /// let mut buf = Buffer::new(&raw[..]);
    /// buf.truncate_back(2).unwrap();
    /// assert_eq!(buf.as_slice(), &[1, 2]);
    /// assert_eq!(buf.truncate_back(3), Err(OutOfBounds));
    /// ```
    pub fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_back(count)
    }

    /// Shrinks the end of the active view to `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `len` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, OutOfBounds};
    ///
    /// let raw = [1u8, 2, 3, 4];
    /// let mut buf = Buffer::new(&raw[..]);
    /// buf.truncate_to(2)?;
    /// assert_eq!(buf.as_slice(), &[1, 2]);
    /// assert_eq!(buf.truncate_to(3), Err(OutOfBounds));
    /// # Ok::<(), OutOfBounds>(())
    /// ```
    pub fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_to(len)
    }

    /// Splits the view at `at`, returning `[0..at]` and leaving `[at..len]` in `self`.
    ///
    /// This operation duplicates the backing handle in O(1) without copying payload bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `at` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [10u8, 20, 30, 40];
    /// let mut buf = Buffer::new(&raw[..]);
    /// let head = buf.split_to(3).unwrap();
    /// assert_eq!(head.as_slice(), &[10, 20, 30]);
    /// assert_eq!(buf.as_slice(), &[40]);
    /// ```
    pub fn split_to(&mut self, at: usize) -> Result<Buffer<'a>, OutOfBounds> {
        if at > self.inner.len {
            return Err(OutOfBounds);
        }
        let mut head = self.clone();
        head.inner.len = at;
        self.inner.offset += at;
        self.inner.len -= at;
        Ok(head)
    }

    /// Splits the view at `at`, leaving `[0..at]` in `self` and returning `[at..len]`.
    ///
    /// This operation duplicates the backing handle in O(1) without copying payload bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `at` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::Buffer;
    ///
    /// let raw = [10u8, 20, 30, 40];
    /// let mut buf = Buffer::new(&raw[..]);
    /// let tail = buf.split_off(1).unwrap();
    /// assert_eq!(buf.as_slice(), &[10]);
    /// assert_eq!(tail.as_slice(), &[20, 30, 40]);
    /// ```
    pub fn split_off(&mut self, at: usize) -> Result<Buffer<'a>, OutOfBounds> {
        if at > self.inner.len {
            return Err(OutOfBounds);
        }
        let mut tail = self.clone();
        tail.inner.offset = self.inner.offset + at;
        tail.inner.len = self.inner.len - at;
        self.inner.len = at;
        Ok(tail)
    }
}

impl<'a> From<&'a [u8]> for Buffer<'a> {
    fn from(slice: &'a [u8]) -> Self {
        Self::new(slice)
    }
}

#[cfg(feature = "alloc")]
impl From<alloc::sync::Arc<[u8]>> for Buffer<'static> {
    fn from(value: alloc::sync::Arc<[u8]>) -> Self {
        Self::new(value)
    }
}

#[cfg(feature = "alloc")]
impl From<alloc::rc::Rc<[u8]>> for Buffer<'static> {
    fn from(value: alloc::rc::Rc<[u8]>) -> Self {
        Self::new(value)
    }
}

impl Deref for Buffer<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for Buffer<'_> {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl BufferView for Buffer<'_> {
    fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.truncate_front(count)
    }

    fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.truncate_back(count)
    }

    fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_to(len)
    }
}

impl fmt::Debug for Buffer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("offset", &self.offset())
            .field("len", &self.len())
            .field("view", &self.as_slice())
            .finish()
    }
}

/// An exclusively owned, mutable byte buffer view.
///
/// # Examples
///
/// ```
/// use sapphire_buffer::BufferMut;
///
/// let mut data = [0u8; 4];
/// let mut buf = BufferMut::new(&mut data[..]);
/// buf.copy_from_slice(&[1, 2, 3, 4]);
/// buf.truncate_front(1).unwrap();
/// assert_eq!(buf.as_slice(), &[2, 3, 4]);
/// ```
pub struct BufferMut<'a> {
    inner: Sliced<BufferMutData<'a>>,
}

impl<'a> BufferMut<'a> {
    /// Creates a `BufferMut` backed by `backing`.
    ///
    /// `backing` must fit in two `usize` words with alignment at most `align_of::<usize>()`
    /// (enforced at compile time).
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut storage = [0u8; 3];
    /// let mut buf = BufferMut::new(&mut storage[..]);
    /// buf[1] = 42;
    /// assert_eq!(buf.as_slice(), &[0, 42, 0]);
    /// ```
    pub fn new<T: AsRef<[u8]> + AsMut<[u8]> + 'a>(backing: T) -> Self {
        Self { inner: Sliced::new(DynLike::new(backing)) }
    }

    /// Returns the starting byte offset of the active view within the backing slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut raw = [0u8; 4];
    /// let mut buf = BufferMut::new(&mut raw[..]);
    /// buf.truncate_front(3).unwrap();
    /// assert_eq!(buf.offset(), 3);
    /// ```
    pub fn offset(&self) -> usize {
        self.inner.offset()
    }

    /// Returns the number of bytes in the active view.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut raw = [0u8; 5];
    /// let buf = BufferMut::new(&mut raw[..]);
    /// assert_eq!(buf.len(), 5);
    /// ```
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the active view contains zero bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut raw = [0u8; 0];
    /// let buf = BufferMut::new(&mut raw[..]);
    /// assert!(buf.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the active view as a shared byte slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut raw = [1u8, 2, 3];
    /// let buf = BufferMut::new(&mut raw[..]);
    /// assert_eq!(buf.as_slice(), &[1, 2, 3]);
    /// ```
    pub fn as_slice(&self) -> &[u8] {
        self.inner.as_slice()
    }

    /// Returns the active view as a mutable byte slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferMut;
    ///
    /// let mut raw = [0u8; 3];
    /// let mut buf = BufferMut::new(&mut raw[..]);
    /// buf.as_mut_slice().copy_from_slice(&[9, 8, 7]);
    /// assert_eq!(buf.as_slice(), &[9, 8, 7]);
    /// ```
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }

    /// Advances the start of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{BufferMut, OutOfBounds};
    ///
    /// let mut raw = [1u8, 2, 3];
    /// let mut buf = BufferMut::new(&mut raw[..]);
    /// buf.truncate_front(2).unwrap();
    /// assert_eq!(buf.as_slice(), &[3]);
    /// assert_eq!(buf.truncate_front(2), Err(OutOfBounds));
    /// ```
    pub fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_front(count)
    }

    /// Shrinks the end of the active view by `count` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `count` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{BufferMut, OutOfBounds};
    ///
    /// let mut raw = [1u8, 2, 3];
    /// let mut buf = BufferMut::new(&mut raw[..]);
    /// buf.truncate_back(1).unwrap();
    /// assert_eq!(buf.as_slice(), &[1, 2]);
    /// assert_eq!(buf.truncate_back(3), Err(OutOfBounds));
    /// ```
    pub fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_back(count)
    }

    /// Shrinks the end of the active view to `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`OutOfBounds`] if `len` exceeds [`len`](Self::len), leaving `self` unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{BufferMut, OutOfBounds};
    ///
    /// let mut raw = [1u8, 2, 3, 4];
    /// let mut buf = BufferMut::new(&mut raw[..]);
    /// buf.truncate_to(2)?;
    /// assert_eq!(buf.as_slice(), &[1, 2]);
    /// assert_eq!(buf.truncate_to(3), Err(OutOfBounds));
    /// # Ok::<(), OutOfBounds>(())
    /// ```
    pub fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_to(len)
    }
}

impl<'a> From<&'a mut [u8]> for BufferMut<'a> {
    fn from(slice: &'a mut [u8]) -> Self {
        Self::new(slice)
    }
}

#[cfg(feature = "alloc")]
impl From<alloc::boxed::Box<[u8]>> for BufferMut<'static> {
    fn from(value: alloc::boxed::Box<[u8]>) -> Self {
        Self::new(value)
    }
}

#[cfg(feature = "alloc")]
impl From<alloc::vec::Vec<u8>> for BufferMut<'static> {
    fn from(mut value: alloc::vec::Vec<u8>) -> Self {
        let len = value.len();
        // Fill spare capacity so `into_boxed_slice` transfers the existing allocation without
        // reallocating or copying payload bytes, then shrink the active view back to `len`.
        value.resize(value.capacity(), 0);
        let mut buf = Self::new(value.into_boxed_slice());
        buf.truncate_to(len).expect("original len fits within boxed slice length");
        buf
    }
}

impl Deref for BufferMut<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for BufferMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for BufferMut<'_> {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsMut<[u8]> for BufferMut<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl BufferView for BufferMut<'_> {
    fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.truncate_front(count)
    }

    fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
        self.truncate_back(count)
    }

    fn truncate_to(&mut self, len: usize) -> Result<(), OutOfBounds> {
        self.inner.truncate_to(len)
    }
}

impl fmt::Debug for BufferMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferMut")
            .field("offset", &self.offset())
            .field("len", &self.len())
            .field("view", &self.as_slice())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use core::marker::PhantomData;

    /// Verifies that `Buffer` and `BufferMut` are each exactly five `usize` words wide.
    #[test]
    fn buffer_layout_size() {
        assert_eq!(size_of::<Buffer<'_>>(), 5 * size_of::<usize>());
        assert_eq!(size_of::<BufferMut<'_>>(), 5 * size_of::<usize>());
    }

    /// Verifies that neither `Buffer` nor `BufferMut` implements `Send` or `Sync`.
    #[test]
    fn buffer_is_not_send_or_sync() {
        trait NotSend {
            const IS_NOT_SEND: bool = true;
        }
        impl<T> NotSend for T {}
        struct SendProbe<T>(PhantomData<T>);
        impl<T: Send> SendProbe<T> {
            const IS_NOT_SEND: bool = false;
        }

        trait NotSync {
            const IS_NOT_SYNC: bool = true;
        }
        impl<T> NotSync for T {}
        struct SyncProbe<T>(PhantomData<T>);
        impl<T: Sync> SyncProbe<T> {
            const IS_NOT_SYNC: bool = false;
        }

        assert!(!<SendProbe<usize>>::IS_NOT_SEND);
        assert!(!<SyncProbe<usize>>::IS_NOT_SYNC);
        assert!(<SendProbe<Buffer<'static>>>::IS_NOT_SEND);
        assert!(<SyncProbe<Buffer<'static>>>::IS_NOT_SYNC);
        assert!(<SendProbe<BufferMut<'static>>>::IS_NOT_SEND);
        assert!(<SyncProbe<BufferMut<'static>>>::IS_NOT_SYNC);
    }

    /// Verifies `Buffer` truncation, splitting, offset tracking, and clone independence.
    #[test]
    fn shared_buffer_split_and_truncate() {
        let data = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let mut buf = Buffer::new(&data[..]);
        assert_eq!(buf.offset(), 0);
        assert_eq!(buf.len(), 8);
        assert!(!buf.is_empty());

        buf.truncate_front(1).unwrap();
        buf.truncate_back(1).unwrap();
        assert_eq!(buf.offset(), 1);
        assert_eq!(buf.len(), 6);
        assert_eq!(&*buf, &[1, 2, 3, 4, 5, 6]);

        let cloned = buf.clone();
        let head = buf.split_to(2).unwrap();
        assert_eq!(head.offset(), 1);
        assert_eq!(&*head, &[1, 2]);
        assert_eq!(buf.offset(), 3);
        assert_eq!(&*buf, &[3, 4, 5, 6]);

        let tail = buf.split_off(2).unwrap();
        assert_eq!(buf.offset(), 3);
        assert_eq!(&*buf, &[3, 4]);
        assert_eq!(tail.offset(), 5);
        assert_eq!(&*tail, &[5, 6]);

        // Splitting `buf` does not alter previously cloned handles.
        assert_eq!(cloned.offset(), 1);
        assert_eq!(&*cloned, &[1, 2, 3, 4, 5, 6]);

        // Out-of-bounds splits leave `buf` unchanged.
        assert_eq!(buf.split_to(3).err(), Some(OutOfBounds));
        assert_eq!(buf.split_off(3).err(), Some(OutOfBounds));
        assert_eq!(buf.truncate_front(3), Err(OutOfBounds));
        assert_eq!(buf.truncate_back(3), Err(OutOfBounds));
        assert_eq!(&*buf, &[3, 4]);
    }

    /// Verifies `Buffer` zero-length and full-length boundary splits.
    #[test]
    fn shared_buffer_split_boundaries() {
        let data = [10u8, 20, 30];
        let mut buf = Buffer::new(&data[..]);

        let empty_head = buf.split_to(0).unwrap();
        assert!(empty_head.is_empty());
        assert_eq!(empty_head.offset(), 0);
        assert_eq!(&*buf, &[10, 20, 30]);

        let empty_tail = buf.split_off(3).unwrap();
        assert!(empty_tail.is_empty());
        assert_eq!(empty_tail.offset(), 3);
        assert_eq!(&*buf, &[10, 20, 30]);

        let all = buf.split_to(3).unwrap();
        assert_eq!(&*all, &[10, 20, 30]);
        assert!(buf.is_empty());
        assert_eq!(buf.offset(), 3);
    }

    /// Verifies that `Buffer` and `BufferMut` run drop hooks for inline backing values and support
    /// zero-sized backing types.
    #[test]
    fn inline_drop_and_zst_backing() {
        struct DropCounter<'a>(&'a Cell<usize>);
        impl Share for DropCounter<'_> {
            fn share(&self) -> Self {
                Self(self.0)
            }
        }
        impl AsRef<[u8]> for DropCounter<'_> {
            fn as_ref(&self) -> &[u8] {
                b"abc"
            }
        }
        impl Drop for DropCounter<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        struct MutDropCounter<'a>(&'a Cell<usize>, [u8; 2]);
        impl AsRef<[u8]> for MutDropCounter<'_> {
            fn as_ref(&self) -> &[u8] {
                &self.1
            }
        }
        impl AsMut<[u8]> for MutDropCounter<'_> {
            fn as_mut(&mut self) -> &mut [u8] {
                &mut self.1
            }
        }
        impl Drop for MutDropCounter<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Cell::new(0);
        {
            let b1 = Buffer::new(DropCounter(&drops));
            let b2 = b1.clone();
            assert_eq!(b1.as_slice(), b"abc");
            assert_eq!(b2.as_slice(), b"abc");
        }
        assert_eq!(drops.get(), 2);

        let mut_drops = Cell::new(0);
        {
            let mut bm = BufferMut::new(MutDropCounter(&mut_drops, [1, 2]));
            bm[0] = 9;
            assert_eq!(bm.as_slice(), &[9, 2]);
        }
        assert_eq!(mut_drops.get(), 1);

        struct EmptyZst;
        impl Share for EmptyZst {
            fn share(&self) -> Self {
                Self
            }
        }
        impl AsRef<[u8]> for EmptyZst {
            fn as_ref(&self) -> &[u8] {
                &[]
            }
        }
        impl AsMut<[u8]> for EmptyZst {
            fn as_mut(&mut self) -> &mut [u8] {
                &mut []
            }
        }

        let shared_zst = Buffer::new(EmptyZst);
        assert!(shared_zst.is_empty());
        let mut mut_zst = BufferMut::new(EmptyZst);
        assert!(mut_zst.is_empty());
        assert!(mut_zst.as_mut_slice().is_empty());
    }

    /// Verifies that `Buffer` and `BufferMut` both satisfy `BufferView`.
    #[test]
    fn buffer_view_polymorphism() {
        fn trim_both(view: &mut impl BufferView) -> Result<(), OutOfBounds> {
            view.truncate_front(1)?;
            view.truncate_back(1)?;
            Ok(())
        }

        let shared_src = [1u8, 2, 3, 4];
        let mut shared = Buffer::new(&shared_src[..]);
        trim_both(&mut shared).unwrap();
        assert_eq!(shared.as_ref(), &[2, 3]);

        let mut mut_src = [5u8, 6, 7, 8];
        let mut mutable = BufferMut::new(&mut mut_src[..]);
        trim_both(&mut mutable).unwrap();
        assert_eq!(mutable.as_ref(), &[6, 7]);
    }

    /// Verifies `truncate_to` on `Buffer`, `BufferMut`, and the default `BufferView`
    /// implementation across shrinking, no-op, empty, front-truncated, and out-of-bounds cases.
    #[test]
    fn truncate_to_bounds_and_default_impl() {
        struct SliceView<'a>(&'a [u8]);

        impl AsRef<[u8]> for SliceView<'_> {
            fn as_ref(&self) -> &[u8] {
                self.0
            }
        }

        impl BufferView for SliceView<'_> {
            fn truncate_front(&mut self, count: usize) -> Result<(), OutOfBounds> {
                if count > self.0.len() {
                    return Err(OutOfBounds);
                }
                self.0 = &self.0[count..];
                Ok(())
            }

            fn truncate_back(&mut self, count: usize) -> Result<(), OutOfBounds> {
                let new_len = self.0.len().checked_sub(count).ok_or(OutOfBounds)?;
                self.0 = &self.0[..new_len];
                Ok(())
            }
        }

        fn check_view(view: &mut impl BufferView) {
            // Advance front so `truncate_to` operates relative to the active view.
            view.truncate_front(2).unwrap();
            assert_eq!(view.as_ref(), &[2, 3, 4, 5, 6, 7]);

            // Out-of-bounds leaves the active view unchanged, even when within the backing slice.
            assert_eq!(view.truncate_to(7), Err(OutOfBounds));
            assert_eq!(view.as_ref(), &[2, 3, 4, 5, 6, 7]);

            // Truncating to the current length is a no-op.
            view.truncate_to(6).unwrap();
            assert_eq!(view.as_ref(), &[2, 3, 4, 5, 6, 7]);

            // Shrinking trims only the trailing bytes of the active view.
            view.truncate_to(3).unwrap();
            assert_eq!(view.as_ref(), &[2, 3, 4]);
            assert_eq!(view.truncate_to(4), Err(OutOfBounds));
            assert_eq!(view.as_ref(), &[2, 3, 4]);

            // Truncating to zero empties the view and rejects any non-zero target.
            view.truncate_to(0).unwrap();
            assert!(view.as_ref().is_empty());
            assert_eq!(view.truncate_to(1), Err(OutOfBounds));
            view.truncate_to(0).unwrap();
        }

        let shared_src = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let mut shared = Buffer::new(&shared_src[..]);
        check_view(&mut shared);
        assert_eq!(shared.offset(), 2);
        assert!(shared.is_empty());

        let mut mut_src = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let mut mutable = BufferMut::new(&mut mut_src[..]);
        check_view(&mut mutable);
        assert_eq!(mutable.offset(), 2);
        assert!(mutable.is_empty());

        let custom_src = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let mut custom = SliceView(&custom_src[..]);
        check_view(&mut custom);

        // Also verify inherent `Buffer::truncate_to` and `BufferMut::truncate_to` directly.
        let mut shared_inherent = Buffer::new(&shared_src[..]);
        shared_inherent.truncate_front(1).unwrap();
        shared_inherent.truncate_to(4).unwrap();
        assert_eq!(shared_inherent.offset(), 1);
        assert_eq!(shared_inherent.as_slice(), &[1, 2, 3, 4]);
        assert_eq!(shared_inherent.truncate_to(5), Err(OutOfBounds));

        let mut mut_inherent_src = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let mut mut_inherent = BufferMut::new(&mut mut_inherent_src[..]);
        mut_inherent.truncate_front(1).unwrap();
        mut_inherent.truncate_to(4).unwrap();
        assert_eq!(mut_inherent.offset(), 1);
        assert_eq!(mut_inherent.as_slice(), &[1, 2, 3, 4]);
        assert_eq!(mut_inherent.truncate_to(5), Err(OutOfBounds));
    }

    /// Verifies backing types with inline `Cell` interior mutability across `Buffer::as_slice`,
    /// `Buffer::clone`, and `BufferMut::as_slice`.
    #[test]
    fn inline_interior_mutability_backing() {
        const PATTERNS: [[u8; 2]; 8] =
            [[0, 0], [1, 1], [2, 2], [3, 3], [4, 4], [5, 5], [6, 6], [7, 7]];

        struct SharedCellBacking {
            reads: Cell<u8>,
            clones: Cell<u8>,
        }

        impl Share for SharedCellBacking {
            fn share(&self) -> Self {
                let next_clones = self.clones.get() + 1;
                self.clones.set(next_clones);
                Self { reads: Cell::new(0), clones: Cell::new(next_clones) }
            }
        }

        impl AsRef<[u8]> for SharedCellBacking {
            fn as_ref(&self) -> &[u8] {
                let next_reads = self.reads.get() + 1;
                self.reads.set(next_reads);
                &PATTERNS[usize::from(next_reads + self.clones.get())]
            }
        }

        struct MutCellBacking<'a> {
            reads: Cell<u8>,
            data: [u8; 3],
            observed_reads: &'a Cell<u8>,
        }

        impl AsRef<[u8]> for MutCellBacking<'_> {
            fn as_ref(&self) -> &[u8] {
                self.reads.set(self.reads.get() + 1);
                &self.data
            }
        }

        impl AsMut<[u8]> for MutCellBacking<'_> {
            fn as_mut(&mut self) -> &mut [u8] {
                &mut self.data
            }
        }

        impl Drop for MutCellBacking<'_> {
            fn drop(&mut self) {
                self.observed_reads.set(self.reads.get());
            }
        }

        // `Buffer::new` reads once (`reads = 1`).
        let shared = Buffer::new(SharedCellBacking { reads: Cell::new(0), clones: Cell::new(0) });
        // `as_slice` mutates inline `reads` -> 2, `clones` = 0 => index 2.
        assert_eq!(shared.as_slice(), &[2, 2]);
        // `clone` mutates inline `clones` -> 1 on `shared`, and copies `clones = 1` with `reads = 0`.
        let cloned = shared.clone();
        // `shared.as_slice` mutates `reads` -> 3, `clones` = 1 => index 4.
        assert_eq!(shared.as_slice(), &[4, 4]);
        // `cloned.as_slice` mutates `reads` -> 1, `clones` = 1 => index 2.
        assert_eq!(cloned.as_slice(), &[2, 2]);

        let observed_reads = Cell::new(0);
        {
            // `BufferMut::new` reads once (`reads = 1`), then two `as_slice` calls bring it to 3.
            let mut mutable = BufferMut::new(MutCellBacking {
                reads: Cell::new(0),
                data: [9, 8, 7],
                observed_reads: &observed_reads,
            });
            assert_eq!(mutable.as_slice(), &[9, 8, 7]);
            mutable[1] = 42;
            assert_eq!(mutable.as_slice(), &[9, 42, 7]);
        }
        assert_eq!(observed_reads.get(), 3);
    }

    /// Verifies that `BufferMut<'static>` coerces covariantly to a shorter lifetime `BufferMut<'a>`.
    #[test]
    fn buffer_mut_lifetime_covariance() {
        fn shorten<'a>(buf: BufferMut<'static>) -> BufferMut<'a> {
            buf
        }

        let static_buf: BufferMut<'static> = BufferMut::new([1u8, 2, 3, 4]);
        let mut local = [5u8, 6];
        let borrowed: BufferMut<'_> = BufferMut::new(&mut local[..]);
        let mut pair = [shorten(static_buf), borrowed];
        pair[0][0] = 9;
        assert_eq!(pair[0].as_slice(), &[9, 2, 3, 4]);
        assert_eq!(pair[1].as_slice(), &[5, 6]);
    }

    /// Verifies `From` conversions and `Share` for borrowed slices and `Buffer` itself.
    #[test]
    fn from_slices_and_share() {
        let src = [10u8, 20, 30, 40];
        let shared = Buffer::from(&src[..]);
        let shared_copy = shared.share();
        assert_eq!(shared.as_ptr(), src.as_ptr());
        assert_eq!(shared_copy.as_ptr(), src.as_ptr());
        assert_eq!(shared_copy.as_slice(), &[10, 20, 30, 40]);

        let mut raw = [1u8, 2, 3];
        let mut mutable = BufferMut::from(&mut raw[..]);
        mutable[1] = 99;
        assert_eq!(mutable.as_slice(), &[1, 99, 3]);
    }

    /// Verifies `From` conversions and zero-copy `Share` for `Vec`, `Box`, `Arc`, and `Rc` slices.
    #[cfg(feature = "alloc")]
    #[test]
    fn from_alloc_types_and_share() {
        let vec = alloc::vec![1u8, 2, 3, 4];
        let vec_ptr = vec.as_ptr();
        let mut from_vec = BufferMut::from(vec);
        assert_eq!(from_vec.as_ptr(), vec_ptr);
        from_vec[0] = 9;
        from_vec.truncate_front(1).unwrap();
        assert_eq!(from_vec.as_slice(), &[2, 3, 4]);

        let boxed: alloc::boxed::Box<[u8]> = alloc::vec![5u8, 6, 7].into_boxed_slice();
        let boxed_ptr = boxed.as_ptr();
        let mut from_box = BufferMut::from(boxed);
        assert_eq!(from_box.as_ptr(), boxed_ptr);
        from_box.truncate_back(1).unwrap();
        assert_eq!(from_box.as_slice(), &[5, 6]);

        let arc: alloc::sync::Arc<[u8]> = alloc::sync::Arc::from(&[10u8, 20, 30][..]);
        let arc_ptr = arc.as_ptr();
        let from_arc = Buffer::from(arc);
        let arc_clone = from_arc.clone();
        assert_eq!(from_arc.as_ptr(), arc_ptr);
        assert_eq!(arc_clone.as_ptr(), arc_ptr);
        assert_eq!(arc_clone.as_slice(), &[10, 20, 30]);

        let rc: alloc::rc::Rc<[u8]> = alloc::rc::Rc::from(&[40u8, 50, 60][..]);
        let rc_ptr = rc.as_ptr();
        let from_rc = Buffer::from(rc);
        let rc_clone = from_rc.clone();
        assert_eq!(from_rc.as_ptr(), rc_ptr);
        assert_eq!(rc_clone.as_ptr(), rc_ptr);
        assert_eq!(rc_clone.as_slice(), &[40, 50, 60]);
    }

    /// Verifies `BufferMut::from(Vec<u8>)` never reallocates or copies when capacity exceeds len,
    /// when `len == capacity`, or for an empty `Vec` with non-zero capacity.
    #[cfg(feature = "alloc")]
    #[test]
    fn from_vec_preserves_allocation_without_reallocating() {
        let mut spare = alloc::vec::Vec::with_capacity(64);
        spare.extend_from_slice(&[11, 22, 33, 44, 55]);
        assert!(spare.capacity() > spare.len());
        let spare_ptr = spare.as_ptr();
        let spare_buf = BufferMut::from(spare);
        assert_eq!(spare_buf.as_ptr(), spare_ptr);
        assert_eq!(spare_buf.len(), 5);
        assert_eq!(spare_buf.as_slice(), &[11, 22, 33, 44, 55]);

        let exact = alloc::vec![1u8, 2, 3, 4];
        assert_eq!(exact.capacity(), exact.len());
        let exact_ptr = exact.as_ptr();
        let exact_buf = BufferMut::from(exact);
        assert_eq!(exact_buf.as_ptr(), exact_ptr);
        assert_eq!(exact_buf.len(), 4);
        assert_eq!(exact_buf.as_slice(), &[1, 2, 3, 4]);

        let empty_with_cap = alloc::vec::Vec::<u8>::with_capacity(32);
        assert_eq!(empty_with_cap.len(), 0);
        assert!(empty_with_cap.capacity() >= 32);
        let empty_ptr = empty_with_cap.as_ptr();
        let empty_buf = BufferMut::from(empty_with_cap);
        assert_eq!(empty_buf.as_ptr(), empty_ptr);
        assert!(empty_buf.is_empty());
        assert_eq!(empty_buf.as_slice(), &[]);
    }
}
