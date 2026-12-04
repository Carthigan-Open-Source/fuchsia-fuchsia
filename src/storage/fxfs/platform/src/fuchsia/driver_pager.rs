// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, ensure};
use async_trait::async_trait;
use fidl_fuchsia_storage_block as fblock;
use fuchsia_async as fasync;
use futures::lock::Mutex as AsyncMutex;
use fxfs::errors::FxfsError;
use fxfs::filesystem::DriverPager;
use fxfs::object_handle::{LayerObject, ObjectHandle, ReadObjectHandle};
use fxfs::object_store::{DataObjectHandle, FileExtent, ObjectStore};
use fxfs_crypto::UnwrappedKey;
use mapping::{
    Extent, Extents, MAPPING_VMO_SIZE, MappingCommand, PENDING_COMMANDS_CAPACITY, RawMappingCommand,
};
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
    scope: fasync::ScopeHandle,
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

    fn prefetch(&self, range: std::ops::Range<u64>) {
        self.mapped.prefetch(range);
    }

    async fn close(&self) {
        if !self.closed.swap(true, Ordering::Relaxed) {
            let mut sender = self.sender.lock().await;
            let _ = sender.push(MappingCommand::CloseBlob { key: self.key }.into()).await;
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
            let sender = self.sender.clone();
            let key = self.key;
            self.scope.spawn(async move {
                let mut sender = sender.lock().await;
                let _ = sender.push(MappingCommand::CloseBlob { key }.into()).await;
            });
        }
    }
}

/// Services registration of layer files with a pager backed by the block mapping driver.
pub struct DriverPagerImpl {
    mapper_session: fblock::MapperSessionProxy,
    sender: Arc<AsyncMutex<AsyncSender<RawMappingCommand>>>,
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

        let (mapper_session, mapper_session_server) = fidl::endpoints::create_proxy();
        mapper_proxy
            .open_session(mapper_session_server, mapping_vmo, None, None)
            .await
            .context("FIDL error on Mapper.OpenSession")?
            .map_err(zx::Status::err_from_raw)
            .context("Failed to open mapper session")?;

        Ok(Self {
            mapper_session,
            sender: Arc::new(AsyncMutex::new(sender)),
            scope: fasync::Scope::new_with_name("driver_pager"),
        })
    }

    async fn register_layer(
        &self,
        size: u64,
        extents: &[FileExtent],
        raw_key: Option<&[u8]>,
    ) -> Result<(u64, zx::Vmo), Error> {
        let mut mapping_extents = Vec::with_capacity(extents.len());
        let mut current_offset = 0u64;
        for ext in extents {
            if ext.logical_offset() > current_offset {
                mapping_extents.push(Extent::try_new(current_offset..ext.logical_offset(), None)?);
            }
            mapping_extents
                .push(Extent::try_new(ext.logical_range(), Some(ext.device_range().start))?);
            current_offset = ext.logical_range().end;
        }
        let aligned_size = size.next_multiple_of(mapping::BLOCK_SIZE);
        if current_offset < aligned_size {
            mapping_extents.push(Extent::try_new(current_offset..aligned_size, None)?);
        }
        let data_extents = Extents::try_new(&mapping_extents, 0)?;
        let extent_count = data_extents.len() as u32;
        let encrypted = raw_key.is_some();
        let key_bytes_len = if encrypted { 32 } else { 0 };
        let allocation_size = (extent_count as usize * 8) + key_bytes_len;

        let (key, vmo) = self
            .mapper_session
            .create_vmo(size, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR)
            .await
            .context("FIDL error calling MapperSession.CreateVmo")?
            .map_err(zx::Status::err_from_raw)
            .context("MapperSession.CreateVmo returned error")?;

        if allocation_size > 0 {
            let mut sender = self.sender.lock().await;
            let mut payload = sender.reserve_payload(allocation_size).await?;
            let offset_in_vmo = payload.offset();

            let extent_bytes = extent_count as usize * 8;
            for (mut chunk, val) in payload
                .data()
                .subslice_mut(0..extent_bytes)
                .chunks_mut(8)
                .zip(Extents::encode_extents(&data_extents))
            {
                chunk.copy_from_slice(&val.to_le_bytes());
            }

            if let Some(k) = raw_key {
                payload.data().subslice_mut(extent_bytes..extent_bytes + 32).copy_from_slice(k);
            }

            let command = MappingCommand::Mappings {
                key,
                offset: offset_in_vmo as u32,
                stored_size: size,
                uncompressed_size: size,
                device_offset: 0,
                metadata_count: 0,
                extent_count,
                encrypted,
            };
            payload.commit(command.into()).await?;
        }

        Ok((key, vmo))
    }
}

#[async_trait]
impl DriverPager for DriverPagerImpl {
    async fn open_layer(
        &self,
        handle: &DataObjectHandle<ObjectStore>,
        unwrapped_key: Option<&UnwrappedKey>,
    ) -> Result<Option<Arc<dyn LayerObject>>, Error> {
        let size = handle.get_size();
        if size == 0 || handle.block_size() > BlockSize::SIZE_4KIB {
            return Ok(None);
        }
        let extents = handle.device_extents().await?;
        let (key, vmo) =
            self.register_layer(size, &extents, unwrapped_key.map(|k| k.as_slice())).await?;
        // SAFETY: The layer pager only supplies immutable persistent layer pages once and never
        // mutates them in place while the VMO is mapped.
        let mapped =
            unsafe { MappedVmo::new(vmo, size as usize) }.context("Failed to map layer VMO")?;
        Ok(Some(Arc::new(PagedLayerObject {
            device: handle.store().device().clone(),
            object_id: handle.object_id(),
            block_size: handle.block_size(),
            mapped,
            sender: self.sender.clone(),
            scope: self.scope.to_handle(),
            key,
            closed: AtomicBool::new(false),
        }) as Arc<dyn LayerObject>))
    }
}

