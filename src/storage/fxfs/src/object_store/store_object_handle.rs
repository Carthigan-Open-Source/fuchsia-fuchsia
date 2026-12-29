// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::bitmap::Bitmap;
use crate::checksum::{Checksum, Checksums};
use crate::errors::FxfsError;
use crate::log::*;
use crate::lsm_tree::Query;
use crate::lsm_tree::merge::{Merger, MergerIterator};
use crate::lsm_tree::types::{ItemRef, LayerIterator};
use crate::object_handle::{ObjectHandle, ObjectProperties};
use crate::object_store::allocator::Preallocation;
use crate::object_store::data_object_handle::WRITE_ATTR_BATCH_SIZE;
use crate::object_store::extent_record::{
    ExtentMode, ExtentValue, JOURNAL_CHECKSUM_BYTES_PER_BLOCK, MAX_JOURNAL_BYTES_PER_RANGE,
};
use crate::object_store::object_manager::ObjectManager;
use crate::object_store::object_record::{
    AttributeKey, DirType, ExtendedAttributeValue, ObjectAttributes, ObjectKey, ObjectKeyData,
    ObjectKind, ObjectValue, Timestamp,
};
use crate::object_store::transaction::{
    AssocObj, AssociatedObject, LockKey, Mutation, Options, ReadGuard,
    TRANSACTION_MAX_JOURNAL_USAGE, Transaction, lock_keys,
};
use crate::object_store::{
    AttributeId, Extent, FSCRYPT_KEY_ID, HandleOptions, HandleOwner, LocalHandleOwner,
    ObjectStoreTrait, SymlinkTarget, TrimMode, TrimResult, VOLUME_DATA_KEY_ID, resolve_symlink,
};
use crate::range::RangeExt;
use anyhow::{Context, Error, anyhow, bail, ensure};
use assert_matches::assert_matches;
use futures::future::try_join_all;
use futures::stream::{FuturesOrdered, FuturesUnordered, unfold};
use futures::{Stream, TryStreamExt, try_join};
use fxfs_crypto::{
    Cipher, CipherHolder, CipherSet, EncryptionKey, FindKeyResult, FxfsCipher, KeyPurpose,
    MutPtrByteSlice, WrappedKey, XtsKey,
};
use fxfs_trace::{TraceFutureExt, trace, trace_future_args};
use static_assertions::const_assert;
use std::cmp::min;
use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool, Ordering};
use storage_device::buffer::{Buffer, BufferFuture, BufferRef, MutableBufferRef};
use storage_device::{InlineCryptoOptions, ReadOptions, WriteFlags, WriteOptions};
use storage_units::BlockSize;

use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;

/// Maximum size for an extended attribute name.
pub const MAX_XATTR_NAME_SIZE: usize = 255;
/// Maximum size an extended attribute can be before it's stored in an object attribute instead of
/// inside the record directly.
pub const MAX_INLINE_XATTR_SIZE: usize = 256;
/// Maximum size for an extended attribute value. NB: the maximum size for an extended attribute is
/// 64kB, which we rely on for correctness when deleting attributes, so ensure it's always
/// enforced.
pub const MAX_XATTR_VALUE_SIZE: usize = 64000;

/// Zeroes blocks in 'buffer' based on `bitmap`, one bit per block from start of buffer.
fn apply_bitmap_zeroing(block_size: BlockSize, bitmap: &Bitmap, mut buffer: MutableBufferRef<'_>) {
    let mut buf = buffer.as_mut_ptr_slice();
    let bs = block_size.get() as usize;
    debug_assert_eq!(bitmap.len() as u64 * block_size, buf.len() as u64);
    for range in bitmap.unset_ranges() {
        buf.subslice_mut(range.start * bs..range.end * bs).fill(0);
    }
}

/// When writing, often the logic should be generic over whether or not checksums are generated.
/// This provides that and a handy way to convert to the more general ExtentMode that eventually
/// stores it on disk.
#[derive(Debug, Clone, PartialEq)]
pub enum MaybeChecksums {
    None,
    Fletcher(Vec<Checksum>),
}

impl MaybeChecksums {
    pub fn maybe_as_ref(&self) -> Option<&[Checksum]> {
        match self {
            Self::None => None,
            Self::Fletcher(sums) => Some(&sums),
        }
    }

    pub fn split_off(&mut self, at: usize) -> Self {
        match self {
            Self::None => Self::None,
            Self::Fletcher(sums) => Self::Fletcher(sums.split_off(at)),
        }
    }

    pub fn into_option(self) -> Option<Vec<Checksum>> {
        match self {
            Self::None => None,
            Self::Fletcher(sums) => Some(sums),
        }
    }
}

/// Result of [`StoreObjectHandle::unwrap_fxfs_data_key`].
#[derive(Debug, PartialEq, Eq)]
pub enum FxfsDataKey {
    /// The object is unencrypted (extents use `VOLUME_DATA_KEY_ID`).
    Unencrypted,

    /// The object is encrypted with a software-unwrapped 64-byte two-key `FxfsCipher` key.
    Encrypted { key_id: u64, key: XtsKey },

    /// The object uses an encryption scheme that cannot be represented as a raw `FxfsCipher`
    /// key (e.g. `FscryptInoLblk32File` or inline hardware key slots).
    Unsupported,
}

/// The mode of operation when setting extended attributes. This is the same as the fidl definition
/// but is replicated here so we don't have fuchsia.io structures in the api, so this can be used
/// on host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetExtendedAttributeMode {
    /// Create the extended attribute if it doesn't exist, replace the value if it does.
    Set,
    /// Create the extended attribute if it doesn't exist, fail if it does.
    Create,
    /// Replace the extended attribute value if it exists, fail if it doesn't.
    Replace,
}

impl From<fio::SetExtendedAttributeMode> for SetExtendedAttributeMode {
    fn from(other: fio::SetExtendedAttributeMode) -> SetExtendedAttributeMode {
        match other {
            fio::SetExtendedAttributeMode::Set => SetExtendedAttributeMode::Set,
            fio::SetExtendedAttributeMode::Create => SetExtendedAttributeMode::Create,
            fio::SetExtendedAttributeMode::Replace => SetExtendedAttributeMode::Replace,
        }
    }
}

#[derive(Clone, Copy)]
enum ReadEncryption<'a> {
    Raw,
    Store,
    Cipher(&'a dyn Cipher),
}

#[derive(Clone, Copy)]
enum WriteEncryption<'a> {
    None,
    Store,
    Cipher(&'a dyn Cipher),
}

#[derive(PartialEq, Debug)]
enum OverwriteBitmaps {
    None,
    Some {
        /// The block bitmap of a partial overwrite extent in the tree.
        extent_bitmap: Bitmap,
        /// A bitmap of the blocks written to by the current overwrite.
        write_bitmap: Bitmap,
        /// For a particular section of the write we keep track of an offset in the bitmaps to
        /// operate on.
        bitmap_offset: usize,
    },
}

impl OverwriteBitmaps {
    fn new(extent_bitmap: Bitmap) -> Self {
        OverwriteBitmaps::Some {
            write_bitmap: Bitmap::from_elem(extent_bitmap.len(), false),
            extent_bitmap,
            bitmap_offset: 0,
        }
    }

    fn is_none(&self) -> bool {
        *self == OverwriteBitmaps::None
    }

    fn set_offset(&mut self, new_offset: usize) {
        match self {
            OverwriteBitmaps::None => (),
            OverwriteBitmaps::Some { bitmap_offset, .. } => *bitmap_offset = new_offset,
        }
    }

    fn get_from_extent_bitmap(&self, i: usize) -> Option<bool> {
        match self {
            OverwriteBitmaps::None => None,
            OverwriteBitmaps::Some { extent_bitmap, bitmap_offset, .. } => {
                extent_bitmap.get(*bitmap_offset + i)
            }
        }
    }

    fn set_in_write_bitmap(&mut self, i: usize, x: bool) {
        match self {
            OverwriteBitmaps::None => (),
            OverwriteBitmaps::Some { write_bitmap, bitmap_offset, .. } => {
                write_bitmap.set(*bitmap_offset + i, x)
            }
        }
    }

    fn take_bitmaps(self) -> Option<(Bitmap, Bitmap)> {
        match self {
            OverwriteBitmaps::None => None,
            OverwriteBitmaps::Some { extent_bitmap, write_bitmap, .. } => {
                Some((extent_bitmap, write_bitmap))
            }
        }
    }
}

/// When writing to Overwrite ranges, we need to emit whether a set of checksums for a device range
/// is the first write to that region or not. This tracks one such range so we can use it after the
/// write to break up the returned checksum list.
#[derive(PartialEq, Debug)]
struct ChecksumRangeChunk {
    checksum_range: Range<usize>,
    device_range: Range<u64>,
    is_first_write: bool,
}

impl ChecksumRangeChunk {
    fn group_first_write_ranges(
        bitmaps: &mut OverwriteBitmaps,
        block_size: BlockSize,
        write_device_range: Range<u64>,
    ) -> Vec<ChecksumRangeChunk> {
        let write_block_len = (write_device_range.length().unwrap() / block_size) as usize;
        if bitmaps.is_none() {
            // If there is no bitmap, then the overwrite range is fully written to. However, we
            // could still be within the journal flush window where one of the blocks was written
            // to for the first time to put it in this state, so we still need to emit the
            // checksums in case replay needs them.
            vec![ChecksumRangeChunk {
                checksum_range: 0..write_block_len,
                device_range: write_device_range,
                is_first_write: false,
            }]
        } else {
            let mut checksum_ranges = vec![ChecksumRangeChunk {
                checksum_range: 0..0,
                device_range: write_device_range.start..write_device_range.start,
                is_first_write: !bitmaps.get_from_extent_bitmap(0).unwrap(),
            }];
            let mut working_range = checksum_ranges.last_mut().unwrap();
            for i in 0..write_block_len {
                bitmaps.set_in_write_bitmap(i, true);

                // bitmap.get returning true means the block is initialized and therefore has been
                // written to before.
                if working_range.is_first_write != bitmaps.get_from_extent_bitmap(i).unwrap() {
                    // is_first_write is tracking opposite of what comes back from the bitmap, so
                    // if the are still opposites we continue our current range.
                    working_range.checksum_range.end += 1;
                    working_range.device_range.end += block_size;
                } else {
                    // If they are the same, then we need to make a new chunk.
                    let new_chunk = ChecksumRangeChunk {
                        checksum_range: working_range.checksum_range.end
                            ..working_range.checksum_range.end + 1,
                        device_range: working_range.device_range.end
                            ..working_range.device_range.end + block_size,
                        is_first_write: !working_range.is_first_write,
                    };
                    checksum_ranges.push(new_chunk);
                    working_range = checksum_ranges.last_mut().unwrap();
                }
            }
            checksum_ranges
        }
    }
}

/// StoreObjectHandle is the lowest-level, untyped handle to an object with the id [`object_id`] in
/// a particular store, [`owner`]. It provides functionality shared across all objects, such as
/// reading and writing attributes and managing encryption keys.
///
/// Since it's untyped, it doesn't do any object kind validation, and is generally meant to
/// implement higher-level typed handles.
///
/// For file-like objects with a data attribute, DataObjectHandle implements traits and helpers for
/// doing more complex extent management and caches the content size.
///
/// For directory-like objects, Directory knows how to add and remove child objects and enumerate
/// its children.
pub struct StoreObjectHandle<S: HandleOwner> {
    owner: Arc<S>,
    object_id: u64,
    options: HandleOptions,
    trace: AtomicBool,
    is_encrypted: bool,
}

impl<S: HandleOwner> std::fmt::Debug for StoreObjectHandle<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreObjectHandle")
            .field("store_id", &self.store().store_object_id())
            .field("object_id", &self.object_id)
            .field("is_encrypted", &self.is_encrypted)
            .finish()
    }
}

impl<S: LocalHandleOwner> ObjectHandle for StoreObjectHandle<S> {
    fn set_trace(&self, v: bool) {
        info!(store_id = self.store().store_object_id, oid = self.object_id(), trace = v; "trace");
        self.trace.store(v, atomic::Ordering::Relaxed);
    }

    fn object_id(&self) -> u64 {
        return self.object_id;
    }

    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.store().device.allocate_buffer(size)
    }

    fn block_size(&self) -> BlockSize {
        self.store().block_size()
    }
}

static WATCHDOG_BACKTRACE_ENABLED: AtomicBool = AtomicBool::new(false);

const WATCHDOG_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const WATCHDOG_BACKTRACE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const_assert!(
    WATCHDOG_BACKTRACE_TIMEOUT.as_secs().is_multiple_of(WATCHDOG_POLL_INTERVAL.as_secs())
);

/// Enables triggering a `fxfs-watchdog:<op>-<secs>s` backtrace request when an I/O request in
/// `StoreObjectHandle` has been blocked for `WATCHDOG_BACKTRACE_TIMEOUT`.
pub fn enable_watchdog_backtrace(enabled: bool) {
    WATCHDOG_BACKTRACE_ENABLED.store(enabled, Ordering::Release);
}

struct Watchdog {
    _task: fasync::Task<()>,
}

impl Watchdog {
    fn new(interval: std::time::Duration, cb: impl Fn(u64) + Send + 'static) -> Self {
        Self {
            _task: fasync::Task::spawn(
                async move {
                    let interval: fasync::MonotonicDuration = interval.into();
                    let mut fired_counter = 0;
                    let mut next_wake = fasync::MonotonicInstant::now();
                    loop {
                        next_wake += interval;
                        // If this isn't being scheduled this will purposely result in fast looping
                        // when it does. This will be insightful about the state of the thread and
                        // task scheduling.
                        if fasync::MonotonicInstant::now() < next_wake {
                            fasync::Timer::new(next_wake).await;
                        }
                        fired_counter += 1;
                        cb(fired_counter);
                    }
                }
                .trace(trace_future_args!("StoreObjectHandle::Watchdog")),
            ),
        }
    }

    /// Warns every `WATCHDOG_POLL_INTERVAL` while an I/O request of kind `op` is blocked. If
    /// `WATCHDOG_BACKTRACE_ENABLED` is set, also requests a backtrace after
    /// `WATCHDOG_BACKTRACE_TIMEOUT` from a short-lived thread named after the request
    /// (`fxfs-watchdog:<op>-<secs>s`), so that none of the executor's threads stop.
    fn io(op: &'static str) -> Self {
        #[cfg(target_os = "fuchsia")]
        const BACKTRACE_POLL_COUNT: u64 =
            WATCHDOG_BACKTRACE_TIMEOUT.as_secs() / WATCHDOG_POLL_INTERVAL.as_secs();
        Self::new(WATCHDOG_POLL_INTERVAL, move |count| {
            let elapsed_secs = count * WATCHDOG_POLL_INTERVAL.as_secs();
            warn!("{op} I/O request blocked for {elapsed_secs} seconds");
            #[cfg(target_os = "fuchsia")]
            if count == BACKTRACE_POLL_COUNT && WATCHDOG_BACKTRACE_ENABLED.load(Ordering::Acquire) {
                let _ = std::thread::Builder::new()
                    .name(format!("fxfs-watchdog:{op}-{elapsed_secs}s"))
                    .spawn(::debug::backtrace_request_all_threads);
            }
        })
    }
}

impl<S: HandleOwner> StoreObjectHandle<S> {
    /// Make a new StoreObjectHandle for the object with id [`object_id`] in store [`owner`].
    pub fn new(owner: Arc<S>, object_id: u64, options: HandleOptions, trace: bool) -> Self {
        let is_encrypted = owner.store().is_encrypted();
        Self { owner, object_id, is_encrypted, options, trace: AtomicBool::new(trace) }
    }

    pub fn owner(&self) -> &Arc<S> {
        &self.owner
    }

    pub fn store(&self) -> &S::Store {
        self.owner.store()
    }

    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    pub fn trace(&self) -> bool {
        self.trace.load(atomic::Ordering::Relaxed)
    }

    pub fn is_encrypted(&self) -> bool {
        self.is_encrypted
    }

    pub async fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, Error> {
        let layer_set = self.store().tree().layer_set();
        let mut merger = layer_set.merger();
        // Seek to the first extended attribute key for this object.
        let mut iter = merger
            .query(Query::FullRange(&ObjectKey::extended_attribute(self.object_id(), Vec::new())))
            .await?;
        let mut out = Vec::new();
        while let Some(item) = iter.get() {
            // Skip deleted extended attributes.
            if item.value != &ObjectValue::None {
                match item.key {
                    ObjectKey { object_id, data: ObjectKeyData::ExtendedAttribute { name } }
                        if *object_id == self.object_id() =>
                    {
                        out.push(name.clone());
                    }
                    // Once we hit a record belonging to another object, or one that is not an
                    // extended attribute key, we have reached the end of this object's extended
                    // attributes. Subsequent objects' records will start with lower variants
                    // (e.g. ObjectKeyData::Object) which trigger this break.
                    _ => break,
                }
            }
            iter.advance().await?;
        }
        Ok(out)
    }

    /// Looks up the extended attribute `name`, returning `None` if it doesn't exist. Values that
    /// are too large to be stored inline are stored in an attribute (in the Fxfs sense), which the
    /// caller has to read separately (e.g. with `read_attr`).
    ///
    /// This does not prevent TOCTOU races; the caller is responsible for holding appropriate locks
    /// to ensure the extended attribute is not modified or removed after it has been queried.
    pub async fn lookup_extended_attribute(
        &self,
        name: Vec<u8>,
    ) -> Result<Option<ExtendedAttributeValue>, Error> {
        let key = ObjectKey::extended_attribute(self.object_id(), name);
        match self.store().tree().find_value(&key).await? {
            None => Ok(None),
            Some(ObjectValue::ExtendedAttribute(value)) => {
                if let ExtendedAttributeValue::AttributeId(id) = &value {
                    ensure!(id.is_xattr(), FxfsError::Inconsistent);
                }
                Ok(Some(value))
            }
            Some(_) => bail!(
                anyhow!(FxfsError::Inconsistent)
                    .context("lookup_extended_attribute: Expected ExtendedAttribute value")
            ),
        }
    }

    /// Looks up the values for the extended attribute `fio::SELINUX_CONTEXT_NAME`, returning it
    /// if it is found inline. If it is not inline, it will request use of the
    /// `get_extended_attributes` method. If the entry doesn't exist at all, returns None.
    pub async fn get_inline_selinux_context(&self) -> Result<Option<fio::SelinuxContext>, Error> {
        // This optimization is only useful as long as the attribute is smaller than inline sizes.
        // Avoid reading the data out of the attributes.
        const_assert!(fio::MAX_SELINUX_CONTEXT_ATTRIBUTE_LEN as usize <= MAX_INLINE_XATTR_SIZE);
        Ok(self.lookup_extended_attribute(fio::SELINUX_CONTEXT_NAME.into()).await?.map(|value| {
            match value {
                ExtendedAttributeValue::Inline(value) => fio::SelinuxContext::Data(value),
                ExtendedAttributeValue::AttributeId(_) => {
                    fio::SelinuxContext::UseExtendedAttributes(fio::EmptyStruct {})
                }
            }
        }))
    }
}

impl<S: LocalHandleOwner> StoreObjectHandle<S> {
    /// Get the default set of transaction options for this object. This is mostly the overall
    /// default, modified by any [`HandleOptions`] held by this handle.
    pub fn default_transaction_options<'b>(&self) -> Options<'b> {
        Options { skip_journal_checks: self.options.skip_journal_checks, ..Default::default() }
    }

