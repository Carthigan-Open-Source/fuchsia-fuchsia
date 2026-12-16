// LZ4 Library
// Copyright (c) 2011-2020, Yann Collet
// All rights reserved.
// Copyright 2026 The Fuchsia Authors. All rights reserved.
//
// Derived from LZ4 (`//third_party/lz4/src/lib/lz4.c`) and adapted into a
// pure-Rust single-page compressor and decompressor for Zircon VM pages.
//
// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:
//
// * Redistributions of source code must retain the above copyright notice, this
//   list of conditions and the following disclaimer.
//
// * Redistributions in binary form must reproduce the above copyright notice, this
//   list of conditions and the following disclaimer in the documentation and/or
//   other materials provided with the distribution.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
// ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
// WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
// DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
// ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
// (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
// LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
// ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
// (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
// SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

//! Pure-Rust, 100% safe LZ4-style page compressor tailored for Zircon VM page compression.
//!
//! Unlike general-purpose LZ4, this codec only compresses single `PAGE_SIZE` pages into bounded
//! output buffers and only decompresses streams produced by the same running kernel instance. This
//! allows a compact internal block format with zero cross-binary compatibility overhead and a
//! small per-compressor hash table:
//!
//! - A compressed page is a sequence of `(literals, match)` entries:
//!   `[token: u8] [lit_ext?] [literals: lit_len] [offset: u16 NE] [match_ext?]`
//!   ending with a literal-only tail of at least `LAST_LITERALS` (8) bytes:
//!   `[token: u8] [lit_ext?] [literals: lit_len]`.
//! - `token` packs `min(lit_len, 15)` in the high nibble and `min(match_len - 4, 15)` in the low
//!   nibble.
//! - Extended lengths (present when a nibble is 15, encoding `extra = len - 15`) are loop-free:
//!   - `0..239`: 1 byte `[extra as u8]`
//!   - `239..4096`: 2 bytes `[239 + (extra >> 8), extra & 0xff]`
//!   - `4096..=u16::MAX`: 3 bytes `[255, (extra as u16).to_ne_bytes()]` (dead-code-eliminated
//!     whenever `PAGE_SIZE <= 4096`).
//! - Match offsets are native-endian `u16` values in `1..=PAGE_SIZE - LAST_LITERALS`.

#![no_std]
#![cfg_attr(not(test), forbid(unsafe_code))]

#[cfg(test)]
extern crate std;

pub use codec::{
    DecompressError, clamp_acceleration, compress_page, decompress_page, hash_table_size,
    is_zero_page, min_compressed_page_len,
};

#[forbid(unsafe_code)]
mod codec {
    use core::hint::cold_path;
    use core::mem::MaybeUninit;

    /// Error returned by [`decompress_page`] when the compressed input stream is malformed or
    /// truncated.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    pub struct DecompressError;

    const MIN_MATCH: usize = 4;
    const SKIP_TRIGGER: u32 = 6;
    const MAX_ACCELERATION: u32 = 65537;

    /// Reserve 8 trailing literal bytes (vs 5 in standard LZ4) so every match ends at
    /// `<= PAGE_SIZE - 8` and 8-byte unaligned wild-copies never overshoot.
    const LAST_LITERALS: usize = 8;
    const MF_LIMIT: usize = 12;

    const EXT_LEN_1B_MAX: usize = 239;
    const EXT_LEN_2B_MAX: usize = 4096;

    /// Fast-loop safety margin in the decompressor: guarantees >= 64 bytes of writable headroom in
    /// `out` for unaligned 16B/18B/32B wild-copies and RLE fills.
    const FASTLOOP_SAFE_DST: usize = 64;

    const HASH_MULT: u32 = 2654435761;

    /// Clamps `acceleration` to the valid range `1..=65537`.
    #[inline(always)]
    pub const fn clamp_acceleration(acceleration: u32) -> u32 {
        if acceleration < 1 {
            1
        } else if acceleration > MAX_ACCELERATION {
            MAX_ACCELERATION
        } else {
            acceleration
        }
    }

    /// Returns the direct-mapped hash table entry count for `page_size` (2048 entries / 4 KiB for
    /// 4 KiB pages; 4096 entries / 8 KiB for larger power-of-two pages up to 64 KiB).
    pub const fn hash_table_size(page_size: usize) -> usize {
        if page_size <= 4096 { 1 << 11 } else { 1 << 12 }
    }

    /// Returns the minimum possible compressed representation length for a `page_size`-byte page:
    /// 1 token + 1 seed literal + 2-byte offset + extended match length + 1 final token +
    /// `LAST_LITERALS` trailing bytes.
    pub const fn min_compressed_page_len(page_size: usize) -> usize {
        let min_ext_ml_bytes = if page_size <= EXT_LEN_2B_MAX { 2 } else { 3 };
        1 + 1 + 2 + min_ext_ml_bytes + 1 + LAST_LITERALS
    }

    #[inline(always)]
    fn read_u32<const PAGE_SIZE: usize>(src: &[u8; PAGE_SIZE], idx: usize) -> u32 {
        u32::from_ne_bytes(src[idx..idx + 4].try_into().unwrap())
    }

    #[inline(always)]
    fn read_u64<const PAGE_SIZE: usize>(src: &[u8; PAGE_SIZE], idx: usize) -> u64 {
        u64::from_ne_bytes(src[idx..idx + 8].try_into().unwrap())
    }

    #[inline(always)]
    fn hash4<const HASH_LOG: u32>(val: u32) -> usize {
        (val.wrapping_mul(HASH_MULT) >> (32 - HASH_LOG)) as usize
    }

    // Fixed-size array copy/store helpers use direct array assignment instead of `copy_from_slice`
    // or `write_copy_of_slice`, avoiding `core::ub_checks` pointer-overlap checks in hot loops
    // when compiled with debug assertions enabled.

    #[inline(always)]
    fn write_uninit2(dst: &mut [MaybeUninit<u8>], v: [u8; 2]) {
        let d: &mut [MaybeUninit<u8>; 2] = (&mut dst[..2]).try_into().unwrap();
        *d = [MaybeUninit::new(v[0]), MaybeUninit::new(v[1])];
    }

    #[inline(always)]
    fn write_uninit3(dst: &mut [MaybeUninit<u8>], v: [u8; 3]) {
        let d: &mut [MaybeUninit<u8>; 3] = (&mut dst[..3]).try_into().unwrap();
        *d = [MaybeUninit::new(v[0]), MaybeUninit::new(v[1]), MaybeUninit::new(v[2])];
    }

