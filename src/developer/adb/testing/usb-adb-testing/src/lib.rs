// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared virtual USB bus harness and common integration test cases for ADB over
//! `usb-adb-function`.
//!
//! Both the native Fuchsia `adb` integration test (`//src/developer/adb/tests/usb-adb-integration`)
//! and the Starnix `adbd` integration test use this crate to wire `DriverTestRealm`
//! (`usb-virtual-bus` + `usb-adb-function`) and the host-side `adb_client` component into a
//! hermetic [`RealmInstance`], manage USB enumeration and client reconnects, and run common shell,
//! file sync, and reboot assertions.

use anyhow::anyhow;
use cm_rust::CollectionDecl;
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_decl as fdecl;
use fidl_fuchsia_component_test as ftest;
use fidl_fuchsia_driver_test as fdt;
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_hardware_usb as fusb;
use fidl_fuchsia_hardware_usb_device as usb_device;
use fidl_fuchsia_hardware_usb_peripheral as peripheral;
use fidl_fuchsia_hardware_usb_virtual_bus as virtual_bus;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_testing_adb as fadb_test;
use fuchsia_async::{TimeoutExt as _, Timer};
use fuchsia_component::client::{
    Service, connect_to_named_protocol_at_dir_root, connect_to_protocol_at_dir_root,
};
use fuchsia_component_test::{Capability, RealmBuilder, RealmInstance, Ref, Route};
use fuchsia_driver_test::{DriverTestRealmBuilder, DriverTestRealmInstance};
use futures::StreamExt as _;
use futures::channel::mpsc::{self, UnboundedReceiver};
use log::info;
use mock_reboot::MockRebootService;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Name of the transient collection hosting the dynamic host-side `adb_client` component.
pub const ADB_CLIENT_COLLECTION: &str = "adb_client_coll";
const ADB_CLIENT_NAME: &str = "adb_client";

/// Per-attempt watchdog for `Setup()` + `Connect()`. Races with an unbinding USB device already
/// fail promptly via `IO_NOT_PRESENT` or `PEER_CLOSED`, so this only bounds a genuinely stalled
/// handshake while leaving headroom for ASan and QEMU builders.
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(500);
const SHELL_READY_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Payload length for the long `echo` test case. Combined with `"shell:echo "` and the trailing
/// NUL byte (`11 + 1018 + 1 = 1030` bytes), the `A_OPEN` packet exceeds two 512-byte USB
/// High-Speed max-packet frames.
const LONG_ECHO_PAYLOAD_LEN: usize = 1018;

/// File sizes used in [`test_file_sync_push_and_pull`]:
/// - `MULTI_CHUNK_SYNC_BYTES` (>4096 bytes) spans multiple bulk transfers and multiple
///   `usb-adb-function` VMO buffers.
/// - `MAX_PACKET_ALIGNED_BODY_BYTES` makes the `DATA` + `DONE` pull reply an exact 512-byte USB
///   max-packet multiple (`8`-byte `DATA` header + `496`-byte body + `8`-byte `DONE` header).
const MULTI_CHUNK_SYNC_BYTES: usize = 5000;
const MAX_PACKET_ALIGNED_BODY_BYTES: usize = 496;
/// Regular file mode (`S_IFREG | 0o644`) encoded in decimal per the ADB `SEND <path>,<mode>` wire
/// protocol.
const SYNC_REGULAR_FILE_MODE: u32 = 0o100644;

const USB_BCD_2_0: u16 = 0x0200;
const USB_MAX_PACKET_SIZE_EP0: u8 = 64;
const USB_BCD_DEVICE: u16 = 0x0100;
const GOOGLE_VENDOR_ID: u16 = 0x18D1;
const ADB_PRODUCT_ID: u16 = 0x0002;
const BIND_USB_CLASS_VENDOR_SPECIFIC: u8 = 255;
const BIND_USB_SUBCLASS_ADB: u8 = 0x42;
const BIND_USB_PROTOCOL_ADB: u8 = 0x01;

