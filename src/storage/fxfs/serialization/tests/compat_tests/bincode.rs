// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::types::{
    ComplexEnum, EnumWithMiddleSkip, EnumWithTrailingSkip, GenericStruct, LargeEnum, SimpleStruct,
    StructWithArraysAndContainers, TupleStruct, UnitStruct, VecArray,
};
use bincode::Options as _;
use fxfs_serialization::{
    DeserializeError, FxfsSerialization, SerializeError, deserialize_from, serialize,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU64;
use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};

pub(super) fn bincode_options() -> impl bincode::Options {
    bincode::DefaultOptions::new().allow_trailing_bytes()
}

/// Asserts full wire-format compatibility between `FxfsSerialization` and `bincode`:
/// 1. `FxfsSerialization::serialize_into` produces the exact same bytes as `bincode`.
/// 2. `serialized_size()` matches the actual byte length and `bincode::serialized_size`.
/// 3. Bytes produced by `bincode` deserialize cleanly with `FxfsSerialization` across all
///    `Reader` implementations (`&[u8]`, `PtrByteSlice`, `&mut R`).
/// 4. Bytes produced by `FxfsSerialization` deserialize cleanly with `bincode`.
/// 5. Trailing bytes are allowed and left unconsumed.
/// 6. All `Writer` implementations produce identical bytes and enforce buffer bounds.
/// 7. Any truncated prefix fails deserialization in both `FxfsSerialization` and `bincode`.
pub(super) fn assert_bincode_compat<T>(val: &T)
where
    T: FxfsSerialization + Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
{
    let bincode_bytes = bincode_options().serialize(val).expect("bincode serialize failed");
    let bincode_size =
        bincode_options().serialized_size(val).expect("bincode serialized_size failed");

    let mut fxfs_bytes = Vec::new();
    val.serialize_into(&mut fxfs_bytes).expect("fxfs serialize_into Vec<u8> failed");

    assert_eq!(fxfs_bytes, bincode_bytes, "serialized byte mismatch for {:?}", val);
    assert_eq!(serialize(val).expect("fxfs serialize failed"), bincode_bytes);
    assert_eq!(val.serialized_size(), fxfs_bytes.len() as u64);
    assert_eq!(val.serialized_size(), bincode_size);

    // bincode -> fxfs_serialization (via &[u8])
    let mut slice = bincode_bytes.as_slice();
    let from_slice: T = deserialize_from(&mut slice).expect("deserialize from &[u8] failed");
    assert_eq!(&from_slice, val);
    assert_eq!(slice.len(), 0);

    // bincode -> fxfs_serialization (via PtrByteSlice)
    let mut ptr_slice = PtrByteSlice::from(bincode_bytes.as_slice());
    let from_ptr_slice: T =
        deserialize_from(&mut ptr_slice).expect("deserialize from PtrByteSlice failed");
    assert_eq!(&from_ptr_slice, val);
    assert_eq!(ptr_slice.len(), 0);

    // bincode -> fxfs_serialization (via &mut R)
    let mut inner_slice = bincode_bytes.as_slice();
    let mut inner_ref = &mut inner_slice;
    let from_ref: T = deserialize_from(&mut inner_ref).expect("deserialize from &mut R failed");
    assert_eq!(&from_ref, val);
    assert_eq!(inner_slice.len(), 0);

    let mut direct_slice = bincode_bytes.as_slice();
    let from_direct = T::deserialize_from(&mut direct_slice).expect("deserialize_from failed");
    assert_eq!(&from_direct, val);
    assert_eq!(direct_slice.len(), 0);

    // fxfs_serialization -> bincode
    let bincode_decoded: T = bincode_options()
        .deserialize(&fxfs_bytes)
        .expect("bincode deserialize from fxfs_bytes failed");
    assert_eq!(&bincode_decoded, val);

    // Trailing bytes handling
    let mut with_trailing = bincode_bytes.clone();
    with_trailing.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    let mut trailing_slice = with_trailing.as_slice();
    let decoded_trailing: T =
        deserialize_from(&mut trailing_slice).expect("deserialize with trailing failed");
    assert_eq!(&decoded_trailing, val);
    assert_eq!(trailing_slice, &[0xde, 0xad, 0xbe, 0xef]);

    let bincode_trailing: T = bincode_options()
        .deserialize(&with_trailing)
        .expect("bincode deserialize with trailing failed");
    assert_eq!(&bincode_trailing, val);

    // Test all Writer implementations
    let expected_len = bincode_bytes.len();

    // 1. &mut [u8]
    let mut buf = vec![0u8; expected_len];
    let mut writer_slice = buf.as_mut_slice();
    val.serialize_into(&mut writer_slice).unwrap();
    assert_eq!(writer_slice.len(), 0);
    assert_eq!(buf, bincode_bytes);

    // 2. MutPtrByteSlice
    let mut buf = vec![0u8; expected_len];
    let mut mut_ptr_slice = MutPtrByteSlice::from(buf.as_mut_slice());
    val.serialize_into(&mut mut_ptr_slice).unwrap();
    assert_eq!(mut_ptr_slice.len(), 0);
    assert_eq!(buf, bincode_bytes);

    // 3. storage_ptr_slice::Writer
    let mut buf = vec![0u8; expected_len];
    let mut ptr_writer = MutPtrByteSlice::from(buf.as_mut_slice()).writer();
    val.serialize_into(&mut ptr_writer).unwrap();
    assert_eq!(ptr_writer.position(), expected_len);
    assert_eq!(buf, bincode_bytes);

    // 4. &mut W
    let mut vec_buf = Vec::new();
    let mut writer_ref = &mut vec_buf;
    val.serialize_into(&mut writer_ref).unwrap();
    assert_eq!(vec_buf, bincode_bytes);

    // BufferTooSmall and truncated input tests when serialized representation is non-empty
    if expected_len > 0 {
        let mut small_buf = vec![0u8; expected_len - 1];
        let mut small_slice = small_buf.as_mut_slice();
        assert_eq!(val.serialize_into(&mut small_slice), Err(SerializeError::BufferTooSmall));

        let mut small_ptr = MutPtrByteSlice::from(small_buf.as_mut_slice());
        assert_eq!(val.serialize_into(&mut small_ptr), Err(SerializeError::BufferTooSmall));

        let mut small_ptr_writer = MutPtrByteSlice::from(small_buf.as_mut_slice()).writer();
        assert_eq!(val.serialize_into(&mut small_ptr_writer), Err(SerializeError::BufferTooSmall));

        for prefix_len in 0..expected_len {
            let prefix = &bincode_bytes[..prefix_len];
            assert_eq!(
                deserialize_from::<T, _>(prefix),
                Err(DeserializeError::UnexpectedEof),
                "expected UnexpectedEof on truncated &[u8] of len {prefix_len}/{expected_len} for {val:?}"
            );
            assert_eq!(
                deserialize_from::<T, _>(PtrByteSlice::from(prefix)),
                Err(DeserializeError::UnexpectedEof),
                "expected UnexpectedEof on truncated PtrByteSlice of len {prefix_len}/{expected_len} for {val:?}"
            );
            assert!(
                bincode_options().deserialize::<T>(prefix).is_err(),
                "expected bincode error on prefix of len {prefix_len}/{expected_len} for {val:?}"
            );
        }
    }
}

