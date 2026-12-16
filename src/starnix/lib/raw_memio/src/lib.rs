// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Raw-pointer inline-assembly memory I/O primitives for shared mappings.
//!
//! Rust's memory model treats concurrent non-atomic accesses from another address space (such as
//! untrusted userspace or an external program) to `&T` or `&Atomic*` references as undefined
//! behavior, and the compiler could optimize away stores or hoist loads that appear unshared within
//! the Rust abstract machine. These primitives operate solely on raw pointers via inline assembly
//! without creating Rust references into the shared memory.

use std::mem::MaybeUninit;
use zerocopy::{FromBytes, Immutable, IntoBytes};

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "aarch64")]
use arm64 as arch;

#[cfg(target_arch = "riscv64")]
mod riscv64;
#[cfg(target_arch = "riscv64")]
use riscv64 as arch;

#[cfg(target_arch = "x86_64")]
mod x64;
#[cfg(target_arch = "x86_64")]
use x64 as arch;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
compile_error!("Unsupported target architecture for raw_memio");

/// Loads a `u8` from `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for reads.
#[inline]
pub unsafe fn load_u8_relaxed(addr: *const u8) -> u8 {
    // SAFETY: Caller guarantees `addr` is valid for reads.
    unsafe { arch::load_u8_relaxed(addr) }
}

/// Stores `value` to `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for writes.
#[inline]
pub unsafe fn store_u8_relaxed(addr: *mut u8, value: u8) {
    // SAFETY: Caller guarantees `addr` is valid for writes.
    unsafe { arch::store_u8_relaxed(addr, value) }
}

/// Loads a 2-byte-aligned `u16` from `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for reads and 2-byte aligned.
#[inline]
pub unsafe fn load_u16_relaxed(addr: *const u16) -> u16 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u16>()));
    // SAFETY: Caller guarantees `addr` is valid for reads and 2-byte aligned.
    unsafe { arch::load_u16_unaligned_relaxed(addr) }
}

/// Loads a `u16` from `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 2-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for reads of 2 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn load_u16_unaligned_relaxed(addr: *const u16) -> u16 {
    // SAFETY: Caller guarantees `addr` is valid for reads of 2 bytes in normal memory.
    unsafe { arch::load_u16_unaligned_relaxed(addr) }
}

/// Stores `value` to a 2-byte-aligned `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for writes and 2-byte aligned.
#[inline]
pub unsafe fn store_u16_relaxed(addr: *mut u16, value: u16) {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u16>()));
    // SAFETY: Caller guarantees `addr` is valid for writes and 2-byte aligned.
    unsafe { arch::store_u16_unaligned_relaxed(addr, value) }
}

/// Stores `value` to `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 2-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for writes of 2 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn store_u16_unaligned_relaxed(addr: *mut u16, value: u16) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 2 bytes in normal memory.
    unsafe { arch::store_u16_unaligned_relaxed(addr, value) }
}

/// Loads a 4-byte-aligned `u32` from `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for reads and 4-byte aligned.
#[inline]
pub unsafe fn load_u32_relaxed(addr: *const u32) -> u32 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees `addr` is valid for reads and 4-byte aligned.
    unsafe { arch::load_u32_unaligned_relaxed(addr) }
}

/// Loads a `u32` from `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 4-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for reads of 4 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn load_u32_unaligned_relaxed(addr: *const u32) -> u32 {
    // SAFETY: Caller guarantees `addr` is valid for reads of 4 bytes in normal memory.
    unsafe { arch::load_u32_unaligned_relaxed(addr) }
}

/// Stores `value` to a 4-byte-aligned `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for writes and 4-byte aligned.
#[inline]
pub unsafe fn store_u32_relaxed(addr: *mut u32, value: u32) {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees `addr` is valid for writes and 4-byte aligned.
    unsafe { arch::store_u32_unaligned_relaxed(addr, value) }
}

/// Stores `value` to `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 4-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for writes of 4 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn store_u32_unaligned_relaxed(addr: *mut u32, value: u32) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 4 bytes in normal memory.
    unsafe { arch::store_u32_unaligned_relaxed(addr, value) }
}