/// Returns the peripheral device and function descriptors for an ADB-only USB device.
pub fn adb_descriptors() -> (peripheral::DeviceDescriptor, Vec<peripheral::FunctionDescriptor>) {
    let device_descriptor = peripheral::DeviceDescriptor {
        bcd_usb: USB_BCD_2_0,
        b_device_class: 0,
        b_device_sub_class: 0,
        b_device_protocol: 0,
        b_max_packet_size0: USB_MAX_PACKET_SIZE_EP0,
        bcd_device: USB_BCD_DEVICE,
        b_num_configurations: 1,
        manufacturer: "Google".to_string(),
        product: "USB Virtual Bus ADB Device".to_string(),
        serial: "ebfd5ad49d2a".to_string(),
        id_vendor: GOOGLE_VENDOR_ID,
        id_product: ADB_PRODUCT_ID,
    };
    let function_descriptor = peripheral::FunctionDescriptor {
        interface_class: BIND_USB_CLASS_VENDOR_SPECIFIC,
        interface_subclass: BIND_USB_SUBCLASS_ADB,
        interface_protocol: BIND_USB_PROTOCOL_ADB,
    };
    (device_descriptor, vec![function_descriptor])
}

/// Configures `DriverTestRealm` in `builder` with the services required for `usb-virtual-bus`,
/// `usb-adb-function`, and host USB enumeration, plus any `extra_dtr_exposes`.
///
/// # Errors
///
/// Returns an error if `DriverTestRealm` setup or capability routing in `builder` fails.
pub async fn setup_usb_peripheral_realm(
    builder: &RealmBuilder,
    extra_dtr_exposes: &[ftest::Capability],
) -> anyhow::Result<Vec<ftest::Capability>> {
    builder.driver_test_realm_setup().await?;
    let mut dtr_exposes: Vec<ftest::Capability> = vec![
        Capability::service::<fadb::ServiceMarker>().into(),
        Capability::service::<usb_device::ServiceMarker>().into(),
        Capability::service::<fusb::UsbServiceMarker>().into(),
        Capability::service::<peripheral::ServiceMarker>().into(),
    ];
    dtr_exposes.extend_from_slice(extra_dtr_exposes);
    builder.driver_test_realm_add_dtr_exposes(&dtr_exposes).await?;

    builder
        .add_route(
            Route::new()
                .capability(Capability::storage("data"))
                .from(Ref::parent())
                .to(Ref::child(fuchsia_driver_test::COMPONENT_NAME)),
        )
        .await?;

    Ok(dtr_exposes)
}

/// Adds the transient `adb_client_coll` collection to `builder`, routes USB host services and the
/// `diagnostics` dictionary to it, and exposes `fuchsia.component.Realm` to the parent so the test
/// can launch and restart `adb_client` instances.
///
/// Note: Because `RealmBuilder` skips automatic `diagnostics` offers to static children once any
/// collection has an explicit `diagnostics` offer, callers must explicitly route
/// `Capability::dictionary("diagnostics")` to static children that use `parent/diagnostics`.
///
/// # Errors
///
/// Returns an error if adding the collection or routing capabilities in `builder` fails.
pub async fn setup_adb_client_realm(builder: &RealmBuilder) -> anyhow::Result<()> {
    builder
        .add_collection(CollectionDecl {
            name: ADB_CLIENT_COLLECTION.parse()?,
            durability: fdecl::Durability::Transient,
            environment: None,
            allowed_offers: Default::default(),
            allow_long_names: false,
            persistent_storage: None,
        })
        .await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::service::<usb_device::ServiceMarker>())
                .capability(Capability::service::<fusb::UsbServiceMarker>())
                .capability(Capability::directory("dev-class").rights(fio::R_STAR_DIR))
                .from(Ref::child(fuchsia_driver_test::COMPONENT_NAME))
                .to(Ref::collection(ADB_CLIENT_COLLECTION)),
        )
        .await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::dictionary("diagnostics"))
                .from(Ref::parent())
                .to(Ref::collection(ADB_CLIENT_COLLECTION)),
        )
        .await?;
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<fcomponent::RealmMarker>())
                .from(Ref::framework())
                .to(Ref::parent()),
        )
        .await?;
    Ok(())
}

/// Starts `DriverTestRealm` in `realm` with `usb-virtual-bus.cm` as the root driver.
///
/// # Errors
///
/// Returns an error if `DriverTestRealm` fails to start.
pub async fn start_driver_test_realm(
    realm: &RealmInstance,
    dtr_exposes: Vec<ftest::Capability>,
) -> anyhow::Result<()> {
    info!("Starting DriverTestRealm");
    realm
        .driver_test_realm_start(fdt::RealmArgs {
            root_driver: Some("fuchsia-boot:///dtr#meta/usb-virtual-bus.cm".to_string()),
            dtr_exposes: Some(dtr_exposes),
            ..Default::default()
        })
        .await
}

/// Manages the virtual USB bus and peripheral configuration inside a [`RealmInstance`].
#[derive(Debug)]
pub struct UsbVirtualBus {
    bus: virtual_bus::BusProxy,
    peripheral: peripheral::DeviceProxy,
}

