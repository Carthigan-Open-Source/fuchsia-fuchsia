// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` Fuchsia structured logging SDK crate (`//sdk/vx/vx_syslog`).
//!
//! 100% `#![forbid(unsafe_code)]` crate-wide (zero raw Layer-4 syscalls):
//! - Re-exports FXT encoding and generated `fuchsia.diagnostics.types` types
//!   from `//sdk/vx/vx_syslog_encoding`.
//! - `transport`: [`IobTransport`] over `vx_zx::Iob::write` (`zx_iob_writev`)
//!   and [`LogTransport`] trait.
//! - `logsink`: Non-blocking `fidl_fuchsia_logger::LogSinkAsyncProxy` connection
//!   and `OnInit` event handling over `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink`.
//! - `logger`: Generic [`Logger`] and [`ZxLogger`].
//! - `client`: Owned [`SyslogClient`] retaining both `LogSinkAsyncProxy` and [`ZxLogger`].
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod client;
mod logger;
mod logsink;
mod transport;

pub use client::SyslogClient;
pub use logger::{Logger, ZxLogger};
pub use transport::{IobTransport, LogTransport};
pub use vx_syslog_encoding::{
    DEFAULT_SEVERITY, Interest, RecordEncoder, Severity, effective_min_severity, normalize_severity,
};
