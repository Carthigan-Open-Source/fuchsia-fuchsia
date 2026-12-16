// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error};
use fidl::endpoints::{ClientEnd, create_proxy};
use fidl_fuchsia_fs_startup::{CreateOptions, MountOptions};
use fidl_fuchsia_fxfs::{CryptManagementMarker, CryptMarker, KeyPurpose};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block as fblock;
use fidl_fuchsia_storage_partitions as fpartitions;
use fs_management::filesystem::{
    BlockConnector, Filesystem as FsManagementFilesystem, ServingMultiVolumeFilesystem,
};
use fuchsia_async as fasync;
use fuchsia_component::client::{
    Service, connect_channel_to_protocol, connect_to_protocol, connect_to_protocol_at_dir_root,
};
use fuchsia_runtime::vmar_root_self;
use fuchsia_sync::Mutex;
use std::collections::BTreeSet;
use std::sync::Arc;
use test_vmo_backed_block_server::{
    InitialContents, Observer, VmoBackedServer, VmoBackedServerConnector, VmoBackedServerOptions,
    WriteAction, WriteOptions,
};

pub const BLOCK_SIZE: u64 = 4096;
pub const DISK_SIZE: u64 = 64 * 1024 * 1024;
pub const GPT_PARTITION_START_BLOCK: u64 = 4;
// Space reserved at the end of the disk for the backup GPT partition entries + header.
const BACKUP_GPT_RESERVED_BLOCKS: u64 = 12;

/// Tracks physical block reads and writes observed on the underlying [`VmoBackedServer`].
pub struct BlockTracker {
    reads: Mutex<BTreeSet<u64>>,
    writes: Mutex<Vec<u64>>,
}

impl BlockTracker {
    pub fn new() -> Self {
        Self { reads: Mutex::new(BTreeSet::new()), writes: Mutex::new(Vec::new()) }
    }

    pub fn clear_reads(&self) {
        self.reads.lock().clear();
    }

    pub fn take_reads(&self) -> BTreeSet<u64> {
        std::mem::take(&mut *self.reads.lock())
    }

    pub fn clear_writes(&self) {
        self.writes.lock().clear();
    }

    pub fn take_writes(&self) -> Vec<u64> {
        std::mem::take(&mut *self.writes.lock())
    }
}

struct TrackerObserver(Arc<BlockTracker>);

impl Observer for TrackerObserver {
    fn read(
        &self,
        device_block_offset: u64,
        block_count: u32,
        _vmo: &Arc<zx::Vmo>,
        _vmo_offset: u64,
    ) {
        let mut reads = self.0.reads.lock();
        for block in device_block_offset..device_block_offset + block_count as u64 {
            reads.insert(block);
        }
    }

    fn write(
        &self,
        device_block_offset: u64,
        block_count: u32,
        _vmo: &Arc<zx::Vmo>,
        _vmo_offset: u64,
        _opts: WriteOptions,
    ) -> WriteAction {
        let mut writes = self.0.writes.lock();
        for block in device_block_offset..device_block_offset + block_count as u64 {
            writes.push(block);
        }
        WriteAction::Write
    }
}

/// Configures whether `fuchsia.storage.block.Mapper` is enabled on a direct [`TestDisk`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MapperMode {
    Enabled,
    Disabled,
}

enum DiskBackend {
    Gpt { gpt: ServingMultiVolumeFilesystem, partition: Arc<fpartitions::PartitionServiceProxy> },
    Direct(Arc<VmoBackedServerConnector>),
}

/// Manages a simulated block disk backed by a `zx::Vmo` and `VmoBackedServer`, optionally fronted
/// by the production GPT component (`#meta/gpt2.cm`).
pub struct TestDisk {
    vmo: zx::Vmo,
    tracker: Arc<BlockTracker>,
    _server: Arc<VmoBackedServer>,
    backend: DiskBackend,
}

