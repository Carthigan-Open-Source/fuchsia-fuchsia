// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` `#![forbid(unsafe_code)]` Fuchsia structured log (FXT)
//! binary encoding crate (`//sdk/vx/vx_syslog_encoding`), mirroring
//! `//src/lib/diagnostics/log/encoding/rust`.
//!
//! Re-exports generated `fidl_fuchsia_logger::{Interest, Severity}` directly
//! alongside [`RecordEncoder`] and severity normalization helpers with zero
//! heap allocation and zero runtime/channel dependencies.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod record;
mod severity;

pub use fidl_fuchsia_logger::{Interest, Severity};
pub use record::RecordEncoder;
pub use severity::{DEFAULT_SEVERITY, effective_min_severity, normalize_severity};
