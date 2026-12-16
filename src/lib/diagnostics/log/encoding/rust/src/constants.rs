// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub(crate) const PID: &str = "pid";
pub(crate) const TID: &str = "tid";
pub(crate) const TAG: &str = "tag";
pub(crate) const NUM_DROPPED: &str = "num_dropped";
pub(crate) const MESSAGE: &str = "message";
pub(crate) const FILE: &str = "file";
pub(crate) const LINE: &str = "line";

/// Argument name for the component moniker in FXT manifest records.
pub const MONIKER: &str = "moniker";
/// Argument name for the component URL in FXT manifest records.
pub const URL: &str = "url";
/// Rolled out count field for log records provided by the archivist.
pub const ROLLED_OUT: &str = "rolled_out";

/// Argument name for the Android log buffer ID (`log_id_t`) in decoded raw Android log records.
pub const ANDROID_LID: &str = "android_lid";
/// Argument name for the Android sender UID in decoded raw Android log records.
pub const ANDROID_UID: &str = "android_uid";
/// Argument name for the Android wall-clock timestamp seconds in decoded raw Android log records.
pub const ANDROID_SEC: &str = "android_sec";
/// Argument name for the Android wall-clock timestamp nanoseconds in decoded raw Android log
/// records.
pub const ANDROID_NSEC: &str = "android_nsec";

/// Size of the FXT header.
pub const FXT_HEADER_SIZE: usize = 8;

/// The component URL of the archivist.
pub const ARCHIVIST_URL: &str = "fuchsia-boot:///archivist#meta/archivist.cm";

/// The tracing format supports many types of records, we're sneaking in as a log message.
pub const TRACING_FORMAT_LOG_RECORD_TYPE: u8 = 9;