/// Loads an 8-byte-aligned `u64` from `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for reads and 8-byte aligned.
#[inline]
pub unsafe fn load_u64_relaxed(addr: *const u64) -> u64 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees `addr` is valid for reads and 8-byte aligned.
    unsafe { arch::load_u64_unaligned_relaxed(addr) }
}

/// Loads a `u64` from `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 8-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for reads of 8 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn load_u64_unaligned_relaxed(addr: *const u64) -> u64 {
    // SAFETY: Caller guarantees `addr` is valid for reads of 8 bytes in normal memory.
    unsafe { arch::load_u64_unaligned_relaxed(addr) }
}

/// Stores `value` to an 8-byte-aligned `addr` with relaxed ordering.
///
/// # Safety
///
/// `addr` must be valid for writes and 8-byte aligned.
#[inline]
pub unsafe fn store_u64_relaxed(addr: *mut u64, value: u64) {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees `addr` is valid for writes and 8-byte aligned.
    unsafe { arch::store_u64_unaligned_relaxed(addr, value) }
}

/// Stores `value` to `addr` with relaxed ordering, allowing unaligned addresses.
///
/// Single-copy atomicity is guaranteed if and only if `addr` is 8-byte aligned.
///
/// # Safety
///
/// `addr` must be valid for writes of 8 bytes in normal (non-device) memory.
#[inline]
pub unsafe fn store_u64_unaligned_relaxed(addr: *mut u64, value: u64) {
    // SAFETY: Caller guarantees `addr` is valid for writes of 8 bytes in normal memory.
    unsafe { arch::store_u64_unaligned_relaxed(addr, value) }
}

/// Loads a `u32` from `addr` with acquire ordering.
///
/// # Safety
///
/// `addr` must be valid for reads and 4-byte aligned.
#[inline]
pub unsafe fn load_u32_acquire(addr: *const u32) -> u32 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees `addr` is valid for reads and 4-byte aligned.
    unsafe { arch::load_u32_acquire(addr) }
}

/// Stores `value` to `addr` with release ordering.
///
/// # Safety
///
/// `addr` must be valid for writes and 4-byte aligned.
#[inline]
pub unsafe fn store_u32_release(addr: *mut u32, value: u32) {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees `addr` is valid for writes and 4-byte aligned.
    unsafe { arch::store_u32_release(addr, value) }
}

/// Loads a `u64` from `addr` with acquire ordering.
///
/// # Safety
///
/// `addr` must be valid for reads and 8-byte aligned.
#[inline]
pub unsafe fn load_u64_acquire(addr: *const u64) -> u64 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees `addr` is valid for reads and 8-byte aligned.
    unsafe { arch::load_u64_acquire(addr) }
}

/// Stores `value` to `addr` with release ordering.
///
/// # Safety
///
/// `addr` must be valid for writes and 8-byte aligned.
#[inline]
pub unsafe fn store_u64_release(addr: *mut u64, value: u64) {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u64>()));
    // SAFETY: Caller guarantees `addr` is valid for writes and 8-byte aligned.
    unsafe { arch::store_u64_release(addr, value) }
}

/// Atomically adds `value` to the `u32` at `addr` with acquire-release ordering and returns the
/// previous value.
///
/// # Safety
///
/// `addr` must be valid for reads and writes, 4-byte aligned, and in normal (non-device) memory.
#[inline]
pub unsafe fn fetch_add_u32_acq_rel(addr: *mut u32, value: u32) -> u32 {
    debug_assert!((addr as usize).is_multiple_of(std::mem::align_of::<u32>()));
    // SAFETY: Caller guarantees `addr` is valid for reads/writes, 4-byte aligned, and in normal
    // memory.
    unsafe { arch::fetch_add_u32_acq_rel(addr, value) }
}

trait SharedWord: Copy + Eq {
    /// # Safety
    ///
    /// `addr` must be valid for reads and naturally aligned for `Self`.
    unsafe fn load_relaxed(addr: *const Self) -> Self;

    /// # Safety
    ///
    /// `addr` must be valid for writes and naturally aligned for `Self`.
    unsafe fn store_relaxed(addr: *mut Self, value: Self);
}

