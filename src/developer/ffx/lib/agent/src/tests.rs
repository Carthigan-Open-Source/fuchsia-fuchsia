// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use assert_matches::assert_matches;
use ffx_config::keys::AGENT_TARGET_OWNERSHIP;
use ffx_config::test_env;
use pretty_assertions::assert_eq;

#[fuchsia::test]
fn test_activation_criteria() {
    // 1. Default: feature flag disabled, non-agent environment -> inactive
    let env_default = test_env().build().unwrap();
    assert!(!is_target_ownership_enabled(&env_default.context));
    assert!(!is_invoked_by_agent(&env_default.context));
    assert!(!is_target_ownership_active(&env_default.context));

    // 2. Agent environment, but feature flag disabled -> inactive
    let env_agent_flag_off = test_env()
        .env_var("ANTIGRAVITY_AGENT", "1")
        .env_var("ANTIGRAVITY_CONVERSATION_ID", "conv-123")
        .build()
        .unwrap();
    assert!(!is_target_ownership_enabled(&env_agent_flag_off.context));
    assert!(is_invoked_by_agent(&env_agent_flag_off.context));
    assert!(!is_target_ownership_active(&env_agent_flag_off.context));

    // 3. Feature flag enabled, but human invocation -> exempt / inactive
    let env_human_flag_on =
        test_env().runtime_config(AGENT_TARGET_OWNERSHIP, true).build().unwrap();
    assert!(is_target_ownership_enabled(&env_human_flag_on.context));
    assert!(!is_invoked_by_agent(&env_human_flag_on.context));
    assert!(!is_target_ownership_active(&env_human_flag_on.context));

    // 4. Feature flag enabled AND agent environment -> active
    let env_active = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .env_var("ANTIGRAVITY_AGENT", "1")
        .env_var("ANTIGRAVITY_CONVERSATION_ID", "conv-123")
        .build()
        .unwrap();
    assert!(is_target_ownership_enabled(&env_active.context));
    assert!(is_invoked_by_agent(&env_active.context));
    assert!(is_target_ownership_active(&env_active.context));
    assert_eq!(resolve_session_id(&env_active.context).unwrap(), "conv-123");
}

#[fuchsia::test]
fn test_session_id_resolution_priority_and_missing_error() {
    // 1. $FFX_AGENT_SESSION_ID takes priority over $ANTIGRAVITY_CONVERSATION_ID
    let env_both = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .env_var("ANTIGRAVITY_AGENT", "1")
        .env_var("FFX_AGENT_SESSION_ID", "explicit-session-override")
        .env_var("ANTIGRAVITY_CONVERSATION_ID", "agent-uuid-1234")
        .build()
        .unwrap();
    assert_eq!(resolve_session_id(&env_both.context).unwrap(), "explicit-session-override");

    // 2. Empty $FFX_AGENT_SESSION_ID falls back to $ANTIGRAVITY_CONVERSATION_ID
    let env_fallback = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .env_var("ANTIGRAVITY_AGENT", "1")
        .env_var("FFX_AGENT_SESSION_ID", "   ")
        .env_var("ANTIGRAVITY_CONVERSATION_ID", "agent-uuid-1234")
        .build()
        .unwrap();
    assert_eq!(resolve_session_id(&env_fallback.context).unwrap(), "agent-uuid-1234");

    // 3. $CLAUDE_CODE_SESSION_ID is supported as fallback when Antigravity/explicit vars are unset
    let env_claude = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .env_var("CLAUDE_CODE_SESSION_ID", "claude-session-99")
        .build()
        .unwrap();
    assert_eq!(resolve_session_id(&env_claude.context).unwrap(), "claude-session-99");

    // 4. Agent environment (e.g., $GEMINI_CLI) with no session ID set returns fatal error
    let env_missing = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .env_var("GEMINI_CLI", "1")
        .build()
        .unwrap();
    let err = resolve_session_id(&env_missing.context).unwrap_err();
    assert_matches!(err, AgentLockError::MissingSessionId);
    assert!(err.to_string().contains("$FFX_AGENT_SESSION_ID"));
}