impl UsbVirtualBus {
    /// Enables `usb-virtual-bus` in `realm` and connects to `fuchsia.hardware.usb.peripheral.Device`
    /// without configuring a peripheral function yet.
    ///
    /// # Errors
    ///
    /// Returns an error if enabling the virtual bus or connecting to the peripheral device fails.
    pub async fn enable(realm: &RealmInstance) -> anyhow::Result<Self> {
        let dev_topological = realm.driver_test_realm_connect_to_dev()?;
        let exposed_dir = realm.root.get_exposed_dir();

        info!("Enabling usb-virtual-bus");
        let virtual_bus_path = device_watcher::wait_for_device_with(&dev_topological, |info| {
            (info.filename == "usb-virtual-bus").then(|| info.filename.to_string())
        })
        .await?;
        let bus = connect_to_named_protocol_at_dir_root::<virtual_bus::BusMarker>(
            &dev_topological,
            &virtual_bus_path,
        )?;
        zx::Status::ok(bus.enable().await?)?;

        let peripheral = Service::open_from_dir(exposed_dir, peripheral::ServiceMarker)?
            .watch_for_any()
            .await?
            .connect_to_device()?;

        Ok(Self { bus, peripheral })
    }

    /// Enables `usb-virtual-bus` in `realm`, configures the ADB peripheral function, connects the
    /// bus, and waits for `usb-adb-function` to publish `fuchsia.hardware.adb.Service`.
    ///
    /// # Errors
    ///
    /// Returns an error if enabling the bus, configuring the peripheral, or discovering the ADB
    /// hardware service fails.
    pub async fn enable_and_configure_adb(realm: &RealmInstance) -> anyhow::Result<Self> {
        let virtual_bus = Self::enable(realm).await?;
        virtual_bus.setup_adb_peripheral().await?;

        info!("Waiting for fuchsia.hardware.adb.Service from usb-adb-function");
        let _ = Service::open_from_dir(realm.root.get_exposed_dir(), fadb::ServiceMarker)?
            .watch_for_any()
            .await?;

        Ok(virtual_bus)
    }

    /// Configures the peripheral with [`adb_descriptors`] and connects the virtual USB bus.
    ///
    /// # Errors
    ///
    /// Returns an error if peripheral configuration or virtual bus connection fails.
    pub async fn setup_adb_peripheral(&self) -> anyhow::Result<()> {
        let (device_descriptor, function_descriptors) = adb_descriptors();
        self.setup_peripheral_device(device_descriptor, function_descriptors).await
    }

    /// Configures the peripheral with the given descriptors, waits for `FunctionRegistered`, and
    /// connects the virtual USB bus to trigger enumeration.
    ///
    /// # Errors
    ///
    /// Returns an error if `SetConfiguration` fails, the event stream closes early, or connecting
    /// the virtual bus fails.
    pub async fn setup_peripheral_device(
        &self,
        device_descriptor: peripheral::DeviceDescriptor,
        function_descriptors: Vec<peripheral::FunctionDescriptor>,
    ) -> anyhow::Result<()> {
        info!("Configuring ADB peripheral function");
        let (events_client, mut events) =
            fidl::endpoints::create_request_stream::<peripheral::EventsMarker>();
        self.peripheral.set_state_change_listener(events_client)?;
        self.peripheral
            .set_configuration(&device_descriptor, &[function_descriptors])
            .await?
            .map_err(|e| anyhow!("SetConfiguration failed: {e:?}"))?;
        loop {
            let request = events
                .next()
                .await
                .ok_or_else(|| anyhow!("peripheral Events closed before FunctionRegistered"))??;
            if let peripheral::EventsRequest::FunctionRegistered { responder } = request {
                responder.send()?;
                break;
            }
        }

        info!("Connecting usb-virtual-bus");
        self.connect().await
    }

    /// Connects the virtual USB bus to trigger enumeration.
    ///
    /// # Errors
    ///
    /// Returns an error if connecting the bus fails.
    pub async fn connect(&self) -> anyhow::Result<()> {
        zx::Status::ok(self.bus.connect().await?)?;
        Ok(())
    }

    /// Disconnects the virtual USB bus without clearing peripheral functions.
    ///
    /// # Errors
    ///
    /// Returns an error if disconnecting the bus fails.
    pub async fn disconnect(&self) -> anyhow::Result<()> {
        zx::Status::ok(self.bus.disconnect().await?)?;
        Ok(())
    }

