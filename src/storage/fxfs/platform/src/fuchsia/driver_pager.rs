// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, ensure};
use async_trait::async_trait;
use fidl::endpoints::{Proxy as _, create_proxy};
use fidl_fuchsia_storage_block as fblock;
use fuchsia_async as fasync;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::lock::Mutex as AsyncMutex;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{DriverPager, Filesystem};
use fxfs::object_handle::{LayerObject, ObjectHandle, ReadObjectHandle};
use fxfs::object_store::{DataObjectHandle, FileExtent, FsverityDriverInfo, ObjectStore};
use fxfs_crypto::XtsKey;
use mapping::fsverity::MAX_FSVERITY_METADATA_SIZE;
use mapping::{
    BLOCK_SIZE, Extent, Extents, ExtentsRef, MAPPING_VMO_SIZE, MappingPayload,
    PENDING_COMMANDS_CAPACITY, RawEncryptionKey, RawMappingCommand,
};
use std::any::Any;
use std::ops::Range;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use storage_device::Device;
use storage_device::buffer::{BufferFuture, MutableBufferRef};
use storage_units::BlockSize;
use vmo_fifo::{Alignment, AsyncSender};
use vmo_layer::MappedVmo;
use zx;

fn read_aligned_from_mapped_vmo(
    mapped: &MappedVmo,
    block_size: BlockSize,
    offset: u64,
    buf: MutableBufferRef<'_>,
) -> Result<usize, Error> {
    ensure!(block_size.is_aligned(offset), FxfsError::InvalidArgs);
    ensure!(block_size.is_aligned(buf.len() as u64), FxfsError::InvalidArgs);
    let slice = mapped.as_slice();
    let offset = offset as usize;
    if offset >= slice.len() {
        return Ok(0);
    }
    let len = std::cmp::min(buf.len(), slice.len() - offset);
    buf.subslice_mut(0..len).copy_from_slice(&slice[offset..offset + len]);
    if mapped.has_io_error() {
        return Err(zx::Status::IO.into());
    }
    Ok(len)
}

struct PagedLayerObject {
    device: Arc<dyn Device>,
    object_id: u64,
    block_size: BlockSize,
    mapped: MappedVmo,
    sender: Arc<AsyncMutex<AsyncSender<RawMappingCommand>>>,
    close_tx: mpsc::UnboundedSender<u64>,
    key: u64,
    closed: AtomicBool,
}

impl ObjectHandle for PagedLayerObject {
    fn object_id(&self) -> u64 {
        self.object_id
    }

    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.device.allocate_buffer(size)
    }
}

#[async_trait]
impl ReadObjectHandle for PagedLayerObject {
    async fn read_aligned(&self, offset: u64, buf: MutableBufferRef<'_>) -> Result<usize, Error> {
        read_aligned_from_mapped_vmo(&self.mapped, self.block_size, offset, buf)
    }

    fn get_size(&self) -> u64 {
        self.mapped.len() as u64
    }
}

#[async_trait]
impl LayerObject for PagedLayerObject {
    fn as_slice(&self) -> Option<&[u8]> {
        Some(self.mapped.as_slice())
    }

    fn has_io_error(&self) -> bool {
        self.mapped.has_io_error()
    }

    fn purge_cached_data(&self) {
        self.mapped.purge_cached_data();
    }

    fn prefetch(&self, range: Range<u64>) {
        self.mapped.prefetch(range);
    }

    async fn close(&self) {
        if !self.closed.swap(true, Ordering::Relaxed) {
            let mut sender = self.sender.lock().await;
            let _ = sender.push(RawMappingCommand::close(self.key)).await;
        }
    }

    fn get_vmo(&self) -> Option<&zx::Vmo> {
        Some(self.mapped.vmo())
    }
}

impl Drop for PagedLayerObject {
    fn drop(&mut self) {
        // Layers are only explicitly `close()`d during compaction; when a volume is unmounted or
        // locked (or if `LayerData::open` fails), the layer is dropped directly.
        if !*self.closed.get_mut() {
            let _ = self.close_tx.unbounded_send(self.key);
        }
    }
}

/// Maximum mapping FIFO payload size for a single file registration (`BuddyAllocator` max
/// allocation size: the largest power-of-two buddy block fitting in the payload region of
/// `MAPPING_VMO_SIZE`).
const MAX_MAPPING_PAYLOAD_SIZE: usize = 256 * 1024;

/// Converts sorted Fxfs `extents` covering up to `size` bytes into `mapping::Extents`, inserting
/// unallocated `None` hole descriptors for any sparse gaps or trailing unallocated blocks up to
/// the block-aligned file size.
fn build_mapping_extents(size: u64, extents: &[FileExtent]) -> Result<Extents, Error> {
    let mut mapping_extents = Vec::with_capacity(extents.len() + 1);
    let mut current_offset = 0u64;
    for ext in extents {
        if ext.logical_offset() > current_offset {
            mapping_extents.push(Extent::try_new(current_offset..ext.logical_offset(), None)?);
        }
        mapping_extents.push(Extent::try_new(ext.logical_range(), Some(ext.device_range().start))?);
        current_offset = ext.logical_range().end;
    }
    let aligned_size = size.next_multiple_of(BLOCK_SIZE);
    if current_offset < aligned_size {
        mapping_extents.push(Extent::try_new(current_offset..aligned_size, None)?);
    }
    Extents::try_new(&mapping_extents, 0)
}

/// Services registration of layer and fsverity files with a pager backed by the block mapping
/// driver.
pub struct DriverPagerImpl {
    mapper_session: fblock::MapperSessionProxy,
    sender: Arc<AsyncMutex<AsyncSender<RawMappingCommand>>>,
    close_tx: mpsc::UnboundedSender<u64>,
    scope: fasync::Scope,
}

