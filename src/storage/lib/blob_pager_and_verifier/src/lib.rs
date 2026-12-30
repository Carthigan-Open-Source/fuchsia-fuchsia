// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Coordinates pager-backed blob VMOs, driver-level page fault handling, and cryptographic
//! verification.
//!
//! # Overview
//! `BlobPagerAndVerifier` manages pager-backed VMOs for blobs. It decouples page fault servicing
//! from the filesystem by having the block driver read and decompress raw disk blocks directly,
//! while `BlobPagerAndVerifier` cryptographically verifies the pages before supplying them to
//! the pager VMO to unblock client reads.
//!
//! # Blob Opening and Caching
//! When a client requests a blob via `create_vmo`:
//! - **If already cached**: Clones and returns a new read-only child VMO immediately.
//! - **If currently opening**: Suspends until the in-flight request finishes, then clones and
//!   returns a child VMO once ready.
//! - **If not in cache**: Registers the blob's extent mappings with Fxfs, creates the pager-backed
//!   VMO, caches it, and returns a child VMO to the caller.
//!
//! # Page Fault Handling and Verification
//! 1. When a client reads an unpopulated page, the kernel generates a page request on the pager
//!    port, which the block driver monitors directly.
//! 2. The driver reads and decompresses the disk blocks according to the blob's extent mappings,
//!    then writes unverified pages and Merkle metadata into a shared delivery queue VMO.
//! 3. `BlobPagerAndVerifier` verifies the incoming pages against the blob's Merkle tree:
//!    - On success, it supplies the verified pages to the pager VMO (`zx_pager_supply_pages`),
//!      unblocking the client read.
//!    - On verification failure, it fails the request with `ZX_ERR_IO_DATA_INTEGRITY`.
//!
//! # Eviction and Teardown
//! 1. Clients receive read-only child VMOs cloned from the parent pager VMO.
//! 2. When all client handles to a blob are dropped, the kernel notifies the cache via
//!    `ZX_VMO_ZERO_CHILDREN`.
//! 3. The cache evicts the inactive blob and closes its mapping session with Fxfs, reclaiming
//!    driver extent tracking and kernel pager resources.

mod compressed_child;
mod delivery;
mod profile;

use delivery::UnverifiedPages;
pub use delivery::{DeliveryQueueProcessor, DeliveryQueueProvider, TestVmoProvider};
pub use profile::ProfileRecording;
pub use storage_profile::BOOT_PROFILE_NAME;

use anyhow::{Context, Error, anyhow, bail};
use event_listener as _;
use fidl::endpoints::Proxy as _;
use fidl_fuchsia_storage_block as fblock;
use fidl_fuchsia_storage_cache as fcache;
use fidl_fuchsia_storage_mapping as fmapping;
use fuchsia_async as fasync;
use fuchsia_hash::{HASH_SIZE, Hash};
use fuchsia_merkle::{BLOCK_SIZE, MerkleVerifier, ReadSizedMerkleVerifier};
use fuchsia_sync::Mutex;
use futures::TryStreamExt as _;
use futures::lock::Mutex as AsyncMutex;
use linked_hash_map::LinkedHashMap;
use mapping::expected_merkle_leaf_count;
use refaults_vmo::{AtomicBitVec, PageFaultCounter};
use std::collections::{HashMap, HashSet, VecDeque, hash_map};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use storage_ptr_slice::PtrByteSlice;
use storage_units::page_size;
use zx;

/// Default maximum number of unreferenced blobs retained in the LRU cache, matching Fxfs's
/// `DIRENT_CACHE_LIMIT`.
const DEFAULT_CACHE_CAPACITY: usize = 2000;

/// Maximum allowed logical size of a child VMO created via `FileSession::CreateVmo` (16 GiB).
/// Bounds the per-page `AtomicBitVec` allocation to 512 KiB so an invalid or corrupted size cannot
/// OOM the process.
const MAX_CHILD_VMO_SIZE: u64 = 16 * 1024 * 1024 * 1024;

// A `fuchsia_async::PacketReceiver` that watches for a VMO to reach zero children and triggers
// cache eviction.
struct ZeroChildrenReceiver {
    blob: OnceLock<Weak<CachedBlob>>,
}

