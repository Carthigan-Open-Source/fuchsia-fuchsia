// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bit_vec::BitVec;
use fprint::TypeFingerprint;
use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Serialize};
use static_assertions::{assert_cfg, const_assert_eq};
use std::ops::Range;
use zerocopy::IntoBytes as _;

/// Maximum byte length stored inline inside `BitmapV65` without a heap allocation (176 bits,
/// i.e., 704 KiB at a 4 KiB block size). Fits within the same 24-byte footprint as
/// `(Box<[u8]>, u8)`.
const MAX_INLINE_BYTES: usize = 22;

/// A compact fixed-size bitmap stored inline for up to 176 bits (22 bytes) and on the heap as
/// `Box<[u8]>` for larger extents.
///
/// On disk, it serializes as raw bytes (via `zerocopy_serialization`) plus `unused_bits: u8`
/// (`0..=7`), so serialized size depends only on bit length (never bit values) and
/// serialization/deserialization avoid extra buffer copies or reallocations.
///
/// Bit `i` is stored at `bytes[i / 8]` bit `i % 8` (LSB-first). Unused trailing bits in the last
/// active byte (`len..bytes.len() * 8`) are always zero.
pub type Bitmap = BitmapV65;

#[derive(Clone, PartialEq, Eq)]
pub struct BitmapV65(Repr);

#[derive(Clone, PartialEq, Eq)]
enum Repr {
    /// Inline storage for bitmaps up to 176 bits (22 bytes). Unused bytes
    /// (`nbits.div_ceil(8)..MAX_INLINE_BYTES`) and unused trailing bits are always zero.
    Inline { bytes: [u8; MAX_INLINE_BYTES], nbits: u8 },
    /// Heap storage for bitmaps > 176 bits (`bytes.len() > MAX_INLINE_BYTES`).
    /// `unused_bits` is in `0..=7` and unused trailing bits in the last byte are always zero.
    Heap { bytes: Box<[u8]>, unused_bits: u8 },
}

const_assert_eq!(std::mem::size_of::<BitmapV65>(), 24);

impl Default for BitmapV65 {
    fn default() -> Self {
        Self(Repr::Inline { bytes: [0u8; MAX_INLINE_BYTES], nbits: 0 })
    }
}

impl std::fmt::Debug for BitmapV65 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bitmap").field("len", &self.len()).field("bytes", &self.as_bytes()).finish()
    }
}

#[derive(TypeFingerprint)]
#[allow(dead_code)]
struct BitmapV65Wire {
    #[serde(with = "crate::zerocopy_serialization")]
    bytes: Box<[u8]>,
    unused_bits: u8,
}

impl TypeFingerprint for BitmapV65 {
    fn fingerprint() -> String {
        BitmapV65Wire::fingerprint()
    }
}

impl Serialize for BitmapV65 {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Bytes<'a>(&'a [u8]);
        impl Serialize for Bytes<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_bytes(self.0)
            }
        }
        let mut state = serializer.serialize_struct("BitmapV65", 2)?;
        state.serialize_field("bytes", &Bytes(self.as_bytes()))?;
        state.serialize_field("unused_bits", &self.unused_bits())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for BitmapV65 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum RawBytes {
            Inline { bytes: [u8; MAX_INLINE_BYTES], len: u8 },
            Heap(Box<[u8]>),
        }

        impl<'de> Deserialize<'de> for RawBytes {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct BytesVisitor;
                impl serde::de::Visitor<'_> for BytesVisitor {
                    type Value = RawBytes;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("bitmap bytes")
                    }

                    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                        if v.len() <= MAX_INLINE_BYTES {
                            let mut bytes = [0u8; MAX_INLINE_BYTES];
                            bytes[..v.len()].copy_from_slice(v);
                            Ok(RawBytes::Inline { bytes, len: v.len() as u8 })
                        } else {
                            Ok(RawBytes::Heap(Box::from(v)))
                        }
                    }
                }
                deserializer.deserialize_bytes(BytesVisitor)
            }
        }

        #[derive(Deserialize)]
        struct UncheckedBitmapV65 {
            bytes: RawBytes,
            unused_bits: u8,
        }

        let UncheckedBitmapV65 { bytes, unused_bits } =
            UncheckedBitmapV65::deserialize(deserializer)?;
        if unused_bits >= 8 {
            return Err(serde::de::Error::custom("bitmap unused_bits >= 8"));
        }
        match bytes {
            RawBytes::Inline { bytes, len } => {
                let len_usize = usize::from(len);
                if len_usize == 0 {
                    if unused_bits != 0 {
                        return Err(serde::de::Error::custom(
                            "empty bitmap must have unused_bits == 0",
                        ));
                    }
                    return Ok(Self::default());
                }
                if unused_bits > 0 {
                    let trailing_mask = !((1u8 << (8 - unused_bits)) - 1);
                    if bytes[len_usize - 1] & trailing_mask != 0 {
                        return Err(serde::de::Error::custom("bitmap has non-zero trailing bits"));
                    }
                }
                let nbits = (len_usize * 8 - usize::from(unused_bits)) as u8;
                Ok(Self(Repr::Inline { bytes, nbits }))
            }
            RawBytes::Heap(bytes) => {
                if bytes.len().checked_mul(8).is_none() {
                    return Err(serde::de::Error::custom("bitmap length overflows usize"));
                }
                if unused_bits > 0 {
                    let trailing_mask = !((1u8 << (8 - unused_bits)) - 1);
                    if bytes[bytes.len() - 1] & trailing_mask != 0 {
                        return Err(serde::de::Error::custom("bitmap has non-zero trailing bits"));
                    }
                }
                Ok(Self(Repr::Heap { bytes, unused_bits }))
            }
        }
    }
}

