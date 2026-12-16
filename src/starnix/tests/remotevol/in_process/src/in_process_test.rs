// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use component_events::events::{EventStream, ExitStatus, Stopped};
use component_events::matcher::EventMatcher;
use fidl_fuchsia_component::{CreateChildArgs, RealmProxy};
use fidl_fuchsia_component_decl::{Child, CollectionRef, StartupMode};
use fuchsia_component_test::{RealmBuilder, RealmBuilderParams};
use log::info;
use remotevol_fuchsia_test_util::{
    PROGRAM_COLLECTION, is_starnix_volume_mounted, wait_for_starnix_volume_to_be_mounted,
};

const SEED_PROGRAM: &str = "seed_volume";
const CHECK_PROGRAM: &str = "check_volume";
const REALM_NAME: &str = "in_process_remotevol";
const EXTRA_FEATURES_CONFIG: &str = "fuchsia.starnix.config.container.ExtraFeatures";

/// Boots the container realm (either with default fuchsia.io remotevol or with
/// `remotevol_in_process`), runs `program` to clean exit, destroys the realm, and asserts that
/// `test-fxfs` synchronously unmounted the volume before `realm.destroy` returned.
async fn boot_and_run_program(events: &mut EventStream, program: &str, in_process: bool) {
    info!("starting realm (in_process={in_process})");
    let builder = RealmBuilder::with_params(
        RealmBuilderParams::new()
            .realm_name(REALM_NAME)
            .from_relative_url("#meta/kernel_with_container.cm"),
    )
    .await
    .unwrap();

    if !in_process {
        let mut config_decl = builder.get_component_decl("config").await.unwrap();
        let extra_features = config_decl
            .capabilities
            .iter_mut()
            .find_map(|cap| match cap {
                cm_rust::CapabilityDecl::Config(c) if c.name.as_str() == EXTRA_FEATURES_CONFIG => {
                    Some(c)
                }
                _ => None,
            })
            .expect("missing ExtraFeatures config capability");
        extra_features.value =
            cm_rust::ConfigValue::Vector(cm_rust::ConfigVectorValue::StringVector(Box::new([])));
        builder.replace_component_decl("config", config_decl).await.unwrap();
    }

    let realm = builder.build().await.unwrap();
    info!(realm_moniker:% = realm.root.child_name(); "started");

    // Start the debian container, which mounts the volume.
    realm.root.connect_to_binder().expect("failed to connect to binder");
    wait_for_starnix_volume_to_be_mounted().await;

    info!("starting {program}");
    let test_realm: RealmProxy = realm.root.connect_to_protocol_at_exposed_dir().unwrap();
    test_realm
        .create_child(
            &CollectionRef { name: PROGRAM_COLLECTION.to_string() },
            &Child {
                name: Some(program.to_string()),
                url: Some(format!("#meta/{program}.cm")),
                startup: Some(StartupMode::Lazy),
                ..Default::default()
            },
            CreateChildArgs::default(),
        )
        .await
        .unwrap()
        .unwrap();

    let stopped = EventMatcher::ok()
        .moniker_regex(&format!(
            "realm_builder:{}/{PROGRAM_COLLECTION}:{program}",
            realm.root.child_name()
        ))
        .wait::<Stopped>(events)
        .await
        .unwrap();
    assert_eq!(stopped.result().unwrap().status, ExitStatus::Clean, "{program} must exit cleanly");

    info!("destroying realm");
    realm.destroy().await.expect("failed to destroy realm");

    assert_eq!(
        is_starnix_volume_mounted().await,
        Some(false),
        "remote volume must be unmounted synchronously before realm teardown returns"
    );
}

/// First boots the container with the normal read-write fuchsia.io remotevol mount so
/// `seed_volume` can populate `/data` through Starnix, then shuts down and reboots the container
/// with `remotevol_in_process`. On the second boot, Starnix reuses the persistent key file, runs
/// `StarnixVolumeProvider.Check`, mounts the existing encrypted volume via `MountRemote`, and
/// `check_volume` verifies that the seeded tree reads back and writes fail with `EROFS`.
#[fuchsia::test]
async fn in_process_volume_is_readable_and_read_only() {
    let mut events = EventStream::open().await.unwrap();

    info!("first boot: seed volume via read-write FIDL remotevol");
    boot_and_run_program(&mut events, SEED_PROGRAM, /* in_process= */ false).await;

    info!("second boot: verify volume via read-only in-process remotevol");
    boot_and_run_program(&mut events, CHECK_PROGRAM, /* in_process= */ true).await;
}