impl TestDisk {
    /// Creates a 64 MiB VMO-backed disk fronted by `#meta/gpt2.cm` with a single partition starting
    /// at [`GPT_PARTITION_START_BLOCK`].
    pub async fn new_with_gpt() -> Result<Self, Error> {
        let vmo = zx::Vmo::create(DISK_SIZE).context("Failed to create disk VMO")?;
        let tracker = Arc::new(BlockTracker::new());
        let server = Arc::new(
            VmoBackedServerOptions {
                block_size: BLOCK_SIZE as u32,
                initial_contents: InitialContents::FromVmo(
                    vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
                ),
                observer: Some(Box::new(TrackerObserver(tracker.clone()))),
                ..Default::default()
            }
            .build()
            .context("Failed to create VmoBackedServer")?,
        );

        let gpt_fs = FsManagementFilesystem::new(
            VmoBackedServerConnector::new(server.clone()),
            fs_management::Gpt { ..fs_management::Gpt::dynamic_child() },
        );
        let gpt = gpt_fs.serve_multi_volume().await.context("Failed to start GPT component")?;
        let partitions_admin =
            connect_to_protocol_at_dir_root::<fpartitions::PartitionsAdminMarker>(
                gpt.exposed_dir(),
            )
            .context("Failed to connect to PartitionsAdmin")?;

        let total_blocks = DISK_SIZE / BLOCK_SIZE;
        let num_blocks = total_blocks - GPT_PARTITION_START_BLOCK - BACKUP_GPT_RESERVED_BLOCKS;
        let partitions = vec![fpartitions::PartitionEntry {
            name: fs_management::format::constants::FVM_PARTITION_LABEL.to_string(),
            type_guid: fblock::Guid { value: fs_management::FVM_TYPE_GUID },
            instance_guid: fblock::Guid { value: [1u8; 16] },
            start_block: GPT_PARTITION_START_BLOCK,
            num_blocks,
            flags: 0,
        }];
        partitions_admin
            .reset_partition_table(&partitions)
            .await
            .context("FIDL error on reset_partition_table")?
            .map_err(zx::Status::err_from_raw)
            .context("reset_partition_table failed")?;

        let service =
            Service::open_from_dir(gpt.exposed_dir(), fpartitions::PartitionServiceMarker)
                .context("Failed to open PartitionService from GPT")?;
        let partition = Arc::new(
            service
                .enumerate()
                .await
                .context("Failed to enumerate GPT partitions")?
                .into_iter()
                .next()
                .context("Expected one GPT partition")?,
        );

        Ok(Self { vmo, tracker, _server: server, backend: DiskBackend::Gpt { gpt, partition } })
    }

    /// Creates a direct VMO-backed disk (without GPT) over `vmo` with the given [`MapperMode`].
    pub fn new_direct(vmo: zx::Vmo, mapper_mode: MapperMode) -> Result<Self, Error> {
        let tracker = Arc::new(BlockTracker::new());
        let server = Arc::new(
            VmoBackedServerOptions {
                block_size: BLOCK_SIZE as u32,
                initial_contents: InitialContents::FromVmo(
                    vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
                ),
                observer: Some(Box::new(TrackerObserver(tracker.clone()))),
                disable_mapper: mapper_mode == MapperMode::Disabled,
                ..Default::default()
            }
            .build()
            .context("Failed to create direct VmoBackedServer")?,
        );
        let connector = Arc::new(VmoBackedServerConnector::new(server.clone()));
        Ok(Self { vmo, tracker, _server: server, backend: DiskBackend::Direct(connector) })
    }

    pub fn tracker(&self) -> &Arc<BlockTracker> {
        &self.tracker
    }

    pub fn connect_block(&self) -> Result<fblock::BlockProxy, Error> {
        let (proxy, server_end) = create_proxy::<fblock::BlockMarker>();
        match &self.backend {
            DiskBackend::Gpt { partition, .. } => {
                partition.connect_channel_to_block(server_end)?;
            }
            DiskBackend::Direct(connector) => {
                connector.connect_channel_to_block(server_end)?;
            }
        }
        Ok(proxy)
    }

    pub fn connect_mapper(&self) -> Result<fblock::MapperProxy, Error> {
        match &self.backend {
            DiskBackend::Gpt { partition, .. } => Ok(partition.connect_to_mapper()?),
            DiskBackend::Direct(_) => anyhow::bail!("TestDisk was not created with GPT partition"),
        }
    }

    fn fxfs(&self, config: fs_management::Fxfs) -> FsManagementFilesystem {
        match &self.backend {
            DiskBackend::Gpt { partition, .. } => {
                FsManagementFilesystem::new(partition.clone(), config)
            }
            DiskBackend::Direct(connector) => {
                FsManagementFilesystem::new(connector.clone(), config)
            }
        }
    }

    pub async fn format_fxfs(&self) -> Result<(), Error> {
        let mut fs = self.fxfs(fs_management::Fxfs::default());
        fs.format().await.context("Failed to format Fxfs")?;
        Ok(())
    }

    pub async fn serve_fxfs(
        &self,
        allow_type3_blobs: bool,
    ) -> Result<ServingMultiVolumeFilesystem, Error> {
        let fs = self.fxfs(fs_management::Fxfs { allow_type3_blobs, ..Default::default() });
        fs.serve_multi_volume().await.context("Failed to serve Fxfs")
    }

