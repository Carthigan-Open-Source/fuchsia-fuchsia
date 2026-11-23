// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::CapabilityBound;
use flyweights::{FlyByteStr, FlyStr};
use std::fmt::Debug;
use std::sync::Arc;

/// A capability that holds immutable data.
///
/// `Bytes` and `String` use pointer-sized flyweight types (`8 B` on 64-bit, with inline SSO for
/// <= 7 bytes) rather than 16-byte fat pointers (`Arc<[u8]>` / `Arc<str>`) so that `Data` and
/// `Capability` stay 16 bytes while `Int64` and `Uint64` remain inline without heap allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Data {
    Bytes(FlyByteStr),
    String(FlyStr),
    Int64(i64),
    Uint64(u64),
}

impl CapabilityBound for Data {
    fn debug_typename() -> &'static str {
        "Data"
    }
}

impl From<Arc<Data>> for crate::Capability {
    fn from(data: Arc<Data>) -> Self {
        crate::Capability::Data((*data).clone())
    }
}

impl TryFrom<crate::Capability> for Arc<Data> {
    type Error = <Data as TryFrom<crate::Capability>>::Error;

    fn try_from(capability: crate::Capability) -> Result<Self, Self::Error> {
        let data: Data = capability.try_into()?;
        Ok(Arc::new(data))
    }
}