#[test]
fn test_bool_bincode_compat() {
    assert_bincode_compat(&false);
    assert_bincode_compat(&true);

    for invalid in 2u8..=255u8 {
        let buf = [invalid];
        assert_eq!(
            deserialize_from::<bool, _>(&mut buf.as_slice()),
            Err(DeserializeError::InvalidBool)
        );
        assert!(bincode_options().deserialize::<bool>(&buf).is_err());
    }
}

#[test]
fn test_unsigned_integers_bincode_compat() {
    for v in 0u8..=255u8 {
        assert_bincode_compat(&v);
    }

    let u16_vals = [
        0u16,
        1,
        2,
        127,
        128,
        249,
        250,
        251,
        252,
        253,
        254,
        255,
        256,
        1024,
        32767,
        32768,
        u16::MAX - 1,
        u16::MAX,
    ];
    for v in u16_vals {
        assert_bincode_compat(&v);
    }

    let u32_vals = [
        0u32,
        1,
        249,
        250,
        251,
        252,
        255,
        256,
        u16::MAX as u32 - 1,
        u16::MAX as u32,
        u16::MAX as u32 + 1,
        0x0102_0304,
        i32::MAX as u32,
        u32::MAX - 1,
        u32::MAX,
    ];
    for v in u32_vals {
        assert_bincode_compat(&v);
    }

    let u64_vals = [
        0u64,
        1,
        249,
        250,
        251,
        252,
        255,
        256,
        u16::MAX as u64 - 1,
        u16::MAX as u64,
        u16::MAX as u64 + 1,
        u32::MAX as u64 - 1,
        u32::MAX as u64,
        u32::MAX as u64 + 1,
        0x0102_0304_0506_0708,
        i64::MAX as u64,
        u64::MAX - 1,
        u64::MAX,
    ];
    for v in u64_vals {
        assert_bincode_compat(&v);
    }

    let u128_vals = [
        0u128,
        1,
        249,
        250,
        251,
        252,
        255,
        256,
        u16::MAX as u128,
        u16::MAX as u128 + 1,
        u32::MAX as u128,
        u32::MAX as u128 + 1,
        u64::MAX as u128,
        u64::MAX as u128 + 1,
        (1u128 << 96) + 0x1234_5678_9abc_def0,
        u128::MAX - 1,
        u128::MAX,
    ];
    for v in u128_vals {
        assert_bincode_compat(&v);
    }

    let usize_vals = [
        0usize,
        1,
        250,
        251,
        252,
        u16::MAX as usize,
        u16::MAX as usize + 1,
        u32::MAX as usize,
        usize::MAX,
    ];
    for v in usize_vals {
        assert_bincode_compat(&v);
    }

    // Invalid varint tags for narrower unsigned types
    assert_eq!(
        deserialize_from::<u16, _>(&mut [252u8, 0, 0, 1, 0].as_slice()),
        Err(DeserializeError::InvalidVarint)
    );
    assert!(bincode_options().deserialize::<u16>(&[252u8, 0, 0, 1, 0]).is_err());

    assert_eq!(
        deserialize_from::<u32, _>(&mut [253u8, 0, 0, 0, 0, 1, 0, 0, 0].as_slice()),
        Err(DeserializeError::InvalidVarint)
    );
    assert!(bincode_options().deserialize::<u32>(&[253u8, 0, 0, 0, 0, 1, 0, 0, 0]).is_err());

    assert_eq!(
        deserialize_from::<u64, _>(&mut [254u8; 17].as_slice()),
        Err(DeserializeError::InvalidVarint)
    );
    assert!(bincode_options().deserialize::<u64>(&[254u8; 17]).is_err());

    assert_eq!(
        deserialize_from::<u128, _>(&mut [255u8; 17].as_slice()),
        Err(DeserializeError::InvalidVarint)
    );
    assert!(bincode_options().deserialize::<u128>(&[255u8; 17]).is_err());
}

