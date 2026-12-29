// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Integration tests for the native `adb` component running against the real `usb-adb-function`
//! driver on a virtual USB bus, with a host-side ADB client on the other side of the bus.
//!
//! The adb service components (shell, file sync, reboot) are the real ones from this package. The
//! system services they call into (developer console, component introspection, power) are fakes in
//! `fakes.rs`.

use anyhow::anyhow;
use cm_rust::{CapabilityDecl, CollectionDecl, ConfigSingleValue, ConfigValue, ConfigurationDecl};
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_decl as fdecl;
use fidl_fuchsia_developer_console as fconsole;
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_testing_adb as fadb_test;
use fuchsia_component_test::{Capability, ChildOptions, RealmBuilder, Ref, Route};
use futures::channel::mpsc::UnboundedReceiver;
use log::info;
use std::sync::Arc;
use tempfile::TempDir;
use usb_adb_testing::UsbAdbHarness;

mod fakes;

const ADB_SERVICES_COLLECTION: &str = "adb-services";
const IS_RECOVERY_CONFIG: &str = "fuchsia.adb.IsRecovery";
const FILE_SYNC_MONIKER_CONFIG: &str = "fuchsia.adb.FileSyncMoniker";
/// Moniker that the file sync service is configured to use. The fakes accept any moniker, so this
/// only needs to be well formed.
const FAKE_MONIKER: &str = "./fake";

/// Hermetic realm containing:
/// - The shared virtual USB bus, `usb-adb-function`, and host-side `adb_client` setup from
///   [`UsbAdbHarness`].
/// - The native `adb` component, configured as it is in recovery, creating the real adb service
///   components from this package.
/// - Fakes for the system services the adb service components use.
struct AdbE2eHarness {
    usb_adb: UsbAdbHarness,
    state_controller: fadb::StateControllerProxy,
    /// Shutdown requests received by the fake power `Admin` protocol.
    shutdown_options: UnboundedReceiver<fpower::ShutdownOptions>,
    /// Backing directory for `/data` served by the fake `RealmQuery`.
    file_sync_dir: TempDir,
}

