// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use derivative::Derivative;
use smallvec::SmallVec;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::RangeBounds;
use zerocopy::{FromBytes, IntoBytes};

/// Pointer to a buffer that may be shared between eBPF programs. It allows to
/// safely pass around pointers to the data stored in eBPF maps and access the
/// data referenced by the pointer.
#[derive(Derivative)]
#[derivative(Copy(bound = ""), Clone(bound = ""))]
pub struct EbpfPtr<'a, T> {
    ptr: *mut T,
    phantom: PhantomData<&'a T>,
}

#[allow(clippy::undocumented_unsafe_blocks, reason = "Force documented unsafe blocks in Starnix")]
unsafe impl<'a, T> Send for EbpfPtr<'a, T> {}
#[allow(clippy::undocumented_unsafe_blocks, reason = "Force documented unsafe blocks in Starnix")]
unsafe impl<'a, T> Sync for EbpfPtr<'a, T> {}

impl<'a, T> EbpfPtr<'a, T>
where
    T: Sized,
{
    /// Creates a new `EbpfPtr` from the specified pointer.
    ///
    /// # Safety
    /// Caller must ensure that the buffer referenced by `ptr` is valid normal
    /// (non-device) memory for lifetime `'a` and there are no other mutable
    /// references to the same memory.
    pub unsafe fn new(ptr: *mut T) -> Self {
        Self { ptr, phantom: PhantomData }
    }

    /// # Safety
    /// Caller must ensure that the value cannot be updated by other threads
    /// while the returned reference is live.
    pub unsafe fn deref(&self) -> &'a T {
        #[allow(clippy::undocumented_unsafe_blocks, reason = "2024 edition migration")]
        unsafe {
            &*self.ptr
        }
    }

    pub fn get_field<F, const OFFSET: usize>(&self) -> EbpfPtr<'a, F> {
        assert!(OFFSET + std::mem::size_of::<F>() <= std::mem::size_of::<T>());
        // SAFETY: offset is guaranteed to be within the bounds of the struct,
        // see the assert above.
        let field_ptr = unsafe { self.ptr.byte_offset(OFFSET as isize) } as *mut F;
        EbpfPtr::<'a, F> { ptr: field_ptr, phantom: PhantomData }
    }

    pub fn ptr(&self) -> *mut T {
        self.ptr
    }
}

impl<'a, T> From<&'a mut T> for EbpfPtr<'a, T>
where
    T: IntoBytes + FromBytes + Sized,
{
    fn from(value: &'a mut T) -> Self {
        let ptr = value.as_mut_bytes().as_mut_ptr() as *mut T;
        // SAFETY: We borrow a mutable reference to T for the lifetime 'a.
        // This guarantees that the returned pointer is valid for the lifetime
        // 'a and there are no other mutable references.
        unsafe { Self::new(ptr) }
    }
}

impl EbpfPtr<'_, u64> {
    /// Loads the value referenced by the pointer. Atomicity is guaranteed
    /// if and only if the pointer is 8-byte aligned.
    pub fn load_relaxed(&self) -> u64 {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `load_u64_unaligned_relaxed` with atomicity iff 8-byte aligned.
        unsafe { raw_memio::load_u64_unaligned_relaxed(self.ptr) }
    }

    /// Stores the `value` at the memory referenced by the pointer. Atomicity
    /// is guaranteed if and only if the pointer is 8-byte aligned.
    pub fn store_relaxed(&self, value: u64) {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `store_u64_unaligned_relaxed` with atomicity iff 8-byte aligned.
        unsafe { raw_memio::store_u64_unaligned_relaxed(self.ptr, value) }
    }
}

impl EbpfPtr<'_, u32> {
    /// Loads the value referenced by the pointer. Atomicity is guaranteed
    /// if and only if the pointer is 4-byte aligned.
    pub fn load_relaxed(&self) -> u32 {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `load_u32_unaligned_relaxed` with atomicity iff 4-byte aligned.
        unsafe { raw_memio::load_u32_unaligned_relaxed(self.ptr) }
    }

    /// Stores the `value` at the memory referenced by the pointer. Atomicity
    /// is guaranteed if and only if the pointer is 4-byte aligned.
    pub fn store_relaxed(&self, value: u32) {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `store_u32_unaligned_relaxed` with atomicity iff 4-byte aligned.
        unsafe { raw_memio::store_u32_unaligned_relaxed(self.ptr, value) }
    }
}

