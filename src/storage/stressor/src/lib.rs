// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// A variant that fills the device, inducing disk-full errors and tries to avoid the page-cache.
pub mod aggressive;
/// Default variant that exercises all basic file operations while cycling volume usage between
/// 80% and 100% (`ENOSPC`) for a ~90% average fill.
pub mod gentle;
