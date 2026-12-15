// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::alloc::Layout;
use core::ptr::NonNull;

/// Error type for allocation failures.
#[derive(Debug, Eq, PartialEq)]
pub struct AllocError;

impl core::fmt::Display for AllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("allocation failure")
    }
}

impl core::error::Error for AllocError {}

impl From<core::convert::Infallible> for AllocError {
    fn from(never: core::convert::Infallible) -> Self {
        match never {}
    }
}

impl From<AllocError> for zx_status::Status {
    fn from(_: AllocError) -> Self {
        Self::NO_MEMORY
    }
}

/// Returns a zero-length dangling slice pointer aligned to `layout.align()`.
#[inline]
fn dangling_empty_slice(layout: Layout) -> NonNull<[u8]> {
    // SAFETY: `Layout::align()` is guaranteed to be a non-zero power of two.
    let ptr = unsafe { NonNull::new_unchecked(core::ptr::without_provenance_mut(layout.align())) };
    NonNull::slice_from_raw_parts(ptr, 0)
}

/// Trait for allocators used by [`Box`](crate::Box) and other collections.
///
/// This trait mirrors `core::alloc::Allocator`, returning `Result<NonNull<[u8]>, AllocError>` to
/// report the actual size allocated.
///
/// Implementations of this trait must tolerate zero-sized layouts: for `layout.size() == 0`,
/// `allocate` and `allocate_zeroed` may return either `Err(AllocError)` or `Ok(block)` with an
/// empty (`block.len() == 0`) non-null dangling pointer aligned to `layout.align()`, and
/// `deallocate` must be a no-op.
///
/// A memory block `block` at `ptr` is *currently allocated* via an allocator if it was returned in
/// `Ok(block)` by [`allocate`](Self::allocate), [`allocate_zeroed`](Self::allocate_zeroed),
/// [`grow`](Self::grow), or [`shrink`](Self::shrink) on that allocator (or an equivalent clone)
/// with request layout `requested`, and has not subsequently been deallocated by
/// [`deallocate`](Self::deallocate) or replaced by a [`grow`](Self::grow) or
/// [`shrink`](Self::shrink) call returning `Ok`. A `layout` *fits* a currently allocated memory
/// block `block` if `layout.align() == requested.align()` and
/// `requested.size() <= layout.size() <= block.len()`.
///
/// # Safety
///
/// Implementers must uphold all of the following invariants:
///
/// 1. **Allocation validity, alignment, non-overlap, and cross-thread block access**:
///    - When `allocate(layout)` or `allocate_zeroed(layout)` returns `Ok(block)` for
///      `layout.size() > 0`, `block` must point to a single valid, currently allocated memory
///      block of `layout.size() <= block.len() <= isize::MAX as usize` bytes, aligned to
///      `layout.align()`, non-overlapping with all other live allocations, with exclusive
///      read/write provenance over `block.len()` bytes valid until the block is deallocated or
///      successfully reallocated via `deallocate`, `grow`, or `shrink`. That validity and
///      provenance must hold across any thread (even if the allocator itself is `!Send` or
///      `!Sync`), and all sound cross-thread accesses to the live block (exclusive reads/writes,
///      shared reads, and atomic or externally synchronized interior-mutable writes via
///      `UnsafeCell`) must be free of data races with allocator operations on distinct blocks. For
///      `allocate_zeroed`, all `block.len()` bytes must be initialized to `0u8`.
///    - When `allocate(layout)` or `allocate_zeroed(layout)` returns `Ok(block)` for
///      `layout.size() == 0`, `block` must have `block.len() == 0` and a non-null address aligned
///      to `layout.align()` (returning `Err(AllocError)` is also permitted), and `deallocate` with
///      `layout.size() == 0` must be a no-op.
/// 2. **Reallocation preservation, provenance, and failure semantics**:
///    - When `grow(ptr, old_layout, new_layout)` returns `Ok(new_block)`: if
///      `new_layout.size() > 0`, `new_block` must satisfy the same validity, alignment
///      (`new_layout.align()`), size
///      (`new_layout.size() <= new_block.len() <= isize::MAX as usize`), non-overlap, cross-thread
///      access, and exclusive read/write provenance guarantees as `allocate` (callers must treat
///      `ptr`'s old provenance as invalidated even if reallocated in place), and for
///      `old_layout.size() > 0` the first `old_layout.size()` abstract bytes (including
///      initialization state and pointer provenance) must be preserved from `ptr`; if
///      `new_layout.size() == 0`, `new_block` must have `new_block.len() == 0` and a non-null
///      address aligned to `new_layout.align()`.
///    - When `shrink(ptr, old_layout, new_layout)` returns `Ok(new_block)`: if
///      `new_layout.size() > 0`, `new_block` must satisfy the same validity, alignment
///      (`new_layout.align()`), size
///      (`new_layout.size() <= new_block.len() <= isize::MAX as usize`), non-overlap, cross-thread
///      access, and exclusive read/write provenance guarantees as `allocate` (callers must treat
///      `ptr`'s old provenance as invalidated even if reallocated in place), and preserve the first
///      `new_layout.size()` abstract bytes (including initialization state and pointer provenance)
///      from `ptr`; if `new_layout.size() == 0`, `ptr` must be deallocated when
///      `old_layout.size() > 0` (callers must treat `ptr`'s provenance as invalidated) and
///      `new_block` must have `new_block.len() == 0` and a non-null address aligned to
///      `new_layout.align()`.
///    - Whenever `grow` or `shrink` returns `Err(AllocError)`, the original allocation at `ptr`
///      must remain currently allocated with its abstract bytes and provenance valid and
///      unmodified.
/// 3. **Clone and move equivalence**:
///    - Moving or cloning an allocator value `a` must not invalidate any memory blocks currently
///      allocated from `a`, and any clone of `a` (as well as `a` after moving) must behave
///      identically when passed blocks allocated from `a` in `deallocate`, `grow`, or `shrink`.
/// 4. **Cross-thread `Send` and `Sync` allocator-handle obligations**:
///    - If `Self: Send`, moving `Self` (or a clone) to another thread must preserve Clauses 1-3,
///      and calling `allocate`, `allocate_zeroed`, `deallocate`, `grow`, or `shrink` on that
///      destination thread (including on blocks allocated on another thread) must be sound and free
///      of data races without external synchronization, even concurrently with allocator operations
///      on other clones of `Self` and sound exclusive or shared/`UnsafeCell` accesses to distinct
///      live blocks on other threads.
///    - If `Self: Sync`, concurrent calls to `allocate`, `allocate_zeroed`, `deallocate`, `grow`,
///      or `shrink` through shared `&Self` references (or clones) across threads on distinct blocks
///      must be sound and free of data races with one another and with all sound exclusive or
///      shared/`UnsafeCell` accesses to distinct live blocks on any thread.
pub unsafe trait Allocator: Clone {
    /// Allocates memory as described by the given `layout`.
    ///
    /// If `layout.size() == 0` and allocation succeeds, this method returns an empty (`len == 0`)
    /// non-null dangling slice pointer aligned to `layout.align()`.
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;