impl SharedWord for u8 {
    #[inline]
    unsafe fn load_relaxed(addr: *const Self) -> Self {
        // SAFETY: Caller guarantees `addr` is valid for reads.
        unsafe { load_u8_relaxed(addr) }
    }

    #[inline]
    unsafe fn store_relaxed(addr: *mut Self, value: Self) {
        // SAFETY: Caller guarantees `addr` is valid for writes.
        unsafe { store_u8_relaxed(addr, value) }
    }
}

impl SharedWord for u16 {
    #[inline]
    unsafe fn load_relaxed(addr: *const Self) -> Self {
        // SAFETY: Caller guarantees `addr` is valid for reads and 2-byte aligned.
        unsafe { load_u16_relaxed(addr) }
    }

    #[inline]
    unsafe fn store_relaxed(addr: *mut Self, value: Self) {
        // SAFETY: Caller guarantees `addr` is valid for writes and 2-byte aligned.
        unsafe { store_u16_relaxed(addr, value) }
    }
}

impl SharedWord for u32 {
    #[inline]
    unsafe fn load_relaxed(addr: *const Self) -> Self {
        // SAFETY: Caller guarantees `addr` is valid for reads and 4-byte aligned.
        unsafe { load_u32_relaxed(addr) }
    }

    #[inline]
    unsafe fn store_relaxed(addr: *mut Self, value: Self) {
        // SAFETY: Caller guarantees `addr` is valid for writes and 4-byte aligned.
        unsafe { store_u32_relaxed(addr, value) }
    }
}

impl SharedWord for u64 {
    #[inline]
    unsafe fn load_relaxed(addr: *const Self) -> Self {
        // SAFETY: Caller guarantees `addr` is valid for reads and 8-byte aligned.
        unsafe { load_u64_relaxed(addr) }
    }

    #[inline]
    unsafe fn store_relaxed(addr: *mut Self, value: Self) {
        // SAFETY: Caller guarantees `addr` is valid for writes and 8-byte aligned.
        unsafe { store_u64_relaxed(addr, value) }
    }
}

/// Walks `[ptr .. ptr + len)` in naturally aligned chunks up to `u64`.
///
/// Aligns `ptr` via optional `u8`, `u16`, and `u32` prefix steps, processes the aligned body as
/// `u64` chunks, and finishes any trailing bytes with `u32`, `u16`, and `u8` steps.
macro_rules! for_each_aligned_chunk {
    ($shared_ptr:expr, $len:expr, |$chunk_ptr:ident, $offset:ident, $ty:ident| $body:block) => {{
        let mut cur_ptr = $shared_ptr;
        let mut $offset = 0usize;
        let mut remaining = $len;

        if remaining >= 1 && (cur_ptr as usize) & 1 != 0 {
            type $ty = u8;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(1) };
            $offset += 1;
            remaining -= 1;
        }
        if remaining >= 2 && (cur_ptr as usize) & 2 != 0 {
            type $ty = u16;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(2) };
            $offset += 2;
            remaining -= 2;
        }
        if remaining >= 4 && (cur_ptr as usize) & 4 != 0 {
            type $ty = u32;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(4) };
            $offset += 4;
            remaining -= 4;
        }
        while remaining >= 8 {
            type $ty = u64;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(8) };
            $offset += 8;
            remaining -= 8;
        }
        if remaining >= 4 {
            type $ty = u32;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(4) };
            $offset += 4;
            remaining -= 4;
        }
        if remaining >= 2 {
            type $ty = u16;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            // SAFETY: Advancing within `0 .. $len` of the caller-validated shared region.
            cur_ptr = unsafe { cur_ptr.add(2) };
            $offset += 2;
            remaining -= 2;
        }
        if remaining >= 1 {
            type $ty = u8;
            let $chunk_ptr = cur_ptr.cast::<$ty>();
            $body
            remaining -= 1;
        }
        debug_assert_eq!(remaining, 0);
    }};
}

