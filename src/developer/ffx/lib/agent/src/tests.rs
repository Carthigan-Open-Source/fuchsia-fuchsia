// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use assert_matches::assert_matches;
use ffx_config::environment::ExecutableKind;
use ffx_config::keys::{AGENT_LOCK_DIR, AGENT_TARGET_OWNERSHIP};
use ffx_config::{EnvironmentContext, TestEnv, test_env};
use pretty_assertions::assert_eq;
use std::path::Path;
use tempfile::tempdir;

fn test_lock_env(lock_dir_path: &Path) -> TestEnv {
    test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .runtime_config(AGENT_LOCK_DIR, lock_dir_path.to_str().unwrap())
        .build()
        .unwrap()
}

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

#[fuchsia::test]
fn test_lock_dir_bypasses_isolate_dir_and_supports_config_override() {
    let fake_run_user = tempdir().unwrap();
    let fake_tmp = tempdir().unwrap();

    assert_eq!(
        lock::default_lock_dir_with_bases(1000, fake_run_user.path(), fake_tmp.path()),
        fake_tmp.path().join("ffx-agent-locks-1000")
    );
    std::fs::create_dir_all(fake_run_user.path().join("1000")).unwrap();
    assert_eq!(
        lock::default_lock_dir_with_bases(1000, fake_run_user.path(), fake_tmp.path()),
        fake_run_user.path().join("1000/ffx/agent-locks")
    );

    let env_unconfigured = test_env().build().unwrap();
    let expected_default = lock_dir(&env_unconfigured.context);
    let isolate_data_path = env_unconfigured.context.get_data_path().unwrap();
    assert!(!expected_default.starts_with(&isolate_data_path));

    let env_strict =
        EnvironmentContext::strict(ExecutableKind::MainFfx, Default::default()).unwrap();
    assert_eq!(lock_dir(&env_strict), expected_default);

    let custom_dir = tempdir().unwrap();
    let env_override = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .runtime_config(AGENT_LOCK_DIR, custom_dir.path().to_str().unwrap())
        .build()
        .unwrap();
    assert_eq!(lock_dir(&env_override.context), custom_dir.path());

    let mut strict_args = ffx_config::ConfigMap::new();
    strict_args.insert(
        "agent".to_string(),
        serde_json::json!({ "lock_dir": custom_dir.path().to_str().unwrap() }),
    );
    let env_strict_configured =
        EnvironmentContext::strict(ExecutableKind::MainFfx, strict_args).unwrap();
    assert_eq!(lock_dir(&env_strict_configured), custom_dir.path());
}

#[fuchsia::test]
fn test_serial_validation() {
    let dir = tempdir().unwrap();
    let env = test_lock_env(dir.path());

    for bad_serial in
        ["", "foo/bar", "foo\0bar", "SER\x1b[31m", "SER\r\n", "SER\x7f", "SER\t", "SER\u{009b}"]
    {
        assert!(!is_valid_serial(bad_serial), "expected invalid: {bad_serial:?}");
        assert_matches!(
            claim_target(&env.context, bad_serial, "session-a"),
            Err(AgentLockError::InvalidTarget(ref s)) if s == bad_serial
        );
        assert_matches!(
            verify_target_ownership(&env.context, bad_serial, "session-a"),
            Err(AgentLockError::InvalidTarget(ref s)) if s == bad_serial
        );
        assert_matches!(
            release_target(&env.context, bad_serial, Some("session-a")),
            Err(AgentLockError::InvalidTarget(ref s)) if s == bad_serial
        );
        assert_matches!(
            release_target(&env.context, bad_serial, None),
            Err(AgentLockError::InvalidTarget(ref s)) if s == bad_serial
        );
    }

    assert!(is_valid_serial("vendor:123-456.789"));

    // Vendor serials with colons, dashes, dots, or arbitrary length are accepted verbatim
    claim_target(&env.context, "vendor:123-456.789", "session-a").unwrap();
    verify_target_ownership(&env.context, "vendor:123-456.789", "session-a").unwrap();
    release_target(&env.context, "vendor:123-456.789", Some("session-a")).unwrap();
}