impl fasync::PacketReceiver for ZeroChildrenReceiver {
    fn receive_packet(&self, packet: zx::Packet) {
        if let zx::PacketContents::SignalOne(signals) = packet.contents() {
            if signals.observed().contains(zx::Signals::VMO_ZERO_CHILDREN) {
                if let Some(cached_blob) = self.blob.get().and_then(|w| w.upgrade()) {
                    if let Some(cache) = cached_blob.cache.upgrade() {
                        cache.on_zero_children(&cached_blob);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct InlineTailQueue {
    busy: bool,
    pending: VecDeque<delivery::ChildInlineTail>,
}

/// High bit of `retain_state`, set when a kernel `wait_async(ZX_VMO_ZERO_CHILDREN)` registration
/// (or an in-flight packet from it) is active for `CachedBlob::vmo`. The low 31 bits hold the
/// in-process retain count (`FileSession`s and in-flight `ChildInlineTail` reads).
const WATCHING_ZERO_CHILDREN: u32 = 1 << 31;

// Holds the state and resources for an open blob residing in the cache.
//
// When a blob is opened, this bundles:
// - The root pager VMO that clients clone from (so we can detect when all handles close).
// - The Fxfs session key used by the block driver to deliver data and to close the mapping.
// - The Merkle tree verifier used to check incoming pages from the driver.
// - The ZeroChildrenReceiver registration that watches for zero children to trigger eviction.
struct CachedBlob {
    // The parent pager-backed VMO. Clients only receive child clones so the kernel can notify us
    // via `ZX_VMO_ZERO_CHILDREN` when all clients have dropped their handles.
    vmo: zx::Vmo,
    // The Merkle root hash of the blob (its unique identifier).
    root_hash: [u8; 32],
    // Weak back-reference to Cache to avoid an Arc reference cycle, since the cache already
    // holds an Arc to this blob.
    cache: Weak<Cache>,
    // Session key assigned by Fxfs for this blob mapping, used in driver delivery commands and when
    // closing the session.
    vmo_key: u64,
    // Blob size in bytes.
    len: u64,
    // Keeps ZeroChildrenReceiver registered on the async loop while this blob is alive.
    registration: fasync::ReceiverRegistration<ZeroChildrenReceiver>,
    // Merkle tree verifier, initialised once the driver delivers the blob's leaf hashes.
    merkle_verifier: OnceLock<ReadSizedMerkleVerifier>,
    // Tracks which pages have been supplied at least once to distinguish first-time page faults
    // from refaults while the blob remains cached.
    pages_supplied: AtomicBitVec,
    // Set when the blob is explicitly evicted (e.g. deleted by GC) while still referenced, so
    // `update_retain_state` closes it immediately once all child VMOs and retainers drop rather
    // than caching it in `unreferenced_lru`.
    evicted: AtomicBool,
    // Set when `evict` or `clear_cache` explicitly closes `vmo_key` on `mapping_session`,
    // suppressing the fire-and-forget close spawned by `Drop`.
    closed: AtomicBool,
    // Set once a read-only handle to `vmo` has been registered on the parent `MapperSession` for
    // compressed EROFS child zmap lookups.
    vmo_registered: AtomicBool,
}

// RAII guard retaining a `CachedBlob` in `Cache` across `FileSession`s and inline-tail reads.
struct RetainedBlob(Arc<CachedBlob>);

impl std::ops::Deref for RetainedBlob {
    type Target = CachedBlob;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for RetainedBlob {
    fn drop(&mut self) {
        if let Some(cache) = self.0.cache.upgrade() {
            cache.release(&self.0);
        }
    }
}

impl CachedBlob {
    fn create_child(&self) -> Result<zx::Vmo, zx::Status> {
        self.vmo.create_child(zx::VmoChildOptions::REFERENCE | zx::VmoChildOptions::NO_WRITE, 0, 0)
    }

    fn has_children(&self) -> bool {
        self.vmo.info().map(|info| info.num_children > 0).unwrap_or(false)
    }

    fn wait_for_zero_children(&self) {
        // Use `self.registration.port()` rather than `fasync::EHandle::local().port()` so
        // non-executor delivery worker threads can also re-arm this signal.
        let _ = self.vmo.wait_async(
            self.registration.port(),
            self.registration.key(),
            zx::Signals::VMO_ZERO_CHILDREN,
            zx::WaitAsyncOpts::empty(),
        );
    }
}

impl Drop for CachedBlob {
    fn drop(&mut self) {
        let cache = self.cache.upgrade();
        if self.vmo_registered.load(Ordering::Acquire)
            && let Some(cache) = &cache
        {
            // Detach before `close_vmo` so any handle `block_server`'s `"child-pager"` thread
            // already cloned cannot fault on an expired `vmo_key` and hang; `detach_vmo`
            // synchronously fails in-flight and future reads with `ZX_ERR_BAD_STATE` and emits
            // `ZX_PAGER_VMO_COMPLETE`.
            let _ = cache.pager.detach_vmo(&self.vmo);
            let _ = cache.mapper_session.close_vmo(self.vmo_key);
        }
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(cache) = cache {
            let session = cache.mapping_session.clone();
            let vmo_key = self.vmo_key;
            cache.scope.spawn(async move {
                let _ = session.close(vmo_key).await;
            });
        }
    }
}

enum OpeningRegistration {
    Pending,
    Ready { verifier: ReadSizedMerkleVerifier, leaf_count: usize },
    Failed(zx::Status),
}

struct OpeningState {
    root_hash: [u8; 32],
    event: Arc<event_listener::Event>,
    registration: OpeningRegistration,
    evicted: bool,
}

struct FailedState {
    blob: Arc<CachedBlob>,
    retain_state: u32,
    status: zx::Status,
}

enum BlobState {
    // The blob is actively opening: extents are being registered with Fxfs and the pager VMO is
    // being created. Concurrent requests wait on `event`. Early registration outcomes delivered by
    // the driver are recorded in `OpeningState::registration`.
    Opening(Box<OpeningState>),

    // The blob's pager-backed VMO is created and cached. `retain_state` packs
    // `WATCHING_ZERO_CHILDREN` (bit 31) with the in-process retain count (bits 0..31); while the
    // retain count is non-zero, the blob cannot enter `unreferenced_lru` or be evicted.
    Ready { blob: Arc<CachedBlob>, retain_state: u32 },

    // The blob's metadata registration failed with `status`. Kept in the cache while referenced so
    // subsequent opens and page deliveries fail with `status`, then evicted immediately once all
    // child VMOs and in-process retainers drop.
    Failed(Box<FailedState>),
}

// `OpeningState` and `FailedState` are boxed because they are transient or rare failure states
// while nearly all entries in `CacheState::blob_states_by_key` are steady-state `Ready` values;
// keeping `retain_state` at 32 bits lets the enum discriminant share the struct padding so
// `BlobState` stays two pointer words.
const _: () = assert!(std::mem::size_of::<BlobState>() == 2 * std::mem::size_of::<usize>());

impl BlobState {
    fn blob_and_retain_state_mut(&mut self) -> Option<(&Arc<CachedBlob>, &mut u32)> {
        match self {
            Self::Opening(_) => None,
            Self::Ready { blob, retain_state } => Some((blob, retain_state)),
            Self::Failed(failed) => Some((&failed.blob, &mut failed.retain_state)),
        }
    }

    fn into_cached_blob(self) -> Option<Arc<CachedBlob>> {
        match self {
            Self::Opening(_) => None,
            Self::Ready { blob, .. } => Some(blob),
            Self::Failed(failed) => Some(failed.blob),
        }
    }
}

pub(crate) struct ActiveRecording {
    // Blobs opened by external clients during the active recording window.
    pub(crate) opened_hashes: HashSet<Hash>,
    // Maps session key to Merkle root hash for all blobs opened or accessed during the recording
    // window, retained until recording stops even if a blob is evicted before then. When all child
    // VMO handles are dropped (`ZX_VMO_ZERO_CHILDREN`), `Cache` evicts the blob and closes its
    // session key; if the same blob is later opened again during the same recording window, `Cache`
    // allocates a new monotonically increasing session key for it. Retaining every key to `Hash`
    // mapping ensures page requests recorded by the driver under any of those keys resolve back to
    // the blob's `Hash` when recording stops.
    pub(crate) hash_by_key: HashMap<u64, Hash>,
}

// Holds a pager-backed VMO created for a file in a `FileSession` (e.g. an EROFS file mapped inside
// a parent blob) along with its parent blob key and unaligned logical byte size.
struct ChildVmo {
    parent_key: u64,
    vmo: zx::Vmo,
    len: u64,
    // Tracks which pages have been supplied at least once to distinguish first-time page faults
    // from refaults.
    pages_supplied: AtomicBitVec,
}

struct CacheState {
    next_key: u64,
    // Maps blob Merkle root hash to the client-allocated mapping session key.
    keys_by_hash: HashMap<[u8; 32], u64>,
    blob_states_by_key: HashMap<u64, BlobState>,
    recording: Option<ActiveRecording>,
    // Maps `child_vmo_key` to the child VMO registered via
    // `BlobPagerAndVerifier::open_child_session`.
    child_vmos: HashMap<u64, Arc<ChildVmo>>,
    // LRU map of `vmo_key`s for `Ready` blobs that currently have zero open child VMOs.
    unreferenced_lru: LinkedHashMap<u64, ()>,
}

impl Default for CacheState {
    fn default() -> Self {
        Self {
            next_key: 1,
            keys_by_hash: HashMap::default(),
            blob_states_by_key: HashMap::default(),
            recording: None,
            child_vmos: HashMap::default(),
            unreferenced_lru: LinkedHashMap::default(),
        }
    }
}

impl CacheState {
    fn generate_key(&mut self) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        key
    }

    // Returns `true` if `key` was previously allocated by `generate_key` and has since been
    // closed or evicted from both `blob_states_by_key` and `child_vmos`.
    fn is_expired_key(&self, key: u64) -> bool {
        0 < key
            && key < self.next_key
            && !self.blob_states_by_key.contains_key(&key)
            && !self.child_vmos.contains_key(&key)
    }

    // Increments the in-process retain count for the `Ready` blob registered under `key`, removing
    // it from `unreferenced_lru` if it was previously unreferenced so it cannot be evicted while
    // the returned `RetainedBlob` is alive.
    fn retain_ready(
        &mut self,
        key: u64,
        pending_status: zx::Status,
    ) -> Result<RetainedBlob, zx::Status> {
        match self.blob_states_by_key.get_mut(&key) {
            Some(BlobState::Ready { blob, retain_state }) => {
                let blob = blob.clone();
                debug_assert!(*retain_state & !WATCHING_ZERO_CHILDREN < !WATCHING_ZERO_CHILDREN);
                let was_unreferenced = *retain_state == 0;
                *retain_state += 1;
                if was_unreferenced {
                    self.unreferenced_lru.remove(&key);
                }
                Ok(RetainedBlob(blob))
            }
            Some(BlobState::Failed(failed)) => Err(failed.status),
            Some(BlobState::Opening(opening)) => match opening.registration {
                OpeningRegistration::Failed(status) => Err(status),
                OpeningRegistration::Pending | OpeningRegistration::Ready { .. } => {
                    Err(pending_status)
                }
            },
            None => Err(pending_status),
        }
    }

    fn remove_blob(&mut self, key: u64) -> Option<Arc<CachedBlob>> {
        self.unreferenced_lru.remove(&key);
        let cached = self.blob_states_by_key.remove(&key).and_then(BlobState::into_cached_blob)?;
        if let hash_map::Entry::Occupied(entry) = self.keys_by_hash.entry(cached.root_hash) {
            if *entry.get() == key {
                entry.remove();
            }
        }
        Some(cached)
    }

    // Transitions a `Ready` blob to `Failed(status)` (or updates an already-`Failed` entry), or
    // evicts it immediately if it is currently unreferenced. Distinguishes evicted vs. retained
    // blobs so callers skip `ZX_PAGER_OP_FAIL` on already-unreferenced evictions and drop
    // evicted blobs outside `Cache::state`. Child VMOs only exist while a `RetainedBlob` is held,
    // so only scan `child_vmos` when the retain count is non-zero.
    fn fail_cached_blob(&mut self, key: u64, status: zx::Status) -> Option<FailedBlob> {
        let was_in_lru = self.unreferenced_lru.remove(&key).is_some();
        let (blob, retain_state, existing_failed) = match self.blob_states_by_key.remove(&key) {
            Some(BlobState::Ready { blob, retain_state }) => (blob, retain_state, None),
            Some(BlobState::Failed(failed)) => {
                (failed.blob.clone(), failed.retain_state, Some(failed))
            }
            other => {
                if let Some(other) = other {
                    self.blob_states_by_key.insert(key, other);
                }
                return None;
            }
        };
        if was_in_lru || (retain_state & !WATCHING_ZERO_CHILDREN == 0 && !blob.has_children()) {
            if let hash_map::Entry::Occupied(entry) = self.keys_by_hash.entry(blob.root_hash) {
                if *entry.get() == key {
                    entry.remove();
                }
            }
            Some(FailedBlob::Evicted(blob))
        } else {
            let child_vmos = if retain_state & !WATCHING_ZERO_CHILDREN > 0 {
                self.child_vmos_for_parent(key)
            } else {
                Vec::new()
            };
            let failed = match existing_failed {
                Some(mut failed) => {
                    failed.status = status;
                    failed
                }
                None => Box::new(FailedState { blob: blob.clone(), retain_state, status }),
            };
            self.blob_states_by_key.insert(key, BlobState::Failed(failed));
            Some(FailedBlob::Retained { blob, child_vmos })
        }
    }

    fn child_vmos_for_parent(&self, parent_key: u64) -> Vec<Arc<ChildVmo>> {
        if self.child_vmos.is_empty() {
            return Vec::new();
        }
        self.child_vmos.values().filter(|child| child.parent_key == parent_key).cloned().collect()
    }

    fn evict_excess_unreferenced(&mut self, capacity: usize) -> Vec<Arc<CachedBlob>> {
        let mut evicted = Vec::new();
        while self.unreferenced_lru.len() > capacity {
            let Some((evict_key, ())) = self.unreferenced_lru.pop_front() else {
                break;
            };
            if let Some(cached) = self.remove_blob(evict_key) {
                evicted.push(cached);
            }
        }
        evicted
    }
}

// Holds a pending reservation for a blob actively being opened.
//
// If dropped before `commit` is called (e.g. due to an early FIDL failure, pager VMO creation
// failure, or cancellation), the `Drop` implementation rolls back the reservation: it evicts the
// key from the cache, queues a close request with Fxfs, and unblocks waiting tasks.
struct PendingEntry {
    cache: Arc<Cache>,
    key: u64,
}

impl PendingEntry {
    fn key(&self) -> u64 {
        self.key
    }

    // Validates any early registration received while opening, constructs the `CachedBlob`,
    // atomically transitions the cache entry from `Opening` to `Ready`, and notifies waiting
    // tasks. Returns an error (rolling back via `PendingEntry::drop`) if registration failed
    // or its leaf count disagrees with `size`.
    fn commit(self, vmo: zx::Vmo, size: u64) -> Result<Arc<CachedBlob>, Error> {
        let zero_children_receiver = ZeroChildrenReceiver { blob: OnceLock::new() };
        let zero_children_registration =
            fasync::EHandle::local().register_receiver(zero_children_receiver);
        let pages_supplied = AtomicBitVec::new(page_size().align_up_to_blocks(size));

        let (cached, event) =
            {
                let mut state = self.cache.state.lock();
                if let Some(BlobState::Opening(opening)) = state.blob_states_by_key.get(&self.key) {
                    match opening.registration {
                        OpeningRegistration::Pending => {}
                        OpeningRegistration::Ready { leaf_count, .. } => {
                            let expected = expected_merkle_leaf_count(size);
                            if leaf_count as u64 != expected {
                                return Err(Error::from(zx::Status::IO_DATA_INTEGRITY).context(
                                    format!(
                                        "RegisterBlob leaf count {leaf_count} disagrees with blob \
                                         size {size} (expected {expected}) for key {}",
                                        self.key
                                    ),
                                ));
                            }
                        }
                        OpeningRegistration::Failed(status) => {
                            return Err(Error::from(status).context(format!(
                                "Blob registration failed while opening key {}",
                                self.key
                            )));
                        }
                    }
                }

                let OpeningState { root_hash, event, registration, evicted } =
                    match state.blob_states_by_key.remove(&self.key) {
                        Some(BlobState::Opening(opening)) => *opening,
                        _ => {
                            unreachable!(
                                "Blob for key {} was unexpectedly not in Opening state",
                                self.key
                            )
                        }
                    };

                let merkle_verifier = OnceLock::new();
                match registration {
                    OpeningRegistration::Ready { verifier, .. } => {
                        let _ = merkle_verifier.set(verifier);
                    }
                    OpeningRegistration::Pending => {}
                    OpeningRegistration::Failed(_) => unreachable!("handled above"),
                }

                let cached = Arc::new(CachedBlob {
                    vmo,
                    root_hash,
                    cache: Arc::downgrade(&self.cache),
                    vmo_key: self.key,
                    len: size,
                    registration: zero_children_registration,
                    merkle_verifier,
                    pages_supplied,
                    evicted: AtomicBool::new(evicted),
                    closed: AtomicBool::new(false),
                    vmo_registered: AtomicBool::new(false),
                });

                cached.registration.receiver().blob.set(Arc::downgrade(&cached)).expect(
                    "Failed to bind CachedBlob to ZeroChildrenReceiver: already initialized",
                );

                state.blob_states_by_key.insert(
                    self.key,
                    BlobState::Ready { blob: cached.clone(), retain_state: WATCHING_ZERO_CHILDREN },
                );
                if let Some(recording) = state.recording.as_mut() {
                    recording.hash_by_key.insert(self.key, Hash::from(root_hash));
                }

                cached.wait_for_zero_children();
                (cached, event)
            };
        event.notify(usize::MAX);
        Ok(cached)
    }
}

impl Drop for PendingEntry {
    fn drop(&mut self) {
        let event = {
            let mut state = self.cache.state.lock();
            match state.blob_states_by_key.get(&self.key) {
                // If the blob committed successfully, there is nothing to roll back.
                Some(BlobState::Ready { .. }) | Some(BlobState::Failed(_)) => return,
                Some(BlobState::Opening(_)) => {
                    if let Some(BlobState::Opening(opening)) =
                        state.blob_states_by_key.remove(&self.key)
                    {
                        let OpeningState { root_hash, event, .. } = *opening;
                        if let hash_map::Entry::Occupied(entry) =
                            state.keys_by_hash.entry(root_hash)
                        {
                            if *entry.get() == self.key {
                                entry.remove();
                            }
                        }
                        event
                    } else {
                        return;
                    }
                }
                None => {
                    log::error!(
                        key = self.key;
                        "PendingEntry::drop: key unexpectedly absent from cache"
                    );
                    return;
                }
            }
        };

        // Queue the close on Fxfs before waking waiters.
        // Note: If `open()` was never called or returned an error, closing this key is safe
        // because the block driver ignores `CloseBlob` for unknown keys. However, if `open()` was
        // in-flight when cancelled, or if `open()` succeeded but subsequent operations failed, this
        // close prevents leaking extent mappings.
        let session = self.cache.mapping_session.clone();
        let key = self.key;
        self.cache.scope.spawn(async move {
            let _ = session.close(key).await;
        });

        // Wake up all suspended tasks concurrently waiting on this blob.
        event.notify(usize::MAX);
    }
}

enum DeliveryBlob {
    Ready(Arc<CachedBlob>),
    Failed(Arc<CachedBlob>, zx::Status),
}

// The outcome of looking up or reserving an entry in `Cache`.
enum CacheLookup {
    // The VMO has been created and cached. Returns a child of it.
    Ready(zx::Vmo),
    // The VMO is currently being created by another request. Contains a listener to await
    // completion.
    Pending(event_listener::EventListener),
    // The blob is absent. Provides a drop-safe pending entry to be used with creation. If the task
    // crashes or returns an early error, the pending state will be cleared from the cache.
    Missing(PendingEntry),
}

// Coordinates the concurrent creation, caching, and verification of pager-backed blobs.
pub(crate) struct Cache {
    state: Mutex<CacheState>,
    pub(crate) mapping_session: fmapping::MappingSessionProxy,
    mapper_session: fblock::MapperSessionProxy,
    pager: Arc<zx::Pager>,
    port: zx::Port,
    delivery_vmo: zx::Vmo,
    pub(crate) scope: fasync::ScopeHandle,
    cache_capacity: usize,
    // Reusable transfer VMOs for supplying `ChildInlineTail` pages.
    transfer_vmos: Mutex<Vec<zx::Vmo>>,
    // Leader-follower queue for servicing `ChildInlineTail` commands so at most one delivery worker
    // thread ever blocks on an evicted or unsupplied parent VMO page.
    inline_tail_queue: Mutex<InlineTailQueue>,
    page_fault_counter: PageFaultCounter,
    // Set when the root `mapper_session` peer closes (e.g. block driver unbind) so all registered
    // parent VMOs are detached synchronously and subsequent `RegisterVmo` completions cannot leave
    // an attached VMO behind.
    mapper_session_closed: AtomicBool,
}

const MAX_POOLED_TRANSFER_VMOS: usize = 8;

// Extracts a `zx::Status` from `err`, defaulting to `zx::Status::BAD_STATE` if none is present.
fn status_from_error(err: &Error) -> zx::Status {
    err.downcast_ref::<zx::Status>().copied().unwrap_or(zx::Status::BAD_STATE)
}

impl Cache {
    fn new(
        mapping_session: fmapping::MappingSessionProxy,
        mapper_session: fblock::MapperSessionProxy,
        pager: Arc<zx::Pager>,
        port: zx::Port,
        delivery_vmo: zx::Vmo,
        scope: fasync::ScopeHandle,
        cache_capacity: usize,
        page_fault_counter: PageFaultCounter,
    ) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            mapping_session,
            mapper_session,
            pager,
            port,
            delivery_vmo,
            scope,
            cache_capacity,
            transfer_vmos: Mutex::new(Vec::new()),
            inline_tail_queue: Mutex::new(InlineTailQueue::default()),
            page_fault_counter,
            mapper_session_closed: AtomicBool::new(false),
        }
    }

    // Detaches all parent VMOs currently registered on `mapper_session` when the root session
    // closes (e.g. block driver unbind), synchronously failing any in-flight `"child-pager"`
    // `parent_vmo.read()` with `ZX_ERR_BAD_STATE` so driver teardown cannot hang.
    fn detach_registered_vmos(&self) {
        self.mapper_session_closed.store(true, Ordering::SeqCst);
        let registered: Vec<Arc<CachedBlob>> = {
            let state = self.state.lock();
            state
                .blob_states_by_key
                .values()
                .filter_map(|blob_state| match blob_state {
                    BlobState::Ready { blob, .. } => Some(blob),
                    BlobState::Failed(failed) => Some(&failed.blob),
                    BlobState::Opening(_) => None,
                })
                .filter(|blob| blob.vmo_registered.load(Ordering::SeqCst))
                .cloned()
                .collect()
        };
        for blob in registered {
            let _ = self.pager.detach_vmo(&blob.vmo);
        }
    }

    fn delivery_vmo(&self) -> &zx::Vmo {
        &self.delivery_vmo
    }

    #[cfg(test)]
    fn get_by_key(&self, key: u64) -> Option<Arc<CachedBlob>> {
        let state = self.state.lock();
        match state.blob_states_by_key.get(&key) {
            Some(BlobState::Ready { blob, .. }) => Some(blob.clone()),
            Some(BlobState::Failed(failed)) => Some(failed.blob.clone()),
            Some(BlobState::Opening(_)) | None => None,
        }
    }

    // Looks up the blob for `key` for page delivery, returning `Ok(None)` if `key` was previously
    // allocated and has since been closed or evicted, or `Err` if `key` is invalid (never
    // allocated, still in `Opening`, or belongs to an active child VMO).
    fn lookup_blob_for_delivery(&self, key: u64) -> Result<Option<DeliveryBlob>, Error> {
        let state = self.state.lock();
        match state.blob_states_by_key.get(&key) {
            Some(BlobState::Ready { blob, .. }) => Ok(Some(DeliveryBlob::Ready(blob.clone()))),
            Some(BlobState::Failed(failed)) => {
                Ok(Some(DeliveryBlob::Failed(failed.blob.clone(), failed.status)))
            }
            Some(BlobState::Opening(_)) | None => {
                if state.is_expired_key(key) {
                    Ok(None)
                } else {
                    bail!("Unknown key {key}");
                }
            }
        }
    }

    fn retain_by_hash(&self, identifier: &[u8; 32]) -> Result<RetainedBlob, zx::Status> {
        let mut state = self.state.lock();
        let key = state.keys_by_hash.get(identifier).copied().ok_or(zx::Status::NOT_FOUND)?;
        state.retain_ready(key, zx::Status::NOT_FOUND)
    }

    fn retain_by_key(&self, key: u64) -> Result<RetainedBlob, zx::Status> {
        self.state.lock().retain_ready(key, zx::Status::BAD_STATE)
    }

    // Registers a pager-backed child VMO (`child_key`) with logical byte size `len` under the
    // parent blob `parent_key`.
    fn register_child_vmo(&self, parent_key: u64, child_key: u64, vmo: zx::Vmo, len: u64) {
        let child_vmo = Arc::new(ChildVmo {
            parent_key,
            vmo,
            len,
            pages_supplied: AtomicBitVec::new(page_size().align_up_to_blocks(len)),
        });
        self.state.lock().child_vmos.insert(child_key, child_vmo);
    }

    // Removes the child VMO registered under `child_key`.
    fn unregister_child_vmo(&self, child_key: u64) {
        self.state.lock().child_vmos.remove(&child_key);
    }

    #[cfg(test)]
    fn get_child_vmo(&self, child_key: u64) -> Option<Arc<ChildVmo>> {
        self.state.lock().child_vmos.get(&child_key).cloned()
    }

    // Looks up the child VMO registered under `child_key`, returning `Ok(None)` if `child_key` was
    // previously allocated and has since been closed, or `Err` if `child_key` is invalid (never
    // allocated or belongs to an active parent blob).
    fn lookup_child_vmo(&self, child_key: u64) -> Result<Option<Arc<ChildVmo>>, Error> {
        let state = self.state.lock();
        if let Some(child_vmo) = state.child_vmos.get(&child_key) {
            return Ok(Some(child_vmo.clone()));
        }
        if state.is_expired_key(child_key) {
            return Ok(None);
        }
        bail!("Unknown child VMO {child_key}");
    }

    // Looks up `child_key` and its backing parent blob under a single `self.state` lock,
    // returning `Ok(None)` if `child_key` was previously allocated and has since been closed, or
    // `Err` if `child_key` is invalid.
    fn lookup_child_and_parent_for_delivery(
        &self,
        child_key: u64,
    ) -> Result<Option<(Arc<ChildVmo>, Option<DeliveryBlob>)>, Error> {
        let state = self.state.lock();
        let Some(child_vmo) = state.child_vmos.get(&child_key).cloned() else {
            if state.is_expired_key(child_key) {
                return Ok(None);
            }
            bail!("Unknown child VMO {child_key}");
        };
        let parent_key = child_vmo.parent_key;
        let parent = match state.blob_states_by_key.get(&parent_key) {
            Some(BlobState::Ready { blob, .. }) => Some(DeliveryBlob::Ready(blob.clone())),
            Some(BlobState::Failed(failed)) => {
                Some(DeliveryBlob::Failed(failed.blob.clone(), failed.status))
            }
            Some(BlobState::Opening(_)) | None => None,
        };
        Ok(Some((child_vmo, parent)))
    }

    // Borrows an unbounded temporary transfer VMO from `self.transfer_vmos`, or creates a new one
    // if none is available in the pool.
    fn acquire_transfer_vmo(&self) -> Result<zx::Vmo, zx::Status> {
        if let Some(vmo) = self.transfer_vmos.lock().pop() {
            return Ok(vmo);
        }
        zx::Vmo::create_with_opts(zx::VmoOptions::UNBOUNDED, 0)
    }

    // Returns a temporary transfer VMO to `self.transfer_vmos` if the pool is not full.
    fn release_transfer_vmo(&self, vmo: zx::Vmo) {
        let mut pool = self.transfer_vmos.lock();
        if pool.len() < MAX_POOLED_TRANSFER_VMOS {
            pool.push(vmo);
        }
    }

    // Updates `self.page_fault_counter` for the pages in `range`, using `pages_supplied` to count
    // how many of the supplied pages were already supplied at least once before (refaults).
    fn record_page_fault_metrics(&self, pages_supplied: &AtomicBitVec, range: Range<u64>) {
        let page_size = page_size();
        let start_page = range.start / page_size;
        let end_page = range.end / page_size;
        let num_pages = end_page.saturating_sub(start_page);
        if num_pages > 0 {
            let refaulted_pages = pages_supplied.test_and_set_range(start_page, end_page);
            self.page_fault_counter.increment_faults(num_pages, Ordering::Relaxed);
            if refaulted_pages > 0 {
                self.page_fault_counter.increment_refaults(refaulted_pages, Ordering::Relaxed);
            }
        }
    }

    // Writes `valid_bytes` into a pooled unbounded transfer VMO and supplies `child_range` to
    // `child_vmo`. `zx_pager_supply_pages` supplies zeroes for any uncommitted trailing bytes and
    // decommits the supplied range in `transfer_vmo` upon success.
    fn supply_slice_via_transfer_vmo(
        &self,
        child_vmo: &zx::Vmo,
        child_range: Range<u64>,
        valid_bytes: &[u8],
    ) -> Result<(), zx::Status> {
        let bounded_len = (child_range.end - child_range.start) as usize;
        let copy_len = std::cmp::min(valid_bytes.len(), bounded_len);
        let transfer_vmo = self.acquire_transfer_vmo()?;
        if copy_len > 0 {
            transfer_vmo.write(&valid_bytes[..copy_len], 0)?;
        }
        self.pager.supply_pages(child_vmo, child_range, &transfer_vmo, 0)?;
        self.release_transfer_vmo(transfer_vmo);
        Ok(())
    }

    // Verifies `slice` at `blob_offset` against `verifier` for a blob of logical size `blob_len`,
    // confirming any page-padding bytes beyond `BLOCK_SIZE` alignment are zero.
    fn verify_blob_chunk(
        blob_key: u64,
        blob_len: u64,
        verifier: &ReadSizedMerkleVerifier,
        blob_offset: u64,
        slice: PtrByteSlice<'_>,
        is_child: bool,
    ) -> Result<(), Error> {
        // For the final chunk of an unaligned blob, the buffer passed to `verify_aligned` is
        // page-aligned and zero-padded, and `verify_aligned` requires the slice not to extend into
        // blocks beyond `unaligned_len.next_multiple_of(BLOCK_SIZE)`. When the system page size
        // exceeds `BLOCK_SIZE` (e.g. 16 KiB or 64 KiB pages) or the parent chunk exceeds the blob
        // tail, verify the Merkle-covered prefix and confirm any remaining bytes in `slice` are
        // zero before supplying pages.
        let remaining_in_blob = blob_len.saturating_sub(blob_offset);
        let unaligned_len = std::cmp::min(slice.len() as u64, remaining_in_blob) as usize;
        if unaligned_len == 0 {
            bail!("Empty or out-of-bounds payload for blob {blob_key}");
        }
        let verify_len = std::cmp::min(slice.len(), unaligned_len.next_multiple_of(BLOCK_SIZE));
        let verify_res = if is_child {
            storage_trace::duration!("storage", "child-blob-verify", "len" => unaligned_len);
            verifier.verify_aligned(
                blob_offset as usize,
                slice.subslice(0..verify_len),
                unaligned_len,
            )
        } else {
            storage_trace::duration!("storage", "blob-verify", "len" => unaligned_len);
            verifier.verify_aligned(
                blob_offset as usize,
                slice.subslice(0..verify_len),
                unaligned_len,
            )
        };
        verify_res.with_context(|| format!("Failed to verify payload for blob {blob_key}"))?;
        if verify_len < slice.len() && !is_zeroed(slice.subslice(verify_len..slice.len())) {
            return Err(Error::from(zx::Status::IO_DATA_INTEGRITY)
                .context(format!("Non-zero trailing bytes in payload for blob {blob_key}")));
        }
        Ok(())
    }

    // Reads `data.tail_length` bytes from `data.parent_byte_offset` in the verified parent blob VMO
    // (`child_vmo.parent_key`) and supplies a zero-padded page to `data.child_key` at
    // `data.child_target_offset`.
    //
    // DANGER: This function is reentrant! Reading from `cached_blob.vmo` can trigger a kernel page
    // fault on the parent blob if the page has been evicted or not yet supplied. That fault is
    // routed to the block driver and fulfilled by a `DeliveryCommand::Data` message on the same
    // delivery queue. Before calling this function, the caller must pop the `ChildInlineTail`
    // message from the FIFO and ensure another delivery worker thread is available (and woken via
    // `receiver.will_maybe_reenter()`) to service incoming `DeliveryCommand::Data` messages.
    fn process_one_inline_tail(&self, data: delivery::ChildInlineTail) -> Result<(), Error> {
        storage_trace::duration!(
            "storage",
            "deliver_child_inline_tail",
            "key" => data.child_key,
            "offset" => data.child_target_offset,
            "len" => data.tail_length
        );
        if data.trace_flow_id != 0 {
            storage_trace::flow_end!("storage", "page_fault", data.trace_flow_id.into());
        }
        let Some(child_vmo) = self.lookup_child_vmo(data.child_key)? else {
            return Ok(());
        };
        let parent_key = child_vmo.parent_key;
        let page_size = page_size();
        if !page_size.is_aligned(data.child_target_offset) {
            bail!(
                "ChildInlineTail child_target_offset must be page aligned: {}",
                data.child_target_offset
            );
        }
        if data.tail_length == 0 || (data.tail_length as u64) > page_size.get() {
            bail!("ChildInlineTail invalid tail_length: {}", data.tail_length);
        }
        let child_page_aligned_size = page_size.align_up(child_vmo.len).unwrap();
        if data.child_target_offset >= child_page_aligned_size {
            return Ok(());
        }
        let child_range = data.child_target_offset..data.child_target_offset + page_size.get();

        let res: Result<(), Error> = (|| {
            let valid_in_child = child_vmo.len.saturating_sub(data.child_target_offset);
            let copy_len = std::cmp::min(data.tail_length as u64, valid_in_child) as usize;
            let mut page = [0u8; 4096];
            if copy_len > 0 {
                // Retain `parent_key` in-process across the reentrant `read()` below so closing
                // the `FileSession` and running `clear_cache()` cannot evict `parent_key` before
                // `read()` faults (which would cause `deliver_pages` to treat `parent_key` as
                // expired and drop its `Data` delivery, deadlocking this worker thread).
                let retained_parent = self.retain_by_key(parent_key).with_context(|| {
                    format!(
                        "Unknown or expired parent key {parent_key} in deliver_child_inline_tail"
                    )
                })?;
                if data.parent_byte_offset.checked_add(copy_len as u64).unwrap_or(u64::MAX)
                    > retained_parent.len
                {
                    return Err(Error::from(zx::Status::IO_DATA_INTEGRITY)
                        .context("ChildInlineTail parent_byte_offset out of parent blob bounds"));
                }

                // DANGER: Reading from the pager-backed parent VMO is reentrant: if the parent page
                // is not resident, this blocks the current delivery worker thread on a page fault
                // that must be resolved by another delivery worker thread processing
                // `DeliveryCommand::Data` on the same delivery queue. Do not hold any locks needed
                // by `deliver_pages` across this read.
                retained_parent
                    .vmo
                    .read(&mut page[..copy_len], data.parent_byte_offset)
                    .context("Failed to read inline tail from parent VMO")?;
            }
            self.supply_slice_via_transfer_vmo(
                &child_vmo.vmo,
                child_range.clone(),
                &page[..copy_len],
            )
            .context("Failed to supply inline tail page")?;
            self.record_page_fault_metrics(&child_vmo.pages_supplied, child_range.clone());
            Ok(())
        })();

        if let Err(err) = res {
            self.report_pager_failure(&child_vmo.vmo, child_range, status_from_error(&err));
            return Err(err);
        }
        Ok(())
    }

    #[cfg(test)]
    fn is_merkle_initialized(&self, key: u64) -> bool {
        let state = self.state.lock();
        match state.blob_states_by_key.get(&key) {
            Some(BlobState::Opening(opening)) => {
                matches!(opening.registration, OpeningRegistration::Ready { .. })
            }
            Some(BlobState::Ready { blob, .. }) => blob.merkle_verifier.get().is_some(),
            Some(BlobState::Failed(_)) | None => false,
        }
    }

    pub(crate) fn start_recording(&self) -> Result<(), zx::Status> {
        let mut state = self.state.lock();
        if state.recording.is_some() {
            return Err(zx::Status::BAD_STATE);
        }
        let hash_by_key =
            state.keys_by_hash.iter().map(|(&hash, &key)| (key, Hash::from(hash))).collect();
        state.recording = Some(ActiveRecording { opened_hashes: HashSet::new(), hash_by_key });
        Ok(())
    }

    fn record_open(&self, identifier: &[u8; 32]) {
        let mut state = self.state.lock();
        if let Some(recording) = state.recording.as_mut() {
            recording.opened_hashes.insert(Hash::from(*identifier));
        }
    }

    pub(crate) fn take_recording(&self) -> Option<ActiveRecording> {
        self.state.lock().recording.take()
    }

    pub(crate) fn abort_recording(&self) {
        self.state.lock().recording = None;
    }

    /// Looks up the blob in the cache and returns its current [`CacheLookup`] state:
    ///
    /// - [`CacheLookup::Ready`]: The blob is already cached. Returns a new read-only child VMO.
    /// - [`CacheLookup::Pending`]: Another task is actively opening this blob. Returns an
    ///   `EventListener` so the caller can await completion without duplicate work.
    /// - [`CacheLookup::Missing`]: The blob is absent. Atomically reserves the key and slot
    ///   by inserting `BlobState::Opening`, returning a [`PendingEntry`] for the caller to fulfill.
    fn lookup(self: &Arc<Self>, identifier: &[u8; 32]) -> Result<CacheLookup, Error> {
        let (evicted, pending) = {
            let mut state = self.state.lock();
            let mut evicted = None;
            if let Some(&key) = state.keys_by_hash.get(identifier) {
                match state.blob_states_by_key.get_mut(&key) {
                    Some(BlobState::Ready { blob, retain_state }) => {
                        let child = blob
                            .create_child()
                            .map_err(|s| anyhow!("Failed to create child VMO: {s}"))?;
                        if *retain_state == 0 {
                            // Arm `ZX_VMO_ZERO_CHILDREN` when transitioning out of the unreferenced
                            // state; if the retain count is non-zero or a wait is already active,
                            // no wait needs to be armed until `retain_state` returns to `0`.
                            *retain_state = WATCHING_ZERO_CHILDREN;
                            blob.wait_for_zero_children();
                            state.unreferenced_lru.remove(&key);
                        }
                        return Ok(CacheLookup::Ready(child));
                    }
                    Some(BlobState::Opening(opening)) => {
                        return Ok(CacheLookup::Pending(opening.event.listen()));
                    }
                    Some(BlobState::Failed(failed)) => {
                        if failed.retain_state & !WATCHING_ZERO_CHILDREN == 0
                            && !failed.blob.has_children()
                        {
                            // `ZX_VMO_ZERO_CHILDREN` is delivered asynchronously via the executor
                            // port, so evict an already-unreferenced failed blob immediately rather
                            // than rejecting a reopen with a stale error.
                            evicted = state.remove_blob(key);
                        } else {
                            return Err(Error::from(failed.status)
                                .context(format!("Blob registration failed for key {key}")));
                        }
                    }
                    None => unreachable!("keys_by_hash pointed to non-existent key {key}"),
                }
            }

            let event = Arc::new(event_listener::Event::new());
            let key = state.generate_key();
            state.keys_by_hash.insert(*identifier, key);
            state.blob_states_by_key.insert(
                key,
                BlobState::Opening(Box::new(OpeningState {
                    root_hash: *identifier,
                    event,
                    registration: OpeningRegistration::Pending,
                    evicted: false,
                })),
            );
            (evicted, PendingEntry { cache: self.clone(), key })
        };
        drop(evicted);
        Ok(CacheLookup::Missing(pending))
    }

    pub(crate) async fn open_vmo(
        self: &Arc<Self>,
        identifier: &[u8; 32],
    ) -> Result<zx::Vmo, Error> {
        loop {
            let entry = match self.lookup(identifier)? {
                CacheLookup::Ready(child) => return Ok(child),
                CacheLookup::Pending(listener) => {
                    listener.await;
                    continue; // Re-evaluate cache now that the blocking event triggered
                }
                CacheLookup::Missing(entry) => entry,
            };

            let key = entry.key();

            // Ask Fxfs to register the blob and write its extent mappings into the shared mapping
            // VMO, using the client-allocated key.
            let size = self
                .mapping_session
                .open(key, identifier)
                .await
                .context("FIDL error calling MappingSession.Open")?
                .map_err(|e| {
                    Error::from(zx::Status::err_from_raw(e))
                        .context("MappingSession.Open failed for blob")
                })?;

            let vmo = self.pager.create_vmo(zx::VmoOptions::empty(), &self.port, key, size)?;
            let vmo_name = format!("blob-{}", &Hash::from(*identifier).to_string()[..8]);
            if let Ok(name) = zx::Name::new(&vmo_name) {
                let _ = vmo.set_name(&name);
            }

            // Create the initial child. We vend children of this VMO to clients so we can track
            // when all children are dropped to evict the blob from cache.
            let first_child = vmo
                .create_child(zx::VmoChildOptions::REFERENCE | zx::VmoChildOptions::NO_WRITE, 0, 0)
                .map_err(|s| anyhow!("Failed to create child VMO: {}", s))?;

            entry.commit(vmo, size)?;

            return Ok(first_child);
        }
    }

    // Updates `retain_state` for `blob` under `self.state`. If `retain_state` reaches `0` (both
    // zero retain count and no active `ZX_VMO_ZERO_CHILDREN` wait), re-arms `ZX_VMO_ZERO_CHILDREN`
    // if external child VMOs still exist, immediately evicts `Failed` or explicitly evicted blobs,
    // or moves healthy blobs into `unreferenced_lru` and evicts excess entries.
    fn update_retain_state(&self, blob: &Arc<CachedBlob>, update: impl FnOnce(&mut u32)) {
        let evicted = {
            let mut state = self.state.lock();
            let is_failed = match state.blob_states_by_key.get_mut(&blob.vmo_key) {
                Some(blob_state) => {
                    let is_failed = matches!(blob_state, BlobState::Failed(_));
                    let Some((cached, retain_state)) = blob_state.blob_and_retain_state_mut()
                    else {
                        return;
                    };
                    if !Arc::ptr_eq(cached, blob) {
                        return;
                    }
                    update(retain_state);
                    if *retain_state != 0 {
                        return;
                    }
                    if blob.has_children() {
                        *retain_state = WATCHING_ZERO_CHILDREN;
                        blob.wait_for_zero_children();
                        return;
                    }
                    is_failed
                }
                None => return,
            };
            if is_failed || blob.evicted.load(Ordering::Acquire) {
                state.remove_blob(blob.vmo_key).into_iter().collect()
            } else {
                state.unreferenced_lru.insert(blob.vmo_key, ());
                state.evict_excess_unreferenced(self.cache_capacity)
            }
        };
        drop(evicted);
    }

    fn release(&self, blob: &Arc<CachedBlob>) {
        self.update_retain_state(blob, |retain_state| {
            debug_assert!(*retain_state & !WATCHING_ZERO_CHILDREN > 0);
            *retain_state -= 1;
        });
    }

    fn on_zero_children(&self, blob: &Arc<CachedBlob>) {
        self.update_retain_state(blob, |retain_state| {
            *retain_state &= !WATCHING_ZERO_CHILDREN;
        });
    }

    fn create_merkle_verifier(
        root_hash: &[u8; 32],
        vmo_key: u64,
        hashes: Box<[Hash]>,
        read_alignment: usize,
    ) -> Result<ReadSizedMerkleVerifier, Error> {
        // For blobs <= 8192 bytes (a single block), the Merkle tree consists of only a single leaf,
        // which is identical to the root hash itself. Fxfs omits storing leaf hashes on disk for
        // single-block blobs to save space, resulting in empty leaf metadata read by the block
        // server. In that case, synthesise the single leaf from the blob's Merkle root hash.
        let hashes = if hashes.is_empty() { Box::new([Hash::from(*root_hash)]) } else { hashes };

        // `ReadSizedMerkleVerifier` stores one hash per `read_size` chunk, so prefer 32 KiB over
        // the 8 KiB Merkle leaf size (`BLOCK_SIZE`) when `read_alignment` permits it.
        const VERIFIER_READ_SIZE: usize = 32 * 1024;
        if read_alignment == 0 {
            bail!("RegisterBlob read_alignment must be non-zero for key {vmo_key}");
        }
        let verifier_read_size = if read_alignment.is_multiple_of(VERIFIER_READ_SIZE) {
            VERIFIER_READ_SIZE
        } else {
            BLOCK_SIZE
        };

        match MerkleVerifier::new(Hash::from(*root_hash), hashes) {
            Ok(verifier) => ReadSizedMerkleVerifier::new(verifier, verifier_read_size)
                .map_err(|e| anyhow!("Failed to create ReadSizedMerkleVerifier: {e:?}")),
            Err(e) => Err(Error::from(e)
                .context(format!("Failed to verify merkle leaves for key {vmo_key}: {e:?}"))),
        }
    }

    fn report_pager_failure(&self, vmo: &zx::Vmo, range: Range<u64>, status: zx::Status) {
        if range.is_empty() {
            return;
        }
        let pager_status = mapping::pager_fail_status(status);

        // `ZX_PAGER_OP_FAIL` resolves pending page requests overlapping the specified range with
        // the failure status. Pages that were already supplied remain accessible.
        if let Err(error) = self.pager.op_range(zx::PagerOp::Fail(pager_status), vmo, range) {
            log::error!(error:?; "Failed to report pager failure to kernel");
        }
    }

    fn report_vmo_failure(&self, vmo: &zx::Vmo, len: u64, status: zx::Status) {
        let page_aligned_size = page_size().align_up(len).unwrap();
        self.report_pager_failure(vmo, 0..page_aligned_size, status);
    }

    fn finish_failed_parent(&self, failed: FailedBlob, status: zx::Status) {
        match failed {
            FailedBlob::Evicted(cached) => drop(cached),
            FailedBlob::Retained { blob, child_vmos } => {
                self.report_vmo_failure(&blob.vmo, blob.len, status);
                for child in child_vmos {
                    self.report_vmo_failure(&child.vmo, child.len, status);
                }
            }
        }
    }
}

enum FailedBlob {
    // Unreferenced blob evicted immediately; dropped outside `Cache::state`.
    Evicted(Arc<CachedBlob>),
    // Referenced blob transitioned to `BlobState::Failed`; waiting readers on the parent and any
    // dependent child VMOs must be unblocked.
    Retained { blob: Arc<CachedBlob>, child_vmos: Vec<Arc<ChildVmo>> },
}

fn is_zeroed(slice: PtrByteSlice<'_>) -> bool {
    let align = std::mem::align_of::<u128>();
    let size = std::mem::size_of::<u128>();
    if (slice.as_ptr() as usize).is_multiple_of(align) && slice.len().is_multiple_of(size) {
        slice.iter_as::<u128>().all(|word| word == 0)
    } else {
        slice.chunks(std::mem::size_of::<u64>()).all(|word| {
            word.read::<u64>().is_some_and(|v| v == 0)
                || (word.len() < std::mem::size_of::<u64>()
                    && word.chunks(1).all(|b| b.read::<u8>() == Some(0)))
        })
    }
}

/// Bundles the context for a child VMO page delivery and reports a pager failure on `Drop`
/// unless [`ChildPagesDelivery::deliver`] succeeds in supplying the pages.
struct ChildPagesDelivery<'a> {
    cache: &'a Cache,
    child_vmo: Arc<ChildVmo>,
    child_page_aligned_size: u64,
    data: delivery::ChildData<'a>,
    status: Option<zx::Status>,
}

impl<'a> ChildPagesDelivery<'a> {
    fn child_range(&self) -> Range<u64> {
        let bounded_len = std::cmp::min(
            self.data.child_length as u64,
            self.child_page_aligned_size.saturating_sub(self.data.child_target_offset),
        );
        self.data.child_target_offset..self.data.child_target_offset + bounded_len
    }

    // Validates target alignment and bounds `data` to the child VMO's page-aligned size. Returns
    // `Ok(None)` if `child_target_offset` is already at or beyond the end of the child VMO.
    fn new(cache: &'a Cache, data: delivery::ChildData<'a>) -> Result<Option<Self>, Error> {
        let Some(child_vmo) = cache.lookup_child_vmo(data.child_key)? else {
            return Ok(None);
        };

        let page_size = page_size();
        if !page_size.is_aligned(data.child_target_offset) {
            bail!(
                "ChildData child_target_offset must be page aligned: {}",
                data.child_target_offset
            );
        }
        if data.child_length == 0 || !page_size.is_aligned(data.child_length as u64) {
            bail!(
                "ChildData child_length must be non-zero and page aligned: {}",
                data.child_length
            );
        }

        let child_page_aligned_size = page_size.align_up(child_vmo.len).unwrap();
        if data.child_target_offset >= child_page_aligned_size {
            return Ok(None);
        }
        Ok(Some(Self {
            cache,
            child_vmo,
            child_page_aligned_size,
            data,
            status: Some(zx::Status::BAD_STATE),
        }))
    }

    // Supplies `self.child_range()` in `self.child_vmo` from `source_vmo` at `source_offset` and
    // clears `self.status` so `Drop` does not report a pager failure.
    fn supply_pages(&mut self, source_vmo: &zx::Vmo, source_offset: u64) -> Result<(), Error> {
        let child_range = self.child_range();
        match self.cache.pager.supply_pages(
            &self.child_vmo.vmo,
            child_range.clone(),
            source_vmo,
            source_offset,
        ) {
            Ok(()) => {
                self.status = None;
                self.cache.record_page_fault_metrics(&self.child_vmo.pages_supplied, child_range);
                Ok(())
            }
            Err(status) => {
                self.status = Some(status);
                bail!("Failed to supply child pages: {status:?}");
            }
        }
    }

    // Verifies the parent chunk(s), zeroes any trailing bytes beyond `self.child_vmo.len`, and
    // supplies the pages to `self.child_vmo`.
    fn deliver(mut self) -> Result<(), Error> {
        if self.data.length() == 0 {
            // A zero-length parent payload indicates a sparse extent in the child file.
            let transfer_vmo = self.cache.acquire_transfer_vmo()?;
            self.supply_pages(&transfer_vmo, 0)?;
            self.cache.release_transfer_vmo(transfer_vmo);
            return Ok(());
        }

        self.data.validate()?;
        if !page_size().is_aligned(self.data.in_chunk_offset as u64) {
            bail!("ChildData in_chunk_offset must be page aligned: {}", self.data.in_chunk_offset);
        }

        let parent_key = self.child_vmo.parent_key;
        let cached_blob = match self.cache.lookup_blob_for_delivery(parent_key)? {
            Some(DeliveryBlob::Ready(blob)) => blob,
            Some(DeliveryBlob::Failed(_, status)) => {
                self.status = Some(status);
                bail!("ChildData received for failed parent blob {parent_key}");
            }
            None => bail!("Unknown or expired parent key {parent_key}"),
        };
        let Some(verifier) = cached_blob.merkle_verifier.get() else {
            self.status = Some(zx::Status::BAD_STATE);
            bail!("ChildData received for uninitialized parent blob {parent_key}");
        };

        while let Some((parent_offset, slice)) = self.data.next_chunk()? {
            if let Err(err) = Cache::verify_blob_chunk(
                parent_key,
                cached_blob.len,
                verifier,
                parent_offset,
                slice,
                true,
            ) {
                self.status = Some(status_from_error(&err));
                return Err(err);
            }
        }

        let child_range = self.child_range();
        let bounded_child_len = child_range.end - child_range.start;
        if self.data.in_chunk_offset.checked_add(bounded_child_len as u32).unwrap_or(u32::MAX)
            > self.data.length()
        {
            bail!("Child slice out of parent chunk bounds");
        }

        // Zero any bytes beyond the child file's logical size (`child_vmo.len`).
        if child_range.end > self.child_vmo.len {
            let valid_in_slice =
                self.child_vmo.len.saturating_sub(self.data.child_target_offset) as u32;
            let bounded_len = bounded_child_len as u32;
            if valid_in_slice < bounded_len {
                let start = self.data.in_chunk_offset + valid_in_slice;
                let end = self.data.in_chunk_offset + bounded_len;
                self.data.zero_payload_range(start..end)?;
            }
        }

        let vmo_offset = self.data.delivery_offset() + self.data.in_chunk_offset as u64;
        self.supply_pages(&self.cache.delivery_vmo, vmo_offset)
    }
}

impl Drop for ChildPagesDelivery<'_> {
    fn drop(&mut self) {
        if let Some(status) = self.status.take() {
            self.cache.report_pager_failure(&self.child_vmo.vmo, self.child_range(), status);
        }
    }
}

impl delivery::DeliveryQueueProvider for Cache {
    fn deliver_pages(&self, mut unverified_pages: UnverifiedPages<'_>) -> Result<(), Error> {
        let key = unverified_pages.key();
        let target_offset = unverified_pages.target_offset();
        // `zx_pager_supply_pages` and `zx_pager_op_range(Fail)` require the range to be within the
        // page-aligned capacity of the VMO; clamp to avoid `ZX_ERR_OUT_OF_RANGE`.
        let bounded_range = |page_aligned_size: u64, pages: &UnverifiedPages<'_>| {
            let bounded_len = std::cmp::min(
                pages.len_in_bytes() as u64,
                page_aligned_size.saturating_sub(target_offset),
            );
            target_offset..target_offset + bounded_len
        };

        let cached_blob = match self.lookup_blob_for_delivery(key)? {
            None => return Ok(()),
            Some(DeliveryBlob::Failed(blob, status)) => {
                // `deliver_pages` runs outside `claim_with`, so scope the failure to this chunk's
                // range rather than the whole VMO (which `FailBlob` / corrupt `RegisterBlob`
                // already failed synchronously inside `claim_with`) to avoid failing unrelated
                // offsets if a concurrent recovery `RegisterBlob` transitions `Failed -> Ready`.
                let page_aligned_size = page_size().align_up(blob.len).unwrap();
                self.report_pager_failure(
                    &blob.vmo,
                    bounded_range(page_aligned_size, &unverified_pages),
                    status,
                );
                bail!("Data received for failed blob {key}");
            }
            Some(DeliveryBlob::Ready(blob)) => blob,
        };

        let page_aligned_size = page_size().align_up(cached_blob.len).unwrap();

        let Some(verifier) = cached_blob.merkle_verifier.get() else {
            // If data arrives before `RegisterBlob`, fail this chunk's clamped range with
            // `BAD_STATE` so waiting readers unblock without failing unrelated offsets if a
            // concurrent `RegisterBlob` initializes the verifier.
            self.report_pager_failure(
                &cached_blob.vmo,
                bounded_range(page_aligned_size, &unverified_pages),
                zx::Status::BAD_STATE,
            );
            bail!("Data received for uninitialized blob {key}");
        };

        loop {
            let (chunk_offset, slice) = match unverified_pages.next_chunk() {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(err) => {
                    self.report_pager_failure(
                        &cached_blob.vmo,
                        bounded_range(page_aligned_size, &unverified_pages),
                        zx::Status::BAD_STATE,
                    );
                    return Err(err);
                }
            };
            let bounded_bytes =
                std::cmp::min(slice.len() as u64, page_aligned_size.saturating_sub(chunk_offset))
                    as usize;
            if let Err(err) = Self::verify_blob_chunk(
                key,
                cached_blob.len,
                verifier,
                chunk_offset,
                slice.subslice(0..bounded_bytes),
                false,
            ) {
                self.report_pager_failure(
                    &cached_blob.vmo,
                    bounded_range(page_aligned_size, &unverified_pages),
                    status_from_error(&err),
                );
                return Err(err);
            }
        }

        let chunk_range = bounded_range(page_aligned_size, &unverified_pages);
        if let Err(e) = self.pager.supply_pages(
            &cached_blob.vmo,
            chunk_range.clone(),
            &self.delivery_vmo,
            unverified_pages.delivery_offset(),
        ) {
            self.report_pager_failure(&cached_blob.vmo, chunk_range, e);
            bail!("Failed to supply pages: {e:?}");
        }
        self.record_page_fault_metrics(&cached_blob.pages_supplied, chunk_range);

        Ok(())
    }

    fn register_blob(
        &self,
        key: u64,
        leaf_data: PtrByteSlice<'_>,
        read_alignment: usize,
    ) -> Result<(), Error> {
        if leaf_data.len() % HASH_SIZE != 0 {
            bail!("RegisterBlob invalid leaf length must be a multiple of HASH_SIZE");
        }

        let hashes: Vec<Hash> = (0..(leaf_data.len() / HASH_SIZE))
            .map(|i| {
                let chunk = leaf_data.subslice(i * HASH_SIZE..(i + 1) * HASH_SIZE);
                let mut hash_bytes = [0u8; HASH_SIZE];
                chunk.copy_to_slice(&mut hash_bytes);
                Hash::from(hash_bytes)
            })
            .collect();

        let raw_leaf_count = hashes.len();
        let (result, failed) = {
            let mut state = self.state.lock();
            match state.blob_states_by_key.get_mut(&key) {
                Some(BlobState::Opening(opening)) => {
                    if matches!(opening.registration, OpeningRegistration::Ready { .. }) {
                        log::warn!(key;
                            "RegisterBlob received for blob but it is already initialized"
                        );
                        (Ok(()), None)
                    } else {
                        match Self::create_merkle_verifier(
                            &opening.root_hash,
                            key,
                            hashes.into_boxed_slice(),
                            read_alignment,
                        ) {
                            Ok(verifier) => {
                                opening.registration = OpeningRegistration::Ready {
                                    verifier,
                                    leaf_count: raw_leaf_count,
                                };
                                (Ok(()), None)
                            }
                            Err(err) => {
                                if status_from_error(&err) == zx::Status::IO_DATA_INTEGRITY {
                                    opening.registration =
                                        OpeningRegistration::Failed(zx::Status::IO_DATA_INTEGRITY);
                                }
                                (Err(err), None)
                            }
                        }
                    }
                }
                Some(BlobState::Ready { blob, .. }) if blob.merkle_verifier.get().is_some() => {
                    log::warn!(key;
                        "RegisterBlob received for blob but it is already initialized"
                    );
                    (Ok(()), None)
                }
                Some(BlobState::Ready { .. } | BlobState::Failed(_)) => {
                    let (cached, is_failed) = match state.blob_states_by_key.get(&key) {
                        Some(BlobState::Ready { blob, .. }) => (blob.clone(), false),
                        Some(BlobState::Failed(failed)) => (failed.blob.clone(), true),
                        _ => unreachable!(),
                    };
                    let expected = expected_merkle_leaf_count(cached.len);
                    if raw_leaf_count as u64 != expected {
                        let failed = state.fail_cached_blob(key, zx::Status::IO_DATA_INTEGRITY);
                        (
                            Err(Error::from(zx::Status::IO_DATA_INTEGRITY).context(format!(
                                "RegisterBlob leaf count {raw_leaf_count} disagrees with blob \
                                 size {} (expected {expected}) for key {key}",
                                cached.len
                            ))),
                            failed,
                        )
                    } else {
                        match Self::create_merkle_verifier(
                            &cached.root_hash,
                            key,
                            hashes.into_boxed_slice(),
                            read_alignment,
                        ) {
                            Ok(verifier) => {
                                let _ = cached.merkle_verifier.set(verifier);
                                if is_failed {
                                    if let Some(BlobState::Failed(failed)) =
                                        state.blob_states_by_key.remove(&key)
                                    {
                                        state.blob_states_by_key.insert(
                                            key,
                                            BlobState::Ready {
                                                blob: failed.blob,
                                                retain_state: failed.retain_state,
                                            },
                                        );
                                    }
                                }
                                (Ok(()), None)
                            }
                            Err(err) => {
                                let failed =
                                    if status_from_error(&err) == zx::Status::IO_DATA_INTEGRITY {
                                        state.fail_cached_blob(key, zx::Status::IO_DATA_INTEGRITY)
                                    } else {
                                        None
                                    };
                                (Err(err), failed)
                            }
                        }
                    }
                }
                None => {
                    if state.is_expired_key(key) {
                        (Ok(()), None)
                    } else {
                        (Err(anyhow!("RegisterBlob received for unknown key {key}")), None)
                    }
                }
            }
        };
        if let Some(failed) = failed {
            self.finish_failed_parent(failed, zx::Status::IO_DATA_INTEGRITY);
        }
        result
    }

    fn fail_blob(&self, key: u64, status: zx::Status) -> Result<(), Error> {
        enum FailTarget {
            Parent(FailedBlob),
            Child(Arc<ChildVmo>),
        }

        let target = {
            let mut state = self.state.lock();
            match state.blob_states_by_key.get_mut(&key) {
                Some(BlobState::Opening(opening)) => {
                    opening.registration = OpeningRegistration::Failed(status);
                    None
                }
                Some(BlobState::Ready { .. } | BlobState::Failed(_)) => {
                    state.fail_cached_blob(key, status).map(FailTarget::Parent)
                }
                None => {
                    if let Some(child_vmo) = state.child_vmos.get(&key).cloned() {
                        Some(FailTarget::Child(child_vmo))
                    } else if state.is_expired_key(key) {
                        None
                    } else {
                        bail!("FailBlob received for unknown key {key}");
                    }
                }
            }
        };

        match target {
            Some(FailTarget::Parent(failed)) => self.finish_failed_parent(failed, status),
            Some(FailTarget::Child(child_vmo)) => {
                self.report_vmo_failure(&child_vmo.vmo, child_vmo.len, status);
            }
            None => {}
        }
        Ok(())
    }

    fn fail_range(
        &self,
        key: u64,
        target_offset: u64,
        length: u32,
        status: zx::Status,
    ) -> Result<(), Error> {
        let ps = page_size();
        if !ps.is_aligned(target_offset) || !ps.is_aligned(length as u64) {
            bail!("FailRange offset {target_offset} and length {length} must be page-aligned");
        }

        enum FailRangeTarget {
            Parent(Arc<CachedBlob>, zx::Status),
            Child(Arc<ChildVmo>),
        }

        let target = {
            let state = self.state.lock();
            match state.blob_states_by_key.get(&key) {
                Some(BlobState::Ready { blob, .. }) => {
                    Some(FailRangeTarget::Parent(blob.clone(), status))
                }
                Some(BlobState::Failed(failed)) => {
                    Some(FailRangeTarget::Parent(failed.blob.clone(), failed.status))
                }
                Some(BlobState::Opening(_)) => bail!("FailRange received for opening blob {key}"),
                None => {
                    if let Some(child_vmo) = state.child_vmos.get(&key).cloned() {
                        Some(FailRangeTarget::Child(child_vmo))
                    } else if state.is_expired_key(key) {
                        None
                    } else {
                        bail!("FailRange received for unknown key {key}");
                    }
                }
            }
        };

        if let Some(target) = target {
            let (vmo, len, fail_status) = match &target {
                FailRangeTarget::Parent(blob, s) => (&blob.vmo, blob.len, *s),
                FailRangeTarget::Child(child) => (&child.vmo, child.len, status),
            };
            let page_aligned_size = ps.align_up(len).unwrap();
            let bounded_len =
                std::cmp::min(length as u64, page_aligned_size.saturating_sub(target_offset));
            self.report_pager_failure(vmo, target_offset..target_offset + bounded_len, fail_status);
        }
        Ok(())
    }

    // Verifies the incoming parent chunk and supplies the requested slice to the child VMO.
    fn deliver_child_pages(&self, data: delivery::ChildData<'_>) -> Result<(), Error> {
        if let Some(delivery) = ChildPagesDelivery::new(self, data)? {
            delivery.deliver()?;
        }
        Ok(())
    }

    fn deliver_child_compressed_pages(
        &self,
        data: delivery::ChildCompressedData<'_>,
        worker: &mut delivery::CompressedWorkerState,
    ) -> Result<(), Error> {
        compressed_child::deliver_child_compressed_pages(self, data, worker)
    }

    // Supplies an inline-tail page to the child VMO from the parent blob VMO, limiting inline-tail
    // processing to at most one delivery worker thread at a time so the remaining workers stay free
    // to service incoming parent `Data` commands if reading the parent VMO faults.
    fn deliver_child_inline_tail(
        &self,
        data: delivery::ChildInlineTail,
        receiver: &vmo_fifo::Receiver<mapping::RawDeliveryCommand>,
    ) -> Result<(), Error> {
        {
            let mut queue = self.inline_tail_queue.lock();
            if queue.busy {
                queue.pending.push_back(data);
                return Ok(());
            }
            queue.busy = true;
        }

        let mut current = data;
        loop {
            // `process_one_inline_tail` is reentrant and may block on a parent VMO page fault that
            // requires another delivery worker thread to process `DeliveryCommand::Data` from
            // `receiver`.
            receiver.will_maybe_reenter();

            if let Err(error) = self.process_one_inline_tail(current) {
                log::warn!(error:?; "Failed to process ChildInlineTail");
            }
            let mut queue = self.inline_tail_queue.lock();
            if let Some(next) = queue.pending.pop_front() {
                current = next;
            } else {
                queue.busy = false;
                break;
            }
        }
        Ok(())
    }
}

// Driver-side child `MapperSession` shared across all `FileSession`s on a `BlobPagerAndVerifier`
// so all child VMOs coalesce onto a single `"child-pager"` thread and mapping VMO FIFO.
struct SharedChildSession {
    child_port: zx::Port,

