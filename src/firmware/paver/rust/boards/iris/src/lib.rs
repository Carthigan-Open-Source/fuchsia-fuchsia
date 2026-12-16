// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Board-specific Rust paver library for Iris.

pub mod boot_manager;
pub mod devinfo;
pub mod partition;
pub mod paver;
pub mod ufs;

pub use paver::new_paver;