    /// # Safety
    ///
    /// If `layout.size() > 0`, the caller must ensure that:
    ///
    /// - `ptr` denotes a block of memory *currently allocated* via this allocator (or an
    ///   equivalent clone) via [`allocate`](Self::allocate),
    ///   [`allocate_zeroed`](Self::allocate_zeroed), [`grow`](Self::grow), or
    ///   [`shrink`](Self::shrink), and
    /// - `layout` *fits* that block of memory
    ///   (`requested.size() <= layout.size() <= block.len()` and
    ///   `layout.align() == requested.align()`).
    ///
    /// If `layout.size() == 0`, this method is a no-op (it does not require `ptr` to be currently
    /// allocated, though calling it ends the *currently allocated* status of any zero-sized handle
    /// at `ptr`).
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout);

    /// # Safety
    ///
    /// - `ptr` must denote a block of memory *currently allocated* via this allocator (or an
    ///   equivalent clone) via [`allocate`](Self::allocate),
    ///   [`allocate_zeroed`](Self::allocate_zeroed), [`grow`](Self::grow), or
    ///   [`shrink`](Self::shrink).
    /// - `old_layout` must *fit* that block of memory
    ///   (`requested.size() <= old_layout.size() <= block.len()` and
    ///   `old_layout.align() == requested.align()`; `new_layout` need not fit it).
    /// - `new_layout.size()` must be greater than or equal to `old_layout.size()`.
    ///
    /// Note that `new_layout.align()` need not be the same as `old_layout.align()`.
    ///
    /// If `new_layout.size() == 0` and reallocation succeeds, this method returns an empty
    /// (`len == 0`) non-null dangling slice pointer aligned to `new_layout.align()`.
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError>;

    /// # Safety
    ///
    /// - `ptr` must denote a block of memory *currently allocated* via this allocator (or an
    ///   equivalent clone) via [`allocate`](Self::allocate),
    ///   [`allocate_zeroed`](Self::allocate_zeroed), [`grow`](Self::grow), or
    ///   [`shrink`](Self::shrink).
    /// - `old_layout` must *fit* that block of memory
    ///   (`requested.size() <= old_layout.size() <= block.len()` and
    ///   `old_layout.align() == requested.align()`; `new_layout` need not fit it).
    /// - `new_layout.size()` must be less than or equal to `old_layout.size()`.
    ///
    /// Note that `new_layout.align()` need not be the same as `old_layout.align()`.
    ///
    /// If `new_layout.size() == 0` and reallocation succeeds, this method deallocates the memory
    /// (when `old_layout.size() > 0`) and returns an empty (`len == 0`) non-null dangling slice
    /// pointer aligned to `new_layout.align()`.
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError>;

    /// Allocates zeroed memory as described by the given `layout`.
    ///
    /// If `layout.size() == 0` and allocation succeeds, this method returns an empty (`len == 0`)
    /// non-null dangling slice pointer aligned to `layout.align()`.
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError>;
}