    pub fn read_block(&self, block_index: u64) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0u8; BLOCK_SIZE as usize];
        self.vmo.read(&mut buf, block_index * BLOCK_SIZE).context("Failed to read disk block")?;
        Ok(buf)
    }

    pub fn read_byte(&self, byte_offset: u64) -> Result<u8, Error> {
        let mut byte = [0u8; 1];
        self.vmo.read(&mut byte, byte_offset).context("Failed to read disk byte")?;
        Ok(byte[0])
    }

    pub fn write_byte(&self, byte_offset: u64, value: u8) -> Result<(), Error> {
        self.vmo.write(&[value], byte_offset).context("Failed to write disk byte")?;
        Ok(())
    }

    /// Flips all bits of the byte at `byte_offset` in the backing disk VMO and returns the
    /// original byte value so callers can later restore it via [`Self::write_byte`].
    pub fn flip_byte(&self, byte_offset: u64) -> Result<u8, Error> {
        let original = self.read_byte(byte_offset)?;
        self.write_byte(byte_offset, original ^ 0xff)?;
        Ok(original)
    }

    pub async fn shutdown(self) -> Result<(), Error> {
        if let DiskBackend::Gpt { gpt, partition } = self.backend {
            drop(partition);
            gpt.shutdown().await.context("Failed to shutdown GPT")?;
        }
        Ok(())
    }
}

/// Initializes `#fxfs-crypt` wrapping keys once per test process and returns a fresh `Crypt`
/// client.
pub async fn connect_crypt() -> Result<ClientEnd<CryptMarker>, Error> {
    static INIT: futures::lock::Mutex<bool> = futures::lock::Mutex::new(false);
    let mut initialized = INIT.lock().await;
    if !*initialized {
        let crypt_management = connect_to_protocol::<CryptManagementMarker>()
            .context("Failed to connect to CryptManagement")?;
        let data_key = [0x11u8; 32];
        let metadata_key = [0x22u8; 32];
        for (id, key, purpose) in
            [(0u128, data_key, KeyPurpose::Data), (1u128, metadata_key, KeyPurpose::Metadata)]
        {
            match crypt_management
                .add_wrapping_key(&id.to_le_bytes(), &key)
                .await
                .context("FIDL error on add_wrapping_key")?
                .map_err(zx::Status::err_from_raw)
            {
                Ok(()) | Err(zx::Status::ALREADY_EXISTS) => {}
                Err(status) => {
                    anyhow::bail!("add_wrapping_key({id}) failed: {status}");
                }
            }
            crypt_management
                .set_active_key(purpose, &id.to_le_bytes())
                .await
                .context("FIDL error on set_active_key")?
                .map_err(zx::Status::err_from_raw)
                .context("set_active_key failed")?;
        }
        *initialized = true;
    }

    let (client, server) = fidl::endpoints::create_endpoints::<CryptMarker>();
    connect_channel_to_protocol::<CryptMarker>(server.into_channel())
        .context("Failed to connect to Crypt")?;
    Ok(client)
}

/// Reads `len` bytes from `vmo` at `offset` on a blocking thread so pager faults never starve the
/// async executor.
pub async fn read_vmo_unblocked(
    vmo: zx::Vmo,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, zx::Status> {
    fasync::unblock(move || {
        let mut buf = vec![0u8; len];
        vmo.read(&mut buf, offset)?;
        Ok(buf)
    })
    .await
}

/// Maps `vmo` into the root VMAR and verifies its contents equal `expected`.
///
/// Only call on uncorrupted happy-path VMOs; faulting a corrupted paged VMO through a mapping
/// raises a fatal page fault exception.
pub async fn verify_vmo_mmap_eq(vmo: &zx::Vmo, expected: &[u8]) -> Result<(), Error> {
    if expected.is_empty() {
        return Ok(());
    }
    let vmo = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
    let expected = expected.to_vec();
    fasync::unblock(move || {
        let len = expected.len();
        let addr = vmar_root_self()
            .map(0, &vmo, 0, len, zx::VmarFlags::PERM_READ)
            .context("vmar map failed")?;
        // SAFETY: `addr` is mapped read-only for `len` bytes until the `unmap` call below.
        // Callers only pass immutable verified/blob VMOs, so no concurrent writes occur via another
        // handle while `slice` is live. (`vmo.read` is avoided so this exercises mapped-memory page
        // faults.)
        let slice = unsafe { std::slice::from_raw_parts(addr as *const u8, len) };
        let matches = slice == expected.as_slice();
        // SAFETY: `addr..addr + len` was mapped above, `slice` is no longer used, and it is
        // unmapped once.
        unsafe {
            let _ = vmar_root_self().unmap(addr, len);
        }
        anyhow::ensure!(matches, "mmap readback mismatch");
        Ok(())
    })
    .await
}

/// Persists a `JournalRecord::DidFlushDevice` barrier into the Fxfs journal so subsequent cold
/// mounts do not roll back recently written extents during journal `DataChecksums` replay when a
/// test intentionally corrupts them offline.
pub async fn persist_journal_flush_barrier(
    serving: &ServingMultiVolumeFilesystem,
    volume_root: &fio::DirectoryProxy,
) -> Result<(), Error> {
    volume_root
        .sync()
        .await
        .context("FIDL error on journal flush barrier sync")?
        .map_err(zx::Status::err_from_raw)
        .context("Journal flush barrier sync failed")?;
    let _barrier_vol = serving
        .create_volume("flush_barrier", CreateOptions::default(), MountOptions::default())
        .await
        .context("Failed to create journal flush barrier volume")?;
    Ok(())
}
