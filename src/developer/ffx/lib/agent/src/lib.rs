// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Agent session identity resolution for `ffx`.

mod error;
mod session;

pub use error::AgentLockError;
pub use session::{
    DEFAULT_TARGET_OWNERSHIP_ENABLED, is_invoked_by_agent, is_target_ownership_active,
    is_target_ownership_enabled, resolve_session_id,
};

#[cfg(test)]
mod tests;