/// Reads `dst.len()` bytes from `src` into `dst` using naturally aligned relaxed inline-assembly
/// loads.
///
/// # Safety
///
/// `src` must be valid for reads of `dst.len()` bytes.
pub unsafe fn read_bytes_relaxed(src: *const u8, dst: &mut [MaybeUninit<u8>]) {
    for_each_aligned_chunk!(src, dst.len(), |chunk_ptr, chunk_offset, Chunk| {
        // SAFETY: `for_each_aligned_chunk` ensures `chunk_ptr` is within `src..src+dst.len()` and
        // naturally aligned for `Chunk`, and `dst[chunk_offset..]` has at least `size_of::<Chunk>()`
        // bytes remaining.
        unsafe {
            let value = <Chunk as SharedWord>::load_relaxed(chunk_ptr);
            dst.as_mut_ptr().add(chunk_offset).cast::<Chunk>().write_unaligned(value);
        }
    });
}

/// Writes `src` to `dst` using naturally aligned relaxed inline-assembly stores.
///
/// # Safety
///
/// `dst` must be valid for writes of `src.len()` bytes.
pub unsafe fn write_bytes_relaxed(dst: *mut u8, src: &[u8]) {
    for_each_aligned_chunk!(dst, src.len(), |chunk_ptr, chunk_offset, Chunk| {
        // SAFETY: `for_each_aligned_chunk` ensures `chunk_ptr` is within `dst..dst+src.len()` and
        // naturally aligned for `Chunk`, and `src[chunk_offset..]` has at least `size_of::<Chunk>()`
        // bytes remaining.
        unsafe {
            let value = src.as_ptr().add(chunk_offset).cast::<Chunk>().read_unaligned();
            <Chunk as SharedWord>::store_relaxed(chunk_ptr, value);
        }
    });
}

/// Reads a `T` from `src` using naturally aligned relaxed inline-assembly loads.
///
/// # Safety
///
/// `src` must be valid for reads of `size_of::<T>()` bytes.
#[inline]
pub unsafe fn read_object_relaxed<T: FromBytes>(src: *const u8) -> T {
    let mut out = MaybeUninit::<T>::uninit();
    // SAFETY: `out` has `size_of::<T>()` writable bytes.
    let dst = unsafe {
        std::slice::from_raw_parts_mut(
            out.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            std::mem::size_of::<T>(),
        )
    };
    // SAFETY: Caller guarantees `src` is valid for reads of `size_of::<T>()` bytes.
    unsafe { read_bytes_relaxed(src, dst) };
    // SAFETY: `read_bytes_relaxed` initialized every byte of `out`, and `T: FromBytes`.
    unsafe { out.assume_init() }
}

/// Writes `value` to `dst` using naturally aligned relaxed inline-assembly stores.
///
/// # Safety
///
/// `dst` must be valid for writes of `size_of::<T>()` bytes.
#[inline]
pub unsafe fn write_object_relaxed<T: IntoBytes + Immutable>(dst: *mut u8, value: &T) {
    // SAFETY: Caller guarantees `dst` is valid for writes of `size_of::<T>()` bytes.
    unsafe { write_bytes_relaxed(dst, value.as_bytes()) };
}

/// Copies `len` bytes from `src` to `dst` using naturally aligned relaxed inline-assembly accesses.
///
/// If `src .. src + len` overlaps `dst .. dst + len`, the resulting contents of `dst` are
/// unspecified.
///
/// # Safety
///
/// `src` must be valid for reads of `len` bytes and `dst` must be valid for writes of `len` bytes.
pub unsafe fn copy_bytes_relaxed(dst: *mut u8, src: *const u8, len: usize) {
    if (src as usize) & 7 == (dst as usize) & 7 {
        for_each_aligned_chunk!(src, len, |src_chunk, chunk_offset, Chunk| {
            // SAFETY: `for_each_aligned_chunk` ensures `src_chunk` is within `src..src+len` and
            // naturally aligned for `Chunk`. Because `src` and `dst` have identical alignment
            // mod 8, `dst.add(chunk_offset)` is within `dst..dst+len` and equally aligned.
            unsafe {
                let value = <Chunk as SharedWord>::load_relaxed(src_chunk);
                <Chunk as SharedWord>::store_relaxed(dst.add(chunk_offset).cast::<Chunk>(), value);
            }
        });
        return;
    }

    const CHUNK_SIZE: usize = 128;
    let mut buf = [MaybeUninit::<u8>::uninit(); CHUNK_SIZE];
    let mut offset = 0usize;
    while offset < len {
        let chunk_len = std::cmp::min(CHUNK_SIZE, len - offset);
        // SAFETY: `offset + chunk_len <= len`, and `buf[..chunk_len]` is initialized by
        // `read_bytes_relaxed` before writing to `dst.add(offset)`.
        unsafe {
            read_bytes_relaxed(src.add(offset), &mut buf[..chunk_len]);
            let initialized = std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), chunk_len);
            write_bytes_relaxed(dst.add(offset), initialized);
        }
        offset += chunk_len;
    }
}