#[fuchsia::test]
fn test_claim_verify_and_release_lifecycle() {
    let dir = tempdir().unwrap();
    let env = test_lock_env(dir.path());

    // Initially unclaimed -> verify_target_ownership and release_target fail with NotClaimed
    assert_matches!(
        verify_target_ownership(&env.context, "12345ABC", "session-a"),
        Err(AgentLockError::NotClaimed(ref s)) if s == "12345ABC"
    );
    assert_matches!(
        release_target(&env.context, "12345ABC", Some("session-a")),
        Err(AgentLockError::NotClaimed(ref s)) if s == "12345ABC"
    );
    assert_matches!(
        claim_target(&env.context, "12345ABC", "   "),
        Err(AgentLockError::MissingSessionId)
    );

    // Claim target for session-a creates `<serial>.lock` containing the session ID
    claim_target(&env.context, "12345ABC", "session-a").unwrap();
    let on_disk_path = dir.path().join("12345ABC.lock");
    assert_eq!(std::fs::read_to_string(&on_disk_path).unwrap(), "session-a");

    // verify_target_ownership succeeds for session-a and fails for session-b with ClaimedByOther
    verify_target_ownership(&env.context, "12345ABC", "session-a").unwrap();
    assert_matches!(
        verify_target_ownership(&env.context, "12345ABC", "session-b"),
        Err(AgentLockError::ClaimedByOther { ref serial, ref owner })
            if serial == "12345ABC" && owner == "session-a"
    );

    // Re-claiming by the same session ("session-a") succeeds idempotently
    claim_target(&env.context, "12345ABC", "session-a").unwrap();

    // Claiming by another session ("session-b") fails with ClaimedByOther
    assert_matches!(
        claim_target(&env.context, "12345ABC", "session-b"),
        Err(AgentLockError::ClaimedByOther { ref serial, ref owner })
            if serial == "12345ABC" && owner == "session-a"
    );

    // Agent "session-b" cannot release "session-a"'s claim
    assert_matches!(
        release_target(&env.context, "12345ABC", Some("session-b")),
        Err(AgentLockError::ClaimedByOther { ref serial, ref owner })
            if serial == "12345ABC" && owner == "session-a"
    );

    // Release by owning session ("session-a") succeeds and removes the lockfile
    release_target(&env.context, "12345ABC", Some("session-a")).unwrap();
    assert!(!on_disk_path.exists());

    // Unconditional release (`None`) releases any session's claim and fails with NotClaimed when absent
    claim_target(&env.context, "EM-999", "subagent-1").unwrap();
    release_target(&env.context, "EM-999", None).unwrap();
    assert_matches!(
        release_target(&env.context, "EM-999", None),
        Err(AgentLockError::NotClaimed(ref s)) if s == "EM-999"
    );
}

#[fuchsia::test]
fn test_error_display_escapes_control_characters_and_omits_invalid_cli_commands() {
    let invalid = AgentLockError::InvalidTarget("bad\x1b[31m\0\x7f\t\u{009b}".to_string());
    assert_eq!(
        invalid.to_string(),
        "Invalid target serial number 'bad\\u{1b}[31m\\u{0}\\u{7f}\\t\\u{9b}'."
    );

    for (raw, escaped) in [
        ("SER\x1b[32m", "SER\\u{1b}[32m"),
        ("SER\x7f", "SER\\u{7f}"),
        ("SER\t", "SER\\t"),
        ("SER\u{009b}", "SER\\u{9b}"),
        ("", ""),
        ("foo/bar", "foo/bar"),
    ] {
        assert_eq!(
            AgentLockError::NotClaimed(raw.to_string()).to_string(),
            format!(
                "Target 'id:{escaped}' is not claimed. \
                 Serial is invalid and cannot be claimed via the CLI."
            )
        );
        assert_eq!(
            AgentLockError::ClaimedByOther {
                serial: raw.to_string(),
                owner: "own\x1b[0m".to_string(),
            }
            .to_string(),
            format!(
                "Target 'id:{escaped}' is currently claimed by agent session 'own\\u{{1b}}[0m'.\n\
                 Please try communicating with the owning agent, or ask the user to remove the \
                 lockfile manually (serial is invalid and cannot be released via the CLI)."
            )
        );
    }

    assert_eq!(
        AgentLockError::ClaimedByOther {
            serial: "SER\r\n".to_string(),
            owner: "own\x1b[0m".to_string(),
        }
        .to_string(),
        "Target 'id:SER\\r\\n' is currently claimed by agent session 'own\\u{1b}[0m'.\n\
         Please try communicating with the owning agent, or ask the user to remove the \
         lockfile manually (serial is invalid and cannot be released via the CLI)."
    );

    // Valid serial with a control-character owner escapes the owner without suppressing the CLI command.
    assert_eq!(
        AgentLockError::ClaimedByOther {
            serial: "SER-1".to_string(),
            owner: "own\x1b[31m\r\n".to_string(),
        }
        .to_string(),
        "Target 'id:SER-1' is currently claimed by agent session 'own\\u{1b}[31m\\r\\n'.\n\
         Please try communicating with the owning agent, or ask the user to run `ffx agent release id:SER-1`."
    );
}

