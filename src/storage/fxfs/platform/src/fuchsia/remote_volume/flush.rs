// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{FxRemoteVolume, LayerLease, MAX_PINNED_SUPERSEDED_LAYERS};
use anyhow::{Context, Error, anyhow, bail};
use async_trait::async_trait;
use fidl_fuchsia_fxfs as ffxfs;
use fuchsia_async as fasync;
use futures::future::{Either, select};
use fxfs::errors::FxfsError;
use fxfs::filesystem::FlushReason;
use fxfs::log::error;
use fxfs::lsm_tree::LockedLayer;
use fxfs::object_store::object_record::{AttributeId, ObjectKey, ObjectValue};
use fxfs::object_store::transaction::{LockKey, Options, Transaction, lock_keys};
use fxfs::object_store::{ObjectStore, RemoteStoreHooks};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use zx::Peered as _;

#[fxfs_trace::trace]
impl FxRemoteVolume {
    /// Returns a consistent snapshot of the store's persistent layers and matching sequence.
    #[trace]
    pub async fn get_layer_set(&self) -> Result<ffxfs::LayerSet, Error> {
        let fs = self.store.filesystem();
        // Hold the flush read lock while capturing `seq`, the persistent layers, and their leases
        // from the same epoch. Dropping the lock before the caller sends the `LayerSet` is safe:
        // the returned leases prevent later flushes from reaping these layers, and `sequence`
        // allows the client to order snapshots against `WatchLayers`.
        let _flush_guard = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::flush(self.store.store_object_id())])
            .await;
        let (seq, _dropped_pending) = {
            let mut state = self.state.lock();
            let seq = state.reader.layer_seq();
            let dropped = state.pending_layer_set.take_if(|pending| pending.sequence == seq);
            (seq, dropped)
        };
        drop(_dropped_pending);
        self.get_layer_set_with_sequence(seq)
    }

    #[trace]
    fn get_layer_set_with_sequence(&self, sequence: u32) -> Result<ffxfs::LayerSet, Error> {
        let layer_set = self.store.tree().immutable_layer_set();
        let mut layer_vmos = Vec::with_capacity(layer_set.layers.len());
        let rights =
            zx::Rights::BASIC | zx::Rights::READ | zx::Rights::MAP | zx::Rights::GET_PROPERTY;
        for layer in layer_set.layers.iter() {
            let handle = layer.handle().ok_or_else(|| {
                anyhow!(FxfsError::Inconsistent)
                    .context("immutable layer missing backing ReadObjectHandle")
            })?;
            let object_id = handle.object_id();
            let vmo = handle
                .get_vmo()
                .ok_or_else(|| {
                    anyhow!(FxfsError::NotSupported)
                        .context("remote volumes require VMO-backed layers")
                })?
                .duplicate_handle(rights)?;
            layer_vmos.push((object_id, vmo));
        }

        let lease_rights = zx::Rights::TRANSFER | zx::Rights::DUPLICATE;
        let mut layer_files = Vec::with_capacity(layer_vmos.len());
        let mut state = self.state.lock();
        let is_closed = state.reader.is_closed();
        for (object_id, vmo) in layer_vmos {
            let lease = if is_closed {
                let (_, client_lease) = zx::EventPair::create();
                client_lease.replace_handle(lease_rights)?
            } else {
                state
                    .layer_leases
                    .entry(object_id)
                    .or_insert_with(LayerLease::new)
                    .client_lease
                    .duplicate_handle(lease_rights)?
            };
            layer_files.push(ffxfs::LayerFile { object_id, vmo, lease });
        }
        Ok(ffxfs::LayerSet { sequence, layers: layer_files })
    }
}