#[test]
fn test_signed_integers_bincode_compat() {
    for v in i8::MIN..=i8::MAX {
        assert_bincode_compat(&v);
    }

    let i16_vals = [
        i16::MIN,
        i16::MIN + 1,
        -32767,
        -256,
        -255,
        -252,
        -251,
        -250,
        -128,
        -127,
        -126,
        -125,
        -2,
        -1,
        0,
        1,
        2,
        124,
        125,
        126,
        127,
        128,
        250,
        251,
        252,
        255,
        256,
        i16::MAX - 1,
        i16::MAX,
    ];
    for v in i16_vals {
        assert_bincode_compat(&v);
    }

    let i32_vals = [
        i32::MIN,
        i32::MIN + 1,
        i16::MIN as i32 - 1,
        i16::MIN as i32,
        i16::MIN as i32 + 1,
        -126,
        -125,
        -1,
        0,
        1,
        124,
        125,
        126,
        i16::MAX as i32 - 1,
        i16::MAX as i32,
        i16::MAX as i32 + 1,
        i32::MAX - 1,
        i32::MAX,
    ];
    for v in i32_vals {
        assert_bincode_compat(&v);
    }

    let i64_vals = [
        i64::MIN,
        i64::MIN + 1,
        i32::MIN as i64 - 1,
        i32::MIN as i64,
        i32::MIN as i64 + 1,
        i16::MIN as i64 - 1,
        i16::MIN as i64,
        -126,
        -125,
        -1,
        0,
        1,
        125,
        126,
        i16::MAX as i64,
        i16::MAX as i64 + 1,
        i32::MAX as i64,
        i32::MAX as i64 + 1,
        i64::MAX - 1,
        i64::MAX,
    ];
    for v in i64_vals {
        assert_bincode_compat(&v);
    }

    let i128_vals = [
        i128::MIN,
        i128::MIN + 1,
        i64::MIN as i128 - 1,
        i64::MIN as i128,
        i64::MIN as i128 + 1,
        i32::MIN as i128,
        i16::MIN as i128,
        -126,
        -125,
        -1,
        0,
        1,
        125,
        126,
        i16::MAX as i128,
        i32::MAX as i128,
        i64::MAX as i128,
        i64::MAX as i128 + 1,
        i128::MAX - 1,
        i128::MAX,
    ];
    for v in i128_vals {
        assert_bincode_compat(&v);
    }

    let isize_vals = [
        isize::MIN,
        isize::MIN + 1,
        i32::MIN as isize,
        -126,
        -125,
        -1,
        0,
        1,
        125,
        126,
        i32::MAX as isize,
        isize::MAX - 1,
        isize::MAX,
    ];
    for v in isize_vals {
        assert_bincode_compat(&v);
    }
}