#[fuchsia::test]
fn test_error_display_quotes_cli_commands() {
    assert_eq!(
        AgentLockError::NotClaimed("CONFLICT-DUT:1.2_a+b".to_string()).to_string(),
        "Target 'id:CONFLICT-DUT:1.2_a+b' is not claimed. \
         Claim it first via `ffx agent claim id:CONFLICT-DUT:1.2_a+b`."
    );
    assert_eq!(
        AgentLockError::NotClaimed("foo bar".to_string()).to_string(),
        "Target 'id:foo bar' is not claimed. Claim it first via `ffx agent claim 'id:foo bar'`."
    );
    assert_eq!(
        AgentLockError::NotClaimed("sérîal".to_string()).to_string(),
        "Target 'id:sérîal' is not claimed. Claim it first via `ffx agent claim 'id:sérîal'`."
    );
    assert_eq!(
        AgentLockError::NotClaimed("foo;rm -rf 'x'".to_string()).to_string(),
        "Target 'id:foo;rm -rf 'x'' is not claimed. \
         Claim it first via `ffx agent claim 'id:foo;rm -rf '\\''x'\\'''`."
    );
    assert_eq!(
        AgentLockError::NotClaimed("ser`cmd`".to_string()).to_string(),
        "Target 'id:ser`cmd`' is not claimed. \
         Claim it first via `` ffx agent claim 'id:ser`cmd`' ``."
    );
    assert_eq!(
        AgentLockError::NotClaimed("ser``cmd".to_string()).to_string(),
        "Target 'id:ser``cmd' is not claimed. \
         Claim it first via ``` ffx agent claim 'id:ser``cmd' ```."
    );
    assert_eq!(
        AgentLockError::ClaimedByOther {
            serial: "$(id)".to_string(),
            owner: "session-a".to_string(),
        }
        .to_string(),
        "Target 'id:$(id)' is currently claimed by agent session 'session-a'.\n\
         Please try communicating with the owning agent, or ask the user to run `ffx agent release 'id:$(id)'`."
    );
}

fn build_agent_ownership_env(lock_dir: &Path, session_id: Option<&str>) -> TestEnv {
    let mut builder = test_env()
        .runtime_config(AGENT_TARGET_OWNERSHIP, true)
        .runtime_config(AGENT_LOCK_DIR, lock_dir.to_str().unwrap())
        .env_var("ANTIGRAVITY_AGENT", "1");
    if let Some(id) = session_id {
        builder = builder.env_var("ANTIGRAVITY_CONVERSATION_ID", id);
    }
    builder.build().unwrap()
}