    // Parent `MapperSession` proxy used to register/unregister read-only parent VMO handles for
    // compressed child zmap lookups.
    parent_session: fblock::MapperSessionProxy,

    // Retained to keep the driver's child session threads alive and detect peer closure.
    driver_session: fblock::MapperSessionProxy,

    // Guarded by an async mutex because reserving and committing FIFO space may await slot
    // retirement when the ring is full.
    sender: AsyncMutex<vmo_fifo::AsyncSender<mapping::RawMappingCommand>>,

    // Serializes the slow-path `RegisterVmo` RPC on `parent_session` when concurrent
    // `FileSession`s race on the first compressed child for a parent `CachedBlob`, ensuring no
    // session pushes `MappingPayload::ChildCompressed` before `RegisterVmo` completes.
    register_vmo_lock: AsyncMutex<()>,
}

impl SharedChildSession {
    // Lazily registers a read-only handle to `parent.vmo` on `parent_session` at most once for
    // `parent`'s lifetime in `Cache`.
    async fn ensure_parent_vmo_registered(
        &self,
        cache: &Cache,
        parent: &CachedBlob,
    ) -> Result<(), zx::Status> {
        if cache.mapper_session_closed.load(Ordering::Acquire) {
            return Err(zx::Status::PEER_CLOSED);
        }
        if parent.vmo_registered.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.register_vmo_lock.lock().await;
        if cache.mapper_session_closed.load(Ordering::Acquire) {
            return Err(zx::Status::PEER_CLOSED);
        }
        if parent.vmo_registered.load(Ordering::Acquire) {
            return Ok(());
        }
        // Duplicate a read-only handle (`READ | BASIC`) rather than creating a `REFERENCE` child
        // VMO to avoid allocating an extra kernel VMO object or blocking `ZX_VMO_ZERO_CHILDREN`.
        // The handle stays registered for `parent`'s cache lifetime and is detached and dropped
        // when `parent` is evicted (`CachedBlob::drop` calls `detach_vmo` + `CloseVmo`) or if
        // `mapper_session` closes (driver unbind).
        let read_only_parent_vmo =
            parent.vmo.duplicate_handle(zx::Rights::READ | zx::Rights::BASIC)?;
        self.parent_session
            .register_vmo(parent.vmo_key, read_only_parent_vmo)
            .await
            .map_err(|_| zx::Status::PEER_CLOSED)?
            .map_err(zx::Status::err_from_raw)?;
        // Pair `SeqCst` store/load with `Cache::detach_registered_vmos` so a `mapper_session`
        // close racing with this RPC reply never leaves an attached parent VMO behind.
        parent.vmo_registered.store(true, Ordering::SeqCst);
        if cache.mapper_session_closed.load(Ordering::SeqCst) {
            let _ = cache.pager.detach_vmo(&parent.vmo);
            return Err(zx::Status::PEER_CLOSED);
        }
        Ok(())
    }

    // Encodes `encoded_extents` into the shared child mapping VMO and pushes a `Child`
    // payload command associating `key` (with logical byte size `stored_size`) with `parent_key`.
    async fn send_child_mappings(
        &self,
        key: u64,
        parent_key: u64,
        stored_size: u64,
        encoded_extents: &mapping::Extents,
    ) -> Result<(), zx::Status> {
        let payload = mapping::MappingPayload::Child {
            parent_key,
            stored_size,
            data_extents: encoded_extents.as_ref(),
        };
        let mut sender = self.sender.lock().await;
        payload.send_async(&mut sender, key).await.map_err(|_| zx::Status::INTERNAL)?;
        Ok(())
    }

    // Serializes `spec` into the shared child mapping VMO and pushes a `ChildCompressed` payload
    // command associating `key` with `parent_key`.
    async fn send_child_compressed_mappings(
        &self,
        key: u64,
        parent_key: u64,
        spec: &erofs_zmap::ErofsZmapSpec,
    ) -> Result<(), zx::Status> {
        let payload = mapping::MappingPayload::child_compressed(parent_key, spec);
        let mut sender = self.sender.lock().await;
        payload.send_async(&mut sender, key).await.map_err(|_| zx::Status::INTERNAL)?;
        Ok(())
    }

    // Notifies the block driver that the child VMO `key` has been closed so its extent mappings
    // can be discarded.
    async fn send_close_blob(&self, key: u64) {
        let _ = self.sender.lock().await.push(mapping::RawMappingCommand::close(key)).await;
    }
}

// Validates untrusted `FileExtent` descriptors from `FileSession.CreateVmo` against `size` and the
// parent blob's byte length `parent_len`, converting them into `mapping::Extents` relative to
// offset 0 of the parent blob.
//
// `size` may be unaligned while `extents` have `BLOCK_SIZE`-aligned logical lengths, so the
// extents' total logical length only needs to be at least `size` (and may be 0 when `size == 0`).
// Allocates a child pager VMO and key, pushes its mapping command via `send_mappings`, and
// registers it in `cache` and `child_keys` before returning the read-only client handle.
async fn create_and_register_child_vmo<F, Fut>(
    cache: &Cache,
    pager: &zx::Pager,
    shared_child: &SharedChildSession,
    parent_key: u64,
    size: u64,
    read_only_rights: zx::Rights,
    child_keys: &mut HashSet<u64>,
    send_mappings: F,
) -> Result<(u64, zx::Vmo), zx::Status>
where
    F: FnOnce(u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), zx::Status>>,
{
    let key = cache.state.lock().generate_key();
    let vmo = pager.create_vmo(zx::VmoOptions::empty(), &shared_child.child_port, key, size)?;
    let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let vmo = vmo.replace_handle(read_only_rights)?;

    // `vmo` has not been sent to the client yet, so no page faults can arrive for `key` before
    // `register_child_vmo` runs below.
    send_mappings(key).await?;
    cache.register_child_vmo(parent_key, key, dup, size);
    child_keys.insert(key);
    Ok((key, vmo))
}

fn decode_file_extents(
    size: u64,
    parent_len: u64,
    extents: &[fmapping::FileExtent],
) -> Result<mapping::Extents, zx::Status> {
    let parent_block_end =
        parent_len.checked_next_multiple_of(mapping::BLOCK_SIZE).ok_or(zx::Status::INVALID_ARGS)?;
    let mut mapped_extents = Vec::with_capacity(extents.len());
    let mut logical_offset = 0u64;
    for extent in extents {
        let (len, device_extent) = match extent {
            fmapping::FileExtent::SparseLength(len) => (*len, mapping::DeviceExtent::Sparse),
            fmapping::FileExtent::Block(fmapping::BlockExtent { offset, length }) => {
                let (offset, length) = (*offset, *length);
                let valid_len = size.saturating_sub(logical_offset).min(length);
                if offset.checked_add(valid_len).is_none_or(|end| end > parent_len)
                    || offset.checked_add(length).is_none_or(|end| end > parent_block_end)
                {
                    return Err(zx::Status::INVALID_ARGS);
                }
                (length, mapping::DeviceExtent::Block(offset))
            }
            fmapping::FileExtent::InlineTailOffset(inline_offset) => {
                let inline_offset = *inline_offset;
                let valid_len = size.saturating_sub(logical_offset).min(mapping::BLOCK_SIZE);
                if inline_offset.checked_add(valid_len).is_none_or(|end| end > parent_len) {
                    return Err(zx::Status::INVALID_ARGS);
                }
                (mapping::BLOCK_SIZE, mapping::DeviceExtent::InlineTail(inline_offset))
            }
            fmapping::FileExtentUnknown!() => return Err(zx::Status::INVALID_ARGS),
        };
        let end = logical_offset.checked_add(len).ok_or(zx::Status::INVALID_ARGS)?;
        mapped_extents.push(
            mapping::Extent::try_new(logical_offset..end, device_extent)
                .map_err(|_| zx::Status::INVALID_ARGS)?,
        );
        logical_offset = end;
    }
    if logical_offset < size {
        return Err(zx::Status::INVALID_ARGS);
    }
    mapping::Extents::try_new(&mapped_extents, 0).map_err(|_| zx::Status::INVALID_ARGS)
}

/// Coordinates between FxBlob, the block driver, and the kernel to manage pager-backed blobs such
/// that page requests can be handled at the driver instead of the filesystem layer.
///
/// `BlobPagerAndVerifier` uses a dedicated Pager to create pager-backed VMOs for blobs. Kernel page
/// faults on these VMOs are routed directly to the block driver, which reads and decompresses the
/// raw data. The driver then passes this data back to `BlobPagerAndVerifier` for cryptographic
/// verification and page fault resolution.
pub struct BlobPagerAndVerifier {
    // Ties the lifetime of the background delivery thread to the `BlobPagerAndVerifier`.
    _delivery_processor: delivery::DeliveryQueueProcessor,
    mapper_session: fblock::MapperSessionProxy,
    shared_child_session: OnceLock<Arc<SharedChildSession>>,
    cache: Arc<Cache>,
    scope: fasync::Scope,
}

impl BlobPagerAndVerifier {
    /// Returns a reference to the shared delivery queue VMO.
    pub fn delivery_vmo(&self) -> &zx::Vmo {
        self.cache.delivery_vmo()
    }

    /// Returns a reference to the [`PageFaultCounter`] tracking page fault and refault statistics.
    pub fn page_fault_counter(&self) -> &PageFaultCounter {
        &self.cache.page_fault_counter
    }

    /// Evicts a single blob from the cache by Merkle root hash (for example after deletion).
    ///
    /// Removes `identifier` from `keys_by_hash` immediately so subsequent `create_vmo` calls will
    /// not hit the evicted entry. If the blob is currently cached with zero open child VMOs and no
    /// active in-process retainers (e.g. `FileSession`s), it is removed from the cache and its
    /// `MappingSession` key is closed synchronously before returning so the underlying filesystem
    /// can immediately release its open handle and reclaim disk space. If clients still hold child
    /// VMOs, an in-process retainer is active, or the blob is still opening, the entry is marked
    /// evicted so it will be closed as soon as its last reference is dropped rather than entering
    /// the unreferenced LRU cache. If `identifier` is not in `keys_by_hash` (for example it was
    /// never cached or was already evicted by LRU), this returns immediately without waiting for
    /// any previously spawned background close.
    pub async fn evict(&self, identifier: &[u8; 32]) {
        let to_close = {
            let mut state = self.cache.state.lock();
            let Some(key) = state.keys_by_hash.remove(identifier) else {
                return;
            };
            let was_in_lru = state.unreferenced_lru.remove(&key).is_some();
            match state.blob_states_by_key.get_mut(&key) {
                Some(BlobState::Opening(opening)) => {
                    opening.evicted = true;
                    None
                }
                Some(blob_state) => {
                    let Some((cached, retain_state)) = blob_state.blob_and_retain_state_mut()
                    else {
                        unreachable!();
                    };
                    let is_unreferenced = was_in_lru
                        || (*retain_state & !WATCHING_ZERO_CHILDREN == 0 && !cached.has_children());
                    if is_unreferenced {
                        if let Some(cached) = state
                            .blob_states_by_key
                            .remove(&key)
                            .and_then(BlobState::into_cached_blob)
                        {
                            cached.closed.store(true, Ordering::Release);
                            Some((key, cached))
                        } else {
                            None
                        }
                    } else {
                        cached.evicted.store(true, Ordering::Release);
                        None
                    }
                }
                None => None,
            }
        };

        if let Some((key, cached)) = to_close {
            drop(cached);
            match self.cache.mapping_session.close(key).await {
                Ok(Ok(())) => {}
                Ok(Err(raw)) => {
                    let status = zx::Status::err_from_raw(raw);
                    log::warn!(status:?, key; "Failed to close evicted blob mapping");
                }
                Err(error) => {
                    log::warn!(error:?, key; "FIDL error closing evicted blob mapping");
                }
            }
        }
    }

    /// Evicts all unreferenced blobs from the internal LRU cache and closes their
    /// `MappingSession` keys sequentially before returning.
    pub async fn clear_cache(&self) {
        let evicted = {
            let mut state = self.cache.state.lock();
            state.unreferenced_lru.clear();
            let unreferenced_keys: Vec<u64> = state
                .blob_states_by_key
                .iter()
                .filter_map(|(&key, blob_state)| match blob_state {
                    BlobState::Ready { blob: cached, retain_state } => {
                        if *retain_state & !WATCHING_ZERO_CHILDREN == 0 && !cached.has_children() {
                            Some(key)
                        } else {
                            None
                        }
                    }
                    BlobState::Failed(failed) => {
                        if failed.retain_state & !WATCHING_ZERO_CHILDREN == 0
                            && !failed.blob.has_children()
                        {
                            Some(key)
                        } else {
                            None
                        }
                    }
                    BlobState::Opening(_) => None,
                })
                .collect();
            let mut evicted = Vec::with_capacity(unreferenced_keys.len());
            for key in unreferenced_keys {
                if let Some(cached) = state.remove_blob(key) {
                    evicted.push(cached);
                }
            }
            evicted
        };

        // Mark `closed` and drop each `CachedBlob` right before awaiting `close(key)` so that
        // cancelling this future mid-loop still lets `Drop` clean up any remaining blobs.
        for cached in evicted {
            let key = cached.vmo_key;
            cached.closed.store(true, Ordering::Release);
            drop(cached);
            match self.cache.mapping_session.close(key).await {
                Ok(Ok(())) => {}
                Ok(Err(raw)) => {
                    let status = zx::Status::err_from_raw(raw);
                    log::warn!(status:?, key; "Failed to close cleared blob mapping");
                }
                Err(error) => {
                    log::warn!(error:?, key; "FIDL error closing cleared blob mapping");
                }
            }
        }
    }

    /// Creates a new BlobPagerAndVerifier with the default LRU cache capacity.
    ///
    /// Establishes a mapping_provider session with FxBlob to receive a shared VMO that will be used
    /// to communicate opened blob extent mappings as well as any closed blobs. Then, opens a
    /// mapper session with the block driver, forwarding the mapping VMO alongside a Zircon port
    /// (for the driver to receive page faults) and a delivery queue VMO (for the driver to emit
    /// unverified data for verification).
    pub async fn new(
        mapping_provider: &fmapping::MappingProviderProxy,
        mapper: &fblock::MapperProxy,
    ) -> Result<Self, Error> {
        Self::new_with_cache_capacity(mapping_provider, mapper, DEFAULT_CACHE_CAPACITY).await
    }

    /// Creates a new BlobPagerAndVerifier with the specified unreferenced-blob LRU cache capacity.
    pub async fn new_with_cache_capacity(
        mapping_provider: &fmapping::MappingProviderProxy,
        mapper: &fblock::MapperProxy,
        cache_capacity: usize,
    ) -> Result<Self, Error> {
        // Establish a mapping_provider session with Fxfs.
        let (mapping_session, session_server) =
            fidl::endpoints::create_proxy::<fmapping::MappingSessionMarker>();
        let mapping_vmo = mapping_provider
            .open_session(session_server)
            .await
            .context("FIDL error calling MappingProvider.OpenSession")?
            .map_err(|e| anyhow!("MappingProvider open_session failed: {e:?}"))?;

        // Establish a mapper session with the block driver.
        let port = zx::Port::create();
        let delivery_queue = zx::Vmo::create(mapping::DELIVERY_VMO_SIZE)
            .context("Failed to create delivery queue VMO")?;
        let delivery_vmo: zx::Vmo = delivery_queue
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .context("Failed to duplicate delivery queue VMO")?;
        let delivery_queue_dup = delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        let receiver = vmo_fifo::Receiver::<mapping::RawDeliveryCommand>::new(
            delivery_queue,
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .context("Failed to create delivery queue receiver")?;
        let pager = Arc::new(
            zx::Pager::create(zx::PagerOptions::empty()).context("Failed to create pager")?,
        );
        let port_dup = port.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        let (mapper_session, mapper_session_server) =
            fidl::endpoints::create_proxy::<fblock::MapperSessionMarker>();
        mapper
            .open_session(
                mapper_session_server,
                mapping_vmo,
                Some(port_dup),
                Some(delivery_queue_dup),
            )
            .await
            .context("FIDL error calling Mapper.OpenSession")?
            .map_err(|e| anyhow!("Mapper.OpenSession failed: {e:?}"))?;

        let scope = fasync::Scope::new();
        let scope_handle = scope.to_handle();
        let page_fault_counter =
            PageFaultCounter::new().context("Failed to create PageFaultCounter")?;
        let cache = Arc::new(Cache::new(
            mapping_session,
            mapper_session.clone(),
            pager,
            port,
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
            scope_handle,
            cache_capacity,
            page_fault_counter,
        ));
        let _delivery_processor =
            delivery::DeliveryQueueProcessor::spawn(receiver, cache.clone(), delivery_vmo)?;
        let cache_weak = Arc::downgrade(&cache);
        let session_for_watch = mapper_session.clone();
        scope.spawn(async move {
            let _ = session_for_watch.on_closed().await;
            if let Some(cache) = cache_weak.upgrade() {
                cache.detach_registered_vmos();
            }
        });

        Ok(Self {
            _delivery_processor,
            mapper_session,
            shared_child_session: OnceLock::new(),
            cache,
            scope,
        })
    }

    /// Starts recording a profile for `name` and replaying any existing profile of the same name.
    pub async fn start_profile(
        &self,
        name: impl Into<String>,
    ) -> Result<ProfileRecording, zx::Status> {
        ProfileRecording::start(self.cache.clone(), &self.mapper_session, name.into()).await
    }

    /// Starts recording and replaying the named profile, stopping and committing the profile in the
    /// background after `duration` elapses.
    pub async fn record_and_replay_profile(
        &self,
        name: impl Into<String>,
        duration: zx::MonotonicDuration,
    ) {
        let name = name.into();
        let recording = match self.start_profile(name.clone()).await {
            Ok(recording) => recording,
            Err(status) => {
                log::warn!(status:?, name = name.as_str(); "Failed to start profile recording");
                return;
            }
        };
        self.scope.spawn(async move {
            fasync::Timer::new(duration).await;
            if let Err(status) = recording.stop().await {
                log::warn!(status:?, name = name.as_str(); "Failed to stop profile recording");
            }
        });
    }

    /// Create pager owned VMO for the blob identified by its Merkle Root Hash.
    pub async fn create_vmo(&self, identifier: &[u8; 32]) -> Result<zx::Vmo, Error> {
        let vmo = self.cache.open_vmo(identifier).await?;
        self.cache.record_open(identifier);
        Ok(vmo)
    }

    // Lazily opens the single driver-side child `MapperSession` shared by all `FileSession`s on
    // `self`.
    //
    // Because `OpenChildSession` is one-way and all subsequent child work runs over `child_port`
    // and `child_mapping_vmo`, `driver_session.is_closed()` below only catches an already-closed
    // `mapper_session` (or a `driver_session` that closed earlier); this assumes `OpenChildSession`
    // will not fail asynchronously on a live `Verifier`-backed root session.
    fn get_or_init_child_session(&self) -> Result<&Arc<SharedChildSession>, zx::Status> {
        let shared = self.shared_child_session.get_or_init(|| {
            let child_port = zx::Port::create();
            let child_port_for_driver =
                child_port.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let child_mapping_vmo = zx::Vmo::create(mapping::MAPPING_VMO_SIZE).unwrap();
            let child_mapping_vmo_for_driver =
                child_mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let sender = vmo_fifo::AsyncSender::<mapping::RawMappingCommand>::new(
                child_mapping_vmo,
                vmo_fifo::Alignment::SIZE_8B,
                mapping::PENDING_COMMANDS_CAPACITY,
            )
            .unwrap();
            let (driver_session, driver_session_server) =
                fidl::endpoints::create_proxy::<fblock::MapperSessionMarker>();
            let _ = self.mapper_session.open_child_session(
                driver_session_server,
                child_mapping_vmo_for_driver,
                fblock::ChildSessionOptions {
                    port: Some(child_port_for_driver),
                    ..Default::default()
                },
            );
            Arc::new(SharedChildSession {
                child_port,
                parent_session: self.mapper_session.clone(),
                driver_session,
                sender: AsyncMutex::new(sender),
                register_vmo_lock: AsyncMutex::new(()),
            })
        });
        if shared.driver_session.is_closed() {
            return Err(zx::Status::PEER_CLOSED);
        }
        Ok(shared)
    }

    /// Opens a [`fmapping::FileSession`] backed by the blob identified by its Merkle root hash.
    ///
    /// All `FileSession`s on `self` share a single driver-side child `zx::Port` and mapping VMO
    /// owned by `BlobPagerAndVerifier` so all child VMOs coalesce onto a single `"child-pager"`
    /// thread and FIFO reader thread in the block driver while remaining isolated per session.
    pub fn open_child_session(
        &self,
        identifier: &[u8; 32],
        session: fidl::endpoints::ServerEnd<fmapping::FileSessionMarker>,
    ) -> Result<(), zx::Status> {
        // Retain the parent blob in-process for the lifetime of the `FileSession` so `parent_key`
        // cannot be evicted from the cache while child VMOs may still be faulted in.
        let retained_parent = self.cache.retain_by_hash(identifier)?;
        let parent_key = retained_parent.vmo_key;
        let parent_len = retained_parent.len;
        let shared_child = self.get_or_init_child_session()?.clone();

        let pager = self.cache.pager.clone();
        let cache = self.cache.clone();
        let read_only_rights = zx::Rights::VMO_DEFAULT - zx::Rights::WRITE;
        self.scope.spawn(async move {
            let mut stream = session.into_stream();
            let mut child_keys = HashSet::new();
            while let Ok(Some(request)) = stream.try_next().await {
                match request {
                    fmapping::FileSessionRequest::CreateVmo { size, extents, responder } => {
                        let res = async {
                            if size > MAX_CHILD_VMO_SIZE {
                                return Err(zx::Status::OUT_OF_RANGE);
                            }
                            let encoded_extents = decode_file_extents(size, parent_len, &extents)?;
                            create_and_register_child_vmo(
                                &cache,
                                &pager,
                                &shared_child,
                                parent_key,
                                size,
                                read_only_rights,
                                &mut child_keys,
                                |key| {
                                    shared_child.send_child_mappings(
                                        key,
                                        parent_key,
                                        size,
                                        &encoded_extents,
                                    )
                                },
                            )
                            .await
                        }
                        .await;
                        let _ = responder.send(res.map_err(zx::Status::into_raw));
                    }
                    fmapping::FileSessionRequest::CreateCompressedVmo { size, spec, responder } => {
                        let res = async {
                            if size > MAX_CHILD_VMO_SIZE {
                                return Err(zx::Status::OUT_OF_RANGE);
                            }
                            let zmap_spec = compressed_child::decode_erofs_compressed_spec(
                                size, parent_len, &spec,
                            )?;
                            shared_child
                                .ensure_parent_vmo_registered(&cache, &retained_parent)
                                .await?;
                            create_and_register_child_vmo(
                                &cache,
                                &pager,
                                &shared_child,
                                parent_key,
                                size,
                                read_only_rights,
                                &mut child_keys,
                                |key| {
                                    shared_child
                                        .send_child_compressed_mappings(key, parent_key, &zmap_spec)
                                },
                            )
                            .await
                        }
                        .await;
                        let _ = responder.send(res.map_err(zx::Status::into_raw));
                    }
                    fmapping::FileSessionRequest::CloseVmo { key, .. } => {
                        // Only close keys owned by this session to isolate sessions sharing
                        // `SharedChildSession`.
                        if child_keys.remove(&key) {
                            cache.unregister_child_vmo(key);
                            shared_child.send_close_blob(key).await;
                        }
                    }
                    fmapping::FileSessionRequest::_UnknownMethod { .. } => {}
                }
            }
            for child_key in child_keys {
                cache.unregister_child_vmo(child_key);
                shared_child.send_close_blob(child_key).await;
            }

            // Hold `retained_parent` until all child VMOs in this session have been unregistered
            // and closed so `parent_key` cannot be evicted early.
            drop(retained_parent);
        });

        Ok(())
    }

    /// Returns a VFS [`vfs::service::Service`] that serves `fuchsia.storage.mapping/FileMapper`
    /// by resolving [`vmo_blob::VmoBlob`] tokens in `scope` and opening [`fmapping::FileSession`]s
    /// on `self`.
    pub fn get_file_mapper_handler(
        self: &Arc<Self>,
        scope: vfs::execution_scope::ExecutionScope,
    ) -> Arc<vfs::service::Service> {
        let verifier = self.clone();
        vfs::service::host(move |mut stream: fmapping::FileMapperRequestStream| {
            let verifier = verifier.clone();
            let scope = scope.clone();
            async move {
                while let Some(request) = stream.try_next().await.unwrap_or_else(|error| {
                    log::error!(error:?; "error reading FileMapper request");
                    None
                }) {
                    match request {
                        fmapping::FileMapperRequest::OpenSession {
                            file_token,
                            session,
                            responder,
                        } => {
                            let res = (|| {
                                let (node, rights) = scope
                                    .token_registry()
                                    .get_owner_and_rights(file_token.into())?
                                    .ok_or(zx::Status::NOT_FOUND)?;
                                if !rights.contains(fidl_fuchsia_io::Rights::READ_BYTES) {
                                    return Err(zx::Status::ACCESS_DENIED);
                                }
                                let vmo_blob = node
                                    .into_any()
                                    .downcast::<vmo_blob::VmoBlob>()
                                    .map_err(|_| zx::Status::INVALID_ARGS)?;
                                verifier.open_child_session(vmo_blob.root_hash(), session)
                            })();
                            let _ = responder.send(res.map_err(zx::Status::into_raw));
                        }
                        fmapping::FileMapperRequest::_UnknownMethod { .. } => {}
                    }
                }
            }
        })
    }

    /// Returns a VFS [`vfs::service::Service`] that serves
    /// `fuchsia.storage.cache/CacheControl`.
    ///
    /// `ClearCaches` evicts all unreferenced blobs from the internal cache and closes their
    /// underlying mapping sessions before replying.
    pub fn get_cache_control_handler(self: &Arc<Self>) -> Arc<vfs::service::Service> {
        let verifier = self.clone();
        vfs::service::host(move |mut stream: fcache::CacheControlRequestStream| {
            let verifier = verifier.clone();
            async move {
                while let Some(request) = stream.try_next().await.unwrap_or_else(|error| {
                    log::error!(error:?; "error reading CacheControl request");
                    None
                }) {
                    match request {
                        fcache::CacheControlRequest::ClearCaches { responder } => {
                            verifier.clear_cache().await;
                            if let Err(error) = responder.send(Ok(()))
                                && !error.is_closed()
                            {
                                log::error!(
                                    error:?;
                                    "error sending CacheControl.ClearCaches response"
                                );
                            }
                        }
                        fcache::CacheControlRequest::_UnknownMethod { .. } => {}
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::{mpsc, oneshot};
    use futures::{StreamExt as _, TryStreamExt};
    use mapping::{DeliveryCommand, RawDeliveryCommand};
    use std::sync::atomic::AtomicUsize;
    use test_case::test_case;
    use vfs::ToObjectRequest as _;
    use vfs::file::StreamIoConnection;
    use vmo_fifo::{Alignment, SyncSender};
    use zx::sys::zx_page_request_command_t::{ZX_PAGER_VMO_COMPLETE, ZX_PAGER_VMO_READ};

    const TARGET_READ_AHEAD_SIZE: usize = mapping::TARGET_READ_AHEAD_SIZE as usize;
    const TEST_BLOB_SIZE: u64 = (TARGET_READ_AHEAD_SIZE * 2) as u64;
    const TEST_VMO_KEY: u64 = 1;

    // Used for testing BlobPagerAndVerifier interactions.
    // We arbitrarily allocate a 32KiB buffer so the payload spans multiple VMO pages.
    //
    // This test environment assumes a single blob file, identified by the `valid_root` hash.
    struct TestEnv {
        pager_and_verifier: Arc<BlobPagerAndVerifier>,
        mapping_task: fasync::Task<()>,
        mapper_task: fasync::Task<()>,
        close_signal: Option<oneshot::Receiver<()>>,
        child_mapping_vmo: Option<oneshot::Receiver<zx::Vmo>>,
        registered_vmos: Arc<Mutex<HashMap<u64, zx::Vmo>>>,
        register_vmo_calls: Arc<AtomicUsize>,
        close_vmo_calls: Arc<AtomicUsize>,
        delivery_vmo: zx::Vmo,
        pub valid_root: [u8; 32],
        pub valid_leaves: Vec<u8>,
        pub blob_data: Vec<u8>,
    }

    impl TestEnv {
        async fn new(blob_size: u64) -> Self {
            Self::new_with_cache_capacity(blob_size, 0).await
        }

        async fn new_with_data(blob_data: Vec<u8>) -> Self {
            Self::new_with_data_and_capacity(blob_data, 0).await
        }

        async fn new_with_cache_capacity(blob_size: u64, cache_capacity: usize) -> Self {
            Self::new_with_data_and_capacity(vec![0x42u8; blob_size as usize], cache_capacity).await
        }

        async fn new_with_data_and_capacity(blob_data: Vec<u8>, cache_capacity: usize) -> Self {
            let blob_size = blob_data.len() as u64;
            let (root, leaf_hashes) =
                fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
            let expected_hash: [u8; 32] = root.into();

            let mut flat_leaves = Vec::new();
            if leaf_hashes.len() > 1 {
                for hash in &leaf_hashes {
                    flat_leaves.extend_from_slice(hash.as_bytes());
                }
            }

            let (mapping_proxy, mut mapping_stream) =
                fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();

            let (close_tx, close_rx) = oneshot::channel();
            let mapping_task = fasync::Task::spawn(async move {
                let mut close_tx = Some(close_tx);
                if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                    mapping_stream.try_next().await.expect("try_next failed")
                {
                    let mapping_vmo =
                        zx::Vmo::create(page_size().get()).expect("zx::Vmo::create failed");
                    responder.send(Ok(mapping_vmo)).expect("send failed");

                    let mut session_stream = session.into_stream();
                    let mut open_calls = 0;
                    while let Some(request) =
                        session_stream.try_next().await.expect("try_next failed")
                    {
                        match request {
                            fmapping::MappingSessionRequest::Open {
                                key,
                                identifier,
                                responder,
                            } => {
                                assert_eq!(identifier, expected_hash);
                                assert_eq!(key, TEST_VMO_KEY);
                                open_calls += 1;
                                assert_eq!(
                                    open_calls, 1,
                                    "Open should only be called once per identifier"
                                );
                                responder.send(Ok(blob_size)).expect("send failed");
                            }
                            fmapping::MappingSessionRequest::Close { key, responder } => {
                                assert_eq!(key, TEST_VMO_KEY);
                                responder.send(Ok(())).expect("send failed");
                                if let Some(tx) = close_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            });

            let (mapper_proxy, mut mapper_stream) =
                fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

            let (tx_delivery, rx_delivery) = oneshot::channel();
            let (child_mapping_tx, child_mapping_rx) = oneshot::channel();
            let registered_vmos: Arc<Mutex<HashMap<u64, zx::Vmo>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let register_vmo_calls = Arc::new(AtomicUsize::new(0));
            let close_vmo_calls = Arc::new(AtomicUsize::new(0));
            let registered_for_task = registered_vmos.clone();
            let reg_calls_for_task = register_vmo_calls.clone();
            let close_calls_for_task = close_vmo_calls.clone();
            let mapper_task = fasync::Task::spawn(async move {
                let mut child_mapping_tx = Some(child_mapping_tx);
                let mut child_sessions = Vec::new();
                if let Some(fblock::MapperRequest::OpenSession {
                    session,
                    delivery_queue,
                    responder,
                    ..
                }) = mapper_stream.try_next().await.expect("try_next failed")
                {
                    tx_delivery.send(delivery_queue).expect("send failed");
                    responder.send(Ok(())).expect("send failed");
                    let mut session_stream = session.into_stream();
                    while let Some(request) =
                        session_stream.try_next().await.expect("try_next failed")
                    {
                        match request {
                            fblock::MapperSessionRequest::OpenChildSession {
                                session: child_session,
                                mapping_vmo,
                                options,
                                ..
                            } => {
                                assert_eq!(options.parent_key, None);
                                assert!(options.port.is_some());
                                assert!(options.delivery_queue.is_none());
                                child_sessions.push(child_session);
                                if let Some(tx) = child_mapping_tx.take() {
                                    let _ = tx.send(mapping_vmo);
                                }
                            }
                            fblock::MapperSessionRequest::RegisterVmo { key, vmo, responder } => {
                                reg_calls_for_task.fetch_add(1, Ordering::Relaxed);
                                registered_for_task.lock().insert(key, vmo);
                                let _ = responder.send(Ok(()));
                            }
                            fblock::MapperSessionRequest::CloseVmo { key, .. } => {
                                close_calls_for_task.fetch_add(1, Ordering::Relaxed);
                                registered_for_task.lock().remove(&key);
                            }
                            fblock::MapperSessionRequest::Close { responder } => {
                                let _ = responder.send(Ok(()));
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            });

            Self {
                pager_and_verifier: Arc::new(
                    BlobPagerAndVerifier::new_with_cache_capacity(
                        &mapping_proxy,
                        &mapper_proxy,
                        cache_capacity,
                    )
                    .await
                    .expect("BlobPagerAndVerifier::new failed"),
                ),
                mapping_task,
                mapper_task,
                close_signal: Some(close_rx),
                child_mapping_vmo: Some(child_mapping_rx),
                registered_vmos,
                register_vmo_calls,
                close_vmo_calls,
                delivery_vmo: rx_delivery
                    .await
                    .expect("rx_delivery wait failed")
                    .expect("delivery_vmo was None"),
                valid_root: expected_hash,
                valid_leaves: flat_leaves,
                blob_data,
            }
        }

        fn delivery_sender(&self) -> SyncSender<RawDeliveryCommand> {
            SyncSender::<RawDeliveryCommand>::new(
                self.delivery_vmo
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate_handle failed"),
                page_size().into(),
                mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
            )
            .expect("SyncSender::new failed")
        }

        async fn register_blob(
            &self,
            sender: &mut SyncSender<RawDeliveryCommand>,
            read_alignment: u32,
        ) {
            let mut reg_payload =
                sender.reserve_payload(self.valid_leaves.len()).expect("reserve_payload failed");
            reg_payload.data().copy_from_slice(&self.valid_leaves);
            let reg_off = reg_payload.offset();
            reg_payload
                .commit(
                    DeliveryCommand::RegisterBlob {
                        key: TEST_VMO_KEY,
                        offset: reg_off,
                        length: self.valid_leaves.len() as u32,
                        read_alignment,
                    }
                    .into(),
                )
                .expect("commit RegisterBlob failed");
            while !self.pager_and_verifier.cache.is_merkle_initialized(TEST_VMO_KEY) {
                fasync::Timer::new(std::time::Duration::from_millis(5)).await;
            }
        }

        async fn take_child_rx(&mut self) -> vmo_fifo::Receiver<mapping::RawMappingCommand> {
            let child_mapping_vmo = self
                .child_mapping_vmo
                .take()
                .expect("missing child_mapping_vmo")
                .await
                .expect("failed to receive child_mapping_vmo");
            vmo_fifo::Receiver::new(child_mapping_vmo, mapping::PENDING_COMMANDS_CAPACITY)
                .expect("Receiver::new")
        }

        fn wait_for_page_request(&self, expected_range: Range<u64>) {
            wait_for_page_request(
                &self.pager_and_verifier.cache.port,
                TEST_VMO_KEY,
                expected_range,
            );
        }

        async fn teardown(self) {
            drop(self.pager_and_verifier);
            self.mapping_task.await;
            self.mapper_task.await;
        }
    }

    fn expect_child_mappings(
        child_rx: &vmo_fifo::Receiver<mapping::RawMappingCommand>,
        expected_key: u64,
        expected_parent_key: u64,
        expected_size: u64,
        expected_extents: &mapping::Extents,
    ) {
        let msg = child_rx.claim().expect("claim ChildMappings");
        let mapping::MappingCommand::Payload {
            key,
            payload: mapping::MappingPayload::Child { parent_key, stored_size, data_extents },
        } = mapping::MappingCommand::decode(&msg).expect("decode ChildMappings")
        else {
            panic!("expected ChildMappings");
        };
        assert_eq!(
            (key, parent_key, stored_size, data_extents.len()),
            (expected_key, expected_parent_key, expected_size, expected_extents.len())
        );
        assert_eq!(&data_extents, expected_extents);
        msg.pop().expect("pop ChildMappings");
    }

    async fn claim_close_blob(child_rx: &vmo_fifo::Receiver<mapping::RawMappingCommand>) -> u64 {
        while child_rx.is_empty() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        let msg = child_rx.claim().expect("claim CloseBlob");
        let mapping::MappingCommand::CloseBlob { key } =
            mapping::MappingCommand::decode(&msg).expect("decode CloseBlob")
        else {
            panic!("expected CloseBlob");
        };
        msg.pop().expect("pop CloseBlob");
        key
    }

    fn send_child_data(
        sender: &mut SyncSender<RawDeliveryCommand>,
        src: &[u8],
        child_key: u64,
        child_target_offset: u64,
        in_chunk_offset: u32,
        child_length: u32,
    ) {
        let mut payload = sender.reserve_payload(src.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(src);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset,
                    length: src.len() as u32,
                    child_key,
                    child_target_offset,
                    in_chunk_offset,
                    child_length,
                }
                .into(),
            )
            .expect("commit ChildData failed");
    }

    fn next_page_request(port: &zx::Port, expected_key: u64) -> Range<u64> {
        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), expected_key);
        let zx::PacketContents::Pager(pager_packet) = packet.contents() else {
            panic!("expected pager packet");
        };
        assert_eq!(pager_packet.command(), ZX_PAGER_VMO_READ);
        pager_packet.range()
    }

    fn wait_for_page_request(port: &zx::Port, expected_key: u64, expected_range: Range<u64>) {
        assert_eq!(next_page_request(port, expected_key), expected_range);
    }

    struct ExpectedReadThread {
        done_rx: oneshot::Receiver<()>,
        handle: std::thread::JoinHandle<()>,
    }

    impl ExpectedReadThread {
        async fn wait_and_verify(self) {
            self.done_rx.await.expect("reader thread panicked or hung");
            self.handle.join().expect("join failed");
        }
    }

    fn spawn_reader_expect_error(
        vmo: &zx::Vmo,
        offset: u64,
        size: usize,
        expected_status: zx::Status,
    ) -> ExpectedReadThread {
        let vmo_clone =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");
        let (done_tx, done_rx) = oneshot::channel();

        let handle = std::thread::spawn(move || {
            let mut buf = vec![0u8; size];
            let err = vmo_clone.read(&mut buf, offset).expect_err("read should fail");
            assert_eq!(err, expected_status);
            let _ = done_tx.send(());
        });

        ExpectedReadThread { done_rx, handle }
    }

    #[fuchsia::test]
    async fn test_create_vmo() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("Failed to create VMO");
        let size = vmo.get_size().expect("get_size failed");

        // Pager VMO sizes are rounded up to the nearest page boundary.
        assert_eq!(size, page_size().align_up(TEST_BLOB_SIZE).unwrap());

        // Explicitly drop the VMO so `ZX_VMO_ZERO_CHILDREN` fires and the mock mapping
        // server receives the `.close()` IPC. Otherwise `teardown` will deadlock waiting
        // for the server loop to exit!
        drop(vmo);

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_create_vmo_concurrent_access() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;
        let mut futures = vec![];
        for _ in 0..10 {
            let verifier = env.pager_and_verifier.clone();
            futures.push(fasync::Task::spawn(async move {
                verifier.create_vmo(&env.valid_root).await.expect("Failed to create VMO")
            }));
        }
        let vmos = futures::future::join_all(futures).await;

        drop(vmos);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_zero_children_eviction() {
        let mut env = TestEnv::new(TEST_BLOB_SIZE).await;

        let child_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        {
            let state = env.pager_and_verifier.cache.state.lock();
            assert_eq!(state.keys_by_hash.get(&env.valid_root), Some(&TEST_VMO_KEY));
            assert!(matches!(
                state.blob_states_by_key.get(&TEST_VMO_KEY),
                Some(BlobState::Ready { .. })
            ));
        }

        drop(child_vmo);

        // wait for the packet receiver to observe the ZERO_CHILDREN signal and dispatch
        // `mapping_session.close()` to the mapping_server.
        env.close_signal.take().expect("Missing signal").await.expect("Failed to close");

        {
            let state = env.pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&env.valid_root).is_none());
            assert!(state.blob_states_by_key.get(&TEST_VMO_KEY).is_none());
        }

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_create_vmo_multiple_distinct_blobs() {
        use futures::StreamExt;

        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            let _ = close_tx.unbounded_send(key);
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 0)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let hash2: [u8; 32] = [0x22; 32];
        let hash3: [u8; 32] = [0x33; 32];

        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        assert_eq!(
            vmo1.get_name().expect("get_name failed"),
            zx::Name::new("blob-11111111").expect("zx::Name::new failed")
        );
        let vmo2 = pager_and_verifier.create_vmo(&hash2).await.expect("create_vmo 2 failed");
        let vmo3 = pager_and_verifier.create_vmo(&hash3).await.expect("create_vmo 3 failed");

        let (key1, key2, key3) = {
            let state = pager_and_verifier.cache.state.lock();
            let k1 = *state.keys_by_hash.get(&hash1).expect("hash1 missing");
            let k2 = *state.keys_by_hash.get(&hash2).expect("hash2 missing");
            let k3 = *state.keys_by_hash.get(&hash3).expect("hash3 missing");
            assert_ne!(k1, k2);
            assert_ne!(k2, k3);
            assert_ne!(k1, k3);
            assert!(matches!(state.blob_states_by_key.get(&k1), Some(BlobState::Ready { .. })));
            assert!(matches!(state.blob_states_by_key.get(&k2), Some(BlobState::Ready { .. })));
            assert!(matches!(state.blob_states_by_key.get(&k3), Some(BlobState::Ready { .. })));
            (k1, k2, k3)
        };

        // Evict blob 2 by dropping its only child VMO
        drop(vmo2);
        let closed_key = close_rx.next().await.expect("expected close signal");
        assert_eq!(closed_key, key2);

        // Verify blob 2 was evicted while blob 1 and 3 remain cached
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash2).is_none());
            assert!(state.blob_states_by_key.get(&key2).is_none());
            assert_eq!(state.keys_by_hash.get(&hash1), Some(&key1));
            assert_eq!(state.keys_by_hash.get(&hash3), Some(&key3));
            assert!(matches!(state.blob_states_by_key.get(&key1), Some(BlobState::Ready { .. })));
            assert!(matches!(state.blob_states_by_key.get(&key3), Some(BlobState::Ready { .. })));
        }

        // Re-open blob 2: it should generate a new key and open successfully
        let vmo2_new = pager_and_verifier.create_vmo(&hash2).await.expect("re-create vmo 2 failed");
        {
            let state = pager_and_verifier.cache.state.lock();
            let k = *state.keys_by_hash.get(&hash2).expect("hash2 missing after re-open");
            assert_ne!(k, key2);
            assert!(matches!(state.blob_states_by_key.get(&k), Some(BlobState::Ready { .. })));
        }

        drop(vmo1);
        drop(vmo3);
        drop(vmo2_new);

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_lru_cache_retains_and_evicts_blobs() {
        use futures::StreamExt;

        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            let _ = close_tx.unbounded_send(key);
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        // Create a cache with capacity for 2 unreferenced blobs.
        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let hash2: [u8; 32] = [0x22; 32];
        let hash3: [u8; 32] = [0x33; 32];

        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        let vmo2 = pager_and_verifier.create_vmo(&hash2).await.expect("create_vmo 2 failed");
        let (key1, key2) = {
            let state = pager_and_verifier.cache.state.lock();
            (*state.keys_by_hash.get(&hash1).unwrap(), *state.keys_by_hash.get(&hash2).unwrap())
        };

        // Drop both child VMOs: both blobs should enter `unreferenced_lru` without being evicted.
        drop(vmo1);
        drop(vmo2);
        while pager_and_verifier.cache.state.lock().unreferenced_lru.len() < 2 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert!(close_rx.try_recv().is_err());

        // Re-open blob 1 from the LRU cache: it should reuse `key1` and re-arm zero-children wait.
        let vmo1_reopened =
            pager_and_verifier.create_vmo(&hash1).await.expect("re-open vmo 1 failed");
        assert_eq!(pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1), Some(&key1));
        assert_eq!(pager_and_verifier.cache.state.lock().unreferenced_lru.len(), 1);

        // Drop `vmo1_reopened` so `key1` goes to the back of `unreferenced_lru` (after `key2`).
        drop(vmo1_reopened);
        while pager_and_verifier.cache.state.lock().unreferenced_lru.len() < 2 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Open blob 3 and drop its child VMO: `key2` (least recently used) should be evicted.
        let vmo3 = pager_and_verifier.create_vmo(&hash3).await.expect("create_vmo 3 failed");
        drop(vmo3);
        let closed_key = close_rx.next().await.expect("expected close signal for evicted blob 2");
        assert_eq!(closed_key, key2);
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash2).is_none());
            assert_eq!(state.keys_by_hash.get(&hash1), Some(&key1));
            assert!(state.keys_by_hash.get(&hash3).is_some());
        }

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_unreferenced_blob_closes_synchronously() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let hash2: [u8; 32] = [0x22; 32];
        let hash_missing: [u8; 32] = [0xff; 32];

        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        let vmo2 = pager_and_verifier.create_vmo(&hash2).await.expect("create_vmo 2 failed");
        let (key1, key2) = {
            let state = pager_and_verifier.cache.state.lock();
            (*state.keys_by_hash.get(&hash1).unwrap(), *state.keys_by_hash.get(&hash2).unwrap())
        };

        // Drop both child VMOs so both sit in `unreferenced_lru`.
        drop(vmo1);
        drop(vmo2);
        while pager_and_verifier.cache.state.lock().unreferenced_lru.len() < 2 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert!(close_rx.try_recv().is_err());

        // Evicting an absent blob is a no-op.
        pager_and_verifier.evict(&hash_missing).await;
        assert!(close_rx.try_recv().is_err());

        // Evicting `hash1` closes `key1` synchronously before returning, while keeping `hash2`
        // cached in the unreferenced LRU.
        pager_and_verifier.evict(&hash1).await;
        assert_eq!(close_rx.try_recv().expect("expected synchronous close for key1"), key1);
        assert!(close_rx.try_recv().is_err(), "expected no duplicate close for key1");
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash1).is_none());
            assert!(state.blob_states_by_key.get(&key1).is_none());
            assert!(!state.unreferenced_lru.contains_key(&key1));
            assert_eq!(state.keys_by_hash.get(&hash2), Some(&key2));
            assert!(state.unreferenced_lru.contains_key(&key2));
        }

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_referenced_blob_closes_on_zero_children() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        let key1 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();

        // Evicting while a client still holds `vmo1` removes `hash1` from `keys_by_hash` so new
        // opens won't hit the stale entry, while keeping `key1` active until `vmo1` is dropped.
        pager_and_verifier.evict(&hash1).await;
        assert!(close_rx.try_recv().is_err());
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash1).is_none());
            assert!(matches!(state.blob_states_by_key.get(&key1), Some(BlobState::Ready { .. })));
        }

