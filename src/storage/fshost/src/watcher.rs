// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::{Device, Parent, VolumeServiceDevice};
use anyhow::{Context as _, Error};
use async_trait::async_trait;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_fs::directory::{WatchEvent, WatchMessage};
use futures::channel::mpsc;
use futures::{StreamExt, stream};
use std::collections::HashSet;
use std::sync::Arc;

/// Events produced by a [`Watcher`] as block devices appear and disappear.
pub enum DeviceEvent {
    /// A new block device appeared.
    Added(Box<dyn Device>),
    /// A previously added block device went away, identified by its [`Device::source`].
    Removed(String),
}

/// A provider for a stream of block device events.
#[async_trait]
pub trait WatchSource: Send + Sync + 'static {
    /// Generates a new stream of block device events.
    async fn as_stream(&mut self) -> Result<stream::BoxStream<'static, DeviceEvent>, Error>;
}

/// An implementation of `WatchSource` based on a DirectoryProxy.  The source is expected to be
/// a directory containing a "volume" node which implements fuchsia.storage.block.Block.
#[derive(Clone, Debug)]
pub struct DirSource {
    dir: fio::DirectoryProxy,
    // The name of the source of these devices, for example the moniker of a component providing
    // them. Used for logging and debugging.
    source: String,
    // The parent to set for these devices.
    parent: Parent,
}

impl DirSource {
    /// Creates a `DirSource` that connects a `VolumeProtocolDevice` to each entry in `dir`.
    pub fn new(dir: fio::DirectoryProxy, source: impl ToString, parent: Parent) -> Self {
        Self { dir, source: source.to_string(), parent }
    }
}

#[async_trait]
impl WatchSource for DirSource {
    async fn as_stream(&mut self) -> Result<stream::BoxStream<'static, DeviceEvent>, Error> {
        let watcher = fuchsia_fs::directory::Watcher::new(&self.dir)
            .await
            .with_context(|| format!("Failed to watch dir with source: {}", self.source))?;
        let dir = Arc::new(fuchsia_fs::directory::clone(&self.dir)?);
        let source = self.source.clone();
        let parent = self.parent;
        Ok(Box::pin(watcher.filter_map(move |result| {
            let dir = dir.clone();
            let source = source.clone();
            async move {
                match result {
                    Ok(WatchMessage {
                        event:
                            event @ (WatchEvent::ADD_FILE
                            | WatchEvent::EXISTING
                            | WatchEvent::REMOVE_FILE),
                        filename,
                    }) if filename.as_os_str() != "." => {
                        let filename = filename.to_str().unwrap();
                        let device_source = format!("{source}/{filename}");
                        match event {
                            WatchEvent::REMOVE_FILE => Some(DeviceEvent::Removed(device_source)),
                            _ => VolumeServiceDevice::new(&dir, filename, device_source, parent)
                                .await
                                .map(|d| DeviceEvent::Added(Box::new(d) as Box<dyn Device>))
                                .map_err(|err| {
                                    log::warn!(
                                        err:?;
                                        "Failed to create device (maybe it went away?)",
                                    );
                                    err
                                })
                                .ok(),
                        }
                    }
                    Err(error) => {
                        // TODO(https://fxbug.dev/422230360): This is probably worth using error
                        // for, but sometimes in tests the gpt2 watcher stream gets closed while we
                        // are still trying to read watch messages, which was causing flakes.
                        // Upgrade again once the flake is addressed.
                        log::warn!(error:?; "fshost block watcher stream error");
                        None
                    }
                    _ => None,
                }
            }
        })))
    }
}

/// Watcher generates [`DeviceEvent`]s for fshost to process as devices appear and disappear.
pub struct Watcher {
    device_tx: mpsc::UnboundedSender<DeviceEvent>,
    // Each source has its own Task, and they all feed into device_tx.
    tasks: Vec<fasync::Task<()>>,
}

impl Watcher {
    /// Create a new Watcher and DeviceEvent stream. The watcher will start watching `sources`
    /// initially, populating the stream with any entries which are already there, then sending new
    /// items on the stream as they are added to or removed from the directory.
    pub async fn new(
        sources: Vec<Box<dyn WatchSource>>,
    ) -> Result<(Self, impl futures::Stream<Item = DeviceEvent>), Error> {
        let (device_tx, device_rx) = mpsc::unbounded();

        let mut this = Watcher { device_tx, tasks: vec![] };
        for source in sources.into_iter() {
            this.add_source(source).await?;
        }

        Ok((this, device_rx))
    }

