// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::Device;
use anyhow::Error;
use fidl::endpoints::{DiscoverableProtocolMarker as _, ServerEnd};
use fidl_fuchsia_driver_framework::{BusInfo, BusType, DeviceAddress};
use fidl_fuchsia_driver_token as ftoken;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block::BlockMarker;
use fs_management::filesystem::{BlockConnector, DirBasedBlockConnector};
use itertools::Itertools as _;
use pseudo_fs::{LazyPseudoDirectoryAsync, PseudoDirectory, PseudoFile, ToPseudoDirectoryAsync};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use vfs::ExecutionScope;
use vfs::directory::entry::DirectoryEntry;
use vfs::directory::helper::DirectlyMutable;
use vfs::service::endpoint;

pub trait SinglePublisher: Send + Sync {
    fn publish(self: Box<Self>, device: &dyn Device) -> Result<(), Error>;
}

/// A staged entry is one where the entry is placed in the block directory but it hasn't been
/// matched yet. Once it's matched, the matcher can use this to finish publishing the device. Until
/// it is completely published, open requests will be queued in the standard dangling-server-end
/// pipelining way.
pub struct StagedPublisher {
    scope: ExecutionScope,
    server_end: ServerEnd<fio::DirectoryMarker>,
}

impl StagedPublisher {
    fn new(scope: ExecutionScope) -> (fio::DirectoryProxy, Self) {
        let (proxy, server_end) = fidl::endpoints::create_proxy();
        (proxy, Self { scope, server_end })
    }
}

fn block_entry(device: &dyn Device) -> Result<Arc<PseudoDirectory>, Error> {
    let volume = device.block_connector()?;
    Ok(vfs::pseudo_directory! {
        BlockMarker::PROTOCOL_NAME => endpoint(move |_scope, channel| {
            volume.connect_channel_to_block(channel.into_zx_channel().into()).unwrap_or_else(
                |error| {
                    log::error!(error:%; "failed to open volume");
                },
            );
        }),
    })
}

impl SinglePublisher for StagedPublisher {
    fn publish(self: Box<Self>, device: &dyn Device) -> Result<(), Error> {
        let entry = block_entry(device)?;
        vfs::directory::serve_on(entry, fio::PERM_READABLE, self.scope, self.server_end);

        Ok(())
    }
}

struct TrackedDir {
    label: &'static str,
    dir: Arc<PseudoDirectory>,
    // Maps `Device::source()` to the published entry name in `dir`.
    entries: HashMap<String, String>,
}

impl TrackedDir {
    fn new(label: &'static str) -> Self {
        Self { label, dir: PseudoDirectory::new(), entries: HashMap::new() }
    }

    fn dir(&self) -> Arc<PseudoDirectory> {
        self.dir.clone()
    }

    fn publish(
        &mut self,
        device_source: String,
        name: &str,
        entry: Arc<dyn DirectoryEntry>,
    ) -> Result<(), Error> {
        self.dir.add_entry(name, entry)?;
        match self.entries.entry(device_source) {
            Entry::Vacant(entry) => {
                entry.insert(name.to_string());
            }
            Entry::Occupied(mut entry) => {
                let old_name = entry.insert(name.to_string());
                log::warn!(
                    dir:% = self.label,
                    device_source:% = entry.key(),
                    old_name:%,
                    name:%;
                    "Replacing existing entry for device",
                );
                self.dir
                    .remove_entry(old_name, false)
                    .expect("previously added entry failed to remove");
            }
        }
        Ok(())
    }

    fn unpublish(&mut self, device_source: &str) {
        if let Some(name) = self.entries.remove(device_source) {
            log::info!(
                dir:% = self.label,
                name:%,
                device_source:%;
                "Unpublishing device",
            );
            self.dir.remove_entry(name, false).expect("previously added entry failed to remove");
        }
    }
}

pub struct DevicePublisher {
    scope: ExecutionScope,