    /// Disconnects the virtual USB bus and clears all peripheral functions, waiting until function
    /// drivers have unbound.
    ///
    /// # Errors
    ///
    /// Returns an error if disconnecting the bus or clearing functions fails.
    pub async fn disconnect_and_clear_functions(&self) -> anyhow::Result<()> {
        self.disconnect().await?;
        self.peripheral.clear_functions().await?;
        Ok(())
    }

    /// Waits via a directory watcher until all host-side USB device nodes under `class/usb-device`
    /// in `realm`'s `DriverTestRealm` devfs have unbound and been removed.
    ///
    /// # Errors
    ///
    /// Returns an error if opening or watching `class/usb-device` fails or closes early.
    pub async fn wait_for_usb_device_unbound(realm: &RealmInstance) -> anyhow::Result<()> {
        let dev_topological = realm.driver_test_realm_connect_to_dev()?;
        let dir = fuchsia_fs::directory::open_directory(
            &dev_topological,
            "class/usb-device",
            fio::Flags::empty(),
        )
        .await?;
        let mut watcher = fuchsia_fs::directory::Watcher::new(&dir).await?;
        loop {
            if fuchsia_fs::directory::readdir(&dir).await?.is_empty() {
                return Ok(());
            }
            if watcher.next().await.transpose()?.is_none() {
                return Err(anyhow!(
                    "class/usb-device directory watcher closed before becoming empty"
                ));
            }
        }
    }
}

/// Shared harness owning a [`RealmInstance`], its [`UsbVirtualBus`], and the `RealmProxy` used to
/// launch and restart dynamic host-side `adb_client` instances.
pub struct UsbAdbHarness {
    realm: RealmInstance,
    realm_proxy: fcomponent::RealmProxy,
    bus: UsbVirtualBus,
}

impl fmt::Debug for UsbAdbHarness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsbAdbHarness")
            .field("child_name", &self.realm.root.child_name())
            .field("realm_proxy", &self.realm_proxy)
            .field("bus", &self.bus)
            .finish()
    }
}

impl UsbAdbHarness {
    /// Starts `DriverTestRealm`, enables and configures the virtual USB bus with
    /// `usb-adb-function`, and connects `fuchsia.component.Realm` for `adb_client` management.
    ///
    /// # Errors
    ///
    /// Returns an error if `DriverTestRealm` startup, virtual bus configuration, or connecting to
    /// `fuchsia.component.Realm` fails.
    pub async fn new(
        realm: RealmInstance,
        dtr_exposes: Vec<ftest::Capability>,
    ) -> anyhow::Result<Self> {
        start_driver_test_realm(&realm, dtr_exposes).await?;
        let bus = UsbVirtualBus::enable_and_configure_adb(&realm).await?;
        let realm_proxy = connect_to_protocol_at_dir_root::<fcomponent::RealmMarker>(
            realm.root.get_exposed_dir(),
        )?;
        Ok(Self { realm, realm_proxy, bus })
    }

    /// Constructs a [`UsbAdbHarness`] from an already-initialized [`RealmInstance`] and
    /// [`UsbVirtualBus`] (for tests that run custom setup steps before peripheral configuration).
    ///
    /// # Errors
    ///
    /// Returns an error if connecting to `fuchsia.component.Realm` at `realm`'s exposed directory
    /// fails.
    pub fn from_parts(realm: RealmInstance, bus: UsbVirtualBus) -> anyhow::Result<Self> {
        let realm_proxy = connect_to_protocol_at_dir_root::<fcomponent::RealmMarker>(
            realm.root.get_exposed_dir(),
        )?;
        Ok(Self { realm, realm_proxy, bus })
    }

    /// Returns a reference to the underlying [`RealmInstance`].
    pub fn realm(&self) -> &RealmInstance {
        &self.realm
    }

    /// Returns a reference to the [`UsbVirtualBus`].
    pub fn bus(&self) -> &UsbVirtualBus {
        &self.bus
    }

    /// Destroys the underlying [`RealmInstance`].
    ///
    /// # Errors
    ///
    /// Returns an error if tearing down the realm fails.
    pub async fn destroy(self) -> anyhow::Result<()> {
        self.realm.destroy().await.map_err(Into::into)
    }

    async fn destroy_adb_client(&self) -> anyhow::Result<()> {
        let child_ref = fdecl::ChildRef {
            name: ADB_CLIENT_NAME.to_string(),
            collection: Some(ADB_CLIENT_COLLECTION.to_string()),
        };
        match self.realm_proxy.destroy_child(&child_ref).await? {
            Ok(()) | Err(fcomponent::Error::InstanceNotFound) => Ok(()),
            Err(e) => Err(anyhow!("Failed to destroy adb_client: {e:?}")),
        }
    }