    pub async fn new_transaction_with_options<'b>(
        &self,
        attribute_id: AttributeId,
        options: Options<'b>,
    ) -> Result<Transaction<'b>, Error> {
        Ok(self
            .store()
            .new_transaction(
                lock_keys![
                    LockKey::object_attribute(
                        self.store().store_object_id(),
                        self.object_id(),
                        attribute_id,
                    ),
                    LockKey::object(self.store().store_object_id(), self.object_id()),
                ],
                options,
            )
            .await?)
    }

    pub async fn new_transaction<'b>(
        &self,
        attribute_id: AttributeId,
    ) -> Result<Transaction<'b>, Error> {
        self.new_transaction_with_options(attribute_id, self.default_transaction_options()).await
    }

    // Returns the amount deallocated.
    async fn deallocate_old_extents(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        range: Range<u64>,
    ) -> Result<u64, Error> {
        let block_size = self.block_size();
        assert!(block_size.is_aligned(&range));
        if range.start == range.end {
            return Ok(0);
        }
        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let key = Extent(range);
        let query_key =
            ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Extent(key.clone()));
        let mut merger = layer_set.merger();
        let mut iter = merger.query(Query::LimitedRange(&query_key)).await?;
        let allocator = self.store().allocator();
        let mut deallocated = 0;
        let trace = self.trace();
        while let Some(ItemRef {
            key:
                ObjectKey {
                    object_id,
                    data: ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent_key)),
                },
            value: ObjectValue::Extent(value),
            ..
        }) = iter.get()
        {
            if *object_id != self.object_id() || *attr_id != attribute_id {
                break;
            }
            let Some(overlap) = key.overlap(extent_key) else {
                break;
            };
            if let ExtentValue::Some { device_offset, .. } = value {
                let range = device_offset + overlap.start - extent_key.start
                    ..device_offset + overlap.end - extent_key.start;
                ensure!(block_size.is_aligned(&range), FxfsError::Inconsistent);
                if trace {
                    info!(
                        store_id = self.store().store_object_id(),
                        oid = self.object_id(),
                        device_range:? = range,
                        len = range.end - range.start,
                        extent_key:?;
                        "D",
                    );
                }
                allocator.deallocate(transaction, self.store().store_object_id(), range).await?;
                deallocated += overlap.end - overlap.start;
            }
            iter.advance().await?;
        }
        Ok(deallocated)
    }

    // Writes aligned data (that should already be encrypted) to the given offset and computes
    // checksums if requested. The aligned data must be from a single logical file range.
    //
    // `flags` are forwarded to the underlying device as `WriteOptions::flags` (e.g.
    // `WriteFlags::PRE_BARRIER`).
    async fn write_aligned(
        &self,
        buf: BufferRef<'_>,
        device_offset: u64,
        crypt_ctx: Option<(u64, u8)>,
        flags: WriteFlags,
    ) -> Result<MaybeChecksums, Error> {
        if self.trace() {
            info!(
                store_id = self.store().store_object_id(),
                oid = self.object_id(),
                device_range:? = (device_offset..device_offset + buf.len() as u64),
                len = buf.len();
                "W",
            );
        }
        let store = self.store();
        store.device_write_ops.fetch_add(1, Ordering::Relaxed);
        let _watchdog = Watchdog::io("Write");

        let (opts, compute_checksums) = match crypt_ctx {
            Some((dun, slot)) => {
                if !store.filesystem().options().barriers_enabled {
                    return Err(anyhow!(FxfsError::InvalidArgs)
                        .context("Barriers must be enabled for inline encrypted writes."));
                }
                (
                    WriteOptions { inline_crypto: InlineCryptoOptions::enabled(slot, dun), flags },
                    false,
                )
            }
            // Even if checksums aren't being stored in the extent records, they are still needed
            // for the journal when barriers are disabled so that replay can detect torn writes.
            None => (
                WriteOptions { flags, ..Default::default() },
                !self.options.skip_checksums || !store.filesystem().options().barriers_enabled,
            ),
        };

        if compute_checksums {
            let mut checksums = Vec::new();
            try_join!(store.device.write_with_opts(device_offset, buf, opts), async {
                let block_size = self.block_size().get() as usize;
                for chunk in buf.as_ptr_slice().chunks(block_size) {
                    checksums.push(crate::checksum::fletcher64_ptr(chunk, 0));
                }
                Ok(())
            })?;
            Ok(MaybeChecksums::Fletcher(checksums))
        } else {
            store.device.write_with_opts(device_offset, buf, opts).await?;
            Ok(MaybeChecksums::None)
        }
    }

    /// Flushes the underlying device.  This is expensive and should be used sparingly.
    pub async fn flush_device(&self) -> Result<(), Error> {
        let _watchdog = Watchdog::io("Flush");
        self.store().device().flush().await
    }

    pub async fn update_allocated_size(
        &self,
        transaction: &mut Transaction<'_>,
        allocated: u64,
        deallocated: u64,
    ) -> Result<(), Error> {
        self.store()
            .update_allocated_size(transaction, self.object_id(), allocated, deallocated)
            .await
    }

    pub async fn update_attributes<'a>(
        &self,
        transaction: &mut Transaction<'a>,
        node_attributes: Option<&fio::MutableNodeAttributes>,
        change_time: Option<Timestamp>,
    ) -> Result<(), Error> {
        if let Some(&fio::MutableNodeAttributes { selinux_context: Some(ref context), .. }) =
            node_attributes
        {
            if let fio::SelinuxContext::Data(context) = context {
                self.set_extended_attribute_impl(
                    "security.selinux".into(),
                    context.clone(),
                    SetExtendedAttributeMode::Set,
                    transaction,
                )
                .await?;
            } else {
                return Err(anyhow!(FxfsError::InvalidArgs)
                    .context("Only set SELinux context with `data` member."));
            }
        }
        self.store()
            .update_attributes(transaction, self.object_id, node_attributes, change_time)
            .await
    }

    /// Zeroes the given range.  The range must be aligned.  Returns the amount of data deallocated.
    pub async fn zero(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        range: Range<u64>,
    ) -> Result<(), Error> {
        let deallocated =
            self.deallocate_old_extents(transaction, attribute_id, range.clone()).await?;
        if deallocated > 0 {
            self.update_allocated_size(transaction, 0, deallocated).await?;
            transaction.add(
                self.store().store_object_id,
                Mutation::merge_object(
                    ObjectKey::extent(self.object_id(), attribute_id, range),
                    ObjectValue::Extent(ExtentValue::deleted_extent()),
                ),
            );
        }
        Ok(())
    }

    // Returns a new aligned buffer (reading the head and tail blocks if necessary) with a copy of
    // the data from `buf`.
    pub async fn align_buffer(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: BufferRef<'_>,
    ) -> Result<(std::ops::Range<u64>, Buffer<'_>), Error> {
        self.align_buffer_with_cipher(attribute_id, offset, buf, None).await
    }

    pub async fn align_buffer_with_cipher(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: BufferRef<'_>,
        cipher: Option<&dyn Cipher>,
    ) -> Result<(std::ops::Range<u64>, Buffer<'_>), Error> {
        let block_size = self.block_size();
        let end = offset + buf.len() as u64;
        let aligned = block_size.align_range_outwards(offset..end).ok_or(FxfsError::TooBig)?;

        let mut aligned_buf =
            self.store().device.allocate_buffer((aligned.end - aligned.start) as usize).await;

        // Deal with head alignment.
        if aligned.start < offset {
            let mut head_block = aligned_buf.subslice_mut(0..block_size.get() as usize);
            let read = self
                .read_aligned_with_cipher(
                    attribute_id,
                    aligned.start,
                    head_block.reborrow(),
                    cipher,
                )
                .await?;
            let len = head_block.len();
            head_block.subslice_mut(read..len).fill(0);
        }

        // Deal with tail alignment.
        if aligned.end > end {
            let end_block_offset = aligned.end - block_size;

            // There's no need to read the tail block if we read it as part of the head block.
            if offset <= end_block_offset {
                let mut tail_block =
                    aligned_buf.subslice_mut(aligned_buf.len() - block_size.get() as usize..);
                let read = self
                    .read_aligned_with_cipher(
                        attribute_id,
                        end_block_offset,
                        tail_block.reborrow(),
                        cipher,
                    )
                    .await?;
                let len = tail_block.len();
                tail_block.subslice_mut(read..len).fill(0);
            }
        }

        aligned_buf
            .subslice_mut((offset - aligned.start) as usize..(end - aligned.start) as usize)
            .copy_from_buffer(buf);

        Ok((aligned, aligned_buf))
    }

    /// Trim an attribute's extents, potentially adding a graveyard trim entry if more trimming is
    /// needed, so the transaction can be committed without worrying about leaking data.
    ///
    /// This doesn't update the size stored in the attribute value - the caller is responsible for
    /// doing that to keep the size up to date.
    pub async fn shrink(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        size: u64,
    ) -> Result<NeedsTrim, Error> {
        let store = self.store();
        let needs_trim = matches!(
            store
                .trim_some(transaction, self.object_id(), attribute_id, TrimMode::FromOffset(size))
                .await?,
            TrimResult::Incomplete
        );
        if needs_trim {
            // Add a trim entry in the graveyard in case the following transactions don't get
            // replayed.
            if store.graveyard_trim_entry(self.object_id()).await?.is_none() {
                store.add_trim_to_graveyard(transaction, self.object_id());
            }
        } else {
            store
                .remove_trim_from_graveyard_if_done(transaction, self.object_id(), attribute_id)
                .await?;
        }
        Ok(NeedsTrim(needs_trim))
    }

    /// Reads and decrypts a singular logical range.
    pub async fn read_and_decrypt(
        &self,
        attribute_id: AttributeId,
        device_offset: u64,
        file_offset: u64,
        buffer: MutableBufferRef<'_>,
        key_id: u64,
    ) -> Result<(), Error> {
        let (_key_id, key) = self.get_key(Some(key_id)).await?;
        self.read_and_decrypt_with_cipher(
            attribute_id,
            device_offset,
            file_offset,
            buffer,
            key.as_deref(),
        )
        .await
    }

    async fn read_and_decrypt_with_cipher(
        &self,
        attribute_id: AttributeId,
        device_offset: u64,
        file_offset: u64,
        mut buffer: MutableBufferRef<'_>,
        key: Option<&dyn Cipher>,
    ) -> Result<(), Error> {
        let store = self.store();
        store.device_read_ops.fetch_add(1, Ordering::Relaxed);

        let _watchdog = Watchdog::io("Read");

        if let Some(key) = key {
            if let Some((dun, slot)) =
                key.crypt_ctx(self.object_id, attribute_id.raw(), file_offset)
            {
                store
                    .device
                    .read_with_opts(
                        device_offset as u64,
                        buffer.reborrow(),
                        ReadOptions { inline_crypto: InlineCryptoOptions::enabled(slot, dun) },
                    )
                    .await?;
            } else {
                store.device.read(device_offset, buffer.reborrow()).await?;
                key.decrypt(
                    self.object_id,
                    attribute_id.raw(),
                    device_offset,
                    file_offset,
                    buffer.as_mut_ptr_slice(),
                )?;
            }
        } else {
            store.device.read(device_offset, buffer.reborrow()).await?;
        }

        Ok(())
    }

    /// Returns the specified key. If `key_id` is None, it will try and return the fscrypt key if
    /// it is present, or the volume key if it isn't. If the fscrypt key is present, but the key
    /// cannot be unwrapped, then this will return `FxfsError::NoKey`. If the volume is not
    /// encrypted, this returns None.
    pub async fn get_key(
        &self,
        key_id: Option<u64>,
    ) -> Result<(u64, Option<Arc<dyn Cipher>>), Error> {
        let store = self.store();
        let result = if !self.is_encrypted {
            (VOLUME_DATA_KEY_ID, None)
        } else if let Some(key_id) = key_id {
            (
                key_id,
                Some(
                    store
                        .key_manager
                        .get_key(
                            self.object_id,
                            store.crypt().ok_or_else(|| anyhow!("No crypt!"))?.as_ref(),
                            async || store.get_keys(self.object_id).await,
                            key_id,
                        )
                        .await?,
                ),
            )
        } else {
            let (key_id, key) = store
                .key_manager
                .get_fscrypt_key_if_present(
                    self.object_id,
                    store.crypt().ok_or_else(|| anyhow!("No crypt!"))?.as_ref(),
                    async || store.get_keys(self.object_id).await,
                )
                .await?;
            (key_id, Some(key))
        };

        // Ensure that if the key we receive uses inline encryption, barriers should be enabled.
        if let Some(ref key) = result.1 {
            if key.crypt_ctx(self.object_id, 0, 0).is_some() {
                if !store.filesystem().options().barriers_enabled {
                    return Err(anyhow!(FxfsError::InvalidArgs)
                        .context("Barriers must be enabled for inline encrypted writes."));
                }
            }
        }

        Ok(result)
    }

    /// Returns whether this object uses a data encryption key supported by driver-paged fsverity
    /// (unencrypted or two-key `EncryptionKey::Fxfs`), without unwrapping any keys.
    ///
    /// Legacy pre-v69 `FxfsSingleKey` and inline-crypto `FscryptInoLblk*` keys return `Ok(false)`.
    pub async fn has_fxfs_two_key(&self) -> Result<bool, Error> {
        if !self.is_encrypted {
            return Ok(true);
        }
        let keys = self.store().get_keys(self.object_id).await?;
        if let Some((_, key)) = keys.iter().find(|(id, _)| *id == FSCRYPT_KEY_ID) {
            Ok(matches!(key, EncryptionKey::Fxfs(_)))
        } else {
            Ok(keys.iter().any(|(id, key)| {
                *id == VOLUME_DATA_KEY_ID && matches!(key, EncryptionKey::Fxfs(_))
            }))
        }
    }

    /// Unwraps the raw 64-byte two-key `Fxfs` encryption key for the object's data (`FSCRYPT_KEY_ID`
    /// if present, otherwise `VOLUME_DATA_KEY_ID`) directly via `Crypt` without caching a cipher in
    /// `KeyManager`.
    pub async fn unwrap_fxfs_data_key(&self) -> Result<FxfsDataKey, Error> {
        if !self.is_encrypted {
            return Ok(FxfsDataKey::Unencrypted);
        }
        let store = self.store();
        let keys = store.get_keys(self.object_id).await?;
        let (key_id, fxfs_key) =
            if let Some((_, key)) = keys.iter().find(|(id, _)| *id == FSCRYPT_KEY_ID) {
                let EncryptionKey::Fxfs(fxfs_key) = key else {
                    return Ok(FxfsDataKey::Unsupported);
                };
                (FSCRYPT_KEY_ID, fxfs_key)
            } else if let Some((_, EncryptionKey::Fxfs(fxfs_key))) =
                keys.iter().find(|(id, _)| *id == VOLUME_DATA_KEY_ID)
            {
                (VOLUME_DATA_KEY_ID, fxfs_key)
            } else {
                return Ok(FxfsDataKey::Unsupported);
            };
        let crypt = store.crypt().ok_or(FxfsError::NoKey)?;
        let unwrapped = match crypt
            .unwrap_key(&WrappedKey::Fxfs(fxfs_key.clone().into()), self.object_id)
            .await
        {
            Ok(key) => key,
            Err(zx_status::Status::UNAVAILABLE) => bail!(FxfsError::NoKey),
            Err(status) => return Err(status.into()),
        };
        if unwrapped.slot().is_some() {
            return Ok(FxfsDataKey::Unsupported);
        }
        let key = XtsKey::try_from(&unwrapped).map_err(|_| FxfsError::Inconsistent)?;
        Ok(FxfsDataKey::Encrypted { key_id, key })
    }

    /// Returns a stream of extents for the given attribute ID as `(logical_range, ExtentValue)`
    /// pairs. Extents are sorted by logical offset and non-overlapping. Extents with no physical
    /// backing (`ExtentValue::None`) are skipped.
    pub async fn extent_stream<'a, 'b>(
        &self,
        merger: &'b mut Merger<'a, ObjectKey, ObjectValue>,
        attribute_id: AttributeId,
    ) -> Result<impl Stream<Item = Result<(Range<u64>, ExtentValue), Error>> + use<'a, 'b, S>, Error>
    {
        let object_id = self.object_id();
        let iter = merger
            .query(Query::FullRange(&ObjectKey::attribute(
                object_id,
                attribute_id,
                AttributeKey::Extent(Extent::search_key_from_offset(0)),
            )))
            .await?;
        Ok(unfold(
            (iter, object_id, attribute_id),
            |(mut iter, object_id, attribute_id)| async move {
                loop {
                    match iter.get() {
                        Some(ItemRef {
                            key:
                                ObjectKey {
                                    object_id: id,
                                    data:
                                        ObjectKeyData::Attribute(
                                            attr_id,
                                            AttributeKey::Extent(extent_key),
                                        ),
                                },
                            value: ObjectValue::Extent(extent_value),
                            ..
                        }) if *id == object_id && *attr_id == attribute_id => {
                            let entry = match extent_value {
                                ExtentValue::Some { .. } => {
                                    if !extent_key.is_valid() {
                                        return Some((
                                            Err(FxfsError::Inconsistent.into()),
                                            (iter, object_id, attribute_id),
                                        ));
                                    }
                                    Some((extent_key.0.clone(), extent_value.clone()))
                                }

                                // Extent with no physical backing (e.g. deleted extent).
                                ExtentValue::None => None,
                            };

                            // Advance the iterator before returning so the next invocation sees the
                            // following entry.
                            if let Err(e) = iter.advance().await {
                                return Some((Err(e.into()), (iter, object_id, attribute_id)));
                            }

                            if let Some(entry) = entry {
                                return Some((Ok(entry), (iter, object_id, attribute_id)));
                            }
                        }

                        // No more entries matching this object_id and attribute_id.
                        _ => return None,
                    }
                }
            },
        ))
    }

    /// Creates a volume data key on demand. This is designed to be used with extended attributes
    /// where we'll only create the key on demand for directories and encrypted files.
    async fn get_or_create_key(
        &self,
        transaction: &mut Transaction<'_>,
    ) -> Result<Arc<dyn Cipher>, Error> {
        let store = self.store();

        // Fast path: try and get keys from the cache.
        if let Some(key) = store.key_manager.get(self.object_id).await.context("get failed")? {
            return Ok(key);
        }

        let crypt = store.crypt().ok_or_else(|| anyhow!("No crypt!"))?;

        // Next, see if the keys are already created.
        let (mut encryption_keys, mut cipher_set) = if let Some(value) =
            store.tree.find_value(&ObjectKey::keys(self.object_id)).await.context("find failed")?
        {
            if let ObjectValue::Keys(encryption_keys) = value {
                let cipher_set = store
                    .key_manager
                    .get_keys(
                        self.object_id,
                        crypt.as_ref(),
                        &mut Some(async || Ok(encryption_keys.clone())),
                        /* force= */ false,
                    )
                    .await
                    .context("get_keys failed")?;
                match cipher_set.find_key(VOLUME_DATA_KEY_ID) {
                    FindKeyResult::NotFound => {}
                    FindKeyResult::Unavailable => return Err(FxfsError::NoKey.into()),
                    FindKeyResult::Key(key) => return Ok(key),
                }
                (encryption_keys, (*cipher_set).clone())
            } else {
                return Err(anyhow!(FxfsError::Inconsistent));
            }
        } else {
            Default::default()
        };

        // Proceed to create the key.  The transaction holds the required locks.
        let (key, unwrapped_key) = crypt.create_key(self.object_id, KeyPurpose::Data).await?;
        let cipher: Arc<dyn Cipher> =
            Arc::new(FxfsCipher::try_new(&unwrapped_key).map_err(|_| FxfsError::Inconsistent)?);

        // Add new cipher to cloned cipher set. This will replace existing one
        // if transaction is successful.
        cipher_set.add_key(VOLUME_DATA_KEY_ID, CipherHolder::Cipher(cipher.clone()));
        let cipher_set = Arc::new(cipher_set);

        // Arrange for the CipherSet to be added to the cache when (and if) the transaction
        // commits.
        struct UnwrappedKeys {
            object_id: u64,
            new_keys: Arc<CipherSet>,
        }

        impl AssociatedObject for UnwrappedKeys {
            fn will_apply_mutation(
                &self,
                _mutation: &Mutation,
                object_id: u64,
                manager: &ObjectManager,
            ) {
                manager
                    .store(object_id)
                    .unwrap()
                    .key_manager
                    .insert(self.object_id, self.new_keys.clone());
            }
        }

        encryption_keys.insert(VOLUME_DATA_KEY_ID, EncryptionKey::Fxfs(key).into());

        transaction.add_with_object(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::keys(self.object_id),
                ObjectValue::keys(encryption_keys),
            ),
            AssocObj::Owned(Box::new(UnwrappedKeys {
                object_id: self.object_id,
                new_keys: cipher_set,
            })),
        );

        Ok(cipher)
    }

    /// Reads up to `buf.len()` bytes from attribute `attribute_id` starting at `offset`.
    ///
    /// Both `offset` and `buf.len()` must be aligned to the object's `block_size()`.
    ///
    /// Returns the number of bytes read. If `offset >= size`, returns 0. Holes/sparse extents
    /// within the read range are zero-filled. Callers should not make any assumptions about the
    /// contents of the buffer past the returned read amount.
    pub async fn read_aligned(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: MutableBufferRef<'_>,
    ) -> Result<usize, Error> {
        self.read_aligned_with_cipher(attribute_id, offset, buf, None).await
    }

    pub async fn read_aligned_with_cipher(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        mut buf: MutableBufferRef<'_>,
        cipher: Option<&dyn Cipher>,
    ) -> Result<usize, Error> {
        let block_size = self.block_size();
        ensure!(block_size.is_aligned(offset), FxfsError::InvalidArgs);
        ensure!(block_size.is_aligned(buf.len() as u64), FxfsError::InvalidArgs);
        let fs = self.store().filesystem();
        let guard = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                self.store().store_object_id(),
                self.object_id(),
                attribute_id,
            )])
            .await;

        let key = ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute);
        let size = self
            .store()
            .tree()
            .find_map(&key, |item| match item.value {
                ObjectValue::Attribute { size, .. }
                | ObjectValue::BlobMetadataAttribute { size, .. } => Ok(*size),
                _ => Err(anyhow!(FxfsError::Inconsistent)),
            })
            .await?
            .transpose()?
            .unwrap_or(0);
        if offset >= size {
            return Ok(0);
        }
        let length = min(buf.len() as u64, size - offset) as usize;
        let aligned_length =
            block_size.align_up(length as u64).ok_or(FxfsError::Inconsistent)? as usize;
        buf = buf.subslice_mut(0..aligned_length);
        self.read_aligned_unchecked_with_cipher(attribute_id, offset, buf, cipher, &guard).await?;
        Ok(length)
    }

    /// Read `buf.len()` bytes from the attribute `attribute_id`, starting at `offset`, into `buf`.
    /// It's required that a read lock on this attribute id is taken before this is called.
    ///
    /// Both `offset` and `buf.len()` must be aligned to the object's `block_size()`.
    ///
    /// This function doesn't do any size checking - any portion of `buf` past the end of the file
    /// will be filled with zeros. The caller is responsible for enforcing the file size on reads.
    /// This is because, just looking at the extents, we can't tell the difference between the file
    /// actually ending and there just being a section at the end with no data (since attributes
    /// are sparse).
    pub async fn read_aligned_unchecked(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: MutableBufferRef<'_>,
        guard: &ReadGuard<'_>,
    ) -> Result<(), Error> {
        self.read_aligned_unchecked_with_cipher(attribute_id, offset, buf, None, guard).await
    }

    pub async fn read_aligned_unchecked_with_cipher(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: MutableBufferRef<'_>,
        cipher: Option<&dyn Cipher>,
        _guard: &ReadGuard<'_>,
    ) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        let end_offset = offset + buf.len() as u64;
        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let iter = merger
            .query(Query::LimitedRange(&ObjectKey::extent(
                self.object_id(),
                attribute_id,
                offset..end_offset,
            )))
            .await?;
        let encryption = cipher.map_or(ReadEncryption::Store, ReadEncryption::Cipher);
        self.read_aligned_impl(attribute_id, offset, buf, iter, encryption).await
    }

    /// Reads an entire attribute.
    pub async fn read_attr(&self, attribute_id: AttributeId) -> Result<Option<Box<[u8]>>, Error> {
        self.read_attr_impl(attribute_id, /* decrypt: */ true).await
    }

    /// Reads an entire attribute without decrypting it (e.g. pre-encrypted fscrypt symlink
    /// targets stored in `AttributeId::DATA`).
    pub async fn read_raw_attr(
        &self,
        attribute_id: AttributeId,
    ) -> Result<Option<Box<[u8]>>, Error> {
        self.read_attr_impl(attribute_id, /* decrypt: */ false).await
    }

    async fn read_attr_impl(
        &self,
        attribute_id: AttributeId,
        decrypt: bool,
    ) -> Result<Option<Box<[u8]>>, Error> {
        let store = self.store();
        let tree = &store.tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let key = ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute);
        let iter = merger.query(Query::FullRange(&key)).await?;
        match iter.get() {
            Some(item) if item.key == &key => match item.value {
                ObjectValue::Attribute { .. } | ObjectValue::BlobMetadataAttribute { .. } => {
                    Ok(Some(self.read_attr_from_iter_impl(iter, decrypt).await?))
                }
                // Attribute was deleted.
                ObjectValue::None => Ok(None),
                _ => Err(FxfsError::Inconsistent.into()),
            },
            _ => Ok(None),
        }
    }

    /// Reads `AttributeId::BLOB_METADATA` together with its inline `uncompressed_size` when stored
    /// in an `ObjectValue::BlobMetadataAttribute` record (or `None` for the size on legacy
    /// `ObjectValue::Attribute` records).
    pub async fn read_blob_metadata_attr(&self) -> Result<Option<(Box<[u8]>, Option<u64>)>, Error> {
        let store = self.store();
        let tree = &store.tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let key = ObjectKey::attribute(
            self.object_id(),
            AttributeId::BLOB_METADATA,
            AttributeKey::Attribute,
        );
        let iter = merger.query(Query::FullRange(&key)).await?;
        match iter.get() {
            Some(item) if item.key == &key => match item.value {
                ObjectValue::BlobMetadataAttribute { uncompressed_size, .. } => {
                    let uncompressed_size = *uncompressed_size;
                    Ok(Some((self.read_attr_from_iter(iter).await?, Some(uncompressed_size))))
                }
                ObjectValue::Attribute { .. } => {
                    Ok(Some((self.read_attr_from_iter(iter).await?, None)))
                }
                // Attribute was deleted.
                ObjectValue::None => Ok(None),
                _ => Err(FxfsError::Inconsistent.into()),
            },
            _ => Ok(None),
        }
    }

    /// Reads an entire attribute pointed to by `iter`. `iter` must be pointing to the
    /// `AttributeKey::Attribute` of the attribute.
    pub async fn read_attr_from_iter(
        &self,
        iter: MergerIterator<'_, '_, ObjectKey, ObjectValue>,
    ) -> Result<Box<[u8]>, Error> {
        self.read_attr_from_iter_impl(iter, /* decrypt: */ true).await
    }

    /// Reads an entire attribute pointed to by `iter` without decrypting it. `iter` must be
    /// pointing to the `AttributeKey::Attribute` of the attribute.
    pub async fn read_raw_attr_from_iter(
        &self,
        iter: MergerIterator<'_, '_, ObjectKey, ObjectValue>,
    ) -> Result<Box<[u8]>, Error> {
        self.read_attr_from_iter_impl(iter, /* decrypt: */ false).await
    }

    async fn read_attr_from_iter_impl(
        &self,
        mut iter: MergerIterator<'_, '_, ObjectKey, ObjectValue>,
        decrypt: bool,
    ) -> Result<Box<[u8]>, Error> {
        let (mut buffer, size, attribute_id) = match iter.get() {
            Some(ItemRef {
                key:
                    ObjectKey {
                        object_id,
                        data: ObjectKeyData::Attribute(attribute_id, AttributeKey::Attribute),
                    },
                value:
                    ObjectValue::Attribute { size, .. }
                    | ObjectValue::BlobMetadataAttribute { size, .. },
                ..
            }) if *object_id == self.object_id => {
                // TODO(https://fxbug.dev/42073113): size > max buffer size
                (
                    self.store()
                        .device
                        .allocate_buffer(self.block_size().align_up(*size).unwrap() as usize)
                        .await,
                    *size as usize,
                    *attribute_id,
                )
            }
            _ => bail!(FxfsError::InvalidArgs),
        };
        iter.advance().await?;
        let encryption = if decrypt { ReadEncryption::Store } else { ReadEncryption::Raw };
        self.read_aligned_impl(attribute_id, 0, buffer.as_mut(), iter, encryption).await?;
        Ok(buffer.as_ref().subslice(0..size).to_vec().into_boxed_slice())
    }

    /// Reads block-aligned data from `offset` for attribute `attribute_id` into `buf` using `iter`.
    ///
    /// Both `offset` and `buf.len()` must be aligned to the object's `block_size()`, and `buf`'s
    /// memory buffer range start must be aligned to the device block size.
    ///
    /// Extents from `iter` are read (and decrypted according to `encryption`) in parallel. Holes
    /// and any unallocated portions within `buf` are zero-filled.
    async fn read_aligned_impl(
        &self,
        attribute_id: AttributeId,
        mut offset: u64,
        mut buf: MutableBufferRef<'_>,
        mut iter: MergerIterator<'_, '_, ObjectKey, ObjectValue>,
        encryption: ReadEncryption<'_>,
    ) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        let block_size = self.block_size();
        debug_assert!(block_size.is_aligned(offset));
        debug_assert!(block_size.is_aligned(buf.len() as u64));
        let device_block_size = self.store().device.block_size() as u64;
        debug_assert!(buf.range().start as u64 % device_block_size == 0);

        self.store().logical_read_ops.fetch_add(1, Ordering::Relaxed);

        let mut reads = Vec::new();
        let mut prev_read: Option<(
            /* file_end */ u64,
            /* device_end */ u64,
            Option<u64>,
        )> = None;
        let mut mergeable_read_extents = 0u64;
        loop {
            let (mut extent_key, mut device_offset, key_id, mode) = match iter.get() {
                Some(ItemRef {
                    key:
                        ObjectKey {
                            object_id,
                            data:
                                ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent_key)),
                        },
                    value: ObjectValue::Extent(extent_value),
                    ..
                }) if *object_id == self.object_id && *attr_id == attribute_id => {
                    match extent_value {
                        ExtentValue::Some { device_offset, mode, key_id } => {
                            ensure!(extent_key.is_valid(), FxfsError::Inconsistent);
                            ensure!(block_size.is_aligned(extent_key), FxfsError::Inconsistent);
                            ensure!(
                                device_offset % device_block_size == 0,
                                FxfsError::Inconsistent
                            );
                            // The iterator shouldn't start entirely before the offset.
                            ensure!(extent_key.end > offset, FxfsError::Inconsistent);
                            (extent_key.0.clone(), *device_offset, *key_id, mode)
                        }
                        ExtentValue::None => {
                            // Treat deleted extents like holes.
                            iter.advance().await?;
                            continue;
                        }
                    }
                }
                _ => break,
            };
            if extent_key.start > offset {
                // Zero fill holes in the attribute.
                let split = std::cmp::min((extent_key.start - offset) as usize, buf.len());
                let (mut to_zero, remaining) = buf.split_at_mut(split);
                to_zero.fill(0);
                buf = remaining;
                if buf.is_empty() {
                    break;
                }
                offset = extent_key.start;
            }

            let mut bitmap_offset = 0;
            if extent_key.start < offset {
                let diff = offset - extent_key.start;
                extent_key.start = offset;
                device_offset += diff;
                bitmap_offset = diff;
            }
            if (extent_key.end - extent_key.start) > buf.len() as u64 {
                extent_key.end = extent_key.start + buf.len() as u64;
            }
            let (mut to_read, remaining) =
                buf.split_at_mut((extent_key.end - extent_key.start) as usize);
            buf = remaining;
            let maybe_bitmap = match mode {
                ExtentMode::OverwritePartial(bitmap) => {
                    let start = (bitmap_offset / block_size) as usize;
                    let count = ((to_read.len() as u64) / block_size) as usize;
                    Some(bitmap.slice(start..start + count))
                }
                _ => None,
            };
            let effective_key_id = matches!(encryption, ReadEncryption::Store).then_some(key_id);
            if prev_read == Some((extent_key.start, device_offset, effective_key_id)) {
                mergeable_read_extents += 1;
            }
            prev_read = device_offset
                .checked_add(extent_key.end - extent_key.start)
                .map(|device_end| (extent_key.end, device_end, effective_key_id));
            reads.push(async move {
                match encryption {
                    ReadEncryption::Raw => {
                        self.read_and_decrypt_with_cipher(
                            attribute_id,
                            device_offset,
                            extent_key.start,
                            to_read.reborrow(),
                            None,
                        )
                        .await?;
                    }
                    ReadEncryption::Store => {
                        self.read_and_decrypt(
                            attribute_id,
                            device_offset,
                            extent_key.start,
                            to_read.reborrow(),
                            key_id,
                        )
                        .await?;
                    }
                    ReadEncryption::Cipher(cipher) => {
                        self.read_and_decrypt_with_cipher(
                            attribute_id,
                            device_offset,
                            extent_key.start,
                            to_read.reborrow(),
                            Some(cipher),
                        )
                        .await?;
                    }
                }
                if let Some(bitmap) = maybe_bitmap {
                    apply_bitmap_zeroing(block_size, &bitmap, to_read);
                }
                Ok::<(), Error>(())
            });
            if buf.is_empty() {
                break;
            }
            offset = extent_key.end;
            iter.advance().await?;
        }
        if mergeable_read_extents > 0 {
            self.store()
                .mergeable_read_extents
                .fetch_add(mergeable_read_extents, Ordering::Relaxed);
        }
        match reads.len() {
            0 => {}
            1 => reads.pop().unwrap().await?,
            _ => {
                try_join_all(reads).await?;
            }
        }
        buf.fill(0);
        Ok(())
    }

    /// Writes potentially unaligned data at `device_offset` and returns checksums if requested.
    /// The data will be encrypted if necessary.  `buf` is mutable as an optimization, since the
    /// write may require encryption, we can encrypt the buffer in-place rather than copying to
    /// another buffer if the write is already aligned.
    ///
    /// NOTE: This will not create keys if they are missing (it will fail with an error if that
    /// happens to be the case).
    pub async fn write_at(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: MutableBufferRef<'_>,
        key_id: Option<u64>,
        device_offset: u64,
    ) -> Result<MaybeChecksums, Error> {
        self.write_at_with_flags(
            attribute_id,
            offset,
            buf,
            key_id,
            device_offset,
            WriteFlags::empty(),
        )
        .await
    }

    /// Same as `write_at`, but allows passing `WriteFlags` (such as `WriteFlags::PRE_BARRIER`) to
    /// the underlying device write.
    pub async fn write_at_with_flags(
        &self,
        attribute_id: AttributeId,
        offset: u64,
        buf: MutableBufferRef<'_>,
        key_id: Option<u64>,
        mut device_offset: u64,
        flags: WriteFlags,
    ) -> Result<MaybeChecksums, Error> {
        let mut transfer_buf;
        let block_size = self.block_size();
        let (range, mut transfer_buf_ref) =
            if offset % block_size == 0 && buf.len() as u64 % block_size == 0 {
                (offset..offset + buf.len() as u64, buf)
            } else {
                let (range, buf) = self.align_buffer(attribute_id, offset, buf.as_ref()).await?;
                transfer_buf = buf;
                device_offset -= offset - range.start;
                (range, transfer_buf.as_mut())
            };

        let mut crypt_ctx = None;
        if let (_, Some(key)) = self.get_key(key_id).await? {
            if let Some(ctx) = key.crypt_ctx(self.object_id, attribute_id.raw(), range.start) {
                crypt_ctx = Some(ctx);
            } else {
                key.encrypt(
                    self.object_id,
                    attribute_id.raw(),
                    device_offset,
                    range.start,
                    transfer_buf_ref.as_mut_ptr_slice(),
                )?;
            }
        }
        self.write_aligned(transfer_buf_ref.as_ref(), device_offset, crypt_ctx, flags).await
    }

    /// Writes to multiple ranges with data provided in `buf`. This function is specifically
    /// designed for migration purposes, allowing raw writes to the device without updating
    /// object metadata like allocated size or mtime. It's essential for scenarios where
    /// data needs to be transferred directly without triggering standard filesystem operations.
    #[cfg(feature = "migration")]
    pub async fn raw_multi_write(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        encrypt: bool,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        let encryption = if encrypt { WriteEncryption::Store } else { WriteEncryption::None };
        self.multi_write_internal(
            transaction,
            attribute_id,
            key_id,
            encryption,
            /* preallocation: */ None,
            ranges,
            buf,
        )
        .await?;
        Ok(())
    }

    /// This is a low-level write function that writes to multiple ranges. Users should generally
    /// use `multi_write` instead of this function as this does not update the object's allocated
    /// size, mtime, atime, etc.
    ///
    /// Returns (allocated, deallocated) bytes on success.
    async fn multi_write_internal(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        encryption: WriteEncryption<'_>,
        mut preallocation: Option<&mut Preallocation>,
        ranges: &[Range<u64>],
        mut buf: MutableBufferRef<'_>,
    ) -> Result<(u64, u64), Error> {
        if buf.is_empty() {
            return Ok((0, 0));
        }
        let block_size = self.block_size();
        debug_assert!(
            transaction.skip_journal_checks
                || (buf.len() / block_size.get() as usize) * JOURNAL_CHECKSUM_BYTES_PER_BLOCK
                    + ranges.len() * MAX_JOURNAL_BYTES_PER_RANGE
                    <= TRANSACTION_MAX_JOURNAL_USAGE as usize,
            "Write is too large for a single transaction; callers must break up writes"
        );
        let store = self.store();
        let store_id = store.store_object_id();

        let owned_key;
        let (key_id, key): (u64, Option<&dyn Cipher>) = match encryption {
            WriteEncryption::None => (key_id.unwrap_or(VOLUME_DATA_KEY_ID), None),
            WriteEncryption::Store => {
                // Create a volume data key on-the-fly for encrypted stores when writing attributes
                // with `VOLUME_DATA_KEY_ID`.
                let (id, k) = if key_id == Some(VOLUME_DATA_KEY_ID) && self.is_encrypted {
                    (
                        VOLUME_DATA_KEY_ID,
                        Some(
                            self.get_or_create_key(transaction)
                                .await
                                .context("get_or_create_key failed")?,
                        ),
                    )
                } else {
                    self.get_key(key_id).await?
                };
                owned_key = k;
                (id, owned_key.as_deref())
            }
            WriteEncryption::Cipher(cipher) => {
                if cipher.crypt_ctx(self.object_id, attribute_id.raw(), 0).is_some()
                    && !store.filesystem().options().barriers_enabled
                {
                    return Err(anyhow!(FxfsError::InvalidArgs)
                        .context("Barriers must be enabled for inline encrypted writes."));
                }
                (key_id.unwrap_or(VOLUME_DATA_KEY_ID), Some(cipher))
            }
        };
        if let Some(key) = &key {
            if !key.supports_inline_encryption() {
                let mut slice = buf.as_mut_ptr_slice();
                for r in ranges {
                    let l = r.end - r.start;
                    let (head, tail) = slice.split_at_mut(l as usize);
                    key.encrypt(
                        self.object_id,
                        attribute_id.raw(),
                        0, /* TODO(https://fxbug.dev/421269588): plumb through device_offset. */
                        r.start,
                        MutPtrByteSlice::from(head),
                    )?;
                    slice = tail;
                }
            }
        }

        let mut allocated = 0;
        let allocator = store.allocator();
        let trace = self.trace();
        let mut writes = FuturesOrdered::new();

        let mut logical_ranges = ranges.iter();
        let mut current_range = logical_ranges.next().unwrap().clone();

        while !buf.is_empty() {
            let mut device_range = if let Some(range) =
                preallocation.as_mut().and_then(|h| h.take(transaction, buf.len() as u64))
            {
                range
            } else {
                allocator
                    .allocate(transaction, store_id, buf.len() as u64)
                    .await
                    .context("allocation failed")?
            };
            if trace {
                info!(
                    store_id,
                    oid = self.object_id(),
                    device_range:?,
                    len = device_range.end - device_range.start;
                    "A",
                );
            }
            let mut device_range_len = device_range.end - device_range.start;
            allocated += device_range_len;
            // If inline encryption is NOT supported, this loop should only happen once.
            while device_range_len > 0 {
                if current_range.end <= current_range.start {
                    current_range = logical_ranges.next().unwrap().clone();
                }
                let (crypt_ctx, split) = if let Some(key) = &key {
                    if key.supports_inline_encryption() {
                        let split = std::cmp::min(
                            current_range.end - current_range.start,
                            device_range_len,
                        );
                        let crypt_ctx =
                            key.crypt_ctx(self.object_id, attribute_id.raw(), current_range.start);
                        current_range.start += split;
                        (crypt_ctx, split)
                    } else {
                        (None, device_range_len)
                    }
                } else {
                    (None, device_range_len)
                };

                let (head, tail) = buf.split_at_mut(split as usize);
                buf = tail;

                writes.push_back(async move {
                    let len = head.len() as u64;
                    Result::<_, Error>::Ok((
                        device_range.start,
                        len,
                        self.write_aligned(
                            head.as_ref(),
                            device_range.start,
                            crypt_ctx,
                            WriteFlags::empty(),
                        )
                        .await?,
                    ))
                });
                device_range.start += split;
                device_range_len = device_range.end - device_range.start;
            }
        }

        self.store().logical_write_ops.fetch_add(1, Ordering::Relaxed);
        let ((mutations, checksums), deallocated) = try_join!(
            async {
                let mut current_range = 0..0;
                let mut mutations = Vec::new();
                let mut out_checksums = Vec::new();
                let mut ranges = ranges.iter();
                while let Some((mut device_offset, mut len, mut checksums)) =
                    writes.try_next().await?
                {
                    while len > 0 {
                        if current_range.end <= current_range.start {
                            current_range = ranges.next().unwrap().clone();
                        }
                        let chunk_len = std::cmp::min(len, current_range.end - current_range.start);
                        let tail = checksums.split_off((chunk_len / block_size) as usize);
                        if let Some(checksums) = checksums.maybe_as_ref() {
                            out_checksums.push((
                                device_offset..device_offset + chunk_len,
                                checksums.to_owned(),
                            ));
                        }
                        mutations.push(Mutation::merge_object(
                            ObjectKey::extent(
                                self.object_id(),
                                attribute_id,
                                current_range.start..current_range.start + chunk_len,
                            ),
                            ObjectValue::Extent(ExtentValue::new(
                                device_offset,
                                match checksums {
                                    MaybeChecksums::Fletcher(sums) => {
                                        if self.options.skip_checksums {
                                            ExtentMode::Raw
                                        } else {
                                            ExtentMode::Cow(Checksums::fletcher(sums))
                                        }
                                    }
                                    MaybeChecksums::None => ExtentMode::Raw,
                                },
                                key_id,
                            )),
                        ));
                        checksums = tail;
                        device_offset += chunk_len;
                        len -= chunk_len;
                        current_range.start += chunk_len;
                    }
                }
                Result::<_, Error>::Ok((mutations, out_checksums))
            },
            async {
                let mut deallocated = 0;
                for r in ranges {
                    deallocated +=
                        self.deallocate_old_extents(transaction, attribute_id, r.clone()).await?;
                }
                Result::<_, Error>::Ok(deallocated)
            }
        )?;

        for m in mutations {
            transaction.add(store_id, m);
        }

        // Only store checksums in the journal if barriers are not enabled.
        if !store.filesystem().options().barriers_enabled {
            for (r, c) in checksums {
                transaction.add_checksum(store_id, r, c, true);
            }
        }
        Ok((allocated, deallocated))
    }

    /// Writes to multiple ranges with data provided in `buf`.  The buffer can be modified in place
    /// if encryption takes place.  The ranges must all be aligned and no change to content size is
    /// applied; the caller is responsible for updating size if required.  If `key_id` is None, it
    /// means pick the default key for the object which is the fscrypt key if present, or the volume
    /// data key, or no key if it's an unencrypted file.
    pub async fn multi_write(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        self.multi_write_with_preallocation(transaction, attribute_id, key_id, None, ranges, buf)
            .await
    }

    pub async fn multi_write_with_cipher(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        cipher: Option<&dyn Cipher>,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        let encryption = cipher.map_or(WriteEncryption::Store, WriteEncryption::Cipher);
        self.multi_write_with_preallocation_impl(
            transaction,
            attribute_id,
            key_id,
            encryption,
            None,
            ranges,
            buf,
        )
        .await
    }

    /// Like [`Self::multi_write`], but first consumes space from `preallocation` (if present and
    /// non-empty) before falling back to [`Allocator::allocate`].  Callers must only write to new
    /// (previously unallocated) logical `ranges` while `preallocation` is alive so that nothing
    /// taken from the hold can be deallocated before the hold is dropped.
    pub async fn multi_write_with_preallocation(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        preallocation: Option<&mut Preallocation>,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        self.multi_write_with_preallocation_impl(
            transaction,
            attribute_id,
            key_id,
            WriteEncryption::Store,
            preallocation,
            ranges,
            buf,
        )
        .await
    }

    async fn multi_write_with_preallocation_impl(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: Option<u64>,
        encryption: WriteEncryption<'_>,
        preallocation: Option<&mut Preallocation>,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        let has_preallocation = preallocation.is_some();
        let (allocated, deallocated) = self
            .multi_write_internal(
                transaction,
                attribute_id,
                key_id,
                encryption,
                preallocation,
                ranges,
                buf,
            )
            .await?;
        debug_assert!(!has_preallocation || deallocated == 0);
        if allocated == 0 && deallocated == 0 {
            return Ok(());
        }
        self.update_allocated_size(transaction, allocated, deallocated).await
    }

    /// Write data to overwrite extents with the provided set of ranges. This makes a strong
    /// assumption that the ranges are actually going to be already allocated overwrite extents and
    /// will error out or do something wrong if they aren't. It also assumes the ranges passed to
    /// it are sorted.
    pub async fn multi_overwrite<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        attr_id: AttributeId,
        ranges: &[Range<u64>],
        mut buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        let block_size = self.block_size();
        let store = self.store();
        let tree = store.tree();
        let store_id = store.store_object_id();

        let (key_id, key) = self.get_key(None).await?;
        if let Some(key) = &key {
            if !key.supports_inline_encryption() {
                let mut slice = buf.as_mut_ptr_slice();
                for r in ranges {
                    let l = r.end - r.start;
                    let (head, tail) = slice.split_at_mut(l as usize);
                    key.encrypt(
                        self.object_id,
                        attr_id.raw(),
                        0, /* TODO(https://fxbug.dev/421269588): plumb through device_offset. */
                        r.start,
                        MutPtrByteSlice::from(head),
                    )?;
                    slice = tail;
                }
            }
        }

        let mut range_iter = ranges.iter();
        // There should be at least one range if the buffer has data in it
        let mut target_range = range_iter.next().unwrap().clone();
        let mut mutations = Vec::new();
        let writes = FuturesUnordered::new();

        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let mut iter = merger
            .query(Query::LimitedRange(&ObjectKey::extent(
                self.object_id(),
                attr_id,
                target_range.start..ranges.last().unwrap().end,
            )))
            .await?;

        loop {
            match iter.get() {
                Some(ItemRef {
                    key:
                        ObjectKey {
                            object_id,
                            data:
                                ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
                        },
                    value: ObjectValue::Extent(extent_value),
                    ..
                }) if *object_id == self.object_id() && *attribute_id == attr_id => {
                    // If this extent ends before the target range starts (not possible on the
                    // first loop because of the query parameters but possible on further loops),
                    // advance until we find a the next one we care about.
                    if extent.end <= target_range.start {
                        iter.advance().await?;
                        continue;
                    }
                    let (device_offset, mode) = match extent_value {
                        ExtentValue::None => {
                            return Err(anyhow!(FxfsError::Inconsistent)).with_context(|| {
                                format!(
                                    "multi_overwrite failed: target_range ({}, {}) overlaps with \
                                deleted extent found at ({}, {})",
                                    target_range.start, target_range.end, extent.start, extent.end,
                                )
                            });
                        }
                        ExtentValue::Some { device_offset, mode, .. } => (device_offset, mode),
                    };
                    // The ranges passed to this function should already by allocated, so
                    // extent records should exist for them.
                    if extent.start > target_range.start {
                        return Err(anyhow!(FxfsError::Inconsistent)).with_context(|| {
                            format!(
                                "multi_overwrite failed: target range ({}, {}) starts before first \
                            extent found at ({}, {})",
                                target_range.start, target_range.end, extent.start, extent.end,
                            )
                        });
                    }
                    let mut bitmap = match mode {
                        ExtentMode::Raw | ExtentMode::Cow(_) => {
                            return Err(anyhow!(FxfsError::Inconsistent)).with_context(|| {
                                format!(
                                    "multi_overwrite failed: \
                            extent from ({}, {}) which overlaps target range ({}, {}) had the \
                            wrong extent mode",
                                    extent.start, extent.end, target_range.start, target_range.end,
                                )
                            });
                        }
                        ExtentMode::OverwritePartial(bitmap) => {
                            OverwriteBitmaps::new(bitmap.clone())
                        }
                        ExtentMode::Overwrite => OverwriteBitmaps::None,
                    };
                    loop {
                        let offset_within_extent = target_range.start - extent.start;
                        let bitmap_offset = offset_within_extent / block_size;
                        let write_device_offset = *device_offset + offset_within_extent;
                        let write_end = min(extent.end, target_range.end);
                        let write_len = write_end - target_range.start;
                        let write_device_range =
                            write_device_offset..write_device_offset + write_len;
                        let (current_buf, remaining_buf) = buf.split_at_mut(write_len as usize);

                        bitmap.set_offset(bitmap_offset as usize);
                        let checksum_ranges = ChecksumRangeChunk::group_first_write_ranges(
                            &mut bitmap,
                            block_size,
                            write_device_range,
                        );

                        let crypt_ctx = if let Some(key) = &key {
                            key.crypt_ctx(self.object_id, attr_id.raw(), target_range.start)
                        } else {
                            None
                        };

                        writes.push(async move {
                            let maybe_checksums = self
                                .write_aligned(
                                    current_buf.as_ref(),
                                    write_device_offset,
                                    crypt_ctx,
                                    WriteFlags::empty(),
                                )
                                .await?;
                            Ok::<_, Error>(match maybe_checksums {
                                MaybeChecksums::None => Vec::new(),
                                MaybeChecksums::Fletcher(checksums) => checksum_ranges
                                    .into_iter()
                                    .map(
                                        |ChecksumRangeChunk {
                                             checksum_range,
                                             device_range,
                                             is_first_write,
                                         }| {
                                            (
                                                device_range,
                                                checksums[checksum_range].to_vec(),
                                                is_first_write,
                                            )
                                        },
                                    )
                                    .collect(),
                            })
                        });
                        buf = remaining_buf;
                        target_range.start += write_len;
                        if target_range.start == target_range.end {
                            match range_iter.next() {
                                None => break,
                                Some(next_range) => target_range = next_range.clone(),
                            }
                        }
                        if extent.end <= target_range.start {
                            break;
                        }
                    }
                    if let Some((mut bitmap, write_bitmap)) = bitmap.take_bitmaps() {
                        if bitmap.or(&write_bitmap) {
                            let mode = if bitmap.all() {
                                ExtentMode::Overwrite
                            } else {
                                ExtentMode::OverwritePartial(bitmap)
                            };
                            mutations.push(Mutation::merge_object(
                                ObjectKey::extent(self.object_id(), attr_id, extent.clone().into()),
                                ObjectValue::Extent(ExtentValue::new(*device_offset, mode, key_id)),
                            ))
                        }
                    }
                    if target_range.start == target_range.end {
                        break;
                    }
                    iter.advance().await?;
                }
                // We've either run past the end of the existing extents or something is wrong with
                // the tree. The main section should break if it finishes the ranges, so either
                // case, this is an error.
                _ => bail!(anyhow!(FxfsError::Internal).context(
                    "found a non-extent object record while there were still ranges to process"
                )),
            }
        }

        let checksums = writes.try_collect::<Vec<_>>().await?;
        // Only store checksums in the journal if barriers are not enabled.
        if !store.filesystem().options().barriers_enabled {
            for (r, c, first_write) in checksums.into_iter().flatten() {
                transaction.add_checksum(store_id, r, c, first_write);
            }
        }

        for m in mutations {
            transaction.add(store_id, m);
        }

        Ok(())
    }

    /// Returns a closure suitable for [`CommittedTransaction::on_abort`] that queues a graveyard
    /// `Trim` request for this object if the transaction is dropped before its final commit.
    pub(crate) fn queue_trim_on_abort(&self) -> impl FnOnce() + Send + Sync + 'static + use<S> {
        let owner = self.owner.clone();
        let object_id = self.object_id();
        move || {
            let store = owner.store();
            store
                .filesystem()
                .ensure_local()
                .graveyard()
                .queue_trim(store.store_object_id(), object_id);
        }
    }

    /// Writes an attribute that should not already exist and therefore does not require trimming.
    ///
    /// For encrypted objects whose `FSCRYPT_KEY_ID` is `EncryptionKey::Fxfs` or
    /// `EncryptionKey::FxfsSingleKey` (which domain-separate tweaks by `attribute_id`), this
    /// encrypts using `FSCRYPT_KEY_ID` so the attribute shares the file's data key. Otherwise
    /// (including `FscryptInoLblk32File` and `FscryptInoLblk64File`, whose tweaks ignore
    /// `attribute_id`), this writes using `VOLUME_DATA_KEY_ID`.
    ///
    /// If `data.len() <= WRITE_ATTR_BATCH_SIZE`, everything is added to `transaction` without
    /// committing and returned to the caller.
    ///
    /// If `data.len() > WRITE_ATTR_BATCH_SIZE`, the write is split into multiple transactions:
    /// - The first transaction adds the `AttributeKey::Attribute` entry and a graveyard entry,
    ///   writes the first chunk, and commits.
    /// - Intermediate transactions write subsequent chunks and commit via
    ///   `CommittedTransaction::continue_transaction`.
    /// - The final transaction writes the last chunk and removes the attribute from the graveyard,
    ///   and is returned uncommitted to the caller.
    ///
    /// When split across multiple transactions, the returned transaction has an `on_abort`
    /// callback set so that if it is dropped without committing, an attribute tombstone is
    /// enqueued to the graveyard to clean up any already-committed extents.
    #[trace]
    pub async fn write_new_attr<'a>(
        &self,
        transaction: Transaction<'a>,
        attribute_id: AttributeId,
        data: &[u8],
    ) -> Result<Transaction<'a>, Error> {
        self.write_new_attr_with_value(
            transaction,
            attribute_id,
            data,
            ObjectValue::attribute(data.len() as u64, false),
        )
        .await
    }

    /// Like [`Self::write_new_attr`], but stores `value` (an attribute variant whose size must
    /// equal `data.len()`) as the attribute record.
    pub async fn write_new_attr_with_value<'a>(
        &self,
        mut transaction: Transaction<'a>,
        attribute_id: AttributeId,
        data: &[u8],
        value: ObjectValue,
    ) -> Result<Transaction<'a>, Error> {
        debug_assert!(matches!(
            value,
            ObjectValue::Attribute { size, .. } | ObjectValue::BlobMetadataAttribute { size, .. }
                if size == data.len() as u64
        ));
        #[cfg(debug_assertions)]
        debug_assert!(
            !self
                .store()
                .tree()
                .exists(&ObjectKey::attribute(
                    self.object_id(),
                    attribute_id,
                    AttributeKey::Attribute,
                ))
                .await?,
            "write_new_attr_with_value called on an existing attribute"
        );
        transaction.add(
            self.store().store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute),
                value,
            ),
        );
        let chunks = data.chunks(WRITE_ATTR_BATCH_SIZE);
        let num_chunks = chunks.len();
        if num_chunks > 1 {
            self.store().add_attribute_to_graveyard(
                &mut transaction,
                self.object_id(),
                attribute_id,
            );
        }
        let key_id = if self.is_encrypted {
            let keys = self.store().get_keys(self.object_id).await?;
            if matches!(
                keys.iter().find(|(id, _)| *id == FSCRYPT_KEY_ID),
                Some((_, EncryptionKey::Fxfs(_) | EncryptionKey::FxfsSingleKey(_)))
            ) {
                FSCRYPT_KEY_ID
            } else {
                VOLUME_DATA_KEY_ID
            }
        } else {
            VOLUME_DATA_KEY_ID
        };
        let mut start_offset = 0;
        for (i, chunk) in chunks.enumerate() {
            start_offset += self
                .write_new_attr_chunk(
                    &mut transaction,
                    attribute_id,
                    key_id,
                    /* encrypt: */ true,
                    start_offset,
                    chunk,
                )
                .await?;
            // Do not commit the last chunk.
            if i < num_chunks - 1 {
                let mut committed = transaction.commit().await?;
                if i == 0 {
                    let owner = self.owner.clone();
                    let object_id = self.object_id();
                    committed.on_abort(move || {
                        let store = owner.store();
                        store.filesystem().ensure_local().graveyard().queue_tombstone_attribute(
                            store.store_object_id(),
                            object_id,
                            attribute_id,
                        );
                    });
                }
                transaction = committed.continue_transaction().await?;
            }
        }
        if num_chunks > 1 {
            self.store().remove_attribute_from_graveyard(
                &mut transaction,
                self.object_id(),
                attribute_id,
            );
        }
        Ok(transaction)
    }

    /// Writes a new attribute that fits within a single transaction
    /// (`data.len() <= WRITE_ATTR_BATCH_SIZE`) into `transaction`.
    ///
    /// If `encrypt` is true, `data` is encrypted using `key_id`; otherwise `data` is written as-is
    /// (for pre-encrypted data such as fscrypt symlinks).
    pub async fn write_new_attr_in_txn(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        data: &[u8],
        key_id: u64,
        encrypt: bool,
    ) -> Result<(), Error> {
        assert!(data.len() <= WRITE_ATTR_BATCH_SIZE);
        transaction.add(
            self.store().store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute),
                ObjectValue::attribute(data.len() as u64, false),
            ),
        );
        if !data.is_empty() {
            self.write_new_attr_chunk(transaction, attribute_id, key_id, encrypt, 0, data).await?;
        }
        Ok(())
    }

    async fn write_new_attr_chunk(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        key_id: u64,
        encrypt: bool,
        start_offset: u64,
        chunk: &[u8],
    ) -> Result<u64, Error> {
        let rounded_len = self.block_size().align_up(chunk.len() as u64).unwrap();
        let mut buffer = self.store().device.allocate_buffer(rounded_len as usize).await;
        let mut slice = buffer.as_mut_ptr_slice();
        slice.subslice_mut(0..chunk.len()).copy_from_slice(chunk);
        slice.subslice_mut(chunk.len()..slice.len()).fill(0);
        let encryption = if encrypt { WriteEncryption::Store } else { WriteEncryption::None };
        let (allocated, deallocated) = self
            .multi_write_internal(
                transaction,
                attribute_id,
                Some(key_id),
                encryption,
                /* preallocation: */ None,
                &[start_offset..start_offset + rounded_len],
                buffer.as_mut(),
            )
            .await?;
        if allocated != 0 || deallocated != 0 {
            self.update_allocated_size(transaction, allocated, deallocated).await?;
        }
        Ok(rounded_len)
    }

    /// Writes an entire attribute. Returns whether or not the attribute needs to continue being
    /// trimmed - if the new data is shorter than the old data, this will trim any extents beyond
    /// the end of the new size, but if there were too many for a single transaction, a commit
    /// needs to be made before trimming again, so the responsibility is left to the caller so as
    /// to not accidentally split the transaction when it's not in a consistent state.  This will
    /// write using the volume data key; the fscrypt key is not supported.
    pub async fn write_attr(
        &self,
        transaction: &mut Transaction<'_>,
        attribute_id: AttributeId,
        data: &[u8],
    ) -> Result<NeedsTrim, Error> {
        let rounded_len = self.block_size().align_up(data.len() as u64).unwrap();
        let store = self.store();
        let tree = store.tree();
        let should_trim = tree
            .find_map(
                &ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute),
                |item| match item.value {
                    ObjectValue::Attribute { size: _, has_overwrite_extents: true } => {
                        Err(anyhow!(FxfsError::Inconsistent)
                            .context("write_attr on an attribute with overwrite extents"))
                    }
                    ObjectValue::Attribute { size, .. }
                    | ObjectValue::BlobMetadataAttribute { size, .. } => {
                        Ok((data.len() as u64) < *size)
                    }
                    _ => Err(FxfsError::Inconsistent.into()),
                },
            )
            .await?
            .transpose()?
            .unwrap_or(false);
        let mut buffer = self.store().device.allocate_buffer(rounded_len as usize).await;
        let mut slice = buffer.as_mut_ptr_slice();
        slice.subslice_mut(0..data.len()).copy_from_slice(data);
        slice.subslice_mut(data.len()..slice.len()).fill(0);
        self.multi_write(
            transaction,
            attribute_id,
            Some(VOLUME_DATA_KEY_ID),
            &[0..rounded_len],
            buffer.as_mut(),
        )
        .await?;
        transaction.add(
            self.store().store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(self.object_id(), attribute_id, AttributeKey::Attribute),
                ObjectValue::attribute(data.len() as u64, false),
            ),
        );
        if should_trim {
            self.shrink(transaction, attribute_id, data.len() as u64).await
        } else {
            Ok(NeedsTrim(false))
        }
    }

    pub async fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, Error> {
        match self.lookup_extended_attribute(name).await?.ok_or(FxfsError::NotFound)? {
            ExtendedAttributeValue::Inline(value) => Ok(value),
            ExtendedAttributeValue::AttributeId(id) => {
                Ok(self.read_attr(id).await?.ok_or(FxfsError::Inconsistent)?.into_vec())
            }
        }
    }

    pub async fn set_extended_attribute(
        &self,
        name: Vec<u8>,
        value: Vec<u8>,
        mode: SetExtendedAttributeMode,
    ) -> Result<(), Error> {
        let store = self.store();
        // NB: We need to take this lock before we potentially look up the value to prevent racing
        // with another set.
        let keys = lock_keys![LockKey::object(store.store_object_id(), self.object_id())];
        let mut transaction = store.new_transaction(keys, Options::default()).await?;
        self.set_extended_attribute_impl(name, value, mode, &mut transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn set_extended_attribute_impl(
        &self,
        name: Vec<u8>,
        value: Vec<u8>,
        mode: SetExtendedAttributeMode,
        transaction: &mut Transaction<'_>,
    ) -> Result<(), Error> {
        ensure!(name.len() <= MAX_XATTR_NAME_SIZE, FxfsError::TooBig);
        ensure!(value.len() <= MAX_XATTR_VALUE_SIZE, FxfsError::TooBig);
        let object_key = ObjectKey::extended_attribute(self.object_id(), name.clone());

        let existing_attribute_id = match (mode, self.lookup_extended_attribute(name).await?) {
            (SetExtendedAttributeMode::Create, Some(_)) => bail!(FxfsError::AlreadyExists),
            (SetExtendedAttributeMode::Replace, None) => bail!(FxfsError::NotFound),
            (_, Some(ExtendedAttributeValue::AttributeId(id))) => Some(id),
            (_, Some(ExtendedAttributeValue::Inline(_)) | None) => None,
        };

        if let Some(attribute_id) = existing_attribute_id {
            // If we already have an attribute id allocated for this extended attribute, we always
            // use it, even if the value has shrunk enough to be stored inline. We don't need to
            // worry about trimming here for the same reason we don't need to worry about it when
            // we delete xattrs - they simply aren't large enough to ever need more than one
            // transaction.
            let _ = self.write_attr(transaction, attribute_id, &value).await?;
        } else if value.len() <= MAX_INLINE_XATTR_SIZE {
            transaction.add(
                self.store().store_object_id(),
                Mutation::replace_or_insert_object(
                    object_key,
                    ObjectValue::inline_extended_attribute(value),
                ),
            );
        } else {
            // If there isn't an existing attribute id and we are going to store the value in
            // an attribute, find the next empty attribute id in the range. We search for fxfs
            // attribute records specifically, instead of the extended attribute records, because
            // even if the extended attribute record is removed the attribute may not be fully
            // trimmed yet.
            let attribute_id = self.find_unused_xattr_attribute_id(|_| true).await?;

            // We know this won't need trimming because it's a new attribute.
            let _ = self.write_attr(transaction, attribute_id, &value).await?;
            transaction.add(
                self.store().store_object_id(),
                Mutation::replace_or_insert_object(
                    object_key,
                    ObjectValue::extended_attribute(attribute_id),
                ),
            );
        }

        Ok(())
    }

    /// Returns the lowest unused attribute ID in `XATTR_RANGE_START..XATTR_RANGE_END` for which
    /// `filter` returns `true`, or `FxfsError::NoSpace` if none is available.
    ///
    /// Scans both `Attribute` records and `GraveyardAttributeEntry` records (ignoring deleted
    /// tombstones) so attribute IDs staged in or queued for the graveyard are not reused before
    /// they are reaped. Callers should hold `LockKey::object(store_id, self.object_id())`.
    async fn find_unused_xattr_attribute_id(
        &self,
        filter: impl Fn(AttributeId) -> bool,
    ) -> Result<AttributeId, Error> {
        let store = self.store();
        let object_id = self.object_id();
        let graveyard_dir_id = store.graveyard_directory_object_id();

        let mut candidates = (AttributeId::XATTR_RANGE_START.raw()
            ..AttributeId::XATTR_RANGE_END.raw())
            .map(AttributeId)
            .filter(|&id| filter(id))
            .peekable();
        let Some(&first) = candidates.peek() else {
            return Err(FxfsError::NoSpace.into());
        };

        let layer_set = store.tree().layer_set();
        let mut attr_merger = layer_set.merger();
        let mut attr_iter = attr_merger
            .query(Query::FullRange(&ObjectKey::attribute(
                object_id,
                first,
                AttributeKey::Attribute,
            )))
            .await?;

        let mut graveyard_merger = layer_set.merger();
        let mut graveyard_iter = graveyard_merger
            .query(Query::FullRange(&ObjectKey::graveyard_attribute_entry(
                graveyard_dir_id,
                object_id,
                first,
            )))
            .await?;

        for candidate in candidates {
            let mut attr_collision = false;
            while let Some(ItemRef { key, value, .. }) = attr_iter.get() {
                let ObjectKey {
                    object_id: k_oid,
                    data: ObjectKeyData::Attribute(attr_id, attr_key),
                } = key
                else {
                    break;
                };
                if *k_oid != object_id || *attr_id >= AttributeId::XATTR_RANGE_END {
                    break;
                }
                let is_deleted = matches!(value, ObjectValue::None)
                    || matches!(
                        (attr_key, value),
                        (AttributeKey::Extent(_), ObjectValue::Extent(ExtentValue::None))
                    );
                if *attr_id < candidate || is_deleted {
                    attr_iter.advance().await?;
                } else {
                    attr_collision = *attr_id == candidate;
                    break;
                }
            }
            if attr_collision {
                continue;
            }

            let mut graveyard_collision = false;
            while let Some(ItemRef { key, value, .. }) = graveyard_iter.get() {
                let ObjectKey {
                    object_id: k_oid,
                    data:
                        ObjectKeyData::GraveyardAttributeEntry {
                            object_id: target_oid,
                            attribute_id: attr_id,
                        },
                } = key
                else {
                    break;
                };
                if *k_oid != graveyard_dir_id
                    || *target_oid != object_id
                    || *attr_id >= AttributeId::XATTR_RANGE_END
                {
                    break;
                }
                if *attr_id < candidate || matches!(value, ObjectValue::None) {
                    graveyard_iter.advance().await?;
                } else {
                    graveyard_collision = *attr_id == candidate;
                    break;
                }
            }
            if !graveyard_collision {
                return Ok(candidate);
            }
        }

        Err(FxfsError::NoSpace.into())
    }

    /// Allocates an unused attribute ID in `XATTR_RANGE_START..XATTR_RANGE_END` matching `filter`,
    /// writes `value` to it, and inserts a `GraveyardAttributeEntry` in `transaction` so the
    /// attribute is automatically reaped on crash if not adopted.
    ///
    /// Callers must hold `LockKey::object(store_id, self.object_id())` in `transaction`.
    pub async fn create_graveyarded_extended_attribute(
        &self,
        transaction: &mut Transaction<'_>,
        value: &[u8],
        filter: impl Fn(AttributeId) -> bool,
    ) -> Result<AttributeId, Error> {
        ensure!(value.len() <= MAX_XATTR_VALUE_SIZE, FxfsError::TooBig);
        let attribute_id = self.find_unused_xattr_attribute_id(filter).await?;
        let needs_trim = self.write_attr(transaction, attribute_id, value).await?;
        assert!(!needs_trim.0);
        self.store().add_attribute_to_graveyard(transaction, self.object_id(), attribute_id);
        Ok(attribute_id)
    }

    pub async fn remove_extended_attribute(&self, name: Vec<u8>) -> Result<(), Error> {
        let store = self.store();
        let object_key = ObjectKey::extended_attribute(self.object_id(), name.clone());

        // NB: The API says we have to return an error if the attribute doesn't exist, so we have
        // to look it up first to make sure we have a record of it before we delete it. Make sure
        // we take a lock and make a transaction before we do so we don't race with other
        // operations.
        let keys = lock_keys![LockKey::object(store.store_object_id(), self.object_id())];
        let mut transaction = store.new_transaction(keys, Options::default()).await?;

        let attribute_to_delete =
            match self.lookup_extended_attribute(name).await?.ok_or(FxfsError::NotFound)? {
                ExtendedAttributeValue::AttributeId(id) => Some(id),
                ExtendedAttributeValue::Inline(_) => None,
            };

        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(object_key, ObjectValue::None),
        );

        // If the attribute wasn't stored inline, we need to deallocate all the extents too. This
        // would normally need to interact with the graveyard for correctness - if there are too
        // many extents to delete to fit in a single transaction then we could potentially have
        // consistency issues. However, the maximum size of an extended attribute is small enough
        // that it will never come close to that limit even in the worst case, so we just delete
        // everything in one shot.
        if let Some(attribute_id) = attribute_to_delete {
            let trim_result = store
                .trim_some(
                    &mut transaction,
                    self.object_id(),
                    attribute_id,
                    TrimMode::FromOffset(0),
                )
                .await?;
            // In case you didn't read the comment above - this should not be used to delete
            // arbitrary attributes!
            assert_matches!(trim_result, TrimResult::Done(_));
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(self.object_id, attribute_id, AttributeKey::Attribute),
                    ObjectValue::None,
                ),
            );
        }

        transaction.commit().await?;
        Ok(())
    }

    /// Reads the [`ObjectProperties`] for a regular file object using `data_attribute_size` for
    /// `ObjectProperties::data_attribute_size`.
    pub async fn get_file_properties(
        &self,
        data_attribute_size: u64,
    ) -> Result<ObjectProperties, Error> {
        // We don't take a read guard here since the object properties are contained in a single
        // object, which cannot be inconsistent. `data_attribute_size` is provided by the caller.
        let value = self
            .store()
            .tree
            .find_value(&ObjectKey::object(self.object_id()))
            .await?
            .expect("Unable to find object record");
        match value {
            ObjectValue::Object {
                kind: ObjectKind::File { refs, .. },
                attributes:
                    ObjectAttributes {
                        creation_time,
                        modification_time,
                        posix_attributes,
                        access_time,
                        change_time,
                        ..
                    },
                legacy_allocated_size,
            } => {
                let allocated_size = self
                    .store()
                    .get_allocated_size(self.object_id(), legacy_allocated_size)
                    .await?;
                Ok(ObjectProperties {
                    refs,
                    allocated_size,
                    data_attribute_size,
                    creation_time,
                    modification_time,
                    access_time,
                    change_time,
                    sub_dirs: 0,
                    posix_attributes,
                    dir_type: DirType::Normal,
                })
            }
            _ => bail!(FxfsError::NotFile),
        }
    }

    /// Returns a future that will pre-fetches the keys so as to avoid paying the performance
    /// penalty later. Must ensure that the object is not removed before the future completes.
    pub fn pre_fetch_keys(&self) -> Option<impl Future<Output = ()> + use<S>> {
        if self.is_encrypted {
            let owner = self.owner.clone();
            let object_id = self.object_id;
            Some(async move {
                let store = owner.store();
                if let Some(crypt) = store.crypt() {
                    let _ = store
                        .key_manager
                        .get_keys(
                            object_id,
                            crypt.as_ref(),
                            &mut Some(async || store.get_keys(object_id).await),
                            /* force= */ false,
                        )
                        .await;
                }
            })
        } else {
            None
        }
    }

    /// When the symlink is unlocked, this function decrypts `link` and returns a bag of bytes that
    /// is identical to that which was passed in as the target on `create_symlink`.
    /// If the symlink is locked, this function hashes the encrypted `link` with Sha256 in order to
    /// get a standard length and then base64 encodes the hash and returns that to the caller.
    pub async fn read_encrypted_symlink(&self, link: Vec<u8>) -> Result<Vec<u8>, Error> {
        self.store().read_encrypted_symlink(self.object_id, link).await
    }

    /// Returns the link of a symlink object.
    pub async fn read_symlink(&self) -> Result<Vec<u8>, Error> {
        match resolve_symlink(self.store(), self.object_id).await? {
            SymlinkTarget::Inline(link) => Ok(link),
            SymlinkTarget::Encrypted(link) => self.read_encrypted_symlink(link).await,
            SymlinkTarget::NonInline => self.read_non_inline_symlink().await,
        }
    }

    pub(crate) async fn read_non_inline_symlink(&self) -> Result<Vec<u8>, Error> {
        // Both fscrypt and non-fscrypt spilled symlinks use `NonInlineSymlink`. In LSM-tree key
        // order, `ObjectKeyData::Keys` (if present) immediately follows `ObjectKeyData::Object`
        // and precedes `AttributeId::DATA`. We check whether `FSCRYPT_KEY_ID` is present to
        // determine how `AttributeId::DATA` was encrypted:
        // - If `FSCRYPT_KEY_ID` is present, the target was encrypted in fscrypt symlink mode
        //   (`encrypt_symlink`) and written pre-encrypted to `AttributeId::DATA`. Normal attribute
        //   reads (`read_attr_from_iter`) use data-mode decryption (`Cipher::decrypt`), which is
        //   unsupported for the fscrypt symlink cipher and would also fail when the key is locked,
        //   so we read the raw ciphertext without decrypting and let `read_encrypted_symlink`
        //   decrypt it (or return a `ProxyFilename` if locked).
        // - Otherwise, the attribute uses standard Fxfs volume data key encryption
        //   (`VOLUME_DATA_KEY_ID`), which `read_attr_from_iter` decrypts directly.
        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let mut iter = merger.query(Query::FullRange(&ObjectKey::keys(self.object_id))).await?;
        let mut is_fscrypt = false;
        loop {
            match iter.get() {
                Some(ItemRef {
                    key: ObjectKey { object_id, data: ObjectKeyData::Keys },
                    value: ObjectValue::Keys(keys),
                    ..
                }) if *object_id == self.object_id => {
                    is_fscrypt = keys.get(FSCRYPT_KEY_ID).is_some();
                }
                Some(ItemRef {
                    key:
                        ObjectKey {
                            object_id,
                            data:
                                ObjectKeyData::Attribute(AttributeId::DATA, AttributeKey::Attribute),
                        },
                    value: ObjectValue::Attribute { .. },
                    ..
                }) if *object_id == self.object_id => break,
                _ => bail!(FxfsError::Inconsistent),
            }
            iter.advance().await?;
        }
        if is_fscrypt {
            let link = self.read_attr_from_iter_impl(iter, /* decrypt: */ false).await?.into_vec();
            self.read_encrypted_symlink(link).await
        } else {
            Ok(self.read_attr_from_iter(iter).await?.into_vec())
        }
    }
}