#[fuchsia::test]
fn test_target_serial_required_formatting_and_command_error() {
    for target in [None, Some(String::new())] {
        let msg = AgentLockError::TargetSerialRequired { target }.to_string();
        assert!(msg.contains("the target has no verifiable serial number"), "{msg}");
        assert!(msg.contains("-t id:<serial>"), "{msg}");
    }

    let named_msg =
        AgentLockError::TargetSerialRequired { target: Some("127.0.0.1:22".to_string()) }
            .to_string();
    assert!(named_msg.contains(r#"target "127.0.0.1:22""#), "{named_msg}");

    let escaped_msg = AgentLockError::TargetSerialRequired {
        target: Some("café\x1b[31m\r\n\x7f\u{009b}".to_string()),
    }
    .to_string();
    assert!(
        !escaped_msg.contains('\x1b')
            && !escaped_msg.contains('\r')
            && !escaped_msg.contains('\n')
            && !escaped_msg.contains('\x7f')
            && !escaped_msg.contains('\u{009b}'),
        "{escaped_msg}"
    );
    assert!(escaped_msg.contains("café"), "{escaped_msg}");

    for variant in [
        AgentLockError::MissingSessionId,
        AgentLockError::InvalidTarget("bad/serial".to_string()),
        AgentLockError::NotClaimed("SER123".to_string()),
        AgentLockError::ClaimedByOther {
            serial: "SER123".to_string(),
            owner: "other-session".to_string(),
        },
        AgentLockError::TargetSerialRequired { target: None },
    ] {
        let cmd_err: ffx_command_error::Error = variant.into();
        assert!(matches!(cmd_err, ffx_command_error::Error::User(_)), "{cmd_err:?}");
    }

    let io_err: ffx_command_error::Error =
        AgentLockError::Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
            .into();
    assert!(matches!(io_err, ffx_command_error::Error::Unexpected(_)), "{io_err:?}");
}

#[fuchsia::test]
fn test_enforce_target_serial_ownership() {
    let lock_dir = tempdir().unwrap();
    let agent_flag_off = test_env()
        .runtime_config(AGENT_LOCK_DIR, lock_dir.path().to_str().unwrap())
        .env_var("ANTIGRAVITY_AGENT", "1")
        .env_var("ANTIGRAVITY_CONVERSATION_ID", "session-a")
        .build()
        .unwrap();
    let human_flag_on = test_lock_env(lock_dir.path());

    for env in [&agent_flag_off, &human_flag_on] {
        enforce_target_serial_ownership(&env.context, None, None).unwrap();
        enforce_target_serial_ownership(&env.context, Some("UNCLAIMED"), Some("node")).unwrap();
    }

    let env_a = build_agent_ownership_env(lock_dir.path(), Some("session-a"));
    let env_b = build_agent_ownership_env(lock_dir.path(), Some("session-b"));
    let env_no_session = build_agent_ownership_env(lock_dir.path(), None);

    assert_matches!(
        enforce_target_serial_ownership(&env_a.context, None, Some("127.0.0.1:22")),
        Err(AgentLockError::TargetSerialRequired { target: Some(ref t) }) if t == "127.0.0.1:22"
    );
    assert_matches!(
        enforce_target_serial_ownership(&env_a.context, Some(""), Some("")),
        Err(AgentLockError::TargetSerialRequired { target: None })
    );
    assert_matches!(
        enforce_target_serial_ownership(&env_no_session.context, Some("SER123"), None),
        Err(AgentLockError::MissingSessionId)
    );
    assert_matches!(
        enforce_target_serial_ownership(&env_a.context, Some("bad/serial"), None),
        Err(AgentLockError::InvalidTarget(ref s)) if s == "bad/serial"
    );
    assert_matches!(
        enforce_target_serial_ownership(&env_a.context, Some("SER123"), Some("node-a")),
        Err(AgentLockError::NotClaimed(ref s)) if s == "SER123"
    );

    claim_target(&env_a.context, "SER123", "session-a").unwrap();
    enforce_target_serial_ownership(&env_a.context, Some("SER123"), Some("node-a")).unwrap();

    assert_matches!(
        enforce_target_serial_ownership(&env_b.context, Some("SER123"), Some("node-a")),
        Err(AgentLockError::ClaimedByOther { ref serial, ref owner })
            if serial == "SER123" && owner == "session-a"
    );
}