    /// Destroys any previous `adb_client` instance in [`ADB_CLIENT_COLLECTION`] and launches a
    /// fresh one so stale USB endpoint handles from an earlier enumeration are released.
    ///
    /// # Errors
    ///
    /// Returns an error if destroying or creating the child component or connecting to
    /// `fuchsia.testing.adb.Client` fails.
    pub async fn restart_adb_client(&self) -> anyhow::Result<fadb_test::ClientProxy> {
        self.destroy_adb_client().await?;
        let child_ref = fdecl::ChildRef {
            name: ADB_CLIENT_NAME.to_string(),
            collection: Some(ADB_CLIENT_COLLECTION.to_string()),
        };

        self.realm_proxy
            .create_child(
                &fdecl::CollectionRef { name: ADB_CLIENT_COLLECTION.to_string() },
                &fdecl::Child {
                    name: Some(ADB_CLIENT_NAME.to_string()),
                    url: Some("#meta/adb_client.cm".to_string()),
                    startup: Some(fdecl::StartupMode::Lazy),
                    ..Default::default()
                },
                fcomponent::CreateChildArgs::default(),
            )
            .await?
            .map_err(|e| anyhow!("Failed to create adb_client: {e:?}"))?;

        let (exposed_dir, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        self.realm_proxy
            .open_exposed_dir(&child_ref, server_end)
            .await?
            .map_err(|e| anyhow!("Failed to open adb_client exposed dir: {e:?}"))?;
        connect_to_protocol_at_dir_root::<fadb_test::ClientMarker>(&exposed_dir)
    }

    async fn setup_and_connect(
        client: &fadb_test::ClientProxy,
        context: &str,
    ) -> anyhow::Result<String> {
        client
            .setup()
            .await?
            .map_err(|s| anyhow!("ADB setup {context} failed: {}", zx::Status::err_from_raw(s)))?;
        client
            .connect()
            .await?
            .map_err(|s| anyhow!("ADB connect {context} failed: {}", zx::Status::err_from_raw(s)))
    }

    /// Launches a fresh `adb_client` and runs `Setup()` followed by the `Connect()` ADB handshake,
    /// returning the connected client and the device's connection banner.
    ///
    /// # Errors
    ///
    /// Returns an error if launching the client, discovering USB endpoints, or completing the ADB
    /// handshake fails.
    pub async fn try_connect(&self) -> anyhow::Result<(fadb_test::ClientProxy, String)> {
        let client = self.restart_adb_client().await?;
        let banner = Self::setup_and_connect(&client, "during initial connect").await?;
        Ok((client, banner))
    }

    /// Connects to the device from the host side, retrying with a fresh `adb_client` until the ADB
    /// handshake completes.
    ///
    /// Relies on the test framework timeout rather than a fixed retry count so a device that never
    /// comes back after an ADB reset surfaces as a test timeout with each attempt logged.
    pub async fn connect(&self) -> (fadb_test::ClientProxy, String) {
        loop {
            match self
                .try_connect()
                .on_timeout(CONNECT_ATTEMPT_TIMEOUT, || Err(anyhow!("timed out")))
                .await
            {
                Ok((client, banner)) => {
                    info!("Connected to adb, banner: {banner:?}");
                    return (client, banner);
                }
                Err(e) => info!("ADB connect attempt failed, retrying: {e:#}"),
            }
            Timer::new(CONNECT_RETRY_DELAY).await;
        }
    }

    /// Simulates a passive USB cable unplug and replug without clearing peripheral functions,
    /// keeping `usb-adb-function` bound across the bus disconnect and reconnecting a fresh
    /// `adb_client`.
    ///
    /// # Errors
    ///
    /// Returns an error if disconnecting or reconnecting the bus or reconnecting `adb_client`
    /// fails.
    pub async fn cycle_cable(&self) -> anyhow::Result<(fadb_test::ClientProxy, String)> {
        info!("Disconnecting virtual bus without clearing peripheral functions");
        self.bus.disconnect().await?;
        UsbVirtualBus::wait_for_usb_device_unbound(&self.realm).await?;

        let client = self.restart_adb_client().await?;
        self.bus.connect().await?;

        info!("Running ADB host Setup and Connect after cable cycle");
        let banner = Self::setup_and_connect(&client, "after cable cycle").await?;
        Ok((client, banner))
    }

    /// Simulates a USB cable unplug and replug by disconnecting the virtual bus, clearing
    /// peripheral functions, waiting for the host `usb-device` node to unbind, running
    /// `before_reconnect`, destroying the previous `adb_client`, re-adding the ADB function, and
    /// retrying host `Setup()` + `Connect()` via [`Self::connect`] until the handshake completes.
    ///
    /// # Errors
    ///
    /// Returns an error if tearing down the peripheral, running `before_reconnect`, destroying the
    /// previous `adb_client`, or re-configuring the peripheral fails.
    pub async fn cycle_peripheral(
        &self,
        before_reconnect: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<(fadb_test::ClientProxy, String)> {
        info!("Disconnecting virtual bus and clearing peripheral functions");
        self.bus.disconnect_and_clear_functions().await?;
        UsbVirtualBus::wait_for_usb_device_unbound(&self.realm).await?;

        before_reconnect.await?;

        // Destroy any previous `adb_client` before re-configuring the peripheral so stale USB
        // endpoint bindings from the previous enumeration are released first.
        self.destroy_adb_client().await?;
        self.bus.setup_adb_peripheral().await?;

        // Re-binding `usb-adb-function` can trigger a USB reset if host enumeration beats the ADB
        // daemon's external-endpoint `StartAdb` handoff, so retry until the handshake succeeds.
        info!("Running ADB host Setup and Connect after peripheral cycle");
        Ok(self.connect().await)
    }
}

/// Returns the `<systemtype>` prefix of an ADB connection banner (`<systemtype>:<serialno>:<banner>`).
pub fn system_type(banner: &str) -> &str {
    banner.split(':').next().unwrap_or_default()
}

/// Executes `shell:<command>` via `client` and returns the command output.
///
/// # Errors
///
/// Returns an error if the FIDL call fails or `adb_client` reports a non-OK `zx::Status`.
pub async fn execute_command(
    client: &fadb_test::ClientProxy,
    command: &str,
) -> anyhow::Result<String> {
    client
        .execute_command(command)
        .await?
        .map_err(|s| anyhow!("ExecuteCommand({command}) failed: {}", zx::Status::err_from_raw(s)))
}

/// Opens an ADB stream to `service`, writes `input`, and returns everything the device writes back
/// until it closes the stream.
///
/// # Errors
///
/// Returns an error if the FIDL call fails or `adb_client` reports a non-OK `zx::Status`.
pub async fn run_service(
    client: &fadb_test::ClientProxy,
    service: &str,
    input: &[u8],
) -> anyhow::Result<Vec<u8>> {
    client
        .run_service(service, input)
        .await?
        .map_err(|s| anyhow!("RunService({service}) failed: {}", zx::Status::err_from_raw(s)))
}

/// Opens an ADB stream to `service` and has `client` stop reading from the device as soon as the
/// device starts writing to the stream, as a host adb server that is killed during a command
/// would. The rest of the stream's output stays queued on the device. `client` can only start a
/// new session with `Connect()` afterwards.
///
/// # Errors
///
/// Returns an error if the FIDL call fails or `adb_client` reports a non-OK `zx::Status`, e.g.
/// because the device rejected the stream or closed it without writing to it.
pub async fn open_stream_and_stop_reading(
    client: &fadb_test::ClientProxy,
    service: &str,
) -> anyhow::Result<()> {
    client.open_stream_and_stop_reading(service).await?.map_err(|s| {
        anyhow!("OpenStreamAndStopReading({service}) failed: {}", zx::Status::err_from_raw(s))
    })
}

/// Polls `client` until `echo ready` succeeds, relying on the test framework timeout rather than a
/// fixed retry count.
///
/// # Errors
///
/// Returns an error if the `ClientProxy` FIDL channel closes.
pub async fn wait_for_shell_ready(client: &fadb_test::ClientProxy) -> anyhow::Result<()> {
    info!("Waiting for ADB shell readiness");
    loop {
        if client.execute_command("echo ready").await?.is_ok() {
            return Ok(());
        }
        Timer::new(SHELL_READY_POLL_INTERVAL).await;
    }
}

/// Creates a [`MockRebootService`] that forwards each received [`fpower::ShutdownOptions`] to the
/// returned channel receiver.
pub fn new_mock_reboot() -> (Arc<MockRebootService>, UnboundedReceiver<fpower::ShutdownOptions>) {
    let (sender, receiver) = mpsc::unbounded();
    let service = Arc::new(MockRebootService::new(Box::new(move |options| {
        sender.unbounded_send(options).map_err(|_| zx::Status::PEER_CLOSED.into_raw())
    })));
    (service, receiver)
}

/// Runs the common `adb shell` test cases over `client`:
/// 1. Multi-word `echo` output round-trip.
/// 2. Back-to-back stream reuse with a >1 KiB `A_OPEN` destination.
///
/// # Errors
///
/// Returns an error if either shell command fails over ADB.
///
/// # Panics
///
/// Panics if the output returned by the device does not match the echoed text.
pub async fn test_shell_commands(client: &fadb_test::ClientProxy) -> anyhow::Result<()> {
    let output = execute_command(client, "echo hello from adb").await?;
    assert_eq!(output, "hello from adb\n");

    let long_arg = "x".repeat(LONG_ECHO_PAYLOAD_LEN);
    let output = execute_command(client, &format!("echo {long_arg}")).await?;
    assert_eq!(output, format!("{long_arg}\n"));

    Ok(())
}

/// Opens the ADB reboot `service` (for example `"reboot:"`, `"reboot:bootloader"`, or
/// `"reboot:recovery"`) and asserts that `shutdown_options` receives `expected_action`.
///
/// # Errors
///
/// Returns an error if `RunService` fails or the mock power `Admin` sender is dropped before
/// delivering a shutdown request.
///
/// # Panics
///
/// Panics if the received shutdown action does not equal `expected_action`.
pub async fn test_reboot_service(
    client: &fadb_test::ClientProxy,
    service: &str,
    expected_action: fpower::ShutdownAction,
    shutdown_options: &mut UnboundedReceiver<fpower::ShutdownOptions>,
) -> anyhow::Result<()> {
    run_service(client, service, &[]).await?;
    let options = shutdown_options
        .next()
        .await
        .ok_or_else(|| anyhow!("mock power Admin closed before receiving {service}"))?;
    assert_eq!(options.action, Some(expected_action), "{service}");
    Ok(())
}

/// Verifies `adb reboot`, `adb reboot bootloader`, and `adb reboot recovery` against
/// `shutdown_options`.
///
/// # Errors
///
/// Returns an error if any reboot service stream fails or `shutdown_options` closes early.
///
/// # Panics
///
/// Panics if any received shutdown action does not match the requested reboot target.
pub async fn test_all_reboot_services(
    client: &fadb_test::ClientProxy,
    shutdown_options: &mut UnboundedReceiver<fpower::ShutdownOptions>,
) -> anyhow::Result<()> {
    for (service, expected_action) in [
        ("reboot:", fpower::ShutdownAction::Reboot),
        ("reboot:bootloader", fpower::ShutdownAction::RebootToBootloader),
        ("reboot:recovery", fpower::ShutdownAction::RebootToRecovery),
    ] {
        test_reboot_service(client, service, expected_action, shutdown_options).await?;
    }
    Ok(())
}

/// Runs `adb shell reboot -p` and asserts that `shutdown_options` receives
/// [`fpower::ShutdownAction::Poweroff`].
///
/// # Errors
///
/// Returns an error if `reboot -p` fails or `shutdown_options` closes early.
///
/// # Panics
///
/// Panics if the received shutdown action is not [`fpower::ShutdownAction::Poweroff`].
pub async fn test_shell_poweroff(
    client: &fadb_test::ClientProxy,
    shutdown_options: &mut UnboundedReceiver<fpower::ShutdownOptions>,
) -> anyhow::Result<()> {
    execute_command(client, "reboot -p").await?;
    let options = shutdown_options
        .next()
        .await
        .ok_or_else(|| anyhow!("mock power Admin closed before receiving Poweroff"))?;
    assert_eq!(options.action, Some(fpower::ShutdownAction::Poweroff));
    Ok(())
}

/// Encodes an ADB file sync message header: a 4-byte ID followed by a little-endian `u32` argument.
pub fn sync_header(id: &[u8; 4], arg: u32) -> Vec<u8> {
    [id.as_slice(), &arg.to_le_bytes()].concat()
}

/// Encodes an ADB file sync request: a header with the path length, followed by `path`.
///
/// # Errors
///
/// Returns an error if `path.len()` overflows `u32`.
pub fn sync_request(id: &[u8; 4], path: &str) -> anyhow::Result<Vec<u8>> {
    let mut request = sync_header(id, path.len().try_into()?);
    request.extend_from_slice(path.as_bytes());
    Ok(request)
}

/// Pushes `contents` to `remote_path` via the ADB `sync:` (`SEND`) protocol and verifies the
/// `OKAY` response.
///
/// # Errors
///
/// Returns an error if encoding the request or running the `sync:` stream fails.
///
/// # Panics
///
/// Panics if the `sync:` service does not reply with `OKAY`.
pub async fn sync_push(
    client: &fadb_test::ClientProxy,
    remote_path: &str,
    contents: &[u8],
) -> anyhow::Result<()> {
    let mut push = sync_request(b"SEND", &format!("{remote_path},{SYNC_REGULAR_FILE_MODE}"))?;
    push.extend(sync_header(b"DATA", contents.len().try_into()?));
    push.extend_from_slice(contents);
    push.extend(sync_header(b"DONE", 0));
    push.extend(sync_header(b"QUIT", 0));
    let output = run_service(client, "sync:", &push).await?;
    assert_eq!(output, sync_header(b"OKAY", 0), "unexpected SEND reply for {remote_path}");
    Ok(())
}

/// Pulls `remote_path` via the ADB `sync:` (`RECV`) protocol and returns the decoded file bytes.
///
/// # Errors
///
/// Returns an error if encoding the request, running the `sync:` stream, or parsing the `DATA` /
/// `DONE` framing fails.
pub async fn sync_pull(
    client: &fadb_test::ClientProxy,
    remote_path: &str,
) -> anyhow::Result<Vec<u8>> {
    let mut pull = sync_request(b"RECV", remote_path)?;
    pull.extend(sync_header(b"QUIT", 0));
    let raw = run_service(client, "sync:", &pull).await?;

    let mut cursor = raw.as_slice();
    let mut out = Vec::new();
    loop {
        if cursor.len() < 8 {
            return Err(anyhow!("truncated sync RECV header ({} bytes left)", cursor.len()));
        }
        let id = &cursor[..4];
        let arg = u32::from_le_bytes(cursor[4..8].try_into()?);
        cursor = &cursor[8..];
        match id {
            b"DATA" => {
                let len = usize::try_from(arg)?;
                if cursor.len() < len {
                    return Err(anyhow!(
                        "truncated sync DATA payload (need {len}, have {})",
                        cursor.len()
                    ));
                }
                out.extend_from_slice(&cursor[..len]);
                cursor = &cursor[len..];
            }
            b"DONE" => {
                if !cursor.is_empty() {
                    return Err(anyhow!("unexpected trailing bytes after DONE: {}", cursor.len()));
                }
                return Ok(out);
            }
            b"FAIL" => {
                let len = usize::try_from(arg)?.min(cursor.len());
                let msg = String::from_utf8_lossy(&cursor[..len]);
                return Err(anyhow!("sync RECV({remote_path}) failed: {msg}"));
            }
            other => return Err(anyhow!("unexpected sync chunk id: {other:?}")),
        }
    }
}

/// Exercises `adb push` (`SEND`) and `adb pull` (`RECV`) under `remote_dir` for both a 496-byte
/// payload whose `DATA` + `DONE` pull reply is an exact 512-byte USB max-packet multiple and a
/// 5000-byte payload spanning multiple USB transfers and `usb-adb-function` VMO buffers.
///
/// `read_remote_file` reads each pushed filename out-of-band (for example via `std::fs::read` on a
/// component's backing directory or `cat` inside a Starnix container) to verify `SEND` before
/// pulling it back with `RECV`. Both test payloads stay printable ASCII without newlines so callers
/// that read them back over a UTF-8 `ExecuteCommand` shell stream work reliably.
///
/// # Errors
///
/// Returns an error if pushing, out-of-band reading, or pulling fails.
///
/// # Panics
///
/// Panics if either the out-of-band file contents or the pulled contents do not match what was
/// pushed.
pub async fn test_file_sync_push_and_pull(
    client: &fadb_test::ClientProxy,
    remote_dir: &str,
    mut read_remote_file: impl AsyncFnMut(&str) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<()> {
    let aligned_contents = vec![b'Z'; MAX_PACKET_ALIGNED_BODY_BYTES];
    let large_contents: Vec<u8> =
        (0..MULTI_CHUNK_SYNC_BYTES).map(|i| b'!' + ((i * 7) % 90) as u8).collect();

    for (name, contents) in [("aligned.bin", aligned_contents), ("large.bin", large_contents)] {
        let remote_path = format!("{remote_dir}/{name}");
        sync_push(client, &remote_path, &contents).await?;
        assert_eq!(read_remote_file(name).await?, contents, "{name} after push");
        let pulled = sync_pull(client, &remote_path).await?;
        assert_eq!(pulled, contents, "{name} after pull");
    }
    Ok(())
}
