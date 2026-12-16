// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::serialized_types::{Version, Versioned, VersionedLatest, versioned_type};
use fprint::TypeFingerprint;
use serde::{Deserialize, Serialize};
use std::io::Cursor;

// Note we don't use the standard serialized_types::EARLIEST_SUPPORTED_VERSION for tests.
const EARLIEST_SUPPORTED_VERSION: Version = Version { major: 1, minor: 0 };

// Note we don't use the standard serialized_types::LATEST_VERSION for tests.
const LATEST_VERSION: Version = Version { major: 4, minor: 2 };

#[derive(Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
struct FooV1 {
    a: u32,
}
#[derive(Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
struct FooV2 {
    a: u32,
    b: u8,
}
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
struct FooV3 {
    a: u32,
    c: u64,
}
impl From<FooV1> for FooV2 {
    fn from(f: FooV1) -> Self {
        FooV2 { a: f.a, b: 1 }
    }
}
impl From<FooV2> for FooV3 {
    fn from(f: FooV2) -> Self {
        FooV3 { a: f.a, c: (f.b as u64) << 8 }
    }
}

versioned_type! {
    4.. => FooV3,
    3.. => FooV2,
    1.. => FooV1,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
struct SingleV2 {
    x: u32,
}

versioned_type! {
    2.. => SingleV2,
}

#[test]
fn test_deserialize_from_version() {
    let f1 = FooV1 { a: 1 };
    let f2 = FooV2 { a: 1, b: 1 };
    let f3 = FooV3 { a: 1, c: 256 };

    let mut v: Vec<u8> = Vec::new();
    // Note we do this by hand because Versioned::serialize_into will use the latest serializer
    // and we do NOT want varint encoding here.
    bincode::serialize_into(&mut v, &f1).expect("FooV1");
    assert_eq!(
        FooV3::deserialize_from_version(&mut Cursor::new(&v), EARLIEST_SUPPORTED_VERSION)
            .expect("Deserialize FooV1"),
        f3
    );

    let mut v: Vec<u8> = Vec::new();
    f2.serialize_into(&mut v).expect("FooV2");
    assert_eq!(
        FooV3::deserialize_from_version(&mut Cursor::new(&v), Version { major: 3, minor: 0 })
            .expect("Deserialize FooV2"),
        f3
    );

    let mut v: Vec<u8> = Vec::new();
    f3.serialize_into(&mut v).expect("FooV3");
    assert_eq!(
        FooV3::deserialize_from_version(&mut Cursor::new(&v), LATEST_VERSION)
            .expect("Deserialize FooV3"),
        f3
    );

    // Future version (> LATEST_VERSION) and too-old version (< earliest arm).
    let future_err =
        FooV3::deserialize_from_version(&mut Cursor::new(&v), Version { major: 5, minor: 0 })
            .expect_err("future version should fail");
    assert!(future_err.to_string().contains("Invalid future version"), "unexpected: {future_err}");
    let old_err =
        FooV3::deserialize_from_version(&mut Cursor::new(&v), Version { major: 0, minor: 0 })
            .expect_err("unsupported old version should fail");
    assert!(old_err.to_string().contains("Unsupported version"), "unexpected: {old_err}");

    // Single-version type: latest range succeeds, out-of-range versions fail.
    let single = SingleV2 { x: 42 };
    let mut single_bytes = Vec::new();
    single.serialize_into(&mut single_bytes).expect("SingleV2");
    for major in [2, LATEST_VERSION.major] {
        assert_eq!(
            SingleV2::deserialize_from_version(
                &mut Cursor::new(&single_bytes),
                Version { major, minor: 0 },
            )
            .expect("Deserialize SingleV2"),
            single
        );
    }
    let single_old_err = SingleV2::deserialize_from_version(
        &mut Cursor::new(&single_bytes),
        Version { major: 1, minor: 0 },
    )
    .expect_err("single-version old major should fail");
    assert!(
        single_old_err.to_string().contains("Unsupported version"),
        "unexpected: {single_old_err}"
    );
    let single_future_err = SingleV2::deserialize_from_version(
        &mut Cursor::new(&single_bytes),
        Version { major: 5, minor: 0 },
    )
    .expect_err("single-version future major should fail");
    assert!(
        single_future_err.to_string().contains("Invalid future version"),
        "unexpected: {single_future_err}"
    );
}
