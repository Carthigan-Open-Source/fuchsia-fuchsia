// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! [`FxfsSerialization`] implementations for the unit type `()` and tuples up to 9 elements.
//!
//! Tuples are serialized sequentially by element without a length prefix, matching `bincode`.

use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::writer::Writer;
use crate::{FxfsSerialization, SerializedSizeBounds};

impl FxfsSerialization for () {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::ZERO;

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, _writer: &mut W) -> Result<(), SerializeError> {
        Ok(())
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(_reader: &mut R) -> Result<Self, DeserializeError> {
        Ok(())
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        0
    }

    fn fingerprint() -> String {
        "()".to_owned()
    }
}

/// Implements [`FxfsSerialization`] for a tuple `($name, ...)` by serializing and deserializing
/// each element in order and formatting its fingerprint as `(T0,T1,...)`.
macro_rules! impl_tuple {
    ($($idx:tt: $name:ident),*) => {
        impl<$($name: FxfsSerialization),*> FxfsSerialization for ($($name,)*) {
            const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
                SerializedSizeBounds::ZERO $(.add($name::SERIALIZED_SIZE_BOUNDS))*;

            fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
                $(self.$idx.serialize_into(writer)?;)*
                Ok(())
            }

            fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
                Ok(($($name::deserialize_from(reader)?,)*))
            }

            fn serialized_size(&self) -> u64 {
                if let Some(fixed) = Self::SERIALIZED_SIZE_BOUNDS.fixed_size() {
                    fixed as u64
                } else {
                    0 $(+ self.$idx.serialized_size())*
                }
            }

            fn fingerprint() -> String {
                let parts: &[String] = &[$($name::fingerprint()),*];
                format!("({})", parts.join(","))
            }
        }
    };
}

impl_tuple!(0: A);
impl_tuple!(0: A, 1: B);
impl_tuple!(0: A, 1: B, 2: C);
impl_tuple!(0: A, 1: B, 2: C, 3: D);
impl_tuple!(0: A, 1: B, 2: C, 3: D, 4: E);
impl_tuple!(0: A, 1: B, 2: C, 3: D, 4: E, 5: F);
impl_tuple!(0: A, 1: B, 2: C, 3: D, 4: E, 5: F, 6: G);
impl_tuple!(0: A, 1: B, 2: C, 3: D, 4: E, 5: F, 6: G, 7: H);
impl_tuple!(0: A, 1: B, 2: C, 3: D, 4: E, 5: F, 6: G, 7: H, 8: I);

#[cfg(test)]
mod tests {
    use crate::tests::assert_roundtrip;
    use crate::{FxfsSerialization, SerializedSizeBounds, deserialize_from};

    #[test]
    fn test_unit() {
        assert_eq!(<()>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::ZERO);
        assert_roundtrip(&(), "()");
        let mut slice = [0xaa, 0xbb].as_slice();
        let () = deserialize_from(&mut slice).unwrap();
        assert_eq!(slice, &[0xaa, 0xbb]);
    }

    #[test]
    fn test_tuples_all_arities() {
        assert_eq!(<(u8, bool, [u8; 4])>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(6));
        assert_eq!(<(u8, u64)>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(2, 10));
        assert_eq!(<(u8, String)>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(2));
        assert_roundtrip(&(42u32,), "(u32)");
        assert_roundtrip(&(10u8, -20i64), "(u8,i64)");
        assert_roundtrip(&(true, "abc".to_owned(), Some(999u64)), "(bool,String,Option<u64>)");
        assert_roundtrip(&(1u16, 2u32, 3u64, vec![4i8, -5]), "(u16,u32,u64,Vec<i8>)");
        assert_roundtrip(&(1u8, 2u16, 3u32, 4u64, 5u128), "(u8,u16,u32,u64,u128)");
        assert_roundtrip(&(1u8, 2u8, 3u8, 4u8, 5u8, 6u8), "(u8,u8,u8,u8,u8,u8)");
        assert_roundtrip(&(1u8, 2u8, 3u8, 4u8, 5u8, 6u8, 7u8), "(u8,u8,u8,u8,u8,u8,u8)");
        assert_roundtrip(&(1u8, 2u8, 3u8, 4u8, 5u8, 6u8, 7u8, 8u8), "(u8,u8,u8,u8,u8,u8,u8,u8)");
        assert_roundtrip(
            &(1u8, 2u8, 3u8, 4u8, 5u8, 6u8, 7u8, 8u8, 9u8),
            "(u8,u8,u8,u8,u8,u8,u8,u8,u8)",
        );
    }
}
