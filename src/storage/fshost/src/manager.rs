// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::environment::Environment;
use crate::matcher::Matcher;
use crate::watcher::DeviceEvent;
use crate::{matcher, service};
use anyhow::{Error, format_err};
use fs_management::format::DiskFormat;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::lock::Mutex;
use std::sync::Arc;

fn size_as_string(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= GIB {
        let gibibytes = bytes / GIB;
        format!("{gibibytes}G")
    } else if bytes >= MIB {
        let mebibytes = bytes / MIB;
        format!("{mebibytes}M")
    } else if bytes >= KIB {
        let kibibytes = bytes / KIB;
        format!("{kibibytes}K")
    } else {
        format!("{bytes}B")
    }
}

pub struct Manager {
    matcher: matcher::Matchers,
    environment: Arc<Mutex<dyn Environment>>,
}

impl Manager {
    pub fn new(
        config: &fshost_config::Config,
        environment: Arc<Mutex<dyn Environment>>,
        extra_matchers: Vec<Box<dyn Matcher>>,
    ) -> Self {
        Manager {
            matcher: matcher::Matchers::new_with_extra_matchers(config, extra_matchers),
            environment,
        }
    }

    /// The main loop of fshost. Watch for new devices, match them against filesystems we expect,
    /// and then launch them appropriately.
    pub async fn device_handler(
        &mut self,
        device_stream: impl futures::Stream<Item = DeviceEvent>,
        mut shutdown_rx: mpsc::Receiver<service::FshostShutdownResponder>,
    ) -> Result<service::FshostShutdownResponder, Error> {
        let mut device_stream = Box::pin(device_stream).fuse();
        let mut block_index = 0;
        loop {
            // Wait for the next device event to come in, or the shutdown signal to arrive.
            let event = futures::select! {
                responder = shutdown_rx.next() => {
                    let responder = responder
                        .ok_or_else(|| format_err!("shutdown signal stream ended unexpectedly"))?;
                    return Ok(responder);
                },
                maybe_event = device_stream.next() => {
                    if let Some(event) = maybe_event {
                        event
                    } else {
                        anyhow::bail!("block watcher returned none unexpectedly");
                    }
                },
            };

            let mut device = match event {
                DeviceEvent::Added(device) => device,
                DeviceEvent::Removed(source) => {
                    self.environment.lock().await.unpublish_device(&source);
                    continue;
                }
            };

            let name = format!("{:03}", block_index);
            block_index += 1;

            let mut environment = self.environment.lock().await;
            let content_format = device.content_format().await.unwrap_or(DiskFormat::Unknown);
            let label = device.partition_label().await.ok().map(|s| s.to_string());
            let type_guid =
                device.partition_type().await.ok().map(|guid| uuid::Uuid::from_bytes(guid.clone()));
            let size = device
                .get_block_info()
                .await
                .ok()
                .map(|info| size_as_string(info.block_count * info.block_size as u64))
                .unwrap_or_else(|| "?".to_string());
            log::info!(
                source:% = device.source(),
                path:% = device.path(),
                content_format:?,
                label:?,
                type_guid:?,
                size:%;
                "Matching device"
            );
            // Publish devices we find as needed.
            // If we get an error from this just log a warning and continue.
            if let Err(error) = environment.publish_device_to_debug_block(device.as_ref(), &name) {
                log::warn!(error:?; "Failed to publish block device");
            }

            let device_path = device.path().to_string();
            match self.matcher.match_device(device, &mut *environment).await {
                Ok(true) => (),
                Ok(false) => log::trace!(path:% = device_path; "ignored"),
                Err(error) => {
                    log::error!(
                        path:% = device_path,
                        error:?;
                        "Failed to match device",
                    );
                }
            };
        }
    }