    // The inner block directories are LazyPseudoDirectory directories and not this directory
    // because this directory is exposed from fshost and component_manager calls
    // fuchsia.unknown/Cloneable.Clone on it. The Clone call would force LazyPseudoDirectory to
    // materialize the directory eliminating any of the potential savings.
    debug_block_dir: TrackedDir,

    block_dir: TrackedDir,
}

impl DevicePublisher {
    pub fn new(scope: ExecutionScope) -> Self {
        Self {
            scope,
            debug_block_dir: TrackedDir::new("debug_block"),
            block_dir: TrackedDir::new("block"),
        }
    }

    /// Publishes *all* block devices.  Only suitable for routing outside of fshost on eng
    /// configurations.
    pub fn debug_block_dir(&self) -> Arc<PseudoDirectory> {
        self.debug_block_dir.dir()
    }

    /// Publishes block devices which are not already managed by fshost (i.e. block devices from the
    /// low-level storage drivers).
    pub fn block_dir(&self) -> Arc<PseudoDirectory> {
        self.block_dir.dir()
    }

    pub fn publish_to_debug_block_dir(
        &mut self,
        device: &dyn Device,
        name: &str,
    ) -> Result<(), Error> {
        let source = device.source().to_string();

        let connector = match device.service_instance_directory() {
            Ok(service_dir) => BlockConnectorType::Service(DirBasedBlockConnector::new(
                service_dir,
                "volume".to_string(),
            )),
            Err(_) => {
                let volume = device.block_connector()?;
                BlockConnectorType::Connector(volume)
            }
        };

        let info = BlockDirectoryInfo {
            connector,
            source: source.clone().into_bytes().into_boxed_slice(),
        };
        self.debug_block_dir.publish(source, name, LazyPseudoDirectoryAsync::new(info))
    }

    pub fn stage(&self, name: &str) -> Result<StagedPublisher, Error> {
        let (proxy, staged_publisher) = StagedPublisher::new(self.scope.clone());
        let mut dir = self.block_dir.dir();
        let mut components = name.split('/').peekable();
        while let Some(component) = components.next() {
            if components.peek().is_some() {
                let sub_name: vfs::name::Name = component.try_into()?;
                let entry = dir.get_or_insert(sub_name, PseudoDirectory::new);
                dir = entry
                    .into_any()
                    .downcast::<PseudoDirectory>()
                    .map_err(|_| zx::Status::NOT_DIR)?;
            } else {
                dir.add_entry(component, vfs::remote::remote_dir(proxy))?;
                break;
            }
        }
        Ok(staged_publisher)
    }

    pub fn publish(&mut self, device: &dyn Device, name: &str) -> Result<(), Error> {
        let entry = block_entry(device)?;
        self.block_dir.publish(device.source().to_string(), name, entry)
    }

    /// Removes any dynamically published entries associated with `device_source` (matching
    /// [`Device::source`]) from `debug_block_dir` and `block_dir`.
    ///
    /// Note that this only tracks entries added via `publish_to_debug_block_dir` and `publish`
    /// (i.e. `PublisherMatcher`). Entries pre-staged under `block_dir` via `stage` /
    /// `StagedPublisher` for `ConfigMatcher` are intentionally left untouched, since they pipeline
    /// open requests before matching and `ConfigMatcher` remains fused after matching once.
    pub fn unpublish(&mut self, device_source: &str) {
        self.debug_block_dir.unpublish(device_source);
        self.block_dir.unpublish(device_source);
    }
}

// Helper for Display
// TODO(https://fxbug.dev/512559396): This should be in a library.
struct BusPathType<'a>(&'a Option<BusType>);

