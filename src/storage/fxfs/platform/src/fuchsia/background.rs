// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::memory_pressure::{MemoryPressureLevel, MemoryPressureMonitor};
use crate::fuchsia::volume::MemoryPressureConfig;
use fuchsia_async as fasync;
use futures::channel::oneshot;
use futures::stream::{self, FusedStream, Stream};
use futures::{FutureExt, StreamExt};
use fxfs::log::*;
use fxfs::object_store::ObjectStore;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;

pub(super) trait BackgroundFlushTarget: Send + Sync + 'static {
    fn store(&self) -> &Arc<ObjectStore>;
    fn set_cache_limit(&self, _limit: usize) {}
    /// Updates the active dirty-byte hard ceiling when memory pressure changes.
    fn set_dirty_bytes_limit(&self, _limit: u64) {}
    fn flush_periodic(&self) -> impl Future<Output = ()> + Send;
    fn minimize_memory(&self) -> impl Future<Output = ()> + Send;
    /// Waits until a latched dirty-ceiling flush request is pending for this volume.
    fn wait_dirty_flush_request(&self) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }
    /// Drains the dirtiest files on this volume until global dirty bytes drop to the drain target.
    fn flush_dirty_if_needed(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

pub(super) fn spawn_volume_background_task<T: BackgroundFlushTarget>(
    target: Arc<T>,
    config: MemoryPressureConfig,
    mem_monitor: Option<&MemoryPressureMonitor>,
) -> (fasync::Task<()>, oneshot::Sender<()>) {
    let (tx, rx) = oneshot::channel();
    let task = if let Some(mem_monitor) = mem_monitor {
        fasync::Task::spawn(volume_background_task(
            target,
            config,
            mem_monitor.get_level_stream(),
            rx,
        ))
    } else {
        // With no memory pressure monitoring, just stub the stream out as always pending.
        fasync::Task::spawn(volume_background_task(target, config, stream::pending(), rx))
    };
    (task, tx)
}

#[fxfs_trace::trace]
async fn volume_background_task<T: BackgroundFlushTarget>(
    target: Arc<T>,
    config: MemoryPressureConfig,
    mut level_stream: impl Stream<Item = MemoryPressureLevel> + FusedStream + Unpin,
    terminate: oneshot::Receiver<()>,
) {
    let store_id = target.store().store_object_id();
    debug!(store_id; "Volume background_task start");
    let mut terminate = terminate.fuse();
    // Default to the normal period until updates come from the `level_stream`.
    let mut level = MemoryPressureLevel::Normal;
    let mut timer = pin!(fasync::Timer::new(config.for_level(&level).background_task_period));

    loop {
        let mut should_terminate = false;
        let mut should_flush = false;
        let mut should_flush_dirty = false;
        let mut low_mem = false;
        let mut should_purge_layer_files = false;
        let mut should_update_limits = false;

        let mut dirty_flush = pin!(target.wait_dirty_flush_request().fuse());

        futures::select_biased! {
            _ = terminate => should_terminate = true,
            new_level = level_stream.next() => {
                // Because `level_stream` will never terminate, this is safe to unwrap.
                let new_level = new_level.unwrap();
                // At critical levels, it's okay to undertake expensive work immediately
                // to reclaim memory.
                low_mem = matches!(new_level, MemoryPressureLevel::Critical);
                should_purge_layer_files = true;
                if new_level != level {
                    level = new_level;
                    should_update_limits = true;
                    let level_config = config.for_level(&level);
                    timer.as_mut().reset(fasync::MonotonicInstant::after(
                        level_config.background_task_period.into())
                    );
                    debug!(
                        "Background task period changed to {:?} due to new memory pressure \
                        level ({:?}).",
                        config.for_level(&level).background_task_period, level
                    );
                }
            }
            _ = timer => {
                timer.as_mut().reset(fasync::MonotonicInstant::after(
                    config.for_level(&level).background_task_period.into())
                );
                should_flush = true;
                // Only purge layer file caches once we have elevated memory pressure.
                should_purge_layer_files = !matches!(level, MemoryPressureLevel::Normal);
            }
            _ = dirty_flush => should_flush_dirty = true,
        };
        if should_terminate {
            break;
        }
        // Maybe close extra files *before* iterating them for flush/low mem.
        if should_update_limits {
            let level_config = config.for_level(&level);
            target.set_cache_limit(level_config.cache_size_limit);
            target.set_dirty_bytes_limit(level_config.dirty_bytes_limit);
        }
        if should_flush_dirty {
            target.flush_dirty_if_needed().await;
        }
        if should_flush {
            target.flush_periodic().await;
        } else if low_mem {
            // This is a softer version of flushing files, so don't bother if we're flushing.
            target.minimize_memory().await;
        }
        if should_purge_layer_files {
            for layer in target.store().tree().immutable_layer_set().layers {
                layer.purge_cached_data();
            }
        }
    }
    debug!(store_id; "Volume background_task end");
}