impl Bitmap {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { bytes, nbits } => &bytes[..usize::from(*nbits).div_ceil(8)],
            Repr::Heap { bytes, .. } => bytes,
        }
    }

    #[inline]
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        match &mut self.0 {
            Repr::Inline { bytes, nbits } => &mut bytes[..usize::from(*nbits).div_ceil(8)],
            Repr::Heap { bytes, .. } => bytes,
        }
    }

    #[inline]
    fn unused_bits(&self) -> u8 {
        match &self.0 {
            Repr::Inline { nbits, .. } => (8 - (*nbits & 7)) & 7,
            Repr::Heap { unused_bits, .. } => *unused_bits,
        }
    }

    pub fn from_elem(nbits: usize, bit: bool) -> Self {
        let byte_len = nbits.div_ceil(8);
        let fill = if bit { 0xff } else { 0x00 };
        let rem = nbits % 8;
        let last_mask = if rem > 0 { (1u8 << rem) - 1 } else { 0xff };
        if byte_len <= MAX_INLINE_BYTES {
            let mut bytes = [0u8; MAX_INLINE_BYTES];
            if bit && byte_len > 0 {
                bytes[..byte_len].fill(0xff);
                bytes[byte_len - 1] = last_mask;
            }
            Self(Repr::Inline { bytes, nbits: nbits as u8 })
        } else {
            let mut bytes = vec![fill; byte_len].into_boxed_slice();
            if bit {
                bytes[byte_len - 1] = last_mask;
            }
            let unused_bits = if rem > 0 { (8 - rem) as u8 } else { 0 };
            Self(Repr::Heap { bytes, unused_bits })
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::Inline { nbits, .. } => usize::from(*nbits),
            Repr::Heap { bytes, unused_bits } => bytes.len() * 8 - usize::from(*unused_bits),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> Option<bool> {
        if i < self.len() {
            self.as_bytes().get(i / 8).map(|&b| (b & (1u8 << (i % 8))) != 0)
        } else {
            None
        }
    }

    #[inline]
    pub fn set(&mut self, i: usize, x: bool) {
        let len = self.len();
        assert!(i < len, "index out of bounds: {i} >= {len}");
        let byte = &mut self.as_bytes_mut()[i / 8];
        let bit = i % 8;
        *byte = (*byte & !(1u8 << bit)) | (u8::from(x) << bit);
    }

    pub fn all(&self) -> bool {
        let unused = self.unused_bits();
        let bytes = self.as_bytes();
        if unused == 0 {
            bytes.iter().all(|&b| b == 0xff)
        } else {
            let Some((&last, full)) = bytes.split_last() else {
                return true;
            };
            full.iter().all(|&b| b == 0xff) && last == (1u8 << (8 - unused)) - 1
        }
    }

    /// Returns `true` if any bit in `range` is set (`true`).
    pub fn any_in_range(&self, range: Range<usize>) -> bool {
        assert!(range.start <= range.end && range.end <= self.len());
        if range.is_empty() {
            return false;
        }
        let bytes = self.as_bytes();
        let start_byte = range.start / 8;
        let end_byte = (range.end - 1) / 8;
        let start_mask = !0u8 << (range.start % 8);
        let end_rem = range.end % 8;
        let end_mask = if end_rem == 0 { 0xff } else { (1u8 << end_rem) - 1 };
        if start_byte == end_byte {
            return (bytes[start_byte] & start_mask & end_mask) != 0;
        }
        if (bytes[start_byte] & start_mask) != 0 || (bytes[end_byte] & end_mask) != 0 {
            return true;
        }
        bytes[start_byte + 1..end_byte].iter().any(|&b| b != 0)
    }

    /// Returns `true` if all bits in `range` are set (`true`).
    pub fn all_in_range(&self, range: Range<usize>) -> bool {
        assert!(range.start <= range.end && range.end <= self.len());
        if range.is_empty() {
            return true;
        }
        let bytes = self.as_bytes();
        let start_byte = range.start / 8;
        let end_byte = (range.end - 1) / 8;
        let start_mask = !0u8 << (range.start % 8);
        let end_rem = range.end % 8;
        let end_mask = if end_rem == 0 { 0xff } else { (1u8 << end_rem) - 1 };
        if start_byte == end_byte {
            let mask = start_mask & end_mask;
            return (bytes[start_byte] & mask) == mask;
        }
        if (bytes[start_byte] & start_mask) != start_mask
            || (bytes[end_byte] & end_mask) != end_mask
        {
            return false;
        }
        bytes[start_byte + 1..end_byte].iter().all(|&b| b == 0xff)
    }

    /// Yields contiguous `start..end` bit-index ranges where bits are `false`.
    pub fn unset_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let len = self.len();
        let bytes = self.as_bytes();
        let mut idx = 0;
        std::iter::from_fn(move || {
            // Skip set (1) bits.
            while idx < len {
                let bit_idx = idx % 8;
                if bit_idx == 0 {
                    while idx + 64 <= len && bytes[idx / 8..idx / 8 + 8] == [0xff; 8] {
                        idx += 64;
                    }
                    if idx >= len {
                        break;
                    }
                    if bytes[idx / 8] == 0xff {
                        idx = (idx + 8).min(len);
                        continue;
                    }
                }
                let avail = (8 - bit_idx).min(len - idx);
                let ones = ((bytes[idx / 8] >> bit_idx).trailing_ones() as usize).min(avail);
                idx += ones;
                if ones < avail {
                    break;
                }
            }
            if idx >= len {
                return None;
            }
            let start = idx;
            // Advance across unset (0) bits.
            while idx < len {
                let bit_idx = idx % 8;
                if bit_idx == 0 {
                    while idx + 64 <= len && bytes[idx / 8..idx / 8 + 8] == [0x00; 8] {
                        idx += 64;
                    }
                    if idx >= len {
                        break;
                    }
                    if bytes[idx / 8] == 0x00 {
                        idx = (idx + 8).min(len);
                        continue;
                    }
                }
                let avail = (8 - bit_idx).min(len - idx);
                let zeros = ((bytes[idx / 8] >> bit_idx).trailing_zeros() as usize).min(avail);
                idx += zeros;
                if zeros < avail {
                    break;
                }
            }
            Some(start..idx)
        })
    }

    /// Computes `self |= other` and returns `true` if any bit in `self` changed.
    pub fn or(&mut self, other: &Self) -> bool {
        assert_eq!(self.len(), other.len());
        let a_bytes = self.as_bytes_mut();
        let b_bytes = other.as_bytes();
        assert_eq!(a_bytes.len(), b_bytes.len());
        let mut diff = 0u8;
        for (a, &b) in a_bytes.iter_mut().zip(b_bytes) {
            let old = *a;
            let new = old | b;
            diff |= old ^ new;
            *a = new;
        }
        diff != 0
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = bool> + DoubleEndedIterator + '_ {
        let len = self.len();
        let bytes = self.as_bytes();
        (0..len).map(move |i| (bytes[i / 8] & (1u8 << (i % 8))) != 0)
    }

    /// Returns a new bitmap containing bits in `range`.
    pub fn slice(&self, range: Range<usize>) -> Self {
        let len = self.len();
        assert!(range.start <= range.end && range.end <= len);
        let new_len = range.end - range.start;
        if new_len == 0 {
            return Self::default();
        }
        let byte_shift = range.start / 8;
        let bit_shift = range.start % 8;
        let new_byte_len = new_len.div_ceil(8);
        let rem = new_len % 8;
        let last_mask = if rem > 0 { (1u8 << rem) - 1 } else { 0xff };
        let src = &self.as_bytes()[byte_shift..];

        let fill_dst = |dst: &mut [u8]| {
            if bit_shift == 0 {
                dst.copy_from_slice(&src[..new_byte_len]);
            } else {
                let inv_shift = 8 - bit_shift;
                let mut written = 0;
                for (out, pair) in dst.iter_mut().zip(src.windows(2)) {
                    *out = (pair[0] >> bit_shift) | (pair[1] << inv_shift);
                    written += 1;
                }
                if written < new_byte_len {
                    dst[written] = src[written] >> bit_shift;
                }
            }
            dst[new_byte_len - 1] &= last_mask;
        };

        if new_byte_len <= MAX_INLINE_BYTES {
            let mut bytes = [0u8; MAX_INLINE_BYTES];
            fill_dst(&mut bytes[..new_byte_len]);
            Self(Repr::Inline { bytes, nbits: new_len as u8 })
        } else {
            let mut bytes = vec![0u8; new_byte_len].into_boxed_slice();
            fill_dst(&mut bytes);
            let unused_bits = if rem > 0 { (8 - rem) as u8 } else { 0 };
            Self(Repr::Heap { bytes, unused_bits })
        }
    }
}