impl DriverPagerImpl {
    pub async fn new(mapper_proxy: &fblock::MapperProxy) -> Result<Self, Error> {
        let mapping_vmo = zx::Vmo::create(MAPPING_VMO_SIZE)?;
        let sender = AsyncSender::<RawMappingCommand>::new(
            mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
            Alignment::SIZE_8B,
            PENDING_COMMANDS_CAPACITY,
        )?;

        let (mapper_session, mapper_session_server) = create_proxy();
        mapper_proxy
            .open_session(mapper_session_server, mapping_vmo, None, None)
            .await
            .context("FIDL error on Mapper.OpenSession")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open mapper session")?;

        let sender = Arc::new(AsyncMutex::new(sender));
        // Unregistration happens from synchronous `Drop` contexts, which cannot `.await` locking
        // `sender` or waiting for space in the mapping FIFO. Funnel closes through a single
        // background task instead of spawning a task per dropped file so burst drops (e.g. cache
        // eviction or volume unmount) avoid per-file task allocations and batch `CloseBlob` pushes
        // under a single `sender` lock acquisition.
        let (close_tx, mut close_rx) = mpsc::unbounded::<u64>();
        let scope = fasync::Scope::new_with_name("driver_pager");
        {
            let sender = sender.clone();
            let mapper_session = mapper_session.clone();
            scope.spawn(async move {
                let mut on_closed = pin!(mapper_session.on_closed());
                while let Either::Right((Some(mut key), _)) =
                    select(on_closed.as_mut(), close_rx.next()).await
                {
                    let Either::Right((mut sender, _)) =
                        select(on_closed.as_mut(), sender.lock()).await
                    else {
                        break;
                    };
                    loop {
                        match select(
                            on_closed.as_mut(),
                            pin!(sender.push(RawMappingCommand::close(key))),
                        )
                        .await
                        {
                            Either::Right((Ok(_), _)) => {}
                            Either::Left(_) | Either::Right((Err(_), _)) => return,
                        }
                        match close_rx.try_recv() {
                            Ok(next_key) => key = next_key,
                            Err(_) => break,
                        }
                    }
                }
            });
        }

        Ok(Self { mapper_session, sender, close_tx, scope })
    }

    /// Downcasts `fs`'s configured [`DriverPager`] to [`DriverPagerImpl`], if present.
    pub fn from_filesystem(fs: &dyn Filesystem) -> Option<&Self> {
        (fs.driver_pager()?.as_ref() as &dyn Any).downcast_ref::<Self>()
    }

    async fn register_mapped_vmo(
        &self,
        size: u64,
        create_options: fblock::CreateVmoOptions,
        payload: &MappingPayload<ExtentsRef<'_>>,
    ) -> Result<Option<(u64, zx::Vmo, scopeguard::ScopeGuard<(), impl FnOnce(()) + '_>)>, Error>
    {
        if payload.encoded_len() > MAX_MAPPING_PAYLOAD_SIZE as u64 {
            return Ok(None);
        }

        let (key, vmo) = self
            .mapper_session
            .create_vmo(size, create_options)
            .await
            .context("FIDL error calling MapperSession.CreateVmo")?
            .map_err(zx::Status::err_from_raw)
            .context("MapperSession.CreateVmo returned error")?;

        // Unregister `key` if committing the mapping command or subsequent VMO setup fails or is
        // cancelled.
        let cleanup = scopeguard::guard((), move |()| {
            let _ = self.close_tx.unbounded_send(key);
        });

        let mut sender = self.sender.lock().await;
        payload.send_async(&mut sender, key).await?;

        Ok(Some((key, vmo, cleanup)))
    }

    async fn register_layer(
        &self,
        size: u64,
        extents: &[FileExtent],
        raw_key: Option<&XtsKey>,
    ) -> Result<Option<(u64, zx::Vmo, scopeguard::ScopeGuard<(), impl FnOnce(()) + '_>)>, Error>
    {
        let data_extents = build_mapping_extents(size, extents)?;
        if data_extents.is_empty() {
            return Ok(None);
        }
        let payload = match raw_key {
            Some(key) => MappingPayload::Encrypted {
                raw_key: RawEncryptionKey::from(key),
                stored_size: size,
                data_extents: data_extents.as_ref(),
            },
            None => MappingPayload::Blob {
                stored_size: size,
                uncompressed_size: size,
                data_extents: data_extents.as_ref(),
                metadata_extents: ExtentsRef::EMPTY,
            },
        };
        self.register_mapped_vmo(size, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR, &payload)
            .await
    }

    /// Registers an fsverity-enabled file with the block mapping driver's direct pager, returning
    /// `(mapper_key, vmo)` if supported, or `Ok(None)` if the file's metadata or extent count
    /// exceeds driver limits.
    ///
    /// Callers must call [`Self::unregister_file`] with `mapper_key` when the file is dropped.
    pub async fn register_fsverity_file(
        &self,
        info: &FsverityDriverInfo,
    ) -> Result<Option<(u64, zx::Vmo)>, Error> {
        if info.size == 0
            || info.metadata_size == 0
            || info.metadata_size > MAX_FSVERITY_METADATA_SIZE
        {
            return Ok(None);
        }

        let data_extents = build_mapping_extents(info.size, &info.data_extents)?;
        let metadata_extents = build_mapping_extents(info.metadata_size, &info.metadata_extents)?;
        if data_extents.is_empty() {
            return Ok(None);
        }
        let payload = MappingPayload::Fsverity {
            raw_key: info.raw_key.as_ref().map(RawEncryptionKey::from),
            stored_size: info.size,
            data_extents: data_extents.as_ref(),
            metadata_extents: metadata_extents.as_ref(),
        };
        let Some((key, vmo, cleanup)) = self
            .register_mapped_vmo(info.size, fblock::CreateVmoOptions::empty(), &payload)
            .await?
        else {
            return Ok(None);
        };

        vmo.set_name(&zx::Name::new("fxfs-verity-file").unwrap())
            .context("Failed to set VMO name")?;

        // `zx::Pager::create_vmo` returns `ZX_DEFAULT_VMO_RIGHTS` (including `WRITE`), and our
        // handle is the root parent VMO rather than a read-only child. Strip `WRITE` so neither
        // VFS streams nor `GetBackingMemory` callers can mutate the verified VMO.
        let vmo = vmo
            .replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)
            .context("Failed to strip WRITE right from driver VMO")?;

        scopeguard::ScopeGuard::into_inner(cleanup);
        Ok(Some((key, vmo)))
    }

    /// Sends `key` to the background close task so a [`mapping::MappingCommand::CloseBlob`]
    /// command is pushed to the block mapping driver asynchronously.
    pub fn unregister_file(&self, key: u64) {
        let _ = self.close_tx.unbounded_send(key);
    }
}

#[async_trait]
impl DriverPager for DriverPagerImpl {
    async fn open_layer(
        &self,
        handle: &DataObjectHandle<ObjectStore>,
        unwrapped_key: Option<&XtsKey>,
    ) -> Result<Option<Arc<dyn LayerObject>>, Error> {
        let size = handle.get_size();
        if size == 0 || handle.block_size() > BlockSize::SIZE_4KIB {
            return Ok(None);
        }
        let extents = handle.device_extents().await?;
        let Some((key, vmo, cleanup)) = self.register_layer(size, &extents, unwrapped_key).await?
        else {
            return Ok(None);
        };

        // SAFETY: The layer pager only supplies immutable persistent layer pages once and never
        // mutates them in place while the VMO is mapped.
        let mapped =
            unsafe { MappedVmo::new(vmo, size as usize) }.context("Failed to map layer VMO")?;
        scopeguard::ScopeGuard::into_inner(cleanup);
        Ok(Some(Arc::new(PagedLayerObject {
            device: handle.store().device().clone(),
            object_id: handle.object_id(),
            block_size: handle.block_size(),
            mapped,
            sender: self.sender.clone(),
            close_tx: self.close_tx.clone(),
            key,
            closed: AtomicBool::new(false),
        }) as Arc<dyn LayerObject>))
    }