        // Dropping `vmo1` closes `key1` immediately instead of placing it in `unreferenced_lru`.
        drop(vmo1);
        assert_eq!(close_rx.next().await.expect("expected close for evicted blob"), key1);
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.blob_states_by_key.is_empty());
            assert!(state.unreferenced_lru.is_empty());
        }

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_retained_blob_closes_on_release() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        let key1 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();

        // Retain the blob in-process (as `FileSession` and `ChildInlineTail` do), then drop `vmo1`
        // so the blob has zero VMO children but a non-zero retain count.
        let retained = pager_and_verifier.cache.retain_by_hash(&hash1).expect("retain failed");
        drop(vmo1);
        while pager_and_verifier.cache.state.lock().blob_states_by_key.get(&key1).is_some_and(|s| {
            matches!(s, BlobState::Ready { retain_state, .. } if *retain_state & WATCHING_ZERO_CHILDREN != 0)
        }) {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Evicting while retained must keep `key1` active (not close synchronously) until the
        // retainer drops.
        pager_and_verifier.evict(&hash1).await;
        assert!(close_rx.try_recv().is_err());
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash1).is_none());
            assert!(matches!(state.blob_states_by_key.get(&key1), Some(BlobState::Ready { .. })));
        }

        drop(retained);
        assert_eq!(close_rx.next().await.expect("expected close on retainer drop"), key1);
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.blob_states_by_key.is_empty());
            assert!(state.unreferenced_lru.is_empty());
        }

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_opening_blob_bypasses_lru() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (open_started_tx, open_started_rx) = oneshot::channel();
        let (release_open_tx, release_open_rx) = oneshot::channel();
        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            let mut open_started_tx = Some(open_started_tx);
            let mut release_open_rx = Some(release_open_rx);
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            if let Some(tx) = open_started_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = release_open_rx.take() {
                                let _ = rx.await;
                            }
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let pager_clone = pager_and_verifier.clone();
        let open_task = fasync::Task::spawn(async move { pager_clone.create_vmo(&hash1).await });

        open_started_rx.await.expect("open_started_rx failed");
        let key1 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();

        // Evict while `hash1` is still in `BlobState::Opening`.
        pager_and_verifier.evict(&hash1).await;
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash1).is_none());
            assert!(matches!(
                state.blob_states_by_key.get(&key1),
                Some(BlobState::Opening(opening)) if opening.evicted
            ));
        }

        // Let the open finish; `vmo1` is returned, but `hash1` is not cached in `keys_by_hash` and
        // dropping `vmo1` immediately closes `key1` instead of adding it to `unreferenced_lru`.
        let _ = release_open_tx.send(());
        let vmo1 = open_task.await.expect("create_vmo failed");
        assert!(pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).is_none());

        drop(vmo1);
        assert_eq!(close_rx.next().await.expect("expected close for evicted opening blob"), key1);
        assert!(pager_and_verifier.cache.state.lock().unreferenced_lru.is_empty());

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_referenced_blob_allows_reopen() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let vmo1 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 1 failed");
        let key1 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();

        // Evict while `vmo1` is still open, then reopen the same hash to get a fresh key.
        pager_and_verifier.evict(&hash1).await;
        let vmo2 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 2 failed");
        let key2 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();
        assert_ne!(key1, key2);

        // Dropping `vmo1` closes `key1` without disturbing the newly opened `key2`.
        drop(vmo1);
        assert_eq!(close_rx.next().await.expect("expected close for evicted key1"), key1);
        assert!(close_rx.try_recv().is_err());
        {
            let state = pager_and_verifier.cache.state.lock();
            assert_eq!(state.keys_by_hash.get(&hash1), Some(&key2));
            assert!(state.blob_states_by_key.get(&key1).is_none());
            assert!(matches!(state.blob_states_by_key.get(&key2), Some(BlobState::Ready { .. })));
        }

        drop(vmo2);
        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_evict_opening_blob_failure_preserves_newer_entry() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (open1_started_tx, open1_started_rx) = oneshot::channel();
        let (fail_open1_tx, fail_open1_rx) = oneshot::channel();
        let (close_tx, mut close_rx) = futures::channel::mpsc::unbounded();
        let mapping_task = fasync::Task::spawn(async move {
            let mut open1_started_tx = Some(open1_started_tx);
            let mut fail_open1_rx = Some(fail_open1_rx);
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                let mut pending_open1: Option<fmapping::MappingSessionOpenResponder> = None;
                let mut open_count = 0usize;
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            open_count += 1;
                            if open_count == 1 {
                                pending_open1 = Some(responder);
                                if let Some(tx) = open1_started_tx.take() {
                                    let _ = tx.send(());
                                }
                            } else {
                                responder.send(Ok(8192)).expect("send failed");
                                if let Some(rx) = fail_open1_rx.take() {
                                    let _ = rx.await;
                                }
                                if let Some(open1_responder) = pending_open1.take() {
                                    open1_responder
                                        .send(Err(zx::Status::NOT_FOUND.into_raw()))
                                        .expect("send failed");
                                }
                            }
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            let _ = close_tx.unbounded_send(key);
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 2)
                .await
                .expect("BlobPagerAndVerifier::new_with_cache_capacity failed"),
        );

        let hash1: [u8; 32] = [0x11; 32];
        let pager_clone = pager_and_verifier.clone();
        let open1_task = fasync::Task::spawn(async move { pager_clone.create_vmo(&hash1).await });

        open1_started_rx.await.expect("open1_started_rx failed");
        let key1 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();

        // Evict while `open1_task` is still in `Opening`, then open the same hash again so
        // `keys_by_hash` points to `key2`.
        pager_and_verifier.evict(&hash1).await;
        let vmo2 = pager_and_verifier.create_vmo(&hash1).await.expect("create_vmo 2 failed");
        let key2 = *pager_and_verifier.cache.state.lock().keys_by_hash.get(&hash1).unwrap();
        assert_ne!(key1, key2);

        // Fail `open1_task`; `PendingEntry::drop` for `key1` must close `key1` without removing
        // `key2` from `keys_by_hash`.
        let _ = fail_open1_tx.send(());
        assert!(open1_task.await.is_err());
        assert_eq!(close_rx.next().await.expect("expected close for failed key1"), key1);
        {
            let state = pager_and_verifier.cache.state.lock();
            assert_eq!(state.keys_by_hash.get(&hash1), Some(&key2));
            assert!(state.blob_states_by_key.get(&key1).is_none());
            assert!(matches!(state.blob_states_by_key.get(&key2), Some(BlobState::Ready { .. })));
        }

        drop(vmo2);
        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_cache_is_cleared_when_create_vmo_fails() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (mock_opened_tx, mock_opened_rx) = oneshot::channel();
        let mapping_task = fasync::Task::spawn(async move {
            let mut mock_opened_tx = Some(mock_opened_tx);
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");
                let mut session_stream = session.into_stream();

                if let Some(fmapping::MappingSessionRequest::Open {
                    responder: _responder, ..
                }) = session_stream.try_next().await.expect("try_next failed")
                {
                    // Signal the primary test task that the session is inside Open
                    if let Some(tx) = mock_opened_tx.take() {
                        let _ = tx.send(());
                    }

                    // Wait for test task to simulate failing create_vmo
                    let () = std::future::pending().await;
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifer = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );

        let blob_data = vec![0x42u8; TEST_BLOB_SIZE as usize];
        let (root, _) = fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let hash_val: [u8; 32] = root.into();

        let verifier_clone = pager_and_verifer.clone();

        let identifier = hash_val;
        let (abortable_future, abort_handle) = futures::future::abortable(async move {
            let _ = verifier_clone.create_vmo(&identifier).await;
        });

        let identifier = &hash_val;
        let primary_task = fasync::Task::spawn(abortable_future);

        // Wait until the mock mapping session catches the `Open` request and check that the cache
        // state is updated.
        mock_opened_rx.await.expect("Open exited abruptly");
        {
            let state = pager_and_verifer.cache.state.lock();
            assert_eq!(state.keys_by_hash.get(identifier), Some(&1));
            assert!(matches!(state.blob_states_by_key.get(&1), Some(BlobState::Opening(_))));
        }

        // Simulate a failed create_vmo (future abort drops execution context)
        abort_handle.abort();
        let _ = primary_task.await;

        // The cache should be cleared after due to PendingEntry being dropped
        {
            let state = pager_and_verifer.cache.state.lock();
            assert!(state.keys_by_hash.get(identifier).is_none());
            assert!(state.blob_states_by_key.get(&1).is_none());
        }

        drop(pager_and_verifer);
        drop(mapping_task);
        drop(mapper_task);
    }

    #[fuchsia::test]
    async fn test_create_vmo_error_clears_cache_and_unblocks_waiters() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (open_received_tx, open_received_rx) = oneshot::channel();
        let (reply_tx, reply_rx) = oneshot::channel();

        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");
                let mut session_stream = session.into_stream();

                if let Some(fmapping::MappingSessionRequest::Open { responder, .. }) =
                    session_stream.try_next().await.expect("try_next failed")
                {
                    // Signal the test that the primary caller has entered Open and is Pending.
                    open_received_tx.send(()).expect("send open_received failed");

                    // Await permission to reply with the error.
                    reply_rx.await.expect("reply_rx failed");
                    responder.send(Err(zx::Status::NOT_FOUND.into_raw())).expect("send failed");
                }
                // Channel closes when mapping_task finishes, causing subsequent requests to fail.
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );

        let hash: [u8; 32] = [0x55; 32];

        // Primary caller starts create_vmo.
        let verifier1 = pager_and_verifier.clone();
        let primary_future = fasync::Task::spawn(async move { verifier1.create_vmo(&hash).await });

        // Wait until the primary caller is handling OpenSession (cache is Pending).
        open_received_rx.await.expect("open_received_rx failed");
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(matches!(
                state.keys_by_hash.get(&hash).and_then(|k| state.blob_states_by_key.get(k)),
                Some(BlobState::Opening(_))
            ));
        }

        // A second caller arrives while the primary creation is still pending.
        let verifier2 = pager_and_verifier.clone();
        let secondary_future =
            fasync::Task::spawn(async move { verifier2.create_vmo(&hash).await });

        // Allow Fxfs to reply with an error to the primary caller.
        reply_tx.send(()).expect("reply_tx send failed");

        // Both callers must return an error and complete without hanging on abandoned state, and
        // the primary caller must preserve the underlying zx::Status::NOT_FOUND.
        let primary_err = primary_future.await.expect_err("expected primary create_vmo to fail");
        assert_eq!(primary_err.downcast_ref::<zx::Status>(), Some(&zx::Status::NOT_FOUND));
        assert!(secondary_future.await.is_err());

        // Cache should be empty.
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.get(&hash).is_none());
            assert!(state.blob_states_by_key.is_empty());
        }

        drop(pager_and_verifier);
        drop(mapping_task);
        drop(mapper_task);
    }

    #[fuchsia::test]
    async fn test_register_blob_arrives_before_open_completes() {
        // Test that if `RegisterBlob` arrives while `session.open().await` is still pending
        // (the arrival race), the blob's Merkle tree is retained and page reads succeed once
        // `create_vmo` completes.
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let blob_data = vec![0x42u8; TEST_BLOB_SIZE as usize];
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let expected_hash: [u8; 32] = root.into();

        let mut flat_leaves = Vec::new();
        for hash in &leaf_hashes {
            flat_leaves.extend_from_slice(hash.as_bytes());
        }

        let (tx_delivery, rx_delivery) = oneshot::channel();
        let (open_key_tx, open_key_rx) = oneshot::channel();
        let (resume_open_tx, resume_open_rx) = oneshot::channel();
        let (close_tx, close_rx) = oneshot::channel();

        let mapping_task = fasync::Task::spawn(async move {
            let mut close_tx = Some(close_tx);
            let mut open_key_tx = Some(open_key_tx);
            let mut resume_open_rx = Some(resume_open_rx);
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { key, identifier, responder } => {
                            assert_eq!(identifier, expected_hash);
                            // Send key to test thread so it can deliver leaves before Open returns
                            if let Some(tx) = open_key_tx.take() {
                                tx.send(key).expect("open_key_tx failed");
                            }
                            if let Some(rx) = resume_open_rx.take() {
                                rx.await.expect("resume_open_rx failed");
                            }
                            responder.send(Ok(TEST_BLOB_SIZE)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key: _, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            if let Some(tx) = close_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { delivery_queue, responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                tx_delivery.send(delivery_queue).expect("send failed");
                responder.send(Ok(())).expect("send failed");
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new_with_cache_capacity(&mapping_proxy, &mapper_proxy, 0)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );

        let delivery_vmo =
            rx_delivery.await.expect("rx_delivery wait failed").expect("delivery_vmo was None");
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let verifier_clone = pager_and_verifier.clone();
        let create_task =
            fasync::Task::spawn(async move { verifier_clone.create_vmo(&expected_hash).await });

        // Wait until `open()` is called and get the client-allocated key
        let key = open_key_rx.await.expect("open_key_rx failed");

        // While `open()` is still pending, send `RegisterBlob`
        let mut payload =
            sender.reserve_payload(flat_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&flat_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: key as u64,
            offset: payload.offset(),
            length: flat_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        // Wait until delivery thread processes `RegisterBlob` on the pending entry
        while !pager_and_verifier.cache.is_merkle_initialized(key) {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Resume Open and wait for `create_vmo` to finish
        resume_open_tx.send(()).expect("resume_open_tx failed");
        let vmo = create_task.await.expect("create_vmo failed");

        // We should be able to deliver data and read it immediately
        let chunk = &blob_data[..TARGET_READ_AHEAD_SIZE];
        let mut data_payload = sender.reserve_payload(chunk.len()).expect("reserve_payload failed");
        data_payload.data().copy_from_slice(chunk);
        let data_cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: key as u64,
            offset: data_payload.offset(),
            length: chunk.len() as u32,
            target_offset: 0,
        }
        .into();
        data_payload.commit(data_cmd).expect("commit failed");

        let mut read_buf = vec![0u8; TARGET_READ_AHEAD_SIZE];
        vmo.read(&mut read_buf, 0).expect("read failed");
        assert_eq!(read_buf, chunk);

        drop(vmo);
        close_rx.await.expect("close_rx failed");

        drop(pager_and_verifier);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_delivery_register_blob_verification() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let _paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(), // alignment of payload
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Test corrupted leaves should fail register blob
        let mut corrupted_leaves = env.valid_leaves.clone();
        corrupted_leaves[0] ^= 0xFF;

        let mut bad_payload =
            sender.reserve_payload(corrupted_leaves.len()).expect("reserve_payload failed");
        bad_payload.data().copy_from_slice(&corrupted_leaves);

        let bad_raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: bad_payload.offset(),
            length: corrupted_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        bad_payload.commit(bad_raw_cmd).expect("commit failed");

        // Yield to allow background thread to process the invalid merkle
        fasync::Timer::new(std::time::Duration::from_millis(5)).await;

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");

        // merkle_verifier should remain as None as the leaves are corrupted
        assert!(blob.merkle_verifier.get().is_none());

        // Test with valid leaves
        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);

        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        drop(_paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_register_blob_invalid_commands() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let _paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            Alignment::new(std::mem::align_of::<RawDeliveryCommand>() as u64).unwrap(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");

        // Test with unknown/expired key
        let mut invalid_key_payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        invalid_key_payload.data().copy_from_slice(&env.valid_leaves);
        let invalid_key_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: 9999 as u64,
            offset: invalid_key_payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        invalid_key_payload.commit(invalid_key_cmd).expect("commit failed");
        fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        assert!(blob.merkle_verifier.get().is_none());

        // Test out-of-bounds offset/length
        let oob_payload = sender.reserve_payload(8).expect("reserve_payload failed");
        let oob_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: u32::MAX - 4, // Malicious offset
            length: 8,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        oob_payload.commit(oob_cmd).expect("commit failed");
        fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        assert!(blob.merkle_verifier.get().is_none());

        // Test invalid leaf length (not a multiple of HASH_SIZE)
        let invalid_len_payload = sender.reserve_payload(10).expect("reserve_payload failed");
        let invalid_len_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: invalid_len_payload.offset(),
            length: 10,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        invalid_len_payload.commit(invalid_len_cmd).expect("commit failed");
        fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        assert!(blob.merkle_verifier.get().is_none());

        drop(_paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_supplies_pages() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(), // alignment of payload
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let test_payload = &env.blob_data[..TARGET_READ_AHEAD_SIZE];

        let mut payload =
            sender.reserve_payload(test_payload.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&test_payload);

        let cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: TEST_VMO_KEY,
            target_offset: 0,
            length: test_payload.len() as u32,
            offset: payload.offset(),
        }
        .into();
        payload.commit(cmd).expect("commit failed");

        let mut read_buf = vec![0u8; TARGET_READ_AHEAD_SIZE];
        paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo failed");
        assert_eq!(read_buf, test_payload);

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_corrupted() {
        // Verify that when a delivered chunk fails verification, client threads waiting
        // for data within that chunk receive `ZX_ERR_IO_DATA_INTEGRITY`.
        let blob_size = TARGET_READ_AHEAD_SIZE as u64;
        let env = TestEnv::new(blob_size).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Prepare a corrupted 128 KiB chunk (the entire blob data).
        let mut corrupted_data = env.blob_data.clone();
        corrupted_data[0] ^= 0xFF;

        let mut payload =
            sender.reserve_payload(corrupted_data.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&corrupted_data);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: corrupted_data.len() as u32,
            target_offset: 0,
        }
        .into();

        // Start client threads reading different pages within the delivery data chunk.
        // When verification fails, all waiting threads must fail with `IO_DATA_INTEGRITY`.
        let page_size = zx::system_get_page_size() as u64;
        let reader1 = spawn_reader_expect_error(
            &paged_vmo,
            0,
            page_size as usize,
            zx::Status::IO_DATA_INTEGRITY,
        );
        let reader2 = spawn_reader_expect_error(
            &paged_vmo,
            page_size,
            page_size as usize,
            zx::Status::IO_DATA_INTEGRITY,
        );

        // Wait for both client threads to fault and queue their page requests on the pager port.
        let mut ranges = [
            next_page_request(&env.pager_and_verifier.cache.port, TEST_VMO_KEY),
            next_page_request(&env.pager_and_verifier.cache.port, TEST_VMO_KEY),
        ];
        ranges.sort_by_key(|r| r.start);
        assert_eq!(ranges, [0..page_size, page_size..page_size * 2]);

        // Commit the corrupt chunk. Verification will fail, causing the blocked `vmo.read()`
        // calls for that chunk to return `IO_DATA_INTEGRITY`.
        payload.commit(raw_cmd).expect("commit failed");

        reader1.wait_and_verify().await;
        reader2.wait_and_verify().await;

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_corrupted_chunk_preserves_supplied_pages() {
        let read_alignment = TARGET_READ_AHEAD_SIZE;
        let blob_size = (read_alignment * 2) as u64;
        let env = TestEnv::new(blob_size).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: read_alignment as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let page_size = zx::system_get_page_size() as usize;

        // Chunk 1 test for successful page request.
        // Start a reader on page 0 and deliver the valid first chunk (0..read_alignment).
        let paged_vmo_clone1 =
            paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");
        let (tx1, rx1) = oneshot::channel();
        let expected_page0 = env.blob_data[..page_size].to_vec();
        let thread1 = std::thread::spawn(move || {
            let mut buf = vec![0u8; page_size];
            paged_vmo_clone1.read(&mut buf, 0).expect("read should succeed");
            assert_eq!(buf, expected_page0);
            let _ = tx1.send(());
        });
        env.wait_for_page_request(0..page_size as u64);

        let valid_chunk = &env.blob_data[..read_alignment];
        let mut payload =
            sender.reserve_payload(valid_chunk.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(valid_chunk);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: valid_chunk.len() as u32,
            target_offset: 0,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        rx1.await.expect("thread1 panicked or hung");
        thread1.join().expect("join failed");

        // Test for failed page requests on the subsequent chunk.
        let reader2 = spawn_reader_expect_error(
            &paged_vmo,
            read_alignment as u64,
            page_size,
            zx::Status::IO_DATA_INTEGRITY,
        );
        env.wait_for_page_request(read_alignment as u64..(read_alignment + page_size) as u64);

        // Deliver corrupted second chunk (read_alignment..read_alignment * 2).
        let mut corrupted_chunk = env.blob_data[read_alignment..].to_vec();
        corrupted_chunk[0] ^= 0xFF;

        let mut payload =
            sender.reserve_payload(corrupted_chunk.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&corrupted_chunk);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: corrupted_chunk.len() as u32,
            target_offset: read_alignment as u64,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        reader2.wait_and_verify().await;

        // Verify that the previously supplied page 0 remains intact and readable.
        let mut buf = vec![0u8; page_size];
        paged_vmo.read(&mut buf, 0).expect("previously supplied page 0 must still be readable");
        assert_eq!(buf, env.blob_data[..page_size]);

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_corrupted_multi_chunk_read() {
        let read_alignment = TARGET_READ_AHEAD_SIZE;
        let blob_size = (read_alignment * 3) as u64;
        let env = TestEnv::new(blob_size).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: read_alignment as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        fn deliver_chunk(
            sender: &mut SyncSender<RawDeliveryCommand>,
            data: &[u8],
            target_offset: u64,
        ) {
            let mut payload = sender.reserve_payload(data.len()).expect("reserve_payload failed");
            payload.data().copy_from_slice(data);
            let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
                key: TEST_VMO_KEY,
                offset: payload.offset(),
                length: data.len() as u32,
                target_offset,
            }
            .into();
            payload.commit(raw_cmd).expect("commit failed");
        }

        // A 384 KiB `vmo.read()` triggers a single page request spanning three chunks.
        // Chunk 1 (0..128 KiB) is valid, Chunk 2 (128..256 KiB) is corrupted, and Chunk 3
        // (256..384 KiB) is valid. Verify that `vmo.read()` fails with `IO_DATA_INTEGRITY`.
        let reader = spawn_reader_expect_error(
            &paged_vmo,
            0,
            blob_size as usize,
            zx::Status::IO_DATA_INTEGRITY,
        );
        env.wait_for_page_request(0..blob_size);

        // Deliver Chunk 1 (0..128 KiB) valid.
        deliver_chunk(&mut sender, &env.blob_data[..read_alignment], 0);

        // Wait for Chunk 1 to commit before queueing Chunk 2 so `UnverifiedPages::next_chunk`
        // does not coalesce Chunk 1 + Chunk 2 into a single failed verification batch.
        while blob.vmo.info().expect("vmo info failed").committed_bytes < read_alignment as u64 {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Deliver corrupted Chunk 2 (128..256 KiB) and valid Chunk 3 (256..384 KiB).
        // If Chunk 2's `fail_pages` arrives before the reader thread consumes Chunk 1's `ZX_OK`
        // wakeup, the kernel drops `IO_DATA_INTEGRITY` instead of overwriting `ZX_OK`.
        // Delivering Chunk 3 is required to close the initial `[0..384 KiB)` request; otherwise
        // the reader would re-wait on the still-open request forever instead of retrying Chunk 2.
        let mut corrupted_chunk2 = env.blob_data[read_alignment..read_alignment * 2].to_vec();
        corrupted_chunk2[0] ^= 0xFF;
        let valid_chunk3 = env.blob_data[read_alignment * 2..].to_vec();
        deliver_chunk(&mut sender, &corrupted_chunk2, read_alignment as u64);
        deliver_chunk(&mut sender, &valid_chunk3, (read_alignment * 2) as u64);

        // Act as a minimal block-driver pager loop (like `mapping::Files::run_pager_loop`).
        // When Chunk 2's error is dropped as above, the reader consumes Chunk 1's `ZX_OK`, sees
        // `[0..384 KiB)` closed, and emits a retry `ZX_PAGER_VMO_READ` starting at Chunk 2; this
        // loop answers that retry until `vmo.read()` finishes.
        let port = env
            .pager_and_verifier
            .cache
            .port
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("duplicate port handle failed");
        let responder = std::thread::spawn(move || {
            loop {
                let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
                match packet.contents() {
                    zx::PacketContents::User(_) => break,
                    zx::PacketContents::Pager(pager_packet)
                        if pager_packet.command() == ZX_PAGER_VMO_READ =>
                    {
                        assert_eq!(packet.key(), TEST_VMO_KEY);
                        let range = pager_packet.range();
                        assert!(
                            range == (read_alignment as u64..(read_alignment * 2) as u64)
                                || range == (read_alignment as u64..blob_size),
                            "unexpected retry page request range: {range:?}"
                        );
                        deliver_chunk(&mut sender, &corrupted_chunk2, read_alignment as u64);
                        if range.end > (read_alignment * 2) as u64 {
                            deliver_chunk(&mut sender, &valid_chunk3, (read_alignment * 2) as u64);
                        }
                    }
                    other => panic!("unexpected port packet: {other:?}"),
                }
            }
        });

        // The `vmo.read()` must fail with IO_DATA_INTEGRITY.
        reader.wait_and_verify().await;

        // Wake `responder` out of `port.wait` and join it before `drop(paged_vmo)`.
        env.pager_and_verifier
            .cache
            .port
            .queue(&zx::Packet::from_user_packet(0, 0, zx::UserPacket::default()))
            .expect("queue shutdown packet failed");
        responder.join().expect("responder thread panicked");

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_uninitialized() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Spawn reader thread to generate the initial page request.
        let reader = spawn_reader_expect_error(&paged_vmo, 0, 8192, zx::Status::BAD_STATE);
        env.wait_for_page_request(0..8192);

        // Intentionally push a Data chunk without sending RegisterBlob first
        let chunk = &env.blob_data[..8192];
        let mut payload = sender.reserve_payload(chunk.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(chunk);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: chunk.len() as u32,
            target_offset: 0,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        reader.wait_and_verify().await;

        drop(paged_vmo);
        env.teardown().await;
    }

    #[test_case(TARGET_READ_AHEAD_SIZE; "read_alignment_128k")]
    #[test_case(96 * 1024; "read_alignment_96k")]
    #[fuchsia::test]
    async fn test_delivery_data_multiple_chunks(read_alignment: usize) {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: read_alignment as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let expected_data = env.blob_data.clone();
        let paged_vmo_clone =
            paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");

        let (tx, rx) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; expected_data.len()];
            paged_vmo_clone.read(&mut buf, 0).expect("failed to read from paged vmo");
            assert_eq!(buf, expected_data);
            let _ = tx.send(());
        });

        // Push incrementally - chunks must be a multiple of the blob's read_alignment
        for (i, chunk) in env.blob_data.chunks(read_alignment).enumerate() {
            let mut payload = sender.reserve_payload(chunk.len()).expect("reserve_payload failed");
            payload.data().copy_from_slice(chunk);
            let raw_cmd: RawDeliveryCommand = DeliveryCommand::Data {
                key: TEST_VMO_KEY,
                offset: payload.offset(),
                length: chunk.len() as u32,
                target_offset: (i * read_alignment) as u64,
            }
            .into();
            payload.commit(raw_cmd).expect("commit failed");
        }

        rx.await.expect("reading thread panicked or hung");
        thread.join().expect("join failed");

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_delivery_data_unaligned_blob_size() {
        let data_size = (TARGET_READ_AHEAD_SIZE + 1024) as u64; // Blob with unaligned size
        let env = TestEnv::new(data_size).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("Failed to create VMO");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(), // alignment of payload
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let raw_cmd: RawDeliveryCommand = DeliveryCommand::RegisterBlob {
            key: TEST_VMO_KEY,
            offset: payload.offset(),
            length: env.valid_leaves.len() as u32,
            read_alignment: TARGET_READ_AHEAD_SIZE as u32,
        }
        .into();
        payload.commit(raw_cmd).expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let test_payload = env.blob_data.clone();
        assert_eq!(test_payload.len(), data_size as usize);

        let chunk1 = &test_payload[..TARGET_READ_AHEAD_SIZE];
        let mut payload1 = sender.reserve_payload(chunk1.len()).expect("reserve_payload failed");
        payload1.data().copy_from_slice(chunk1);
        let off1 = payload1.offset();
        payload1
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk1.len() as u32,
                    offset: off1,
                }
                .into(),
            )
            .expect("commit failed");

        let chunk2 = &test_payload[TARGET_READ_AHEAD_SIZE..];
        let chunk2_len_aligned = page_size().align_up(chunk2.len() as u64).unwrap() as usize;
        let mut payload2 =
            sender.reserve_payload(chunk2_len_aligned).expect("reserve_payload failed");
        let payload2_data = payload2.data();
        payload2_data.subslice_mut(0..chunk2.len()).copy_from_slice(chunk2);
        payload2_data.subslice_mut(chunk2.len()..chunk2_len_aligned).fill(0);

        let off2 = payload2.offset();
        payload2
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: TARGET_READ_AHEAD_SIZE as u64,
                    length: chunk2_len_aligned as u32,
                    offset: off2,
                }
                .into(),
            )
            .expect("commit failed");

        let mut read_buf = vec![0u8; data_size as usize];
        paged_vmo.read(&mut read_buf, 0).expect("read paged_vmo failed");
        assert_eq!(read_buf, test_payload);

        // Round the unaligned data size to the next page boundary
        let out_of_bounds_offset = page_size().align_up(data_size).unwrap();
        // Attempt to read from an out of bounds offset
        let mut read_buf = vec![0u8; 1];
        let res = paged_vmo.read(&mut read_buf, out_of_bounds_offset);
        assert_eq!(res, Err(zx::Status::OUT_OF_RANGE));

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_open_child_session() {
        let mut env =
            TestEnv::new_with_data_and_capacity(vec![0x55u8; 8192], DEFAULT_CACHE_CAPACITY).await;
        let unknown_hash: [u8; 32] = [0x99; 32];

        // Unknown blob should return NOT_FOUND.
        let (_client, server) = fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
        assert_eq!(
            env.pager_and_verifier.open_child_session(&unknown_hash, server),
            Err(zx::Status::NOT_FOUND)
        );

        // Open the blob first via create_vmo.
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let (client_proxy, server) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier
            .open_child_session(&env.valid_root, server)
            .expect("open_child_session failed");
        let child_rx = env.take_child_rx().await;

        // Invalid extent cases must be rejected with `ZX_ERR_INVALID_ARGS` before creating a VMO:
        // shorter than `size`, unaligned, zero-length, overflow, or out of parent blob bounds.
        let bad_cases: &[(u64, &[fmapping::FileExtent])] = &[
            (
                8192,
                &[fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 4096 })],
            ),
            (
                4096,
                &[fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 100, length: 4096 })],
            ),
            (4096, &[fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 0 })]),
            (4096, &[fmapping::FileExtent::SparseLength(0)]),
            (
                4096,
                &[
                    fmapping::FileExtent::SparseLength(u64::MAX - 4095),
                    fmapping::FileExtent::SparseLength(8192),
                ],
            ),
            (
                4096,
                &[fmapping::FileExtent::Block(fmapping::BlockExtent {
                    offset: 8192,
                    length: 4096,
                })],
            ),
            (500, &[fmapping::FileExtent::InlineTailOffset(8192 - 499)]),
        ];
        for &(bad_size, bad_extents) in bad_cases {
            assert_eq!(
                client_proxy.create_vmo(bad_size, bad_extents).await.unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
        }

        // Oversized child VMOs must be rejected before creating a VMO or allocating a bitvec.
        for oversized in [MAX_CHILD_VMO_SIZE + 1, u64::MAX] {
            assert_eq!(
                client_proxy
                    .create_vmo(oversized, &[])
                    .await
                    .expect("oversized create_vmo fidl failed"),
                Err(zx::Status::OUT_OF_RANGE.into_raw()),
            );
        }

        // Also unit-test unaligned `parent_len` bounds directly on `decode_file_extents`.
        let block_8k =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 8192 })];
        assert!(decode_file_extents(5000, 6000, &block_8k).is_ok());
        assert_eq!(decode_file_extents(6500, 6000, &block_8k), Err(zx::Status::INVALID_ARGS));

        let extents =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 4096, length: 4096 })];
        let (child_key, child_vmo) = client_proxy
            .create_vmo(4096, &extents)
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo returned error");
        assert!(env.pager_and_verifier.cache.get_child_vmo(child_key).is_some());
        assert!(!child_vmo.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        expect_child_mappings(
            &child_rx,
            child_key,
            TEST_VMO_KEY,
            4096,
            &mapping::Extents::try_new([mapping::Extent::new(0..4096, Some(4096))], 0).unwrap(),
        );

        // `InlineTailOffset` in the last block of the parent blob (`7692 + 500 == 8192`) succeeds
        // and encodes `DeviceExtent::InlineTail`.
        let tail_extents = [fmapping::FileExtent::InlineTailOffset(7692)];
        let (tail_key, _tail_vmo) = client_proxy
            .create_vmo(500, &tail_extents)
            .await
            .expect("create_vmo inline tail fidl failed")
            .expect("create_vmo inline tail returned error");
        expect_child_mappings(
            &child_rx,
            tail_key,
            TEST_VMO_KEY,
            500,
            &mapping::Extents::try_new(
                [mapping::Extent::try_new(0..4096, mapping::DeviceExtent::InlineTail(7692))
                    .unwrap()],
                0,
            )
            .unwrap(),
        );

        client_proxy.close_vmo(child_key).expect("close_vmo fidl failed");
        client_proxy.close_vmo(tail_key).expect("close_vmo tail fidl failed");
        for expected in [child_key, tail_key] {
            assert_eq!(claim_close_blob(&child_rx).await, expected);
        }
        assert!(env.pager_and_verifier.cache.get_child_vmo(child_key).is_none());
        assert!(env.pager_and_verifier.cache.get_child_vmo(tail_key).is_none());
        drop(client_proxy);
        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_deliver_child_pages() {
        let env = TestEnv::new(32 * 1024).await;
        let _parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Register parent blob with 32 KiB verification alignment.
        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let off = payload.offset();
        payload
            .commit(
                DeliveryCommand::RegisterBlob {
                    key: TEST_VMO_KEY,
                    offset: off,
                    length: env.valid_leaves.len() as u32,
                    read_alignment: 32 * 1024,
                }
                .into(),
            )
            .expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let child_port = zx::Port::create();
        let child_key = 77u64;
        let child_vmo = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, 100)
            .unwrap();
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            100,
        );

        let mut payload = sender.reserve_payload(32 * 1024).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.blob_data);
        let off = payload.offset();
        payload
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: off,
                    length: 32 * 1024,
                    child_key,
                    child_target_offset: 0,
                    in_chunk_offset: 4096,
                    child_length: 4096,
                }
                .into(),
            )
            .expect("commit failed");

        let mut buf = vec![0u8; 4096];
        child_vmo.read(&mut buf, 0).expect("read child_vmo");
        assert_eq!(&buf[..100], &[0x42u8; 100]);
        assert_eq!(&buf[100..], &[0u8; 3996]);

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_deliver_child_inline_tail_from_parent_vmo() {
        let env = TestEnv::new(32 * 1024).await;
        let _parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Register parent blob with 32 KiB verification alignment.
        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let off = payload.offset();
        payload
            .commit(
                DeliveryCommand::RegisterBlob {
                    key: TEST_VMO_KEY,
                    offset: off,
                    length: env.valid_leaves.len() as u32,
                    read_alignment: 32 * 1024,
                }
                .into(),
            )
            .expect("commit failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Register a child VMO with size 100 bytes (inline tail at offset 4096 + 500 in parent).
        let child_key = 77u64;
        let child_port = zx::Port::create();
        let child_vmo = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, 100)
            .unwrap();
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            100,
        );

        // Push ChildInlineTail BEFORE the parent VMO page is populated!
        // This verifies that `ChildInlineTail` pops the FIFO message first and does not deadlock
        // when `cached_blob.vmo.read(...)` blocks waiting for a subsequent `DeliveryCommand::Data`.
        sender
            .reserve_payload(0)
            .expect("reserve_payload failed")
            .commit(
                DeliveryCommand::ChildInlineTail {
                    parent_byte_offset: 4096 + 500,
                    child_key,
                    child_target_offset: 0,
                    tail_length: 100,
                }
                .into(),
            )
            .expect("commit failed");

        // Now deliver the parent blob's 32 KiB data chunk via `DeliveryCommand::Data`.
        let mut payload = sender.reserve_payload(32 * 1024).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.blob_data);
        let off = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    offset: off,
                    length: 32 * 1024,
                }
                .into(),
            )
            .expect("commit failed");

        let mut buf = vec![0u8; 4096];
        child_vmo.read(&mut buf, 0).expect("read child_vmo");
        assert_eq!(&buf[..100], &[0x42u8; 100]);
        assert_eq!(&buf[100..], &[0u8; 3996]);

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_get_file_mapper_handler() {
        let env =
            TestEnv::new_with_data_and_capacity(vec![0x66u8; 8192], DEFAULT_CACHE_CAPACITY).await;
        let hash = env.valid_root;
        let vmo = env.pager_and_verifier.create_vmo(&hash).await.expect("create_vmo failed");

        let scope = vfs::execution_scope::ExecutionScope::new();
        let (file_mapper, file_mapper_server) =
            fidl::endpoints::create_proxy::<fmapping::FileMapperMarker>();
        fidl_fuchsia_io::Flags::PROTOCOL_SERVICE
            .to_object_request(file_mapper_server.into_channel())
            .handle(|object_request| {
                vfs::service::serve(
                    env.pager_and_verifier.get_file_mapper_handler(scope.clone()),
                    scope.clone(),
                    &fidl_fuchsia_io::Flags::PROTOCOL_SERVICE,
                    object_request,
                )
            });

        // 1. Unregistered token returns NOT_FOUND.
        let unregistered_token = zx::Event::create();
        let (_client, server) = fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
        assert_eq!(
            file_mapper.open_session(unregistered_token, server).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );

        // 2. Non-readable VmoBlob connection returns ACCESS_DENIED.
        let vmo_blob =
            vmo_blob::VmoBlob::new(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), hash);
        let (no_read_proxy, no_read_server) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_io::FileMarker>();
        let no_read_flags = fidl_fuchsia_io::Flags::PROTOCOL_FILE;
        let scope_clone = scope.clone();
        let vmo_blob_clone = vmo_blob.clone();
        scope.spawn(no_read_flags.to_object_request(no_read_server).handle_async(
            async move |object_request| {
                object_request
                    .create_connection::<StreamIoConnection<_>, _>(
                        scope_clone,
                        vmo_blob_clone,
                        no_read_flags,
                    )
                    .await
            },
        ));
        let no_read_token = zx::Event::from(
            no_read_proxy.get_token().await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
        );
        let (_client, server) = fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
        assert_eq!(
            file_mapper.open_session(no_read_token, server).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        // 3. Non-VmoBlob file connection returns INVALID_ARGS.
        let other_file = vfs::file::vmo::read_only(b"not a vmo blob");
        let (other_proxy, other_server) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_io::FileMarker>();
        fidl_fuchsia_io::PERM_READABLE.to_object_request(other_server).handle(|object_request| {
            vfs::file::serve(
                other_file,
                scope.clone(),
                &fidl_fuchsia_io::PERM_READABLE,
                object_request,
            )
        });
        let other_token = zx::Event::from(
            other_proxy.get_token().await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
        );
        let (_client, server) = fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
        assert_eq!(
            file_mapper.open_session(other_token, server).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );

        // 4. Readable VmoBlob connection succeeds and opens a FileSession wired to `TEST_VMO_KEY`.
        let (read_proxy, read_server) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_io::FileMarker>();
        let read_flags = fidl_fuchsia_io::PERM_READABLE;
        let scope_clone = scope.clone();
        scope.spawn(read_flags.to_object_request(read_server).handle_async(
            async move |object_request| {
                object_request
                    .create_connection::<StreamIoConnection<_>, _>(
                        scope_clone,
                        vmo_blob,
                        read_flags,
                    )
                    .await
            },
        ));
        let valid_token = zx::Event::from(
            read_proxy.get_token().await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
        );
        let (client_proxy, server) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        file_mapper
            .open_session(valid_token, server)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("open_session should succeed");

        let extents =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 4096 })];
        let (child_key, _child_vmo) = client_proxy
            .create_vmo(4096, &extents)
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo returned error");
        assert_eq!(
            env.pager_and_verifier.cache.get_child_vmo(child_key).unwrap().parent_key,
            TEST_VMO_KEY
        );

        drop((client_proxy, read_proxy, other_proxy, no_read_proxy, file_mapper, vmo));
        scope.shutdown();
        scope.wait().await;
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_cache_control_handler_evicts_unreferenced_blobs() {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (opened_tx, mut opened_rx) = mpsc::unbounded();
        let (closed_tx, mut closed_rx) = mpsc::unbounded();

        let _mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { key, identifier, responder } => {
                            opened_tx.unbounded_send((key, identifier)).unwrap();
                            responder.send(Ok(8192)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            closed_tx.unbounded_send(key).unwrap();
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let _mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { session, responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
                let mut session_stream = session.into_stream();
                while let Some(_request) = session_stream.try_next().await.expect("try_next failed")
                {
                }
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );

        let scope = vfs::execution_scope::ExecutionScope::new();
        let (cache_control, cache_control_server) =
            fidl::endpoints::create_proxy::<fcache::CacheControlMarker>();
        fidl_fuchsia_io::Flags::PROTOCOL_SERVICE
            .to_object_request(cache_control_server.into_channel())
            .handle(|object_request| {
                vfs::service::serve(
                    pager_and_verifier.get_cache_control_handler(),
                    scope.clone(),
                    &fidl_fuchsia_io::Flags::PROTOCOL_SERVICE,
                    object_request,
                )
            });

        let unreferenced_hash: [u8; 32] = [0x11; 32];
        let referenced_hash: [u8; 32] = [0x22; 32];

        // Open and drop `unreferenced_hash`; it should stay in the LRU cache until ClearCaches.
        let unreferenced_vmo =
            pager_and_verifier.create_vmo(&unreferenced_hash).await.expect("create_vmo failed");
        let (unreferenced_key, _) = opened_rx.next().await.expect("missing Open for unreferenced");
        let unreferenced_koid = unreferenced_vmo.info().expect("vmo info failed").parent_koid;
        drop(unreferenced_vmo);

        let cached_vmo =
            pager_and_verifier.create_vmo(&unreferenced_hash).await.expect("create_vmo failed");
        assert_eq!(
            cached_vmo.info().expect("cached_vmo info failed").parent_koid,
            unreferenced_koid
        );
        drop(cached_vmo);

        // Keep `referenced_hash` open across ClearCaches.
        let referenced_vmo =
            pager_and_verifier.create_vmo(&referenced_hash).await.expect("create_vmo failed");
        let (_referenced_key, _) = opened_rx.next().await.expect("missing Open for referenced");
        let referenced_koid = referenced_vmo.info().expect("vmo info failed").parent_koid;

        cache_control
            .clear_caches()
            .await
            .expect("clear_caches fidl failed")
            .map_err(zx::Status::err_from_raw)
            .expect("clear_caches failed");

        // Evicting `unreferenced_hash` must have awaited closing its mapping session key before
        // `ClearCaches` replied.
        assert_eq!(closed_rx.try_recv().expect("missing Close for unreferenced"), unreferenced_key);
        assert!(closed_rx.try_recv().is_err());

        // `referenced_hash` must remain cached with the same parent VMO.
        let referenced_vmo_2 =
            pager_and_verifier.create_vmo(&referenced_hash).await.expect("create_vmo failed");
        assert_eq!(
            referenced_vmo_2.info().expect("referenced_vmo_2 info failed").parent_koid,
            referenced_koid
        );

        // Re-opening `unreferenced_hash` opens a fresh mapping and creates a new parent VMO.
        let unreferenced_vmo_2 =
            pager_and_verifier.create_vmo(&unreferenced_hash).await.expect("create_vmo failed");
        let (reopened_key, _) = opened_rx.next().await.expect("missing re-Open for unreferenced");
        assert_ne!(reopened_key, unreferenced_key);
        assert_ne!(
            unreferenced_vmo_2.info().expect("unreferenced_vmo_2 info failed").parent_koid,
            unreferenced_koid
        );

        drop(referenced_vmo);
        drop(referenced_vmo_2);
        drop(unreferenced_vmo_2);
    }

    #[fuchsia::test]
    async fn test_multiple_child_sessions_same_parent_blob() {
        let blob_size = 32 * 1024usize;
        let mut blob_data = vec![0u8; blob_size];
        blob_data[4096..8192].fill(0xAA);
        blob_data[8192..12288].fill(0xBB);
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let hash: [u8; 32] = root.into();
        let mut valid_leaves = Vec::new();
        for leaf in &leaf_hashes {
            valid_leaves.extend_from_slice(leaf.as_bytes());
        }

        let mut blob_data2 = vec![0u8; blob_size];
        blob_data2[0..4096].fill(0xCC);
        let (root2, leaf_hashes2) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data2);
        let hash2: [u8; 32] = root2.into();
        let mut valid_leaves2 = Vec::new();
        for leaf in &leaf_hashes2 {
            valid_leaves2.extend_from_slice(leaf.as_bytes());
        }

        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let _mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");

                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(blob_size as u64)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { responder, .. } => {
                            responder.send(Ok(())).expect("send failed");
                        }
                        _ => {}
                    }
                }
            }
        });

        let (tx_delivery, rx_delivery) = oneshot::channel();
        let (child_port_tx, child_port_rx) = oneshot::channel();
        let _mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession {
                session,
                delivery_queue,
                responder,
                ..
            }) = mapper_stream.try_next().await.expect("try_next failed")
            {
                tx_delivery.send(delivery_queue).expect("send failed");
                responder.send(Ok(())).expect("send failed");
                let mut session_stream = session.into_stream();
                if let Some(fblock::MapperSessionRequest::OpenChildSession {
                    session: _child_session,
                    options,
                    ..
                }) = session_stream.try_next().await.expect("try_next failed")
                {
                    assert_eq!(options.parent_key, None);
                    child_port_tx
                        .send(options.port.expect("child port missing"))
                        .expect("send child_port failed");
                    futures::future::pending::<()>().await;
                }
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );
        let delivery_vmo =
            rx_delivery.await.expect("rx_delivery wait failed").expect("delivery_vmo was None");
        let _parent_vmo = pager_and_verifier.create_vmo(&hash).await.expect("create_vmo failed");
        let _parent_vmo2 =
            pager_and_verifier.create_vmo(&hash2).await.expect("create_vmo 2 failed");
        let parent_key_2 = TEST_VMO_KEY + 1;

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo,
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        for (key, leaves) in [(TEST_VMO_KEY, &valid_leaves), (parent_key_2, &valid_leaves2)] {
            let mut payload = sender.reserve_payload(leaves.len()).expect("reserve_payload failed");
            payload.data().copy_from_slice(leaves);
            let off = payload.offset();
            payload
                .commit(
                    DeliveryCommand::RegisterBlob {
                        key,
                        offset: off,
                        length: leaves.len() as u32,
                        read_alignment: blob_size as u32,
                    }
                    .into(),
                )
                .expect("commit failed");
            let blob = pager_and_verifier.cache.get_by_key(key).expect("get_by_key failed");
            while blob.merkle_verifier.get().is_none() {
                fasync::Timer::new(std::time::Duration::from_millis(5)).await;
            }
        }

        // Open two FileSessions on `hash` and a third FileSession on distinct `hash2`; all three
        // share the single `OpenChildSession` and `child_port`.
        let (session1_proxy, session1_server) =
            fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        pager_and_verifier
            .open_child_session(&hash, session1_server)
            .expect("open_child_session 1 failed");
        let shared_child_port = child_port_rx.await.expect("shared_child_port missing");

        let (session2_proxy, session2_server) =
            fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        pager_and_verifier
            .open_child_session(&hash, session2_server)
            .expect("open_child_session 2 failed");

        let (session3_proxy, session3_server) =
            fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        pager_and_verifier
            .open_child_session(&hash2, session3_server)
            .expect("open_child_session 3 failed");

        // Create VMOs across all three child sessions; each receives a globally unique `child_key`
        // bound to its own session's `parent_key`.
        let extents1 =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 4096, length: 4096 })];
        let extents2 =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 8192, length: 4096 })];
        let extents3 =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 4096 })];
        let (child_key1, vmo1) = session1_proxy
            .create_vmo(4096, &extents1)
            .await
            .expect("session1 create_vmo fidl failed")
            .expect("session1 create_vmo failed");
        let (child_key2, vmo2) = session2_proxy
            .create_vmo(4096, &extents2)
            .await
            .expect("session2 create_vmo fidl failed")
            .expect("session2 create_vmo failed");
        let (child_key3, vmo3) = session3_proxy
            .create_vmo(4096, &extents3)
            .await
            .expect("session3 create_vmo fidl failed")
            .expect("session3 create_vmo failed");
        assert_ne!(child_key1, child_key2);
        assert_ne!(child_key2, child_key3);

        // Supply slices from `blob_data` to `vmo1`/`vmo2` and from `blob_data2` to `vmo3`.
        for (src, child_key, in_chunk_offset) in [
            (&blob_data, child_key1, 4096u32),
            (&blob_data, child_key2, 8192u32),
            (&blob_data2, child_key3, 0u32),
        ] {
            send_child_data(&mut sender, src, child_key, 0, in_chunk_offset, 4096);
        }

        let mut buf1 = vec![0u8; 4096];
        vmo1.read(&mut buf1, 0).expect("vmo1 read failed");
        assert_eq!(buf1, vec![0xAAu8; 4096]);

        let mut buf2 = vec![0u8; 4096];
        vmo2.read(&mut buf2, 0).expect("vmo2 read failed");
        assert_eq!(buf2, vec![0xBBu8; 4096]);

        let mut buf3 = vec![0u8; 4096];
        vmo3.read(&mut buf3, 0).expect("vmo3 read failed");
        assert_eq!(buf3, vec![0xCCu8; 4096]);

        // Session 2 cannot close session 1's VMO (`CloseVmo` isolation check).
        session2_proxy.close_vmo(child_key1).expect("close_vmo failed");

        // Closing session 2's own VMO and dropping the client handle closes the last VMO handle,
        // emitting `ZX_PAGER_VMO_COMPLETE` on `shared_child_port`.
        drop(vmo2);
        session2_proxy.close_vmo(child_key2).expect("close_vmo failed");
        while pager_and_verifier.cache.get_child_vmo(child_key2).is_some() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert!(pager_and_verifier.cache.get_child_vmo(child_key1).is_some());
        let complete_packet =
            shared_child_port.wait(zx::MonotonicInstant::INFINITE).expect("wait complete packet");
        assert_eq!(complete_packet.key(), child_key2);
        let zx::PacketContents::Pager(pager_packet) = complete_packet.contents() else {
            panic!("expected pager packet on VMO close");
        };
        assert_eq!(pager_packet.command(), ZX_PAGER_VMO_COMPLETE);

        // Sparse ChildData (`length == 0`) supplies zero-filled pages at page 1 of `vmo1`.
        let sparse_extents = [
            fmapping::FileExtent::SparseLength(4096),
            fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 4096, length: 4096 }),
        ];
        let (child_key_sparse, vmo_sparse) = session1_proxy
            .create_vmo(8192, &sparse_extents)
            .await
            .expect("create_vmo fidl failed")
            .expect("create_vmo failed");
        sender
            .push(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: 0,
                    length: 0,
                    child_key: child_key_sparse,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: 4096,
                }
                .into(),
            )
            .expect("push sparse ChildData failed");
        let mut sparse_buf = vec![0xFFu8; 4096];
        vmo_sparse.read(&mut sparse_buf, 0).expect("vmo_sparse page 0 read failed");
        assert_eq!(sparse_buf, vec![0u8; 4096]);

        // Corrupted parent payload in `ChildData` fails the child VMO pager request with
        // `zx::Status::IO_DATA_INTEGRITY`.
        let mut bad_payload = sender.reserve_payload(blob_size).expect("reserve_payload failed");
        let mut corrupted = blob_data.clone();
        corrupted[4096] ^= 0xFF;
        bad_payload.data().copy_from_slice(&corrupted);
        let bad_off = bad_payload.offset();
        let reader =
            spawn_reader_expect_error(&vmo_sparse, 4096, 4096, zx::Status::IO_DATA_INTEGRITY);
        wait_for_page_request(&shared_child_port, child_key_sparse, 4096..8192);
        bad_payload
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: bad_off,
                    length: blob_size as u32,
                    child_key: child_key_sparse,
                    child_target_offset: 4096,
                    in_chunk_offset: 4096,
                    child_length: 4096,
                }
                .into(),
            )
            .expect("commit corrupted ChildData failed");
        reader.wait_and_verify().await;
    }

    #[fuchsia::test]
    async fn test_oversized_payload_clamps_merkle_blocks_and_checks_zero_tail() {
        #[repr(align(16))]
        struct AlignedBuf([u8; 4096]);

        let mut aligned = AlignedBuf([0u8; 4096]);
        assert!(is_zeroed(PtrByteSlice::from(&aligned.0[..])));
        assert!(is_zeroed(PtrByteSlice::from(&aligned.0[1..4095])));
        aligned.0[4094] = 1;
        assert!(!is_zeroed(PtrByteSlice::from(&aligned.0[..])));
        assert!(!is_zeroed(PtrByteSlice::from(&aligned.0[1..4095])));

        // Single-block 5,000-byte parent blob (`next_multiple_of(BLOCK_SIZE) == 8192`) delivered in
        // a 16 KiB page-aligned payload.
        let env = TestEnv::new(5000).await;
        let _parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let page_size = zx::system_get_page_size() as usize;
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let mut reg_payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        reg_payload.data().copy_from_slice(&env.valid_leaves);
        let reg_off = reg_payload.offset();
        reg_payload
            .commit(
                DeliveryCommand::RegisterBlob {
                    key: TEST_VMO_KEY,
                    offset: reg_off,
                    length: env.valid_leaves.len() as u32,
                    read_alignment: 16 * 1024,
                }
                .into(),
            )
            .expect("commit RegisterBlob failed");

        let blob =
            env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).expect("get_by_key failed");
        while blob.merkle_verifier.get().is_none() {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        let child_port = zx::Port::create();
        let child_key_ok = 88u64;
        let child_vmo_ok = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key_ok, 100)
            .unwrap();
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key_ok,
            child_vmo_ok.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            100,
        );

        let payload_len = std::cmp::max(16 * 1024, page_size);
        let mut clean_buf = vec![0u8; payload_len];
        clean_buf[..env.blob_data.len()].copy_from_slice(&env.blob_data);
        let mut payload_ok = sender.reserve_payload(payload_len).expect("reserve_payload failed");
        payload_ok.data().copy_from_slice(&clean_buf);
        let off_ok = payload_ok.offset();
        payload_ok
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: off_ok,
                    length: payload_len as u32,
                    child_key: child_key_ok,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page_size as u32,
                }
                .into(),
            )
            .expect("commit clean ChildData failed");

        let mut read_buf = vec![0u8; page_size];
        child_vmo_ok.read(&mut read_buf, 0).expect("read child_vmo_ok failed");
        assert_eq!(&read_buf[..100], &env.blob_data[..100]);
        assert_eq!(&read_buf[100..], &vec![0u8; page_size - 100][..]);

        // Non-zero byte beyond `BLOCK_SIZE` (8 KiB) in the 16 KiB parent payload must fail with
        // `IO_DATA_INTEGRITY`.
        let child_key_bad = 89u64;
        let child_vmo_bad = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key_bad, 100)
            .unwrap();
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key_bad,
            child_vmo_bad.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            100,
        );

        let reader =
            spawn_reader_expect_error(&child_vmo_bad, 0, page_size, zx::Status::IO_DATA_INTEGRITY);
        wait_for_page_request(&child_port, child_key_bad, 0..page_size as u64);

        let mut dirty_buf = clean_buf;
        dirty_buf[payload_len - 1] = 0x5A;
        let mut payload_bad = sender.reserve_payload(payload_len).expect("reserve_payload failed");
        payload_bad.data().copy_from_slice(&dirty_buf);
        let off_bad = payload_bad.offset();
        payload_bad
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: off_bad,
                    length: payload_len as u32,
                    child_key: child_key_bad,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page_size as u32,
                }
                .into(),
            )
            .expect("commit dirty ChildData failed");
        reader.wait_and_verify().await;

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_coalesced_data_and_child_data_continuations() {
        let blob_size = 128 * 1024usize;
        let chunk_size = 32 * 1024usize;
        let page_size = zx::system_get_page_size() as usize;
        let blob_data: Vec<u8> =
            (0..blob_size).map(|i| ((i / page_size) as u8).wrapping_add(1)).collect();
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let valid_root: [u8; 32] = root.into();
        let valid_leaves: Vec<u8> =
            leaf_hashes.iter().flat_map(|hash| hash.as_bytes().iter().copied()).collect();

        let (mapping_session, mut session_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingSessionMarker>();
        let scope = fasync::Scope::new();
        scope.spawn(async move {
            while let Some(request) = session_stream.try_next().await.expect("try_next failed") {
                match request {
                    fmapping::MappingSessionRequest::Open { key, identifier, responder } => {
                        assert_eq!(key, TEST_VMO_KEY);
                        assert_eq!(identifier, valid_root);
                        responder.send(Ok(blob_size as u64)).expect("send failed");
                    }
                    fmapping::MappingSessionRequest::Close { responder, .. } => {
                        responder.send(Ok(())).expect("send failed");
                    }
                    _ => {}
                }
            }
        });

        // Drive `Cache` directly via `vmo_fifo::Receiver` without spawning background
        // `DeliveryQueueProcessor` worker threads so continuation prefixes committed in a loop are
        // deterministically coalesced into a single delivery call.
        let delivery_vmo = zx::Vmo::create(mapping::DELIVERY_VMO_SIZE).unwrap();
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();

        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let (mapper_session, _mapper_server) =
            fidl::endpoints::create_proxy::<fblock::MapperSessionMarker>();
        let cache = Arc::new(Cache::new(
            mapping_session,
            mapper_session,
            pager,
            port,
            delivery_vmo,
            scope.to_handle(),
            0,
            PageFaultCounter::new().expect("PageFaultCounter::new failed"),
        ));

        let paged_vmo = cache.open_vmo(&valid_root).await.expect("open_vmo failed");
        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&valid_leaves[..]), chunk_size)
            .expect("register_blob failed");

        let register_child_vmo = |port: &zx::Port, child_key: u64, logical_len: u64| {
            let vmo = cache
                .pager
                .create_vmo(zx::VmoOptions::empty(), port, child_key, logical_len)
                .unwrap();
            cache.register_child_vmo(
                TEST_VMO_KEY,
                child_key,
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                logical_len,
            );
            vmo
        };

        let deliver_next_child = || -> Result<(), Error> {
            let msg = receiver.claim().unwrap();
            let DeliveryCommand::ChildData {
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            } = DeliveryCommand::try_from(*msg).unwrap()
            else {
                panic!("expected ChildData command");
            };
            cache.deliver_child_pages(delivery::ChildData::new(
                msg,
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            ))
        };

        // 1. Reserve a single 128 KiB payload and commit 4 contiguous 32 KiB `Data` prefixes.
        let mut buf = sender.reserve_payload(blob_size).unwrap();
        buf.data().copy_from_slice(&blob_data);
        for i in 0..4 {
            let offset = buf.offset();
            buf.commit_prefix(
                chunk_size,
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: (i * chunk_size) as u64,
                    length: chunk_size as u32,
                    offset,
                }
                .into(),
            )
            .unwrap();
        }
        drop(buf);

        let msg = receiver.claim().unwrap();
        let DeliveryCommand::Data { key, target_offset, length, offset } =
            DeliveryCommand::try_from(*msg).unwrap()
        else {
            panic!("expected Data command");
        };
        cache
            .deliver_pages(UnverifiedPages::new(msg, key, target_offset, offset, length).unwrap())
            .expect("deliver_pages failed");
        assert!(receiver.is_empty());

        let mut read_buf = vec![0u8; blob_size];
        paged_vmo.read(&mut read_buf, 0).expect("read coalesced parent VMO");
        assert_eq!(read_buf, blob_data);

        // 2. Register a child VMO starting at page 1 (offset 4096) of the parent blob, spanning
        // two contiguous 32 KiB parent chunks with zero-padding beyond `child_logical_len`.
        let child_port = zx::Port::create();
        let child_logical_len = (28 * 1024 + 28 * 1024 + 100) as u64;
        let child_aligned_len = 28 * 1024 + 32 * 1024;
        let child_vmo = register_child_vmo(&child_port, 88, child_logical_len);

        let mut child_buf = sender.reserve_payload(2 * chunk_size).unwrap();
        child_buf.data().copy_from_slice(&blob_data[..2 * chunk_size]);
        for (parent_off, child_off, in_chunk, child_len) in
            [(0, 0, 4096, 28 * 1024), (chunk_size as u64, (28 * 1024) as u64, 0, chunk_size as u32)]
        {
            let offset = child_buf.offset();
            child_buf
                .commit_prefix(
                    chunk_size,
                    DeliveryCommand::ChildData {
                        parent_offset: parent_off,
                        offset,
                        length: chunk_size as u32,
                        child_key: 88,
                        child_target_offset: child_off,
                        in_chunk_offset: in_chunk,
                        child_length: child_len,
                    }
                    .into(),
                )
                .unwrap();
        }
        drop(child_buf);

        deliver_next_child().expect("deliver_child_pages failed");
        assert!(receiver.is_empty());

        let mut child_read = vec![0u8; child_aligned_len];
        child_vmo.read(&mut child_read, 0).expect("read coalesced child VMO");
        assert_eq!(
            &child_read[..child_logical_len as usize],
            &blob_data[4096..4096 + child_logical_len as usize]
        );
        assert!(child_read[child_logical_len as usize..].iter().all(|&b| b == 0));

        // 3. Corrupting the second continuation chunk of a coalesced `ChildData` delivery must fail
        // the pager request with `zx::Status::IO_DATA_INTEGRITY` without supplying the first chunk.
        let corrupt_vmo = register_child_vmo(&child_port, 89, (2 * chunk_size) as u64);
        let reader = spawn_reader_expect_error(
            &corrupt_vmo,
            0,
            2 * chunk_size,
            zx::Status::IO_DATA_INTEGRITY,
        );
        wait_for_page_request(&child_port, 89, 0..(2 * chunk_size) as u64);

        let mut bad_buf = sender.reserve_payload(2 * chunk_size).unwrap();
        let mut bad_bytes = blob_data[..2 * chunk_size].to_vec();
        bad_bytes[chunk_size + 128] ^= 0xFF;
        bad_buf.data().copy_from_slice(&bad_bytes);
        for i in 0..2 {
            let offset = bad_buf.offset();
            bad_buf
                .commit_prefix(
                    chunk_size,
                    DeliveryCommand::ChildData {
                        parent_offset: (i * chunk_size) as u64,
                        offset,
                        length: chunk_size as u32,
                        child_key: 89,
                        child_target_offset: (i * chunk_size) as u64,
                        in_chunk_offset: 0,
                        child_length: chunk_size as u32,
                    }
                    .into(),
                )
                .unwrap();
        }
        drop(bad_buf);

        assert!(deliver_next_child().is_err());
        assert!(receiver.is_empty());
        reader.wait_and_verify().await;
        assert_eq!(corrupt_vmo.info().unwrap().committed_bytes, 0);

        drop(paged_vmo);
        drop(cache);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_expired_keys_silently_ignored_after_close_or_eviction() {
        fn claim_cmd<'a>(
            sender: &mut SyncSender<RawDeliveryCommand>,
            receiver: &'a vmo_fifo::Receiver<RawDeliveryCommand>,
            page_size: usize,
            make_cmd: impl FnOnce(u32) -> DeliveryCommand,
        ) -> (u32, vmo_fifo::Message<'a, RawDeliveryCommand>) {
            let mut buf = sender.reserve_payload(page_size).unwrap();
            let offset = buf.offset();
            buf.commit_prefix(page_size, make_cmd(offset).into()).unwrap();
            drop(buf);
            (offset, receiver.claim().unwrap())
        }

        let page_size = zx::system_get_page_size() as usize;
        let env = TestEnv::new(page_size as u64).await;
        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let cache = &env.pager_and_verifier.cache;

        let child_port = zx::Port::create();
        let child_key = cache.state.lock().generate_key();
        let child_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, page_size as u64)
            .unwrap();
        cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            page_size as u64,
        );

        let fifo_vmo = zx::Vmo::create(512 * 1024).unwrap();
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            fifo_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            fifo_vmo,
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();

        let make_unverified = |sender: &mut SyncSender<RawDeliveryCommand>, key| {
            let (offset, msg) = claim_cmd(sender, &receiver, page_size, |offset| {
                DeliveryCommand::Data { key, target_offset: 0, length: page_size as u32, offset }
            });
            UnverifiedPages::new(msg, key, 0, offset, page_size as u32).unwrap()
        };
        let make_child_data = |sender: &mut SyncSender<RawDeliveryCommand>, key| {
            let (offset, msg) =
                claim_cmd(sender, &receiver, page_size, |offset| DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset,
                    length: 0,
                    child_key: key,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page_size as u32,
                });
            delivery::ChildData::new(msg, 0, offset, 0, key, 0, 0, page_size as u32)
        };
        let make_inline_tail = |key| delivery::ChildInlineTail {
            parent_byte_offset: 0,
            child_key: key,
            child_target_offset: 0,
            tail_length: 64,
            trace_flow_id: 0,
        };

        // 1. Never-allocated keys (0 and >= next_key) and active keys of the wrong kind must still
        // return `Err`.
        for bogus_key in [0u64, 9999] {
            assert!(
                cache
                    .register_blob(bogus_key, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
                    .is_err()
            );
            assert!(cache.fail_blob(bogus_key, zx::Status::IO).is_err());
            assert!(cache.deliver_pages(make_unverified(&mut sender, bogus_key)).is_err());
            assert!(cache.deliver_child_pages(make_child_data(&mut sender, bogus_key)).is_err());
            assert!(cache.process_one_inline_tail(make_inline_tail(bogus_key)).is_err());
        }
        assert!(cache.deliver_pages(make_unverified(&mut sender, child_key)).is_err());
        assert!(cache.deliver_child_pages(make_child_data(&mut sender, TEST_VMO_KEY)).is_err());
        assert!(cache.process_one_inline_tail(make_inline_tail(TEST_VMO_KEY)).is_err());

        // 2. Once `child_key` is closed, in-flight child deliveries and `FailBlob` for `child_key`
        // return `Ok(())` without warning.
        cache.unregister_child_vmo(child_key);
        drop(child_vmo);
        assert!(cache.fail_blob(child_key, zx::Status::IO).is_ok());
        assert!(cache.deliver_child_pages(make_child_data(&mut sender, child_key)).is_ok());
        assert!(cache.process_one_inline_tail(make_inline_tail(child_key)).is_ok());

        // 3. Once the parent blob's client VMO is dropped and the blob is evicted, in-flight
        // `RegisterBlob`, `FailBlob`, and `Data` deliveries for `TEST_VMO_KEY` return `Ok(())`
        // without warning.
        drop(paged_vmo);
        while cache
            .get_by_key(TEST_VMO_KEY)
            .and_then(|b| b.vmo.info().ok())
            .is_some_and(|info| info.num_children > 0)
        {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        env.pager_and_verifier.clear_cache().await;
        assert!(cache.get_by_key(TEST_VMO_KEY).is_none());

        assert!(
            cache
                .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
                .is_ok()
        );
        assert!(cache.fail_blob(TEST_VMO_KEY, zx::Status::IO).is_ok());
        assert!(cache.deliver_pages(make_unverified(&mut sender, TEST_VMO_KEY)).is_ok());

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_register_blob_supports_different_read_alignments_on_overwrite() {
        let env = TestEnv::new(TEST_BLOB_SIZE).await;

        let paged_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Register once with a 96 KiB read alignment (a multiple of 32 KiB) and verify that both a
        // 96 KiB chunk and a subsequent 128 KiB chunk at offset 128 KiB (not 96 KiB-aligned, as
        // after an overwrite with 32 KiB chunks) can be verified without re-registering.
        let initial_alignment = 96 * 1024;
        let mut payload =
            sender.reserve_payload(env.valid_leaves.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(&env.valid_leaves);
        let reg_offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::RegisterBlob {
                    key: TEST_VMO_KEY,
                    offset: reg_offset,
                    length: env.valid_leaves.len() as u32,
                    read_alignment: initial_alignment as u32,
                }
                .into(),
            )
            .expect("commit failed");

        let chunk1 = &env.blob_data[..initial_alignment];
        let mut data_payload1 =
            sender.reserve_payload(chunk1.len()).expect("reserve_payload failed");
        data_payload1.data().copy_from_slice(chunk1);
        let offset1 = data_payload1.offset();
        data_payload1
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk1.len() as u32,
                    offset: offset1,
                }
                .into(),
            )
            .expect("commit failed");

        let mut read_buf1 = vec![0u8; initial_alignment];
        paged_vmo.read(&mut read_buf1, 0).expect("read initial_alignment chunk failed");
        assert_eq!(read_buf1, chunk1);

        let updated_alignment = TARGET_READ_AHEAD_SIZE;
        let chunk2 = &env.blob_data[updated_alignment..updated_alignment * 2];
        let mut data_payload2 =
            sender.reserve_payload(chunk2.len()).expect("reserve_payload failed");
        data_payload2.data().copy_from_slice(chunk2);
        let offset2 = data_payload2.offset();
        data_payload2
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: updated_alignment as u64,
                    length: chunk2.len() as u32,
                    offset: offset2,
                }
                .into(),
            )
            .expect("commit failed");

        let mut read_buf2 = vec![0u8; updated_alignment];
        paged_vmo
            .read(&mut read_buf2, updated_alignment as u64)
            .expect("read updated_alignment chunk failed");
        assert_eq!(read_buf2, chunk2);

        // Delivering a non-32-KiB multi-chunk slice (40 KiB at offset 96 KiB) against the 32 KiB
        // verifier fails the waiting reader with `BAD_STATE`.
        let unaligned_chunk_len = 40 * 1024;
        let reader = spawn_reader_expect_error(
            &paged_vmo,
            initial_alignment as u64,
            BLOCK_SIZE,
            zx::Status::BAD_STATE,
        );
        env.wait_for_page_request(
            initial_alignment as u64..(initial_alignment + BLOCK_SIZE) as u64,
        );
        let chunk3 = &env.blob_data[initial_alignment..initial_alignment + unaligned_chunk_len];
        let mut data_payload3 =
            sender.reserve_payload(chunk3.len()).expect("reserve_payload failed");
        data_payload3.data().copy_from_slice(chunk3);
        let offset3 = data_payload3.offset();
        data_payload3
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: initial_alignment as u64,
                    length: chunk3.len() as u32,
                    offset: offset3,
                }
                .into(),
            )
            .expect("commit failed");
        reader.wait_and_verify().await;

        drop(paged_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    fn test_create_merkle_verifier_read_size_fallbacks() {
        // 1. Zero `read_alignment` is rejected, while non-32-KiB-multiple `read_alignment` (e.g. a
        // 16 KiB single-chunk V2 archive) falls back to `BLOCK_SIZE` (`8 KiB`).
        let small_data = vec![0x5Au8; 16 * 1024];
        let (small_root, small_leaves) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&small_data);
        Cache::create_merkle_verifier(
            &small_root.into(),
            TEST_VMO_KEY,
            small_leaves.clone().into_boxed_slice(),
            0,
        )
        .expect_err("zero read_alignment must be rejected");
        let small_verifier = Cache::create_merkle_verifier(
            &small_root.into(),
            TEST_VMO_KEY,
            small_leaves.into_boxed_slice(),
            16 * 1024,
        )
        .expect("create_merkle_verifier for 16 KiB alignment failed");
        small_verifier
            .verify_aligned(BLOCK_SIZE, PtrByteSlice::from(&small_data[BLOCK_SIZE..]), BLOCK_SIZE)
            .expect("8 KiB-aligned slice at offset 8 KiB should verify with BLOCK_SIZE fallback");

        // 2. Above `1023 * 32 KiB` (`4093` blocks), 32 KiB alignment keeps a 32 KiB verifier
        // `read_size` (so offset 8 KiB is rejected, while offset 32 KiB succeeds).
        let large_len = 1023 * 32 * 1024 + BLOCK_SIZE;
        let large_data = vec![0x3Cu8; large_len];
        let (large_root, large_leaves) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&large_data);
        assert_eq!(large_leaves.len(), 1023 * 4 + 1);
        let large_32k_verifier = Cache::create_merkle_verifier(
            &large_root.into(),
            TEST_VMO_KEY,
            large_leaves.clone().into_boxed_slice(),
            32 * 1024,
        )
        .expect("create_merkle_verifier above 1023 * 32 KiB with 32 KiB alignment failed");
        large_32k_verifier
            .verify_aligned(
                BLOCK_SIZE,
                PtrByteSlice::from(&large_data[BLOCK_SIZE..2 * BLOCK_SIZE]),
                BLOCK_SIZE,
            )
            .expect_err("32 KiB verifier read_size verified 8 KiB-aligned read at offset 8 KiB");
        large_32k_verifier
            .verify_aligned(
                32 * 1024,
                PtrByteSlice::from(&large_data[32 * 1024..64 * 1024]),
                32 * 1024,
            )
            .expect("32 KiB-aligned slice should verify above 1023 * 32 KiB");

        // 3. Above `1023 * 32 KiB` (`4093` blocks), a non-32-KiB V2 alignment (e.g. 40 KiB) falls
        // back to `BLOCK_SIZE` (`8 KiB`) so 40 KiB chunks remain aligned.
        let large_v2_verifier = Cache::create_merkle_verifier(
            &large_root.into(),
            TEST_VMO_KEY,
            large_leaves.into_boxed_slice(),
            40 * 1024,
        )
        .expect("create_merkle_verifier above 1023 * 32 KiB with 40 KiB alignment failed");
        large_v2_verifier
            .verify_aligned(
                40 * 1024,
                PtrByteSlice::from(&large_data[40 * 1024..80 * 1024]),
                40 * 1024,
            )
            .expect("40 KiB V2 chunk at offset 40 KiB should verify with BLOCK_SIZE fallback");
    }

    #[fuchsia::test]
    async fn test_page_fault_and_refault_metrics() {
        let page_size = page_size().get() as usize;
        let pages_per_block = (BLOCK_SIZE / page_size) as u64;
        // Use an unaligned blob size (3 Merkle blocks + 100 bytes = 7 pages on 4 KiB pages) to
        // exercise `align_up_to_blocks` and `bounded_range` clamping on the final partial page.
        let blob_size = (3 * BLOCK_SIZE + 100) as u64;
        let blob_data: Vec<u8> =
            (0..blob_size as usize).map(|i| ((i / page_size) as u8).wrapping_add(1)).collect();
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let valid_root: [u8; 32] = root.into();
        let valid_leaves: Vec<u8> =
            leaf_hashes.iter().flat_map(|hash| hash.as_bytes().iter().copied()).collect();

        let (mapping_session, mut session_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingSessionMarker>();
        let (opened_tx, mut opened_rx) = mpsc::unbounded();
        let (closed_tx, mut closed_rx) = mpsc::unbounded();
        let scope = fasync::Scope::new();
        scope.spawn(async move {
            while let Some(request) = session_stream.try_next().await.expect("try_next failed") {
                match request {
                    fmapping::MappingSessionRequest::Open { key, identifier, responder } => {
                        assert_eq!(identifier, valid_root);
                        let _ = opened_tx.unbounded_send(key);
                        responder.send(Ok(blob_size)).expect("Open responder send failed");
                    }
                    fmapping::MappingSessionRequest::Close { key, responder } => {
                        responder.send(Ok(())).expect("Close responder send failed");
                        let _ = closed_tx.unbounded_send(key);
                    }
                    _ => {}
                }
            }
        });

        // Drive `Cache` synchronously via `vmo_fifo::Receiver` without background worker threads so
        // fault and refault counter updates are immediately observable with no polling or races.
        let delivery_vmo =
            zx::Vmo::create(mapping::DELIVERY_VMO_SIZE).expect("create delivery VMO failed");
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery VMO for sender failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery VMO for receiver failed"),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("Receiver::new failed");

        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let (mapper_session, _mapper_server) =
            fidl::endpoints::create_proxy::<fblock::MapperSessionMarker>();
        let cache = Arc::new(Cache::new(
            mapping_session,
            mapper_session,
            pager,
            port,
            delivery_vmo,
            scope.to_handle(),
            0,
            PageFaultCounter::new().expect("PageFaultCounter::new failed"),
        ));

        let counter = &cache.page_fault_counter;
        let assert_counts = |expected_faults: u64, expected_refaults: u64| {
            assert_eq!(counter.read_faults(Ordering::Relaxed), expected_faults);
            assert_eq!(counter.read_refaults(Ordering::Relaxed), expected_refaults);
        };
        assert_counts(0, 0);

        let paged_vmo = cache.open_vmo(&valid_root).await.expect("open_vmo failed");
        let first_key = opened_rx.next().await.expect("expected first open key");
        cache
            .register_blob(first_key, PtrByteSlice::from(&valid_leaves[..]), BLOCK_SIZE)
            .expect("register_blob failed");

        let deliver_data = |sender: &mut SyncSender<RawDeliveryCommand>,
                            key: u64,
                            target_offset: u64,
                            data: &[u8]|
         -> Result<(), Error> {
            let mut payload = sender.reserve_payload(data.len()).expect("reserve_payload failed");
            payload.data().copy_from_slice(data);
            let offset = payload.offset();
            payload
                .commit(
                    DeliveryCommand::Data { key, target_offset, length: data.len() as u32, offset }
                        .into(),
                )
                .expect("commit Data failed");
            let msg = receiver.claim().expect("claim Data failed");
            let DeliveryCommand::Data { key, target_offset, length, offset } =
                DeliveryCommand::try_from(*msg).expect("decode Data failed")
            else {
                panic!("expected Data command");
            };
            cache.deliver_pages(
                UnverifiedPages::new(msg, key, target_offset, offset, length)
                    .expect("UnverifiedPages::new failed"),
            )
        };

        let deliver_child_data = |sender: &mut SyncSender<RawDeliveryCommand>,
                                  parent_offset: u64,
                                  parent_data: Option<&[u8]>,
                                  child_key: u64,
                                  child_target_offset: u64,
                                  in_chunk_offset: u32,
                                  child_length: u32|
         -> Result<(), Error> {
            match parent_data {
                Some(data) => {
                    let mut payload =
                        sender.reserve_payload(data.len()).expect("reserve_payload failed");
                    payload.data().copy_from_slice(data);
                    let offset = payload.offset();
                    payload
                        .commit(
                            DeliveryCommand::ChildData {
                                parent_offset,
                                offset,
                                length: data.len() as u32,
                                child_key,
                                child_target_offset,
                                in_chunk_offset,
                                child_length,
                            }
                            .into(),
                        )
                        .expect("commit ChildData failed");
                }
                None => {
                    sender
                        .push(
                            DeliveryCommand::ChildData {
                                parent_offset,
                                offset: 0,
                                length: 0,
                                child_key,
                                child_target_offset,
                                in_chunk_offset,
                                child_length,
                            }
                            .into(),
                        )
                        .expect("push sparse ChildData failed");
                }
            }
            let msg = receiver.claim().expect("claim ChildData failed");
            let DeliveryCommand::ChildData {
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            } = DeliveryCommand::try_from(*msg).expect("decode ChildData failed")
            else {
                panic!("expected ChildData command");
            };
            cache.deliver_child_pages(delivery::ChildData::new(
                msg,
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            ))
        };

        // 1. First-time Data delivery of blocks 0..2 (4 pages): +4 faults, +0 refaults.
        deliver_data(&mut sender, first_key, 0, &blob_data[0..2 * BLOCK_SIZE])
            .expect("first Data delivery failed");
        let mut expected_faults = 2 * pages_per_block;
        let mut expected_refaults = 0;
        assert_counts(expected_faults, expected_refaults);

        // 2. Failed Merkle verification on block 2 must not increment faults or refaults.
        let mut corrupted = blob_data[2 * BLOCK_SIZE..3 * BLOCK_SIZE].to_vec();
        corrupted[0] ^= 0xff;
        deliver_data(&mut sender, first_key, (2 * BLOCK_SIZE) as u64, &corrupted)
            .expect_err("corrupted Data delivery should fail verification");
        assert_counts(expected_faults, expected_refaults);

        // 3. Non-sparse verified ChildData with an unaligned child_len (2 full pages + 100 bytes =
        // 3 pages). Delivering a BLOCK_SIZE child slice at page 2 clamps to 1 page and updates only
        // `child_vmo.pages_supplied`, leaving parent block 2 unsupplied in `cached_blob`.
        let child_port = zx::Port::create();
        let child_key = cache.state.lock().generate_key();
        let child_len = (2 * page_size + 100) as u64;
        let child_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, child_len)
            .expect("create child VMO failed");
        cache.register_child_vmo(
            first_key,
            child_key,
            child_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate child VMO failed"),
            child_len,
        );

        let block2_slice = &blob_data[2 * BLOCK_SIZE..3 * BLOCK_SIZE];
        deliver_child_data(
            &mut sender,
            (2 * BLOCK_SIZE) as u64,
            Some(block2_slice),
            child_key,
            (2 * page_size) as u64,
            0,
            BLOCK_SIZE as u32,
        )
        .expect("verified ChildData delivery failed");
        expected_faults += 1;
        assert_counts(expected_faults, expected_refaults);

        // Re-delivery of verified child page 2: +1 fault, +1 refault.
        deliver_child_data(
            &mut sender,
            (2 * BLOCK_SIZE) as u64,
            Some(block2_slice),
            child_key,
            (2 * page_size) as u64,
            0,
            BLOCK_SIZE as u32,
        )
        .expect("verified ChildData re-delivery failed");
        expected_faults += 1;
        expected_refaults += 1;
        assert_counts(expected_faults, expected_refaults);

        // Failed Merkle verification on ChildData must not increment faults or refaults.
        deliver_child_data(
            &mut sender,
            (2 * BLOCK_SIZE) as u64,
            Some(&corrupted),
            child_key,
            (2 * page_size) as u64,
            0,
            BLOCK_SIZE as u32,
        )
        .expect_err("corrupted ChildData delivery should fail verification");
        assert_counts(expected_faults, expected_refaults);

        // 4. Overlapping parent Data delivery of 3 blocks starting at block 1, clamped by
        // `bounded_range` to `page_aligned_size` (blocks 1..3 plus the final partial page).
        // Only block 1 was supplied to the parent in step 1; block 2 (failed in step 2 and served
        // only to the child VMO in step 3) and the tail page must not count as parent refaults.
        {
            let len = 3 * BLOCK_SIZE;
            let remaining = blob_data.len() - BLOCK_SIZE;
            let mut buf = vec![0u8; len];
            buf[..remaining].copy_from_slice(&blob_data[BLOCK_SIZE..]);
            deliver_data(&mut sender, first_key, BLOCK_SIZE as u64, &buf)
                .expect("overlapping Data delivery failed");
        }
        expected_faults += 2 * pages_per_block + 1;
        expected_refaults += pages_per_block;
        assert_counts(expected_faults, expected_refaults);

        // 5. Sparse ChildData (length = 0) on child page 0: first fault, then refault.
        deliver_child_data(&mut sender, 0, None, child_key, 0, 0, page_size as u32)
            .expect("sparse ChildData delivery failed");
        expected_faults += 1;
        assert_counts(expected_faults, expected_refaults);

        deliver_child_data(&mut sender, 0, None, child_key, 0, 0, page_size as u32)
            .expect("sparse ChildData re-delivery failed");
        expected_faults += 1;
        expected_refaults += 1;
        assert_counts(expected_faults, expected_refaults);

        // 6. ChildInlineTail on child page 1 (reading from already-resident parent page 0):
        // first fault, then refault.
        let inline_tail = || delivery::ChildInlineTail {
            parent_byte_offset: 0,
            child_key,
            child_target_offset: page_size as u64,
            tail_length: 64,
            trace_flow_id: 0,
        };
        cache.process_one_inline_tail(inline_tail()).expect("ChildInlineTail delivery failed");
        expected_faults += 1;
        assert_counts(expected_faults, expected_refaults);

        cache.process_one_inline_tail(inline_tail()).expect("ChildInlineTail re-delivery failed");
        expected_faults += 1;
        expected_refaults += 1;
        assert_counts(expected_faults, expected_refaults);

        // 7. Evicting the blob from cache and reopening it starts with fresh refault tracking
        // (0 additional refaults on the first delivery after reopen).
        cache.unregister_child_vmo(child_key);
        drop(child_vmo);
        drop(paged_vmo);
        assert_eq!(closed_rx.next().await.expect("expected Close for evicted blob"), first_key);
        assert!(cache.get_by_key(first_key).is_none());

        let reopened_vmo = cache.open_vmo(&valid_root).await.expect("reopen open_vmo failed");
        let second_key = opened_rx.next().await.expect("expected reopened key");
        assert_ne!(second_key, first_key);
        cache
            .register_blob(second_key, PtrByteSlice::from(&valid_leaves[..]), BLOCK_SIZE)
            .expect("register reopened blob failed");
        deliver_data(&mut sender, second_key, 0, &blob_data[0..BLOCK_SIZE])
            .expect("Data delivery after reopen failed");
        expected_faults += pages_per_block;
        assert_counts(expected_faults, expected_refaults);

        drop(reopened_vmo);
    }

    #[fuchsia::test]
    async fn test_file_session_unmount_and_close_cleanup() {
        let blob_size = 32 * 1024usize;
        let mut blob_data = vec![0u8; blob_size];
        blob_data[0..4096].fill(0xA1);
        blob_data[4096..8192].fill(0xA2);
        blob_data[8192..12288].fill(0xB1);

        let mut env = TestEnv::new_with_data(blob_data).await;
        let hash = env.valid_root;
        let parent_vmo = env.pager_and_verifier.create_vmo(&hash).await.expect("create_vmo failed");
        let mut sender = env.delivery_sender();
        env.register_blob(&mut sender, blob_size as u32).await;

        // Open two FileSessions over the same parent blob and drop the caller's `parent_vmo`
        // handle. Each FileSession's `RetainedBlob` keeps `TEST_VMO_KEY` retained so neither
        // `ZX_VMO_ZERO_CHILDREN` nor `clear_cache()` evicts the backing blob while mounted.
        let (session1, server1) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier.open_child_session(&hash, server1).expect("open session 1");
        let (session2, server2) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier.open_child_session(&hash, server2).expect("open session 2");
        drop(parent_vmo);
        env.pager_and_verifier.clear_cache().await;
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_some());

        let child_rx = env.take_child_rx().await;
        let extents_2p =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 0, length: 8192 })];
        let extents_1p =
            [fmapping::FileExtent::Block(fmapping::BlockExtent { offset: 8192, length: 4096 })];
        let (key_a, vmo_a) =
            session1.create_vmo(8192, &extents_2p).await.unwrap().expect("create_vmo a");
        let (key_b, _vmo_b) =
            session1.create_vmo(4096, &extents_1p).await.unwrap().expect("create_vmo b");
        let (key_c, vmo_c) =
            session2.create_vmo(4096, &extents_1p).await.unwrap().expect("create_vmo c");
        let expected_2p =
            mapping::Extents::try_new([mapping::Extent::new(0..8192, Some(0))], 0).unwrap();
        let expected_1p =
            mapping::Extents::try_new([mapping::Extent::new(0..4096, Some(8192))], 0).unwrap();
        expect_child_mappings(&child_rx, key_a, TEST_VMO_KEY, 8192, &expected_2p);
        expect_child_mappings(&child_rx, key_b, TEST_VMO_KEY, 4096, &expected_1p);
        expect_child_mappings(&child_rx, key_c, TEST_VMO_KEY, 4096, &expected_1p);

        // Populate page 0 of `vmo_a`.
        send_child_data(&mut sender, &env.blob_data, key_a, 0, 0, 4096);
        let mut page0 = vec![0u8; 4096];
        vmo_a.read(&mut page0, 0).expect("read populated page 0 before unmount");
        assert_eq!(page0, vec![0xA1u8; 4096]);

        // Unmount `session1` by dropping `vmo_a` and the proxy without calling `close_vmo`
        // (matching `VolumeMapper` drop on unmount). Both `key_a` and `key_b` must be unregistered
        // and closed on the driver FIFO, while `session2` remains active.
        drop((vmo_a, session1));
        let closed_keys =
            HashSet::from([claim_close_blob(&child_rx).await, claim_close_blob(&child_rx).await]);
        assert_eq!(closed_keys, HashSet::from([key_a, key_b]));
        assert!(env.pager_and_verifier.cache.get_child_vmo(key_a).is_none());
        assert!(env.pager_and_verifier.cache.get_child_vmo(key_b).is_none());

        // `session2` is still mounted: `key_c` still works and `retained_parent` still prevents
        // parent eviction.
        env.pager_and_verifier.clear_cache().await;
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_some());
        send_child_data(&mut sender, &env.blob_data, key_c, 0, 8192, 4096);
        let mut buf_c = vec![0u8; 4096];
        vmo_c.read(&mut buf_c, 0).expect("read vmo_c while session2 still open");
        assert_eq!(buf_c, vec![0xB1u8; 4096]);

        // Re-open an external child VMO across unmounting `session2`: `release` sees
        // `has_children()` and re-arms `WATCHING_ZERO_CHILDREN`, so `TEST_VMO_KEY` is evicted only
        // once `held_parent` is also dropped.
        let held_parent = env.pager_and_verifier.create_vmo(&hash).await.expect("reopen parent");
        drop((vmo_c, session2));
        assert_eq!(claim_close_blob(&child_rx).await, key_c);
        assert!(env.pager_and_verifier.cache.get_child_vmo(key_c).is_none());
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_some());
        drop(held_parent);
        env.close_signal
            .take()
            .expect("missing close_signal")
            .await
            .expect("MappingSession.Close should fire after last handle drops");
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_none());
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_child_inline_tail_racing_with_unmount_and_clear_cache() {
        // Verifies that if a `FileSession` closes and `clear_cache()` runs while a delivery worker
        // thread is blocked inside `process_one_inline_tail` waiting on an unpopulated parent blob
        // page, `retained_parent` keeps `TEST_VMO_KEY` alive so `DeliveryCommand::Data` still
        // resolves the fault rather than deadlocking the worker.
        let mut env = TestEnv::new(32 * 1024).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let mut sender = env.delivery_sender();
        env.register_blob(&mut sender, 32 * 1024).await;

        let child_port = zx::Port::create();
        let child_key = 77u64;
        let child_vmo = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, 100)
            .unwrap();
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            100,
        );

        // Enqueue `ChildInlineTail` before the parent page is resident so a delivery worker thread
        // blocks inside `retained_parent.vmo.read(...)` and triggers a page fault on the parent
        // port.
        sender
            .push(
                DeliveryCommand::ChildInlineTail {
                    parent_byte_offset: 4096 + 500,
                    child_key,
                    child_target_offset: 0,
                    tail_length: 100,
                }
                .into(),
            )
            .expect("push ChildInlineTail");
        let fault_range = next_page_request(&env.pager_and_verifier.cache.port, TEST_VMO_KEY);
        assert!(
            fault_range.start <= 4096 && fault_range.end >= 8192,
            "unexpected parent fault range: {fault_range:?}"
        );

        // Simulate a concurrent unmount and cache eviction while `retained_parent.vmo.read(...)` is
        // blocked: drop `parent_vmo`, unregister `child_key`, and call `clear_cache()`.
        drop(parent_vmo);
        env.pager_and_verifier.cache.unregister_child_vmo(child_key);
        env.pager_and_verifier.clear_cache().await;

        // `retained_parent` must keep `TEST_VMO_KEY` in `blob_states_by_key` so delivering `Data`
        // resolves the blocked worker's read cleanly.
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_some());

        let mut payload = sender.reserve_payload(32 * 1024).expect("reserve_payload");
        payload.data().copy_from_slice(&env.blob_data);
        let off = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    offset: off,
                    length: 32 * 1024,
                }
                .into(),
            )
            .expect("commit Data");

        // Once the worker finishes supplying the inline tail and drops `retained_parent`,
        // `TEST_VMO_KEY` is unreferenced and (`cache_capacity == 0`) evicted and closed via
        // `MappingSession.Close`.
        env.close_signal
            .take()
            .expect("missing close_signal")
            .await
            .expect("MappingSession.Close should fire once retained_parent drops");
        let mut tail_buf = vec![0u8; 100];
        child_vmo.read(&mut tail_buf, 0).expect("read supplied inline tail");
        assert_eq!(tail_buf, vec![0x42u8; 100]);
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_none());
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_open_child_session_closed_mapper_returns_peer_closed() {
        // 1. If the root `mapper_session` is already closed before the first `open_child_session`
        // call, `open_child_session` drops `driver_session_server` synchronously and returns
        // `PEER_CLOSED`.
        {
            let TestEnv { pager_and_verifier, mapping_task, mapper_task, valid_root, .. } =
                TestEnv::new(8192).await;
            let _parent_vmo = pager_and_verifier.create_vmo(&valid_root).await.expect("create_vmo");
            let _ = mapper_task.abort().await;

            let (_client1, server1) =
                fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
            assert_eq!(
                pager_and_verifier.open_child_session(&valid_root, server1),
                Err(zx::Status::PEER_CLOSED)
            );
            let (_client2, server2) =
                fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
            assert_eq!(
                pager_and_verifier.open_child_session(&valid_root, server2),
                Err(zx::Status::PEER_CLOSED)
            );

            drop(pager_and_verifier);
            let _ = mapping_task.abort().await;
        }

        // 2. If `driver_session` closes after `SharedChildSession` has been initialized, subsequent
        // `open_child_session` calls also return `PEER_CLOSED`.
        {
            let TestEnv {
                pager_and_verifier,
                mapping_task,
                mapper_task,
                mut child_mapping_vmo,
                valid_root,
                ..
            } = TestEnv::new(8192).await;
            let _parent_vmo = pager_and_verifier.create_vmo(&valid_root).await.expect("create_vmo");
            let (_session1, server1) =
                fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
            pager_and_verifier
                .open_child_session(&valid_root, server1)
                .expect("initial open_child_session should succeed");
            let _ = child_mapping_vmo.take().unwrap().await.expect("OpenChildSession received");

            let _ = mapper_task.abort().await;
            let (_client2, server2) =
                fidl::endpoints::create_endpoints::<fmapping::FileSessionMarker>();
            assert_eq!(
                pager_and_verifier.open_child_session(&valid_root, server2),
                Err(zx::Status::PEER_CLOSED)
            );

            drop(pager_and_verifier);
            let _ = mapping_task.abort().await;
        }
    }

    #[fuchsia::test]
    async fn test_register_blob_rejects_single_block_with_leaf() {
        let page_size = zx::system_get_page_size() as usize;
        let env = TestEnv::new(BLOCK_SIZE as u64).await;
        let _vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let err = env
            .pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_root[..]), page_size)
            .expect_err("single-block blob with 1 leaf should be rejected");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        assert!(!env.pager_and_verifier.cache.is_merkle_initialized(TEST_VMO_KEY));
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_register_blob_rejects_multi_block_without_leaves() {
        let page_size = zx::system_get_page_size() as usize;
        let env = TestEnv::new((BLOCK_SIZE * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let err = env
            .pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&[][..]), page_size)
            .expect_err("multi-block blob with 0 leaves should be rejected");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        assert!(!env.pager_and_verifier.cache.is_merkle_initialized(TEST_VMO_KEY));

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        let reader = spawn_reader_expect_error(&vmo, 0, BLOCK_SIZE, zx::Status::IO_DATA_INTEGRITY);
        env.wait_for_page_request(0..BLOCK_SIZE as u64);

        let chunk = &env.blob_data[..BLOCK_SIZE];
        let mut payload = sender.reserve_payload(chunk.len()).expect("reserve_payload failed");
        payload.data().copy_from_slice(chunk);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    offset,
                    length: chunk.len() as u32,
                    target_offset: 0,
                }
                .into(),
            )
            .expect("commit failed");
        reader.wait_and_verify().await;

        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_register_blob_failure_unblocks_waiting_reader_without_data() {
        let page_size = zx::system_get_page_size() as usize;
        let env = TestEnv::new((BLOCK_SIZE * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let reader = spawn_reader_expect_error(&vmo, 0, BLOCK_SIZE, zx::Status::IO_DATA_INTEGRITY);
        env.wait_for_page_request(0..BLOCK_SIZE as u64);

        let err = env
            .pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&[][..]), page_size)
            .expect_err("multi-block blob with 0 leaves should be rejected");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        reader.wait_and_verify().await;

        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_register_blob_rejects_opening_leaf_count_mismatch() {
        let page_size = zx::system_get_page_size() as usize;
        let blob_data = vec![0xccu8; BLOCK_SIZE * 2];
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let root_bytes: [u8; 32] = root.into();
        let mut flat_leaves = Vec::new();
        for h in &leaf_hashes {
            flat_leaves.extend_from_slice(h.as_bytes());
        }

        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (open_reached_tx, open_reached_rx) = oneshot::channel::<()>();
        let (open_release_tx, open_release_rx) = oneshot::channel::<()>();
        let (close_tx, close_rx) = oneshot::channel::<u64>();

        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");
                let mut session_stream = session.into_stream();
                let mut open_reached_tx = Some(open_reached_tx);
                let mut open_release_rx = Some(open_release_rx);
                let mut close_tx = Some(close_tx);
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            if let Some(tx) = open_reached_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = open_release_rx.take() {
                                let _ = rx.await;
                            }
                            // Report a mismatched size (`BLOCK_SIZE * 3` expects 3 leaves,
                            // while `flat_leaves` only has 2).
                            responder.send(Ok((BLOCK_SIZE * 3) as u64)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            if let Some(tx) = close_tx.take() {
                                let _ = tx.send(key);
                            }
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession {
                session,
                delivery_queue: _delivery_queue,
                responder,
                ..
            }) = mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
                let mut session_stream = session.into_stream();
                while let Ok(Some(_)) = session_stream.try_next().await {}
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );
        let verifier_clone = pager_and_verifier.clone();
        let open_task =
            fasync::Task::spawn(async move { verifier_clone.create_vmo(&root_bytes).await });

        open_reached_rx.await.expect("open_reached_rx failed");
        pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&flat_leaves[..]), page_size)
            .expect("early register_blob should succeed in Opening state");
        open_release_tx.send(()).expect("open_release_tx failed");

        let err = open_task
            .await
            .expect_err("commit should fail when early leaf count disagrees with size");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.blob_states_by_key.is_empty());
            assert!(state.keys_by_hash.is_empty());
        }
        assert_eq!(close_rx.await.expect("close_rx failed"), TEST_VMO_KEY);

        drop(pager_and_verifier);
        drop(mapping_proxy);
        drop(mapper_proxy);
        mapping_task.await;
        mapper_task.await;
    }

    #[fuchsia::test]
    async fn test_lookup_evicts_unreferenced_failed_blob_before_zero_children_packet() {
        let blob_size = (BLOCK_SIZE * 2) as u64;
        let page_size = zx::system_get_page_size() as usize;
        let blob_data = vec![0x42u8; blob_size as usize];
        let (root, _) = fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let root_bytes: [u8; 32] = root.into();

        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (closed_tx, mut closed_rx) = mpsc::unbounded::<u64>();

        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");
                let mut session_stream = session.into_stream();
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            responder.send(Ok(blob_size)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            let _ = closed_tx.unbounded_send(key);
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession { session, responder, .. }) =
                mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
                let mut session_stream = session.into_stream();
                while let Ok(Some(_)) = session_stream.try_next().await {}
            }
        });

        let pager_and_verifier = BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
            .await
            .expect("BlobPagerAndVerifier::new failed");

        // Open the blob and fail its registration with a leaf-count mismatch (`0` leaves for a
        // 2-block blob).
        let vmo1 = pager_and_verifier.create_vmo(&root_bytes).await.expect("create_vmo failed");
        let err = pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&[][..]), page_size)
            .expect_err("register_blob should fail on leaf count mismatch");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // While `vmo1` is still open, `lookup` rejects new opens with the failure status.
        let err = pager_and_verifier
            .cache
            .lookup(&root_bytes)
            .err()
            .expect("lookup should fail while child VMO is open");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // Drop `vmo1` synchronously without yielding to the executor so the async
        // `ZX_VMO_ZERO_CHILDREN` packet has not yet been processed.
        drop(vmo1);
        assert!(
            matches!(
                pager_and_verifier.cache.state.lock().blob_states_by_key.get(&TEST_VMO_KEY),
                Some(BlobState::Failed(_))
            ),
            "failed blob should still be cached before on_zero_children runs"
        );

        // Immediately reopening via `create_vmo` must evict the unreferenced failed blob and open
        // cleanly under a fresh key (`TEST_VMO_KEY + 1`).
        let vmo2 = pager_and_verifier
            .create_vmo(&root_bytes)
            .await
            .expect("create_vmo should evict unreferenced failed blob and reopen");
        let key2 = TEST_VMO_KEY + 1;
        assert_eq!(closed_rx.next().await, Some(TEST_VMO_KEY));
        assert_eq!(
            pager_and_verifier.cache.state.lock().keys_by_hash.get(&root_bytes).copied(),
            Some(key2)
        );

        // Now verify that an active `RetainedBlob` prevents `lookup` from evicting a failed blob
        // even after its child VMO is dropped.
        let retained = pager_and_verifier.cache.retain_by_key(key2).expect("retain_by_key failed");
        let _ = pager_and_verifier
            .cache
            .register_blob(key2, PtrByteSlice::from(&[][..]), page_size)
            .expect_err("register_blob should fail on leaf count mismatch");
        drop(vmo2);

        let err = pager_and_verifier
            .cache
            .lookup(&root_bytes)
            .err()
            .expect("lookup must not evict failed blob while RetainedBlob is held");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        assert!(
            matches!(
                pager_and_verifier.cache.state.lock().blob_states_by_key.get(&key2),
                Some(BlobState::Failed(_))
            ),
            "retained failed blob should remain in cache"
        );

        // Dropping `retained` before `on_zero_children` runs still leaves `WATCHING_ZERO_CHILDREN`
        // set, so an immediate `create_vmo` must evict `key2` and reopen cleanly under `key2 + 1`.
        drop(retained);
        let vmo3 = pager_and_verifier
            .create_vmo(&root_bytes)
            .await
            .expect("create_vmo should evict failed blob once RetainedBlob drops");
        assert_eq!(closed_rx.next().await, Some(key2));
        assert_eq!(
            pager_and_verifier.cache.state.lock().keys_by_hash.get(&root_bytes).copied(),
            Some(key2 + 1)
        );
        drop(vmo3);

        drop(pager_and_verifier);
        drop(mapping_proxy);
        drop(mapper_proxy);
        mapping_task.await;
        mapper_task.await;
    }

    async fn run_opening_failure_test(
        blob_len: usize,
        root_bytes: [u8; 32],
        inject_while_opening: impl FnOnce(&Cache),
        expected_status: zx::Status,
    ) {
        let (mapping_proxy, mut mapping_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingProviderMarker>();
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (open_reached_tx, open_reached_rx) = oneshot::channel::<()>();
        let (open_release_tx, open_release_rx) = oneshot::channel::<()>();
        let (close_tx, close_rx) = oneshot::channel::<u64>();

        let mapping_task = fasync::Task::spawn(async move {
            if let Some(fmapping::MappingProviderRequest::OpenSession { session, responder }) =
                mapping_stream.try_next().await.expect("try_next failed")
            {
                let mapping_vmo = zx::Vmo::create(zx::system_get_page_size().into())
                    .expect("zx::Vmo::create failed");
                responder.send(Ok(mapping_vmo)).expect("send failed");
                let mut session_stream = session.into_stream();
                let mut open_reached_tx = Some(open_reached_tx);
                let mut open_release_rx = Some(open_release_rx);
                let mut close_tx = Some(close_tx);
                while let Some(request) = session_stream.try_next().await.expect("try_next failed")
                {
                    match request {
                        fmapping::MappingSessionRequest::Open { responder, .. } => {
                            if let Some(tx) = open_reached_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = open_release_rx.take() {
                                let _ = rx.await;
                            }
                            responder.send(Ok(blob_len as u64)).expect("send failed");
                        }
                        fmapping::MappingSessionRequest::Close { key, responder } => {
                            responder.send(Ok(())).expect("send failed");
                            if let Some(tx) = close_tx.take() {
                                let _ = tx.send(key);
                            }
                        }
                        _ => {}
                    }
                }
            }
        });

        let mapper_task = fasync::Task::spawn(async move {
            if let Some(fblock::MapperRequest::OpenSession {
                session,
                delivery_queue: _delivery_queue,
                responder,
                ..
            }) = mapper_stream.try_next().await.expect("try_next failed")
            {
                responder.send(Ok(())).expect("send failed");
                let mut session_stream = session.into_stream();
                while let Ok(Some(_)) = session_stream.try_next().await {}
            }
        });

        let pager_and_verifier = Arc::new(
            BlobPagerAndVerifier::new(&mapping_proxy, &mapper_proxy)
                .await
                .expect("BlobPagerAndVerifier::new failed"),
        );
        let verifier_clone = pager_and_verifier.clone();
        let open_task =
            fasync::Task::spawn(async move { verifier_clone.create_vmo(&root_bytes).await });

        open_reached_rx.await.expect("open_reached_rx failed");
        inject_while_opening(&pager_and_verifier.cache);
        open_release_tx.send(()).expect("open_release_tx failed");

        let err = open_task.await.expect_err("create_vmo should fail when opening fails");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&expected_status));
        {
            let state = pager_and_verifier.cache.state.lock();
            assert!(state.blob_states_by_key.is_empty());
            assert!(state.keys_by_hash.is_empty());
        }
        assert_eq!(close_rx.await.expect("close_rx failed"), TEST_VMO_KEY);

        drop(pager_and_verifier);
        drop(mapping_proxy);
        drop(mapper_proxy);
        mapping_task.await;
        mapper_task.await;
    }

    async fn park_blob_in_unreferenced_lru(env: &TestEnv) {
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        drop(vmo);
        while !env
            .pager_and_verifier
            .cache
            .state
            .lock()
            .unreferenced_lru
            .contains_key(&TEST_VMO_KEY)
        {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
    }

    #[fuchsia::test]
    async fn test_fail_blob_while_opening_rejects_create_vmo() {
        let blob_data = vec![0xabu8; BLOCK_SIZE * 2];
        let (root, _) = fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        run_opening_failure_test(
            blob_data.len(),
            root.into(),
            |cache| {
                cache
                    .fail_blob(TEST_VMO_KEY, zx::Status::IO_DATA_INTEGRITY)
                    .expect("fail_blob should succeed in Opening state");
            },
            zx::Status::IO_DATA_INTEGRITY,
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_fail_blob_while_ready_unblocks_reader_and_evicts_on_zero_children() {
        let mut env = TestEnv::new_with_cache_capacity((BLOCK_SIZE * 2) as u64, 16).await;

        // First verify that with non-zero cache capacity a healthy unreferenced blob is retained in
        // `unreferenced_lru` rather than evicted immediately.
        park_blob_in_unreferenced_lru(&env).await;
        assert!(env.pager_and_verifier.cache.get_by_key(TEST_VMO_KEY).is_some());

        // Reopen the cached blob (reusing `TEST_VMO_KEY`) and fail it while a read is blocked.
        let vmo = env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("reopen failed");

        let sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        let reader = spawn_reader_expect_error(&vmo, 0, BLOCK_SIZE, zx::Status::IO_DATA_INTEGRITY);
        env.wait_for_page_request(0..BLOCK_SIZE as u64);

        sender
            .push(
                DeliveryCommand::FailBlob {
                    key: TEST_VMO_KEY,
                    status: zx::Status::IO_DATA_INTEGRITY,
                }
                .into(),
            )
            .expect("push FailBlob failed");
        reader.wait_and_verify().await;

        // Subsequent opens while the failed blob is still referenced must fail immediately.
        let reopen_err = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect_err("reopening a failed cached blob should fail");
        assert_eq!(reopen_err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // Dropping the last client handle must evict the failed blob immediately rather than
        // parking it in the unreferenced LRU cache.
        drop(vmo);
        env.close_signal.take().expect("missing close_signal").await.expect("expected Close");
        {
            let state = env.pager_and_verifier.cache.state.lock();
            assert!(state.keys_by_hash.is_empty());
            assert!(state.blob_states_by_key.is_empty());
            assert!(state.unreferenced_lru.is_empty());
        }

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_blob_and_corrupt_register_blob_evict_from_unreferenced_lru() {
        async fn assert_evicted(trigger: impl FnOnce(&Cache)) {
            let mut env = TestEnv::new_with_cache_capacity((BLOCK_SIZE * 2) as u64, 16).await;
            park_blob_in_unreferenced_lru(&env).await;
            let close_signal = env.close_signal.take().expect("missing close_signal");
            let weak_blob = Arc::downgrade(
                &env.pager_and_verifier
                    .cache
                    .get_by_key(TEST_VMO_KEY)
                    .expect("blob should be cached"),
            );
            assert_eq!(weak_blob.strong_count(), 1);
            trigger(&env.pager_and_verifier.cache);
            {
                let state = env.pager_and_verifier.cache.state.lock();
                assert!(state.keys_by_hash.is_empty());
                assert!(state.unreferenced_lru.is_empty());
            }
            assert_eq!(weak_blob.strong_count(), 0);
            close_signal.await.expect("expected Close after eviction");
            env.teardown().await;
        }

        let page_size = zx::system_get_page_size() as usize;

        // `FailBlob` arriving while a blob is parked in `unreferenced_lru` evicts it immediately.
        assert_evicted(|cache| {
            cache
                .fail_blob(TEST_VMO_KEY, zx::Status::IO)
                .expect("fail_blob on unreferenced blob should succeed");
        })
        .await;

        // Corrupt `RegisterBlob` arriving while parked in `unreferenced_lru` evicts it immediately.
        assert_evicted(|cache| {
            let err = cache
                .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&[][..]), page_size)
                .expect_err("corrupt RegisterBlob should fail");
            assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_register_blob_merkle_failure_while_opening_rejects_create_vmo() {
        let page_size = zx::system_get_page_size() as usize;
        let blob_data = vec![0xabu8; BLOCK_SIZE * 2];
        let (root, _) = fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        // Right leaf count (2 leaves) but mismatched hashes so `MerkleVerifier::new` fails.
        let bad_leaves = vec![0x55u8; HASH_SIZE * 2];
        run_opening_failure_test(
            blob_data.len(),
            root.into(),
            |cache| {
                let reg_err = cache
                    .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&bad_leaves[..]), page_size)
                    .expect_err("register_blob with mismatched Merkle leaves should fail");
                assert_eq!(
                    reg_err.downcast_ref::<zx::Status>(),
                    Some(&zx::Status::IO_DATA_INTEGRITY)
                );
            },
            zx::Status::IO_DATA_INTEGRITY,
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_register_blob_clears_failed_state_after_overwrite_recovery() {
        let page_size = zx::system_get_page_size() as usize;
        let env = TestEnv::new((BLOCK_SIZE * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        // Initial valid registration initialises `merkle_verifier`.
        env.pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
            .expect("initial register_blob failed");

        // Simulate a failed overwrite metadata load while the blob is already `Ready`.
        env.pager_and_verifier
            .cache
            .fail_blob(TEST_VMO_KEY, zx::Status::IO_DATA_INTEGRITY)
            .expect("fail_blob failed");
        let err = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect_err("create_vmo should fail while in BlobState::Failed");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // A corrupt recovery `RegisterBlob` must still be rejected and keep `BlobState::Failed`.
        let bad_err = env
            .pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&[][..]), page_size)
            .expect_err("corrupt recovery RegisterBlob should fail");
        assert_eq!(bad_err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // A valid recovery `RegisterBlob` clears `BlobState::Failed` so opens succeed again.
        env.pager_and_verifier
            .cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
            .expect("recovery register_blob failed");
        let reopened = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect("create_vmo should succeed after overwrite recovery");

        drop(reopened);
        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_blob_unblocks_child_vmo_reader() {
        let env = TestEnv::new((BLOCK_SIZE * 2) as u64).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let child_port = zx::Port::create();
        let child_key = env.pager_and_verifier.cache.state.lock().generate_key();
        let child_vmo = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, BLOCK_SIZE as u64)
            .expect("create child VMO failed");
        let child_dup =
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_dup,
            BLOCK_SIZE as u64,
        );

        let reader =
            spawn_reader_expect_error(&child_vmo, 0, BLOCK_SIZE, zx::Status::IO_DATA_INTEGRITY);
        let packet = child_port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), child_key);

        let sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate_handle failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        sender
            .push(
                DeliveryCommand::FailBlob { key: child_key, status: zx::Status::IO_DATA_INTEGRITY }
                    .into(),
            )
            .expect("push FailBlob failed");
        reader.wait_and_verify().await;

        env.pager_and_verifier.cache.unregister_child_vmo(child_key);
        drop(child_vmo);
        drop(parent_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_blob_repeat_updates_status_and_unblocks_reader() {
        let env = TestEnv::new((BLOCK_SIZE * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        env.pager_and_verifier
            .cache
            .fail_blob(TEST_VMO_KEY, zx::Status::IO)
            .expect("initial fail_blob failed");
        let err = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect_err("create_vmo should fail with IO");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO));

        // Repeat `fail_blob` on an already-`Failed` blob updates its stored status and unblocks
        // subsequent faults with the updated status.
        let reader = spawn_reader_expect_error(&vmo, 0, BLOCK_SIZE, zx::Status::IO_DATA_INTEGRITY);
        env.wait_for_page_request(0..BLOCK_SIZE as u64);
        env.pager_and_verifier
            .cache
            .fail_blob(TEST_VMO_KEY, zx::Status::IO_DATA_INTEGRITY)
            .expect("repeat fail_blob failed");
        reader.wait_and_verify().await;

        let updated_err = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect_err("create_vmo should fail with updated status");
        assert_eq!(updated_err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_blob_on_ready_parent_with_retained_blob_and_child_deliveries() {
        let page_size = zx::system_get_page_size() as usize;
        let chunk_len = std::cmp::max(BLOCK_SIZE, page_size);
        let fail_status = zx::Status::NO_SPACE;
        let mut env = TestEnv::new((chunk_len * 2) as u64).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let cache = &env.pager_and_verifier.cache;

        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
            .expect("initial register_blob failed");
        let retained_parent = cache.retain_by_key(TEST_VMO_KEY).expect("retain_by_key failed");

        let child_port = zx::Port::create();
        let child_key = cache.state.lock().generate_key();
        let child_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, (chunk_len * 2) as u64)
            .expect("create child VMO failed");
        cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate child_vmo"),
            (chunk_len * 2) as u64,
        );

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // `FailBlob(parent_key)` directly unblocks readers blocked on dependent child VMOs.
        let child_reader = spawn_reader_expect_error(&child_vmo, 0, page_size, fail_status);
        let packet = child_port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), child_key);
        sender
            .push(DeliveryCommand::FailBlob { key: TEST_VMO_KEY, status: fail_status }.into())
            .expect("push FailBlob failed");
        child_reader.wait_and_verify().await;

        // `open_child_session` fails immediately with `failed.status`.
        let (_session_proxy, session_server) =
            fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        assert_eq!(
            env.pager_and_verifier.open_child_session(&env.valid_root, session_server),
            Err(fail_status)
        );

        // Subsequent `ChildData` carrying valid payload data still fails with `failed.status`.
        let child_data_reader = spawn_reader_expect_error(&child_vmo, 0, page_size, fail_status);
        let packet = child_port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), child_key);
        let mut payload = sender.reserve_payload(chunk_len).expect("reserve ChildData payload");
        payload.data().copy_from_slice(&env.blob_data[..chunk_len]);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset,
                    length: chunk_len as u32,
                    child_key,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page_size as u32,
                }
                .into(),
            )
            .expect("commit ChildData failed");
        child_data_reader.wait_and_verify().await;

        // Subsequent `ChildInlineTail` for the child VMO fails with `failed.status`.
        let tail_reader =
            spawn_reader_expect_error(&child_vmo, chunk_len as u64, page_size, fail_status);
        let packet = child_port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), child_key);
        sender
            .push(
                DeliveryCommand::ChildInlineTail {
                    parent_byte_offset: 0,
                    child_key,
                    child_target_offset: chunk_len as u64,
                    tail_length: 64,
                }
                .into(),
            )
            .expect("push ChildInlineTail failed");
        tail_reader.wait_and_verify().await;

        // Subsequent `Data` carrying valid payload data fails with `failed.status` instead of
        // supplying pages.
        let parent_reader = spawn_reader_expect_error(&parent_vmo, 0, chunk_len, fail_status);
        env.wait_for_page_request(0..chunk_len as u64);
        let mut payload = sender.reserve_payload(chunk_len).expect("reserve Data payload");
        payload.data().copy_from_slice(&env.blob_data[..chunk_len]);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk_len as u32,
                    offset,
                }
                .into(),
            )
            .expect("commit Data failed");
        parent_reader.wait_and_verify().await;

        // Dropping `parent_vmo` keeps `TEST_VMO_KEY` alive while `retained_parent` is held;
        // dropping `retained_parent` then evicts it immediately.
        cache.unregister_child_vmo(child_key);
        drop(child_vmo);
        drop(parent_vmo);
        while cache.state.lock().blob_states_by_key.get(&TEST_VMO_KEY).is_some_and(
            |s| matches!(s, BlobState::Failed(f) if f.retain_state & WATCHING_ZERO_CHILDREN != 0),
        ) {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert!(matches!(
            cache.state.lock().blob_states_by_key.get(&TEST_VMO_KEY),
            Some(BlobState::Failed(f)) if f.retain_state == 1
        ));
        drop(retained_parent);
        env.close_signal.take().expect("missing close_signal").await.expect("expected Close");
        assert!(cache.state.lock().blob_states_by_key.is_empty());

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_deliver_pages_on_failed_blob_only_fails_chunk_range() {
        let page_size = zx::system_get_page_size() as usize;
        let chunk_len = std::cmp::max(BLOCK_SIZE, page_size);
        let fail_status = zx::Status::IO_DATA_INTEGRITY;
        let env = TestEnv::new((chunk_len * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let cache = &env.pager_and_verifier.cache;

        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
            .expect("initial register_blob failed");
        cache.fail_blob(TEST_VMO_KEY, fail_status).expect("fail_blob failed");

        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            env.delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo failed"),
            storage_units::page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");

        // Park two readers on disjoint chunks of the `Failed` blob.
        let chunk0_reader = spawn_reader_expect_error(&vmo, 0, chunk_len, fail_status);
        env.wait_for_page_request(0..chunk_len as u64);

        let vmo_chunk1 =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo failed");
        let expected_chunk1 = env.blob_data[chunk_len..chunk_len * 2].to_vec();
        let chunk1_reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; chunk_len];
            vmo_chunk1.read(&mut buf, chunk_len as u64).expect("recovered chunk 1 read failed");
            assert_eq!(buf, expected_chunk1);
        });
        env.wait_for_page_request(chunk_len as u64..(chunk_len * 2) as u64);

        // Delivering `Data` for chunk 0 while `Failed` must fail chunk 0 without failing chunk 1.
        let mut payload = sender.reserve_payload(chunk_len).expect("reserve chunk 0 payload");
        payload.data().copy_from_slice(&env.blob_data[..chunk_len]);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk_len as u32,
                    offset,
                }
                .into(),
            )
            .expect("commit chunk 0 Data failed");
        chunk0_reader.wait_and_verify().await;

        // Recovering via `RegisterBlob` and supplying chunk 1 must let `chunk1_reader` succeed
        // (proving chunk 0's `Data` did not issue whole-VMO `ZX_PAGER_OP_FAIL`).
        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), page_size)
            .expect("recovery register_blob failed");
        let mut payload = sender.reserve_payload(chunk_len).expect("reserve chunk 1 payload");
        payload.data().copy_from_slice(&env.blob_data[chunk_len..chunk_len * 2]);
        let offset = payload.offset();
        payload
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: chunk_len as u64,
                    length: chunk_len as u32,
                    offset,
                }
                .into(),
            )
            .expect("commit chunk 1 Data failed");
        fasync::unblock(move || chunk1_reader.join().expect("chunk1_reader panicked")).await;

        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_range_scopes_failure_without_poisoning_blob() {
        let chunk_len = BLOCK_SIZE;
        let env = TestEnv::new((chunk_len * 2) as u64).await;
        let vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let mut sender = env.delivery_sender();
        env.register_blob(&mut sender, chunk_len as u32).await;

        // Park readers on chunk 0 and chunk 1.
        let chunk0_reader = spawn_reader_expect_error(&vmo, 0, chunk_len, zx::Status::IO);
        env.wait_for_page_request(0..chunk_len as u64);

        let vmo_chunk1 =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo failed");
        let expected_chunk1 = env.blob_data[chunk_len..chunk_len * 2].to_vec();
        let chunk1_reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; chunk_len];
            vmo_chunk1.read(&mut buf, chunk_len as u64).expect("chunk 1 read failed");
            assert_eq!(buf, expected_chunk1);
        });
        env.wait_for_page_request(chunk_len as u64..(chunk_len * 2) as u64);

        // Failing chunk 0 via `FailRange` unblocks `chunk0_reader` with `IO` without poisoning
        // the cached blob or failing chunk 1.
        sender
            .push(
                DeliveryCommand::FailRange {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk_len as u32,
                    status: zx::Status::IO,
                }
                .into(),
            )
            .expect("push FailRange failed");
        chunk0_reader.wait_and_verify().await;

        // Blob remains `Ready`: subsequent `create_vmo` succeeds.
        let vmo2 =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("reopen must succeed");

        // Delivering chunk 1 completes `chunk1_reader`.
        let mut payload1 = sender.reserve_payload(chunk_len).expect("reserve chunk 1 payload");
        payload1.data().copy_from_slice(&env.blob_data[chunk_len..chunk_len * 2]);
        let off1 = payload1.offset();
        payload1
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: chunk_len as u64,
                    length: chunk_len as u32,
                    offset: off1,
                }
                .into(),
            )
            .expect("commit chunk 1 Data failed");
        fasync::unblock(move || chunk1_reader.join().expect("chunk1_reader panicked")).await;

        // Retrying chunk 0 generates a new page fault and succeeds once delivered.
        let vmo2_dup = vmo2.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo2");
        let expected_chunk0 = env.blob_data[..chunk_len].to_vec();
        let retry_reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; chunk_len];
            vmo2_dup.read(&mut buf, 0).expect("retry chunk 0 read failed");
            assert_eq!(buf, expected_chunk0);
        });
        env.wait_for_page_request(0..chunk_len as u64);

        let mut payload0 = sender.reserve_payload(chunk_len).expect("reserve chunk 0 payload");
        payload0.data().copy_from_slice(&env.blob_data[..chunk_len]);
        let off0 = payload0.offset();
        payload0
            .commit(
                DeliveryCommand::Data {
                    key: TEST_VMO_KEY,
                    target_offset: 0,
                    length: chunk_len as u32,
                    offset: off0,
                }
                .into(),
            )
            .expect("commit chunk 0 Data failed");
        fasync::unblock(move || retry_reader.join().expect("retry_reader panicked")).await;

        drop(vmo2);
        drop(vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_fail_range_unblocks_child_vmo_range_without_poisoning_parent() {
        let chunk_len = BLOCK_SIZE;
        let env = TestEnv::new((chunk_len * 2) as u64).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");
        let mut sender = env.delivery_sender();
        env.register_blob(&mut sender, chunk_len as u32).await;

        let child_port = zx::Port::create();
        let child_key = env.pager_and_verifier.cache.state.lock().generate_key();
        let child_vmo = env
            .pager_and_verifier
            .cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, (chunk_len * 2) as u64)
            .expect("create child VMO failed");
        let child_dup =
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");
        env.pager_and_verifier.cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_dup,
            (chunk_len * 2) as u64,
        );

        let child0_reader =
            spawn_reader_expect_error(&child_vmo, 0, chunk_len, zx::Status::IO_DATA_INTEGRITY);
        wait_for_page_request(&child_port, child_key, 0..chunk_len as u64);

        let child_vmo1 =
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate child_vmo");
        let expected_chunk1 = env.blob_data[chunk_len..chunk_len * 2].to_vec();
        let child1_reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; chunk_len];
            child_vmo1.read(&mut buf, chunk_len as u64).expect("child chunk 1 read failed");
            assert_eq!(buf, expected_chunk1);
        });
        wait_for_page_request(&child_port, child_key, chunk_len as u64..(chunk_len * 2) as u64);

        sender
            .push(
                DeliveryCommand::FailRange {
                    key: child_key,
                    target_offset: 0,
                    length: chunk_len as u32,
                    status: zx::Status::IO_DATA_INTEGRITY,
                }
                .into(),
            )
            .expect("push FailRange failed");
        child0_reader.wait_and_verify().await;

        // Deliver child chunk 1 mapped over parent chunk 1 (`[chunk_len..chunk_len * 2)`).
        let mut payload1 = sender.reserve_payload(chunk_len).expect("reserve child chunk 1");
        payload1.data().copy_from_slice(&env.blob_data[chunk_len..chunk_len * 2]);
        let off1 = payload1.offset();
        payload1
            .commit(
                DeliveryCommand::ChildData {
                    parent_offset: chunk_len as u64,
                    offset: off1,
                    length: chunk_len as u32,
                    child_key,
                    child_target_offset: chunk_len as u64,
                    in_chunk_offset: 0,
                    child_length: chunk_len as u32,
                }
                .into(),
            )
            .expect("commit child chunk 1 failed");
        fasync::unblock(move || child1_reader.join().expect("child1_reader panicked")).await;

        // Parent remains `Ready`.
        let parent_reopen = env
            .pager_and_verifier
            .create_vmo(&env.valid_root)
            .await
            .expect("parent should remain Ready");

        // Validate error and expired-key handling in `Cache::fail_range`.
        let page = storage_units::page_size().get() as u32;
        assert!(
            env.pager_and_verifier.cache.fail_range(u64::MAX, 0, page, zx::Status::IO).is_err()
        );
        assert!(
            env.pager_and_verifier.cache.fail_range(child_key, 1, page, zx::Status::IO).is_err()
        );
        assert!(env.pager_and_verifier.cache.fail_range(child_key, 0, 1, zx::Status::IO).is_err());

        env.pager_and_verifier.cache.unregister_child_vmo(child_key);
        env.pager_and_verifier
            .cache
            .fail_range(child_key, 0, page, zx::Status::IO)
            .expect("expired child key should be ignored");

        drop(parent_reopen);
        drop(child_vmo);
        drop(parent_vmo);
        env.teardown().await;
    }

    // Minimal valid raw LZ4 block encoder for repeating `val` `len` times (`len >= 16`).
    fn encode_lz4_rle_block(val: u8, len: usize) -> Vec<u8> {
        assert!(len >= 16);
        let match_len = len - 6;
        let mut out = Vec::new();
        let extra = match_len - 4;
        if extra < 15 {
            out.push((1u8 << 4) | (extra as u8));
            out.push(val);
            out.extend_from_slice(&1u16.to_le_bytes());
        } else {
            out.push(0x1f);
            out.push(val);
            out.extend_from_slice(&1u16.to_le_bytes());
            let mut rem = extra - 15;
            while rem >= 255 {
                out.push(255);
                rem -= 255;
            }
            out.push(rem as u8);
        }
        out.push(0x50);
        out.extend_from_slice(&[val; 5]);
        out
    }

    #[fuchsia::test]
    async fn test_file_session_create_compressed_vmo_and_parent_vmo_registration() {
        let mut env = TestEnv::new(64 * 1024).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo failed");

        let (session1, server1) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier
            .open_child_session(&env.valid_root, server1)
            .expect("open_child_session 1");
        let (session2, server2) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier
            .open_child_session(&env.valid_root, server2)
            .expect("open_child_session 2");

        let child_mapping_vmo = env.child_mapping_vmo.take().unwrap().await.expect("mapping vmo");
        let child_receiver = vmo_fifo::Receiver::<mapping::RawMappingCommand>::new(
            child_mapping_vmo,
            mapping::PENDING_COMMANDS_CAPACITY,
        )
        .expect("child Receiver");

        // Invalid specs must be rejected BEFORE registering `parent_vmo`.
        let bad_specs = [
            // Invalid block_size
            (
                8192u64,
                fmapping::ErofsCompressedSpec {
                    image_offset: 0,
                    zmap_offset: 4096,
                    zmap_length: 16,
                    block_size: 3000,
                    layout: fmapping::ErofsZmapLayout::Full,
                    zero_padding: true,
                },
            ),
            // Wrong zmap_length
            (
                8192u64,
                fmapping::ErofsCompressedSpec {
                    image_offset: 0,
                    zmap_offset: 4096,
                    zmap_length: 8,
                    block_size: 4096,
                    layout: fmapping::ErofsZmapLayout::Full,
                    zero_padding: true,
                },
            ),
            // Zmap extends past parent_len (64 KiB)
            (
                8192u64,
                fmapping::ErofsCompressedSpec {
                    image_offset: 0,
                    zmap_offset: 64 * 1024 - 8,
                    zmap_length: 16,
                    block_size: 4096,
                    layout: fmapping::ErofsZmapLayout::Full,
                    zero_padding: true,
                },
            ),
        ];
        for (size, bad_spec) in bad_specs {
            assert_eq!(
                session1.create_compressed_vmo(size, &bad_spec).await.unwrap().unwrap_err(),
                zx::Status::INVALID_ARGS.into_raw()
            );
        }
        assert_eq!(env.register_vmo_calls.load(Ordering::Relaxed), 0);

        // Valid spec (also testing non-4096 block_size = 512!). Racing concurrent first calls
        // across `session1` and `session2` must serialize `RegisterVmo` so only one FIDL call is
        // issued for the parent `CachedBlob`.
        let valid_spec = fmapping::ErofsCompressedSpec {
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 64, // 8 lclusters * 8B for Full layout
            block_size: 512,
            layout: fmapping::ErofsZmapLayout::Full,
            zero_padding: true,
        };
        let (res1, res2) = futures::future::join(
            session1.create_compressed_vmo(4096, &valid_spec),
            session2.create_compressed_vmo(4096, &valid_spec),
        )
        .await;
        let (key1, vmo1) = res1.unwrap().expect("create_compressed_vmo 1");
        let (key2, vmo2) = res2.unwrap().expect("create_compressed_vmo 2");
        assert!(!vmo1.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert!(!vmo2.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert_eq!(env.register_vmo_calls.load(Ordering::Relaxed), 1);
        let cloned_reg_vmo = {
            let reg = env.registered_vmos.lock();
            let reg_vmo = reg.get(&TEST_VMO_KEY).expect("parent VMO should be registered");
            let rights = reg_vmo.basic_info().unwrap().rights;
            assert!(rights.contains(zx::Rights::READ));
            assert!(!rights.contains(zx::Rights::WRITE));
            reg_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
        };

        // Subsequent calls on an existing session reuse the cached registration lock-free.
        let (key1b, vmo1b) = session1
            .create_compressed_vmo(4096, &valid_spec)
            .await
            .unwrap()
            .expect("create_compressed_vmo 1b");
        assert_eq!(env.register_vmo_calls.load(Ordering::Relaxed), 1);

        // Drain the 3 `ChildCompressed` payload commands from the child mapping FIFO.
        let mut seen_keys = HashSet::new();
        for _ in 0..3 {
            let msg = child_receiver.claim().expect("claim ChildCompressed");
            match mapping::MappingCommand::decode(&msg).unwrap() {
                mapping::MappingCommand::Payload {
                    key,
                    payload:
                        mapping::MappingPayload::ChildCompressed { parent_key, stored_size, .. },
                } => {
                    seen_keys.insert(key);
                    assert_eq!(parent_key, TEST_VMO_KEY);
                    assert_eq!(stored_size, 4096);
                }
                other => panic!("unexpected mapping cmd: {other:?}"),
            }
            msg.pop().expect("pop ChildCompressed");
        }
        assert_eq!(seen_keys, HashSet::from([key1, key1b, key2]));

        // Dropping both sessions while `parent_vmo` keeps `CachedBlob` alive leaves the parent VMO
        // registered, so a later session reuses it without another `RegisterVmo` RPC.
        drop(session1);
        let closed_keys = HashSet::from([
            claim_close_blob(&child_receiver).await,
            claim_close_blob(&child_receiver).await,
        ]);
        assert_eq!(closed_keys, HashSet::from([key1, key1b]));
        drop(session2);
        assert_eq!(claim_close_blob(&child_receiver).await, key2);
        assert_eq!(env.close_vmo_calls.load(Ordering::Relaxed), 0);

        let (session3, server3) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier
            .open_child_session(&env.valid_root, server3)
            .expect("open_child_session 3");
        let (key3, vmo3) = session3
            .create_compressed_vmo(4096, &valid_spec)
            .await
            .unwrap()
            .expect("create_compressed_vmo 3");
        assert_eq!(env.register_vmo_calls.load(Ordering::Relaxed), 1);
        let msg = child_receiver.claim().expect("claim ChildCompressed 3");
        msg.pop().expect("pop ChildCompressed 3");
        drop(session3);
        assert_eq!(claim_close_blob(&child_receiver).await, key3);
        assert_eq!(env.close_vmo_calls.load(Ordering::Relaxed), 0);

        // Dropping `parent_vmo` lets `ZX_VMO_ZERO_CHILDREN` fire (confirming the duplicated
        // read-only handle does not block eviction), dropping `CachedBlob`, detaching the VMO from
        // the pager, and sending `CloseVmo`. Even while a cloned driver handle (`cloned_reg_vmo`)
        // remains alive, reads fail synchronously with `ZX_ERR_BAD_STATE` and
        // `ZX_PAGER_VMO_COMPLETE` is emitted instead of hanging on an expired `vmo_key`.
        drop((vmo1, vmo1b, vmo2, vmo3, parent_vmo));
        env.close_signal.take().expect("Missing close signal").await.expect("close failed");
        while env.close_vmo_calls.load(Ordering::Relaxed) == 0 {
            fasync::Timer::new(zx::MonotonicDuration::from_millis(5)).await;
        }
        assert_eq!(env.close_vmo_calls.load(Ordering::Relaxed), 1);
        assert!(env.registered_vmos.lock().is_empty());
        assert_eq!(cloned_reg_vmo.read(&mut [0u8; 4096], 0), Err(zx::Status::BAD_STATE));
        let complete_packet = env
            .pager_and_verifier
            .cache
            .port
            .wait(zx::MonotonicInstant::INFINITE_PAST)
            .expect("expected ZX_PAGER_VMO_COMPLETE after detach_vmo");
        assert_eq!(complete_packet.key(), TEST_VMO_KEY);
        let zx::PacketContents::Pager(pager_packet) = complete_packet.contents() else {
            panic!("expected pager packet, got {:?}", complete_packet.contents());
        };
        assert_eq!(pager_packet.command(), ZX_PAGER_VMO_COMPLETE);
        drop(cloned_reg_vmo);

        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_deliver_child_compressed_pages_end_to_end_and_errors() {
        // Parent blob of 96 KiB (3 x 32 KiB Merkle chunks):
        // - Chunk 0 (0..32768): offset 0..4096 holds zero-padded LZ4 block decompressing to
        //   8192 bytes of 0x5A; offset 4096..8192 holds corrupt LZ4 bytes (Merkle-valid!).
        // - Chunk 2 (65536..98304): offset 0..4096 holds plain bytes 0x3C.
        let chunk_size = 32 * 1024usize;
        let mut blob_data = vec![0u8; 3 * chunk_size];
        let lz4_good = encode_lz4_rle_block(0x5A, 8192);
        let pad_start = 4096 - lz4_good.len();
        blob_data[pad_start..4096].copy_from_slice(&lz4_good);
        blob_data[4096..8192].fill(0xFF); // valid Merkle bytes, invalid LZ4 stream
        blob_data[2 * chunk_size..2 * chunk_size + 4096].fill(0x3C);

        let env = TestEnv::new_with_data(blob_data.clone()).await;
        let parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo");
        let cache = &env.pager_and_verifier.cache;
        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&env.valid_leaves[..]), chunk_size)
            .expect("register_blob");

        // Register a compressed child VMO of unaligned size 15_000 bytes (4 pages: 0..16384):
        // - 0..8192: CompressedLz4 (0x5A) from run 0 offset 0..4096
        // - 8192..12288: Sparse (0x00)
        // - 12288..15000: Plain (0x3C) from run 1 offset 0..2712 (tail 15000..16384 zeroed)
        let child_size = 15_000u64;
        let child_key = 9001u64;
        let child_port = zx::Port::create();
        let child_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, child_size)
            .expect("create child VMO");
        cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            child_size,
        );

        let mut sender = env.delivery_sender();

        // 1. Happy path: K=2 disjoint verified parent runs (chunk 0 + chunk 2).
        let reader_vmo = child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader_thread = std::thread::spawn(move || {
            let mut out = vec![0u8; 16384];
            reader_vmo.read(&mut out, 0).expect("child read failed");
            out
        });
        let packet = child_port.wait(zx::MonotonicInstant::INFINITE).expect("wait child port");
        assert_eq!(packet.key(), child_key);

        let runs = [
            erofs_zmap::RawParentRun::new(0, chunk_size as u32),
            erofs_zmap::RawParentRun::new((2 * chunk_size) as u64, chunk_size as u32),
        ];
        let extents = [
            erofs_zmap::RawWindowExtent::compressed_lz4(8192, 0, 4096),
            erofs_zmap::RawWindowExtent::sparse(4096),
            erofs_zmap::RawWindowExtent::plain(2712, chunk_size as u32),
        ];
        let header = erofs_zmap::CompressedWindowHeader::new(2, 3, true, 0);
        let mut meta_page = [0u8; erofs_zmap::METADATA_PAGE_SIZE];
        erofs_zmap::encode_window_metadata(&header, &runs, &extents, &mut meta_page).unwrap();

        let total_len = 2 * chunk_size + erofs_zmap::METADATA_PAGE_SIZE;
        let mut payload = sender.reserve_payload(total_len).expect("reserve_payload");
        let off = payload.offset();
        payload.data().subslice_mut(0..chunk_size).copy_from_slice(&blob_data[0..chunk_size]);
        payload
            .data()
            .subslice_mut(chunk_size..2 * chunk_size)
            .copy_from_slice(&blob_data[2 * chunk_size..3 * chunk_size]);
        payload.data().subslice_mut(2 * chunk_size..total_len).copy_from_slice(&meta_page);
        payload
            .commit(
                DeliveryCommand::ChildCompressedData {
                    child_key,
                    offset: off,
                    length: total_len as u32,
                    child_target_offset: 0,
                    child_length: 16384,
                }
                .into(),
            )
            .expect("commit ChildCompressedData");

        let out = fasync::unblock(move || reader_thread.join().unwrap()).await;
        assert_eq!(&out[0..8192], &vec![0x5Au8; 8192][..]);
        assert_eq!(&out[8192..12288], &vec![0u8; 4096][..]);
        assert_eq!(&out[12288..15000], &vec![0x3Cu8; 2712][..]);
        assert_eq!(&out[15000..16384], &vec![0u8; 1384][..]);

        // Verify page fault metrics recorded the 4 supplied pages.
        assert_eq!(cache.page_fault_counter.read_faults(Ordering::Relaxed), 4);
        assert_eq!(cache.page_fault_counter.read_refaults(Ordering::Relaxed), 0);

        // Verify COW clone of the compressed child VMO reads identical data.
        let cow = child_vmo
            .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, child_size)
            .expect("create COW clone");
        let mut cow_buf = vec![0u8; 4096];
        cow.read(&mut cow_buf, 0).expect("read COW clone");
        assert_eq!(cow_buf, vec![0x5Au8; 4096]);
        drop(cow);

        // 2. Error cases on a fresh child VMO:
        //    (a) Merkle corruption -> ZX_ERR_IO_DATA_INTEGRITY
        //    (b) Corrupt LZ4 stream (on Merkle-valid bytes) -> ZX_ERR_IO_DATA_INTEGRITY
        //    (c) Driver I/O error propagation -> ZX_ERR_IO
        let err_key = 9002u64;
        let err_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, err_key, 3 * 4096)
            .expect("create err child VMO");
        cache.register_child_vmo(
            TEST_VMO_KEY,
            err_key,
            err_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            3 * 4096,
        );

        // (a) Page 0: Merkle corruption (flip 1 byte in chunk 0).
        let r0 = spawn_reader_expect_error(&err_vmo, 0, 4096, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let bad_run = [erofs_zmap::RawParentRun::new(0, chunk_size as u32)];
        let bad_ext = [erofs_zmap::RawWindowExtent::compressed_lz4(8192, 0, 4096)];
        let bad_hdr = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        erofs_zmap::encode_window_metadata(&bad_hdr, &bad_run, &bad_ext, &mut meta_page).unwrap();
        let mut corrupt_chunk = blob_data[0..chunk_size].to_vec();
        corrupt_chunk[0] ^= 0x01;
        let len1 = chunk_size + erofs_zmap::METADATA_PAGE_SIZE;
        let mut payload = sender.reserve_payload(len1).unwrap();
        let off = payload.offset();
        payload.data().subslice_mut(0..chunk_size).copy_from_slice(&corrupt_chunk);
        payload.data().subslice_mut(chunk_size..len1).copy_from_slice(&meta_page);
        payload
            .commit(
                DeliveryCommand::ChildCompressedData {
                    child_key: err_key,
                    offset: off,
                    length: len1 as u32,
                    child_target_offset: 0,
                    child_length: 4096,
                }
                .into(),
            )
            .unwrap();
        r0.wait_and_verify().await;

        // (b) Page 1: Valid Merkle chunk 0, pointing at corrupt LZ4 block at offset 4096.
        let r1 = spawn_reader_expect_error(&err_vmo, 4096, 4096, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let bad_lz4_ext = [erofs_zmap::RawWindowExtent::compressed_lz4(4096, 4096, 4096)];
        let bad_lz4_hdr = erofs_zmap::CompressedWindowHeader::new(1, 1, false, 4096);
        erofs_zmap::encode_window_metadata(&bad_lz4_hdr, &bad_run, &bad_lz4_ext, &mut meta_page)
            .unwrap();
        let mut payload = sender.reserve_payload(len1).unwrap();
        let off = payload.offset();
        payload.data().subslice_mut(0..chunk_size).copy_from_slice(&blob_data[0..chunk_size]);
        payload.data().subslice_mut(chunk_size..len1).copy_from_slice(&meta_page);
        payload
            .commit(
                DeliveryCommand::ChildCompressedData {
                    child_key: err_key,
                    offset: off,
                    length: len1 as u32,
                    child_target_offset: 4096,
                    child_length: 4096,
                }
                .into(),
            )
            .unwrap();
        r1.wait_and_verify().await;

        // (c) Page 2: Driver I/O error propagation via `DeliveryCommand::FailRange`.
        let r2 = spawn_reader_expect_error(&err_vmo, 8192, 4096, zx::Status::IO);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        sender
            .push(
                RawDeliveryCommand::from(DeliveryCommand::FailRange {
                    key: err_key,
                    target_offset: 8192,
                    length: 4096,
                    status: zx::Status::IO,
                })
                .with_trace_flow_id(0xDEAD),
            )
            .unwrap();
        r2.wait_and_verify().await;

        // 3. Large (> 1 MiB) highly-compressible window succeeds across bounded transfer chunks.
        let large_key = 9003u64;
        let large_size = (compressed_child::MAX_COMPRESSED_CHILD_WINDOW_BYTES as u64) + 512 * 1024;
        let large_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, large_key, large_size)
            .expect("create large child VMO");
        cache.register_child_vmo(
            TEST_VMO_KEY,
            large_key,
            large_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            large_size,
        );
        let large_vmo_reader = large_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let large_reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; large_size as usize];
            large_vmo_reader.read(&mut buf, 0).expect("read >1 MiB compressed child VMO");
            buf
        });
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();

        let large_runs = [erofs_zmap::RawParentRun::new(0, chunk_size as u32)];
        // Repeat the same verified 8 KiB LZ4 extent (at offset 0 in chunk 0) 192 times = 1.5 MiB.
        let num_extents = (large_size / 8192) as usize;
        let large_extents =
            vec![erofs_zmap::RawWindowExtent::compressed_lz4(8192, 0, 4096); num_extents];
        let large_header = erofs_zmap::CompressedWindowHeader::new(1, num_extents as u16, true, 0);
        erofs_zmap::encode_window_metadata(
            &large_header,
            &large_runs,
            &large_extents,
            &mut meta_page,
        )
        .unwrap();
        let mut payload = sender.reserve_payload(len1).unwrap();
        let off = payload.offset();
        payload.data().subslice_mut(0..chunk_size).copy_from_slice(&blob_data[0..chunk_size]);
        payload.data().subslice_mut(chunk_size..len1).copy_from_slice(&meta_page);
        payload
            .commit(
                DeliveryCommand::ChildCompressedData {
                    child_key: large_key,
                    offset: off,
                    length: len1 as u32,
                    child_target_offset: 0,
                    child_length: large_size as u32,
                }
                .into(),
            )
            .unwrap();
        let large_out = fasync::unblock(move || large_reader.join().unwrap()).await;
        assert_eq!(large_out.len(), large_size as usize);
        assert!(large_out.iter().all(|&b| b == 0x5A));

        cache.unregister_child_vmo(child_key);
        cache.unregister_child_vmo(err_key);
        cache.unregister_child_vmo(large_key);
        drop(child_vmo);
        drop(err_vmo);
        drop(large_vmo);
        drop(parent_vmo);
        env.teardown().await;
    }

    #[fuchsia::test]
    async fn test_deliver_child_compressed_pages_worker_vmo_zero_idle_committed_bytes() {
        // Parent blob of 64 KiB (2 x 32 KiB Merkle chunks):
        // - 0..4096: zero-padded LZ4 block decompressing to 8 KiB of 0x5A
        // - 4096..8192: zero-padded LZ4 block decompressing to 128 KiB of 0x7E (exercises large
        //   VMO-backed `VmoScratch` > 64 KiB without heap allocations)
        // - 8192..12288: corrupt LZ4 bytes (Merkle-valid)
        let chunk_size = 32 * 1024usize;
        let mut blob_data = vec![0u8; 2 * chunk_size];
        let lz4_8k = encode_lz4_rle_block(0x5A, 8192);
        blob_data[4096 - lz4_8k.len()..4096].copy_from_slice(&lz4_8k);
        let lz4_128k = encode_lz4_rle_block(0x7E, 128 * 1024);
        assert!(lz4_128k.len() <= 4096);
        blob_data[8192 - lz4_128k.len()..8192].copy_from_slice(&lz4_128k);
        blob_data[8192..12288].fill(0xFF);

        let blob_size = blob_data.len() as u64;
        let (root, leaf_hashes) =
            fuchsia_merkle::MerkleRootBuilder::new(Vec::new()).complete(&blob_data);
        let valid_root: [u8; 32] = root.into();
        let mut valid_leaves = Vec::new();
        for hash in &leaf_hashes {
            valid_leaves.extend_from_slice(hash.as_bytes());
        }

        let (mapping_session, mut session_stream) =
            fidl::endpoints::create_proxy_and_stream::<fmapping::MappingSessionMarker>();
        let scope = fasync::Scope::new();
        let _mapping_task = fasync::Task::spawn(async move {
            while let Ok(Some(request)) = session_stream.try_next().await {
                match request {
                    fmapping::MappingSessionRequest::Open { responder, .. } => {
                        let _ = responder.send(Ok(blob_size));
                    }
                    fmapping::MappingSessionRequest::Close { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });

        let delivery_vmo = zx::Vmo::create(mapping::DELIVERY_VMO_SIZE).unwrap();
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();
        let payload_region_offset = receiver.payload_region_offset() as u64;

        let pager = Arc::new(zx::Pager::create(zx::PagerOptions::empty()).unwrap());
        let port = zx::Port::create();
        let (mapper_session, _mapper_server) =
            fidl::endpoints::create_proxy::<fblock::MapperSessionMarker>();
        let cache = Arc::new(Cache::new(
            mapping_session,
            mapper_session,
            pager,
            port,
            delivery_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            scope.to_handle(),
            0,
            PageFaultCounter::new().unwrap(),
        ));

        let parent_vmo = cache.open_vmo(&valid_root).await.expect("open_vmo");
        cache
            .register_blob(TEST_VMO_KEY, PtrByteSlice::from(&valid_leaves[..]), chunk_size)
            .expect("register_blob");

        let mut worker = delivery::CompressedWorkerState::new();
        assert_eq!(worker.committed_bytes(), 0);

        let child_port = zx::Port::create();
        let child_key = 9101u64;
        let child_size = 256 * 1024u64;
        let child_vmo = cache
            .pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, child_key, child_size)
            .expect("create child VMO");
        cache.register_child_vmo(
            TEST_VMO_KEY,
            child_key,
            child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            child_size,
        );

        let push_and_deliver = |sender: &mut SyncSender<RawDeliveryCommand>,
                                worker: &mut delivery::CompressedWorkerState,
                                run_data: &[u8],
                                header: &erofs_zmap::CompressedWindowHeader,
                                runs: &[erofs_zmap::RawParentRun],
                                extents: &[erofs_zmap::RawWindowExtent],
                                target_offset: u64,
                                target_len: u32| {
            let mut meta_page = [0u8; erofs_zmap::METADATA_PAGE_SIZE];
            erofs_zmap::encode_window_metadata(header, runs, extents, &mut meta_page).unwrap();
            let total_len = run_data.len() + erofs_zmap::METADATA_PAGE_SIZE;
            let mut payload = sender.reserve_payload(total_len).unwrap();
            let off = payload.offset();
            payload.data().subslice_mut(0..run_data.len()).copy_from_slice(run_data);
            payload.data().subslice_mut(run_data.len()..total_len).copy_from_slice(&meta_page);
            payload
                .commit(
                    DeliveryCommand::ChildCompressedData {
                        child_key,
                        offset: off,
                        length: total_len as u32,
                        child_target_offset: target_offset,
                        child_length: target_len,
                    }
                    .into(),
                )
                .unwrap();
            let msg = receiver.claim().unwrap();
            cache.deliver_child_compressed_pages(
                delivery::ChildCompressedData::new(
                    msg,
                    child_key,
                    off,
                    total_len as u32,
                    target_offset,
                    target_len,
                ),
                worker,
            )
        };

        let runs = [erofs_zmap::RawParentRun::new(0, chunk_size as u32)];

        // 1. Partial boundary decompression of a 128 KiB compressed extent into a single 4 KiB
        //    page at offset 4096 (exercises `VmoScratch` > 64 KiB + coalesced decommit).
        let reader_vmo = child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader = std::thread::spawn(move || {
            let mut out = vec![0u8; 4096];
            reader_vmo.read(&mut out, 4096).expect("partial 128 KiB boundary read");
            out
        });
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let hdr_partial = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        let ext_partial = [erofs_zmap::RawWindowExtent::compressed_lz4(128 * 1024, 4096, 4096)];
        push_and_deliver(
            &mut sender,
            &mut worker,
            &blob_data[..chunk_size],
            &hdr_partial,
            &runs,
            &ext_partial,
            4096,
            4096,
        )
        .expect("partial 128 KiB delivery failed");
        let out = fasync::unblock(move || reader.join().unwrap()).await;
        assert_eq!(out, vec![0x7Eu8; 4096]);
        assert_eq!(worker.committed_bytes(), 0, "worker VMO must be decommitted after VmoScratch");
        assert!(
            delivery_vmo.info().unwrap().committed_bytes <= payload_region_offset,
            "delivery VMO payload must be transferred out cleanly"
        );

        // 2. Error after `VmoScratch` commits pages: head extent succeeds via `VmoScratch`, tail
        //    extent has corrupt LZ4 bytes -> must fail cleanly and decommit staging, scratch, and
        //    transfer regions.
        let r_err =
            spawn_reader_expect_error(&child_vmo, 128 * 1024, 8192, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let hdr_err = erofs_zmap::CompressedWindowHeader::new(1, 2, true, 128 * 1024 - 4096);
        let ext_err = [
            erofs_zmap::RawWindowExtent::compressed_lz4(8192, 0, 4096),
            erofs_zmap::RawWindowExtent::compressed_lz4(4096, 8192, 4096),
        ];
        assert!(
            push_and_deliver(
                &mut sender,
                &mut worker,
                &blob_data[..chunk_size],
                &hdr_err,
                &runs,
                &ext_err,
                128 * 1024,
                8192,
            )
            .is_err()
        );
        r_err.wait_and_verify().await;
        assert_eq!(
            worker.committed_bytes(),
            0,
            "worker VMO must retain 0 committed bytes after decompress error"
        );

        // 3. Merkle verification failure -> must decommit staging cleanly.
        let r_merkle =
            spawn_reader_expect_error(&child_vmo, 192 * 1024, 4096, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let mut corrupt_chunk = blob_data[..chunk_size].to_vec();
        corrupt_chunk[0] ^= 0x01;
        let hdr_merkle = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 192 * 1024);
        let ext_merkle = [erofs_zmap::RawWindowExtent::compressed_lz4(8192, 0, 4096)];
        assert!(
            push_and_deliver(
                &mut sender,
                &mut worker,
                &corrupt_chunk,
                &hdr_merkle,
                &runs,
                &ext_merkle,
                192 * 1024,
                4096,
            )
            .is_err()
        );
        r_merkle.wait_and_verify().await;
        assert_eq!(
            worker.committed_bytes(),
            0,
            "worker VMO must retain 0 committed bytes after Merkle error"
        );

        // 4. Invalid payloads (`<= METADATA_PAGE_SIZE` with committed pages, and out-of-bounds
        //    `> MAX_COMPRESSED_STAGING_BYTES`) are rejected with `IO_DATA_INTEGRITY`, decommit
        //    valid `delivery_vmo` pages, and leave 0 bytes committed in the worker VMO.
        let r_small =
            spawn_reader_expect_error(&child_vmo, 200 * 1024, 4096, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let meta_only_len = erofs_zmap::METADATA_PAGE_SIZE;
        let mut payload = sender.reserve_payload(meta_only_len).unwrap();
        let off = payload.offset();
        payload.data().subslice_mut(0..4096).fill(0xAB);
        payload
            .commit(
                DeliveryCommand::ChildCompressedData {
                    child_key,
                    offset: off,
                    length: meta_only_len as u32,
                    child_target_offset: 200 * 1024,
                    child_length: 4096,
                }
                .into(),
            )
            .unwrap();
        let msg = receiver.claim().unwrap();
        let err = cache
            .deliver_child_compressed_pages(
                delivery::ChildCompressedData::new(
                    msg,
                    child_key,
                    off,
                    meta_only_len as u32,
                    200 * 1024,
                    4096,
                ),
                &mut worker,
            )
            .unwrap_err();
        assert_eq!(status_from_error(&err), zx::Status::IO_DATA_INTEGRITY);
        r_small.wait_and_verify().await;
        assert_eq!(worker.committed_bytes(), 0);
        assert!(
            delivery_vmo.info().unwrap().committed_bytes <= payload_region_offset,
            "invalid payload must be decommitted from delivery VMO"
        );

        let r_big =
            spawn_reader_expect_error(&child_vmo, 204 * 1024, 4096, zx::Status::IO_DATA_INTEGRITY);
        let _ = child_port.wait(zx::MonotonicInstant::INFINITE).unwrap();
        let oversized_len = (compressed_child::MAX_COMPRESSED_STAGING_BYTES + 4096) as u32;
        sender
            .push(
                DeliveryCommand::ChildCompressedData {
                    child_key,
                    offset: 0,
                    length: oversized_len,
                    child_target_offset: 204 * 1024,
                    child_length: 4096,
                }
                .into(),
            )
            .unwrap();
        let msg = receiver.claim().unwrap();
        let err = cache
            .deliver_child_compressed_pages(
                delivery::ChildCompressedData::new(
                    msg,
                    child_key,
                    0,
                    oversized_len,
                    204 * 1024,
                    4096,
                ),
                &mut worker,
            )
            .unwrap_err();
        assert_eq!(status_from_error(&err), zx::Status::IO_DATA_INTEGRITY);
        r_big.wait_and_verify().await;
        assert_eq!(worker.committed_bytes(), 0);

        cache.unregister_child_vmo(child_key);
        drop(child_vmo);
        drop(parent_vmo);
    }

    #[fuchsia::test]
    async fn test_mapper_session_close_detaches_registered_parent_vmos() {
        let mut env = TestEnv::new_with_data(vec![0x33u8; 64 * 1024]).await;
        let _parent_vmo =
            env.pager_and_verifier.create_vmo(&env.valid_root).await.expect("create_vmo");

        let (session, server) = fidl::endpoints::create_proxy::<fmapping::FileSessionMarker>();
        env.pager_and_verifier
            .open_child_session(&env.valid_root, server)
            .expect("open_child_session");
        let valid_spec = fmapping::ErofsCompressedSpec {
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 8,
            block_size: 4096,
            layout: fmapping::ErofsZmapLayout::Full,
            zero_padding: true,
        };
        let (_key, _child_vmo) = session
            .create_compressed_vmo(4096, &valid_spec)
            .await
            .unwrap()
            .expect("create_compressed_vmo");
        let cloned_reg_vmo = env
            .registered_vmos
            .lock()
            .get(&TEST_VMO_KEY)
            .expect("parent VMO registered")
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        // Simulate block driver unbind by dropping the server-side `MapperSession` task while
        // `_parent_vmo`, `session`, and `cloned_reg_vmo` are still alive.
        let mapper_task = std::mem::replace(&mut env.mapper_task, fasync::Task::spawn(async {}));
        let _ = mapper_task.abort().await;

        let complete_packet = loop {
            match env.pager_and_verifier.cache.port.wait(zx::MonotonicInstant::INFINITE_PAST) {
                Ok(packet) => break packet,
                Err(zx::Status::TIMED_OUT) => {
                    fasync::Timer::new(zx::MonotonicDuration::from_millis(5)).await;
                }
                Err(status) => panic!("unexpected port wait status: {status:?}"),
            }
        };
        assert_eq!(complete_packet.key(), TEST_VMO_KEY);
        let zx::PacketContents::Pager(pager_packet) = complete_packet.contents() else {
            panic!("expected pager packet, got {:?}", complete_packet.contents());
        };
        assert_eq!(pager_packet.command(), ZX_PAGER_VMO_COMPLETE);
        assert_eq!(cloned_reg_vmo.read(&mut [0u8; 4096], 0), Err(zx::Status::BAD_STATE));
        assert_eq!(
            session.create_compressed_vmo(4096, &valid_spec).await.unwrap(),
            Err(zx::Status::PEER_CLOSED.into_raw())
        );

        drop((cloned_reg_vmo, _child_vmo, session, _parent_vmo));
        env.teardown().await;
    }
}
