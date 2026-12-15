// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Type-erased byte buffers and chunked multi-buffers.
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
//! Wrap a mutable slice in an exclusive [`BufferMut`] and shrink its active window:
//!
//! ```
//! use sapphire_buffer::BufferMut;
//!
//! let mut storage = [0u8; 8];
//! let mut buf = BufferMut::from(&mut storage[..]);
//! buf[..4].copy_from_slice(b"ping");
//! buf.truncate_back(4).unwrap();
//! assert_eq!(&*buf, b"ping");
//! ```

#![no_std]

pub mod buffer;
pub mod multibuf;
pub mod type_erase;

pub use crate::buffer::{Buffer, BufferMut, BufferView, OutOfBounds, Share};
pub use crate::multibuf::{MultiBuf, SplitError};