    async fn close(&self) {
        self.close_tx.close_channel();
        self.scope.on_no_tasks().await;
        let _ = self.mapper_session.close().await;
    }
}

#[cfg(any(test, feature = "testing"))]
mod test_pager {
    use super::*;
    use fuchsia_sync::Mutex;
    use fxfs_crypto::FxfsCipher;
    use std::collections::BTreeMap;

    struct TestLayerObject {
        device: Arc<dyn Device>,
        object_id: u64,
        block_size: BlockSize,
        mapped: MappedVmo,
        closed: Arc<AtomicBool>,
    }

    impl ObjectHandle for TestLayerObject {
        fn object_id(&self) -> u64 {
            self.object_id
        }

        fn block_size(&self) -> BlockSize {
            self.block_size
        }

        fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
            self.device.allocate_buffer(size)
        }
    }

    #[async_trait]
    impl ReadObjectHandle for TestLayerObject {
        async fn read_aligned(
            &self,
            offset: u64,
            buf: MutableBufferRef<'_>,
        ) -> Result<usize, Error> {
            read_aligned_from_mapped_vmo(&self.mapped, self.block_size, offset, buf)
        }

        fn get_size(&self) -> u64 {
            self.mapped.len() as u64
        }
    }

    #[async_trait]
    impl LayerObject for TestLayerObject {
        fn as_slice(&self) -> Option<&[u8]> {
            Some(self.mapped.as_slice())
        }

        fn get_vmo(&self) -> Option<&zx::Vmo> {
            Some(self.mapped.vmo())
        }

        fn has_io_error(&self) -> bool {
            self.mapped.has_io_error()
        }

        fn purge_cached_data(&self) {
            self.mapped.purge_cached_data()
        }

        fn prefetch(&self, range: std::ops::Range<u64>) {
            self.mapped.prefetch(range)
        }

        async fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
    }

    /// Test-only `DriverPager` backed by copied `zx::Vmo`s for unit tests on non-mapper
    /// `FakeDevice`s.
    pub struct TestVmoDriverPager {
        closed_flags: Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
    }

    impl TestVmoDriverPager {
        pub fn new() -> Arc<Self> {
            Arc::new(Self { closed_flags: Mutex::new(BTreeMap::new()) })
        }

        pub fn is_closed(&self, object_id: u64) -> bool {
            self.closed_flags
                .lock()
                .get(&object_id)
                .is_some_and(|flag| flag.load(Ordering::Acquire))
        }
    }

    #[async_trait]
    impl DriverPager for TestVmoDriverPager {
        async fn open_layer(
            &self,
            handle: &DataObjectHandle<ObjectStore>,
            unwrapped_key: Option<&XtsKey>,
        ) -> Result<Option<Arc<dyn LayerObject>>, Error> {
            const CHUNK_SIZE: usize = 1024 * 1024;
            let size = handle.get_size();
            let vmo = zx::Vmo::create(size)?;
            vmo.set_content_size(&size)?;
            if size > 0 {
                let cipher = unwrapped_key.map(FxfsCipher::from);
                let block_size = handle.block_size();
                let aligned_size = block_size.align_up(size).ok_or(FxfsError::Inconsistent)?;
                let aligned_chunk =
                    block_size.align_up(CHUNK_SIZE as u64).ok_or(FxfsError::Inconsistent)?;
                let alloc_len = aligned_size.min(aligned_chunk) as usize;
                let mut buf = handle.allocate_buffer(alloc_len).await;
                let mut offset = 0u64;
                while offset < size {
                    let to_read = (aligned_size - offset).min(alloc_len as u64) as usize;
                    let read_len = if let Some(cipher) = &cipher {
                        handle
                            .read_aligned_with_cipher(offset, buf.subslice_mut(..to_read), cipher)
                            .await?
                    } else {
                        handle.read_aligned(offset, buf.subslice_mut(..to_read)).await?
                    };
                    ensure!(read_len > 0, FxfsError::Inconsistent);
                    let write_len = read_len.min((size - offset) as usize);
                    buf.subslice(..write_len).copy_to_vmo(&vmo, offset)?;
                    offset += write_len as u64;
                }
            }
            // SAFETY: `vmo` was freshly created and populated above, and no other handle mutates
            // its contents while mapped.
            let mapped = unsafe { MappedVmo::new(vmo, size as usize) }
                .context("Failed to map test layer VMO")?;
            let closed = Arc::new(AtomicBool::new(false));
            self.closed_flags.lock().insert(handle.object_id(), closed.clone());
            Ok(Some(Arc::new(TestLayerObject {
                device: handle.store().device().clone(),
                object_id: handle.object_id(),
                block_size: handle.block_size(),
                mapped,
                closed,
            }) as Arc<dyn LayerObject>))
        }
    }
}

