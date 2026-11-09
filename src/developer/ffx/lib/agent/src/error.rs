// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use thiserror::Error;

/// Errors returned by agent session identity resolution.
#[derive(Debug, Error)]
pub enum AgentLockError {
    /// Agent environment was detected, but no valid session identifier could be resolved.
    #[error(
        "Agent environment detected, but no agent session ID was found. \
         Please set $FFX_AGENT_SESSION_ID to a unique session identifier."
    )]
    MissingSessionId,
}
