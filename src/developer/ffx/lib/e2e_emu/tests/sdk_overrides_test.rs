// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_config::environment::ExecutableKind;
use ffx_config::{ConfigMap, EnvironmentContext};
use ffx_e2e_emu::configure_sdk_overrides;
use ffx_isolate::Isolate;
use std::collections::HashMap;
use std::env;

#[fuchsia::test]
async fn test_sdk_overrides_without_exported_core() {
    let cwd = env::current_dir().expect("current directory");
    assert!(
        !cwd.join("sdk/exported/core").exists(),
        "test must run without sdk/exported/core staged"
    );

    let tmp_dir = tempfile::TempDir::new().expect("create temp dir");
    let fake_qemu = tmp_dir.path().join("fake_qemu");
    std::fs::write(&fake_qemu, "#!/bin/sh\n").expect("write fake_qemu");

    let overrides_path = tmp_dir.path().join("sdk_overrides.json");
    let overrides = HashMap::from([("qemu_internal", fake_qemu.to_string_lossy().into_owned())]);
    std::fs::write(&overrides_path, serde_json::to_string(&overrides).unwrap())
        .expect("write sdk_overrides.json");

    let env_context =
        EnvironmentContext::detect(ExecutableKind::Test, ConfigMap::new(), &cwd, None, false)
            .expect("detect env context");
    let ssh_key = tmp_dir.path().join("ssh_key");
    let isolate = Isolate::new_in_test("sdk-overrides-test", ssh_key, &env_context)
        .await
        .expect("create isolate");

    configure_sdk_overrides(&isolate, &overrides_path.to_string_lossy())
        .await
        .expect("configure sdk overrides");

    // Reload EnvironmentContext from the isolate's .ffx_env (as spawned ffx
    // subcommands do) and verify get_host_tool resolves qemu_internal without
    // sdk/exported/core/meta/manifest.json.
    let reloaded_ctx = EnvironmentContext::isolated(
        ExecutableKind::Test,
        isolate.dir().to_owned(),
        HashMap::new(),
        ConfigMap::new(),
        Some(isolate.dir().join(".ffx_env")),
        None,
        false,
    )
    .expect("reload isolated context");

    let resolved = ffx_config::get_host_tool(&reloaded_ctx, "qemu_internal")
        .expect("get_host_tool(qemu_internal) should succeed without sdk/exported/core");
    assert_eq!(resolved, fake_qemu);
}