#[cfg(any(test, feature = "testing"))]
pub use test_pager::TestVmoDriverPager;

#[cfg(test)]
mod tests {
    use super::*;
    use fxfs::filesystem::{FxFilesystem, FxFilesystemBuilder};
    use fxfs::object_handle::WriteObjectHandle;
    use fxfs::object_store::HandleOptions;
    use fxfs::object_store::transaction::{Options, lock_keys};
    use mapping::MappingCommand;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use vmo_fifo::Receiver;

    #[fuchsia::test]
    async fn test_register_layer_large_extent() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let large_len = (0x3fff_ffffu64 + 5) * mapping::BLOCK_SIZE;
        let start_dev = 10 * mapping::BLOCK_SIZE;

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");
            let file_extents = [FileExtent::new(0, start_dev..(start_dev + large_len)).unwrap()];
            let (key, _vmo, cleanup) = driver_pager
                .register_layer(large_len, &file_extents, None)
                .await
                .expect("register_layer failed")
                .expect("expected Some");
            scopeguard::ScopeGuard::into_inner(cleanup);
            assert_eq!(key, 1);
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            let mut session_stream = session.into_stream();
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { responder, .. })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo");
            };
            let vmo = zx::Vmo::create(4096).unwrap();
            responder.send(Ok((1, vmo))).unwrap();

            fasync::unblock(move || {
                let mut receiver =
                    Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)
                        .unwrap();
                let cmd_raw = receiver.peek().expect("peek failed");
                let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                let expected_extents =
                    Extents::try_new([Extent::new(0..large_len, Some(start_dev))], 0).unwrap();
                assert_eq!(
                    cmd,
                    MappingCommand::Payload {
                        key: 1,
                        payload: MappingPayload::Blob {
                            stored_size: large_len,
                            uncompressed_size: large_len,
                            data_extents: expected_extents,
                            metadata_extents: Extents::default(),
                        },
                    }
                );
                cmd_raw.pop().expect("pop failed");
            })
            .await;
        };

        futures::join!(client_task, server_task);
    }

    #[fuchsia::test]
    async fn test_paged_layer_object_read_aligned() {
        const PAYLOAD_LEN: usize = 4096 + 1000;
        let payload: Vec<u8> = (0..PAYLOAD_LEN).map(|i| (i % 251) as u8).collect();

        let vmo = zx::Vmo::create(8192).unwrap();
        vmo.write(&payload, 0).unwrap();
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let mapping_vmo = zx::Vmo::create(MAPPING_VMO_SIZE).unwrap();
        let sender = AsyncSender::<RawMappingCommand>::new(
            mapping_vmo,
            Alignment::SIZE_8B,
            PENDING_COMMANDS_CAPACITY,
        )
        .unwrap();

        let device: Arc<dyn Device> = Arc::new(FakeDevice::new(64, 512));
        let (close_tx, _close_rx) = mpsc::unbounded();
        let layer = PagedLayerObject {
            device,
            object_id: 42,
            block_size: BlockSize::SIZE_4KIB,
            // SAFETY: `vmo_dup` is only used to signal `USER_0`; the VMO contents are never
            // mutated after mapping.
            mapped: unsafe { MappedVmo::new(vmo, PAYLOAD_LEN) }.unwrap(),
            sender: Arc::new(AsyncMutex::new(sender)),
            close_tx,
            key: 1,
            closed: AtomicBool::new(true),
        };

        assert_eq!(layer.object_id(), 42);
        assert_eq!(layer.block_size(), BlockSize::SIZE_4KIB);
        assert_eq!(layer.get_size(), PAYLOAD_LEN as u64);

        // Full aligned first block.
        let mut buf = layer.allocate_buffer(4096).await;
        assert_eq!(layer.read_aligned(0, buf.as_mut()).await.unwrap(), 4096);
        assert_eq!(buf.to_vec(), &payload[..4096]);

        // Partial tail block is clamped to the mapped length.
        let mut buf = layer.allocate_buffer(4096).await;
        buf.fill(0xee);
        assert_eq!(layer.read_aligned(4096, buf.as_mut()).await.unwrap(), 1000);
        assert_eq!(buf.subslice(0..1000).to_vec(), &payload[4096..]);

        // Multi-block read spanning EOF is clamped to the mapped length.
        let mut buf = layer.allocate_buffer(8192).await;
        assert_eq!(layer.read_aligned(0, buf.as_mut()).await.unwrap(), PAYLOAD_LEN);
        assert_eq!(buf.subslice(0..PAYLOAD_LEN).to_vec(), &payload[..]);

        // Past-EOF read returns 0.
        let mut buf = layer.allocate_buffer(4096).await;
        assert_eq!(layer.read_aligned(8192, buf.as_mut()).await.unwrap(), 0);

        // Unaligned offset and unaligned buffer length are rejected with InvalidArgs.
        let mut buf = layer.allocate_buffer(4096).await;
        let err = layer.read_aligned(512, buf.as_mut()).await.unwrap_err();
        assert!(FxfsError::InvalidArgs.matches(&err));

        let mut small_buf = layer.allocate_buffer(512).await;
        let err = layer.read_aligned(0, small_buf.as_mut()).await.unwrap_err();
        assert!(FxfsError::InvalidArgs.matches(&err));

        // Signalling USER_0 on the VMO causes read_aligned to fail with zx::Status::IO.
        vmo_dup.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
        let mut buf = layer.allocate_buffer(4096).await;
        let err = layer.read_aligned(0, buf.as_mut()).await.unwrap_err();
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_driver_pager_open_layer() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let key = fxfs_crypto::derive_xts_key(&[0x5au8; fxfs_crypto::FXFS_KEY_SIZE]).unwrap();
        let expected_key = key.clone();
        let vmo_data = [0xa5u8; 4096];

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");

            // Empty (size == 0) layer returns Ok(None) without registering with the mapper.
            let fs = FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(8192, 512)))
                .await
                .expect("new_empty failed");
            let root_store = fs.root_store();
            let mut txn = root_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let empty_handle =
                ObjectStore::create_object(&root_store, &mut txn, HandleOptions::default(), None)
                    .await
                    .expect("create_object failed");
            txn.commit().await.expect("commit failed");
            assert!(
                driver_pager
                    .open_layer(&empty_handle, None)
                    .await
                    .expect("open_layer failed")
                    .is_none()
            );

            // Non-empty 4KiB encrypted layer registers with the mapper and returns Ok(Some(paged)).
            let mut txn = root_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let handle =
                ObjectStore::create_object(&root_store, &mut txn, HandleOptions::default(), None)
                    .await
                    .expect("create_object failed");
            txn.commit().await.expect("commit failed");
            let mut write_buf = handle.allocate_buffer(4096).await;
            write_buf.fill(0x22);
            handle.write_or_append(Some(0), write_buf.as_ref()).await.expect("write failed");

            let paged = driver_pager
                .open_layer(&handle, Some(&key))
                .await
                .expect("open_layer failed")
                .expect("expected paged layer");
            assert_eq!(paged.object_id(), handle.object_id());
            assert_eq!(paged.block_size(), BlockSize::SIZE_4KIB);
            assert_eq!(paged.get_size(), 4096);
            assert_eq!(paged.as_slice(), Some(&vmo_data[..]));

            let mut read_buf = paged.allocate_buffer(4096).await;
            assert_eq!(paged.read_aligned(0, read_buf.as_mut()).await.unwrap(), 4096);
            assert_eq!(read_buf.to_vec(), &vmo_data[..]);

            paged.close().await;
            fs.close().await.expect("close failed");
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            let mut session_stream = session.into_stream();
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { size, responder, .. })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo");
            };
            assert_eq!(size, 4096);
            let vmo = zx::Vmo::create(4096).unwrap();
            vmo.write(&vmo_data, 0).unwrap();
            responder.send(Ok((7, vmo))).unwrap();

            fasync::unblock(move || {
                let mut receiver =
                    Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)
                        .unwrap();

                let cmd_raw = receiver.peek().expect("peek mappings failed");
                let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                match cmd {
                    MappingCommand::Payload {
                        key: 7,
                        payload:
                            MappingPayload::Encrypted {
                                stored_size: 4096, data_extents, raw_key, ..
                            },
                    } => {
                        assert_eq!(data_extents.len(), 1);
                        assert_eq!(raw_key.as_bytes(), expected_key.as_bytes());
                    }
                    other => panic!("Expected Encrypted command, got {other:?}"),
                }
                cmd_raw.pop().expect("pop mappings failed");

                let close_raw = receiver.peek().expect("peek close failed");
                let close_cmd = MappingCommand::decode(&close_raw).expect("decode close");
                assert!(matches!(close_cmd, MappingCommand::CloseBlob { key: 7 }));
                close_raw.pop().expect("pop close failed");
            })
            .await;

            // No extra CreateVmo calls should have been made for the size == 0 case.
            assert!(session_stream.next().await.is_none());
        };

        futures::join!(client_task, server_task);
    }

    #[fuchsia::test]
    async fn test_driver_pager_close_drains_pending_closes() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");
            driver_pager.close_tx.unbounded_send(10).unwrap();
            driver_pager.close_tx.unbounded_send(20).unwrap();
            driver_pager.close().await;
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            let mut session_stream = session.into_stream();
            let Some(Ok(fblock::MapperSessionRequest::Close { responder })) =
                session_stream.next().await
            else {
                panic!("Expected Close");
            };

            // Both queued `CloseBlob` commands must be pushed before `MapperSession.Close`.
            fasync::unblock(move || {
                let mut receiver =
                    Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)
                        .unwrap();
                for expected_key in [10, 20] {
                    let cmd_raw = receiver.peek().expect("peek CloseBlob failed");
                    let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                    assert!(matches!(
                        cmd,
                        MappingCommand::CloseBlob { key } if key == expected_key
                    ));
                    cmd_raw.pop().expect("pop CloseBlob failed");
                }
            })
            .await;

            responder.send(Ok(())).unwrap();
        };

        futures::join!(client_task, server_task);
    }

    #[fuchsia::test]
    async fn test_driver_pager_close_backpressure() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let total = u64::from(PENDING_COMMANDS_CAPACITY) + 32;
        let initial_drain = 64u64;

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");
            for key in 1..=total {
                driver_pager.close_tx.unbounded_send(key).unwrap();
            }
            driver_pager.close().await;
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            // Consume enough entries to relieve FIFO backpressure so the drain task can finish
            // pushing the remainder before `MapperSession.Close` arrives.
            let receiver = fasync::unblock(move || {
                let mut receiver =
                    Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)
                        .unwrap();
                for expected_key in 1..=initial_drain {
                    let cmd_raw = receiver.peek().expect("peek CloseBlob failed");
                    let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                    assert!(matches!(
                        cmd,
                        MappingCommand::CloseBlob { key } if key == expected_key
                    ));
                    cmd_raw.pop().expect("pop CloseBlob failed");
                }
                receiver
            })
            .await;

            let mut session_stream = session.into_stream();
            let Some(Ok(fblock::MapperSessionRequest::Close { responder })) =
                session_stream.next().await
            else {
                panic!("Expected Close");
            };

            fasync::unblock(move || {
                let mut receiver = receiver;
                for expected_key in (initial_drain + 1)..=total {
                    let cmd_raw = receiver.peek().expect("peek CloseBlob failed");
                    let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                    assert!(matches!(
                        cmd,
                        MappingCommand::CloseBlob { key } if key == expected_key
                    ));
                    cmd_raw.pop().expect("pop CloseBlob failed");
                }
            })
            .await;

            responder.send(Ok(())).unwrap();
        };

        futures::join!(client_task, server_task);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_driver_pager_close_peer_closed_with_full_fifo() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();

        let (pager_res, (session, mapping_vmo)) =
            futures::join!(DriverPagerImpl::new(&mapper_proxy), async {
                let Some(Ok(fblock::MapperRequest::OpenSession {
                    session,
                    mapping_vmo,
                    responder,
                    ..
                })) = mapper_stream.next().await
                else {
                    panic!("Expected OpenSession");
                };
                responder.send(Ok(())).unwrap();
                (session, mapping_vmo)
            });
        let driver_pager = pager_res.expect("new failed");

        // Queue more closes than the FIFO can hold and poll until stalled so the drain task
        // deterministically fills all `PENDING_COMMANDS_CAPACITY` slots and parks in
        // `sender.push(...)` while holding `driver_pager.sender`.
        for key in 1..=(u64::from(PENDING_COMMANDS_CAPACITY) + 16) {
            driver_pager.close_tx.unbounded_send(key).unwrap();
        }
        let mut close_fut = pin!(driver_pager.close());
        assert!(fasync::TestExecutor::poll_until_stalled(&mut close_fut).await.is_pending());
        assert!(driver_pager.sender.try_lock().is_none());

        // Simulate peer crash without signaling `SIG_SHUTDOWN` or draining the FIFO.
        drop(session);
        drop(mapping_vmo);

        close_fut.await;
    }

    #[fuchsia::test]
    async fn test_register_fsverity_file() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (dropped_tx, dropped_rx) = futures::channel::oneshot::channel();
        let (done_tx, done_rx) = futures::channel::oneshot::channel();

        let file_size = 2 * mapping::BLOCK_SIZE + 500;
        let data_dev = 20 * mapping::BLOCK_SIZE;
        let meta_dev = 40 * mapping::BLOCK_SIZE;
        let raw_key = fxfs_crypto::derive_xts_key(&[0xABu8; fxfs_crypto::FXFS_KEY_SIZE]).unwrap();
        let expected_raw_key = raw_key.clone();

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");

            // Empty files, zero/oversized metadata, and payloads exceeding
            // `MAX_MAPPING_PAYLOAD_SIZE` return `Ok(None)` without calling `CreateVmo`.
            assert!(
                driver_pager
                    .register_fsverity_file(&FsverityDriverInfo {
                        size: 0,
                        data_extents: vec![],
                        metadata_size: BLOCK_SIZE,
                        metadata_extents: vec![],
                        raw_key: None,
                    })
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                driver_pager
                    .register_fsverity_file(&FsverityDriverInfo {
                        size: BLOCK_SIZE,
                        data_extents: vec![FileExtent::new(0, 0..BLOCK_SIZE).unwrap()],
                        metadata_size: 0,
                        metadata_extents: vec![],
                        raw_key: None,
                    })
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                driver_pager
                    .register_fsverity_file(&FsverityDriverInfo {
                        size: BLOCK_SIZE,
                        data_extents: vec![],
                        metadata_size: MAX_FSVERITY_METADATA_SIZE + BLOCK_SIZE,
                        metadata_extents: vec![],
                        raw_key: None,
                    })
                    .await
                    .unwrap()
                    .is_none()
            );
            // Exact `MAX_MAPPING_PAYLOAD_SIZE` boundary: 32,765 data extents (16,383 allocated
            // blocks separated by 16,382 1-block holes) plus 1 metadata extent serializes within
            // `MAX_MAPPING_PAYLOAD_SIZE`, while 1 more extent exceeds it.
            const BOUNDARY_ALLOCATED: usize = 16_383;
            const BOUNDARY_DATA_EXTENTS: usize = 2 * BOUNDARY_ALLOCATED - 1;
            let boundary_fragments = |num_allocated: usize| -> Vec<FileExtent> {
                (0..num_allocated as u64)
                    .map(|i| {
                        FileExtent::new(2 * i * BLOCK_SIZE, i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE)
                            .unwrap()
                    })
                    .collect()
            };
            // `BOUNDARY_ALLOCATED` allocated + `BOUNDARY_ALLOCATED` trailing/interleaved holes =
            // 32,766 data extents + 1 metadata extent exceeds `MAX_MAPPING_PAYLOAD_SIZE`.
            assert!(
                driver_pager
                    .register_fsverity_file(&FsverityDriverInfo {
                        size: (BOUNDARY_DATA_EXTENTS as u64 + 1) * BLOCK_SIZE,
                        data_extents: boundary_fragments(BOUNDARY_ALLOCATED),
                        metadata_size: BLOCK_SIZE,
                        metadata_extents: vec![FileExtent::new(0, 0..BLOCK_SIZE).unwrap()],
                        raw_key: None,
                    })
                    .await
                    .unwrap()
                    .is_none()
            );

            // 32,765 data extents + 1 metadata extent fits within `MAX_MAPPING_PAYLOAD_SIZE`.
            let (boundary_key, _boundary_vmo) = driver_pager
                .register_fsverity_file(&FsverityDriverInfo {
                    size: (BOUNDARY_DATA_EXTENTS as u64) * BLOCK_SIZE,
                    data_extents: boundary_fragments(BOUNDARY_ALLOCATED),
                    metadata_size: BLOCK_SIZE,
                    metadata_extents: vec![FileExtent::new(0, 0..BLOCK_SIZE).unwrap()],
                    raw_key: None,
                })
                .await
                .expect("exact-boundary register_fsverity_file failed")
                .expect("expected Some at MAX_MAPPING_PAYLOAD_SIZE boundary");
            assert_eq!(boundary_key, 1);
            driver_pager.unregister_file(boundary_key);

            // Unencrypted file (`raw_key: None`).
            let (unenc_key, unenc_vmo) = driver_pager
                .register_fsverity_file(&FsverityDriverInfo {
                    size: BLOCK_SIZE,
                    data_extents: vec![
                        FileExtent::new(0, data_dev..data_dev + BLOCK_SIZE).unwrap(),
                    ],
                    metadata_size: BLOCK_SIZE,
                    metadata_extents: vec![
                        FileExtent::new(0, meta_dev..meta_dev + BLOCK_SIZE).unwrap(),
                    ],
                    raw_key: None,
                })
                .await
                .expect("unencrypted register_fsverity_file failed")
                .expect("expected Some for unencrypted file");
            assert_eq!(unenc_key, 2);
            assert!(!unenc_vmo.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
            driver_pager.unregister_file(unenc_key);

            // Encrypted file: block 0 is data, block 1 is a sparse hole, block 2 has the 500-byte
            // tail.
            let info = FsverityDriverInfo {
                size: file_size,
                data_extents: vec![
                    FileExtent::new(0, data_dev..data_dev + BLOCK_SIZE).unwrap(),
                    FileExtent::new(
                        2 * BLOCK_SIZE,
                        data_dev + BLOCK_SIZE..data_dev + 2 * BLOCK_SIZE,
                    )
                    .unwrap(),
                ],
                metadata_size: 2 * BLOCK_SIZE,
                metadata_extents: vec![
                    FileExtent::new(0, meta_dev..meta_dev + 2 * BLOCK_SIZE).unwrap(),
                ],
                raw_key: Some(raw_key),
            };

            let (key, vmo) = driver_pager
                .register_fsverity_file(&info)
                .await
                .expect("register_fsverity_file failed")
                .expect("expected Some");
            assert_eq!(key, 3);
            assert_eq!(vmo.get_name().unwrap().as_bstr(), "fxfs-verity-file");
            assert!(!vmo.basic_info().unwrap().rights.contains(zx::Rights::WRITE));

            driver_pager.unregister_file(key);
            dropped_tx.send(()).unwrap();

            // Keep `driver_pager` (and its async scope) alive until the server observes
            // `CloseBlob`.
            done_rx.await.unwrap();
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            let mut session_stream = session.into_stream();
            const BOUNDARY_DATA_EXTENTS: usize = 2 * 16_383 - 1;
            let mapping_vmo_for_drain =
                mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

            // 1. Exact-boundary registration (`key = 1`).
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { size, options, responder })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo for boundary file");
            };
            assert_eq!(size, (BOUNDARY_DATA_EXTENTS as u64) * BLOCK_SIZE);
            assert_eq!(options, fblock::CreateVmoOptions::empty());
            responder.send(Ok((1, zx::Vmo::create(BLOCK_SIZE).unwrap()))).unwrap();

            // Drain key 1's ~256 KiB payload + CloseBlob so the buddy allocator has room for the
            // remaining registrations.
            let mut receiver = fasync::unblock(move || {
                let mut receiver = Receiver::<RawMappingCommand>::new(
                    mapping_vmo_for_drain,
                    PENDING_COMMANDS_CAPACITY,
                )
                .unwrap();
                let cmd_raw = receiver.peek().expect("peek boundary Fsverity failed");
                let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                match cmd {
                    MappingCommand::Payload {
                        key: 1,
                        payload:
                            MappingPayload::Fsverity {
                                data_extents,
                                metadata_extents,
                                raw_key: None,
                                ..
                            },
                    } => {
                        assert_eq!(data_extents.len(), BOUNDARY_DATA_EXTENTS);
                        assert_eq!(metadata_extents.len(), 1);
                    }
                    other => panic!("Expected boundary Fsverity command, got {other:?}"),
                }
                cmd_raw.pop().expect("pop boundary Fsverity failed");
                let close_raw = receiver.peek().expect("peek boundary CloseBlob failed");
                assert!(matches!(
                    MappingCommand::decode(&close_raw).unwrap(),
                    MappingCommand::CloseBlob { key: 1 }
                ));
                close_raw.pop().expect("pop boundary CloseBlob failed");
                receiver
            })
            .await;

            // 2. Unencrypted registration (`key = 2`).
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { size, options, responder })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo for unencrypted file");
            };
            assert_eq!(size, BLOCK_SIZE);
            assert_eq!(options, fblock::CreateVmoOptions::empty());
            responder.send(Ok((2, zx::Vmo::create(BLOCK_SIZE).unwrap()))).unwrap();

            // 3. Encrypted registration (`key = 3`).
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { size, options, responder })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo for encrypted file");
            };
            assert_eq!(size, file_size);
            assert_eq!(options, fblock::CreateVmoOptions::empty());
            let vmo = zx::Vmo::create(3 * mapping::BLOCK_SIZE).unwrap();
            responder.send(Ok((3, vmo))).unwrap();

            dropped_rx.await.unwrap();

            fasync::unblock(move || {
                // Verify unencrypted file (`key = 2`) has `raw_key: None`.
                let unenc_raw = receiver.peek().expect("peek unencrypted Fsverity failed");
                let unenc_cmd = MappingCommand::decode(&unenc_raw).expect("decode failed");
                let expected_data =
                    Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(data_dev))], 0).unwrap();
                let expected_meta =
                    Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(meta_dev))], 0).unwrap();
                assert_eq!(
                    unenc_cmd,
                    MappingCommand::Payload {
                        key: 2,
                        payload: MappingPayload::Fsverity {
                            stored_size: BLOCK_SIZE,
                            data_extents: expected_data,
                            metadata_extents: expected_meta,
                            raw_key: None,
                        },
                    }
                );
                unenc_raw.pop().expect("pop unencrypted Fsverity failed");

                // Drain subsequent commands (`CloseBlob(2)`, `Fsverity(3)`, `CloseBlob(3)`),
                // noting that `CloseBlob(2)` from the background close task may arrive before or
                // after `Fsverity(3)`.
                let mut saw_close_2 = false;
                let mut saw_mappings_3 = false;
                let mut saw_close_3 = false;
                while !(saw_close_2 && saw_mappings_3 && saw_close_3) {
                    let cmd_raw = receiver.peek().expect("peek command failed");
                    let cmd = MappingCommand::decode(&cmd_raw).expect("decode failed");
                    match cmd {
                        MappingCommand::CloseBlob { key: 2 } => {
                            assert!(!saw_close_2);
                            saw_close_2 = true;
                        }
                        MappingCommand::CloseBlob { key: 3 } => {
                            assert!(saw_mappings_3 && !saw_close_3);
                            saw_close_3 = true;
                        }
                        MappingCommand::Payload {
                            key: 3,
                            payload:
                                MappingPayload::Fsverity {
                                    stored_size,
                                    data_extents,
                                    metadata_extents,
                                    raw_key,
                                },
                        } => {
                            assert!(!saw_mappings_3);
                            assert_eq!(stored_size, file_size);
                            let expected_data = Extents::try_new(
                                [
                                    Extent::new(0..mapping::BLOCK_SIZE, Some(data_dev)),
                                    Extent::new(mapping::BLOCK_SIZE..2 * mapping::BLOCK_SIZE, None),
                                    Extent::new(
                                        2 * mapping::BLOCK_SIZE..3 * mapping::BLOCK_SIZE,
                                        Some(data_dev + mapping::BLOCK_SIZE),
                                    ),
                                ],
                                0,
                            )
                            .unwrap();
                            let expected_meta = Extents::try_new(
                                [Extent::new(0..2 * mapping::BLOCK_SIZE, Some(meta_dev))],
                                0,
                            )
                            .unwrap();
                            assert_eq!(data_extents, expected_data);
                            assert_eq!(metadata_extents, expected_meta);
                            assert_eq!(
                                raw_key.expect("expected software key").as_bytes(),
                                expected_raw_key.as_bytes()
                            );
                            saw_mappings_3 = true;
                        }
                        other => panic!("Unexpected command: {other:?}"),
                    }
                    cmd_raw.pop().expect("pop command failed");
                }
            })
            .await;
            done_tx.send(()).unwrap();
        };

        futures::join!(client_task, server_task);
    }

    #[fuchsia::test]
    async fn test_from_filesystem() {
        let fs_none = FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(4096, 4096)))
            .await
            .expect("new_empty failed");
        assert!(DriverPagerImpl::from_filesystem(fs_none.as_ref()).is_none());
        fs_none.close().await.expect("close failed");

        let fs_other = FxFilesystemBuilder::new()
            .driver_pager(Some(TestVmoDriverPager::new()))
            .format(DeviceHolder::new(FakeDevice::new(4096, 4096)))
            .await
            .expect("format failed");
        assert!(DriverPagerImpl::from_filesystem(fs_other.as_ref()).is_none());
        fs_other.close().await.expect("close failed");

        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let server_task = fasync::Task::spawn(async move {
            let Some(Ok(fblock::MapperRequest::OpenSession { session, responder, .. })) =
                mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();
            let mut session_stream = session.into_stream();
            while let Some(Ok(req)) = session_stream.next().await {
                if let fblock::MapperSessionRequest::Close { responder } = req {
                    let _ = responder.send(Ok(()));
                    break;
                }
            }
        });

        let pager = Arc::new(DriverPagerImpl::new(&mapper_proxy).await.expect("new failed"));
        let fs_impl = FxFilesystemBuilder::new()
            .driver_pager(Some(pager.clone()))
            .format(DeviceHolder::new(FakeDevice::new(4096, 4096)))
            .await
            .expect("format failed");
        let downcast =
            DriverPagerImpl::from_filesystem(fs_impl.as_ref()).expect("expected DriverPagerImpl");
        assert!(std::ptr::eq(downcast, Arc::as_ptr(&pager)));
        fs_impl.close().await.expect("close failed");
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_register_fsverity_file_cleanup_on_post_create_vmo_error() {
        let (mapper_proxy, mut mapper_stream) =
            fidl::endpoints::create_proxy_and_stream::<fblock::MapperMarker>();
        let (done_tx, done_rx) = futures::channel::oneshot::channel();

        let client_task = async move {
            let driver_pager = DriverPagerImpl::new(&mapper_proxy).await.expect("new failed");
            let info = FsverityDriverInfo {
                size: BLOCK_SIZE,
                data_extents: vec![FileExtent::new(0, 0..BLOCK_SIZE).unwrap()],
                metadata_size: BLOCK_SIZE,
                metadata_extents: vec![FileExtent::new(0, BLOCK_SIZE..2 * BLOCK_SIZE).unwrap()],
                raw_key: None,
            };
            // Server strips `SET_PROPERTY` from the created VMO so `vmo.set_name` fails after
            // `CreateVmo` and `MappingPayload::Fsverity` commit; the `cleanup` ScopeGuard must
            // enqueue `CloseBlob` for the orphaned key.
            driver_pager
                .register_fsverity_file(&info)
                .await
                .expect_err("expected set_name failure");
            done_rx.await.unwrap();
        };

        let server_task = async move {
            let Some(Ok(fblock::MapperRequest::OpenSession {
                session,
                mapping_vmo,
                responder,
                ..
            })) = mapper_stream.next().await
            else {
                panic!("Expected OpenSession");
            };
            responder.send(Ok(())).unwrap();

            let mut session_stream = session.into_stream();
            let Some(Ok(fblock::MapperSessionRequest::CreateVmo { responder, .. })) =
                session_stream.next().await
            else {
                panic!("Expected CreateVmo");
            };
            let vmo = zx::Vmo::create(BLOCK_SIZE)
                .unwrap()
                .replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::SET_PROPERTY)
                .unwrap();
            responder.send(Ok((7, vmo))).unwrap();

            fasync::unblock(move || {
                let mut receiver =
                    Receiver::<RawMappingCommand>::new(mapping_vmo, PENDING_COMMANDS_CAPACITY)
                        .unwrap();
                let map_raw = receiver.peek().expect("peek Fsverity failed");
                assert!(matches!(
                    MappingCommand::decode(&map_raw).unwrap(),
                    MappingCommand::Payload { key: 7, payload: MappingPayload::Fsverity { .. } }
                ));
                map_raw.pop().expect("pop Fsverity failed");

                let close_raw = receiver.peek().expect("peek cleanup CloseBlob failed");
                assert!(matches!(
                    MappingCommand::decode(&close_raw).unwrap(),
                    MappingCommand::CloseBlob { key: 7 }
                ));
                close_raw.pop().expect("pop cleanup CloseBlob failed");
            })
            .await;
            done_tx.send(()).unwrap();
        };

        futures::join!(client_task, server_task);
    }
}
