// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// This launches the binary specified in the arguments and takes the block device that is passed via
// the usual startup handle and makes it appear to the child process as an object that will work
// with POSIX I/O.  The object will exist in the child's namespace under /device/block.  At the time
// of writing, this is used to run the fsck-msdosfs and mkfs-msdosfs tools which use POSIX I/O to
// interact with block devices.

use anyhow::Error;
use block_client::{BlockClient as _, BufferSlice, MutableBufferSlice, RemoteBlockClient};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block as fblock;
use fuchsia_async as fasync;
use std::sync::Arc;
use vfs::directory::entry::{DirectoryEntry, EntryInfo, GetEntryInfo, OpenRequest};
use vfs::execution_scope::ExecutionScope;
use vfs::file::{FidlIoConnection, File, FileIo, FileLike, FileOptions, SyncMode};
use vfs::node::Node;
use vfs::{ObjectRequestRef, immutable_attributes, pseudo_directory};

struct BlockFile {
    block_client: RemoteBlockClient,
}

impl DirectoryEntry for BlockFile {
    fn open_entry(self: Arc<Self>, request: OpenRequest<'_>) -> Result<(), zx::Status> {
        request.open_file(self)
    }
}

impl GetEntryInfo for BlockFile {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(0, fio::DirentType::File)
    }
}

impl Node for BlockFile {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        let block_size = self.block_client.block_size();
        let block_count = self.block_client.block_count();
        let device_size = block_count.checked_mul(block_size.into()).unwrap();
        Ok(immutable_attributes!(
            requested_attributes,
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: fio::Operations::GET_ATTRIBUTES
                    | fio::Operations::UPDATE_ATTRIBUTES
                    | fio::Operations::READ_BYTES
                    | fio::Operations::WRITE_BYTES,
                content_size: device_size,
                storage_size: device_size,
            }
        ))
    }
}

impl File for BlockFile {
    fn writable(&self) -> bool {
        true
    }

    async fn open_file(&self, _options: &FileOptions) -> Result<(), zx::Status> {
        Ok(())
    }

    async fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn get_size(&self) -> Result<u64, zx::Status> {
        let block_size = self.block_client.block_size();
        let block_count = self.block_client.block_count();
        Ok(block_count.checked_mul(block_size.into()).unwrap())
    }

    async fn update_attributes(
        &self,
        _attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn sync(&self, _mode: SyncMode) -> Result<(), zx::Status> {
        self.block_client.flush().await
    }
}

impl FileIo for BlockFile {
    async fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<u64, zx::Status> {
        let () = self.block_client.read_at(MutableBufferSlice::Memory(buffer), offset).await?;
        Ok(buffer.len().try_into().unwrap())
    }

    async fn write_at(&self, offset: u64, content: &[u8]) -> Result<u64, zx::Status> {
        let () = self.block_client.write_at(BufferSlice::Memory(content), offset).await?;
        Ok(content.len().try_into().unwrap())
    }

    async fn append(&self, _content: &[u8]) -> Result<(u64, u64), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }
}

impl FileLike for BlockFile {
    fn open(
        self: Arc<Self>,
        scope: ExecutionScope,
        options: FileOptions,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        FidlIoConnection::create_sync(scope, self, options, object_request.take());
        Ok(())
    }
}