/// Default allocator that uses the global allocator (userspace) or kernel allocator.
///
/// In kernel builds (`#[cfg(is_kernel)]`), non-zero allocation, reallocation, and deallocation
/// (including dropping a non-ZST/non-empty [`Box`](crate::Box)) acquire the blocking kernel heap
/// mutex (`TheHeapLock`) and therefore require an initialized kernel heap and a context where
/// blocking is permitted (interrupts enabled and no spinlocks held).
#[derive(Clone, Default)]
pub struct DefaultAllocator;

impl DefaultAllocator {
    /// Reallocates a non-zero `ptr` (`old_layout.size() > 0`) to a non-zero `new_layout`
    /// (`new_layout.size() > 0`), preserving `min(old_layout.size(), new_layout.size())` abstract
    /// bytes and handling alignment changes when `old_layout.align() != new_layout.align()`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `ptr` denotes a block currently allocated via
    /// `DefaultAllocator` with exact layout `old_layout` (`old_layout.size() > 0`), and that
    /// `new_layout.size() > 0`.
    unsafe fn realloc_non_zero(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        debug_assert!(old_layout.size() > 0 && new_layout.size() > 0);
        if old_layout.align() == new_layout.align() {
            // SAFETY: `ptr` is currently allocated via `DefaultAllocator` with `old_layout`
            // (`size > 0`), `new_layout.size() > 0`, and
            // `old_layout.align() == new_layout.align()` so `Layout`'s invariant guarantees
            // `new_layout.size()` rounded up to `old_layout.align()` does not overflow `isize`.
            let new_ptr = unsafe {
                crate::realloc(ptr.as_ptr(), old_layout, new_layout.size()).ok_or(AllocError)?
            };
            return Ok(NonNull::slice_from_raw_parts(new_ptr, new_layout.size()));
        }

        core::hint::cold_path();
        let new_block = self.allocate(new_layout)?;
        let copy_len = core::cmp::min(old_layout.size(), new_layout.size());
        // SAFETY: By this method's `# Safety` precondition, `ptr` is valid for reads of
        // `old_layout.size() >= copy_len` bytes, and `new_block` is a freshly allocated,
        // non-overlapping block valid for writes of `new_layout.size() >= copy_len` bytes;
        // `copy_nonoverlapping` preserves abstract bytes (initialization state and provenance).
        unsafe {
            core::ptr::copy_nonoverlapping(ptr.as_ptr(), new_block.cast::<u8>().as_ptr(), copy_len);
        }
        // SAFETY: By this method's `# Safety` precondition, `ptr` is currently allocated via
        // `DefaultAllocator` with exact layout `old_layout` (`size > 0`), and `ptr` is not
        // accessed again after deallocation.
        unsafe {
            self.deallocate(ptr, old_layout);
        }
        Ok(new_block)
    }
}

