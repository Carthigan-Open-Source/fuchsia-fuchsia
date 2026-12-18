// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![forbid(unsafe_code)]

pub mod boot;
pub mod common;
pub mod error;
pub mod file_resolver;
pub mod info;
pub mod lock;
pub mod manifest;
pub mod plan_executor;
pub mod unlock;
pub mod util;

pub use ffx_fastboot_plan as plan;
pub use plan_executor::{FlashConfig, flash_target};