impl EbpfPtr<'_, i32> {
    /// Loads the value referenced by the pointer. Atomicity is guaranteed
    /// if and only if the pointer is 4-byte aligned.
    pub fn load_relaxed(&self) -> i32 {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `load_u32_unaligned_relaxed` with atomicity iff 4-byte aligned.
        unsafe { raw_memio::load_u32_unaligned_relaxed(self.ptr as *const u32) as i32 }
    }

    /// Stores the `value` at the memory referenced by the pointer. Atomicity
    /// is guaranteed if and only if the pointer is 4-byte aligned.
    pub fn store_relaxed(&self, value: i32) {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `store_u32_unaligned_relaxed` with atomicity iff 4-byte aligned.
        unsafe { raw_memio::store_u32_unaligned_relaxed(self.ptr as *mut u32, value as u32) }
    }
}

impl EbpfPtr<'_, u16> {
    /// Loads the value referenced by the pointer. Atomicity is guaranteed
    /// if and only if the pointer is 2-byte aligned.
    pub fn load_relaxed(&self) -> u16 {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `load_u16_unaligned_relaxed` with atomicity iff 2-byte aligned.
        unsafe { raw_memio::load_u16_unaligned_relaxed(self.ptr) }
    }

    /// Stores the `value` at the memory referenced by the pointer. Atomicity
    /// is guaranteed if and only if the pointer is 2-byte aligned.
    pub fn store_relaxed(&self, value: u16) {
        // SAFETY: `EbpfPtr` invariants guarantee valid normal memory for `'a`; unaligned access is
        // permitted by `store_u16_unaligned_relaxed` with atomicity iff 2-byte aligned.
        unsafe { raw_memio::store_u16_unaligned_relaxed(self.ptr, value) }
    }
}

impl EbpfPtr<'_, u8> {
    /// Loads the value referenced by the pointer.
    pub fn load_relaxed(&self) -> u8 {
        // SAFETY: `EbpfPtr` invariants guarantee `self.ptr` is valid for reads for `'a`.
        unsafe { raw_memio::load_u8_relaxed(self.ptr) }
    }

    /// Stores the `value` at the memory referenced by the pointer.
    pub fn store_relaxed(&self, value: u8) {
        // SAFETY: `EbpfPtr` invariants guarantee `self.ptr` is valid for writes for `'a`.
        unsafe { raw_memio::store_u8_relaxed(self.ptr, value) }
    }
}

/// Wraps a pointer to buffer used in eBPF runtime, such as an eBPF maps
/// entry. The referenced data may be access from multiple threads in parallel,
/// which makes it unsafe to access it using standard Rust types.
/// `EbpfBufferPtr` allows to access these buffers safely. It may be used to
/// reference either a whole VMO allocated for and eBPF map or individual
/// elements of that VMO (see `slice()`). The address and the size of the
/// buffer are always 8-byte aligned.
#[derive(Copy, Clone)]
pub struct EbpfBufferPtr<'a> {
    ptr: *mut u8,
    size: usize,
    phantom: PhantomData<&'a u8>,
}

impl<'a> EbpfBufferPtr<'a> {
    pub const ALIGNMENT: usize = size_of::<u64>();

    /// Creates a new `EbpfBufferPtr` from the specified pointer.
    ///
    /// # Safety
    /// Caller must ensure that the buffer referenced by `ptr` is valid normal
    /// (non-device) memory of `size` bytes for lifetime `'a`.
    pub unsafe fn new(ptr: *mut u8, size: usize) -> Self {
        Self { ptr, size, phantom: PhantomData }
    }

    /// Size of the buffer in bytes.
    pub fn len(&self) -> usize {
        self.size
    }

    /// Raw pointer to the start of the buffer.
    pub fn raw_ptr(&self) -> *mut u8 {
        self.ptr
    }

