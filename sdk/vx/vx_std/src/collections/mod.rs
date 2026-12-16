// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Runtime-seeded collections (`HashMap`, `HashSet`, sealed `Key` trait, and the
//! two non-generic verified cores [`RawU64Map`] and [`RawBytesMap`]).

pub mod hash_map;
pub mod hash_set;
pub mod key;
pub(crate) mod raw_bytes_map;
pub(crate) mod raw_table;
pub(crate) mod raw_u64_map;

pub use hash_map::HashMap;
pub use hash_set::HashSet;
pub use key::{Key, KeyQuery, KeyRepr};
pub use raw_bytes_map::RawBytesMap;
pub use raw_table::{hash_bytes_seeded, hash_u64_seeded};
pub use raw_u64_map::RawU64Map;