// This launches the binary specified in the arguments and takes a block device and makes it appear
// to the child process as an object that will work with POSIX I/O.  The object will exist in the
// child's namespace under /device/block.  At the time of writing, this is used to run the
// fsck-msdosfs and mkfs-msdosfs tools which use POSIX I/O to interact with block devices.
pub async fn run(
    block_proxy: fblock::BlockProxy,
    binary: &str,
    args: impl Iterator<Item = String>,
) -> Result<i64, Error> {
    let (client, server) = create_endpoints::<fio::DirectoryMarker>();

    let server_fut = {
        let block_client = RemoteBlockClient::new(block_proxy).await?;
        let dir = pseudo_directory! {
            "block" => Arc::new(BlockFile {
                block_client,
            }),
        };

        let scope = ExecutionScope::new();
        vfs::directory::serve_on(
            dir,
            fio::PERM_READABLE | fio::PERM_WRITABLE,
            scope.clone(),
            server,
        );
        async move { scope.wait().await }
    };

    let client_fut = {
        let mut builder = fdio::SpawnBuilder::new()
            .options(fdio::SpawnOptions::CLONE_ALL)
            .add_directory_to_namespace("/device", client)?
            .arg(binary)?;
        for arg in args {
            builder = builder.arg(arg)?;
        }
        builder = builder.arg("/device/block")?;
        let process = builder.spawn_from_path(binary, &fuchsia_runtime::job_default())?;

        async move {
            let _: zx::Signals =
                fasync::OnSignals::new(&process, zx::Signals::PROCESS_TERMINATED).await?;
            let info = process.info()?;
            Ok::<_, Error>(info.return_code)
        }
    };

    futures::future::join(server_fut, client_fut).await.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl::endpoints::create_proxy;
    use std::sync::atomic::{AtomicU32, Ordering};
    use test_vmo_backed_block_server::{
        InitialContents, Observer, VmoBackedServerOptions, WriteCache,
    };

    const BLOCK_SIZE: u32 = 512;
    const BLOCK_COUNT: u64 = 16;
    const DEVICE_SIZE: u64 = BLOCK_COUNT * BLOCK_SIZE as u64;
    const INITIAL_FILL: u8 = 0xa5;
    const WRITTEN_FILL: u8 = 0x5a;
    const TEST_CHILD_BIN: &str = "/pkg/bin/block_adapter_test_child";

    struct FlushObserver {
        flush_count: Arc<AtomicU32>,
    }

    impl Observer for FlushObserver {
        fn flush(&self, _writes: Option<&mut WriteCache>) {
            self.flush_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn start_block_server(
        scope: &fasync::Scope,
        initial_contents: InitialContents<'_>,
    ) -> (fblock::BlockProxy, Arc<AtomicU32>) {
        let flush_count = Arc::new(AtomicU32::new(0));
        let server = Arc::new(
            VmoBackedServerOptions {
                block_size: BLOCK_SIZE,
                initial_contents,
                observer: Some(Box::new(FlushObserver { flush_count: flush_count.clone() })),
                ..Default::default()
            }
            .build()
            .expect("VmoBackedServer build failed"),
        );
        let (proxy, server_end) = create_proxy::<fblock::BlockMarker>();
        let _ = scope.spawn(async move {
            let _ = server.serve(server_end.into_stream()).await;
        });
        (proxy, flush_count)
    }

    async fn make_block_file(
        scope: &fasync::Scope,
        initial_contents: InitialContents<'_>,
    ) -> (Arc<BlockFile>, Arc<AtomicU32>) {
        let (proxy, flush_count) = start_block_server(scope, initial_contents);
        let block_client =
            RemoteBlockClient::new(proxy).await.expect("RemoteBlockClient::new failed");
        (Arc::new(BlockFile { block_client }), flush_count)
    }

    #[fuchsia::test]
    async fn block_file_read_and_write_at() {
        let scope = fasync::Scope::new();
        let initial_block = [INITIAL_FILL; BLOCK_SIZE as usize];
        let (block_file, _flush_count) = make_block_file(
            &scope,
            InitialContents::FromCapacityAndBuffer(BLOCK_COUNT, &initial_block),
        )
        .await;

        assert!(block_file.writable());
        assert_eq!(block_file.entry_info(), EntryInfo::new(0, fio::DirentType::File));
        assert_eq!(block_file.get_size().await, Ok(DEVICE_SIZE));

        let mut read_buf = [0u8; BLOCK_SIZE as usize];
        assert_eq!(block_file.read_at(0, &mut read_buf).await, Ok(u64::from(BLOCK_SIZE)));
        assert_eq!(read_buf, initial_block);

        let write_offset = 2 * u64::from(BLOCK_SIZE);
        let write_len = 2 * BLOCK_SIZE as usize;
        let write_buf: Vec<u8> = (0..write_len).map(|i| (i % 251) as u8).collect();
        assert_eq!(block_file.write_at(write_offset, &write_buf).await, Ok(write_buf.len() as u64));

        let mut read_back = vec![0u8; write_len];
        assert_eq!(
            block_file.read_at(write_offset, &mut read_back).await,
            Ok(read_back.len() as u64)
        );
        assert_eq!(read_back, write_buf);

        // Unwritten adjacent block remains zero-filled.
        let mut adjacent_buf = [0xffu8; BLOCK_SIZE as usize];
        assert_eq!(
            block_file.read_at(u64::from(BLOCK_SIZE), &mut adjacent_buf).await,
            Ok(u64::from(BLOCK_SIZE))
        );
        assert_eq!(adjacent_buf, [0u8; BLOCK_SIZE as usize]);
    }

    #[fuchsia::test]
    async fn block_file_large_read_and_write_at() {
        // Larger than RemoteBlockClient's 64 KiB TEMP_VMO_SIZE to cover multi-chunk transfers.
        const LARGE_BLOCK_COUNT: u64 = 144;
        const TRANSFER_BYTES: usize = 70 * 1024;

        let scope = fasync::Scope::new();
        let (block_file, _flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(LARGE_BLOCK_COUNT)).await;

        let payload: Vec<u8> = (0..TRANSFER_BYTES).map(|i| (i % 253) as u8).collect();
        let offset = u64::from(BLOCK_SIZE);
        assert_eq!(block_file.write_at(offset, &payload).await, Ok(TRANSFER_BYTES as u64));

        let mut read_back = vec![0u8; TRANSFER_BYTES];
        assert_eq!(block_file.read_at(offset, &mut read_back).await, Ok(TRANSFER_BYTES as u64));
        assert_eq!(read_back, payload);
    }

    #[fuchsia::test]
    async fn block_file_read_write_errors() {
        let scope = fasync::Scope::new();
        let (block_file, _flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(BLOCK_COUNT)).await;

        // Unaligned offset.
        let mut aligned_buf = [0u8; BLOCK_SIZE as usize];
        assert_eq!(block_file.read_at(1, &mut aligned_buf).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(block_file.write_at(1, &aligned_buf).await, Err(zx::Status::INVALID_ARGS));

        // Unaligned buffer length.
        let mut unaligned_buf = [0u8; 100];
        assert_eq!(block_file.read_at(0, &mut unaligned_buf).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(block_file.write_at(0, &unaligned_buf).await, Err(zx::Status::INVALID_ARGS));

        // Offset at end of device.
        assert_eq!(
            block_file.read_at(DEVICE_SIZE, &mut aligned_buf).await,
            Err(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(
            block_file.write_at(DEVICE_SIZE, &aligned_buf).await,
            Err(zx::Status::OUT_OF_RANGE)
        );

        // Range extending past end of device.
        let mut two_blocks = [0u8; 2 * BLOCK_SIZE as usize];
        assert_eq!(
            block_file.read_at(DEVICE_SIZE - u64::from(BLOCK_SIZE), &mut two_blocks).await,
            Err(zx::Status::OUT_OF_RANGE)
        );
        assert_eq!(
            block_file.write_at(DEVICE_SIZE - u64::from(BLOCK_SIZE), &two_blocks).await,
            Err(zx::Status::OUT_OF_RANGE)
        );
    }

    #[fuchsia::test]
    async fn block_file_sync_flushes_device() {
        let scope = fasync::Scope::new();
        let (block_file, flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(BLOCK_COUNT)).await;

        assert_eq!(flush_count.load(Ordering::Relaxed), 0);
        assert_eq!(block_file.sync(SyncMode::Normal).await, Ok(()));
        assert_eq!(flush_count.load(Ordering::Relaxed), 1);
        assert_eq!(block_file.sync(SyncMode::PreClose).await, Ok(()));
        assert_eq!(flush_count.load(Ordering::Relaxed), 2);
    }

    #[fuchsia::test]
    async fn block_file_get_attributes() {
        let scope = fasync::Scope::new();
        let (block_file, _flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(BLOCK_COUNT)).await;

        let all_attrs = block_file
            .get_attributes(fio::NodeAttributesQuery::all())
            .await
            .expect("get_attributes(all) failed");
        assert_eq!(
            all_attrs,
            immutable_attributes!(
                fio::NodeAttributesQuery::all(),
                Immutable {
                    protocols: fio::NodeProtocolKinds::FILE,
                    abilities: fio::Operations::GET_ATTRIBUTES
                        | fio::Operations::UPDATE_ATTRIBUTES
                        | fio::Operations::READ_BYTES
                        | fio::Operations::WRITE_BYTES,
                    content_size: DEVICE_SIZE,
                    storage_size: DEVICE_SIZE,
                }
            )
        );

        let partial_query =
            fio::NodeAttributesQuery::CONTENT_SIZE | fio::NodeAttributesQuery::PROTOCOLS;
        let partial_attrs =
            block_file.get_attributes(partial_query).await.expect("get_attributes(partial) failed");
        assert_eq!(
            partial_attrs,
            immutable_attributes!(
                partial_query,
                Immutable {
                    protocols: fio::NodeProtocolKinds::FILE,
                    abilities: fio::Operations::GET_ATTRIBUTES
                        | fio::Operations::UPDATE_ATTRIBUTES
                        | fio::Operations::READ_BYTES
                        | fio::Operations::WRITE_BYTES,
                    content_size: DEVICE_SIZE,
                    storage_size: DEVICE_SIZE,
                }
            )
        );
    }

    #[fuchsia::test]
    async fn block_file_unsupported_operations() {
        let scope = fasync::Scope::new();
        let (block_file, _flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(BLOCK_COUNT)).await;

        assert_eq!(block_file.open_file(&FileOptions::default()).await, Ok(()));
        assert_eq!(block_file.truncate(0).await, Err(zx::Status::NOT_SUPPORTED));
        assert_eq!(
            block_file.truncate(u64::from(BLOCK_SIZE)).await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            block_file.update_attributes(fio::MutableNodeAttributes::default()).await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            block_file.append(&[0u8; BLOCK_SIZE as usize]).await,
            Err(zx::Status::NOT_SUPPORTED)
        );
    }

    #[fuchsia::test]
    async fn pseudo_directory_serves_block_file_fidl() {
        let scope = fasync::Scope::new();
        let (block_file, flush_count) =
            make_block_file(&scope, InitialContents::FromCapacity(BLOCK_COUNT)).await;

        let dir = pseudo_directory! {
            "block" => block_file,
        };
        let vfs_scope = ExecutionScope::new();
        let dir_proxy =
            vfs::directory::serve(dir, vfs_scope.clone(), fio::PERM_READABLE | fio::PERM_WRITABLE);

        let (file_proxy, file_server) = create_proxy::<fio::FileMarker>();
        dir_proxy
            .open(
                "block",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                &Default::default(),
                file_server.into_channel(),
            )
            .expect("dir open failed");

        let payload = [WRITTEN_FILL; BLOCK_SIZE as usize];
        let written = file_proxy
            .write_at(&payload, u64::from(BLOCK_SIZE))
            .await
            .expect("FIDL write_at failed")
            .map_err(zx::Status::err_from_raw)
            .expect("write_at returned status error");
        assert_eq!(written, u64::from(BLOCK_SIZE));

        let read_back = file_proxy
            .read_at(u64::from(BLOCK_SIZE), u64::from(BLOCK_SIZE))
            .await
            .expect("FIDL read_at failed")
            .map_err(zx::Status::err_from_raw)
            .expect("read_at returned status error");
        assert_eq!(read_back, payload);

        let end_offset = file_proxy
            .seek(fio::SeekOrigin::End, 0)
            .await
            .expect("FIDL seek failed")
            .map_err(zx::Status::err_from_raw)
            .expect("seek returned status error");
        assert_eq!(end_offset, DEVICE_SIZE);

        file_proxy
            .sync()
            .await
            .expect("FIDL sync failed")
            .map_err(zx::Status::err_from_raw)
            .expect("sync returned status error");
        assert_eq!(flush_count.load(Ordering::Relaxed), 1);

        let (_, immutable_attrs) = file_proxy
            .get_attributes(fio::NodeAttributesQuery::all())
            .await
            .expect("FIDL get_attributes failed")
            .map_err(zx::Status::err_from_raw)
            .expect("get_attributes returned status error");
        assert_eq!(immutable_attrs.content_size, Some(DEVICE_SIZE));
        assert_eq!(immutable_attrs.storage_size, Some(DEVICE_SIZE));
        assert_eq!(immutable_attrs.protocols, Some(fio::NodeProtocolKinds::FILE));

        assert_eq!(
            file_proxy
                .resize(0)
                .await
                .expect("FIDL resize failed")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            file_proxy
                .update_attributes(&fio::MutableNodeAttributes::default())
                .await
                .expect("FIDL update_attributes failed")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            file_proxy
                .get_backing_memory(fio::VmoFlags::READ)
                .await
                .expect("FIDL get_backing_memory failed")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );

        // Opening with FILE_APPEND triggers FileIo::append on write(), which is unsupported.
        let (append_proxy, append_server) = create_proxy::<fio::FileMarker>();
        dir_proxy
            .open(
                "block",
                fio::PERM_WRITABLE | fio::Flags::FILE_APPEND,
                &Default::default(),
                append_server.into_channel(),
            )
            .expect("dir open append failed");
        assert_eq!(
            append_proxy
                .write(&payload)
                .await
                .expect("FIDL append write failed")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );

        // Executable permission is rejected because BlockFile is not executable.
        let (exec_proxy, exec_server) = create_proxy::<fio::FileMarker>();
        dir_proxy
            .open("block", fio::PERM_EXECUTABLE, &Default::default(), exec_server.into_channel())
            .expect("dir open exec failed");
        assert_matches!(
            exec_proxy.query().await,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if epitaph == zx::Status::ACCESS_DENIED
        );

        file_proxy
            .close()
            .await
            .expect("FIDL close failed")
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        append_proxy
            .close()
            .await
            .expect("FIDL close append failed")
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        drop(dir_proxy);
        vfs_scope.wait().await;
    }

    #[fuchsia::test]
    async fn run_spawns_child_and_serves_block_device() {
        let scope = fasync::Scope::new();
        let vmo = zx::Vmo::create(DEVICE_SIZE).expect("Vmo::create failed");
        vmo.write(&[INITIAL_FILL; BLOCK_SIZE as usize], 0).expect("Vmo::write failed");
        let vmo_for_server =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed");

        let (proxy, flush_count) =
            start_block_server(&scope, InitialContents::FromVmo(vmo_for_server));
        let exit_code = run(
            proxy,
            TEST_CHILD_BIN,
            ["--verify-io".to_string(), "extra-arg".to_string()].into_iter(),
        )
        .await
        .expect("block_adapter::run failed");
        assert_eq!(exit_code, 0);

        let written_back: Vec<u8> =
            vmo.read_to_vec(2 * u64::from(BLOCK_SIZE), u64::from(BLOCK_SIZE)).expect("Vmo::read");
        assert_eq!(written_back, vec![WRITTEN_FILL; BLOCK_SIZE as usize]);
        assert!(flush_count.load(Ordering::Relaxed) >= 1);
    }

    #[fuchsia::test]
    async fn run_forwards_nonzero_exit_code() {
        let scope = fasync::Scope::new();
        let (proxy, _flush_count) =
            start_block_server(&scope, InitialContents::FromCapacity(BLOCK_COUNT));
        let exit_code =
            run(proxy, TEST_CHILD_BIN, ["--exit-code".to_string(), "7".to_string()].into_iter())
                .await
                .expect("block_adapter::run failed");
        assert_eq!(exit_code, 7);
    }

    #[fuchsia::test]
    async fn run_fails_on_missing_binary() {
        let scope = fasync::Scope::new();
        let (proxy, _flush_count) =
            start_block_server(&scope, InitialContents::FromCapacity(BLOCK_COUNT));
        let result = run(proxy, "/pkg/bin/nonexistent_binary", std::iter::empty()).await;
        assert!(result.is_err());
    }

    #[fuchsia::test]
    async fn run_fails_on_closed_block_proxy() {
        let (proxy, server_end) = create_proxy::<fblock::BlockMarker>();
        drop(server_end);
        let result = run(proxy, TEST_CHILD_BIN, std::iter::empty()).await;
        assert!(result.is_err());
    }
}
