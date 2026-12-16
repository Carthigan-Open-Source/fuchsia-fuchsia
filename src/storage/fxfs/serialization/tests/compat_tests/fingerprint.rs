// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::types::{
    ComplexEnum, EnumWithMiddleSkip, EnumWithTrailingSkip, GenericStruct, LargeEnum, SimpleStruct,
    StructWithArraysAndContainers, TupleStruct, UnitStruct, VecArray,
};
use fxfs_serialization::{DeserializeError, FxfsSerialization, SerializeError, deserialize_from};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU64;
use std::ops::Range;

/// Asserts that `<T as FxfsSerialization>::fingerprint()` matches
/// `<T as fprint::TypeFingerprint>::fingerprint()`.
pub(super) fn assert_fingerprint_compat<T: FxfsSerialization + fprint::TypeFingerprint>() {
    assert_eq!(
        <T as FxfsSerialization>::fingerprint(),
        <T as fprint::TypeFingerprint>::fingerprint(),
        "fingerprint mismatch for {}",
        std::any::type_name::<T>()
    );
}

#[test]
fn test_primitives_fingerprint_compat() {
    assert_fingerprint_compat::<bool>();
    assert_fingerprint_compat::<u8>();
    assert_fingerprint_compat::<u16>();
    assert_fingerprint_compat::<u32>();
    assert_fingerprint_compat::<u64>();
    assert_fingerprint_compat::<u128>();
    assert_fingerprint_compat::<usize>();
    assert_fingerprint_compat::<i8>();
    assert_fingerprint_compat::<i16>();
    assert_fingerprint_compat::<i32>();
    assert_fingerprint_compat::<i64>();
    assert_fingerprint_compat::<i128>();
    assert_fingerprint_compat::<isize>();
    assert_fingerprint_compat::<f32>();
    assert_fingerprint_compat::<f64>();
    assert_fingerprint_compat::<String>();
    assert_fingerprint_compat::<NonZeroU64>();
}

#[test]
fn test_arrays_fingerprint_compat() {
    assert_fingerprint_compat::<[u8; 0]>();
    assert_fingerprint_compat::<[u8; 1]>();
    assert_fingerprint_compat::<[u8; 2]>();
    assert_fingerprint_compat::<[u8; 3]>();
    assert_fingerprint_compat::<[u8; 4]>();
    assert_fingerprint_compat::<[u8; 8]>();
    assert_fingerprint_compat::<[u8; 16]>();
    assert_fingerprint_compat::<[u8; 24]>();
    assert_fingerprint_compat::<[u8; 32]>();
}

#[test]
fn test_containers_and_tuples_fingerprint_compat() {
    assert_fingerprint_compat::<Option<u64>>();
    assert_fingerprint_compat::<Option<String>>();
    assert_fingerprint_compat::<Option<Option<Vec<u32>>>>();
    assert_fingerprint_compat::<Range<u32>>();
    assert_fingerprint_compat::<Range<u64>>();
    assert_fingerprint_compat::<Range<i64>>();
    assert_fingerprint_compat::<Vec<u8>>();
    assert_fingerprint_compat::<Vec<u32>>();
    assert_fingerprint_compat::<Vec<String>>();
    assert_fingerprint_compat::<Vec<Vec<u16>>>();
    assert_fingerprint_compat::<Box<u64>>();
    assert_fingerprint_compat::<Box<String>>();
    assert_fingerprint_compat::<Box<[u8]>>();
    assert_fingerprint_compat::<Box<[u64]>>();
    assert_fingerprint_compat::<Box<[String]>>();
    assert_fingerprint_compat::<BTreeMap<u64, String>>();
    assert_fingerprint_compat::<BTreeMap<String, Vec<i32>>>();
    assert_fingerprint_compat::<BTreeSet<i64>>();
    assert_fingerprint_compat::<HashMap<u32, String>>();
    assert_fingerprint_compat::<HashSet<u64>>();
    assert_fingerprint_compat::<bit_vec::BitVec<u32>>();

    // Tuples
    assert_fingerprint_compat::<()>();
    assert_fingerprint_compat::<(u32,)>();
    assert_fingerprint_compat::<(u8, i64)>();
    assert_fingerprint_compat::<(bool, String, Option<u64>)>();
    assert_fingerprint_compat::<(u16, u32, u64, Vec<i8>)>();
}

#[test]
fn test_derived_structs_fingerprint_compat() {
    assert_fingerprint_compat::<UnitStruct>();
    assert_fingerprint_compat::<TupleStruct>();
    assert_fingerprint_compat::<SimpleStruct>();
    assert_fingerprint_compat::<StructWithArraysAndContainers>();
    assert_eq!(
        GenericStruct::<SimpleStruct>::fingerprint(),
        format!("struct {{item:{},count:u32}}", <SimpleStruct as FxfsSerialization>::fingerprint())
    );
}

#[test]
fn test_derived_enums_fingerprint_compat() {
    assert_fingerprint_compat::<ComplexEnum>();
    assert_fingerprint_compat::<EnumWithTrailingSkip>();
    assert_fingerprint_compat::<EnumWithMiddleSkip>();
    assert_fingerprint_compat::<LargeEnum>();

    // Also verify EnumWithMiddleSkip variant tags and skipped variant errors
    let before_val = EnumWithMiddleSkip::Before(123);
    let mut before_bytes = Vec::new();
    before_val.serialize_into(&mut before_bytes).unwrap();
    assert_eq!(before_bytes.len() as u64, before_val.serialized_size());
    assert_eq!(
        deserialize_from::<EnumWithMiddleSkip, _>(&mut before_bytes.as_slice()).unwrap(),
        before_val
    );

    let after_val = EnumWithMiddleSkip::After { name: "after".to_owned(), count: 999 };
    let mut after_bytes = Vec::new();
    after_val.serialize_into(&mut after_bytes).unwrap();
    assert_eq!(after_bytes.len() as u64, after_val.serialized_size());
    assert_eq!(after_bytes[0], 2);
    assert_eq!(
        deserialize_from::<EnumWithMiddleSkip, _>(&mut after_bytes.as_slice()).unwrap(),
        after_val
    );

    let mut buf = Vec::new();
    assert_eq!(
        EnumWithMiddleSkip::SkippedMiddle(42).serialize_into(&mut buf),
        Err(SerializeError::SkippedVariant)
    );
    assert_eq!(
        EnumWithMiddleSkip::SkippedEnd.serialize_into(&mut buf),
        Err(SerializeError::SkippedVariant)
    );
    assert_eq!(
        deserialize_from::<EnumWithMiddleSkip, _>(&mut [1u8].as_slice()),
        Err(DeserializeError::SkippedVariant)
    );
}

#[test]
fn test_vec_array_fingerprint_compat() {
    assert_fingerprint_compat::<VecArray>();
    assert_eq!(<VecArray as FxfsSerialization>::fingerprint(), "struct {Vec<[u8;4]>}");
}