    pub async fn add_source(&mut self, mut source: Box<dyn WatchSource>) -> Result<(), Error> {
        self.tasks.push(fasync::Task::spawn(Self::process_one_stream(
            source.as_stream().await?,
            self.device_tx.clone(),
        )));
        Ok(())
    }

    /// Stops all active watch source tasks.
    pub fn stop(&mut self) {
        self.tasks.clear();
    }

    async fn process_one_stream(
        mut device_stream: stream::BoxStream<'static, DeviceEvent>,
        device_tx: mpsc::UnboundedSender<DeviceEvent>,
    ) {
        let mut active_sources = HashSet::new();
        while let Some(event) = device_stream.next().await {
            match &event {
                DeviceEvent::Added(device) => {
                    active_sources.insert(device.source().to_string());
                }
                DeviceEvent::Removed(source) => {
                    if !active_sources.remove(source) {
                        continue;
                    }
                }
            }
            if device_tx.unbounded_send(event).is_err() {
                return;
            }
        }
        // If the watched directory closes, any remaining active devices from this source are gone.
        for source in active_sources {
            if device_tx.unbounded_send(DeviceEvent::Removed(source)).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceEvent, DirSource, Watcher};
    use crate::device::Parent;
    use fidl_fuchsia_storage_block::BlockRequestStream;
    use fuchsia_async as fasync;
    use futures::StreamExt;
    use std::collections::HashSet;
    use std::sync::Arc;
    use vfs::directory::helper::DirectlyMutable;
    use vfs::execution_scope::ExecutionScope;
    use vfs::service;

    pub fn block_protocol() -> Arc<service::Service> {
        service::host(move |mut stream: BlockRequestStream| async move {
            if let Some(request) = stream.next().await {
                // The service never actually gets used in the tests.
                panic!("Unexpected request {request:?}");
            }
        })
    }

    fn expect_added(event: Option<DeviceEvent>) -> String {
        match event.expect("stream ended unexpectedly") {
            DeviceEvent::Added(device) => device.path().to_string(),
            DeviceEvent::Removed(source) => panic!("expected Added, got Removed({source})"),
        }
    }

    fn expect_removed(event: Option<DeviceEvent>) -> String {
        match event.expect("stream ended unexpectedly") {
            DeviceEvent::Removed(source) => source,
            DeviceEvent::Added(device) => panic!("expected Removed, got Added({})", device.path()),
        }
    }

    #[fuchsia::test]
    async fn watcher_populates_device_stream() {
        let partitions_dir = vfs::pseudo_directory! {
            "000" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
            "001" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        };

        let client = vfs::directory::serve_read_only(partitions_dir.clone(), ExecutionScope::new());
        let (_watcher, mut device_stream) =
            Watcher::new(vec![Box::new(DirSource::new(client, "test-dir-source", Parent::Dev))])
                .await
                .expect("failed to make watcher");

        let expected_devices =
            HashSet::from(["test-dir-source/000".to_string(), "test-dir-source/001".to_string()]);
        let mut devices = HashSet::new();
        for _ in 0..expected_devices.len() {
            devices.insert(expect_added(device_stream.next().await));
        }
        assert_eq!(devices, expected_devices);

        // Removing an entry emits a Removed event with the matching device source.
        assert!(
            partitions_dir
                .remove_entry("001", false)
                .expect("failed to remove dir entry 001")
                .is_some()
        );
        assert_eq!(expect_removed(device_stream.next().await), "test-dir-source/001");

        // Adding and removing a non-directory entry causes VolumeServiceDevice::new to fail,
        // so its removal must not emit a spurious Removed event before "002" is added.
        partitions_dir
            .add_entry("not-a-dir", block_protocol())
            .expect("failed to add non-dir entry");
        assert!(
            partitions_dir
                .remove_entry("not-a-dir", false)
                .expect("failed to remove non-dir entry")
                .is_some()
        );

        // Adding an entry generates a new block device.
        partitions_dir
            .add_entry(
                "002",
                vfs::pseudo_directory! {
                    "volume" => block_protocol(),
                },
            )
            .expect("failed to add dir entry 002");

        assert_eq!(expect_added(device_stream.next().await), "test-dir-source/002");
    }

    #[fuchsia::test]
    async fn add_stream() {
        let dir1 = vfs::pseudo_directory! {
            "000" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
            "001" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        };

        let dir2 = vfs::pseudo_directory! {
            "000" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
            "001" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        };

        let client1 = vfs::directory::serve_read_only(dir1.clone(), ExecutionScope::new());
        let client2 = vfs::directory::serve_read_only(dir2.clone(), ExecutionScope::new());

        let (mut watcher, mut device_stream) =
            Watcher::new(vec![Box::new(DirSource::new(client1, "dir1", Parent::Dev))])
                .await
                .expect("failed to make watcher");

        let mut devices = HashSet::from(["dir1/000".to_string(), "dir1/001".to_string()]);

        // There are two devices that were added before we started watching.
        assert!(devices.remove(&expect_added(device_stream.next().await)));
        assert!(devices.remove(&expect_added(device_stream.next().await)));
        assert!(devices.is_empty());

        // Existing entries in the new source are yielded immediately
        watcher
            .add_source(Box::new(DirSource::new(client2, "dir2", Parent::SystemPartitionTable)))
            .await
            .expect("failed to add_source");

        let mut devices = HashSet::from(["dir2/000".to_string(), "dir2/001".to_string()]);
        assert!(devices.remove(&expect_added(device_stream.next().await)));
        assert!(devices.remove(&expect_added(device_stream.next().await)));
        assert!(devices.is_empty());

        // And now the directories are both watched as expected
        dir2.add_entry(
            "002",
            vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        )
        .expect("failed to add dir entry 002");

        assert_eq!(expect_added(device_stream.next().await), "dir2/002");

        dir1.add_entry(
            "002",
            vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        )
        .expect("failed to add dir entry 002");

        assert_eq!(expect_added(device_stream.next().await), "dir1/002");

        // Removing an entry from one source emits a Removed event for that source.
        assert!(dir2.remove_entry("001", false).expect("failed to remove dir2/001").is_some());
        assert_eq!(expect_removed(device_stream.next().await), "dir2/001");
    }

    #[fuchsia::test]
    async fn watcher_emits_removed_when_source_closes() {
        let partitions_dir = vfs::pseudo_directory! {
            "000" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
            "001" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        };

        let scope = ExecutionScope::new();
        let client = vfs::directory::serve_read_only(partitions_dir.clone(), scope.clone());
        let (watcher, mut device_stream) =
            Watcher::new(vec![Box::new(DirSource::new(client, "test-dir-source", Parent::Dev))])
                .await
                .expect("failed to make watcher");

        let expected =
            HashSet::from(["test-dir-source/000".to_string(), "test-dir-source/001".to_string()]);
        let mut added = HashSet::new();
        for _ in 0..expected.len() {
            added.insert(expect_added(device_stream.next().await));
        }
        assert_eq!(added, expected);

        // Removing 000 before shutdown should remove it from `active_sources` so only 001 is
        // emitted when the source directory closes.
        assert!(partitions_dir.remove_entry("000", false).unwrap().is_some());
        assert_eq!(expect_removed(device_stream.next().await), "test-dir-source/000");

        // Shutting down the source directory without removing 001 should emit Removed for 001 only.
        scope.shutdown();

        assert_eq!(expect_removed(device_stream.next().await), "test-dir-source/001");
        drop(watcher);
        assert!(device_stream.next().await.is_none());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn watcher_stop_cancels_tasks() {
        let partitions_dir = vfs::pseudo_directory! {
            "000" => vfs::pseudo_directory! {
                "volume" => block_protocol(),
            },
        };

        let scope = ExecutionScope::new();
        let client = vfs::directory::serve_read_only(partitions_dir.clone(), scope.clone());
        let (mut watcher, mut device_stream) =
            Watcher::new(vec![Box::new(DirSource::new(client, "test-dir-source", Parent::Dev))])
                .await
                .expect("failed to make watcher");

        assert_eq!(expect_added(device_stream.next().await), "test-dir-source/000");

        // Stopping the watcher cancels its source tasks, so subsequent removals or directory
        // shutdowns are not forwarded.
        watcher.stop();
        assert!(partitions_dir.remove_entry("000", false).unwrap().is_some());
        scope.shutdown();
        // Drain ready tasks while `watcher` is still alive to ensure no removal events are queued.
        assert!(fasync::TestExecutor::poll_until_stalled(device_stream.next()).await.is_pending());
        drop(watcher);
        assert!(device_stream.next().await.is_none());
    }
}