#[fxfs_trace::trace]
#[async_trait]
impl RemoteStoreHooks for FxRemoteVolume {
    #[trace]
    async fn begin_flush(
        &self,
        store: &ObjectStore,
        reason: FlushReason,
        begin_flush_txn: Transaction<'_>,
    ) -> Result<Option<u32>, Error> {
        let filesystem = store.filesystem();
        let local_fs = filesystem.ensure_local();
        let journal = local_fs.journal().clone();
        if journal.is_terminated() {
            self.close_fifo().await;
            bail!(zx::Status::BAD_STATE);
        }

        let mut drain = self.drain_state.lock().await;
        if journal.is_terminated() {
            self.close_fifo_locked(&mut drain);
            bail!(zx::Status::BAD_STATE);
        }

        let (sealed_seq, pre_seal_batch) = if self.is_closed() {
            (self.state.lock().reader.layer_seq(), None)
        } else {
            let seal_res = self.state.lock().reader.seal_layer_and_drain();
            match seal_res {
                Ok((new_seq, mut batch)) => {
                    let mut ok = true;
                    for (seq, cmd) in batch.drain() {
                        if let Err(e) = self.handle_wire_command(&mut drain, seq, cmd).await {
                            error!(
                                e:?,
                                store_id = store.store_object_id(),
                                seq;
                                "handle_wire_command failed in begin_flush; closing FIFO"
                            );
                            self.close_fifo_locked(&mut drain);
                            if journal.is_terminated() {
                                return Err(e);
                            }
                            ok = false;
                            break;
                        }
                    }
                    (new_seq, ok.then_some(batch))
                }
                Err(e) => {
                    error!(
                        e:?,
                        store_id = store.store_object_id();
                        "seal_layer_and_drain failed in begin_flush; closing FIFO"
                    );
                    let seq = self.state.lock().reader.layer_seq();
                    self.close_fifo_locked(&mut drain);
                    (seq, None)
                }
            }
        };

        let needs_layer_write = store.needs_layer_write(reason);
        if needs_layer_write {
            if let Err(e) =
                begin_flush_txn.commit().await.context("Failed to commit BeginFlush transaction")
            {
                error!(
                    e:?,
                    store_id = store.store_object_id();
                    "Failed to commit BeginFlush transaction in begin_flush; closing FIFO"
                );
                self.close_fifo_locked(&mut drain);
                return Err(e);
            }
        } else {
            drop(begin_flush_txn);
        }

        if let Some(batch) = pre_seal_batch
            && let Err(e) = self
                .replenish_credits_locked(&mut drain)
                .and_then(|()| self.state.lock().reader.commit_batch(batch).map_err(Into::into))
        {
            error!(
                e:?,
                store_id = store.store_object_id();
                "Post-seal FIFO bookkeeping failed; closing FIFO"
            );
            self.close_fifo_locked(&mut drain);
        }

        if !needs_layer_write {
            drop(drain);
            self.end_flush(sealed_seq).await?;
            return Ok(None);
        }

        Ok(Some(sealed_seq))
    }

    #[trace]
    async fn end_flush(&self, sealed_layer_seq: u32) -> Result<(), Error> {
        if self.closing.load(Ordering::Acquire) || self.is_closed() {
            return Ok(());
        }
        {
            let mut drain = self.drain_state.lock().await;
            if self.closing.load(Ordering::Acquire) || self.is_closed() {
                return Ok(());
            }
            if let Err(e) = self.replenish_credits_locked(&mut drain) {
                error!(
                    e:?,
                    store_id = self.store.store_object_id();
                    "replenish_credits_locked failed in end_flush; closing FIFO"
                );
                self.close_fifo_locked(&mut drain);
                return Ok(());
            }
        }
        let layer_set = match self.get_layer_set_with_sequence(sealed_layer_seq) {
            Ok(layer_set) => layer_set,
            Err(e) => {
                error!(
                    e:?,
                    store_id = self.store.store_object_id(),
                    sealed_layer_seq;
                    "get_layer_set_with_sequence failed in end_flush; closing FIFO"
                );
                self.close_fifo().await;
                if self.store.filesystem().ensure_local().journal().is_terminated() {
                    return Err(e);
                }
                return Ok(());
            }
        };
        let layer_watcher = {
            let mut state = self.state.lock();
            if self.closing.load(Ordering::Acquire) || state.reader.is_closed() {
                return Ok(());
            }
            match state.layer_watcher.take() {
                Some(layer_watcher) => layer_watcher,
                None => {
                    state.pending_layer_set = Some(layer_set);
                    return Ok(());
                }
            }
        };
        let _ = layer_watcher.send(Ok(layer_set));
        Ok(())
    }