    pub async fn shutdown(self) -> Result<(), Error> {
        self.environment.lock().await.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::Manager;
    use crate::config::default_test_config;
    use crate::device::{Parent, RegisteredDevices};
    use crate::environment::{DevicePublisher, FshostEnvironment, entry_names, wait_for_event};
    use crate::service::FshostShutdownResponder;
    use crate::watcher::{DirSource, Watcher};
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fuchsia_fs::directory::{WatchEvent, Watcher as DirWatcher};
    use futures::SinkExt as _;
    use futures::channel::mpsc;
    use futures::lock::Mutex;
    use std::sync::Arc;
    use vfs::ExecutionScope;
    use vfs::directory::helper::DirectlyMutable;
    use vfs::service::endpoint;

    #[fuchsia::test]
    async fn device_handler_unpublishes_removed_devices() {
        let scope = ExecutionScope::new();
        let service_dir = vfs::pseudo_directory! {};
        let service_client = vfs::directory::serve_read_only(service_dir.clone(), scope.clone());

        let (watcher, device_stream) =
            Watcher::new(vec![Box::new(DirSource::new(service_client, "test-svc", Parent::Dev))])
                .await
                .expect("failed to create watcher");

        let device_publisher = DevicePublisher::new(scope.clone());
        let block_dir =
            vfs::directory::serve_read_only(device_publisher.block_dir(), scope.clone());
        let debug_block_dir =
            vfs::directory::serve_read_only(device_publisher.debug_block_dir(), scope.clone());

        let watch_mask = fio::WatchMask::ADDED | fio::WatchMask::REMOVED;
        let mut block_watcher = DirWatcher::new_with_mask(&block_dir, watch_mask).await.unwrap();
        let mut debug_watcher =
            DirWatcher::new_with_mask(&debug_block_dir, watch_mask).await.unwrap();

        let config = Arc::new(fshost_config::Config { gpt: false, ..default_test_config() });
        let (mut shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let env = FshostEnvironment::new(
            config.clone(),
            fuchsia_inspect::Inspector::default(),
            watcher,
            Arc::new(RegisteredDevices::default()),
            device_publisher,
            scope.clone(),
            shutdown_tx.clone(),
            vec![],
        );
        let mut manager = Manager::new(&config, Arc::new(Mutex::new(env)), vec![]);
        let handler_task = fasync::Task::spawn(async move {
            manager.device_handler(device_stream, shutdown_rx).await.unwrap();
            manager.shutdown().await.unwrap();
        });

        // Adding a device publishes it to both /debug_block and /block.
        service_dir
            .add_entry(
                "dev0",
                vfs::pseudo_directory! {
                    "volume" => endpoint(|_scope, _channel| {}),
                },
            )
            .unwrap();
        wait_for_event(&mut debug_watcher, WatchEvent::ADD_FILE, "000").await;
        wait_for_event(&mut block_watcher, WatchEvent::ADD_FILE, "000").await;
        assert_eq!(entry_names(&debug_block_dir).await, ["000"]);
        assert_eq!(entry_names(&block_dir).await, ["000"]);

        // Removing the device unpublishes it from both directories.
        assert!(service_dir.remove_entry("dev0", false).unwrap().is_some());
        wait_for_event(&mut debug_watcher, WatchEvent::REMOVE_FILE, "000").await;
        wait_for_event(&mut block_watcher, WatchEvent::REMOVE_FILE, "000").await;
        assert!(entry_names(&debug_block_dir).await.is_empty());
        assert!(entry_names(&block_dir).await.is_empty());

        // Adding a new device publishes only the new entry (and removal did not advance index).
        service_dir
            .add_entry(
                "dev1",
                vfs::pseudo_directory! {
                    "volume" => endpoint(|_scope, _channel| {}),
                },
            )
            .unwrap();
        wait_for_event(&mut debug_watcher, WatchEvent::ADD_FILE, "001").await;
        wait_for_event(&mut block_watcher, WatchEvent::ADD_FILE, "001").await;
        assert_eq!(entry_names(&debug_block_dir).await, ["001"]);
        assert_eq!(entry_names(&block_dir).await, ["001"]);

        shutdown_tx.send(FshostShutdownResponder::Crash("test")).await.unwrap();
        handler_task.await;
    }
}
