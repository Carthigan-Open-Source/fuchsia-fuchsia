// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! One-shot Zstandard decompression of ZBI storage items.
//!
//! This binds directly to the allocation-free, decompression-only zstd library
//! (`//third_party/zstd:zstd-decompress-standalone`), the same one the C++
//! `zbitl` uses, so that it is usable in every environment the crate targets
//! (host, userspace, kernel, and phys). The decompression context lives in
//! scratch memory obtained from a caller-provided allocator; nothing here
//! allocates on its own.

use core::alloc::Layout;
use core::ffi::{CStr, c_char, c_uint, c_void};
use core::mem::MaybeUninit;
use core::ops::DerefMut;
use core::{error, fmt};

#[cfg(feature = "std")]
mod heap;

#[cfg(feature = "std")]
pub use heap::HeapScratch;

/// Errors that can occur during decompression of a ZBI item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecompressError {
    /// The scratch allocator could not provide memory of the given layout.
    AllocationFailure { layout: Layout },

    /// An error returned by the underlying Zstandard engine.
    Zstd(usize),

    /// The output buffer was not the expected decompressed size.
    SizeMismatch { expected: usize, actual: usize },
}

impl fmt::Display for DecompressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllocationFailure { layout } => write!(
                f,
                "cannot allocate {} bytes (aligned to {}) of decompression scratch",
                layout.size(),
                layout.align()
            ),
            Self::Zstd(code) => write!(f, "ZSTD error: {}", zstd_error_name(*code)),
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "decompressed size mismatch: expected {expected} bytes, got {actual} bytes"
                )
            }
        }
    }
}

impl error::Error for DecompressError {}

/// Returns the layout of the scratch memory that decompression requires.
pub(crate) fn scratch_layout() -> Layout {
    // SAFETY: `ZSTD_estimateDCtxSize` is a pure query with no preconditions.
    let size = unsafe { ffi::ZSTD_estimateDCtxSize() };
    Layout::from_size_align(size, ffi::DCTX_ALIGN).expect("zstd DCtx layout is valid")
}

/// Decompresses the Zstandard frame in `src` into `dst` in one shot.
///
/// `dst` must be exactly the uncompressed size; it is an error for the frame
/// to decompress to any other length. `allocate_scratch` is invoked once to
/// obtain working memory of [`scratch_layout()`], which is dropped on return.
pub(crate) fn decompress_into<Buf, Alloc>(
    dst: &mut [u8],
    src: &[u8],
    allocate_scratch: Alloc,
) -> Result<(), DecompressError>
where
    Buf: DerefMut<Target = [MaybeUninit<u8>]>,
    Alloc: FnOnce(Layout) -> Option<Buf>,
{
    let layout = scratch_layout();
    let mut scratch =
        allocate_scratch(layout).ok_or(DecompressError::AllocationFailure { layout })?;
    let scratch: &mut [MaybeUninit<u8>] = &mut scratch;
    assert!(
        scratch.len() >= layout.size() && scratch.as_ptr().addr() % layout.align() == 0,
        "decompression scratch does not satisfy {layout:?}"
    );

    // SAFETY: `scratch` is writable, suitably sized and aligned (checked
    // above), and outlives `dctx`, which is only used within this function.
    let dctx = unsafe { ffi::ZSTD_initStaticDCtx(scratch.as_mut_ptr().cast(), scratch.len()) };
    assert!(!dctx.is_null(), "zstd rejected a decompression scratch satisfying {layout:?}");

    // SAFETY: `dctx` is a valid context; `dst` and `src` are valid for their
    // stated lengths for the duration of the call.
    let written = unsafe {
        ffi::ZSTD_decompressDCtx(
            dctx,
            dst.as_mut_ptr().cast(),
            dst.len(),
            src.as_ptr().cast(),
            src.len(),
        )
    };
    // SAFETY: Pure query on a `size_t` result.
    if unsafe { ffi::ZSTD_isError(written) } != 0 {
        return Err(DecompressError::Zstd(written));
    }
    if written != dst.len() {
        return Err(DecompressError::SizeMismatch { expected: dst.len(), actual: written });
    }
    Ok(())
}

fn zstd_error_name(code: usize) -> &'static str {
    // SAFETY: `ZSTD_getErrorName` returns a pointer to a static, NUL-terminated
    // string for any input.
    unsafe { CStr::from_ptr(ffi::ZSTD_getErrorName(code)) }.to_str().unwrap_or("<invalid>")
}

mod ffi {
    use super::*;

    /// The alignment `ZSTD_initStaticDCtx` requires of its scratch memory.
    pub(super) const DCTX_ALIGN: usize = 8;

    #[repr(C)]
    pub(super) struct ZSTD_DCtx {
        _private: [u8; 0],
    }

    // These are the `ZSTD_STATIC_LINKING_ONLY` static-context APIs, as used by
    // the C++ zbitl; see <zstd/zstd.h>.
    unsafe extern "C" {
        pub(super) fn ZSTD_estimateDCtxSize() -> usize;
        pub(super) fn ZSTD_initStaticDCtx(scratch: *mut c_void, size: usize) -> *mut ZSTD_DCtx;
        pub(super) fn ZSTD_decompressDCtx(
            dctx: *mut ZSTD_DCtx,
            dst: *mut c_void,
            dst_capacity: usize,
            src: *const c_void,
            src_size: usize,
        ) -> usize;
        pub(super) fn ZSTD_isError(code: usize) -> c_uint;
        pub(super) fn ZSTD_getErrorName(code: usize) -> *const c_char;
    }
}