/// When truncating an object, sometimes it might not be possible to complete the transaction in a
/// single transaction, in which case the caller needs to finish trimming the object in subsequent
/// transactions (by calling ObjectStore::trim).
#[must_use]
pub struct NeedsTrim(pub bool);

#[cfg(test)]
mod tests {
    use super::{ChecksumRangeChunk, OverwriteBitmaps};
    use crate::bitmap::Bitmap;
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem};
    use crate::lsm_tree::types::Item;
    use crate::object_handle::{ObjectHandle, WriteObjectHandle};
    use crate::object_store::data_object_handle::WRITE_ATTR_BATCH_SIZE;
    use crate::object_store::extent_record::{ExtentMode, ExtentValue};
    use crate::object_store::object_record::ObjectKeyData;
    use crate::object_store::transaction::{Mutation, ObjectStoreMutation, Options, lock_keys};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        AttributeId, AttributeKey, DataObjectHandle, Directory, ExtendedAttributeValue,
        FSCRYPT_KEY_ID, HandleOptions, LockKey, NewChildStoreOptions, ObjectKey, ObjectStore,
        ObjectValue, SetExtendedAttributeMode, StoreObjectHandle, StoreOptions, VOLUME_DATA_KEY_ID,
    };
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use futures::{TryStreamExt, join};
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use storage_units::BlockSize;
    use test_case::test_case;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;
    const TEST_OBJECT_NAME: &str = "foo";

    fn is_error(actual: anyhow::Error, expected: FxfsError) {
        assert_eq!(*actual.root_cause().downcast_ref::<FxfsError>().unwrap(), expected)
    }

    async fn test_filesystem() -> OpenFxFilesystem {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        FxFilesystem::new_empty(device).await.expect("new_empty failed")
    }

    async fn test_filesystem_and_empty_object() -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>)
    {
        let fs = test_filesystem().await;
        let store = fs.root_store();

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let object =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");

        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory
            .add_child_file(&mut transaction, TEST_OBJECT_NAME, &object)
            .await
            .expect("add_child_file failed");

        transaction.commit().await.expect("commit failed");

        (fs, object)
    }

    #[fuchsia::test]
    async fn test_extent_stream() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        // Write 8KiB at offset 0 and 8KiB at offset 16KiB, leaving a hole in between.
        let mut buf = object.allocate_buffer(8192).await;
        buf.as_mut_ptr_slice().fill(0xaa);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        object.write_or_append(Some(16384), buf.as_ref()).await.expect("write failed");

        let basic = StoreObjectHandle::new(
            object.owner().clone(),
            object.object_id(),
            HandleOptions::default(),
            false,
        );

        let store = fs.root_store();
        let layer_set = store.tree.layer_set();
        let mut merger = layer_set.merger();

        let stream = basic
            .extent_stream(&mut merger, AttributeId::DATA)
            .await
            .expect("extent_stream failed");

        let result: Vec<_> = stream.try_collect().await.expect("stream item error");

        // Expect 2 physical mappings
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, 0..8192);
        assert!(matches!(result[0].1, ExtentValue::Some { .. }));
        assert_eq!(result[1].0, 16384..24576);
        assert!(matches!(result[1].1, ExtentValue::Some { .. }));
    }

    #[fuchsia::test(threads = 3)]
    async fn extended_attribute_double_remove() {
        // This test is intended to trip a potential race condition in remove. Removing an
        // attribute that doesn't exist is an error, so we need to check before we remove, but if
        // we aren't careful, two parallel removes might both succeed in the check and then both
        // remove the value.
        let (fs, object) = test_filesystem_and_empty_object().await;
        let basic = Arc::new(StoreObjectHandle::new(
            object.owner().clone(),
            object.object_id(),
            HandleOptions::default(),
            false,
        ));
        let basic_a = basic.clone();
        let basic_b = basic.clone();

        basic
            .set_extended_attribute(
                b"security.selinux".to_vec(),
                b"bar".to_vec(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .expect("failed to set attribute");

        // Try to remove the attribute twice at the same time. One should succeed in the race and
        // return Ok, and the other should fail the race and return NOT_FOUND.
        let a_task = fasync::Task::spawn(async move {
            basic_a.remove_extended_attribute(b"security.selinux".to_vec()).await
        });
        let b_task = fasync::Task::spawn(async move {
            basic_b.remove_extended_attribute(b"security.selinux".to_vec()).await
        });
        match join!(a_task, b_task) {
            (Ok(()), Ok(())) => panic!("both remove calls succeeded"),
            (Err(_), Err(_)) => panic!("both remove calls failed"),

            (Ok(()), Err(e)) => is_error(e, FxfsError::NotFound),
            (Err(e), Ok(())) => is_error(e, FxfsError::NotFound),
        }

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn extended_attribute_double_create() {
        // This test is intended to trip a potential race in set when using the create flag,
        // similar to above. If the create mode is set, we need to check that the attribute isn't
        // already created, but if two parallel creates both succeed in that check, and we aren't
        // careful with locking, they will both succeed and one will overwrite the other.
        let (fs, object) = test_filesystem_and_empty_object().await;
        let basic = Arc::new(StoreObjectHandle::new(
            object.owner().clone(),
            object.object_id(),
            HandleOptions::default(),
            false,
        ));
        let basic_a = basic.clone();
        let basic_b = basic.clone();

        // Try to set the attribute twice at the same time. One should succeed in the race and
        // return Ok, and the other should fail the race and return ALREADY_EXISTS.
        let a_task = fasync::Task::spawn(async move {
            basic_a
                .set_extended_attribute(
                    b"security.selinux".to_vec(),
                    b"one".to_vec(),
                    SetExtendedAttributeMode::Create,
                )
                .await
        });
        let b_task = fasync::Task::spawn(async move {
            basic_b
                .set_extended_attribute(
                    b"security.selinux".to_vec(),
                    b"two".to_vec(),
                    SetExtendedAttributeMode::Create,
                )
                .await
        });
        match join!(a_task, b_task) {
            (Ok(()), Ok(())) => panic!("both set calls succeeded"),
            (Err(_), Err(_)) => panic!("both set calls failed"),

            (Ok(()), Err(e)) => {
                assert_eq!(
                    basic
                        .get_extended_attribute(b"security.selinux".to_vec())
                        .await
                        .expect("failed to get xattr"),
                    b"one"
                );
                is_error(e, FxfsError::AlreadyExists);
            }
            (Err(e), Ok(())) => {
                assert_eq!(
                    basic
                        .get_extended_attribute(b"security.selinux".to_vec())
                        .await
                        .expect("failed to get xattr"),
                    b"two"
                );
                is_error(e, FxfsError::AlreadyExists);
            }
        }

        fs.close().await.expect("Close failed");
    }

    struct TestAttr {
        name: Vec<u8>,
        value: Vec<u8>,
    }

    impl TestAttr {
        fn new(name: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Self {
            Self { name: name.as_ref().to_vec(), value: value.as_ref().to_vec() }
        }
        fn name(&self) -> Vec<u8> {
            self.name.clone()
        }
        fn value(&self) -> Vec<u8> {
            self.value.clone()
        }
    }

    #[fuchsia::test]
    async fn extended_attributes() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let test_attr = TestAttr::new(b"security.selinux", b"foo");

        assert_eq!(object.list_extended_attributes().await.unwrap(), Vec::<Vec<u8>>::new());
        is_error(
            object.get_extended_attribute(test_attr.name()).await.unwrap_err(),
            FxfsError::NotFound,
        );

        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(object.list_extended_attributes().await.unwrap(), vec![test_attr.name()]);
        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );

        object.remove_extended_attribute(test_attr.name()).await.unwrap();
        assert_eq!(object.list_extended_attributes().await.unwrap(), Vec::<Vec<u8>>::new());
        is_error(
            object.get_extended_attribute(test_attr.name()).await.unwrap_err(),
            FxfsError::NotFound,
        );

        // Make sure we can object the same attribute being set again.
        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(object.list_extended_attributes().await.unwrap(), vec![test_attr.name()]);
        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );

        object.remove_extended_attribute(test_attr.name()).await.unwrap();
        assert_eq!(object.list_extended_attributes().await.unwrap(), Vec::<Vec<u8>>::new());
        is_error(
            object.get_extended_attribute(test_attr.name()).await.unwrap_err(),
            FxfsError::NotFound,
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn extended_attribute_invalid_id_range() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let store = object.owner();
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), object.object_id())],
                Options::default(),
            )
            .await
            .unwrap();
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(object.object_id(), b"bad_attr".to_vec()),
                ObjectValue::extended_attribute(AttributeId::DATA),
            ),
        );
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(object.object_id(), fio::SELINUX_CONTEXT_NAME.into()),
                ObjectValue::extended_attribute(AttributeId::DATA),
            ),
        );
        transaction.commit().await.unwrap();

        is_error(
            object.lookup_extended_attribute(b"bad_attr".to_vec()).await.unwrap_err(),
            FxfsError::Inconsistent,
        );
        is_error(object.get_inline_selinux_context().await.unwrap_err(), FxfsError::Inconsistent);
        is_error(
            object.get_extended_attribute(b"bad_attr".to_vec()).await.unwrap_err(),
            FxfsError::Inconsistent,
        );
        is_error(
            object
                .set_extended_attribute(
                    b"bad_attr".to_vec(),
                    b"new_val".to_vec(),
                    SetExtendedAttributeMode::Set,
                )
                .await
                .unwrap_err(),
            FxfsError::Inconsistent,
        );
        is_error(
            object.remove_extended_attribute(b"bad_attr".to_vec()).await.unwrap_err(),
            FxfsError::Inconsistent,
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn large_extended_attribute() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let test_attr = TestAttr::new(b"security.selinux", vec![3u8; 300]);

        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );

        // Probe the fxfs attributes to make sure it did the expected thing. This relies on inside
        // knowledge of how the attribute id is chosen.
        assert_eq!(
            object
                .read_attr(AttributeId::XATTR_RANGE_START)
                .await
                .expect("read_attr failed")
                .expect("read_attr returned none")
                .into_vec(),
            test_attr.value()
        );

        object.remove_extended_attribute(test_attr.name()).await.unwrap();
        is_error(
            object.get_extended_attribute(test_attr.name()).await.unwrap_err(),
            FxfsError::NotFound,
        );

        // Make sure we can object the same attribute being set again.
        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );
        object.remove_extended_attribute(test_attr.name()).await.unwrap();
        is_error(
            object.get_extended_attribute(test_attr.name()).await.unwrap_err(),
            FxfsError::NotFound,
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn lookup_extended_attribute() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let inline_attr = TestAttr::new(b"user.inline", b"foo");
        let large_attr = TestAttr::new(b"user.large", vec![3u8; 300]);
        for attr in [&inline_attr, &large_attr] {
            object
                .set_extended_attribute(attr.name(), attr.value(), SetExtendedAttributeMode::Set)
                .await
                .unwrap();
        }

        assert_eq!(object.lookup_extended_attribute(b"user.missing".to_vec()).await.unwrap(), None);
        assert_eq!(
            object.lookup_extended_attribute(inline_attr.name()).await.unwrap(),
            Some(ExtendedAttributeValue::Inline(inline_attr.value()))
        );
        let Some(ExtendedAttributeValue::AttributeId(id)) =
            object.lookup_extended_attribute(large_attr.name()).await.unwrap()
        else {
            panic!("expected the large value to be stored in an attribute");
        };
        assert_eq!(
            object.read_attr(id).await.unwrap().expect("read_attr returned none").into_vec(),
            large_attr.value()
        );

        object.remove_extended_attribute(inline_attr.name()).await.unwrap();
        assert_eq!(object.lookup_extended_attribute(inline_attr.name()).await.unwrap(), None);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn multiple_extended_attributes() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let attrs = [
            TestAttr::new(b"security.selinux", b"foo"),
            TestAttr::new(b"large.attribute", vec![3u8; 300]),
            TestAttr::new(b"an.attribute", b"asdf"),
            TestAttr::new(b"user.big", vec![5u8; 288]),
            TestAttr::new(b"user.tiny", b"smol"),
            TestAttr::new(b"this string doesn't matter", b"the quick brown fox etc"),
            TestAttr::new(b"also big", vec![7u8; 500]),
            TestAttr::new(b"all.ones", vec![1u8; 11111]),
        ];

        for i in 0..attrs.len() {
            object
                .set_extended_attribute(
                    attrs[i].name(),
                    attrs[i].value(),
                    SetExtendedAttributeMode::Set,
                )
                .await
                .unwrap();
            assert_eq!(
                object.get_extended_attribute(attrs[i].name()).await.unwrap(),
                attrs[i].value()
            );
        }

        for i in 0..attrs.len() {
            // Make sure expected attributes are still available.
            let mut found_attrs = object.list_extended_attributes().await.unwrap();
            let mut expected_attrs: Vec<Vec<u8>> = attrs.iter().skip(i).map(|a| a.name()).collect();
            found_attrs.sort();
            expected_attrs.sort();
            assert_eq!(found_attrs, expected_attrs);
            for j in i..attrs.len() {
                assert_eq!(
                    object.get_extended_attribute(attrs[j].name()).await.unwrap(),
                    attrs[j].value()
                );
            }

            object.remove_extended_attribute(attrs[i].name()).await.expect("failed to remove");
            is_error(
                object.get_extended_attribute(attrs[i].name()).await.unwrap_err(),
                FxfsError::NotFound,
            );
        }

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn multiple_extended_attributes_delete() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let store = object.owner().clone();

        let attrs = [
            TestAttr::new(b"security.selinux", b"foo"),
            TestAttr::new(b"large.attribute", vec![3u8; 300]),
            TestAttr::new(b"an.attribute", b"asdf"),
            TestAttr::new(b"user.big", vec![5u8; 288]),
            TestAttr::new(b"user.tiny", b"smol"),
            TestAttr::new(b"this string doesn't matter", b"the quick brown fox etc"),
            TestAttr::new(b"also big", vec![7u8; 500]),
            TestAttr::new(b"all.ones", vec![1u8; 11111]),
        ];

        for i in 0..attrs.len() {
            object
                .set_extended_attribute(
                    attrs[i].name(),
                    attrs[i].value(),
                    SetExtendedAttributeMode::Set,
                )
                .await
                .unwrap();
            assert_eq!(
                object.get_extended_attribute(attrs[i].name()).await.unwrap(),
                attrs[i].value()
            );
        }

        // Unlink the file
        let root_directory =
            Directory::open(object.owner(), object.store().root_directory_object_id())
                .await
                .expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store.store_object_id(), store.root_directory_object_id()),
                    LockKey::object(store.store_object_id(), object.object_id()),
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        crate::object_store::directory::replace_child(
            &mut transaction,
            None,
            (&root_directory, TEST_OBJECT_NAME),
        )
        .await
        .expect("replace_child failed");
        transaction.commit().await.unwrap();
        store.tombstone_object(object.object_id(), Options::default(), None).await.unwrap();

        crate::fsck::fsck(fs.clone()).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn extended_attribute_changing_sizes() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let test_name = b"security.selinux";
        let test_small_attr = TestAttr::new(test_name, b"smol");
        let test_large_attr = TestAttr::new(test_name, vec![3u8; 300]);

        object
            .set_extended_attribute(
                test_small_attr.name(),
                test_small_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_small_attr.name()).await.unwrap(),
            test_small_attr.value()
        );

        // With a small attribute, we don't expect it to write to an fxfs attribute.
        assert!(
            object
                .read_attr(AttributeId::XATTR_RANGE_START)
                .await
                .expect("read_attr failed")
                .is_none()
        );

        crate::fsck::fsck(fs.clone()).await.unwrap();

        object
            .set_extended_attribute(
                test_large_attr.name(),
                test_large_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_large_attr.name()).await.unwrap(),
            test_large_attr.value()
        );

        // Once the value is above the threshold, we expect it to get upgraded to an fxfs
        // attribute.
        assert_eq!(
            object
                .read_attr(AttributeId::XATTR_RANGE_START)
                .await
                .expect("read_attr failed")
                .expect("read_attr returned none")
                .into_vec(),
            test_large_attr.value()
        );

        crate::fsck::fsck(fs.clone()).await.unwrap();

        object
            .set_extended_attribute(
                test_small_attr.name(),
                test_small_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_small_attr.name()).await.unwrap(),
            test_small_attr.value()
        );

        // Even though we are back under the threshold, we still expect it to be stored in an fxfs
        // attribute, because we don't downgrade to inline once we've allocated one.
        assert_eq!(
            object
                .read_attr(AttributeId::XATTR_RANGE_START)
                .await
                .expect("read_attr failed")
                .expect("read_attr returned none")
                .into_vec(),
            test_small_attr.value()
        );

        crate::fsck::fsck(fs.clone()).await.unwrap();

        object.remove_extended_attribute(test_small_attr.name()).await.expect("failed to remove");

        crate::fsck::fsck(fs.clone()).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn extended_attribute_max_size() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let test_attr = TestAttr::new(
            vec![3u8; super::MAX_XATTR_NAME_SIZE],
            vec![1u8; super::MAX_XATTR_VALUE_SIZE],
        );

        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();
        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );
        assert_eq!(object.list_extended_attributes().await.unwrap(), vec![test_attr.name()]);
        object.remove_extended_attribute(test_attr.name()).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn extended_attribute_remove_then_create() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let test_attr = TestAttr::new(
            vec![3u8; super::MAX_XATTR_NAME_SIZE],
            vec![1u8; super::MAX_XATTR_VALUE_SIZE],
        );

        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Create,
            )
            .await
            .unwrap();
        fs.journal().force_compact().await.unwrap();
        object.remove_extended_attribute(test_attr.name()).await.unwrap();
        object
            .set_extended_attribute(
                test_attr.name(),
                test_attr.value(),
                SetExtendedAttributeMode::Create,
            )
            .await
            .unwrap();

        assert_eq!(
            object.get_extended_attribute(test_attr.name()).await.unwrap(),
            test_attr.value()
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn large_extended_attribute_max_number() {
        let (fs, object) = test_filesystem_and_empty_object().await;

        let max_xattrs = AttributeId::XATTR_RANGE_END.raw() - AttributeId::XATTR_RANGE_START.raw();
        for i in 0..max_xattrs {
            let test_attr = TestAttr::new(format!("{}", i).as_bytes(), vec![0x3; 300]);
            object
                .set_extended_attribute(
                    test_attr.name(),
                    test_attr.value(),
                    SetExtendedAttributeMode::Set,
                )
                .await
                .unwrap_or_else(|_| panic!("failed to set xattr number {}", i));
        }

        // That should have taken up all the attributes we've allocated to extended attributes, so
        // this one should return ERR_NO_SPACE.
        match object
            .set_extended_attribute(
                b"one.too.many".to_vec(),
                vec![0x3; 300],
                SetExtendedAttributeMode::Set,
            )
            .await
        {
            Ok(()) => panic!("set should not succeed"),
            Err(e) => is_error(e, FxfsError::NoSpace),
        }

        // But inline attributes don't need an attribute number, so it should work fine.
        object
            .set_extended_attribute(
                b"this.is.okay".to_vec(),
                b"small value".to_vec(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();

        // And updating existing ones should be okay.
        object
            .set_extended_attribute(b"11".to_vec(), vec![0x4; 300], SetExtendedAttributeMode::Set)
            .await
            .unwrap();
        object
            .set_extended_attribute(
                b"12".to_vec(),
                vec![0x1; 300],
                SetExtendedAttributeMode::Replace,
            )
            .await
            .unwrap();

        // And we should be able to remove an attribute and set another one.
        object.remove_extended_attribute(b"5".to_vec()).await.unwrap();
        object
            .set_extended_attribute(
                b"new attr".to_vec(),
                vec![0x3; 300],
                SetExtendedAttributeMode::Set,
            )
            .await
            .unwrap();

        fs.close().await.expect("close failed");
    }

    async fn create_graveyarded_xattr(
        object: &DataObjectHandle<ObjectStore>,
        value: &[u8],
        filter: impl Fn(AttributeId) -> bool,
    ) -> Result<AttributeId, anyhow::Error> {
        let mut transaction = object.new_transaction().await.unwrap();
        let id =
            object.create_graveyarded_extended_attribute(&mut transaction, value, filter).await?;
        transaction.commit().await.unwrap();
        Ok(id)
    }

    #[fuchsia::test]
    async fn create_graveyarded_extended_attribute_and_tombstone() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let store = object.owner().clone();
        let object_id = object.object_id();

        // Values larger than MAX_XATTR_VALUE_SIZE are rejected.
        let err =
            create_graveyarded_xattr(&object, &vec![0xaa; super::MAX_XATTR_VALUE_SIZE + 1], |_| {
                true
            })
            .await
            .unwrap_err();
        is_error(err, FxfsError::TooBig);

        // Filtering out all xattr IDs returns NoSpace.
        let err = create_graveyarded_xattr(&object, &[1; 300], |_| false).await.unwrap_err();
        is_error(err, FxfsError::NoSpace);

        // Filtering out XATTR_RANGE_START skips directly to XATTR_RANGE_START + 1.
        let payload_a = vec![0x42; 5000];
        let attr_a = create_graveyarded_xattr(&object, &payload_a, |id| {
            id != AttributeId::XATTR_RANGE_START
        })
        .await
        .unwrap();
        assert_eq!(attr_a, AttributeId::XATTR_RANGE_START.next());
        assert_eq!(object.read_attr(attr_a).await.unwrap().as_deref(), Some(payload_a.as_slice()));

        // A second allocation without filtering claims the gap at XATTR_RANGE_START (even with
        // empty value).
        let attr_b = create_graveyarded_xattr(&object, &[], |_| true).await.unwrap();
        assert_eq!(attr_b, AttributeId::XATTR_RANGE_START);
        assert_eq!(object.read_attr(attr_b).await.unwrap().as_deref(), Some(&[][..]));

        // A third allocation skips both live attributes (start, start + 1) and filtered-out
        // start + 2 -> start + 3.
        let payload_c = vec![0x77; 1024];
        let attr_c = create_graveyarded_xattr(&object, &payload_c, |id| {
            id != AttributeId(AttributeId::XATTR_RANGE_START.raw() + 2)
        })
        .await
        .unwrap();
        assert_eq!(attr_c, AttributeId(AttributeId::XATTR_RANGE_START.raw() + 3));
        assert_eq!(object.read_attr(attr_c).await.unwrap().as_deref(), Some(payload_c.as_slice()));

        // Staged graveyarded xattr attributes must pass fsck with zero warnings.
        let strict_fsck = crate::fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
        crate::fsck::fsck_with_options(fs.clone(), &strict_fsck).await.unwrap();

        // Tombstoning cleans up the attribute and its graveyard entry, allowing ID reuse.
        for attr_id in [attr_a, attr_b, attr_c] {
            store.tombstone_attribute(object_id, attr_id, Options::default()).await.unwrap();
            assert_eq!(object.read_attr(attr_id).await.unwrap(), None);
        }
        crate::fsck::fsck_with_options(fs.clone(), &strict_fsck).await.unwrap();

        // After tombstoning XATTR_RANGE_START, filtering it out skips the deleted entry and picks
        // XATTR_RANGE_START.next().
        let attr_reused = create_graveyarded_xattr(&object, &payload_a, |id| {
            id != AttributeId::XATTR_RANGE_START
        })
        .await
        .unwrap();
        assert_eq!(attr_reused, AttributeId::XATTR_RANGE_START.next());
        store.tombstone_attribute(object_id, attr_reused, Options::default()).await.unwrap();
        crate::fsck::fsck_with_options(fs.clone(), &strict_fsck).await.unwrap();

        // Verify a fresh `StoreObjectHandle` can stage and read graveyarded xattrs after
        // dropping the original `DataObjectHandle`.
        drop(object);
        let fresh_handle = StoreObjectHandle::new(
            store.clone(),
            object_id,
            HandleOptions::default(),
            /* trace: */ false,
        );
        let fresh_id = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), object_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let id = fresh_handle
                .create_graveyarded_extended_attribute(&mut transaction, &payload_c, |_| true)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
            id
        };
        assert_eq!(fresh_id, AttributeId::XATTR_RANGE_START);
        assert_eq!(
            fresh_handle.read_attr(fresh_id).await.unwrap().as_deref(),
            Some(payload_c.as_slice())
        );
        store.tombstone_attribute(object_id, fresh_id, Options::default()).await.unwrap();
        crate::fsck::fsck_with_options(fs.clone(), &strict_fsck).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn find_unused_xattr_skips_graveyard_and_reuses_deleted_slots() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let store = object.store();
        let object_id = object.object_id();
        let id0 = AttributeId::XATTR_RANGE_START;
        let id1 = id0.next();
        let id2 = id1.next();

        // 1. Insert a standalone GraveyardAttributeEntry on `id0` without an Attribute record
        // (simulating a staged/purging slot before cleanup completes).
        {
            let mut transaction = object.new_transaction().await.unwrap();
            store.add_attribute_to_graveyard(&mut transaction, object_id, id0);
            transaction.commit().await.unwrap();
        }

        // 2. Staging and set_extended_attribute must skip `id0` and allocate `id1` and `id2`.
        let staged_id = create_graveyarded_xattr(&object, &[0x11; 4096], |_| true).await.unwrap();
        assert_eq!(staged_id, id1);

        object
            .set_extended_attribute(
                b"user.first".to_vec(),
                vec![0x22; 8192],
                SetExtendedAttributeMode::Create,
            )
            .await
            .unwrap();
        assert_eq!(
            object.lookup_extended_attribute(b"user.first".to_vec()).await.unwrap(),
            Some(ExtendedAttributeValue::AttributeId(id2))
        );

        // 3. Remove the standalone graveyard entry for `id0`, tombstone `id1`, and remove
        // "user.first" (leaving deleted 8192-byte extent markers on `id2`).
        {
            let mut transaction = object.new_transaction().await.unwrap();
            store.remove_attribute_from_graveyard(&mut transaction, object_id, id0);
            transaction.commit().await.unwrap();
        }
        store.tombstone_attribute(object_id, staged_id, Options::default()).await.unwrap();
        object.remove_extended_attribute(b"user.first".to_vec()).await.unwrap();

        // 4. Subsequent creates must cleanly reuse `id0`, `id1`, and `id2` with intact readback.
        for (name, expected_id, byte) in [
            (&b"user.r0"[..], id0, 0x33u8),
            (&b"user.r1"[..], id1, 0x44u8),
            (&b"user.r2"[..], id2, 0x55u8),
        ] {
            let val = vec![byte; 4096];
            object
                .set_extended_attribute(
                    name.to_vec(),
                    val.clone(),
                    SetExtendedAttributeMode::Create,
                )
                .await
                .unwrap();
            assert_eq!(
                object.lookup_extended_attribute(name.to_vec()).await.unwrap(),
                Some(ExtendedAttributeValue::AttributeId(expected_id))
            );
            assert_eq!(object.get_extended_attribute(name.to_vec()).await.unwrap(), val);
        }

        let strict_fsck = crate::fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
        crate::fsck::fsck_with_options(fs.clone(), &strict_fsck).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn read_raw_attr_skips_decryption_on_encrypted_store() {
        let fs = test_filesystem().await;
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(Arc::new(new_insecure_crypt())),
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_dir
            .add_child_file(&mut transaction, TEST_OBJECT_NAME, &object)
            .await
            .expect("add_child_file failed");
        transaction.commit().await.expect("commit failed");

        let encrypted_attr = AttributeId(100);
        let raw_attr = AttributeId(101);
        let plaintext = b"volume-key-encrypted-attribute-payload";
        let pre_encrypted = b"pre-encrypted-fscrypt-symlink-ciphertext";

        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), object.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            object
                .write_new_attr_in_txn(
                    &mut transaction,
                    encrypted_attr,
                    plaintext,
                    VOLUME_DATA_KEY_ID,
                    /* encrypt: */ true,
                )
                .await
                .expect("write_new_attr_in_txn encrypted failed");
            object
                .write_new_attr_in_txn(
                    &mut transaction,
                    raw_attr,
                    pre_encrypted,
                    FSCRYPT_KEY_ID,
                    /* encrypt: */ false,
                )
                .await
                .expect("write_new_attr_in_txn raw failed");
            transaction.commit().await.expect("commit failed");
        }

        // `read_attr` decrypts `VOLUME_DATA_KEY_ID` attributes, whereas `read_raw_attr` returns
        // the raw on-disk ciphertext.
        assert_eq!(
            object.read_attr(encrypted_attr).await.unwrap().as_deref(),
            Some(plaintext.as_slice())
        );
        let raw_of_encrypted = object.read_raw_attr(encrypted_attr).await.unwrap().unwrap();
        assert_eq!(raw_of_encrypted.len(), plaintext.len());
        assert_ne!(raw_of_encrypted.as_ref(), plaintext);

        // `read_raw_attr` returns exact pre-encrypted bytes written with `encrypt: false`.
        assert_eq!(
            object.read_raw_attr(raw_attr).await.unwrap().as_deref(),
            Some(pre_encrypted.as_slice())
        );

        // Missing attribute returns None.
        assert_eq!(object.read_raw_attr(AttributeId(102)).await.unwrap(), None);

        // Fresh `StoreObjectHandle`s work identically after dropping the original handle on an
        // encrypted store, leaving unwrapped keys in `KeyManager`'s timed cache on drop.
        let object_id = object.object_id();
        drop(object);
        store.clear_caches();
        assert!(store.key_manager().get(object_id).await.unwrap().is_none());
        let fresh_handle = StoreObjectHandle::new(
            store.clone(),
            object_id,
            HandleOptions::default(),
            /* trace: */ false,
        );
        assert_eq!(
            fresh_handle.read_raw_attr(encrypted_attr).await.unwrap().as_deref(),
            Some(raw_of_encrypted.as_ref())
        );
        assert!(store.key_manager().get(object_id).await.unwrap().is_none());
        assert_eq!(
            fresh_handle.read_raw_attr(raw_attr).await.unwrap().as_deref(),
            Some(pre_encrypted.as_slice())
        );
        assert_eq!(fresh_handle.read_raw_attr(AttributeId(102)).await.unwrap(), None);
        assert_eq!(
            fresh_handle.read_attr(encrypted_attr).await.unwrap().as_deref(),
            Some(plaintext.as_slice())
        );
        assert!(store.key_manager().get(object_id).await.unwrap().is_some());

        let staged_attr = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), object_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let id = fresh_handle
                .create_graveyarded_extended_attribute(&mut transaction, plaintext, |_| true)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
            id
        };
        assert_eq!(
            fresh_handle.read_attr(staged_attr).await.unwrap().as_deref(),
            Some(plaintext.as_slice())
        );
        drop(fresh_handle);
        assert!(store.key_manager().get(object_id).await.unwrap().is_some());
        store.tombstone_attribute(object_id, staged_attr, Options::default()).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn write_attr_trims_beyond_new_end() {
        // When writing, multi_write will deallocate old extents that overlap with the new data,
        // but it doesn't trim anything beyond that, since it doesn't know what the total size will
        // be. write_attr does know, because it writes the whole attribute at once, so we need to
        // make sure it cleans up properly.
        let (fs, object) = test_filesystem_and_empty_object().await;

        let block_size = fs.block_size();
        let buf_size = block_size * 2;
        let attribute_id = AttributeId::TEST_ID;

        let mut transaction = (*object).new_transaction(attribute_id).await.unwrap();
        let mut buffer = object.allocate_buffer(buf_size as usize).await;
        buffer.fill(3);
        // Writing two separate ranges, even if they are contiguous, forces them to be separate
        // extent records.
        object
            .multi_write(
                &mut transaction,
                attribute_id,
                &[0..block_size.get(), block_size.get()..block_size * 2],
                buffer.as_mut(),
            )
            .await
            .unwrap();
        transaction.add(
            object.store().store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(object.object_id(), attribute_id, AttributeKey::Attribute),
                ObjectValue::attribute(block_size * 2, false),
            ),
        );
        transaction.commit().await.unwrap();

        crate::fsck::fsck(fs.clone()).await.unwrap();

        let mut transaction = (*object).new_transaction(attribute_id).await.unwrap();
        let needs_trim = (*object)
            .write_attr(&mut transaction, attribute_id, &vec![3u8; block_size.get() as usize])
            .await
            .unwrap();
        assert!(!needs_trim.0);
        transaction.commit().await.unwrap();

        crate::fsck::fsck(fs.clone()).await.unwrap();

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn write_new_attr_multiple_txns() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let merkle_tree = vec![1; 3 * WRITE_ATTR_BATCH_SIZE];
        let transaction = (*object).new_transaction(AttributeId::TEST_ID).await.unwrap();
        let transaction = object
            .write_new_attr(transaction, AttributeId::TEST_ID, &merkle_tree)
            .await
            .expect("failed to write merkle attribute");
        transaction.commit().await.unwrap();
        assert_eq!(
            object.read_attr(AttributeId::TEST_ID).await.expect("read_attr failed"),
            Some(merkle_tree.into())
        );

        fs.close().await.expect("close failed");
    }

    // Running on target only, to use fake time features in the executor.
    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_watchdog() {
        use super::Watchdog;
        use fuchsia_async::{MonotonicDuration, MonotonicInstant, TestExecutor};
        use std::sync::mpsc::channel;

        TestExecutor::advance_to(make_time(0)).await;
        let (sender, receiver) = channel();

        fn make_time(time_secs: i64) -> MonotonicInstant {
            MonotonicInstant::from_nanos(0) + MonotonicDuration::from_seconds(time_secs)
        }

        {
            let _watchdog = Watchdog::new(std::time::Duration::from_secs(10), move |count| {
                sender.send(count).expect("Sending value");
            });

            // Too early.
            TestExecutor::advance_to(make_time(5)).await;
            receiver.try_recv().expect_err("Should not have message");

            // First message.
            TestExecutor::advance_to(make_time(10)).await;
            assert_eq!(1, receiver.recv().expect("Receiving"));

            // Too early for the next.
            TestExecutor::advance_to(make_time(15)).await;
            receiver.try_recv().expect_err("Should not have message");

            // Missed one. They'll be spooled up.
            TestExecutor::advance_to(make_time(30)).await;
            assert_eq!(2, receiver.recv().expect("Receiving"));
            assert_eq!(3, receiver.recv().expect("Receiving"));
        }

        // Watchdog is dropped, nothing should trigger.
        TestExecutor::advance_to(make_time(100)).await;
        receiver.recv().expect_err("Watchdog should be gone");
    }

    #[fuchsia::test]
    fn test_checksum_range_chunk() {
        let block_size = BlockSize::SIZE_4KIB;

        // No bitmap means one chunk that covers the whole range
        assert_eq!(
            ChecksumRangeChunk::group_first_write_ranges(
                &mut OverwriteBitmaps::None,
                block_size,
                block_size * 2..block_size * 5,
            ),
            vec![ChecksumRangeChunk {
                checksum_range: 0..3,
                device_range: block_size * 2..block_size * 5,
                is_first_write: false,
            }],
        );

        let bitmap = |bits: &str| -> Bitmap {
            bits.bytes()
                .map(|b| match b {
                    b'1' => true,
                    b'0' => false,
                    _ => panic!("invalid bit character"),
                })
                .collect()
        };

        let mut bitmaps = OverwriteBitmaps::new(bitmap("11110000"));
        assert_eq!(
            ChecksumRangeChunk::group_first_write_ranges(
                &mut bitmaps,
                block_size,
                block_size * 2..block_size * 5,
            ),
            vec![ChecksumRangeChunk {
                checksum_range: 0..3,
                device_range: block_size * 2..block_size * 5,
                is_first_write: false,
            }],
        );
        assert_eq!(bitmaps.take_bitmaps(), Some((bitmap("11110000"), bitmap("11100000"))));

        let mut bitmaps = OverwriteBitmaps::new(bitmap("11110000"));
        bitmaps.set_offset(2);
        assert_eq!(
            ChecksumRangeChunk::group_first_write_ranges(
                &mut bitmaps,
                block_size,
                block_size * 2..block_size * 5,
            ),
            vec![
                ChecksumRangeChunk {
                    checksum_range: 0..2,
                    device_range: block_size * 2..block_size * 4,
                    is_first_write: false,
                },
                ChecksumRangeChunk {
                    checksum_range: 2..3,
                    device_range: block_size * 4..block_size * 5,
                    is_first_write: true,
                },
            ],
        );
        assert_eq!(bitmaps.take_bitmaps(), Some((bitmap("11110000"), bitmap("00111000"))));

        let mut bitmaps = OverwriteBitmaps::new(bitmap("11110000"));
        bitmaps.set_offset(4);
        assert_eq!(
            ChecksumRangeChunk::group_first_write_ranges(
                &mut bitmaps,
                block_size,
                block_size * 2..block_size * 5,
            ),
            vec![ChecksumRangeChunk {
                checksum_range: 0..3,
                device_range: block_size * 2..block_size * 5,
                is_first_write: true,
            }],
        );
        assert_eq!(bitmaps.take_bitmaps(), Some((bitmap("11110000"), bitmap("00001110"))));

        let mut bitmaps = OverwriteBitmaps::new(bitmap("01010101"));
        assert_eq!(
            ChecksumRangeChunk::group_first_write_ranges(
                &mut bitmaps,
                block_size,
                block_size * 2..block_size * 10,
            ),
            vec![
                ChecksumRangeChunk {
                    checksum_range: 0..1,
                    device_range: block_size * 2..block_size * 3,
                    is_first_write: true,
                },
                ChecksumRangeChunk {
                    checksum_range: 1..2,
                    device_range: block_size * 3..block_size * 4,
                    is_first_write: false,
                },
                ChecksumRangeChunk {
                    checksum_range: 2..3,
                    device_range: block_size * 4..block_size * 5,
                    is_first_write: true,
                },
                ChecksumRangeChunk {
                    checksum_range: 3..4,
                    device_range: block_size * 5..block_size * 6,
                    is_first_write: false,
                },
                ChecksumRangeChunk {
                    checksum_range: 4..5,
                    device_range: block_size * 6..block_size * 7,
                    is_first_write: true,
                },
                ChecksumRangeChunk {
                    checksum_range: 5..6,
                    device_range: block_size * 7..block_size * 8,
                    is_first_write: false,
                },
                ChecksumRangeChunk {
                    checksum_range: 6..7,
                    device_range: block_size * 8..block_size * 9,
                    is_first_write: true,
                },
                ChecksumRangeChunk {
                    checksum_range: 7..8,
                    device_range: block_size * 9..block_size * 10,
                    is_first_write: false,
                },
            ],
        );
        assert_eq!(bitmaps.take_bitmaps(), Some((bitmap("01010101"), bitmap("11111111"))));
    }

    #[fuchsia::test]
    async fn test_read_large_buffer_excessive_partitions() {
        let (_fs, object) = test_filesystem_and_empty_object().await;

        // Write 5 MiB of data so that reading it spans > MAX_HASH_PARTITIONS (5 > 4 partitions).
        let size = 5 * 1024 * 1024;
        let mut buf = object.allocate_buffer(size).await;
        buf.as_mut_ptr_slice().fill(0xab);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        // Flush to create persistent layers with bloom filters.
        object.owner().flush().await.expect("flush failed");

        // Read the entire 5 MiB buffer back.
        let mut read_buf = object.allocate_buffer(size).await;
        assert_eq!(object.read_aligned(0, read_buf.as_mut()).await.expect("read failed"), size);
        assert_eq!(&read_buf.as_ptr_slice().to_vec()[..], &buf.as_ptr_slice().to_vec()[..]);
    }

    #[fuchsia::test]
    #[should_panic(expected = "Write is too large for a single transaction")]
    #[cfg(debug_assertions)]
    async fn test_multi_write_single_transaction_too_large_panics() {
        use super::JOURNAL_CHECKSUM_BYTES_PER_BLOCK;
        use crate::object_store::transaction::TRANSACTION_MAX_JOURNAL_USAGE;

        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let store = fs.root_store();
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_txn");
        let object =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        transaction.commit().await.expect("commit");

        // Writing enough blocks that their journal checksums alone equal
        // `TRANSACTION_MAX_JOURNAL_USAGE` will exceed `TRANSACTION_MAX_JOURNAL_USAGE` once the
        // extent record overhead (`MAX_JOURNAL_BYTES_PER_RANGE`) is added.
        let num_blocks = TRANSACTION_MAX_JOURNAL_USAGE as usize / JOURNAL_CHECKSUM_BYTES_PER_BLOCK;
        let write_len = num_blocks * fs.block_size().get() as usize;
        let mut buf = object.allocate_buffer(write_len).await;
        buf.fill(0x11);
        let mut transaction = object.new_transaction().await.expect("new_txn");
        object
            .multi_write(&mut transaction, AttributeId::DATA, &[0..write_len as u64], buf.as_mut())
            .await
            .expect("multi_write");
    }

    #[fuchsia::test]
    async fn test_multi_write_with_preallocation_is_contiguous_and_falls_back() {
        use crate::lsm_tree::types::LayerIterator as _;

        let (fs, object) = test_filesystem_and_empty_object().await;
        let store_id = object.store().store_object_id();
        let bs = fs.block_size().get();

        // Preallocate 5 blocks, then hold the immediately following block with a second
        // preallocation so regular fallback allocation cannot land contiguously after `hold`.
        // Perform three 2-block writes (total 6 blocks): the first 5 blocks must consume `hold`
        // contiguously (coalescing into `0..5*bs`), while the 6th block falls back to regular
        // allocation after the blocker (leaving a second discontiguous extent).
        let mut hold = fs.allocator().preallocate(store_id, 5 * bs).await.expect("hold failed");
        assert_eq!(hold.remaining(), 5 * bs);
        let blocker = fs.allocator().preallocate(store_id, bs).await.expect("blocker failed");
        assert_eq!(blocker.remaining(), bs);

        for i in 0..3u64 {
            let mut buf = object.allocate_buffer((2 * bs) as usize).await;
            buf.fill((i as u8) + 1);
            let mut txn = object.new_transaction().await.expect("new_txn");
            let range = (2 * i * bs)..(2 * (i + 1) * bs);
            object
                .multi_write_with_preallocation(
                    &mut txn,
                    AttributeId::DATA,
                    Some(&mut hold),
                    std::slice::from_ref(&range),
                    buf.as_mut(),
                )
                .await
                .expect("multi_write_with_preallocation");
            object.txn_update_size(&mut txn, range.end).await.expect("update_size");
            txn.commit().await.expect("commit");
        }
        assert!(hold.is_empty());
        std::mem::drop(hold);
        std::mem::drop(blocker);

        let layer_set = object.store().tree().layer_set();
        let mut merger = layer_set.merger();
        let mut iter = merger
            .query(crate::lsm_tree::Query::FullRange(&ObjectKey::attribute(
                object.object_id(),
                AttributeId::DATA,
                AttributeKey::Extent(crate::object_store::Extent::search_key_from_offset(0)),
            )))
            .await
            .expect("query");
        let mut extents = Vec::new();
        while let Some(item) = iter.get() {
            if item.key.object_id != object.object_id() {
                break;
            }
            if let (
                ObjectKeyData::Attribute(AttributeId::DATA, AttributeKey::Extent(ext)),
                ObjectValue::Extent(ExtentValue::Some { device_offset, .. }),
            ) = (&item.key.data, item.value)
            {
                extents.push((ext.0.clone(), *device_offset));
            }
            iter.advance().await.expect("advance");
        }
        // All 5 preallocated blocks (`0..5*bs`) coalesce into one contiguous extent; the blocker
        // occupies the next block (`extents[0].1 + 5*bs`), forcing the fallback 6th block
        // (`5*bs..6*bs`) onto a separate discontiguous extent right after it.
        assert_eq!(extents.len(), 2, "unexpected extents: {extents:?}");
        assert_eq!(extents[0].0, 0..5 * bs);
        assert_eq!(extents[1], (5 * bs..6 * bs, extents[0].1 + 6 * bs));

        let mut read_buf = object.allocate_buffer((6 * bs) as usize).await;
        assert_eq!(object.read_aligned(0, read_buf.as_mut()).await.unwrap(), (6 * bs) as usize);
        let read_vec = read_buf.as_ptr_slice().to_vec();
        for i in 0..3usize {
            let slice = &read_vec[i * (2 * bs as usize)..(i + 1) * (2 * bs as usize)];
            assert!(slice.iter().all(|&b| b == (i as u8) + 1));
        }

        crate::fsck::fsck(fs.clone()).await.expect("fsck");
        fs.close().await.expect("close");
    }

    #[fuchsia::test]
    async fn test_contiguous_cow_appends_coalesce_reads() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let bs = fs.block_size().get();
        const NUM_BLOCKS: u64 = 16;

        // Append 16 separate 1-block `Cow` transactions. On an empty filesystem they allocate
        // contiguously and should coalesce into a single extent, yielding 1.00x Read IOP amp.
        for blk in 0..NUM_BLOCKS {
            let mut buf = object.allocate_buffer(bs as usize).await;
            buf.fill((blk as u8) + 1);
            object.write_or_append(Some(blk * bs), buf.as_ref()).await.expect("append");
        }

        let store = object.store();
        let before = (
            store.logical_read_ops.load(std::sync::atomic::Ordering::Relaxed),
            store.device_read_ops.load(std::sync::atomic::Ordering::Relaxed),
        );
        let total_len = (NUM_BLOCKS * bs) as usize;
        let mut read_buf = object.allocate_buffer(total_len).await;
        assert_eq!(object.read_aligned(0, read_buf.as_mut()).await.expect("read"), total_len);
        let logical_reads =
            store.logical_read_ops.load(std::sync::atomic::Ordering::Relaxed) - before.0;
        let device_reads =
            store.device_read_ops.load(std::sync::atomic::Ordering::Relaxed) - before.1;
        assert_eq!(
            device_reads, logical_reads,
            "contiguous small Cow appends should coalesce to 1.00x Read IOP amp (got {device_reads}/{logical_reads})"
        );
        let bytes = read_buf.as_ptr_slice().to_vec();
        for blk in 0..NUM_BLOCKS as usize {
            let slice = &bytes[blk * bs as usize..(blk + 1) * bs as usize];
            assert!(slice.iter().all(|&b| b == (blk as u8) + 1));
        }

        crate::fsck::fsck(fs.clone()).await.expect("fsck");
        fs.close().await.expect("close");
    }

    #[fuchsia::test]
    async fn test_mergeable_read_extents_counter() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let store = object.store();
        let store_id = store.store_object_id();
        let bs = fs.block_size().get();
        // Straddle the 1 MiB `FuzzyHash` bucket boundary so `ObjectKey::coalesce` keeps the two
        // physically contiguous extents separate, exercising the read-side mergeability counter.
        let bucket = 1024 * 1024u64;
        let mut hold = fs.allocator().preallocate(store_id, 2 * bs).await.expect("hold failed");
        assert_eq!(hold.remaining(), 2 * bs);
        for (idx, start) in [bucket - bs, bucket].into_iter().enumerate() {
            let mut buf = object.allocate_buffer(bs as usize).await;
            buf.fill((idx as u8) + 1);
            let mut txn = object.new_transaction().await.expect("new_txn");
            let range = start..(start + bs);
            object
                .multi_write_with_preallocation(
                    &mut txn,
                    AttributeId::DATA,
                    Some(&mut hold),
                    std::slice::from_ref(&range),
                    buf.as_mut(),
                )
                .await
                .expect("write");
            object.txn_update_size(&mut txn, range.end).await.expect("update_size");
            txn.commit().await.expect("commit");
        }
        assert!(hold.is_empty());
        drop(hold);

        // Also write two physically discontiguous adjacent blocks at `2*bucket` (separated by a
        // blocker) and two physically contiguous blocks separated by a logical hole at `3*bucket`.
        let mut h1 = fs.allocator().preallocate(store_id, bs).await.expect("h1");
        let blocker = fs.allocator().preallocate(store_id, bs).await.expect("blocker");
        let mut h2 = fs.allocator().preallocate(store_id, bs).await.expect("h2");
        let mut h_hole = fs.allocator().preallocate(store_id, 2 * bs).await.expect("h_hole");
        assert_eq!(h1.remaining(), bs);
        assert_eq!(blocker.remaining(), bs);
        assert_eq!(h2.remaining(), bs);
        assert_eq!(h_hole.remaining(), 2 * bs);
        for (starts, prealloc) in [
            (&[2 * bucket][..], &mut h1),
            (&[2 * bucket + bs][..], &mut h2),
            (&[3 * bucket, 3 * bucket + 2 * bs][..], &mut h_hole),
        ] {
            for &start in starts {
                let mut buf = object.allocate_buffer(bs as usize).await;
                buf.fill(0xaa);
                let mut txn = object.new_transaction().await.expect("new_txn");
                let range = start..(start + bs);
                object
                    .multi_write_with_preallocation(
                        &mut txn,
                        AttributeId::DATA,
                        Some(prealloc),
                        std::slice::from_ref(&range),
                        buf.as_mut(),
                    )
                    .await
                    .expect("write");
                object.txn_update_size(&mut txn, range.end).await.expect("update_size");
                txn.commit().await.expect("commit");
            }
        }
        assert!(h_hole.is_empty());
        drop((h1, blocker, h2, h_hole));

        // 1. Physically and logically contiguous across 1 MiB bucket boundary -> 1 mergeable.
        let before = (
            store.device_read_ops.load(Ordering::Relaxed),
            store.mergeable_read_extents.load(Ordering::Relaxed),
        );
        let mut buf = object.allocate_buffer((2 * bs) as usize).await;
        object.read_aligned(bucket - bs, buf.as_mut()).await.expect("read contiguous");
        assert_eq!(store.device_read_ops.load(Ordering::Relaxed) - before.0, 2);
        assert_eq!(store.mergeable_read_extents.load(Ordering::Relaxed) - before.1, 1);

        // 2. Logically adjacent but physically discontiguous -> 0 mergeable.
        let before = (
            store.device_read_ops.load(Ordering::Relaxed),
            store.mergeable_read_extents.load(Ordering::Relaxed),
        );
        object.read_aligned(2 * bucket, buf.as_mut()).await.expect("read discontiguous");
        assert_eq!(store.device_read_ops.load(Ordering::Relaxed) - before.0, 2);
        assert_eq!(store.mergeable_read_extents.load(Ordering::Relaxed) - before.1, 0);

        // 3. Physically contiguous but separated by a logical hole -> 0 mergeable.
        let before = (
            store.device_read_ops.load(Ordering::Relaxed),
            store.mergeable_read_extents.load(Ordering::Relaxed),
        );
        let mut hole_buf = object.allocate_buffer((3 * bs) as usize).await;
        object.read_aligned(3 * bucket, hole_buf.as_mut()).await.expect("read across hole");
        assert_eq!(store.device_read_ops.load(Ordering::Relaxed) - before.0, 2);
        assert_eq!(store.mergeable_read_extents.load(Ordering::Relaxed) - before.1, 0);

        crate::fsck::fsck(fs.clone()).await.expect("fsck");
        fs.close().await.expect("close");
    }

    #[test_case(false; "barriers disabled")]
    #[test_case(true; "barriers enabled")]
    #[fuchsia::test]
    async fn test_skip_checksums_still_journals_checksums(barriers_enabled: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(barriers_enabled)
            .format(device)
            .await
            .expect("format failed");
        let store = fs.root_store();
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = ObjectStore::create_object(
            &store,
            &mut transaction,
            HandleOptions { skip_checksums: true, ..Default::default() },
            None,
        )
        .await
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        let block_size = fs.block_size().get();
        let write_len = 2 * block_size;
        let mut buf = object.allocate_buffer(write_len as usize).await;
        buf.fill(0x11);
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .multi_write(&mut transaction, AttributeId::DATA, &[0..write_len], buf.as_mut())
            .await
            .expect("multi_write failed");

        // The extent record should never hold checksums...
        let modes: Vec<_> = transaction
            .mutations()
            .iter()
            .filter_map(|m| match &m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key:
                                ObjectKey {
                                    data: ObjectKeyData::Attribute(_, AttributeKey::Extent(_)),
                                    ..
                                },
                            value: ObjectValue::Extent(ExtentValue::Some { mode, .. }),
                            ..
                        },
                    ..
                }) => Some(mode.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(modes, [ExtentMode::Raw]);

        // ...but without barriers, replay relies on journal checksums to detect torn writes.
        let journaled_blocks: usize =
            transaction.checksums().iter().map(|(_, _, checksums, _)| checksums.len()).sum();
        assert_eq!(journaled_blocks, if barriers_enabled { 0 } else { 2 });

        transaction.commit().await.expect("commit failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_new_attr_queues_tombstone_on_partial_commit_error() {
        use crate::hooks::Hooks;

        let fs;
        let (mut hooks, fs_hooks) = Hooks::new();
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        fs = crate::filesystem::FxFilesystemBuilder::new()
            .hooks(fs_hooks)
            .format(device)
            .await
            .expect("format failed");
        let store = fs.root_store();
        let file = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        store.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            root_directory
                .add_child_file(&mut transaction, TEST_OBJECT_NAME, &object)
                .await
                .expect("add_child_file failed");
            transaction.commit().await.expect("commit failed");
            object
        };

        let attr_id = AttributeId(64);
        let attr_data = vec![0xABu8; 3 * WRITE_ATTR_BATCH_SIZE];

        // 1. If `write_new_attr` is cancelled (dropped) while suspended in `commit` before Batch 0
        //    actually commits, it must not queue a tombstone for the uncommitted graveyard entry.
        {
            let transaction = file.new_transaction().await.expect("new_transaction");
            let commit_guard = fs.lock_commits().await;
            {
                let mut write_fut =
                    std::pin::pin!(file.write_new_attr(transaction, attr_id, &attr_data));
                assert!(futures::poll!(write_fut.as_mut()).is_pending());
            }
            drop(commit_guard);
            fs.graveyard().flush().await;
            assert!(file.read_attr(attr_id).await.expect("read_attr").is_none());
            assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
            assert_eq!(file.store().graveyard_count(), 0);
        }

        // 2. If `write_new_attr` is cancelled (dropped) after Batch 0 has committed (while
        //    suspended before Batch 1 commits), the abort callback registered on the committed
        //    transaction must queue a tombstone on drop.
        {
            {
                let _guard = crate::testing::block_nth_commit(&mut hooks, &fs, 2);
                let transaction = file.new_transaction().await.expect("new_transaction");
                let mut write_fut =
                    std::pin::pin!(file.write_new_attr(transaction, attr_id, &attr_data));
                assert!(futures::poll!(write_fut.as_mut()).is_pending());
            }
            assert_eq!(
                file.get_properties().await.unwrap().allocated_size,
                WRITE_ATTR_BATCH_SIZE as u64
            );
            fs.graveyard().flush().await;
            assert!(
                file.read_attr(attr_id).await.expect("read_attr").is_none(),
                "Partially written attribute should be tombstoned by graveyard after drop"
            );
            assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
            assert_eq!(file.store().graveyard_count(), 0);
        }

        // 3. If `continue_transaction` returns an error after Batch 0 commits, the abort callback
        //    must also queue a tombstone for the partially written attribute.
        let transaction = file.new_transaction().await.expect("new_transaction");

        // Leave WRITE_ATTR_BATCH_SIZE unreserved in the allocator: enough for Batch 0's data
        // extent in `multi_write`, leaving 0 B when `continue_transaction()` tries to top up
        // `transaction`'s reservation for Batch 1.
        let held = fs
            .allocator()
            .reserve_with(None, |limit| limit.saturating_sub(WRITE_ATTR_BATCH_SIZE as u64));

        let is_err = file.write_new_attr(transaction, attr_id, &attr_data).await;
        assert!(
            matches!(&is_err, Err(e) if FxfsError::NoSpace.matches(e)),
            "Expected NoSpace, got: {:?}",
            is_err.err()
        );
        drop(held);

        // Flushing the graveyard must process the queued attribute tombstone and remove the
        // partially written attribute and its extent.
        fs.graveyard().flush().await;
        assert!(
            file.read_attr(attr_id).await.expect("read_attr").is_none(),
            "Partially written attribute should be tombstoned by graveyard after error"
        );
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(file.store().graveyard_count(), 0);

        // 4. If `write_new_attr` succeeds for a multi-batch write, dropping the returned
        //    transaction without committing it must invoke its abort callback and queue a
        //    tombstone for cleanup.
        {
            let transaction = file.new_transaction().await.expect("new_transaction");
            let transaction = file
                .write_new_attr(transaction, attr_id, &attr_data)
                .await
                .expect("write_new_attr should succeed");
            drop(transaction);
            fs.graveyard().flush().await;
            assert!(
                file.read_attr(attr_id).await.expect("read_attr").is_none(),
                "Partially written attribute should be tombstoned when transaction is dropped"
            );
            assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
            assert_eq!(file.store().graveyard_count(), 0);
        }

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_unwrap_fxfs_data_key_and_write_new_attr_key_selection() {
        use super::FxfsDataKey;
        use fxfs_crypto::{
            Crypt, EncryptionKey, FXFS_KEY_SIZE, FXFS_XTS_KEY_SIZE, KeyPurpose, WrappedKey, XtsKey,
        };

        // `FxfsDataKey`'s `Debug` impl must redact key material.
        let mut raw = [0xABu8; FXFS_XTS_KEY_SIZE];
        raw[FXFS_KEY_SIZE..].fill(0xCD);
        let dbg = format!(
            "{:?}",
            FxfsDataKey::Encrypted { key_id: 1, key: XtsKey::try_from(raw).unwrap() }
        );
        assert!(!dbg.contains("171"), "raw key bytes leaked in Debug output: {dbg}");
        assert!(!dbg.contains("ab") && !dbg.contains("AB"), "raw key leaked: {dbg}");
        assert!(!dbg.contains("205") && !dbg.contains("cd") && !dbg.contains("CD"), "{dbg}");

        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc_key_selection",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        let attr_key_id = |handle: &DataObjectHandle<ObjectStore>, attr_id: AttributeId| {
            let store = store.clone();
            let oid = handle.object_id();
            async move {
                let layer_set = store.tree().layer_set();
                let mut merger = layer_set.merger();
                let handle_ref =
                    StoreObjectHandle::new(store.clone(), oid, HandleOptions::default(), false);
                let mut stream =
                    std::pin::pin!(handle_ref.extent_stream(&mut merger, attr_id).await.unwrap());
                let (_, ExtentValue::Some { key_id, .. }) =
                    stream.try_next().await.unwrap().expect("expected extent")
                else {
                    panic!("expected ExtentValue::Some");
                };
                key_id
            }
        };

        // 1. Standard volume-encrypted file (`VOLUME_DATA_KEY_ID`).
        let vol_obj = {
            let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
            let obj = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            obj
        };
        let keys = store.get_keys(vol_obj.object_id()).await.unwrap();
        let Some((_, EncryptionKey::Fxfs(vol_wrapped))) =
            keys.iter().find(|(id, _)| *id == VOLUME_DATA_KEY_ID)
        else {
            panic!("expected VOLUME_DATA_KEY_ID Fxfs key");
        };
        let expected_vol_key = crypt
            .unwrap_key(&WrappedKey::Fxfs(vol_wrapped.clone().into()), vol_obj.object_id())
            .await
            .unwrap();
        store.key_manager().clear();
        assert_eq!(
            vol_obj.unwrap_fxfs_data_key().await.unwrap(),
            FxfsDataKey::Encrypted {
                key_id: VOLUME_DATA_KEY_ID,
                key: XtsKey::try_from(&expected_vol_key).unwrap(),
            }
        );
        assert!(store.key_manager().get(vol_obj.object_id()).await.unwrap().is_none());

        let txn = vol_obj.new_transaction().await.unwrap();
        let txn = vol_obj.write_new_attr(txn, AttributeId::TEST_ID, b"vol merkle").await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(attr_key_id(&vol_obj, AttributeId::TEST_ID).await, VOLUME_DATA_KEY_ID);

        // 2. Fscrypt file using `EncryptionKey::Fxfs` at `FSCRYPT_KEY_ID`: `unwrap_fxfs_data_key`
        //    returns `FSCRYPT_KEY_ID`'s exact unwrapped bytes and `write_new_attr` encrypts under
        //    `FSCRYPT_KEY_ID`.
        let fscrypt_fxfs_obj = {
            let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
            let obj = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .unwrap();
            let (wrapped_fxfs, expected_fscrypt_key) =
                crypt.create_key(obj.object_id(), KeyPurpose::Data).await.unwrap();
            txn.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(obj.object_id()),
                    ObjectValue::keys(
                        vec![(FSCRYPT_KEY_ID, EncryptionKey::Fxfs(wrapped_fxfs))].into(),
                    ),
                ),
            );
            txn.commit().await.unwrap();
            store.key_manager().clear();
            assert_eq!(
                obj.unwrap_fxfs_data_key().await.unwrap(),
                FxfsDataKey::Encrypted {
                    key_id: FSCRYPT_KEY_ID,
                    key: XtsKey::try_from(&expected_fscrypt_key).unwrap(),
                }
            );
            assert!(store.key_manager().get(obj.object_id()).await.unwrap().is_none());
            obj
        };
        let txn = fscrypt_fxfs_obj.new_transaction().await.unwrap();
        let txn = fscrypt_fxfs_obj
            .write_new_attr(txn, AttributeId::TEST_ID, b"fscrypt fxfs merkle")
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(attr_key_id(&fscrypt_fxfs_obj, AttributeId::TEST_ID).await, FSCRYPT_KEY_ID);

        // 3. Fscrypt file using `EncryptionKey::FscryptInoLblk32File` at `FSCRYPT_KEY_ID`:
        //    `unwrap_fxfs_data_key` returns `Unsupported`, and `write_new_attr` must use
        //    `VOLUME_DATA_KEY_ID` (NOT `FSCRYPT_KEY_ID`, whose tweak ignores `attribute_id`).
        let lblk32_obj = {
            let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
            let obj = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .unwrap();
            txn.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(obj.object_id()),
                    ObjectValue::keys(
                        vec![(
                            FSCRYPT_KEY_ID,
                            EncryptionKey::FscryptInoLblk32File { key_identifier: [0x22; 16] },
                        )]
                        .into(),
                    ),
                ),
            );
            txn.commit().await.unwrap();
            obj
        };
        assert_eq!(lblk32_obj.unwrap_fxfs_data_key().await.unwrap(), FxfsDataKey::Unsupported);
        let txn = lblk32_obj.new_transaction().await.unwrap();
        let txn =
            lblk32_obj.write_new_attr(txn, AttributeId::TEST_ID, b"lblk32 merkle").await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(attr_key_id(&lblk32_obj, AttributeId::TEST_ID).await, VOLUME_DATA_KEY_ID);

        // 4. Legacy single-key file (`EncryptionKey::FxfsSingleKey`): `unwrap_fxfs_data_key`
        //    returns `Unsupported` (falls back to Fxfs software pager), while `write_new_attr`
        //    still uses `FSCRYPT_KEY_ID` since single-key `FxfsCipher` domain-separates tweaks by
        //    `attribute_id`.
        let legacy_single_key_obj = {
            let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
            let obj = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .unwrap();
            let (wrapped_fxfs, _) =
                crypt.create_key(obj.object_id(), KeyPurpose::Data).await.unwrap();
            txn.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(obj.object_id()),
                    ObjectValue::keys(
                        vec![(FSCRYPT_KEY_ID, EncryptionKey::FxfsSingleKey(wrapped_fxfs))].into(),
                    ),
                ),
            );
            txn.commit().await.unwrap();
            store.key_manager().clear();
            obj
        };
        assert_eq!(
            legacy_single_key_obj.unwrap_fxfs_data_key().await.unwrap(),
            FxfsDataKey::Unsupported
        );
        let txn = legacy_single_key_obj.new_transaction().await.unwrap();
        let txn = legacy_single_key_obj
            .write_new_attr(txn, AttributeId::TEST_ID, b"legacy single key merkle")
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(attr_key_id(&legacy_single_key_obj, AttributeId::TEST_ID).await, FSCRYPT_KEY_ID);

        fs.close().await.expect("close failed");
    }
}
