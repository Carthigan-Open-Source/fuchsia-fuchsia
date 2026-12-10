// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// A variant that fills the device, inducing disk-full errors and tries to avoid the page-cache.
pub mod aggressive;
/// Default variant that exercises all basic file operations while cycling volume usage between
/// 80% and 100% (`ENOSPC`) for a ~90% average fill.
pub mod gentle;
/// Mobile-realistic variant modeled on mobile storage telemetry (cold immutable
/// anchors, hot/warm churn skew, random 4 KiB CoW overwrites, and bimodal write sizes).
pub mod mobile;

// LINT.IfChange(dirent_cache_limit)
/// Matches Fxfs `DIRENT_CACHE_LIMIT` in `src/storage/fxfs/platform/src/fuchsia/volume.rs`.
pub(crate) const DIRENT_CACHE_LIMIT: usize = 2000;
// LINT.ThenChange(//src/storage/fxfs/platform/src/fuchsia/volume.rs:dirent_cache_limit)