    // SAFETY: caller must ensure that the value at the specified offset fits
    // the buffer.
    unsafe fn get_ptr_internal<T>(&self, offset: usize) -> EbpfPtr<'a, T> {
        // SAFETY: The caller is expected to ensure that the pointer is valid
        // for the lifetime 'a.
        unsafe { EbpfPtr::new(self.ptr.byte_offset(offset as isize) as *mut T) }
    }

    /// Returns a pointer to a value of type `T` at the specified `offset`.
    pub fn get_ptr<T>(&self, offset: usize) -> Option<EbpfPtr<'a, T>> {
        if offset + std::mem::size_of::<T>() <= self.size {
            // SAFETY: Buffer bounds are verified above.
            Some(unsafe { self.get_ptr_internal(offset) })
        } else {
            None
        }
    }

    /// Returns pointer to the specified range in the buffer.
    pub fn slice(&self, range: impl RangeBounds<usize>) -> Option<Self> {
        let start = match range.start_bound() {
            std::ops::Bound::Included(&start) => start,
            std::ops::Bound::Excluded(&start) => start + 1,
            std::ops::Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            std::ops::Bound::Included(&end) => end + 1,
            std::ops::Bound::Excluded(&end) => end,
            std::ops::Bound::Unbounded => self.size,
        };

        assert!(start <= end);
        (end <= self.size).then(|| {
            // SAFETY: Returned buffer has the same lifetime as `self`, which
            // ensures that the `ptr` stays valid for the lifetime of the
            // result.
            unsafe {
                Self {
                    ptr: self.ptr.byte_offset(start as isize),
                    size: end - start,
                    phantom: PhantomData,
                }
            }
        })
    }

    /// Loads contents of the buffer into the specified slice, `dst` must be
    /// of the same size as `self`.
    pub fn load_to_slice(&self, dst: &mut [MaybeUninit<u8>]) {
        assert_eq!(dst.len(), self.size);
        // SAFETY: `self` guarantees the buffer is valid for reads of `self.size == dst.len()` bytes.
        unsafe { raw_memio::read_bytes_relaxed(self.ptr, dst) };
    }

    /// Loads all buffer contents into a `SmallVec`.
    pub fn load<const N: usize>(&self) -> SmallVec<[u8; N]> {
        if self.size <= N {
            let mut buf = MaybeUninit::<[u8; N]>::uninit();
            self.load_to_slice(&mut AsMut::<[MaybeUninit<u8>]>::as_mut(&mut buf)[..self.size]);
            // SAFETY: load() fills the buffer.
            unsafe { SmallVec::from_buf_and_len_unchecked(buf, self.size) }
        } else {
            let mut vec = Vec::<u8>::with_capacity(self.size);
            self.load_to_slice(vec.spare_capacity_mut());
            // SAFETY: load() fills the buffer.
            unsafe { vec.set_len(self.size) };
            SmallVec::from_vec(vec)
        }
    }

    /// Stores `data` in the buffer. `data` must not be larger than the buffer.
    pub fn store(&self, data: &[u8]) {
        assert!(data.len() <= self.size);
        // SAFETY: `self` guarantees the buffer is valid for writes of `data.len() <= self.size` bytes.
        unsafe { raw_memio::write_bytes_relaxed(self.ptr, data) };
    }

    /// Copies the data from another `EbpfBufferPtr`. `src` may be smaller than
    /// `self`. In this case it's copied to the beginning of `self`.
    ///
    /// If `self` and `src` overlap, the resulting contents of `self` are unspecified.
    pub fn copy(&self, src: &EbpfBufferPtr<'_>) {
        assert!(src.len() <= self.size);
        // SAFETY: `src` is valid for reads of `src.len()` bytes and `self` is valid for writes of
        // `src.len() <= self.size` bytes.
        unsafe { raw_memio::copy_bytes_relaxed(self.ptr, src.ptr, src.len()) };
    }

    /// Compares the buffer contents with the specified slice. Returns true if
    /// they are equal.
    pub fn eq_slice(&self, slice: &[u8]) -> bool {
        if self.size != slice.len() {
            return false;
        }

        // SAFETY: `self` guarantees the buffer is valid for reads of `self.size == slice.len()` bytes.
        unsafe { raw_memio::eq_slice_relaxed(self.ptr, slice) }
    }
}

