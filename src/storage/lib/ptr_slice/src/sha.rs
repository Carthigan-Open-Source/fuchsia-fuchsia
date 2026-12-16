// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe streaming SHA-256 and SHA-512 wrappers over BoringSSL that accept [`PtrByteSlice`]
//! directly without minting Rust `&[u8]` slice references.
//!
//! ### Shared-memory TCB
//!
//! Passing [`PtrByteSlice::as_ptr`] directly to BoringSSL avoids creating Rust `&[u8]` references
//! over potentially shared VMO memory. Like [`PtrByteSlice::iter_as`], hashing in place does not
//! freeze memory against concurrent external modification and relies on BoringSSL's
//! `SHA256_Update` / `SHA512_Update` routines not miscompiling on concurrently mutated memory.
//! Callers requiring TOCTOU protection must ensure exclusive access to the backing buffer or copy
//! into private memory before hashing.

use std::mem::MaybeUninit;
use storage_ptr_slice::PtrByteSlice;

/// Byte length of a SHA-256 digest.
pub const SHA256_DIGEST_LEN: usize = bssl_sys::SHA256_DIGEST_LENGTH as usize;

/// Byte length of a SHA-512 digest.
pub const SHA512_DIGEST_LEN: usize = bssl_sys::SHA512_DIGEST_LENGTH as usize;

const ZEROES: [u8; 256] = [0u8; 256];

/// Streaming SHA-256 hasher backed by BoringSSL that can ingest [`PtrByteSlice`] directly.
pub struct Sha256 {
    // Store `MaybeUninit` and never call `assume_init()` so any uninitialized internal buffer
    // bytes left by BoringSSL never violate Rust's validity invariants.
    ctx: MaybeUninit<bssl_sys::SHA256_CTX>,
}

impl Sha256 {
    /// Creates a new initialized SHA-256 hasher.
    #[inline]
    pub fn new() -> Self {
        let mut ctx = MaybeUninit::<bssl_sys::SHA256_CTX>::uninit();

        // SAFETY: `ctx.as_mut_ptr()` points to valid, properly aligned storage for
        // `bssl_sys::SHA256_CTX`, which `SHA256_Init` initializes in place.
        unsafe {
            assert_eq!(bssl_sys::SHA256_Init(ctx.as_mut_ptr()), 1);
        }
        Self { ctx }
    }

    /// Feeds `data` into the SHA-256 state without creating a Rust `&[u8]` reference over
    /// `PtrByteSlice` memory.
    #[inline]
    pub fn update<'a>(&mut self, data: impl Into<PtrByteSlice<'a>>) {
        let data = data.into();
        if data.is_empty() {
            return;
        }

        // SAFETY:
        // - `self.ctx` was initialized by `SHA256_Init` in `Self::new` and has exclusive mutable
        //   access via `&mut self`, so it cannot overlap with `data`.
        // - `data.as_ptr()` is valid for reads of `data.len()` (> 0) initialized bytes per
        //   `PtrByteSlice::new`.
        // - Passing the raw pointer directly to BoringSSL avoids minting a Rust `&[u8]` over
        //   potentially shared VMO memory (see module-level TCB documentation).
        unsafe {
            assert_eq!(
                bssl_sys::SHA256_Update(self.ctx.as_mut_ptr(), data.as_ptr().cast(), data.len()),
                1,
            );
        }
    }

    /// Feeds `len` zero bytes into the SHA-256 state without heap allocation.
    #[inline]
    pub fn update_zeroes(&mut self, mut len: usize) {
        while len > 0 {
            let chunk = len.min(ZEROES.len());
            self.update(&ZEROES[..chunk]);
            len -= chunk;
        }
    }

    /// Consumes the hasher and returns the final 32-byte SHA-256 digest.
    #[inline]
    pub fn finish(mut self) -> [u8; SHA256_DIGEST_LEN] {
        let mut out = [0u8; SHA256_DIGEST_LEN];

        // SAFETY: `self.ctx` was initialized by `SHA256_Init` in `Self::new` (setting `md_len` to
        // `SHA256_DIGEST_LENGTH`), and `out` is a distinct local buffer with `SHA256_DIGEST_LENGTH`
        // bytes of writable storage that does not overlap `self.ctx`. `SHA256_CTX` owns no heap
        // allocations, so dropping `MaybeUninit<SHA256_CTX>` afterwards is leak-free.
        unsafe {
            assert_eq!(bssl_sys::SHA256_Final(out.as_mut_ptr(), self.ctx.as_mut_ptr()), 1);
        }
        out
    }
}

impl Default for Sha256 {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Streaming SHA-512 hasher backed by BoringSSL that can ingest [`PtrByteSlice`] directly.
pub struct Sha512 {
    // Store `MaybeUninit` and never call `assume_init()` because `SHA512_Init` does not
    // zero-initialize the internal `p` buffer of `SHA512_CTX`.
    ctx: MaybeUninit<bssl_sys::SHA512_CTX>,
}

impl Sha512 {
    /// Creates a new initialized SHA-512 hasher.
    #[inline]
    pub fn new() -> Self {
        let mut ctx = MaybeUninit::<bssl_sys::SHA512_CTX>::uninit();

        // SAFETY: `ctx.as_mut_ptr()` points to valid, properly aligned storage for
        // `bssl_sys::SHA512_CTX`, which `SHA512_Init` initializes in place.
        unsafe {
            assert_eq!(bssl_sys::SHA512_Init(ctx.as_mut_ptr()), 1);
        }
        Self { ctx }
    }

