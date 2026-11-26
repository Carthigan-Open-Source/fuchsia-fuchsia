// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fprint::TypeFingerprint;
use fxfs_serialization::FxfsSerialization;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::ops::Range;

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub struct UnitStruct;

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub struct TupleStruct(pub u32, pub String, pub Option<u64>, pub [u8; 4]);

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub struct SimpleStruct {
    pub a: u64,
    pub b: String,
    pub c: Option<u32>,
    pub d: Vec<i16>,
    pub e: BTreeMap<String, u64>,
}

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub struct StructWithArraysAndContainers {
    pub id: NonZeroU64,
    pub hash: [u8; 32],
    pub range: Range<u64>,
    pub flags: bit_vec::BitVec<u32>,
    pub tags: BTreeSet<u32>,
    pub tuple: (u8, i32, bool),
}

#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize, FxfsSerialization)]
pub struct GenericStruct<T> {
    pub item: T,
    pub count: u32,
}

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub enum ComplexEnum {
    Alpha,
    Beta(u32, String),
    Gamma { x: u64, y: bool, z: [u8; 8] },
    Nested(SimpleStruct),
    EmptyTuple(),
    EmptyStruct {},
}

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub enum EnumWithTrailingSkip {
    First(u64),
    Second {
        flag: bool,
    },
    #[serde(skip)]
    #[fxfs_serialize(skip)]
    SkippedTrailing(u32),
}

// `EnumWithMiddleSkip` intentionally omits `Deserialize` (and only derives `Serialize`):
// `serde_derive` numbers enum variants asymmetrically across non-trailing `#[serde(skip)]`
// variants: `Serialize` keeps the original declaration indices (`After` = 2), whereas
// `Deserialize` filters out skipped variants before enumerating (`After` = 1), so a middle-skipped
// enum cannot roundtrip in `bincode`. `fxfs_serialization` consistently preserves declaration-order
// tags (`After` = 2) on both serialize and deserialize, matching `serde::Serialize` and
// `type-fprint`.
#[derive(Debug, PartialEq, Eq, Clone, Serialize, TypeFingerprint, FxfsSerialization)]
pub enum EnumWithMiddleSkip {
    Before(u64),
    #[serde(skip)]
    #[fxfs_serialize(skip)]
    SkippedMiddle(u64),
    After {
        name: String,
        count: u32,
    },
    #[serde(skip)]
    #[fxfs_serialize(skip)]
    SkippedEnd,
}

// Generate an enum with the maximum 251 variants (tags 0..=250).
macro_rules! define_large_enum {
    ($($var:ident),* $(,)?) => {
        #[derive(
            Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
        )]
        pub enum LargeEnum {
            $($var(u16),)*
        }

        impl LargeEnum {
            pub fn all_variants() -> Vec<Self> {
                let constructors: &[fn(u16) -> Self] = &[$(Self::$var),*];
                constructors.iter().enumerate().map(|(i, f)| f(i as u16)).collect()
            }
        }
    };
}

define_large_enum!(
    V0, V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20,
    V21, V22, V23, V24, V25, V26, V27, V28, V29, V30, V31, V32, V33, V34, V35, V36, V37, V38, V39,
    V40, V41, V42, V43, V44, V45, V46, V47, V48, V49, V50, V51, V52, V53, V54, V55, V56, V57, V58,
    V59, V60, V61, V62, V63, V64, V65, V66, V67, V68, V69, V70, V71, V72, V73, V74, V75, V76, V77,
    V78, V79, V80, V81, V82, V83, V84, V85, V86, V87, V88, V89, V90, V91, V92, V93, V94, V95, V96,
    V97, V98, V99, V100, V101, V102, V103, V104, V105, V106, V107, V108, V109, V110, V111, V112,
    V113, V114, V115, V116, V117, V118, V119, V120, V121, V122, V123, V124, V125, V126, V127, V128,
    V129, V130, V131, V132, V133, V134, V135, V136, V137, V138, V139, V140, V141, V142, V143, V144,
    V145, V146, V147, V148, V149, V150, V151, V152, V153, V154, V155, V156, V157, V158, V159, V160,
    V161, V162, V163, V164, V165, V166, V167, V168, V169, V170, V171, V172, V173, V174, V175, V176,
    V177, V178, V179, V180, V181, V182, V183, V184, V185, V186, V187, V188, V189, V190, V191, V192,
    V193, V194, V195, V196, V197, V198, V199, V200, V201, V202, V203, V204, V205, V206, V207, V208,
    V209, V210, V211, V212, V213, V214, V215, V216, V217, V218, V219, V220, V221, V222, V223, V224,
    V225, V226, V227, V228, V229, V230, V231, V232, V233, V234, V235, V236, V237, V238, V239, V240,
    V241, V242, V243, V244, V245, V246, V247, V248, V249, V250,
);

#[derive(
    Debug, PartialEq, Eq, Clone, Serialize, Deserialize, TypeFingerprint, FxfsSerialization,
)]
pub struct VecArray(pub Vec<[u8; 4]>);