// SAFETY: `DefaultAllocator` delegates to Rust's global allocator (`GlobalAlloc`) in userspace and
// Zircon's thread-safe kernel heap (`malloc`/`memalign`/`calloc`/`sized_free`, with `realloc`
// emulated via `alloc` + `copy_nonoverlapping` + `dealloc` and over-aligned `alloc_zeroed` via
// `alloc` + `write_bytes`) in the kernel. Every returned `Ok(block)` has
// `block.len() == layout.size() <= isize::MAX as usize` (so any fitting layout equals the
// requested layout), alignment changes in `grow`/`shrink` allocate a fresh `new_layout`-aligned
// block before copying and freeing the old block, failed reallocations leave the original block
// untouched, zero-sized requests return `dangling_empty_slice(layout)` (`len == 0`) aligned to
// `layout.align()`, and `DefaultAllocator` is a stateless ZST whose underlying heap is internally
// synchronized across threads for all concurrent allocator operations and cross-thread block
// accesses.
unsafe impl Allocator for DefaultAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(dangling_empty_slice(layout));
        }
        // SAFETY: `layout.size() > 0`.
        let ptr = unsafe { crate::alloc(layout).ok_or(AllocError)? };
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        // SAFETY: `layout.size() > 0`, and because `DefaultAllocator` sets
        // `block.len() == requested.size()`, `layout` fitting `ptr`'s block implies `layout` is
        // the exact layout used to allocate `ptr`.
        unsafe { crate::dealloc(ptr.as_ptr(), layout) }
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        assert!(new_layout.size() >= old_layout.size());
        if new_layout.size() == 0 {
            return Ok(dangling_empty_slice(new_layout));
        }
        if old_layout.size() == 0 {
            return self.allocate(new_layout);
        }
        // SAFETY: `old_layout.size() > 0`, `new_layout.size() > 0`, and `old_layout` fitting
        // `ptr`'s block (`block.len() == requested.size()`) implies `ptr` is currently allocated
        // with exact layout `old_layout`.
        unsafe { self.realloc_non_zero(ptr, old_layout, new_layout) }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        assert!(new_layout.size() <= old_layout.size());
        if new_layout.size() == 0 {
            if old_layout.size() > 0 {
                // SAFETY: `old_layout.size() > 0` and `old_layout` fits `ptr`'s currently
                // allocated block.
                unsafe { self.deallocate(ptr, old_layout) };
            }
            return Ok(dangling_empty_slice(new_layout));
        }
        // `new_layout.size() > 0` and `new_layout.size() <= old_layout.size()` imply
        // `old_layout.size() > 0`.
        //
        // SAFETY: `old_layout.size() > 0`, `new_layout.size() > 0`, and `old_layout` fitting
        // `ptr`'s block (`block.len() == requested.size()`) implies `ptr` is currently allocated
        // with exact layout `old_layout`.
        unsafe { self.realloc_non_zero(ptr, old_layout, new_layout) }
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(dangling_empty_slice(layout));
        }
        // SAFETY: `layout.size() > 0`.
        let ptr = unsafe { crate::alloc_zeroed(layout).ok_or(AllocError)? };
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }
}

