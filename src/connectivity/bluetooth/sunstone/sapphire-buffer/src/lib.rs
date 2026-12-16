// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Type-erased byte buffers, pool allocators, and chunked multi-buffers.
//!
//! [`Buffer`] is a shared, cloneable, read-only byte view supporting O(1) zero-copy splitting,
//! while [`BufferMut`] is an exclusively owned mutable byte view. Both erase the concrete backing
//! handle inline without heap allocation.
//!
//! # Examples
//!
//! Wrap a borrowed slice in a shared [`Buffer`] and split it without copying:
//!
//! ```
//! use sapphire_buffer::Buffer;
//!
//! let data = [1u8, 2, 3, 4, 5];
//! let mut buf = Buffer::from(&data[..]);
//! let head = buf.split_to(2).unwrap();
//! assert_eq!(head.as_slice(), &[1, 2]);
//! assert_eq!(buf.as_slice(), &[3, 4, 5]);
//! ```
//!
//! Claim a mutable buffer from a fixed-size [`BufferPool`]:
//!
//! ```
//! use sapphire_buffer::BufferPool;
//! # use sapphire_async::pool::PoolCfg;
//! # use sapphire_collections::storage::ArrayStorage;
//! # use sapphire_sync::mutex::raw::SingleThreadMutex;
//! # struct Cfg;
//! # impl PoolCfg for Cfg {
//! #     type Storage = ArrayStorage<2>;
//! #     type Mutex = SingleThreadMutex;
//! # }
//!
//! let pool = BufferPool::<16, Cfg>::default();
//! let mut buf = pool.try_claim().unwrap();
//! buf[0..4].copy_from_slice(b"ping");
//! buf.truncate_back(12).unwrap();
//! assert_eq!(&*buf, b"ping");
//! ```

#![no_std]

pub mod buffer;
pub mod multibuf;
pub mod pool;
pub mod type_erase;

pub use crate::buffer::{Buffer, BufferMut, BufferView, OutOfBounds, Share};
pub use crate::multibuf::{MultiBuf, SplitError};
pub use crate::pool::{BufferPool, RcBufferPool};