impl<'a> From<&'a mut [u8]> for EbpfBufferPtr<'a> {
    fn from(value: &'a mut [u8]) -> Self {
        let ptr = value.as_mut_ptr() as *mut u8;
        // SAFETY: We borrow a mutable reference to the slice. This guarantees
        // that the returned pointer is valid for the lifetime 'a and there are
        // no other mutable references.
        unsafe { Self::new(ptr, value.len()) }
    }
}

impl<'a> From<&'a mut Vec<u8>> for EbpfBufferPtr<'a> {
    fn from(value: &'a mut Vec<u8>) -> Self {
        let ptr = value.as_mut_ptr() as *mut u8;
        // SAFETY: We borrow a mutable reference to the slice. This guarantees
        // that the returned pointer is valid for the lifetime 'a and there are
        // no other mutable references.
        unsafe { Self::new(ptr, value.len()) }
    }
}
impl<'a, const N: usize> From<&'a mut [u8; N]> for EbpfBufferPtr<'a> {
    fn from(value: &'a mut [u8; N]) -> Self {
        let ptr = value.as_mut_ptr() as *mut u8;
        // SAFETY: We borrow a mutable reference to the array. This guarantees
        // that the returned pointer is valid for the lifetime 'a and there are
        // no other mutable references.
        unsafe { Self::new(ptr, N) }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fuchsia_runtime::vmar_root_self;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    #[test]
    fn test_u64_atomicity() {
        let vmo_size = zx::system_get_page_size() as usize;
        let vmo = zx::Vmo::create(vmo_size as u64).unwrap();
        let addr = vmar_root_self()
            .map(0, &vmo, 0, vmo_size, zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE)
            .unwrap();
        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        let shared_ptr = unsafe { EbpfPtr::new(addr as *mut u64) };

        const NUM_THREADS: usize = 10;

        // Barrier used to synchronize start of the threads.
        let barrier = Barrier::new(NUM_THREADS * 2);

        let finished_writers = AtomicU32::new(0);

        thread::scope(|scope| {
            let mut threads = Vec::new();

            for _ in 0..10 {
                threads.push(scope.spawn(|| {
                    barrier.wait();
                    for _ in 0..1000 {
                        for i in 0..255 {
                            // Store a value with the same value repeated in every byte.
                            let v = i << 8 | i;
                            let v = v << 16 | v;
                            let v = v << 32 | v;
                            shared_ptr.store_relaxed(v);
                        }
                    }
                    finished_writers.fetch_add(1, Ordering::Relaxed);
                }));

                threads.push(scope.spawn(|| {
                    barrier.wait();
                    loop {
                        for _ in 0..1000 {
                            let v = shared_ptr.load_relaxed();
                            // Verify that all bytes in `v` are set to the same.
                            assert!(v >> 32 == v & 0xffff_ffff);
                            assert!((v >> 16) & 0xffff == v & 0xffff);
                            assert!((v >> 8) & 0xff == v & 0xff);
                        }
                        if finished_writers.load(Ordering::Relaxed) == NUM_THREADS as u32 {
                            break;
                        }
                    }
                }));
            }

            for t in threads.into_iter() {
                t.join().expect("failed to join a test thread");
            }
        });

        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        unsafe {
            vmar_root_self().unmap(addr, vmo_size).unwrap()
        };
    }

    #[test]
    fn test_buffer_slice() {
        const SIZE: usize = 32;

        let mut buf = [0; SIZE];
        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        let buf_ptr = unsafe { EbpfBufferPtr::new(buf.as_mut_ptr(), SIZE) };

        buf_ptr.slice(8..16).unwrap().store(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let value = buf_ptr.slice(0..24).unwrap().load::<16>();
        assert_eq!(
            &value[..],
            &[0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        assert!(buf_ptr.slice(8..40).is_none());
    }

    #[test]
    fn test_buffer_load() {
        const FULL_SIZE: usize = 40;
        let mut buf = (0..(FULL_SIZE as u8)).map(|v| v as u8).collect::<Vec<_>>();
        // SAFETY: Creating EbpfBufferPtr for the buffer allocated above.
        let buf_ptr = unsafe { EbpfBufferPtr::new(buf.as_mut_ptr(), FULL_SIZE) };

        for start in 0..FULL_SIZE {
            for end in start..=FULL_SIZE {
                let slice = buf_ptr.slice(start..end).unwrap();
                let loaded = slice.load::<16>();

                let expected = (start..end).map(|v| v as u8).collect::<Vec<_>>();
                assert_eq!(&loaded[..], &expected[..], "failed for range {}..{}", start, end);
            }
        }
    }

    #[test]
    fn test_buffer_store() {
        const FULL_SIZE: usize = 40;
        let mut buf = [0u8; FULL_SIZE];
        // SAFETY: Creating EbpfBufferPtr for the buffer allocated above.
        let buf_ptr = unsafe { EbpfBufferPtr::new(buf.as_mut_ptr(), FULL_SIZE) };

        for start in 0..FULL_SIZE {
            for end in start..=FULL_SIZE {
                let slice = buf_ptr.slice(start..end).unwrap();
                let data_to_store = (start..end).map(|v| v as u8).collect::<Vec<_>>();
                slice.store(&data_to_store);

                let loaded = slice.load::<16>();
                assert_eq!(&loaded[..], &data_to_store[..], "failed for range {}..{}", start, end);
            }
        }
    }

    #[test]
    fn test_buffer_copy() {
        const BASE_SIZE: usize = 48;
        let mut src_buf = (0..(BASE_SIZE as u8)).map(|v| v as u8).collect::<Vec<_>>();
        let mut dst_buf = [0u8; BASE_SIZE];

        // SAFETY: Creating EbpfBufferPtr for the buffer allocated above.
        let src_base = unsafe { EbpfBufferPtr::new(src_buf.as_mut_ptr(), BASE_SIZE) };

        // SAFETY: Creating EbpfBufferPtr for the buffer allocated above.
        let dst_base = unsafe { EbpfBufferPtr::new(dst_buf.as_mut_ptr(), BASE_SIZE) };

        for src_align in 0..8 {
            for dst_align in 0..8 {
                for len in 0..=32 {
                    dst_buf.fill(0);

                    let src_slice = src_base.slice(src_align..(src_align + len)).unwrap();
                    let dst_slice = dst_base.slice(dst_align..(dst_align + len)).unwrap();

                    dst_slice.copy(&src_slice);

                    let loaded = dst_slice.load::<16>();
                    let expected =
                        (src_align..(src_align + len)).map(|v| v as u8).collect::<Vec<_>>();
                    assert_eq!(
                        &loaded[..],
                        &expected[..],
                        "copy failed for length {} with src align {} and dst align {}",
                        len,
                        src_align,
                        dst_align
                    );

                    for i in 0..BASE_SIZE {
                        if i < dst_align || i >= dst_align + len {
                            assert_eq!(
                                dst_buf[i], 0,
                                "out-of-bounds memory modified at index {} (dst_align={}, len={})",
                                i, dst_align, len
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_buffer_eq_slice() {
        const BASE_SIZE: usize = 48;
        let mut src_buf = (0..(BASE_SIZE as u8)).map(|v| v as u8).collect::<Vec<_>>();
        // SAFETY: Creating EbpfBufferPtr for the buffer allocated above.
        let src_base = unsafe { EbpfBufferPtr::new(src_buf.as_mut_ptr(), BASE_SIZE) };

        for src_align in 0..8 {
            for len in 0..=32 {
                let src_slice = src_base.slice(src_align..(src_align + len)).unwrap();
                let expected = (src_align..(src_align + len)).map(|v| v as u8).collect::<Vec<_>>();

                assert!(src_slice.eq_slice(&expected));

                // Test inequality by modifying one byte.
                if len > 0 {
                    let mut modified = expected.clone();
                    modified[0] ^= 0xff;
                    assert!(!src_slice.eq_slice(&modified));

                    let mut modified_end = expected.clone();
                    let last = len - 1;
                    modified_end[last] ^= 0xff;
                    assert!(!src_slice.eq_slice(&modified_end));
                }

                // Test inequality with different length.
                let mut longer = expected.clone();
                longer.push(0);
                assert!(!src_slice.eq_slice(&longer));

                if len > 0 {
                    let shorter = &expected[..len - 1];
                    assert!(!src_slice.eq_slice(shorter));
                }
            }
        }
    }
}