#[test]
fn test_floats_bincode_compat() {
    let f32_vals = [
        0.0f32,
        -0.0f32,
        1.0f32,
        -1.0f32,
        std::f32::consts::PI,
        -std::f32::consts::E,
        f32::MIN,
        f32::MAX,
        f32::MIN_POSITIVE,
        f32::EPSILON,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    for v in f32_vals {
        assert_bincode_compat(&v);
        // Verify bit-exact roundtrip (IEEE 754 PartialEq treats -0.0 == 0.0).
        let bincode_bytes = bincode_options().serialize(&v).unwrap();
        let decoded: f32 = deserialize_from(bincode_bytes.as_slice()).unwrap();
        assert_eq!(decoded.to_bits(), v.to_bits());
    }

    for v in [f32::NAN, -f32::NAN, f32::from_bits(0x7fc0_1234)] {
        let bincode_bytes = bincode_options().serialize(&v).unwrap();
        let mut fxfs_bytes = Vec::new();
        v.serialize_into(&mut fxfs_bytes).unwrap();
        assert_eq!(fxfs_bytes, bincode_bytes);
        assert_eq!(v.serialized_size(), bincode_options().serialized_size(&v).unwrap());
        let decoded_fxfs: f32 = deserialize_from(bincode_bytes.as_slice()).unwrap();
        assert_eq!(decoded_fxfs.to_bits(), v.to_bits());
        let decoded_bincode: f32 = bincode_options().deserialize(&fxfs_bytes).unwrap();
        assert_eq!(decoded_bincode.to_bits(), v.to_bits());
    }

    let f64_vals = [
        0.0f64,
        -0.0f64,
        1.0f64,
        -1.0f64,
        std::f64::consts::PI,
        -std::f64::consts::E,
        f64::MIN,
        f64::MAX,
        f64::MIN_POSITIVE,
        f64::EPSILON,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for v in f64_vals {
        assert_bincode_compat(&v);
        // Verify bit-exact roundtrip (IEEE 754 PartialEq treats -0.0 == 0.0).
        let bincode_bytes = bincode_options().serialize(&v).unwrap();
        let decoded: f64 = deserialize_from(bincode_bytes.as_slice()).unwrap();
        assert_eq!(decoded.to_bits(), v.to_bits());
    }

    for v in [f64::NAN, -f64::NAN, f64::from_bits(0x7ff8_1234_5678_9abc)] {
        let bincode_bytes = bincode_options().serialize(&v).unwrap();
        let mut fxfs_bytes = Vec::new();
        v.serialize_into(&mut fxfs_bytes).unwrap();
        assert_eq!(fxfs_bytes, bincode_bytes);
        assert_eq!(v.serialized_size(), bincode_options().serialized_size(&v).unwrap());
        let decoded_fxfs: f64 = deserialize_from(bincode_bytes.as_slice()).unwrap();
        assert_eq!(decoded_fxfs.to_bits(), v.to_bits());
        let decoded_bincode: f64 = bincode_options().deserialize(&fxfs_bytes).unwrap();
        assert_eq!(decoded_bincode.to_bits(), v.to_bits());
    }
}

#[test]
fn test_nonzero_u64_bincode_compat() {
    let vals = [1u64, 2, 250, 251, 252, u16::MAX as u64, u32::MAX as u64, u64::MAX];
    for v in vals {
        let nz = NonZeroU64::new(v).unwrap();
        assert_bincode_compat(&nz);
    }

    // Zero must fail deserialization in both FxfsSerialization and bincode
    let zero_bytes = bincode_options().serialize(&0u64).unwrap();
    assert_eq!(
        deserialize_from::<NonZeroU64, _>(&mut zero_bytes.as_slice()),
        Err(DeserializeError::InvalidNonZero)
    );
    assert!(bincode_options().deserialize::<NonZeroU64>(&zero_bytes).is_err());
}

#[test]
fn test_u8_arrays_bincode_compat() {
    assert_bincode_compat(&[0u8; 0]);
    assert_bincode_compat(&[42u8; 1]);
    assert_bincode_compat(&[1u8, 2]);
    assert_bincode_compat(&[1u8, 2, 3, 4]);
    assert_bincode_compat(&[1u8, 2, 3, 4, 5, 6, 7, 8]);
    assert_bincode_compat(&[0xabu8; 16]);
    assert_bincode_compat(&[0xcdu8; 32]);
}

#[test]
fn test_string_bincode_compat() {
    let strings = [
        String::new(),
        "a".to_owned(),
        "hello world".to_owned(),
        "fxfs_serialization 🚀✨🎉".to_owned(),
        "x".repeat(250),
        "y".repeat(251),
        "z".repeat(252),
        "w".repeat(1024),
    ];
    for s in &strings {
        assert_bincode_compat(s);
    }

    // Invalid UTF-8 must fail in both FxfsSerialization and bincode
    let invalid_utf8_bytes = [2u8, 0xff, 0xfe];
    assert_eq!(
        deserialize_from::<String, _>(&mut invalid_utf8_bytes.as_slice()),
        Err(DeserializeError::InvalidUtf8)
    );
    assert!(bincode_options().deserialize::<String>(&invalid_utf8_bytes).is_err());
}

#[test]
fn test_option_and_range_bincode_compat() {
    assert_bincode_compat(&None::<u64>);
    assert_bincode_compat(&Some(0u64));
    assert_bincode_compat(&Some(251u64));
    assert_bincode_compat(&Some(u64::MAX));
    assert_bincode_compat(&None::<String>);
    assert_bincode_compat(&Some("optional value".to_owned()));
    assert_bincode_compat(&Some(Some(vec![1u32, 2, 3])));

    // Invalid Option tag (> 1) must fail in both
    for tag in 2u8..=255u8 {
        let buf = [tag, 0];
        assert_eq!(
            deserialize_from::<Option<u8>, _>(&mut buf.as_slice()),
            Err(DeserializeError::InvalidOptionTag)
        );
        assert!(bincode_options().deserialize::<Option<u8>>(&buf).is_err());
    }

    assert_bincode_compat(&(0u64..0u64));
    assert_bincode_compat(&(10u64..1000u64));
    assert_bincode_compat(&(250u32..252u32));
    assert_bincode_compat(&(-500i64..500i64));
}

#[test]
fn test_vec_and_box_bincode_compat() {
    assert_bincode_compat(&Vec::<u8>::new());
    assert_bincode_compat(&vec![0u8, 1, 2, 250, 251, 255]);
    assert_bincode_compat(&(0..300u32).collect::<Vec<u32>>());
    assert_bincode_compat(&vec![-1000i64, -1, 0, 1, 1000, i64::MIN, i64::MAX]);
    assert_bincode_compat(&vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]);
    assert_bincode_compat(&vec![vec![1u16, 2], vec![], vec![251, 252, u16::MAX]]);

    let empty_box: Box<[u64]> = Vec::new().into_boxed_slice();
    assert_bincode_compat(&empty_box);
    let u64_box: Box<[u64]> = vec![0u64, 1, 250, 251, 252, u64::MAX].into_boxed_slice();
    assert_bincode_compat(&u64_box);
    let u8_box: Box<[u8]> = (0..=255u8).collect::<Vec<u8>>().into_boxed_slice();
    assert_bincode_compat(&u8_box);
    let str_box: Box<[String]> = vec!["alpha".to_owned(), "beta".to_owned()].into_boxed_slice();
    assert_bincode_compat(&str_box);

    assert_bincode_compat(&Box::new(42u64));
    assert_bincode_compat(&Box::new("boxed".to_owned()));
    assert_bincode_compat(&Box::new(vec![1u32, 2, 3]));
}

#[test]
fn test_maps_and_sets_bincode_compat() {
    // BTreeMap
    let mut bmap = BTreeMap::<u64, String>::new();
    assert_bincode_compat(&bmap);
    bmap.insert(1, "one".to_owned());
    bmap.insert(251, "two-fifty-one".to_owned());
    bmap.insert(u64::MAX, "max".to_owned());
    assert_bincode_compat(&bmap);

    let mut nested_bmap = BTreeMap::<String, Vec<i32>>::new();
    nested_bmap.insert("neg".to_owned(), vec![-500, -1, 0]);
    nested_bmap.insert("pos".to_owned(), vec![1, 251, 100_000]);
    assert_bincode_compat(&nested_bmap);

    // BTreeSet
    let mut bset = BTreeSet::<i64>::new();
    assert_bincode_compat(&bset);
    for v in [i64::MIN, -251, -1, 0, 1, 250, 251, 252, i64::MAX] {
        bset.insert(v);
    }
    assert_bincode_compat(&bset);

    // HashMap (0 and 1 element have deterministic iteration order for byte-exact comparison,
    // and multi-element is tested for cross-deserialization)
    let mut hmap = HashMap::<u32, String>::new();
    assert_bincode_compat(&hmap);
    hmap.insert(42, "forty-two".to_owned());
    assert_bincode_compat(&hmap);

    for k in 0..50u32 {
        hmap.insert(k, format!("val_{k}"));
    }
    let bincode_hmap_bytes = bincode_options().serialize(&hmap).unwrap();
    let fxfs_hmap: HashMap<u32, String> =
        deserialize_from(&mut bincode_hmap_bytes.as_slice()).unwrap();
    assert_eq!(fxfs_hmap, hmap);

    let mut fxfs_hmap_bytes = Vec::new();
    hmap.serialize_into(&mut fxfs_hmap_bytes).unwrap();
    assert_eq!(hmap.serialized_size(), fxfs_hmap_bytes.len() as u64);
    assert_eq!(hmap.serialized_size(), bincode_options().serialized_size(&hmap).unwrap());
    let bincode_hmap: HashMap<u32, String> =
        bincode_options().deserialize(&fxfs_hmap_bytes).unwrap();
    assert_eq!(bincode_hmap, hmap);

    // HashSet
    let mut hset = HashSet::<u64>::new();
    assert_bincode_compat(&hset);
    hset.insert(999);
    assert_bincode_compat(&hset);

    for k in 0..50u64 {
        hset.insert(k * 300);
    }
    let bincode_hset_bytes = bincode_options().serialize(&hset).unwrap();
    let fxfs_hset: HashSet<u64> = deserialize_from(&mut bincode_hset_bytes.as_slice()).unwrap();
    assert_eq!(fxfs_hset, hset);

    let mut fxfs_hset_bytes = Vec::new();
    hset.serialize_into(&mut fxfs_hset_bytes).unwrap();
    assert_eq!(hset.serialized_size(), fxfs_hset_bytes.len() as u64);
    assert_eq!(hset.serialized_size(), bincode_options().serialized_size(&hset).unwrap());
    let bincode_hset: HashSet<u64> = bincode_options().deserialize(&fxfs_hset_bytes).unwrap();
    assert_eq!(bincode_hset, hset);
}

#[test]
fn test_bitvec_bincode_compat() {
    // Test bit lengths across 32-bit block boundaries (0, 1, 7, 8, 31, 32, 33, 63, 64, 65, 130)
    for len in [0usize, 1, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 100, 128, 130] {
        let mut bv = bit_vec::BitVec::<u32>::from_elem(len, false);
        for i in (0..len).step_by(3) {
            bv.set(i, true);
        }
        assert_bincode_compat(&bv);

        let all_ones = bit_vec::BitVec::<u32>::from_elem(len, true);
        assert_bincode_compat(&all_ones);
    }

    // Invalid BitVec: storage length mismatch with nbits
    #[derive(Serialize)]
    struct RawBitVec {
        storage: Vec<u32>,
        nbits: usize,
    }
    let bad_len = RawBitVec { storage: vec![0], nbits: 0 };
    let bad_len_bytes = bincode_options().serialize(&bad_len).unwrap();
    assert_eq!(
        deserialize_from::<bit_vec::BitVec<u32>, _>(&mut bad_len_bytes.as_slice()),
        Err(DeserializeError::InvalidBitVec)
    );
    assert!(bincode_options().deserialize::<bit_vec::BitVec<u32>>(&bad_len_bytes).is_err());

    let dirty_trailing = RawBitVec { storage: vec![1u32 << 5], nbits: 5 };
    let dirty_trailing_bytes = bincode_options().serialize(&dirty_trailing).unwrap();
    assert_eq!(
        deserialize_from::<bit_vec::BitVec<u32>, _>(&mut dirty_trailing_bytes.as_slice()),
        Err(DeserializeError::InvalidBitVec)
    );
    assert!(bincode_options().deserialize::<bit_vec::BitVec<u32>>(&dirty_trailing_bytes).is_err());
}

#[test]
fn test_tuples_bincode_compat() {
    assert_bincode_compat(&());
    assert_bincode_compat(&(42u32,));
    assert_bincode_compat(&(10u8, -20i64));
    assert_bincode_compat(&(true, "tuple".to_owned(), Some(999u64)));
    assert_bincode_compat(&(1u16, 2u32, 3u64, vec![4i8, -5]));
}

#[test]
fn test_derived_structs_bincode_compat() {
    assert_bincode_compat(&UnitStruct);
    assert_bincode_compat(&TupleStruct(0, String::new(), None, [0; 4]));
    assert_bincode_compat(&TupleStruct(
        0xdead_beef,
        "tuple_struct".to_owned(),
        Some(u64::MAX),
        [1, 2, 3, 4],
    ));

    let mut map = BTreeMap::new();
    map.insert("k1".to_owned(), 100);
    map.insert("k2".to_owned(), 251);
    let simple = SimpleStruct {
        a: 123_456_789,
        b: "simple".to_owned(),
        c: Some(252),
        d: vec![-300, -1, 0, 1, 300],
        e: map,
    };
    assert_bincode_compat(&simple);

    let mut flags = bit_vec::BitVec::<u32>::from_elem(45, false);
    flags.set(0, true);
    flags.set(31, true);
    flags.set(32, true);
    flags.set(44, true);

    let mut tags = BTreeSet::new();
    tags.insert(1);
    tags.insert(251);
    tags.insert(65536);

    let complex = StructWithArraysAndContainers {
        id: NonZeroU64::new(42).unwrap(),
        hash: [0x5a; 32],
        range: 1024..65536,
        flags,
        tags,
        tuple: (255, -12345, true),
    };
    assert_bincode_compat(&complex);

    let generic = GenericStruct { item: simple, count: 7 };
    assert_bincode_compat(&generic);
}

#[test]
fn test_derived_enums_bincode_compat() {
    let variants = [
        ComplexEnum::Alpha,
        ComplexEnum::Beta(500, "world".to_owned()),
        ComplexEnum::Gamma { x: u64::MAX, y: true, z: [1, 2, 3, 4, 5, 6, 7, 8] },
        ComplexEnum::Nested(SimpleStruct {
            a: 1,
            b: "nested".to_owned(),
            c: None,
            d: vec![1, -1],
            e: BTreeMap::new(),
        }),
        ComplexEnum::EmptyTuple(),
        ComplexEnum::EmptyStruct {},
    ];
    for v in &variants {
        assert_bincode_compat(v);
    }

    // Trailing skipped variant
    assert_bincode_compat(&EnumWithTrailingSkip::First(42));
    assert_bincode_compat(&EnumWithTrailingSkip::Second { flag: true });
    let mut buf = Vec::new();
    assert_eq!(
        EnumWithTrailingSkip::SkippedTrailing(1).serialize_into(&mut buf),
        Err(SerializeError::SkippedVariant)
    );
    let tag2_bytes = bincode_options().serialize(&2u32).unwrap();
    assert_eq!(
        deserialize_from::<EnumWithTrailingSkip, _>(&mut tag2_bytes.as_slice()),
        Err(DeserializeError::SkippedVariant)
    );

    // Middle skipped variant: verify `bincode::serialize` -> `fxfs_serialization::deserialize_from`
    // compatibility (`serde::Serialize` preserves tag 2 for `After`).
    for val in [
        EnumWithMiddleSkip::Before(123),
        EnumWithMiddleSkip::After { name: "after".to_owned(), count: 999 },
    ] {
        let bincode_bytes = bincode_options().serialize(&val).unwrap();
        let mut fxfs_bytes = Vec::new();
        val.serialize_into(&mut fxfs_bytes).unwrap();
        assert_eq!(fxfs_bytes, bincode_bytes);
        assert_eq!(
            deserialize_from::<EnumWithMiddleSkip, _>(bincode_bytes.as_slice()).unwrap(),
            val
        );
    }

    // Invalid enum discriminant
    let invalid_tag = bincode_options().serialize(&99u32).unwrap();
    assert_eq!(
        deserialize_from::<ComplexEnum, _>(&mut invalid_tag.as_slice()),
        Err(DeserializeError::InvalidEnumTag)
    );
    assert!(bincode_options().deserialize::<ComplexEnum>(&invalid_tag).is_err());
}

#[test]
fn test_large_enum_varint_tag_bincode_compat() {
    // Verify all 251 variants (tags 0..=250)
    for variant in LargeEnum::all_variants() {
        assert_bincode_compat(&variant);
    }
    // Tag bytes 251..=255 are immediately rejected as InvalidEnumTag
    for tag in 251u8..=255 {
        assert_eq!(
            deserialize_from::<LargeEnum, _>(&mut [tag, 0, 0, 0].as_slice()),
            Err(DeserializeError::InvalidEnumTag)
        );
    }
}

#[test]
fn test_vec_array_bincode_compat() {
    let val = VecArray(vec![[0, 1, 2, 3], [252, 253, 254, 255]]);
    assert_bincode_compat(&val);
    let mut serialized = Vec::new();
    val.serialize_into(&mut serialized).unwrap();
    assert_eq!(serialized[0], 2);
}