impl<'a> std::fmt::Display for BusPathType<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(BusType::Platform) => write!(f, "platform"),
            Some(BusType::Acpi) => write!(f, "acpi"),
            Some(BusType::DeviceTree) => write!(f, "device-tree"),
            Some(BusType::Pci) => write!(f, "pci"),
            Some(BusType::Usb) => write!(f, "usb"),
            Some(BusType::Gpio) => write!(f, "gpio"),
            Some(BusType::I2C) => write!(f, "i2c"),
            Some(BusType::Spi) => write!(f, "spi"),
            Some(BusType::Sdio) => write!(f, "sdio"),
            Some(BusType::Uart) => write!(f, "uart"),
            Some(BusType::Spmi) => write!(f, "spmi"),
            Some(BusType::UsbPeripheral) => write!(f, "usb-peripheral"),
            Some(BusType::Virtio) => write!(f, "virtio"),
            Some(_) => write!(f, "<unknown>"),
            None => write!(f, "<none>"),
        }
    }
}

// Helper for Display
// TODO(https://fxbug.dev/512559396): This should be in a library.
struct BusPathAddress<'a>(&'a Option<DeviceAddress>);

impl<'a> std::fmt::Display for BusPathAddress<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(DeviceAddress::IntValue(val)) => write!(f, "{val:02X}"),
            Some(DeviceAddress::ArrayIntValue(val)) => {
                write!(f, "{}", val.iter().map(|v| format!("{v:02X}")).join(":"))
            }
            Some(DeviceAddress::CharIntValue(val)) => write!(f, "{val}"),
            Some(DeviceAddress::ArrayCharIntValue(val)) => {
                write!(f, "{}", val.iter().map(|v| v.to_string()).join(":"))
            }
            Some(DeviceAddress::StringValue(val)) => write!(f, "{val}"),
            Some(_) => write!(f, "<unknown>"),
            None => write!(f, "<none>"),
        }
    }
}

// Helper for Display
// TODO(https://fxbug.dev/512559396): This should be in a library.
struct BusPathElement<'a>(&'a BusInfo);

impl<'a> std::fmt::Display for BusPathElement<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let (Some(BusType::Pci), Some(DeviceAddress::ArrayIntValue(val))) =
            (&self.0.bus, &self.0.address)
        {
            // PCI addresses are traditionally formatted using BDF notation (bus:device.function).
            // The array contains [bus, device, function].
            if val.len() == 3 {
                return write!(f, "pci{:02X}:{:02X}.{:X}", val[0], val[1], val[2]);
            }
        }
        write!(f, "{}{}", BusPathType(&self.0.bus), BusPathAddress(&self.0.address))
    }
}

// Helper for Display
// TODO(https://fxbug.dev/512559396): This should be in a library.
struct BusPath(Vec<BusInfo>);

impl std::fmt::Display for BusPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, info) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, "/")?;
            }
            write!(f, "{}", BusPathElement(info))?;
        }
        Ok(())
    }
}

// TODO(https://fxbug.dev/470140477): Remove this and directly use DirBasedBlockConnector once all
// drivers use services.
enum BlockConnectorType {
    Service(DirBasedBlockConnector),
    Connector(Box<dyn BlockConnector>),
}

impl BlockConnectorType {
    fn connect_channel_to_block(&self, server_end: ServerEnd<BlockMarker>) -> Result<(), Error> {
        match self {
            Self::Service(service) => service.connect_channel_to_block(server_end),
            Self::Connector(connector) => connector.connect_channel_to_block(server_end),
        }
    }
}

struct BlockDirectoryInfo {
    connector: BlockConnectorType,
    source: Box<[u8]>,
}

impl BlockDirectoryInfo {
    async fn get_bus_path(&self) -> Result<BusPath, Error> {
        let service_dir = match &self.connector {
            BlockConnectorType::Service(s) => s,
            BlockConnectorType::Connector(_) => {
                return Err(anyhow::anyhow!("Not a service instance"));
            }
        };
        let token_client = fuchsia_component::client::connect_to_named_protocol_at_dir_root::<
            ftoken::NodeTokenMarker,
        >(&service_dir.dir(), "token")?;
        let token = token_client.get().await?.map_err(zx::Status::err_from_raw)?;
        let bus_topo_client =
            fuchsia_component::client::connect_to_protocol::<ftoken::NodeBusTopologyMarker>()?;
        let path = bus_topo_client.get(token).await?.map_err(zx::Status::err_from_raw)?;
        Ok(BusPath(path))
    }
}