    #[inline(always)]
    fn write_uninit8(dst: &mut [MaybeUninit<u8>], src: &[u8]) {
        let s: [u8; 8] = src[..8].try_into().unwrap();
        let d: &mut [MaybeUninit<u8>; 8] = (&mut dst[..8]).try_into().unwrap();
        *d = [
            MaybeUninit::new(s[0]),
            MaybeUninit::new(s[1]),
            MaybeUninit::new(s[2]),
            MaybeUninit::new(s[3]),
            MaybeUninit::new(s[4]),
            MaybeUninit::new(s[5]),
            MaybeUninit::new(s[6]),
            MaybeUninit::new(s[7]),
        ];
    }

    #[inline(always)]
    fn store2(dst: &mut [u8], v: [u8; 2]) {
        *<&mut [u8; 2]>::try_from(&mut dst[..2]).unwrap() = v;
    }

    #[inline(always)]
    fn store8(dst: &mut [u8], v: [u8; 8]) {
        *<&mut [u8; 8]>::try_from(&mut dst[..8]).unwrap() = v;
    }

    #[inline(always)]
    fn copy16(dst: &mut [u8], src: &[u8]) {
        let a: [u8; 8] = src[0..8].try_into().unwrap();
        let b: [u8; 8] = src[8..16].try_into().unwrap();
        let d: &mut [u8; 16] = (&mut dst[..16]).try_into().unwrap();
        store8(&mut d[0..8], a);
        store8(&mut d[8..16], b);
    }

    #[inline(always)]
    fn copy18(dst: &mut [u8], src: &[u8]) {
        let a: [u8; 8] = src[0..8].try_into().unwrap();
        let b: [u8; 8] = src[8..16].try_into().unwrap();
        let c: [u8; 2] = src[16..18].try_into().unwrap();
        let d: &mut [u8; 18] = (&mut dst[..18]).try_into().unwrap();
        store8(&mut d[0..8], a);
        store8(&mut d[8..16], b);
        store2(&mut d[16..18], c);
    }

    #[inline(always)]
    fn copy32_chunks(dst: &mut [u8], src: &[u8]) {
        let dc = dst.as_chunks_mut::<32>().0;
        let sc = src.as_chunks::<32>().0;
        let n = dc.len().min(sc.len());
        for i in 0..n {
            let dc = &mut dc[i];
            let sc = &sc[i];
            let a: [u8; 8] = sc[0..8].try_into().unwrap();
            let b: [u8; 8] = sc[8..16].try_into().unwrap();
            let c: [u8; 8] = sc[16..24].try_into().unwrap();
            let d: [u8; 8] = sc[24..32].try_into().unwrap();
            store8(&mut dc[0..8], a);
            store8(&mut dc[8..16], b);
            store8(&mut dc[16..24], c);
            store8(&mut dc[24..32], d);
        }
    }

    #[inline(always)]
    fn fill_pattern_u64(target: &mut [u8], pattern: u64) {
        let bytes = pattern.to_ne_bytes();
        for chunk in target.as_chunks_mut::<32>().0 {
            store8(&mut chunk[0..8], bytes);
            store8(&mut chunk[8..16], bytes);
            store8(&mut chunk[16..24], bytes);
            store8(&mut chunk[24..32], bytes);
        }
    }

    /// Fast-reject zero-page detector. Probes three spread words before falling back to a full
    /// scan so non-zero pages pay only ~3 loads and zero pages avoid hashing and lock acquisition.
    #[inline(always)]
    pub fn is_zero_page<const PAGE_SIZE: usize>(src: &[u8; PAGE_SIZE]) -> bool {
        const {
            assert!(PAGE_SIZE.is_power_of_two() && PAGE_SIZE >= 4096 && PAGE_SIZE <= 65536);
        }
        let probe =
            read_u64(src, 0) | read_u64(src, PAGE_SIZE / 2) | read_u64(src, PAGE_SIZE - 8);
        if probe != 0 {
            return false;
        }
        is_zero_page_full(src)
    }

    #[cold]
    #[inline(never)]
    fn is_zero_page_full<const PAGE_SIZE: usize>(src: &[u8; PAGE_SIZE]) -> bool {
        for chunk in src.as_chunks::<32>().0 {
            let a = u64::from_ne_bytes(chunk[0..8].try_into().unwrap());
            let b = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
            let c = u64::from_ne_bytes(chunk[16..24].try_into().unwrap());
            let d = u64::from_ne_bytes(chunk[24..32].try_into().unwrap());
            if (a | b | c | d) != 0 {
                return false;
            }
        }
        true
    }

    #[inline(always)]
    fn ext_len_size<const PAGE_SIZE: usize>(extra: usize) -> usize {
        if extra < EXT_LEN_1B_MAX {
            1
        } else if PAGE_SIZE <= EXT_LEN_2B_MAX || extra < EXT_LEN_2B_MAX {
            2
        } else {
            3
        }
    }

    #[inline(always)]
    fn write_ext_len<const PAGE_SIZE: usize>(dst: &mut [MaybeUninit<u8>], extra: usize) -> usize {
        if extra < EXT_LEN_1B_MAX {
            dst[0] = MaybeUninit::new(extra as u8);
            1
        } else if PAGE_SIZE <= EXT_LEN_2B_MAX || extra < EXT_LEN_2B_MAX {
            let hi = (EXT_LEN_1B_MAX + (extra >> 8)) as u8;
            let lo = (extra & 0xff) as u8;
            write_uninit2(dst, [hi, lo]);
            2
        } else {
            cold_path();
            let bytes = (extra as u16).to_ne_bytes();
            write_uninit3(dst, [255, bytes[0], bytes[1]]);
            3
        }
    }

    /// Counts matching bytes between `src[ip..PAGE_SIZE - LAST_LITERALS]` and `src[m..]` using
    /// 64-bit XOR + CTZ.
    #[inline(always)]
    fn count_match<const PAGE_SIZE: usize>(src: &[u8; PAGE_SIZE], ip: usize, m: usize) -> usize {
        let match_limit = const { PAGE_SIZE - LAST_LITERALS };
        let a = &src[ip..match_limit];
        let b = &src[m..m + a.len()];
        if a.len() >= 8 {
            let diff = u64::from_ne_bytes(a[..8].try_into().unwrap())
                ^ u64::from_ne_bytes(b[..8].try_into().unwrap());
            if diff != 0 {
                return (diff.to_le().trailing_zeros() >> 3) as usize;
            }
        } else {
            let mut matched = 0usize;
            for (&x, &y) in a.iter().zip(b.iter()) {
                if x != y {
                    break;
                }
                matched += 1;
            }
            return matched;
        }

        let mut matched = 8usize;
        let (ac, ar) = a[8..].as_chunks::<8>();
        let (bc, br) = b[8..].as_chunks::<8>();
        for (x, y) in ac.iter().zip(bc.iter()) {
            let diff = u64::from_ne_bytes(*x) ^ u64::from_ne_bytes(*y);
            if diff != 0 {
                return matched + (diff.to_le().trailing_zeros() >> 3) as usize;
            }
            matched += 8;
        }
        for (&x, &y) in ar.iter().zip(br.iter()) {
            if x != y {
                break;
            }
            matched += 1;
        }
        matched
    }