#[cfg(any(test, feature = "testing"))]
mod test_pager {
    use super::*;
    use fxfs_crypto::FxfsCipher;

    struct TestLayerObject {
        device: Arc<dyn Device>,
        object_id: u64,
        block_size: BlockSize,
        mapped: MappedVmo,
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
    }

    /// Test-only `DriverPager` backed by copied `zx::Vmo`s for unit tests on non-mapper
    /// `FakeDevice`s.
    pub struct TestVmoDriverPager;

    impl TestVmoDriverPager {
        pub fn new() -> Arc<Self> {
            Arc::new(Self)
        }
    }

    #[async_trait]
    impl DriverPager for TestVmoDriverPager {
        async fn open_layer(
            &self,
            handle: &DataObjectHandle<ObjectStore>,
            unwrapped_key: Option<&UnwrappedKey>,
        ) -> Result<Option<Arc<dyn LayerObject>>, Error> {
            const CHUNK_SIZE: usize = 1024 * 1024;
            let size = handle.get_size();
            let vmo = zx::Vmo::create(size)?;
            vmo.set_content_size(&size)?;
            if size > 0 {
                let cipher = unwrapped_key.map(FxfsCipher::new);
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
            Ok(Some(Arc::new(TestLayerObject {
                device: handle.store().device().clone(),
                object_id: handle.object_id(),
                block_size: handle.block_size(),
                mapped,
            }) as Arc<dyn LayerObject>))
        }
    }
}

#[cfg(any(test, feature = "testing"))]
pub use test_pager::TestVmoDriverPager;

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use fxfs::filesystem::FxFilesystem;
    use fxfs::object_handle::WriteObjectHandle;
    use fxfs::object_store::HandleOptions;
    use fxfs::object_store::transaction::{Options, lock_keys};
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
            let (key, _vmo) = driver_pager
                .register_layer(large_len, &file_extents, None)
                .await
                .expect("register_layer failed");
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
                let cmd = MappingCommand::try_from(*cmd_raw).expect("try_from failed");

                let (offset, extent_count) = match cmd {
                    MappingCommand::Mappings {
                        key,
                        offset,
                        stored_size,
                        uncompressed_size,
                        device_offset,
                        metadata_count,
                        extent_count,
                        encrypted,
                    } => {
                        assert_eq!(key, 1);
                        assert_eq!(stored_size, large_len);
                        assert_eq!(uncompressed_size, large_len);
                        assert_eq!(device_offset, 0);
                        assert_eq!(metadata_count, 0);
                        assert_eq!(extent_count, 2);
                        assert!(!encrypted);
                        (offset, extent_count)
                    }
                    _ => panic!("Expected Mappings command"),
                };

                let buffer = cmd_raw.payload_slice(offset, extent_count * 8).to_vec();
                let expected_extents =
                    Extents::try_new([Extent::new(0..large_len, Some(start_dev))], 0).unwrap();
                let mut expected_payload = Vec::new();
                for val in Extents::encode_extents(&expected_extents) {
                    expected_payload.extend_from_slice(&val.to_le_bytes());
                }
                assert_eq!(buffer, expected_payload);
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
        let scope = fasync::Scope::new_with_name("test_paged_layer");
        let layer = PagedLayerObject {
            device,
            object_id: 42,
            block_size: BlockSize::SIZE_4KIB,
            // SAFETY: `vmo_dup` is only used to signal `USER_0`; the VMO contents are never
            // mutated after mapping.
            mapped: unsafe { MappedVmo::new(vmo, PAYLOAD_LEN) }.unwrap(),
            sender: Arc::new(AsyncMutex::new(sender)),
            scope: scope.to_handle(),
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

        let key_bytes = [0x5au8; 32];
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

            let unwrapped_key = UnwrappedKey::new(key_bytes.to_vec());
            let paged = driver_pager
                .open_layer(&handle, Some(&unwrapped_key))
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
                let cmd = MappingCommand::try_from(*cmd_raw).expect("try_from mappings failed");
                match cmd {
                    MappingCommand::Mappings {
                        key,
                        offset,
                        stored_size,
                        extent_count,
                        encrypted,
                        ..
                    } => {
                        assert_eq!(key, 7);
                        assert_eq!(stored_size, 4096);
                        assert_eq!(extent_count, 1);
                        assert!(encrypted);
                        let key_payload =
                            cmd_raw.payload_slice(offset + extent_count * 8, 32).to_vec();
                        assert_eq!(key_payload, key_bytes);
                    }
                    other => panic!("Expected Mappings command, got {other:?}"),
                }
                cmd_raw.pop().expect("pop mappings failed");

                let close_raw = receiver.peek().expect("peek close failed");
                let close_cmd = MappingCommand::try_from(*close_raw).expect("try_from close");
                assert!(matches!(close_cmd, MappingCommand::CloseBlob { key: 7 }));
                close_raw.pop().expect("pop close failed");
            })
            .await;

            // No extra CreateVmo calls should have been made for the size == 0 case.
            assert!(session_stream.next().await.is_none());
        };

        futures::join!(client_task, server_task);
    }
}