/// An allocator that does not perform any actual allocation or deallocation.
///
/// This is useful when constructing Box and other dynamically allocated collections from raw
/// pointers to pre-existing memory that is owned and managed elsewhere (e.g., by C++ code), to
/// ensure that dropping the collection does not deallocate the underlying memory.
#[derive(Clone, Default)]
pub struct NoOpAllocator;

// SAFETY: `allocate`, `allocate_zeroed`, `grow`, and `shrink` unconditionally return
// `Err(AllocError)` without yielding an allocation or modifying `ptr`, `deallocate` is a no-op,
// and `NoOpAllocator` is a stateless ZST so clone/move and `Send`/`Sync` invariants hold vacuously.
unsafe impl Allocator for NoOpAllocator {
    fn allocate(&self, _layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    unsafe fn deallocate(&self, _ptr: NonNull<u8>, _layout: Layout) {
        // No-op.
    }

    unsafe fn grow(
        &self,
        _ptr: NonNull<u8>,
        _old_layout: Layout,
        _new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    unsafe fn shrink(
        &self,
        _ptr: NonNull<u8>,
        _old_layout: Layout,
        _new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    fn allocate_zeroed(&self, _layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }
}

/// An allocator whose allocations can back pinned values.
///
/// # Safety
///
/// A block returned by this allocator must stay valid and not be reused until it is passed back
/// to `deallocate`, `grow` or `shrink`, even if the allocator handle is dropped or the owning
/// `Box` is leaked with `core::mem::forget`.
pub unsafe trait PinSafeAllocator: Allocator {}

// SAFETY: `DefaultAllocator` delegates to the global heap, which reclaims a block only when it
// is passed to `deallocate`, `grow` or `shrink`.
unsafe impl PinSafeAllocator for DefaultAllocator {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_allocator() {
        let layout = Layout::from_size_align(10, 1).unwrap();
        let ptr = DefaultAllocator::default().allocate(layout).unwrap();
        unsafe {
            DefaultAllocator::default().deallocate(ptr.cast::<u8>(), layout);
        }
    }

    #[test]
    fn test_default_allocator_grow_shrink() {
        let layout = Layout::from_size_align(10, 1).unwrap();
        let ptr = DefaultAllocator::default().allocate(layout).unwrap();

        let new_layout = Layout::from_size_align(20, 1).unwrap();
        let grown_ptr = unsafe {
            DefaultAllocator::default().grow(ptr.cast::<u8>(), layout, new_layout).unwrap()
        };
        assert!(grown_ptr.len() >= 20);

        let shrunk_layout = Layout::from_size_align(5, 1).unwrap();
        let shrunk_ptr = unsafe {
            DefaultAllocator::default()
                .shrink(grown_ptr.cast::<u8>(), new_layout, shrunk_layout)
                .unwrap()
        };
        assert!(shrunk_ptr.len() >= 5);

        unsafe {
            DefaultAllocator::default().deallocate(shrunk_ptr.cast::<u8>(), shrunk_layout);
        }
    }

    #[test]
    fn test_default_allocator_grow_shrink_alignment_change() {
        use core::mem::MaybeUninit;

        let allocator = DefaultAllocator::default();

        // Grow while increasing alignment (`1 -> 128`).
        let layout1 = Layout::from_size_align(10, 1).unwrap();
        let block = allocator.allocate(layout1).unwrap();
        assert_eq!(block.len(), 10);
        // SAFETY: `block` is a live, uniquely owned allocation of `block.len()` (`<= isize::MAX`)
        // bytes aligned to `1 == align_of::<MaybeUninit<u8>>()`, and `MaybeUninit<u8>` accepts
        // uninitialized bytes.
        let uninit = unsafe {
            core::slice::from_raw_parts_mut(block.cast::<MaybeUninit<u8>>().as_ptr(), block.len())
        };
        for (i, slot) in uninit.iter_mut().enumerate() {
            slot.write((i as u8) + 0x10);
        }

        let layout2 = Layout::from_size_align(32, 128).unwrap();
        // SAFETY: `block` is currently allocated via `allocator` with `layout1`, and
        // `layout2.size() >= layout1.size()`.
        let block = unsafe { allocator.grow(block.cast::<u8>(), layout1, layout2).unwrap() };
        assert_eq!(block.len(), 32);
        assert_eq!(block.cast::<u8>().addr().get() % 128, 0);
        // SAFETY: `grow` preserved the first 10 initialized `u8` bytes from `layout1`, and `block`
        // is valid for exclusive access over all 32 `MaybeUninit<u8>` bytes.
        unsafe {
            let init_prefix = core::slice::from_raw_parts(block.cast::<u8>().as_ptr(), 10);
            for (i, &b) in init_prefix.iter().enumerate() {
                assert_eq!(b, (i as u8) + 0x10);
            }
            let uninit = core::slice::from_raw_parts_mut(
                block.cast::<MaybeUninit<u8>>().as_ptr(),
                block.len(),
            );
            for (i, slot) in uninit.iter_mut().enumerate() {
                slot.write((i as u8) ^ 0xA5);
            }
        }

        // Grow while decreasing alignment (`128 -> 4`).
        let layout3 = Layout::from_size_align(64, 4).unwrap();
        // SAFETY: `block` is currently allocated via `allocator` with `layout2`, and
        // `layout3.size() >= layout2.size()`.
        let block = unsafe { allocator.grow(block.cast::<u8>(), layout2, layout3).unwrap() };
        assert_eq!(block.len(), 64);
        assert_eq!(block.cast::<u8>().addr().get() % 4, 0);
        // SAFETY: `grow` preserved the first 32 initialized `u8` bytes from `layout2`.
        let init_prefix = unsafe { core::slice::from_raw_parts(block.cast::<u8>().as_ptr(), 32) };
        for (i, &b) in init_prefix.iter().enumerate() {
            assert_eq!(b, (i as u8) ^ 0xA5);
        }

        // Shrink while increasing alignment (`4 -> 256`).
        let layout4 = Layout::from_size_align(24, 256).unwrap();
        // SAFETY: `block` is currently allocated via `allocator` with `layout3`, and
        // `layout4.size() <= layout3.size()`.
        let block = unsafe { allocator.shrink(block.cast::<u8>(), layout3, layout4).unwrap() };
        assert_eq!(block.len(), 24);
        assert_eq!(block.cast::<u8>().addr().get() % 256, 0);
        // SAFETY: `shrink` preserved the first 24 initialized `u8` bytes from `layout3`.
        let init_prefix = unsafe { core::slice::from_raw_parts(block.cast::<u8>().as_ptr(), 24) };
        for (i, &b) in init_prefix.iter().enumerate() {
            assert_eq!(b, (i as u8) ^ 0xA5);
        }

        // Shrink while decreasing alignment (`256 -> 1`).
        let layout5 = Layout::from_size_align(8, 1).unwrap();
        // SAFETY: `block` is currently allocated via `allocator` with `layout4`, and
        // `layout5.size() <= layout4.size()`.
        let block = unsafe { allocator.shrink(block.cast::<u8>(), layout4, layout5).unwrap() };
        assert_eq!(block.len(), 8);
        // SAFETY: `shrink` preserved all 8 initialized `u8` bytes, and `block` is then deallocated
        // once with matching `layout5`.
        unsafe {
            let init_prefix = core::slice::from_raw_parts(block.cast::<u8>().as_ptr(), 8);
            for (i, &b) in init_prefix.iter().enumerate() {
                assert_eq!(b, (i as u8) ^ 0xA5);
            }
            allocator.deallocate(block.cast::<u8>(), layout5);
        }
    }

    #[test]
    fn test_default_allocator_zeroed() {
        let layout = Layout::from_size_align(10, 1).unwrap();
        let ptr = DefaultAllocator::default().allocate_zeroed(layout).unwrap();

        // Verify it is zeroed!
        let slice = unsafe { ptr.as_ref() };
        for &b in slice {
            assert_eq!(b, 0);
        }

        unsafe {
            DefaultAllocator::default().deallocate(ptr.cast::<u8>(), layout);
        }
    }

    #[test]
    fn test_default_allocator_zero_sized() {
        let allocator = DefaultAllocator::default();

        let layout0 = Layout::from_size_align(0, 64).unwrap();
        let ptr0 = allocator.allocate(layout0).unwrap();
        assert_eq!(ptr0.len(), 0);
        assert_eq!(ptr0.cast::<u8>().addr().get() % 64, 0);

        let ptr0_zeroed = allocator.allocate_zeroed(layout0).unwrap();
        assert_eq!(ptr0_zeroed.len(), 0);
        assert_eq!(ptr0_zeroed.cast::<u8>().addr().get() % 64, 0);
        // SAFETY: `layout0.size() == 0` makes `deallocate` a no-op (`ptr0_zeroed` was returned by
        // `allocate_zeroed(layout0)` and is not used afterwards).
        unsafe {
            allocator.deallocate(ptr0_zeroed.cast::<u8>(), layout0);
        }

        let layout0_128 = Layout::from_size_align(0, 128).unwrap();
        // SAFETY: `ptr0` is currently allocated via `allocator` with `layout0`, and
        // `layout0_128.size() >= layout0.size()`.
        let grown0 = unsafe { allocator.grow(ptr0.cast::<u8>(), layout0, layout0_128).unwrap() };
        assert_eq!(grown0.len(), 0);
        assert_eq!(grown0.cast::<u8>().addr().get() % 128, 0);

        let layout10 = Layout::from_size_align(10, 1).unwrap();
        // SAFETY: `grown0` is currently allocated via `allocator` with `layout0_128`, and
        // `layout10.size() >= layout0_128.size()`.
        let grown10 =
            unsafe { allocator.grow(grown0.cast::<u8>(), layout0_128, layout10).unwrap() };
        assert!(grown10.len() >= 10);

        // SAFETY: `grown10` is currently allocated via `allocator` with `layout10`, and
        // `layout0_128.size() <= layout10.size()`.
        let shrunk0 =
            unsafe { allocator.shrink(grown10.cast::<u8>(), layout10, layout0_128).unwrap() };
        assert_eq!(shrunk0.len(), 0);
        assert_eq!(shrunk0.cast::<u8>().addr().get() % 128, 0);

        // SAFETY: `shrunk0` is currently allocated via `allocator` with `layout0_128`, and
        // `layout0.size() <= layout0_128.size()`.
        let shrunk0_again =
            unsafe { allocator.shrink(shrunk0.cast::<u8>(), layout0_128, layout0).unwrap() };
        assert_eq!(shrunk0_again.len(), 0);
        assert_eq!(shrunk0_again.cast::<u8>().addr().get() % 64, 0);

        // SAFETY: `layout0.size() == 0` makes `deallocate` a no-op (`shrunk0_again` is not used
        // afterwards).
        unsafe {
            allocator.deallocate(shrunk0_again.cast::<u8>(), layout0);
        }
    }

    #[test]
    fn test_no_op_allocator() {
        let allocator = NoOpAllocator;
        let layout = Layout::from_size_align(10, 1).unwrap();

        // allocate and allocate_zeroed should return Err
        assert_eq!(allocator.allocate(layout), Err(AllocError));
        assert_eq!(allocator.allocate_zeroed(layout), Err(AllocError));

        // grow and shrink should return Err
        let ptr = NonNull::dangling();
        assert_eq!(unsafe { allocator.grow(ptr, layout, layout) }, Err(AllocError));
        assert_eq!(unsafe { allocator.shrink(ptr, layout, layout) }, Err(AllocError));

        // deallocate should not panic or do anything (no-op)
        unsafe {
            allocator.deallocate(ptr, layout);
        }
    }
}