    /// Compresses a single non-zero `PAGE_SIZE` page into `dst`.
    ///
    /// `PAGE_SIZE` must be a power of two in `4096..=65536` and `HASH_TABLE_SIZE` must equal
    /// [`hash_table_size(PAGE_SIZE)`][hash_table_size] (enforced at compile time). `acceleration`
    /// should be clamped via [`clamp_acceleration`].
    ///
    /// Returns `Some(size)` on success, or `None` if the compressed output would exceed
    /// `dst.len()`.
    ///
    /// # Safety-usable invariant
    ///
    /// Whenever `compress_page` returns `Some(size)`, `0 < size <= dst.len()` holds and every byte
    /// in `dst[..size]` has been initialized.
    pub fn compress_page<const PAGE_SIZE: usize, const HASH_TABLE_SIZE: usize>(
        table: &mut [u16; HASH_TABLE_SIZE],
        src: &[u8; PAGE_SIZE],
        dst: &mut [MaybeUninit<u8>],
        acceleration: u32,
    ) -> Option<usize> {
        const {
            assert!(PAGE_SIZE.is_power_of_two() && PAGE_SIZE >= 4096 && PAGE_SIZE <= 65536);
            assert!(HASH_TABLE_SIZE == hash_table_size(PAGE_SIZE));
            assert!(PAGE_SIZE - MF_LIMIT <= u16::MAX as usize);
        }

        let mf_limit_end = const { PAGE_SIZE - MF_LIMIT };
        let hash_log = const { HASH_TABLE_SIZE.trailing_zeros() };
        let hash_fn = |val: u32| -> usize {
            if hash_log == 11 { hash4::<11>(val) } else { hash4::<12>(val) }
        };

        let dst_len = dst.len();
        if dst_len < const { min_compressed_page_len(PAGE_SIZE) } {
            cold_path();
            return None;
        }
        let acc = clamp_acceleration(acceleration);
        table.fill(0);

        let mut anchor: usize = 0;
        let mut ip: usize = 1;
        let mut op: usize = 0;

        let mut cur_val = read_u32(src, 1);
        let mut forward_h = hash_fn(cur_val);

        'outer: loop {
            let mut forward_ip = ip;
            let mut step: usize = 1;
            let mut search_match_nb: u32 = acc << SKIP_TRIGGER;
            let mut m: usize;

            loop {
                let h = forward_h;
                let val = cur_val;
                ip = forward_ip;
                forward_ip = forward_ip.wrapping_add(step);
                step = (search_match_nb >> SKIP_TRIGGER) as usize;
                search_match_nb = search_match_nb.wrapping_add(1);

                if forward_ip > mf_limit_end {
                    break 'outer;
                }

                m = table[h] as usize;
                cur_val = read_u32(src, forward_ip);
                forward_h = hash_fn(cur_val);
                table[h] = ip as u16;

                if m < mf_limit_end && read_u32(src, m) == val {
                    break;
                }
            }

            // Extend the match backwards while staying within `anchor..` and `0..`.
            if ip < mf_limit_end {
                while ip > anchor && m > 0 && src[ip - 1] == src[m - 1] {
                    ip -= 1;
                    m -= 1;
                }
            }

            let lit_len = ip - anchor;
            let token_idx = op;
            let token_hi: u8;
            if lit_len < 15 {
                let needed = 1 + lit_len + (2 + 1 + LAST_LITERALS);
                let Some(seq_dst) = dst.get_mut(op..op + needed) else {
                    cold_path();
                    return None;
                };
                token_hi = (lit_len as u8) << 4;
                let lit_src = &src[anchor..];
                write_uninit8(&mut seq_dst[1..9], lit_src);
                if lit_len > 8 {
                    write_uninit8(&mut seq_dst[9..17], &lit_src[8..]);
                }
                op += 1 + lit_len;
            } else {
                cold_path();
                let extra_lit = lit_len - 15;
                let extra_lit_bytes = ext_len_size::<PAGE_SIZE>(extra_lit);
                let needed = 1 + extra_lit_bytes + lit_len + (2 + 1 + LAST_LITERALS);
                let seq_dst = dst.get_mut(op..op + needed)?;
                let n = write_ext_len::<PAGE_SIZE>(&mut seq_dst[1..], extra_lit);
                let lit_dst_off = 1 + n;
                let lit_dst = &mut seq_dst[lit_dst_off..];
                let lit_src = &src[anchor..];
                let n16 = (lit_len + 15) & !15;
                if let (Some(ds), Some(ss)) = (lit_dst.get_mut(..n16), lit_src.get(..n16)) {
                    let dc = ds.as_chunks_mut::<16>().0;
                    let sc = ss.as_chunks::<16>().0;
                    let n = dc.len().min(sc.len());
                    for i in 0..n {
                        write_uninit8(&mut dc[i][0..8], &sc[i][0..8]);
                        write_uninit8(&mut dc[i][8..16], &sc[i][8..16]);
                    }
                } else {
                    lit_dst[..lit_len].write_copy_of_slice(&lit_src[..lit_len]);
                }
                token_hi = 15u8 << 4;
                op += lit_dst_off + lit_len;
            }

            let mut cur_token_idx = token_idx;
            let mut cur_token_hi = token_hi;
            loop {
                let offset = (ip - m) as u16;
                write_uninit2(&mut dst[op..], offset.to_ne_bytes());
                op += 2;

                let match_code = count_match(src, ip + MIN_MATCH, m + MIN_MATCH);
                ip += match_code + MIN_MATCH;

                if match_code >= 15 {
                    let extra = match_code - 15;
                    let ext_sz = ext_len_size::<PAGE_SIZE>(extra);
                    if op + ext_sz + (1 + LAST_LITERALS) > dst_len {
                        cold_path();
                        return None;
                    }
                    dst[cur_token_idx] = MaybeUninit::new(cur_token_hi | 15);
                    op += write_ext_len::<PAGE_SIZE>(&mut dst[op..], extra);
                } else {
                    if op + (1 + LAST_LITERALS) > dst_len {
                        cold_path();
                        return None;
                    }
                    dst[cur_token_idx] = MaybeUninit::new(cur_token_hi | (match_code as u8));
                }

                anchor = ip;
                if ip >= mf_limit_end {
                    break 'outer;
                }

                // Populate the hash table with a position 2 bytes before the match end.
                let h_prev = hash_fn(read_u32(src, ip - 2));
                table[h_prev] = (ip - 2) as u16;

                // Check for an immediate consecutive match starting at `ip` (zero literals).
                let val_ip = read_u32(src, ip);
                let h_next = hash_fn(val_ip);
                m = table[h_next] as usize;
                table[h_next] = ip as u16;
                if m < mf_limit_end && read_u32(src, m) == val_ip {
                    cur_token_idx = op;
                    cur_token_hi = 0;
                    op += 1;
                    if op + (2 + 1 + LAST_LITERALS) > dst_len {
                        cold_path();
                        return None;
                    }
                    continue;
                }

                ip += 1;
                cur_val = read_u32(src, ip);
                forward_h = hash_fn(cur_val);
                break;
            }
        }