impl AdbE2eHarness {
    async fn setup() -> anyhow::Result<Self> {
        let builder = RealmBuilder::new().await?;

        let dtr_exposes = usb_adb_testing::setup_usb_peripheral_realm(&builder, &[]).await?;
        usb_adb_testing::setup_adb_client_realm(&builder).await?;

        let adb = builder.add_child("adb", "#meta/adb.cm", ChildOptions::new()).await?;
        builder
            .add_capability(CapabilityDecl::Config(ConfigurationDecl {
                name: IS_RECOVERY_CONFIG.parse()?,
                value: ConfigValue::Single(ConfigSingleValue::Bool(true)),
            }))
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration(IS_RECOVERY_CONFIG))
                    .from(Ref::self_())
                    .to(&adb),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::service::<fadb::ServiceMarker>())
                    .from(Ref::child(fuchsia_driver_test::COMPONENT_NAME))
                    .to(&adb),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fadb::StateControllerMarker>())
                    .from(&adb)
                    .to(Ref::parent()),
            )
            .await?;

        // adb creates its service components in `adb-services`; `fake_services` proxies Realm so
        // `fuchsia-pkg://fuchsia.com/adb#meta/...` URLs resolve against this test package.
        builder
            .add_collection(CollectionDecl {
                name: ADB_SERVICES_COLLECTION.parse()?,
                durability: fdecl::Durability::Transient,
                environment: None,
                allowed_offers: Default::default(),
                allow_long_names: false,
                persistent_storage: None,
            })
            .await?;
        let file_sync_dir = TempDir::new()?;
        let file_sync_path = file_sync_dir
            .path()
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 file sync temp path"))?
            .to_owned();
        let (reboot_service, shutdown_options) = usb_adb_testing::new_mock_reboot();
        let fake_services = builder
            .add_local_child(
                "fake_services",
                move |handles| {
                    Box::pin(fakes::run_fake_services(
                        handles,
                        Arc::clone(&reboot_service),
                        file_sync_path.clone(),
                    ))
                },
                ChildOptions::new(),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fcomponent::RealmMarker>())
                    .from(&fake_services)
                    .to(&adb),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fconsole::LauncherMarker>())
                    .capability(Capability::protocol_by_name(fakes::LIFECYCLE_CONTROLLER_ROOT))
                    .capability(Capability::protocol_by_name(fakes::REALM_QUERY_ROOT))
                    .capability(Capability::protocol::<fpower::AdminMarker>())
                    .from(&fake_services)
                    .to(Ref::collection(ADB_SERVICES_COLLECTION)),
            )
            .await?;
        // The file sync service can't start unless its config is offered. The fakes accept any
        // moniker.
        builder
            .add_capability(CapabilityDecl::Config(ConfigurationDecl {
                name: FILE_SYNC_MONIKER_CONFIG.parse()?,
                value: ConfigValue::Single(ConfigSingleValue::String(FAKE_MONIKER.into())),
            }))
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::configuration(FILE_SYNC_MONIKER_CONFIG))
                    .from(Ref::self_())
                    .to(Ref::collection(ADB_SERVICES_COLLECTION)),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::dictionary("diagnostics"))
                    .from(Ref::parent())
                    .to(Ref::collection(ADB_SERVICES_COLLECTION))
                    .to(&adb),
            )
            .await?;
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<fcomponent::RealmMarker>())
                    .from(Ref::framework())
                    .to(&fake_services),
            )
            .await?;

        info!("Building realm");
        let realm = builder.build().await?;
        let usb_adb = UsbAdbHarness::new(realm, dtr_exposes).await?;

        // Connecting to StateController starts the adb component.
        let state_controller = usb_adb
            .realm()
            .root
            .connect_to_protocol_at_exposed_dir::<fadb::StateControllerProxy>()?;

        Ok(Self { usb_adb, state_controller, shutdown_options, file_sync_dir })
    }

    async fn connect(&self) -> (fadb_test::ClientProxy, String) {
        self.usb_adb.connect().await
    }

    async fn set_system_type(&self, system_type: fadb::SystemType) -> anyhow::Result<()> {
        info!("Setting adb system type to {system_type:?}");
        self.state_controller
            .set_system_type(system_type)
            .await?
            .map_err(|s| anyhow!("SetSystemType failed: {}", zx::Status::err_from_raw(s)))
    }

    async fn destroy(self) -> anyhow::Result<()> {
        self.usb_adb.destroy().await
    }
}

/// Verifies that switching the adb system type from recovery to sideload and back resets the
/// connection to `usb-adb-function`, and that the host can reconnect and sees the new system type
/// each time.
#[fuchsia::test]
async fn set_system_type_reconnects_host() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (client, banner) = harness.connect().await;
    assert_eq!(usb_adb_testing::system_type(&banner), "recovery");

    harness.set_system_type(fadb::SystemType::Sideload).await?;
    let disconnected = client.execute_command("echo disconnected").await?;
    assert!(disconnected.is_err(), "expected pre-reset client to fail, got {disconnected:?}");
    let (client, banner) = harness.connect().await;
    assert_eq!(usb_adb_testing::system_type(&banner), "sideload");

    harness.set_system_type(fadb::SystemType::Recovery).await?;
    let disconnected = client.execute_command("echo disconnected").await?;
    assert!(disconnected.is_err(), "expected pre-reset client to fail, got {disconnected:?}");
    let (_client, banner) = harness.connect().await;
    assert_eq!(usb_adb_testing::system_type(&banner), "recovery");

    harness.destroy().await?;
    Ok(())
}

/// Verifies that `adb shell <command>` runs the command through adb-shell and developer console,
/// and returns its output to the host.
#[fuchsia::test]
async fn shell_command_returns_output() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (client, _) = harness.connect().await;

    usb_adb_testing::test_shell_commands(&client).await?;

    harness.destroy().await?;
    Ok(())
}