impl FromIterator<bool> for BitmapV65 {
    fn from_iter<T: IntoIterator<Item = bool>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut inline = [0u8; MAX_INLINE_BYTES];
        let mut heap: Option<Vec<u8>> = if lower.div_ceil(8) > MAX_INLINE_BYTES {
            Some(Vec::with_capacity(lower.div_ceil(8)))
        } else {
            None
        };
        let mut nbits: usize = 0;
        let mut current = 0u8;
        for bit in iter {
            let bit_idx = (nbits % 8) as u8;
            if bit {
                current |= 1u8 << bit_idx;
            }
            nbits += 1;
            if bit_idx == 7 {
                if let Some(vec) = &mut heap {
                    vec.push(current);
                } else {
                    let byte_idx = (nbits / 8) - 1;
                    if byte_idx < MAX_INLINE_BYTES {
                        inline[byte_idx] = current;
                    } else {
                        let mut vec = Vec::with_capacity(MAX_INLINE_BYTES * 2);
                        vec.extend_from_slice(&inline);
                        vec.push(current);
                        heap = Some(vec);
                    }
                }
                current = 0;
            }
        }
        let rem = nbits % 8;
        if rem > 0 {
            if let Some(vec) = &mut heap {
                vec.push(current);
            } else {
                let byte_idx = nbits / 8;
                if byte_idx < MAX_INLINE_BYTES {
                    inline[byte_idx] = current;
                } else {
                    let mut vec = Vec::with_capacity(MAX_INLINE_BYTES + 1);
                    vec.extend_from_slice(&inline);
                    vec.push(current);
                    heap = Some(vec);
                }
            }
        }
        let byte_len = nbits.div_ceil(8);
        if byte_len <= MAX_INLINE_BYTES {
            if let Some(vec) = heap {
                inline[..byte_len].copy_from_slice(&vec);
            }
            Self(Repr::Inline { bytes: inline, nbits: nbits as u8 })
        } else {
            let unused_bits = if rem > 0 { (8 - rem) as u8 } else { 0 };
            Self(Repr::Heap { bytes: heap.unwrap().into_boxed_slice(), unused_bits })
        }
    }
}

