// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub const REVISION_VAR: &str = "hw-revision";
pub const IS_USERSPACE_VAR: &str = "is-userspace";
pub const MAX_DOWNLOAD_SIZE_VAR: &str = "max-download-size";
pub const PRODUCT_VAR: &str = "product";

pub const LOCKED_VAR: &str = "vx-locked";

// Streaming flash variables

// Standalone
pub const STREAM_SEGMENT_SIZE: &str = "stream-segment-size";

// Takes a 'partition' argument
pub const PARTITION_SIZE: &str = "partition-size";
pub const PARTITION_START: &str = "partition-start";

// GBL capability variable and async task OEM commands
pub const VERSION_GBL_VAR: &str = "version-gbl";
pub const GBL_ENABLE_ASYNC_TASK_COMMAND: &str = "gbl-enable-async-task";
pub const GBL_DISABLE_ASYNC_TASK_COMMAND: &str = "gbl-disable-async-task";
pub const GBL_SYNC_TASKS_COMMAND: &str = "gbl-sync-tasks";

pub use ffx_fastboot_interface::caching::is_cacheable_variable;