    /// Feeds `data` into the SHA-512 state without creating a Rust `&[u8]` reference over
    /// `PtrByteSlice` memory.
    #[inline]
    pub fn update<'a>(&mut self, data: impl Into<PtrByteSlice<'a>>) {
        let data = data.into();
        if data.is_empty() {
            return;
        }

        // SAFETY:
        // - `self.ctx` was initialized by `SHA512_Init` in `Self::new` and has exclusive mutable
        //   access via `&mut self`, so it cannot overlap with `data`.
        // - `data.as_ptr()` is valid for reads of `data.len()` (> 0) initialized bytes per
        //   `PtrByteSlice::new`.
        // - Passing the raw pointer directly to BoringSSL avoids minting a Rust `&[u8]` over
        //   potentially shared VMO memory (see module-level TCB documentation).
        unsafe {
            assert_eq!(
                bssl_sys::SHA512_Update(self.ctx.as_mut_ptr(), data.as_ptr().cast(), data.len()),
                1,
            );
        }
    }

    /// Feeds `len` zero bytes into the SHA-512 state without heap allocation.
    #[inline]
    pub fn update_zeroes(&mut self, mut len: usize) {
        while len > 0 {
            let chunk = len.min(ZEROES.len());
            self.update(&ZEROES[..chunk]);
            len -= chunk;
        }
    }

    /// Consumes the hasher and returns the final 64-byte SHA-512 digest.
    #[inline]
    pub fn finish(mut self) -> [u8; SHA512_DIGEST_LEN] {
        let mut out = [0u8; SHA512_DIGEST_LEN];

        // SAFETY: `self.ctx` was initialized by `SHA512_Init` in `Self::new` (setting `md_len` to
        // `SHA512_DIGEST_LENGTH`), and `out` is a distinct local buffer with `SHA512_DIGEST_LENGTH`
        // bytes of writable storage that does not overlap `self.ctx`. `SHA512_CTX` owns no heap
        // allocations, so dropping `MaybeUninit<SHA512_CTX>` afterwards is leak-free.
        unsafe {
            assert_eq!(bssl_sys::SHA512_Final(out.as_mut_ptr(), self.ctx.as_mut_ptr()), 1);
        }
        out
    }
}

impl Default for Sha512 {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_known_vectors() {
        // SHA-256("")
        let empty = Sha256::new().finish();
        assert_eq!(
            empty,
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ]
        );

        // SHA-256("abc")
        let mut hasher = Sha256::new();
        hasher.update(PtrByteSlice::from(&b"abc"[..]));
        assert_eq!(
            hasher.finish(),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[test]
    fn test_sha512_known_vectors() {
        // SHA-512("")
        let empty = Sha512::new().finish();
        assert_eq!(
            empty,
            [
                0xcf, 0x83, 0xe1, 0x35, 0x7e, 0xef, 0xb8, 0xbd, 0xf1, 0x54, 0x28, 0x50, 0xd6, 0x6d,
                0x80, 0x07, 0xd6, 0x20, 0xe4, 0x05, 0x0b, 0x57, 0x15, 0xdc, 0x83, 0xf4, 0xa9, 0x21,
                0xd3, 0x6c, 0xe9, 0xce, 0x47, 0xd0, 0xd1, 0x3c, 0x5d, 0x85, 0xf2, 0xb0, 0xff, 0x83,
                0x18, 0xd2, 0x87, 0x7e, 0xec, 0x2f, 0x63, 0xb9, 0x31, 0xbd, 0x47, 0x41, 0x7a, 0x81,
                0xa5, 0x38, 0x32, 0x7a, 0xf9, 0x27, 0xda, 0x3e,
            ]
        );

        // SHA-512("abc")
        let mut hasher = Sha512::new();
        hasher.update(PtrByteSlice::from(&b"abc"[..]));
        assert_eq!(
            hasher.finish(),
            [
                0xdd, 0xaf, 0x35, 0xa1, 0x93, 0x61, 0x7a, 0xba, 0xcc, 0x41, 0x73, 0x49, 0xae, 0x20,
                0x41, 0x31, 0x12, 0xe6, 0xfa, 0x4e, 0x89, 0xa9, 0x7e, 0xa2, 0x0a, 0x9e, 0xee, 0xe6,
                0x4b, 0x55, 0xd3, 0x9a, 0x21, 0x92, 0x99, 0x2a, 0x27, 0x4f, 0xc1, 0xa8, 0x36, 0xba,
                0x3c, 0x23, 0xa3, 0xfe, 0xeb, 0xbd, 0x45, 0x4d, 0x44, 0x23, 0x64, 0x3c, 0xe8, 0x0e,
                0x2a, 0x9a, 0xc9, 0x4f, 0xa5, 0x4c, 0xa4, 0x9f,
            ]
        );
    }

    #[test]
    fn test_incremental_and_zero_padding() {
        let mut full = vec![0u8; 4096];
        for (i, b) in full[..1234].iter_mut().enumerate() {
            *b = ((i * 37 + 11) & 0xff) as u8;
        }

        let mut single256 = Sha256::new();
        single256.update(full.as_slice());

        let mut chunked256 = Sha256::default();
        chunked256.update(&[][..]);
        chunked256.update(PtrByteSlice::from(&full[..500]));
        chunked256.update(PtrByteSlice::from(&full[500..1234]));
        chunked256.update_zeroes(4096 - 1234);
        chunked256.update_zeroes(0);
        assert_eq!(chunked256.finish(), single256.finish());

        let mut single512 = Sha512::new();
        single512.update(full.as_slice());

        let mut chunked512 = Sha512::default();
        chunked512.update(&[][..]);
        chunked512.update(PtrByteSlice::from(&full[..500]));
        chunked512.update(PtrByteSlice::from(&full[500..1234]));
        chunked512.update_zeroes(4096 - 1234);
        chunked512.update_zeroes(0);
        assert_eq!(chunked512.finish(), single512.finish());
    }
}