        // Emit the final literal-only tail covering `src[anchor..PAGE_SIZE]`.
        let last_run = PAGE_SIZE - anchor;
        let extra_last_bytes = if last_run >= 15 {
            ext_len_size::<PAGE_SIZE>(last_run - 15)
        } else {
            0
        };
        if op + 1 + extra_last_bytes + last_run > dst_len {
            cold_path();
            return None;
        }

        if last_run >= 15 {
            dst[op] = MaybeUninit::new(15 << 4);
            op += 1;
            op += write_ext_len::<PAGE_SIZE>(&mut dst[op..], last_run - 15);
        } else {
            dst[op] = MaybeUninit::new((last_run as u8) << 4);
            op += 1;
        }

        dst[op..op + last_run].write_copy_of_slice(&src[anchor..PAGE_SIZE]);
        Some(op + last_run)
    }

    #[inline(always)]
    fn read_ext_len<const PAGE_SIZE: usize>(s: &mut &[u8]) -> Result<usize, DecompressError> {
        let Some((&b, rest)) = s.split_first() else {
            cold_path();
            return Err(DecompressError);
        };
        let b = b as usize;
        if b < EXT_LEN_1B_MAX {
            *s = rest;
            Ok(b)
        } else if PAGE_SIZE <= EXT_LEN_2B_MAX || b < 255 {
            let Some((&lo, rest2)) = rest.split_first() else {
                cold_path();
                return Err(DecompressError);
            };
            *s = rest2;
            Ok(((b - EXT_LEN_1B_MAX) << 8) | (lo as usize))
        } else {
            cold_path();
            let Some((hi_lo, rest2)) = rest.split_at_checked(2) else {
                return Err(DecompressError);
            };
            *s = rest2;
            Ok(u16::from_ne_bytes(hi_lo.try_into().unwrap()) as usize)
        }
    }

    /// Copies a match with `1 <= offset < 16` in the fast loop where
    /// `op + match_len <= PAGE_SIZE - FASTLOOP_SAFE_DST`.
    #[inline(always)]
    fn copy_small_offset_fast<const PAGE_SIZE: usize>(
        out: &mut [u8; PAGE_SIZE],
        op: usize,
        match_len: usize,
        offset: usize,
    ) {
        let m = op - offset;
        if offset == 1 {
            let b = out[m];
            let v = (b as u64).wrapping_mul(0x0101_0101_0101_0101);
            let n32 = (match_len + 31) & !31;
            fill_pattern_u64(&mut out[op..op + n32], v);
        } else if offset >= 8 {
            if offset == 8 {
                let v = u64::from_ne_bytes(out[m..m + 8].try_into().unwrap());
                let n32 = (match_len + 31) & !31;
                fill_pattern_u64(&mut out[op..op + n32], v);
            } else {
                let n8 = (match_len + 7) & !7;
                let win = &mut out[m..op + n8];
                let mut k = 0usize;
                while k < match_len {
                    let c: [u8; 8] = win[k..k + 8].try_into().unwrap();
                    store8(&mut win[k + offset..], c);
                    k += 8;
                }
            }
        } else if offset == 2 {
            let w = u16::from_ne_bytes(out[m..m + 2].try_into().unwrap());
            let v = (w as u64).wrapping_mul(0x0001_0001_0001_0001);
            let n32 = (match_len + 31) & !31;
            fill_pattern_u64(&mut out[op..op + n32], v);
        } else if offset == 4 {
            let q = u32::from_ne_bytes(out[m..m + 4].try_into().unwrap()) as u64;
            let v = q | (q << 32);
            let n32 = (match_len + 31) & !31;
            fill_pattern_u64(&mut out[op..op + n32], v);
        } else {
            cold_path();
            // Seed a multiple of `offset` that is >= 8 bytes, then widen with 8-byte copies.
            // `op + match_len + 16 <= PAGE_SIZE - 48` leaves headroom for both seeding (`stride <=
            // 14`) and the final 8-byte wild-store (`d < offset + match_len` => `d + 8 <=
            // offset + match_len + 7`).
            let stride = match offset {
                3 => 9,
                5 => 10,
                6 => 12,
                7 => 14,
                _ => unreachable!(),
            };
            let win = &mut out[m..op + match_len + 16];
            for i in 0..stride {
                win[offset + i] = win[i];
            }
            let mut d = offset + stride;
            let end = offset + match_len;
            while d < end {
                let s_idx = d - stride;
                let c: [u8; 8] = win[s_idx..s_idx + 8].try_into().unwrap();
                store8(&mut win[d..], c);
                d += 8;
            }
        }
    }

    /// Copies a match in the cold tail handler where `op + match_len <= PAGE_SIZE - LAST_LITERALS`.
    #[inline(always)]
    fn copy_match_tail<const PAGE_SIZE: usize>(
        out: &mut [u8; PAGE_SIZE],
        op: usize,
        offset: usize,
        match_len: usize,
    ) {
        let match_limit = const { PAGE_SIZE - LAST_LITERALS };
        let match_end = op + match_len;
        assert!(offset != 0 && offset <= op && match_end <= match_limit);
        let m = op - offset;
        if offset == 1 {
            let b = out[m];
            out[op..match_end].fill(b);
        } else if offset == 2 {
            let w = u16::from_ne_bytes(out[m..m + 2].try_into().unwrap());
            let v = (w as u64).wrapping_mul(0x0001_0001_0001_0001).to_ne_bytes();
            let n8 = (match_len + 7) & !7;
            for c in out[op..op + n8].as_chunks_mut::<8>().0 {
                *c = v;
            }
        } else if offset == 4 {
            let q = u32::from_ne_bytes(out[m..m + 4].try_into().unwrap()) as u64;
            let v = (q | (q << 32)).to_ne_bytes();
            let n8 = (match_len + 7) & !7;
            for c in out[op..op + n8].as_chunks_mut::<8>().0 {
                *c = v;
            }
        } else if offset == 8 {
            let v: [u8; 8] = out[m..m + 8].try_into().unwrap();
            let n8 = (match_len + 7) & !7;
            for c in out[op..op + n8].as_chunks_mut::<8>().0 {
                *c = v;
            }
        } else if offset > 8 {
            if offset >= match_len {
                out.copy_within(m..m + match_len, op);
            } else {
                let n8 = (match_len + 7) & !7;
                let win = &mut out[m..op + n8];
                let mut k = 0usize;
                while k < match_len {
                    let c: [u8; 8] = win[k..k + 8].try_into().unwrap();
                    store8(&mut win[k + offset..], c);
                    k += 8;
                }
            }
        } else {
            for i in 0..match_len {
                out[op + i] = out[m + i];
            }
        }
    }

    /// Cold tail handler entered once per page near the end of `src` or `out`, starting from an
    /// already-decoded `(token, lit_len)`. Returns `Err(DecompressError)` on any malformed stream.
    #[cold]
    #[inline(never)]
    fn finish_from_literal<const PAGE_SIZE: usize>(
        mut s: &[u8],
        out: &mut [u8; PAGE_SIZE],
        mut op: usize,
        mut token: usize,
        mut lit_len: usize,
    ) -> Result<(), DecompressError> {
        let match_limit = const { PAGE_SIZE - LAST_LITERALS };
        loop {
            if lit_len > s.len() || lit_len > PAGE_SIZE - op {
                return Err(DecompressError);
            }
            let (lits, rest) = s.split_at(lit_len);
            out[op..op + lit_len].copy_from_slice(lits);
            s = rest;
            op += lit_len;
            if s.is_empty() {
                if op == PAGE_SIZE && (token & 0x0f) == 0 {
                    return Ok(());
                }
                return Err(DecompressError);
            }
            let Some((off_bytes, rest)) = s.split_at_checked(2) else {
                return Err(DecompressError);
            };
            let offset = u16::from_ne_bytes(off_bytes.try_into().unwrap()) as usize;
            s = rest;
            if offset == 0 || offset > op {
                return Err(DecompressError);
            }
            let ml_nibble = token & 0x0f;
            let mut match_len = ml_nibble + MIN_MATCH;
            if ml_nibble == 15 {
                match_len += read_ext_len::<PAGE_SIZE>(&mut s)?;
            }
            if match_len > match_limit.saturating_sub(op) {
                return Err(DecompressError);
            }
            copy_match_tail(out, op, offset, match_len);
            op += match_len;
            let Some((&tok, rest)) = s.split_first() else {
                return Err(DecompressError);
            };
            token = tok as usize;
            s = rest;
            lit_len = token >> 4;
            if lit_len == 15 {
                lit_len += read_ext_len::<PAGE_SIZE>(&mut s)?;
            }
        }
    }

    /// Cold tail handler entered when a match reaches within `FASTLOOP_SAFE_DST` bytes of
    /// `PAGE_SIZE`.
    #[cold]
    #[inline(never)]
    fn finish_from_match<const PAGE_SIZE: usize>(
        mut s: &[u8],
        out: &mut [u8; PAGE_SIZE],
        mut op: usize,
        offset: usize,
        match_len: usize,
    ) -> Result<(), DecompressError> {
        let match_limit = const { PAGE_SIZE - LAST_LITERALS };
        if offset == 0 || offset > op || match_len > match_limit.saturating_sub(op) {
            return Err(DecompressError);
        }
        copy_match_tail(out, op, offset, match_len);
        op += match_len;
        let Some((&tok, rest)) = s.split_first() else {
            return Err(DecompressError);
        };
        let token = tok as usize;
        s = rest;
        let mut lit_len = token >> 4;
        if lit_len == 15 {
            lit_len += read_ext_len::<PAGE_SIZE>(&mut s)?;
        }
        finish_from_literal(s, out, op, token, lit_len)
    }

    /// Decompresses `src` into all `PAGE_SIZE` bytes of `dst` and returns the initialized slice.
    ///
    /// Returns `Err(DecompressError)` on any malformed or truncated input without panicking.
    ///
    /// # Safety-usable invariant
    ///
    /// Whenever `decompress_page` returns `Ok(_)`, all `PAGE_SIZE` bytes of `dst` have been
    /// initialized.
    pub fn decompress_page<'a, const PAGE_SIZE: usize>(
        src: &[u8],
        dst: &'a mut [MaybeUninit<u8>; PAGE_SIZE],
    ) -> Result<&'a mut [u8; PAGE_SIZE], DecompressError> {
        const {
            assert!(PAGE_SIZE.is_power_of_two() && PAGE_SIZE >= 4096 && PAGE_SIZE <= 65536);
            assert!(PAGE_SIZE > FASTLOOP_SAFE_DST);
        }

        if src.is_empty() {
            cold_path();
            return Err(DecompressError);
        }

        // Initialize `dst` upfront into `&mut [u8; PAGE_SIZE]` (compiles to a single `memset`).
        // This lets every match copy read back previously decoded bytes safely in registers
        // without `unsafe` and proves at the type level that all `PAGE_SIZE` bytes are initialized.
        let out: &mut [u8; PAGE_SIZE] =
            dst.write_copy_of_slice(&[0u8; PAGE_SIZE]).try_into().unwrap();

        let fast_dst_limit = const { PAGE_SIZE - FASTLOOP_SAFE_DST };
        let lit_fast_limit = const { PAGE_SIZE - 32 };
        let mut s = src;
        let mut op: usize = 0;

        'fast: loop {
            // Re-assert the loop invariant `op <= PAGE_SIZE - FASTLOOP_SAFE_DST` so LLVM proves
            // subsequent `op + k` slices cannot overflow or exceed `PAGE_SIZE`.
            if op > fast_dst_limit {
                unreachable!();
            }
            let Some((&tok, rest)) = s.split_first() else {
                cold_path();
                return Err(DecompressError);
            };
            let token = tok as usize;
            s = rest;

            let mut lit_len = token >> 4;
            if lit_len < 15 {
                if s.len() < 17 {
                    cold_path();
                    finish_from_literal(s, out, op, token, lit_len)?;
                    return Ok(out);
                }
                copy16(&mut out[op..op + 16], &s[..16]);
                s = &s[lit_len..];
                op += lit_len;
            } else {
                cold_path();
                lit_len += read_ext_len::<PAGE_SIZE>(&mut s)?;
                if lit_len > lit_fast_limit - op || lit_len > s.len().saturating_sub(32) {
                    finish_from_literal(s, out, op, token, lit_len)?;
                    return Ok(out);
                }
                let n32 = (lit_len + 31) & !31;
                copy32_chunks(&mut out[op..op + n32], &s[..n32]);
                s = &s[lit_len..];
                op += lit_len;
            }

            let offset = u16::from_ne_bytes(s[..2].try_into().unwrap()) as usize;
            s = &s[2..];

            let ml_nibble = token & 0x0f;
            let match_len = if ml_nibble < 15 {
                let ml = ml_nibble + MIN_MATCH;
                if offset >= 18 && offset <= op {
                    let next_op = op + ml;
                    if next_op <= fast_dst_limit {
                        let (prev, dst_rest) = out.split_at_mut(op);
                        copy18(&mut dst_rest[..18], &prev[prev.len() - offset..][..18]);
                        op = next_op;
                        continue 'fast;
                    }
                } else if offset == 8 && offset <= op {
                    let next_op = op + ml;
                    if next_op <= fast_dst_limit {
                        // Fast register-backed repeat for 8-byte stride (common in pointer tables
                        // and page tables), avoiding overlapping store-to-load forwarding stalls.
                        // Load as `u64` to prevent SROA splitting `[v[0], v[1]]` into narrow ops.
                        let v = u64::from_le_bytes(out[op - 8..op].try_into().unwrap());
                        let d: &mut [u8; 18] = (&mut out[op..op + 18]).try_into().unwrap();
                        store8(&mut d[0..8], v.to_le_bytes());
                        store8(&mut d[8..16], v.to_le_bytes());
                        store2(&mut d[16..18], (v as u16).to_le_bytes());
                        op = next_op;
                        continue 'fast;
                    }
                }
                ml
            } else {
                cold_path();
                let ml = (15 + MIN_MATCH) + read_ext_len::<PAGE_SIZE>(&mut s)?;
                if s.is_empty() {
                    cold_path();
                    return Err(DecompressError);
                }
                ml
            };

            if offset == 0 || offset > op {
                cold_path();
                return Err(DecompressError);
            }
            let next_op = op + match_len;
            if op > fast_dst_limit || next_op > fast_dst_limit {
                cold_path();
                finish_from_match(s, out, op, offset, match_len)?;
                return Ok(out);
            }

            if offset >= 16 {
                let n32 = (match_len + 31) & !31;
                if offset >= n32 {
                    let (prev, dst_rest) = out.split_at_mut(op);
                    let m_start = prev.len() - offset;
                    copy32_chunks(&mut dst_rest[..n32], &prev[m_start..m_start + n32]);
                } else {
                    let m = op - offset;
                    let win = &mut out[m..op + n32];
                    let mut k = 0usize;
                    while k < match_len {
                        let c0: [u8; 8] = win[k..k + 8].try_into().unwrap();
                        let c1: [u8; 8] = win[k + 8..k + 16].try_into().unwrap();
                        let d = k + offset;
                        store8(&mut win[d..], c0);
                        store8(&mut win[d + 8..], c1);
                        k += 16;
                    }
                }
            } else {
                copy_small_offset_fast(out, op, match_len, offset);
            }
            op = next_op;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::MaybeUninit;
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    fn encode_ext_len(out: &mut Vec<u8>, page_size: usize, extra: usize) {
        if extra < 239 {
            out.push(extra as u8);
        } else if page_size <= 4096 || extra < 4096 {
            out.push((239 + (extra >> 8)) as u8);
            out.push((extra & 0xff) as u8);
        } else {
            out.push(255);
            out.extend_from_slice(&(extra as u16).to_ne_bytes());
        }
    }

    fn synth_single_match<const PAGE_SIZE: usize>(
        lit_prefix: &[u8],
        offset: usize,
        match_len: usize,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut expected = vec![0u8; PAGE_SIZE];
        expected[..lit_prefix.len()].copy_from_slice(lit_prefix);
        let op0 = lit_prefix.len();
        for i in 0..match_len {
            expected[op0 + i] = expected[op0 - offset + i];
        }
        let tail_start = op0 + match_len;
        let tail_len = PAGE_SIZE - tail_start;
        for i in 0..tail_len {
            expected[tail_start + i] = ((i.wrapping_mul(37) ^ 0xa5) & 0xff) as u8;
        }

        let mut stream = Vec::new();
        let lit_nib = lit_prefix.len().min(15) as u8;
        let ml_code = match_len - 4;
        let ml_nib = ml_code.min(15) as u8;
        stream.push((lit_nib << 4) | ml_nib);
        if lit_prefix.len() >= 15 {
            encode_ext_len(&mut stream, PAGE_SIZE, lit_prefix.len() - 15);
        }
        stream.extend_from_slice(lit_prefix);
        stream.extend_from_slice(&(offset as u16).to_ne_bytes());
        if ml_code >= 15 {
            encode_ext_len(&mut stream, PAGE_SIZE, ml_code - 15);
        }
        let tail_nib = tail_len.min(15) as u8;
        stream.push(tail_nib << 4);
        if tail_len >= 15 {
            encode_ext_len(&mut stream, PAGE_SIZE, tail_len - 15);
        }
        stream.extend_from_slice(&expected[tail_start..]);
        (stream, expected)
    }

    fn verify_page_size<const PAGE_SIZE: usize, const HASH_TABLE_SIZE: usize>() {
        let mut table = Box::new([0u16; HASH_TABLE_SIZE]);
        let mut dst = vec![MaybeUninit::<u8>::uninit(); PAGE_SIZE + 64];
        let mut out = Box::new([MaybeUninit::<u8>::uninit(); PAGE_SIZE]);

        // Zero-page detection across spread offsets.
        let mut z = Box::new([0u8; PAGE_SIZE]);
        assert!(is_zero_page(&z));
        for i in (0..PAGE_SIZE).step_by(if PAGE_SIZE > 4096 { 17 } else { 1 }) {
            z[i] = 1;
            assert!(!is_zero_page(&z));
            z[i] = 0;
        }

        // Exhaustive synthetic (offset, match_len) matrix covering fast path and tail boundary.
        let prefix_base: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(29).wrapping_add(3)).collect();
        for offset in 1..=32usize {
            for match_len in 4..=64usize {
                let lit_len = offset.max(32);
                let (stream, expected) =
                    synth_single_match::<PAGE_SIZE>(&prefix_base[..lit_len], offset, match_len);
                out.fill(MaybeUninit::new(0xaa));
                let dec = decompress_page(&stream, &mut out).expect("valid synthetic stream");
                assert_eq!(dec.as_slice(), expected.as_slice());

                let tail_op = PAGE_SIZE - 8 - match_len;
                let mut long_prefix = vec![0u8; tail_op];
                for (i, b) in long_prefix.iter_mut().enumerate() {
                    *b = ((i.wrapping_mul(13) ^ (i >> 3)) & 0xff) as u8;
                }
                let (stream, expected) =
                    synth_single_match::<PAGE_SIZE>(&long_prefix, offset, match_len);
                out.fill(MaybeUninit::new(0xaa));
                let dec = decompress_page(&stream, &mut out).expect("valid tail synthetic stream");
                assert_eq!(dec.as_slice(), expected.as_slice());
            }
        }

        // Extended-length encoding inflection points for literals and matches.
        let lit_inflections: &[usize] =
            if PAGE_SIZE >= 8192 { &[14, 15, 253, 254, 4110, 4111] } else { &[14, 15, 253, 254] };
        for &lit_len in lit_inflections {
            let prefix: Vec<u8> =
                (0..lit_len).map(|i| (i.wrapping_mul(19).wrapping_add(5) & 0xff) as u8).collect();
            let (stream, expected) = synth_single_match::<PAGE_SIZE>(&prefix, 8, 24);
            out.fill(MaybeUninit::new(0xaa));
            let dec = decompress_page(&stream, &mut out).expect("valid lit inflection stream");
            assert_eq!(dec.as_slice(), expected.as_slice());
        }
        let ml_inflections: &[usize] =
            if PAGE_SIZE >= 8192 { &[18, 19, 257, 258, 4114, 4115] } else { &[18, 19, 257, 258] };
        for &match_len in ml_inflections {
            let (stream, expected) =
                synth_single_match::<PAGE_SIZE>(&prefix_base[..32], 8, match_len);
            out.fill(MaybeUninit::new(0xaa));
            let dec = decompress_page(&stream, &mut out).expect("valid match inflection stream");
            assert_eq!(dec.as_slice(), expected.as_slice());
        }

        // Round-trip periodic patterns and exact capacity sentinels.
        let min_len = min_compressed_page_len(PAGE_SIZE);
        let mut src = Box::new([0u8; PAGE_SIZE]);
        for period in [
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            8,
            9,
            10,
            11,
            12,
            13,
            14,
            15,
            16,
            17,
            18,
            19,
            20,
            31,
            32,
            63,
            64,
            255,
            256,
            257,
            1024,
            PAGE_SIZE - 16,
        ] {
            for (i, b) in src.iter_mut().enumerate() {
                *b = ((i % period).wrapping_mul(41).wrapping_add(7)) as u8 | 1;
            }
            for acc in [0u32, 1, 11, 65537, u32::MAX] {
                if let Some(sz) = compress_page(&mut table, &src, &mut dst[..PAGE_SIZE], acc) {
                    assert!(sz >= min_len);
                    // SAFETY: By `compress_page`'s `# Safety-usable invariant`, `dst[..sz]` is
                    // fully initialized.
                    let comp = unsafe { dst[..sz].assume_init_ref() };
                    out.fill(MaybeUninit::new(0xaa));
                    let dec = decompress_page(comp, &mut out).expect("valid compressed page");
                    assert_eq!(dec.as_slice(), src.as_slice());

                    dst.fill(MaybeUninit::new(0xee));
                    assert_eq!(compress_page(&mut table, &src, &mut dst[..sz], acc), Some(sz));
                    // SAFETY: `dst` was filled with `0xee` and only `..sz` was passed.
                    assert!(unsafe { dst[sz..].assume_init_ref() }.iter().all(|&x| x == 0xee));
                    if sz > min_len {
                        dst.fill(MaybeUninit::new(0xee));
                        assert_eq!(compress_page(&mut table, &src, &mut dst[..sz - 1], acc), None);
                        // SAFETY: `dst` was filled with `0xee` and only `..sz - 1` was passed.
                        assert!(
                            unsafe { dst[sz - 1..].assume_init_ref() }.iter().all(|&x| x == 0xee)
                        );
                    }
                }
            }
        }

        // Consecutive zero-literal matches (blocks A, B, A, B, A, B, ...) and exact capacity
        // boundary.
        let mut rng: u64 = 0xdead_beef_cafe_babe ^ (PAGE_SIZE as u64);
        let mut next = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let block_a: Vec<u8> = (0..16).map(|_| (next() & 0xff) as u8 | 1).collect();
        let block_b: Vec<u8> = (0..16).map(|_| (next() & 0xff) as u8 | 1).collect();
        let block_c: Vec<u8> = (0..16).map(|_| (next() & 0xff) as u8 | 1).collect();
        // Lay out [A, B, C, B, A, C, A, B, ...] so consecutive matches have different offsets.
        let blocks = [&block_a, &block_b, &block_c];
        let order = [0, 1, 2, 1, 0, 2, 0, 2, 1, 0, 1, 2];
        for chunk_idx in 0..(PAGE_SIZE / 16) {
            let blk = blocks[order[chunk_idx % order.len()]];
            src[chunk_idx * 16..(chunk_idx + 1) * 16].copy_from_slice(blk);
        }
        let sz = compress_page(&mut table, &src, &mut dst[..PAGE_SIZE], 1)
            .expect("consecutive-match page must compress");
        // SAFETY: By `compress_page`'s `# Safety-usable invariant`, `dst[..sz]` is initialized.
        let comp = unsafe { dst[..sz].assume_init_ref() };
        out.fill(MaybeUninit::new(0xaa));
        assert_eq!(decompress_page(comp, &mut out).unwrap().as_slice(), src.as_slice());
        assert_eq!(compress_page(&mut table, &src, &mut dst[..sz], 1), Some(sz));
        assert_eq!(compress_page(&mut table, &src, &mut dst[..sz - 1], 1), None);

        // Fully incompressible high-entropy page fails at `PAGE_SIZE`, round-trips with headroom.
        for b in src.iter_mut() {
            *b = (next() & 0xff) as u8;
        }
        assert_eq!(compress_page(&mut table, &src, &mut dst[..PAGE_SIZE], 1), None);
        let big_sz = compress_page(&mut table, &src, &mut dst[..PAGE_SIZE + 16], 1)
            .expect("incompressible page must fit with header headroom");
        // SAFETY: By `compress_page`'s `# Safety-usable invariant`, `dst[..big_sz]` is initialized.
        let big_comp = unsafe { dst[..big_sz].assume_init_ref() };
        out.fill(MaybeUninit::new(0xaa));
        assert_eq!(decompress_page(big_comp, &mut out).unwrap().as_slice(), src.as_slice());

        // Adversarial repeated-byte streams must return `Err(DecompressError)` without panicking.
        for len in 0..=32 {
            let mut buf = vec![0u8; len];
            for fill in [0x00u8, 0xff, 0x0f, 0xf0, 0x11, 0xef, 0xfe] {
                buf.fill(fill);
                assert_eq!(
                    decompress_page(&buf, &mut out),
                    Err(DecompressError),
                    "malformed stream (len={len}, fill={fill:#x}) must fail"
                );
            }
        }

        // Targeted malformed streams: empty, zero/oob offset, match past `PAGE_SIZE - 8`, trailing
        // bytes, non-zero final token low nibble, short EOF, truncated offset/ext_len, `b == 255`
        // on 4 KiB pages.
        assert_eq!(decompress_page(&[], &mut out), Err(DecompressError));

        // Valid single-match stream to mutate for targeted corruption tests.
        let (valid_single, _) = synth_single_match::<PAGE_SIZE>(&prefix_base[..32], 8, 24);
        // Trailing byte after exact `PAGE_SIZE` decode.
        let mut with_trailing = valid_single.clone();
        with_trailing.push(0x00);
        assert_eq!(decompress_page(&with_trailing, &mut out), Err(DecompressError));

        // Non-zero low nibble on the final literal-only token.
        let mut bad_final_tok = Vec::new();
        bad_final_tok.push((15u8 << 4) | 1);
        encode_ext_len(&mut bad_final_tok, PAGE_SIZE, PAGE_SIZE - 15);
        bad_final_tok.extend(core::iter::repeat_n(0x42u8, PAGE_SIZE));
        assert_eq!(decompress_page(&bad_final_tok, &mut out), Err(DecompressError));

        // Literal-only stream decoding to `PAGE_SIZE - 1` bytes (short EOF).
        let mut short_eof = Vec::new();
        short_eof.push(15u8 << 4);
        encode_ext_len(&mut short_eof, PAGE_SIZE, PAGE_SIZE - 1 - 15);
        short_eof.extend(core::iter::repeat_n(0x42u8, PAGE_SIZE - 1));
        assert_eq!(decompress_page(&short_eof, &mut out), Err(DecompressError));

        // `offset == 0` in fast loop and tail.
        let mut zero_off = vec![0x40, 1, 2, 3, 4, 0, 0, 0x80];
        zero_off.extend_from_slice(&[0u8; 24]);
        assert_eq!(decompress_page(&zero_off, &mut out), Err(DecompressError));
        let mut zero_off_tail = vec![0x40, 1, 2, 3, 4, 0, 0];
        assert_eq!(decompress_page(&zero_off_tail, &mut out), Err(DecompressError));
        zero_off_tail.push(0x00);
        assert_eq!(decompress_page(&zero_off_tail, &mut out), Err(DecompressError));

        // `offset > op` in fast loop and tail.
        let mut oob_off = vec![0x40, 1, 2, 3, 4];
        oob_off.extend_from_slice(&5u16.to_ne_bytes());
        oob_off.extend_from_slice(&[0u8; 24]);
        assert_eq!(decompress_page(&oob_off, &mut out), Err(DecompressError));
        let mut oob_off_tail = vec![0x40, 1, 2, 3, 4];
        oob_off_tail.extend_from_slice(&5u16.to_ne_bytes());
        assert_eq!(decompress_page(&oob_off_tail, &mut out), Err(DecompressError));

        // Match crossing `PAGE_SIZE - LAST_LITERALS` (ending at `PAGE_SIZE - 7`).
        let (bad_match_limit, _) =
            synth_single_match::<PAGE_SIZE>(&prefix_base[..32], 8, PAGE_SIZE - 32 - 7);
        assert_eq!(decompress_page(&bad_match_limit, &mut out), Err(DecompressError));

        // Truncated 1/2/3-byte extended lengths and truncated 2-byte match offset.
        assert_eq!(decompress_page(&[0xf0], &mut out), Err(DecompressError));
        assert_eq!(decompress_page(&[0xf0, 239], &mut out), Err(DecompressError));
        assert_eq!(decompress_page(&[0xf0, 255, 0x10], &mut out), Err(DecompressError));
        assert_eq!(decompress_page(&[0x10, 0xaa, 0x01], &mut out), Err(DecompressError));

        // `b == 255` in extended length on 4 KiB pages must be rejected cleanly.
        if PAGE_SIZE == 4096 {
            let mut b255 = vec![0xf0, 255, 0x00];
            b255.extend(core::iter::repeat_n(0x42u8, PAGE_SIZE));
            assert_eq!(decompress_page(&b255, &mut out), Err(DecompressError));
        }

        // Truncated prefixes of a real compressed stream must all fail cleanly.
        for (i, b) in src.iter_mut().enumerate() {
            *b = if (i / 23) % 3 == 0 { 0 } else { (next() & 0xff) as u8 };
        }
        if let Some(sz) = compress_page(&mut table, &src, &mut dst[..PAGE_SIZE], 1) {
            // SAFETY: By `compress_page`'s `# Safety-usable invariant`, `dst[..sz]` is
            // initialized.
            let valid = unsafe { dst[..sz].assume_init_ref() }.to_vec();
            let step = (valid.len() / 64).max(1);
            for trunc in (0..valid.len()).step_by(step) {
                assert_eq!(
                    decompress_page(&valid[..trunc], &mut out),
                    Err(DecompressError),
                    "truncated stream of len {trunc}/{} must fail",
                    valid.len()
                );
            }
        }
    }

    #[test]
    fn page_size_4k() {
        verify_page_size::<4096, { hash_table_size(4096) }>();
    }

    #[test]
    fn page_size_8k() {
        verify_page_size::<8192, { hash_table_size(8192) }>();
    }

    #[test]
    fn page_size_16k() {
        verify_page_size::<16384, { hash_table_size(16384) }>();
    }

    #[test]
    fn page_size_32k() {
        verify_page_size::<32768, { hash_table_size(32768) }>();
    }

    #[test]
    fn page_size_64k() {
        verify_page_size::<65536, { hash_table_size(65536) }>();
    }
}