/// Verifies that `adb reboot`, `adb reboot bootloader` and `adb reboot recovery` ask the power
/// manager for the matching shutdown action.
#[fuchsia::test]
async fn reboot_requests_shutdown() -> anyhow::Result<()> {
    let mut harness = AdbE2eHarness::setup().await?;
    let (client, _) = harness.connect().await;

    usb_adb_testing::test_all_reboot_services(&client, &mut harness.shutdown_options).await?;

    harness.destroy().await?;
    Ok(())
}

/// Verifies that `adb push` and `adb pull` copy files to and from a component's namespace through
/// adb-file-sync.
#[fuchsia::test]
async fn file_sync_push_and_pull() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (client, _) = harness.connect().await;
    let dir = harness.file_sync_dir.path();

    usb_adb_testing::test_file_sync_push_and_pull(&client, "./fake::/data", async |name| {
        Ok(std::fs::read(dir.join(name))?)
    })
    .await?;

    harness.destroy().await?;
    Ok(())
}

/// Verifies that adb rejects a stream to a service it does not support.
#[fuchsia::test]
async fn unsupported_service_is_rejected() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (client, _) = harness.connect().await;

    let result = client.run_service("unsupported:", &[]).await?;
    assert_eq!(result.map_err(zx::Status::err_from_raw), Err(zx::Status::NOT_SUPPORTED));

    // The connection still works after a rejected stream.
    let output = usb_adb_testing::execute_command(&client, "echo still connected").await?;
    assert_eq!(output, "still connected\n");

    harness.destroy().await?;
    Ok(())
}

/// Verifies that adb recovers across both a passive USB cable unplug/replug (where
/// `usb-adb-function` stays bound) and a full peripheral function teardown/rebind.
#[fuchsia::test]
async fn usb_disconnect_reconnect() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (client, _) = harness.connect().await;
    usb_adb_testing::test_shell_commands(&client).await?;

    let (client, banner) = harness.usb_adb.cycle_cable().await?;
    assert_eq!(usb_adb_testing::system_type(&banner), "recovery");
    usb_adb_testing::test_shell_commands(&client).await?;

    let (client, banner) = harness.usb_adb.cycle_peripheral(async { Ok(()) }).await?;
    assert_eq!(usb_adb_testing::system_type(&banner), "recovery");
    usb_adb_testing::test_shell_commands(&client).await?;

    harness.destroy().await?;
    Ok(())
}

/// Exercises calling `Bus.Connect()` immediately after an ADB-initiated USB reset, verifying
/// end-to-end re-enumeration without failing if `usb-virtual-bus` is still disconnecting the prior
/// enumeration. Because `SetSystemType` finishes driver teardown and restart before returning,
/// this test covers the overlap best-effort; `usb-virtual-bus-unit-test` covers it
/// deterministically.
#[fuchsia::test]
async fn bus_connect_during_adb_reset_succeeds() -> anyhow::Result<()> {
    let harness = AdbE2eHarness::setup().await?;
    let (_, banner) = harness.connect().await;
    assert_eq!(usb_adb_testing::system_type(&banner), "recovery");

    for (system_type, expected_banner) in [
        (fadb::SystemType::Sideload, "sideload"),
        (fadb::SystemType::Recovery, "recovery"),
        (fadb::SystemType::Sideload, "sideload"),
        (fadb::SystemType::Recovery, "recovery"),
        (fadb::SystemType::Sideload, "sideload"),
    ] {
        // `SetSystemType` finishes `usb-adb-function`'s `Deconfigure()` -> `Configure()` stop and
        // restart before returning; only the virtual-bus link bounce runs asynchronously.
        harness.set_system_type(system_type).await?;
        harness.usb_adb.bus().connect().await?;

        let (client, banner) = harness.connect().await;
        assert_eq!(usb_adb_testing::system_type(&banner), expected_banner);
        usb_adb_testing::test_shell_commands(&client).await?;
    }

    harness.destroy().await?;
    Ok(())
}