    #[trace]
    async fn reap_old_layers(
        &self,
        parent_store: &Arc<ObjectStore>,
        old_layers: Vec<LockedLayer<ObjectKey, ObjectValue>>,
        txn_options: Options<'_>,
    ) -> Result<(), Error> {
        for layer in old_layers {
            let object_id = layer.handle().map(|h| h.object_id());
            let (server_lease, defer_allowed, pinned) = {
                let mut state = self.state.lock();
                let server_lease = object_id
                    .and_then(|oid| state.layer_leases.remove(&oid))
                    .map(|LayerLease { server_lease, client_lease }| {
                        // Drop the server's copy before checking `is_closed()` so `server_lease`
                        // reflects only client-held leases.
                        drop(client_lease);
                        server_lease
                    })
                    .filter(|lease| !lease.is_closed().unwrap_or(true));
                if server_lease.is_some()
                    && !self.closing.load(Ordering::Acquire)
                    && !state.reader.is_closed()
                {
                    if state.pinned_superseded_layers < MAX_PINNED_SUPERSEDED_LAYERS {
                        state.pinned_superseded_layers += 1;
                        (server_lease, true, state.pinned_superseded_layers)
                    } else {
                        (server_lease, false, state.pinned_superseded_layers)
                    }
                } else {
                    (None, false, state.pinned_superseded_layers)
                }
            };

            if let Some(server_lease) = server_lease {
                if defer_allowed {
                    let parent_store = parent_store.clone();
                    let weak_self = self.weak_self.clone();
                    let decrement_guard = scopeguard::guard(weak_self.clone(), |weak_self| {
                        if let Some(this) = weak_self.upgrade() {
                            this.state.lock().pinned_superseded_layers -= 1;
                        }
                    });
                    self.layer_reap_scope.spawn(async move {
                        let _decrement_guard = decrement_guard;
                        loop {
                            let wake = {
                                let Some(this) = weak_self.upgrade() else {
                                    break;
                                };
                                let wake = this.consumer_wake.listen();
                                if this.closing.load(Ordering::Acquire) || this.is_closed() {
                                    break;
                                }
                                wake
                            };
                            if server_lease.is_closed().unwrap_or(true) {
                                break;
                            }
                            let on_peer_closed = fasync::OnSignals::new(
                                &server_lease,
                                zx::Signals::EVENTPAIR_PEER_CLOSED,
                            );
                            match select(pin!(on_peer_closed), pin!(wake)).await {
                                Either::Left(_) => break,
                                Either::Right(_) => continue,
                            }
                        }
                        layer.close_layer().await;
                        if let Some(object_id) = object_id {
                            parent_store
                                .filesystem()
                                .queue_tombstone_object(parent_store.store_object_id(), object_id);
                        }
                    });
                    continue;
                }
                error!(
                    store_id = self.store.store_object_id(),
                    pinned,
                    max_pinned = MAX_PINNED_SUPERSEDED_LAYERS;
                    "Too many pinned superseded layers; closing FIFO and reaping inline"
                );
                self.close_fifo().await;
            }

            layer.close_layer().await;
            if let Some(object_id) = object_id {
                parent_store
                    .tombstone_object(object_id, txn_options, None)
                    .await
                    .context("Failed to tombstone old layer")?;
            }
        }
        Ok(())
    }

    async fn did_tombstone_object(&self, object_id: u64) {
        self.node_cache.on_tombstone_complete(object_id);
        // Object tombstoning runs asynchronously in the graveyard after the FIFO drain completes;
        // top up FIFO credits now so a client blocked on `NoSpace` observes the freed space.
        self.try_replenish_credits().await;
    }

    async fn did_tombstone_attribute(&self, object_id: u64, attribute_id: AttributeId) {
        self.node_cache.on_attribute_tombstone_complete(object_id, attribute_id);
        // Attribute tombstoning runs asynchronously in the graveyard after the FIFO drain
        // completes; top up FIFO credits now so a client blocked on `NoSpace` observes the freed
        // space.
        self.try_replenish_credits().await;
    }

    fn has_pending_transactions(&self) -> bool {
        let state = self.state.lock();
        !state.reader.is_closed()
            && (state.reader.pending_transactions_count() > 0
                || state.reader.has_uncommitted_batch())
    }
}