impl ToPseudoDirectoryAsync for BlockDirectoryInfo {
    fn to_pseudo_directory(self) -> impl std::future::Future<Output = Arc<PseudoDirectory>> + Send {
        async move {
            let bus_path =
                self.get_bus_path().await.map(|b| b.to_string()).unwrap_or_else(|error| {
                    log::warn!(error:%; "failed to get bus path");
                    "<unknown>".to_string()
                });
            vfs::pseudo_directory! {
                BlockMarker::PROTOCOL_NAME => endpoint(move |_scope, channel| {
                    self.connector.connect_channel_to_block(channel.into_zx_channel().into())
                        .unwrap_or_else(|error| {
                            log::error!(error:%; "failed to open volume");
                        });
                }),
                "source" => PseudoFile::from_data(self.source),
                "bus_path" => PseudoFile::from_data(bus_path.into_bytes()),
            }
        }
    }
}

#[cfg(test)]
pub(crate) use tests::{entry_names, wait_for_event};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Parent;
    use async_trait::async_trait;
    use fidl::endpoints::Proxy;
    use fidl_fuchsia_io::DirectoryProxy;
    use fidl_fuchsia_storage_block::BlockProxy;
    use fs_management::format::DiskFormat;
    use fuchsia_fs::directory::{WatchEvent, Watcher, read_file_to_string, readdir};
    use futures::StreamExt;
    use futures::channel::mpsc;
    use zx::{AsHandleRef, Peered as _};

    struct MockDevice {
        source: &'static str,
        scope: ExecutionScope,
        dir: Arc<PseudoDirectory>,
        service_dir_tx: Option<mpsc::UnboundedSender<ServerEnd<fio::DirectoryMarker>>>,
    }

    impl MockDevice {
        fn new(source: &'static str, scope: ExecutionScope, dir: Arc<PseudoDirectory>) -> Self {
            Self { source, scope, dir, service_dir_tx: None }
        }
    }

    #[async_trait]
    impl Device for MockDevice {
        async fn get_block_info(&self) -> Result<fidl_fuchsia_storage_block::BlockInfo, Error> {
            unimplemented!()
        }
        async fn content_format(&mut self) -> Result<DiskFormat, Error> {
            unimplemented!()
        }
        fn topological_path(&self) -> &str {
            unimplemented!()
        }
        fn path(&self) -> &str {
            unimplemented!()
        }
        fn source(&self) -> &str {
            self.source
        }
        fn parent(&self) -> Parent {
            unimplemented!()
        }
        async fn partition_label(&mut self) -> Result<&str, Error> {
            unimplemented!()
        }
        async fn partition_type(&mut self) -> Result<&[u8; 16], Error> {
            unimplemented!()
        }
        fn service_instance_directory(&self) -> Result<DirectoryProxy, Error> {
            let (proxy, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            if let Some(tx) = &self.service_dir_tx {
                tx.unbounded_send(server_end).unwrap();
            } else {
                vfs::directory::serve_on(
                    self.dir.clone(),
                    fio::PERM_READABLE,
                    self.scope.clone(),
                    server_end,
                );
            }
            Ok(proxy)
        }
        fn block_connector(&self) -> Result<Box<dyn BlockConnector>, Error> {
            let dir = self.service_instance_directory()?;
            Ok(Box::new(DirBasedBlockConnector::new(dir, "volume".to_string())))
        }
        fn block_proxy(&self) -> Result<BlockProxy, Error> {
            unimplemented!()
        }
        fn is_fshost_ramdisk(&self) -> bool {
            unimplemented!()
        }
        fn set_fshost_ramdisk(&mut self, _v: bool) {
            unimplemented!()
        }
    }

    #[fuchsia::test]
    async fn test_publish_to_debug_block_dir() {
        let scope = ExecutionScope::new();
        let mut device_publisher = DevicePublisher::new(scope.clone());
        let (client, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        vfs::directory::serve_on(
            device_publisher.debug_block_dir(),
            fio::PERM_READABLE,
            scope.clone(),
            server_end,
        );
        let (sender, mut receiver) = mpsc::unbounded();
        let dir = vfs::pseudo_directory! {
            "volume" => endpoint(move |_scope, channel| {
                sender.unbounded_send(channel.into_zx_channel().into()).unwrap();
            }),
        };
        let mock_device = MockDevice::new("mock-source", scope.clone(), dir);
        device_publisher.publish_to_debug_block_dir(&mock_device, "001").unwrap();

        // Check that the "source" file is correct.
        assert_eq!(
            read_file_to_string(&client, "001/source").await.expect("failed to read file"),
            "mock-source"
        );

        // Check that connecting to the volume works.
        let path = "001/".to_string() + BlockMarker::PROTOCOL_NAME;
        let volume = fuchsia_fs::directory::open_async::<BlockMarker>(
            &client,
            &path,
            fio::Flags::PROTOCOL_SERVICE,
        )
        .unwrap();
        let volume_server_end: fidl::endpoints::ServerEnd<BlockMarker> =
            receiver.next().await.unwrap();
        assert_eq!(
            volume.as_channel().as_handle_ref().basic_info().unwrap().related_koid,
            volume_server_end.channel().as_handle_ref().koid().unwrap()
        );
    }

    #[fuchsia::test]
    async fn test_stage_nested_subdirectory() {
        let scope = ExecutionScope::new();
        let device_publisher = DevicePublisher::new(scope.clone());
        let (client, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        vfs::directory::serve_on(
            device_publisher.block_dir(),
            fio::PERM_READABLE,
            scope.clone(),
            server_end,
        );

        let staged_a = device_publisher.stage("ota/zircon_a").unwrap();
        let _staged_b = device_publisher.stage("ota/zircon_b").unwrap();

        // Malformed empty segments and collisions with leaf entries fail.
        assert!(device_publisher.stage("/ota/zircon_c").is_err());
        assert!(device_publisher.stage("ota//zircon_c").is_err());
        assert!(device_publisher.stage("ota/").is_err());
        assert!(device_publisher.stage("ota/zircon_a/nested").is_err());

        let (sender, mut receiver) = mpsc::unbounded();
        let dir = vfs::pseudo_directory! {
            "volume" => endpoint(move |_scope, channel| {
                sender.unbounded_send(channel.into_zx_channel().into()).unwrap();
            }),
        };
        let mock_device = MockDevice::new("mock-source", scope.clone(), dir);
        Box::new(staged_a).publish(&mock_device).unwrap();

        let path = format!("ota/zircon_a/{}", BlockMarker::PROTOCOL_NAME);
        let volume = fuchsia_fs::directory::open_async::<BlockMarker>(
            &client,
            &path,
            fio::Flags::PROTOCOL_SERVICE,
        )
        .unwrap();
        let volume_server_end: fidl::endpoints::ServerEnd<BlockMarker> =
            receiver.next().await.unwrap();
        assert_eq!(
            volume.as_channel().as_handle_ref().basic_info().unwrap().related_koid,
            volume_server_end.channel().as_handle_ref().koid().unwrap()
        );
    }

    pub(crate) async fn entry_names(dir: &DirectoryProxy) -> Vec<String> {
        readdir(dir).await.expect("readdir failed").into_iter().map(|e| e.name).collect()
    }

    pub(crate) async fn wait_for_event(
        watcher: &mut Watcher,
        expected_event: WatchEvent,
        expected_name: &str,
    ) {
        loop {
            let message = watcher.next().await.expect("watcher closed").expect("watcher error");
            if message.event == expected_event && message.filename.as_os_str() == expected_name {
                return;
            }
        }
    }

    #[fuchsia::test]
    async fn test_unpublish_removes_entries_and_closes_handles() {
        let scope = ExecutionScope::new();
        let mut device_publisher = DevicePublisher::new(scope.clone());
        let debug_block_dir =
            vfs::directory::serve_read_only(device_publisher.debug_block_dir(), scope.clone());
        let block_dir =
            vfs::directory::serve_read_only(device_publisher.block_dir(), scope.clone());

        let (service_dir_tx, mut service_dir_rx) = mpsc::unbounded();
        let dev_a = MockDevice {
            source: "source/a",
            scope: scope.clone(),
            dir: PseudoDirectory::new(),
            service_dir_tx: Some(service_dir_tx),
        };
        let dev_b = MockDevice::new("source/b", scope.clone(), PseudoDirectory::new());
        let dev_c = MockDevice::new("source/c", scope.clone(), PseudoDirectory::new());

        // Publish dev_a to both directories, dev_b only to debug_block, and dev_c to both with
        // distinct indices.
        device_publisher.publish_to_debug_block_dir(&dev_a, "000").unwrap();
        device_publisher.publish(&dev_a, "000").unwrap();
        device_publisher.publish_to_debug_block_dir(&dev_b, "001").unwrap();
        device_publisher.publish_to_debug_block_dir(&dev_c, "002").unwrap();
        device_publisher.publish(&dev_c, "001").unwrap();

        let dev_a_debug_server = service_dir_rx.next().await.unwrap();
        let dev_a_block_server = service_dir_rx.next().await.unwrap();
        assert!(!dev_a_debug_server.channel().is_closed().unwrap());
        assert!(!dev_a_block_server.channel().is_closed().unwrap());

        assert_eq!(entry_names(&debug_block_dir).await, ["000", "001", "002"]);
        assert_eq!(entry_names(&block_dir).await, ["000", "001"]);

        let mut debug_watcher =
            Watcher::new_with_mask(&debug_block_dir, fio::WatchMask::REMOVED).await.unwrap();
        let mut block_watcher =
            Watcher::new_with_mask(&block_dir, fio::WatchMask::REMOVED).await.unwrap();

        // Unpublishing dev_a removes it from both directories and drops its service channels.
        device_publisher.unpublish("source/a");
        wait_for_event(&mut debug_watcher, WatchEvent::REMOVE_FILE, "000").await;
        wait_for_event(&mut block_watcher, WatchEvent::REMOVE_FILE, "000").await;
        assert!(dev_a_debug_server.channel().is_closed().unwrap());
        assert!(dev_a_block_server.channel().is_closed().unwrap());
        assert_eq!(entry_names(&debug_block_dir).await, ["001", "002"]);
        assert_eq!(entry_names(&block_dir).await, ["001"]);

        // Remaining entries are unaffected.
        assert_eq!(read_file_to_string(&debug_block_dir, "002/source").await.unwrap(), "source/c");

        // Unpublishing a debug-only device removes only its debug_block entry.
        device_publisher.unpublish("source/b");
        wait_for_event(&mut debug_watcher, WatchEvent::REMOVE_FILE, "001").await;
        assert_eq!(entry_names(&debug_block_dir).await, ["002"]);
        assert_eq!(entry_names(&block_dir).await, ["001"]);

        // Unpublishing dev_c removes its differently-indexed entries from both directories.
        device_publisher.unpublish("source/c");
        wait_for_event(&mut debug_watcher, WatchEvent::REMOVE_FILE, "002").await;
        wait_for_event(&mut block_watcher, WatchEvent::REMOVE_FILE, "001").await;
        assert!(entry_names(&debug_block_dir).await.is_empty());
        assert!(entry_names(&block_dir).await.is_empty());

        // Unpublishing an unknown source is a no-op.
        device_publisher.unpublish("source/nonexistent");
    }

    #[fuchsia::test]
    async fn test_duplicate_source_replaces_existing_entry() {
        let scope = ExecutionScope::new();
        let mut device_publisher = DevicePublisher::new(scope.clone());
        let debug_block_dir =
            vfs::directory::serve_read_only(device_publisher.debug_block_dir(), scope.clone());
        let block_dir =
            vfs::directory::serve_read_only(device_publisher.block_dir(), scope.clone());

        let (service_dir_tx, mut service_dir_rx) = mpsc::unbounded();
        let dev = MockDevice {
            source: "source/dup",
            scope: scope.clone(),
            dir: PseudoDirectory::new(),
            service_dir_tx: Some(service_dir_tx),
        };

        device_publisher.publish_to_debug_block_dir(&dev, "000").unwrap();
        device_publisher.publish(&dev, "000").unwrap();
        let old_debug_server = service_dir_rx.next().await.unwrap();
        let old_block_server = service_dir_rx.next().await.unwrap();

        // Publishing the same source under a new name replaces and removes the previous entry.
        device_publisher.publish_to_debug_block_dir(&dev, "001").unwrap();
        device_publisher.publish(&dev, "001").unwrap();
        let new_debug_server = service_dir_rx.next().await.unwrap();
        let new_block_server = service_dir_rx.next().await.unwrap();

        assert!(old_debug_server.channel().is_closed().unwrap());
        assert!(old_block_server.channel().is_closed().unwrap());
        assert!(!new_debug_server.channel().is_closed().unwrap());
        assert!(!new_block_server.channel().is_closed().unwrap());
        assert_eq!(entry_names(&debug_block_dir).await, ["001"]);
        assert_eq!(entry_names(&block_dir).await, ["001"]);

        // Subsequent unpublish removes the replacement entry.
        device_publisher.unpublish("source/dup");
        assert!(new_debug_server.channel().is_closed().unwrap());
        assert!(new_block_server.channel().is_closed().unwrap());
        assert!(entry_names(&debug_block_dir).await.is_empty());
        assert!(entry_names(&block_dir).await.is_empty());
    }

    #[fuchsia::test]
    async fn test_unpublish_preserves_staged_entries() {
        let scope = ExecutionScope::new();
        let mut device_publisher = DevicePublisher::new(scope.clone());
        let debug_block_dir =
            vfs::directory::serve_read_only(device_publisher.debug_block_dir(), scope.clone());
        let block_dir =
            vfs::directory::serve_read_only(device_publisher.block_dir(), scope.clone());

        let staged = device_publisher.stage("ota/zircon_a").unwrap();

        let (sender, mut receiver) = mpsc::unbounded();
        let dir = vfs::pseudo_directory! {
            "volume" => endpoint(move |_scope, channel| {
                sender.unbounded_send(channel.into_zx_channel().into()).unwrap();
            }),
        };
        let mock_device = MockDevice::new("source/staged", scope.clone(), dir);

        device_publisher.publish_to_debug_block_dir(&mock_device, "000").unwrap();
        Box::new(staged).publish(&mock_device).unwrap();

        assert_eq!(entry_names(&debug_block_dir).await, ["000"]);
        assert_eq!(entry_names(&block_dir).await, ["ota"]);

        // Unpublishing removes the /debug_block entry while leaving the pre-staged /block entry.
        device_publisher.unpublish("source/staged");
        assert!(entry_names(&debug_block_dir).await.is_empty());
        assert_eq!(entry_names(&block_dir).await, ["ota"]);

        let path = format!("ota/zircon_a/{}", BlockMarker::PROTOCOL_NAME);
        let volume = fuchsia_fs::directory::open_async::<BlockMarker>(
            &block_dir,
            &path,
            fio::Flags::PROTOCOL_SERVICE,
        )
        .unwrap();
        let volume_server_end: fidl::endpoints::ServerEnd<BlockMarker> =
            receiver.next().await.unwrap();
        assert_eq!(
            volume.as_channel().as_handle_ref().basic_info().unwrap().related_koid,
            volume_server_end.channel().as_handle_ref().koid().unwrap()
        );
    }
}
