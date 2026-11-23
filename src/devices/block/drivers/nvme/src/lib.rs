// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rust NVMe block driver library.

#![deny(clippy::await_holding_lock)]
#![cfg_attr(test, recursion_limit = "256")]

pub mod commands;
pub mod controller;
pub mod driver;
mod inspect;
pub mod io_processor;
pub mod namespace;
pub mod queue;
pub mod queue_pair;
pub mod registers;

#[cfg(test)]
mod testing;