/// Compares `slice.len()` bytes starting at `src` against `slice` using naturally aligned relaxed
/// inline-assembly loads.
///
/// # Safety
///
/// `src` must be valid for reads of `slice.len()` bytes.
pub unsafe fn eq_slice_relaxed(src: *const u8, slice: &[u8]) -> bool {
    for_each_aligned_chunk!(src, slice.len(), |chunk_ptr, chunk_offset, Chunk| {
        // SAFETY: `for_each_aligned_chunk` ensures `chunk_ptr` is within `src..src+slice.len()`
        // and naturally aligned for `Chunk`, and `slice[chunk_offset..]` has at least
        // `size_of::<Chunk>()` bytes remaining.
        let (lhs, rhs) = unsafe {
            (
                <Chunk as SharedWord>::load_relaxed(chunk_ptr),
                slice.as_ptr().add(chunk_offset).cast::<Chunk>().read_unaligned(),
            )
        };
        if lhs != rhs {
            return false;
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::{Arc, Barrier};
    use zerocopy::KnownLayout;

    #[repr(C)]
    #[derive(
        Debug, Default, Copy, Clone, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable,
    )]
    struct TestObject {
        a: u64,
        b: u32,
        c: u32,
    }

    struct SharedSlot<T>(UnsafeCell<T>);

    // SAFETY: Tests coordinate concurrent accesses via inline-assembly primitives or barriers.
    unsafe impl<T> Sync for SharedSlot<T> {}

    #[test]
    fn word_primitives_round_trip() {
        let mut val8 = 0u8;
        let mut val16 = 0u16;
        let mut val32 = 0u32;
        let mut val64 = 0u64;

        // SAFETY: Pointers target uniquely owned local variables with proper alignment.
        unsafe {
            store_u8_relaxed(&raw mut val8, 0x5a);
            assert_eq!(load_u8_relaxed(&raw const val8), 0x5a);

            store_u16_relaxed(&raw mut val16, 0x1234);
            assert_eq!(load_u16_relaxed(&raw const val16), 0x1234);

            store_u32_relaxed(&raw mut val32, 0x89ab_cdef);
            assert_eq!(load_u32_relaxed(&raw const val32), 0x89ab_cdef);

            store_u32_release(&raw mut val32, 10);
            assert_eq!(load_u32_acquire(&raw const val32), 10);
            assert_eq!(fetch_add_u32_acq_rel(&raw mut val32, 5), 10);
            assert_eq!(load_u32_acquire(&raw const val32), 15);

            store_u64_relaxed(&raw mut val64, 0x0123_4567_89ab_cdef);
            assert_eq!(load_u64_relaxed(&raw const val64), 0x0123_4567_89ab_cdef);

            store_u64_release(&raw mut val64, 0xfedc_ba98_7654_3210);
            assert_eq!(load_u64_acquire(&raw const val64), 0xfedc_ba98_7654_3210);
        }
    }

    #[test]
    fn unaligned_word_primitives_all_offsets() {
        #[repr(C, align(8))]
        struct AlignedBuf([u8; 24]);

        const SENTINEL: u8 = 0xa5;
        let mut buf = AlignedBuf([SENTINEL; 24]);

        for offset in 0..8 {
            buf.0.fill(SENTINEL);
            let val16 = 0x1234u16.wrapping_add(offset as u16);
            // SAFETY: `offset + 2 <= 24` lies within `buf.0` in normal stack memory.
            unsafe {
                let ptr = buf.0.as_mut_ptr().add(offset).cast::<u16>();
                store_u16_unaligned_relaxed(ptr, val16);
                assert_eq!(load_u16_unaligned_relaxed(ptr.cast_const()), val16);
            }
            assert!(buf.0[..offset].iter().all(|&b| b == SENTINEL));
            assert_eq!(&buf.0[offset..offset + 2], &val16.to_ne_bytes());
            assert!(buf.0[offset + 2..].iter().all(|&b| b == SENTINEL));

            buf.0.fill(SENTINEL);
            let val32 = 0x89ab_cdefu32.wrapping_add(offset as u32);
            // SAFETY: `offset + 4 <= 24` lies within `buf.0` in normal stack memory.
            unsafe {
                let ptr = buf.0.as_mut_ptr().add(offset).cast::<u32>();
                store_u32_unaligned_relaxed(ptr, val32);
                assert_eq!(load_u32_unaligned_relaxed(ptr.cast_const()), val32);
            }
            assert!(buf.0[..offset].iter().all(|&b| b == SENTINEL));
            assert_eq!(&buf.0[offset..offset + 4], &val32.to_ne_bytes());
            assert!(buf.0[offset + 4..].iter().all(|&b| b == SENTINEL));

            buf.0.fill(SENTINEL);
            let val64 = 0x0123_4567_89ab_cdefu64.wrapping_add(offset as u64);
            // SAFETY: `offset + 8 <= 24` lies within `buf.0` in normal stack memory.
            unsafe {
                let ptr = buf.0.as_mut_ptr().add(offset).cast::<u64>();
                store_u64_unaligned_relaxed(ptr, val64);
                assert_eq!(load_u64_unaligned_relaxed(ptr.cast_const()), val64);
            }
            assert!(buf.0[..offset].iter().all(|&b| b == SENTINEL));
            assert_eq!(&buf.0[offset..offset + 8], &val64.to_ne_bytes());
            assert!(buf.0[offset + 8..].iter().all(|&b| b == SENTINEL));
        }
    }

    #[test]
    fn read_write_eq_and_copy_all_alignments_and_multi_chunk() {
        const BASE_SIZE: usize = 300;
        let src_data: Vec<u8> =
            (0..BASE_SIZE).map(|i| (i as u8).wrapping_mul(7).wrapping_add(3)).collect();
        let mut backing = vec![0u8; BASE_SIZE + 16];
        let mut dst_backing = vec![0u8; BASE_SIZE + 16];

        // Cover every sub-8-byte alignment offset and lengths spanning tiny, unaligned, and >128B.
        let mut lengths: Vec<usize> = (0..=24).collect();
        lengths.extend([63, 64, 65, 127, 128, 129, 255, 256, 273]);

        for src_align in 0..8 {
            for &len in &lengths {
                backing.fill(0);
                let expected = &src_data[..len];
                // SAFETY: `backing` has length `BASE_SIZE + 16`, so `src_align..src_align + len` is
                // in bounds for reads and writes.
                unsafe {
                    let shared_ptr = backing.as_mut_ptr().add(src_align);
                    write_bytes_relaxed(shared_ptr, expected);

                    assert!(eq_slice_relaxed(shared_ptr, expected));
                    if len > 0 {
                        let mut tweaked = expected.to_vec();
                        tweaked[0] ^= 0xff;
                        assert!(!eq_slice_relaxed(shared_ptr, &tweaked));
                        let mut tweaked_end = expected.to_vec();
                        tweaked_end[len - 1] ^= 0xff;
                        assert!(!eq_slice_relaxed(shared_ptr, &tweaked_end));
                    }

                    let mut out = vec![MaybeUninit::uninit(); len];
                    read_bytes_relaxed(shared_ptr, &mut out);
                    let got = std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), len);
                    assert_eq!(got, expected);

                    for dst_align in 0..8 {
                        dst_backing.fill(0xa5);
                        let dst_ptr = dst_backing.as_mut_ptr().add(dst_align);
                        copy_bytes_relaxed(dst_ptr, shared_ptr, len);
                        assert_eq!(&dst_backing[dst_align..dst_align + len], expected);
                        assert!(dst_backing[..dst_align].iter().all(|&b| b == 0xa5));
                        assert!(dst_backing[dst_align + len..].iter().all(|&b| b == 0xa5));
                    }
                }
            }
        }
    }

    #[test]
    fn read_and_write_object_all_offsets() {
        #[repr(align(8))]
        struct AlignedBuf([u8; 64]);

        let mut buf = AlignedBuf([0u8; 64]);
        let obj = TestObject { a: 0x1122_3344_5566_7788, b: 0x99aa_bbcc, c: 0xddee_ff00 };
        for offset in 0..=8 {
            // SAFETY: `offset + size_of::<TestObject>() <= 64`.
            unsafe {
                let ptr = buf.0.as_mut_ptr().add(offset);
                write_object_relaxed(ptr, &obj);
                assert_eq!(read_object_relaxed::<TestObject>(ptr), obj);
                assert!(eq_slice_relaxed(ptr, obj.as_bytes()));
            }
        }
        // Zero-sized types are also accepted.
        // SAFETY: Valid pointer for zero-byte access.
        unsafe {
            write_object_relaxed(buf.0.as_mut_ptr(), &());
            read_object_relaxed::<()>(buf.0.as_mut_ptr());
        }
    }

    #[test]
    fn concurrent_acquire_release_and_fetch_add() {
        #[repr(C, align(8))]
        struct SharedState {
            seq: u32,
            ready: u32,
            ack: u64,
            payload: u64,
        }

        let state = Arc::new(SharedSlot(UnsafeCell::new(SharedState {
            seq: 0,
            ready: 0,
            ack: 0,
            payload: 0,
        })));
        let barrier = Arc::new(Barrier::new(3));
        const ITERS: u32 = 2000;

        let mut workers = Vec::new();
        for _ in 0..2 {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..ITERS {
                    // SAFETY: `seq` field is valid and 4-byte aligned for concurrent RMW.
                    unsafe {
                        let ptr = &raw mut (*state.0.get()).seq;
                        fetch_add_u32_acq_rel(ptr, 1);
                    }
                }
            }));
        }

        barrier.wait();
        for w in workers {
            w.join().unwrap();
        }
        // SAFETY: Workers have joined.
        let final_seq = unsafe { load_u32_acquire(&raw const (*state.0.get()).seq) };
        assert_eq!(final_seq, ITERS * 2);

        let reader_state = Arc::clone(&state);
        let handoff_barrier = Arc::new(Barrier::new(2));
        let reader_barrier = Arc::clone(&handoff_barrier);
        let reader = std::thread::spawn(move || {
            reader_barrier.wait();
            for expected in 1..=ITERS {
                loop {
                    // SAFETY: `load_u32_acquire` on `ready` synchronizes with the producer's
                    // `store_u32_release`, ordering the relaxed `payload` read after the producer's
                    // write; `store_u64_release` on `ack` orders the relaxed `payload` read before
                    // the producer's next overwrite.
                    unsafe {
                        if load_u32_acquire(&raw const (*reader_state.0.get()).ready) == expected {
                            let val = load_u64_relaxed(&raw const (*reader_state.0.get()).payload);
                            assert_eq!(
                                val,
                                u64::from(expected).wrapping_mul(0x0101_0101_0101_0101)
                            );
                            store_u64_release(
                                &raw mut (*reader_state.0.get()).ack,
                                u64::from(expected),
                            );
                            break;
                        }
                    }
                    std::hint::spin_loop();
                }
            }
        });

        handoff_barrier.wait();
        'steps: for step in 1..=ITERS {
            // SAFETY: Producer updates `payload` with a relaxed store, publishes `ready` via
            // `store_u32_release`, and waits for `load_u64_acquire` on `ack` before overwriting
            // `payload` on the next iteration.
            unsafe {
                store_u64_relaxed(
                    &raw mut (*state.0.get()).payload,
                    u64::from(step).wrapping_mul(0x0101_0101_0101_0101),
                );
                store_u32_release(&raw mut (*state.0.get()).ready, step);
                while load_u64_acquire(&raw const (*state.0.get()).ack) != u64::from(step) {
                    if reader.is_finished() {
                        break 'steps;
                    }
                    std::hint::spin_loop();
                }
            }
        }
        reader.join().unwrap();
    }
}