impl From<BitVec> for BitmapV65 {
    fn from(bv: BitVec) -> Self {
        assert_cfg!(target_endian = "little");
        let nbits = bv.len();
        let byte_len = nbits.div_ceil(8);
        let rem = nbits % 8;
        let last_mask = if rem > 0 { (1u8 << rem) - 1 } else { 0xff };
        let src = &bv.storage().as_bytes()[..byte_len];
        if byte_len <= MAX_INLINE_BYTES {
            let mut bytes = [0u8; MAX_INLINE_BYTES];
            bytes[..byte_len].copy_from_slice(src);
            if byte_len > 0 {
                bytes[byte_len - 1] &= last_mask;
            }
            Self(Repr::Inline { bytes, nbits: nbits as u8 })
        } else {
            let mut bytes: Box<[u8]> = src.into();
            bytes[byte_len - 1] &= last_mask;
            let unused_bits = if rem > 0 { (8 - rem) as u8 } else { 0 };
            Self(Repr::Heap { bytes, unused_bits })
        }
    }
}

#[cfg(fuzz)]
impl<'a> arbitrary::Arbitrary<'a> for BitmapV65 {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let mut raw: Vec<u8> = u.arbitrary()?;
        if raw.is_empty() {
            return Ok(Self::default());
        }
        let unused_bits = u.int_in_range(0..=7)?;
        if unused_bits > 0
            && let Some(last) = raw.last_mut()
        {
            *last &= (1u8 << (8 - unused_bits)) - 1;
        }
        if raw.len() <= MAX_INLINE_BYTES {
            let mut bytes = [0u8; MAX_INLINE_BYTES];
            bytes[..raw.len()].copy_from_slice(&raw);
            let nbits = (raw.len() * 8 - usize::from(unused_bits)) as u8;
            Ok(Self(Repr::Inline { bytes, nbits }))
        } else {
            Ok(Self(Repr::Heap { bytes: raw.into_boxed_slice(), unused_bits }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Bitmap, MAX_INLINE_BYTES, Repr};
    use bincode::Options as _;
    use serde::Serialize;

    #[test]
    fn bitmap_operations_and_slicing() {
        let mut a = Bitmap::from_elem(19, false);
        assert_eq!(a.len(), 19);
        assert!(!a.all());
        assert_eq!(a.get(19), None);

        a.set(0, true);
        a.set(7, true);
        a.set(8, true);
        a.set(18, true);
        assert_eq!(a.get(0), Some(true));
        assert_eq!(a.get(1), Some(false));
        assert_eq!(a.get(7), Some(true));
        assert_eq!(a.get(8), Some(true));
        assert_eq!(a.get(18), Some(true));

        // Unaligned slice, any_in_range, and all_in_range across all subranges.
        for start in 0..=19 {
            for end in start..=19 {
                let sliced = a.slice(start..end);
                let expected: Vec<bool> = (start..end).map(|i| a.get(i).unwrap()).collect();
                assert_eq!(sliced.iter().collect::<Vec<_>>(), expected, "range {start}..{end}");
                assert_eq!(
                    a.any_in_range(start..end),
                    expected.iter().any(|&x| x),
                    "any_in_range {start}..{end}"
                );
                assert_eq!(
                    a.all_in_range(start..end),
                    expected.iter().all(|&x| x),
                    "all_in_range {start}..{end}"
                );
            }
        }

        // `or` reports whether any bits changed and `all` becomes true once all 19 bits are set.
        let b: Bitmap = (0..19).map(|i| i != 0 && i != 7 && i != 8 && i != 18).collect();
        assert!(a.or(&b));
        assert!(a.all());
        assert!(!a.or(&b));

        // `FromIterator<bool>` and serde round-trip across empty, inline, boundary (176/177),
        // and heap (448) lengths.
        for len in [0usize, 1, 7, 8, 9, 16, 19, 175, 176, 177, 184, 448] {
            let expected: Vec<bool> = (0..len).map(|i| i.is_multiple_of(3)).collect();
            let collected: Bitmap = expected.iter().copied().collect();
            assert_eq!(collected.len(), len);
            assert_eq!(
                matches!(collected.0, Repr::Inline { .. }),
                len.div_ceil(8) <= MAX_INLINE_BYTES
            );
            assert_eq!(collected.iter().collect::<Vec<_>>(), expected);
            let encoded = bincode::DefaultOptions::new().serialize(&collected).unwrap();
            let decoded: Bitmap = bincode::DefaultOptions::new().deserialize(&encoded).unwrap();
            assert_eq!(decoded, collected);
        }
    }

    #[test]
    fn bitmap_unset_ranges() {
        // Empty, all-zero, and all-one across inline and multi-u64 heap lengths.
        for len in [0usize, 1, 7, 8, 19, 64, 65, 176, 177, 448] {
            let zeros = Bitmap::from_elem(len, false);
            let expected_zeros = if len == 0 { vec![] } else { vec![0..len] };
            assert_eq!(zeros.unset_ranges().collect::<Vec<_>>(), expected_zeros);

            let ones = Bitmap::from_elem(len, true);
            assert_eq!(ones.unset_ranges().collect::<Vec<_>>(), vec![]);
        }

        // Mixed runs crossing byte and 64-bit word boundaries.
        let mut bm = Bitmap::from_elem(200, false);
        for i in [0, 1, 8, 9, 10, 63, 64, 65, 198, 199] {
            bm.set(i, true);
        }
        assert_eq!(bm.unset_ranges().collect::<Vec<_>>(), vec![2..8, 11..63, 66..198]);

        // Unset runs inside a mostly-set multi-word bitmap.
        let mut mostly_set = Bitmap::from_elem(200, true);
        for i in [0, 7, 8, 63, 64, 128, 199] {
            mostly_set.set(i, false);
        }
        assert_eq!(
            mostly_set.unset_ranges().collect::<Vec<_>>(),
            vec![0..1, 7..9, 63..65, 128..129, 199..200]
        );
    }

    #[test]
    fn bitmap_inline_heap_boundary_slicing_and_or() {
        // Slicing a heap bitmap (448 bits) down to <= 176 bits yields Inline; > 176 bits stays Heap.
        let full: Bitmap = (0usize..448).map(|i| i.is_multiple_of(5)).collect();
        assert!(matches!(full.0, Repr::Heap { .. }));

        let small = full.slice(3..179); // 176 bits, unaligned
        assert!(matches!(small.0, Repr::Inline { .. }));
        assert_eq!(
            small.iter().collect::<Vec<_>>(),
            (3usize..179).map(|i| i.is_multiple_of(5)).collect::<Vec<_>>()
        );

        let large = full.slice(3..180); // 177 bits, unaligned
        assert!(matches!(large.0, Repr::Heap { .. }));
        assert_eq!(
            large.iter().collect::<Vec<_>>(),
            (3usize..180).map(|i| i.is_multiple_of(5)).collect::<Vec<_>>()
        );

        // `or` on a 448-bit heap bitmap.
        let mut a = full.clone();
        let b: Bitmap = (0usize..448).map(|i| !i.is_multiple_of(5)).collect();
        assert!(a.or(&b));
        assert!(a.all());
        assert!(!a.or(&b));
    }

    #[test]
    fn bitmap_deserialize_rejects_invalid() {
        #[derive(Serialize)]
        struct RawSerializedBitmap {
            #[serde(with = "crate::zerocopy_serialization")]
            bytes: Vec<u8>,
            unused_bits: u8,
        }

        let encode_and_decode = |bytes: Vec<u8>, unused_bits: u8| -> Result<Bitmap, _> {
            let raw = RawSerializedBitmap { bytes, unused_bits };
            let encoded = bincode::DefaultOptions::new().serialize(&raw).unwrap();
            bincode::DefaultOptions::new().deserialize(&encoded)
        };

        // Valid empty bitmap.
        assert_eq!(encode_and_decode(vec![], 0).expect("valid empty bitmap"), Bitmap::default());
        // Valid 1-bit bitmap (LSB-first: bit 0 lives in bit 0 of byte 0; 7 unused trailing bits).
        let decoded = encode_and_decode(vec![0b0000_0001], 7).expect("valid 1-bit bitmap");
        assert_eq!(decoded, Bitmap::from_elem(1, true));

        // Invalid unused_bits >= 8.
        assert!(encode_and_decode(vec![0], 8).is_err());
        assert!(encode_and_decode(vec![0], 255).is_err());
        // Empty bytes with non-zero unused_bits.
        assert!(encode_and_decode(vec![], 1).is_err());
        // Non-zero trailing unused bit for nbits=7 (unused_bits=1 -> bit 7 unused).
        assert!(encode_and_decode(vec![0b1000_0000], 1).is_err());
        // Non-zero trailing unused bit for nbits=1 (unused_bits=7 -> bits 1..8 unused).
        assert!(encode_and_decode(vec![0b0000_0011], 7).is_err());
        // Multi-byte non-byte-aligned dirty trailing bit (nbits=10 -> unused_bits=6 -> bits 2..8).
        assert!(encode_and_decode(vec![0, 0b0000_0100], 6).is_err());
        // Heap-sized bitmap (> 22 bytes) with dirty trailing bit (23 bytes, unused_bits=1 -> bit 7).
        let mut dirty_heap = vec![0u8; MAX_INLINE_BYTES + 1];
        *dirty_heap.last_mut().unwrap() = 0b1000_0000;
        assert!(encode_and_decode(dirty_heap, 1).is_err());
    }
}
