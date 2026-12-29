// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use blackout_target::random_op::{LoadConfig, Op, generate_load_with_config};
use blackout_target::{Test, TestServer, find_partition, set_up_partition};
use block_client::{BlockClient as _, BufferSlice, MutableBufferSlice, RemoteBlockClient, VmoId};
use crypt_policy::Policy;
use fidl_fuchsia_fs_startup::{CheckOptions, CreateOptions, MountOptions};
use fidl_fuchsia_storage_block as fblock;
use fs_management::filesystem::{
    BlockConnector, Filesystem, ServingMultiVolumeFilesystem, ServingVolume,
};
use fs_management::{DATA_TYPE_GUID, Fvm};
use fuchsia_component::client::connect_to_protocol_at_dir_svc;
use futures::future::try_join;
use rand::rngs::StdRng;
use rand::seq::IteratorRandom as _;
use rand::{Rng, RngExt as _, SeedableRng as _};
use std::sync::Arc;
use zxcrypt_crypt::with_crypt_service;

const MINFS_VOLUME_NAME: &str = "minfs";
const SCRATCH_VOLUME_NAME: &str = "scratch";

/// Distinct type GUID for the concurrent fragmenting scratch volume.
const SCRATCH_TYPE_GUID: [u8; 16] = [
    0x7c, 0x3b, 0x91, 0x2d, 0x54, 0x8e, 0x4f, 0xa2, 0xb1, 0x09, 0x63, 0xd4, 0x18, 0xc7, 0xe5, 0x30,
];

/// Load configuration for the encrypted minfs volume.
///
/// Files reach up to 3 MiB (exceeding zxcrypt's 1 MiB staging buffer and minfs's 2 MiB dirty
/// writeback flush threshold, and ensuring contiguous extents past the 16 direct blocks exceed
/// 1 MiB). Four files bound peak live data to 12 MiB (~20 MiB including minfs fixed metadata,
/// CoW headroom, and pending unlinks), fitting comfortably inside the 32 MiB vim3 `factory`
/// partition alongside the scratch volume.
const MINFS_LOAD_CONFIG: LoadConfig = LoadConfig {
    num_files: 4,
    max_file_size: 3 * 1024 * 1024,
    max_write_size: 3 * 1024 * 1024,
    scan_interval: 20,
};

/// Client vslice 0 is allocated during encrypted volume creation; manage dynamic slices from 1.
const SCRATCH_VSLICE_START: u64 = 1;

/// Number of virtual slices managed by the concurrent scratch volume (2 MiB at 32 KiB slices).
const SCRATCH_POOL_SLICES: usize = 64;

/// Slices reserved for the scratch volume in FVM (zxcrypt header + vslice 0 + pool + spare).
const SCRATCH_RESERVED_SLICES: u64 = SCRATCH_POOL_SLICES as u64 + 4;

/// Minimum single I/O size (1 MiB, matching FVM zxcrypt's `BUFFER_SIZE`) that large encrypted I/O
/// operations on the scratch volume must strictly exceed.
const ZXCRYPT_BUFFER_SIZE: u64 = 1024 * 1024;

/// Seed salt separating the scratch volume RNG stream from the minfs load generator RNG stream.
const SCRATCH_SEED_SALT: u64 = 0x5f37_59df_9e37_79b9;

struct OpSampler;

impl blackout_target::random_op::OpSampler for OpSampler {
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> Op {
        match rng.random_range(0..100) {
            0..35 => Op::Write,
            35..50 => Op::Read,
            50..70 => Op::Truncate,
            70..90 => Op::Reopen,
            90..100 => Op::Replace,
            _ => unreachable!(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ScratchPhase {
    Grow,
    Shrink { remaining: usize },
}

/// Concurrent workload on a second encrypted FVM volume that continuously extends and shrinks
/// small slice runs (inducing physical slice fragmentation in FVM's first-fit allocator) and
/// issues >1 MiB encrypted block reads and writes across its own fragmented contiguous runs.
struct ScratchVolume {
    volume_proxy: fblock::BlockProxy,
    block_client: RemoteBlockClient,
    vmo: zx::Vmo,
    vmo_id: VmoId,
    slice_size: u64,
    min_large_io_slices: usize,
    allocated: [bool; SCRATCH_POOL_SLICES],
    phase: ScratchPhase,
    rng: StdRng,
    large_io_count: u64,
}

impl Drop for ScratchVolume {
    fn drop(&mut self) {
        // Disarm `VmoId`'s drop assertion if dropped before explicit `close` (for example, when
        // `try_join` cancels a sibling future).
        let _ = self.vmo_id.take().into_id();
    }
}

impl ScratchVolume {
    async fn new(
        exposed_dir: &fidl_fuchsia_io::DirectoryProxy,
        seed: u64,
        slice_size: u64,
    ) -> Result<Self> {
        ensure!(slice_size > 0, "FVM slice_size must be non-zero");
        let volume_proxy = connect_to_protocol_at_dir_svc::<fblock::BlockMarker>(exposed_dir)
            .context("connect scratch BlockProxy")?;
        let block_client = RemoteBlockClient::new(&volume_proxy)
            .await
            .context("create scratch RemoteBlockClient")?;

        let mut allocated = [false; SCRATCH_POOL_SLICES];
        let mut offset = 0usize;
        while offset < SCRATCH_POOL_SLICES {
            let start = SCRATCH_VSLICE_START + offset as u64;
            let (status, ranges, count) =
                volume_proxy.query_slices(&[start]).await.context("query_slices FIDL error")?;
            zx::ok(status).context("query_slices returned error")?;
            ensure!(count >= 1, "query_slices returned empty range");
            let range = ranges[0];
            let len = std::cmp::min(range.count as usize, SCRATCH_POOL_SLICES - offset);
            allocated[offset..offset + len].fill(range.allocated);
            offset += len;
        }

        let vmo_size = (SCRATCH_POOL_SLICES as u64)
            .checked_mul(slice_size)
            .context("scratch VMO size overflow")?;
        let min_large_io_slices = usize::try_from((ZXCRYPT_BUFFER_SIZE / slice_size) + 1)
            .context("slice count overflow")?;
        let vmo = zx::Vmo::create(vmo_size).context("create scratch VMO")?;
        // SAFETY: `vmo` is never mapped into our address space (we only access it via `zx::Vmo`
        // syscalls, so no Rust references alias its memory), and it is attached once for its
        // lifetime and dropped without reuse on error or cancellation.
        let vmo_id =
            unsafe { block_client.attach_vmo(&vmo) }.await.context("attach scratch VMO")?;

        Ok(Self {
            volume_proxy,
            block_client,
            vmo,
            vmo_id,
            slice_size,
            min_large_io_slices,
            allocated,
            phase: ScratchPhase::Grow,
            rng: StdRng::seed_from_u64(seed ^ SCRATCH_SEED_SALT),
            large_io_count: 0,
        })
    }

    fn choose_slot_run(
        &mut self,
        target_allocated: bool,
        max_run: usize,
    ) -> Option<(usize, usize)> {
        let slot = self
            .allocated
            .iter()
            .enumerate()
            .filter_map(|(idx, &is_alloc)| (is_alloc == target_allocated).then_some(idx))
            .choose(&mut self.rng)?;
        let max_contiguous = self.allocated[slot..]
            .iter()
            .take_while(|&&is_alloc| is_alloc == target_allocated)
            .count()
            .min(max_run);
        let count = self.rng.random_range(1..=max_contiguous);
        Some((slot, count))
    }

    fn longest_allocated_run(&self) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        let mut start = None;
        for (idx, &is_alloc) in self.allocated.iter().enumerate() {
            match (start, is_alloc) {
                (None, true) => start = Some(idx),
                (Some(s), false) => {
                    let len = idx - s;
                    if best.is_none_or(|(_, best_len)| len > best_len) {
                        best = Some((s, len));
                    }
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            let len = self.allocated.len() - s;
            if best.is_none_or(|(_, best_len)| len > best_len) {
                best = Some((s, len));
            }
        }
        best
    }

    async fn verify_large_io(&mut self) -> Result<()> {
        let Some((run_start, run_len)) = self.longest_allocated_run() else {
            return Ok(());
        };
        if run_len < self.min_large_io_slices {
            return Ok(());
        }
        let io_slices = self.rng.random_range(self.min_large_io_slices..=run_len);
        let start_slot = run_start + self.rng.random_range(0..=run_len - io_slices);
        let len = (io_slices as u64) * self.slice_size;
        let device_offset = (SCRATCH_VSLICE_START + start_slot as u64) * self.slice_size;

        let mut expected = vec![0u8; len as usize];
        self.rng.fill(expected.as_mut_slice());
        self.vmo.write(&expected, 0).context("write expected pattern to scratch VMO")?;

        log::debug!(
            "scratch: large encrypted write/read vslice {}..{} ({} bytes)",
            SCRATCH_VSLICE_START + start_slot as u64,
            SCRATCH_VSLICE_START + (start_slot + io_slices) as u64,
            len
        );
        self.block_client
            .write_at(
                BufferSlice::VmoId { vmo_id: &self.vmo_id, offset: 0, length: len },
                device_offset,
            )
            .await
            .context("scratch encrypted write_at failed")?;

        // Zero the VMO before reading back so stale data cannot mask a read failure.
        self.vmo.op_range(zx::VmoOp::ZERO, 0, len).context("zero scratch VMO")?;

        self.block_client
            .read_at(
                MutableBufferSlice::VmoId { vmo_id: &self.vmo_id, offset: 0, length: len },
                device_offset,
            )
            .await
            .context("scratch encrypted read_at failed")?;

        let mut actual = vec![0u8; len as usize];
        self.vmo.read(&mut actual, 0).context("read back scratch VMO")?;
        ensure!(
            actual == expected,
            "scratch encrypted readback mismatch at offset {device_offset}"
        );
        self.large_io_count += 1;
        Ok(())
    }

    async fn step(&mut self) -> Result<()> {
        match self.phase {
            ScratchPhase::Grow => {
                // Extend a small 1-2 slice run at a random free slot so physical slices interleave
                // with concurrent minfs extensions.
                let Some((slot, count)) = self.choose_slot_run(false, 2) else {
                    self.verify_large_io().await?;
                    self.phase = ScratchPhase::Shrink { remaining: SCRATCH_POOL_SLICES / 2 };
                    return Ok(());
                };
                let vslice = SCRATCH_VSLICE_START + slot as u64;
                let status = self
                    .volume_proxy
                    .extend(vslice, count as u64)
                    .await
                    .context("scratch extend FIDL error")?;
                zx::ok(status)
                    .with_context(|| format!("scratch extend({vslice}, {count}) failed"))?;
                self.allocated[slot..slot + count].fill(true);

                // Opportunistically exercise >1 MiB encrypted I/O once a long enough contiguous
                // virtual run forms.
                if self.rng.random_range(0..8) == 0 {
                    self.verify_large_io().await?;
                }
            }
            ScratchPhase::Shrink { remaining } => {
                // Punch small 1-2 slice holes at random positions to fragment subsequent
                // allocations in FVM's first-fit physical slice table.
                let Some((slot, count)) = self.choose_slot_run(true, remaining.min(2)) else {
                    self.phase = ScratchPhase::Grow;
                    return Ok(());
                };
                let vslice = SCRATCH_VSLICE_START + slot as u64;
                let status = self
                    .volume_proxy
                    .shrink(vslice, count as u64)
                    .await
                    .context("scratch shrink FIDL error")?;
                zx::ok(status)
                    .with_context(|| format!("scratch shrink({vslice}, {count}) failed"))?;
                self.allocated[slot..slot + count].fill(false);
                self.phase = if remaining == count {
                    ScratchPhase::Grow
                } else {
                    ScratchPhase::Shrink { remaining: remaining - count }
                };
            }
        }
        Ok(())
    }

    async fn run(&mut self) -> Result<()> {
        log::info!("starting concurrent scratch volume fragmentation load");
        loop {
            self.step().await?;
        }
    }

    #[cfg(test)]
    async fn close(self) -> Result<()> {
        let vmo_id = self.vmo_id.take();
        self.block_client.detach_vmo(vmo_id).await.context("detach scratch VMO")?;
        self.block_client.close().await.context("close scratch RemoteBlockClient")
    }
}

async fn setup_fvm(block_connector: Box<dyn BlockConnector>) -> Result<()> {
    let mut fvm = Filesystem::from_boxed_config(block_connector, Box::new(Fvm::default()));
    fvm.format().await.context("Failed to format FVM")?;
    let fs = fvm.serve_multi_volume().await.context("Failed to serve FVM")?;
    let minfs_vol = with_crypt_service(Policy::Null, |crypt| {
        fs.create_volume(
            MINFS_VOLUME_NAME,
            CreateOptions { type_guid: Some(DATA_TYPE_GUID), ..CreateOptions::default() },
            MountOptions {
                crypt: Some(crypt),
                uri: Some("#meta/minfs.cm".to_string()),
                ..MountOptions::default()
            },
        )
    })
    .await
    .context("Failed to create minfs volume")?;
    let scratch_vol = with_crypt_service(Policy::Null, |crypt| {
        fs.create_volume(
            SCRATCH_VOLUME_NAME,
            CreateOptions { type_guid: Some(SCRATCH_TYPE_GUID), ..CreateOptions::default() },
            MountOptions { crypt: Some(crypt), ..MountOptions::default() },
        )
    })
    .await
    .context("Failed to create scratch volume")?;
    // Raw FVM block volumes unmount when their exposed directory handles are dropped.
    drop(scratch_vol);
    minfs_vol.shutdown().await.context("Failed to shutdown minfs")?;
    fs.shutdown().await.context("Failed to shutdown")?;
    Ok(())
}

async fn open_fvm_volumes(
    block_connector: Box<dyn BlockConnector>,
) -> Result<(ServingMultiVolumeFilesystem, ServingVolume, ServingVolume, u64)> {
    let fvm = Filesystem::from_boxed_config(block_connector, Box::new(Fvm::default()));
    let fs = fvm.serve_multi_volume().await.context("Failed to serve FVM")?;
    let info = fs.get_info().await.context("Failed to query FVM volume manager info")?;
    ensure!(
        info.slice_count > SCRATCH_RESERVED_SLICES,
        "FVM partition too small ({} slices) to reserve {} slices for scratch volume",
        info.slice_count,
        SCRATCH_RESERVED_SLICES
    );

    let minfs = with_crypt_service(Policy::Null, |crypt| {
        fs.open_volume(
            MINFS_VOLUME_NAME,
            MountOptions {
                crypt: Some(crypt),
                uri: Some("#meta/minfs.cm".to_string()),
                ..MountOptions::default()
            },
        )
    })
    .await
    .context("Failed to open minfs volume")?;
    let scratch = with_crypt_service(Policy::Null, |crypt| {
        fs.open_volume(
            SCRATCH_VOLUME_NAME,
            MountOptions { crypt: Some(crypt), ..MountOptions::default() },
        )
    })
    .await
    .context("Failed to open scratch volume")?;

    // Partition slice budgets between minfs and scratch so neither volume can starve the other on
    // space-constrained partitions such as the 32 MiB vim3 factory partition.
    let minfs_slice_limit = info.slice_count - SCRATCH_RESERVED_SLICES;
    fs.set_byte_limit(MINFS_VOLUME_NAME, minfs_slice_limit * info.slice_size)
        .await
        .context("Failed to set minfs byte limit")?;
    fs.set_byte_limit(SCRATCH_VOLUME_NAME, SCRATCH_RESERVED_SLICES * info.slice_size)
        .await
        .context("Failed to set scratch byte limit")?;

    Ok((fs, minfs, scratch, info.slice_size))
}

async fn verify_fvm(block_connector: Box<dyn BlockConnector>) -> Result<()> {
    let fvm = Filesystem::from_boxed_config(block_connector, Box::new(Fvm::default()));
    let fs = fvm.serve_multi_volume().await.context("Failed to serve FVM for verification")?;
    with_crypt_service(Policy::Null, |crypt| {
        fs.check_volume(
            MINFS_VOLUME_NAME,
            CheckOptions {
                crypt: Some(crypt),
                uri: Some("#meta/minfs.cm".to_string()),
                ..Default::default()
            },
        )
    })
    .await
    .context("minfs check failed")?;

    // Verify the encrypted scratch volume still unseals and reports valid volume info.
    let scratch = with_crypt_service(Policy::Null, |crypt| {
        fs.open_volume(
            SCRATCH_VOLUME_NAME,
            MountOptions { crypt: Some(crypt), ..MountOptions::default() },
        )
    })
    .await
    .context("Failed to unseal scratch volume during verification")?;
    let volume_proxy = connect_to_protocol_at_dir_svc::<fblock::BlockMarker>(scratch.exposed_dir())
        .context("connect scratch BlockProxy for verification")?;
    let (status, manager_info, volume_info) =
        volume_proxy.get_volume_info().await.context("scratch get_volume_info FIDL error")?;
    zx::ok(status).context("scratch get_volume_info failed")?;
    ensure!(manager_info.is_some() && volume_info.is_some(), "missing scratch volume info");
    drop(volume_proxy);
    drop(scratch);

    fs.shutdown().await.context("Failed to shutdown FVM after verification")?;
    Ok(())
}

#[derive(Clone)]
struct FvmMinfsTest;

#[async_trait]
impl Test for FvmMinfsTest {
    async fn setup(
        self: Arc<Self>,
        device_label: String,
        _device_path: Option<String>,
        _seed: u64,
    ) -> Result<()> {
        log::info!(device_label:%; "setting up");
        let block_connector =
            set_up_partition(device_label).await.context("Failed to set up partition")?;
        setup_fvm(block_connector).await?;
        log::info!("setup complete");
        Ok(())
    }

    async fn test(
        self: Arc<Self>,
        device_label: String,
        _device_path: Option<String>,
        seed: u64,
    ) -> Result<()> {
        log::info!(device_label:%; "running load gen");
        let block_connector = find_partition(device_label).await.context("find partition")?;
        let (_fs, minfs, scratch, slice_size) = open_fvm_volumes(block_connector).await?;
        let mut scratch_vol = ScratchVolume::new(scratch.exposed_dir(), seed, slice_size).await?;

        let minfs_load =
            generate_load_with_config(seed, &OpSampler, minfs.root(), MINFS_LOAD_CONFIG);
        let scratch_load = scratch_vol.run();
        try_join(minfs_load, scratch_load).await?;
        Ok(())
    }

    async fn verify(
        self: Arc<Self>,
        device_label: String,
        _device_path: Option<String>,
        _seed: u64,
    ) -> Result<()> {
        log::info!(device_label:%; "verifying disk consistency");
        let block_connector = find_partition(device_label).await?;
        verify_fvm(block_connector).await?;
        log::info!("verification complete");
        Ok(())
    }
}

#[fuchsia::main(logging_tags = ["blackout", "fvm-minfs"])]
async fn main() -> Result<()> {
    let server = TestServer::new(FvmMinfsTest)?;
    server.serve().await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use blackout_target::random_op::LoadGenerator;
    use std::sync::atomic::{AtomicBool, Ordering};
    use test_vmo_backed_block_server::{VmoBackedServer, VmoBackedServerConnector};

    #[fuchsia::test]
    async fn fvm_minfs_large_io_and_fragmentation_on_32mib_disk() {
        // Match the 32 MiB vim3 `factory` partition size.
        const BLOCK_SIZE: u32 = 512;
        const BLOCK_COUNT: u64 = (32 * 1024 * 1024) / BLOCK_SIZE as u64;
        let server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[]).expect("create VmoBackedServer"),
        );

        setup_fvm(Box::new(VmoBackedServerConnector::new(server.clone())))
            .await
            .expect("setup_fvm failed");

        {
            let (fs, minfs, scratch, slice_size) =
                open_fvm_volumes(Box::new(VmoBackedServerConnector::new(server.clone())))
                    .await
                    .expect("open_fvm_volumes failed");
            let mut scratch_vol = ScratchVolume::new(scratch.exposed_dir(), 1337, slice_size)
                .await
                .expect("ScratchVolume::new failed");

            let minfs_done = AtomicBool::new(false);

            let minfs_fut = async {
                let mut generator =
                    LoadGenerator::new(1337, &OpSampler, minfs.root(), MINFS_LOAD_CONFIG)
                        .await
                        .context("create minfs LoadGenerator")?;
                for _ in 0..80 {
                    generator.step().await.context("minfs LoadGenerator::step")?;
                }
                generator.scan().await.context("final minfs scan")?;
                minfs_done.store(true, Ordering::Relaxed);
                Ok::<(), anyhow::Error>(())
            };

            let scratch_fut = async {
                // Keep extending/shrinking concurrently for the full duration of the minfs load
                // (and at least two full Grow -> >1 MiB encrypted I/O -> Shrink cycles).
                while !minfs_done.load(Ordering::Relaxed) || scratch_vol.large_io_count < 2 {
                    scratch_vol.step().await.context("ScratchVolume::step")?;
                }
                Ok::<(), anyhow::Error>(())
            };

            try_join(minfs_fut, scratch_fut).await.expect("concurrent FVM load failed");

            scratch_vol.close().await.expect("close scratch volume");
            drop(scratch);
            minfs.shutdown().await.expect("shutdown minfs");
            fs.shutdown().await.expect("shutdown FVM");
        }

        verify_fvm(Box::new(VmoBackedServerConnector::new(server.clone())))
            .await
            .expect("verify_fvm failed");
    }
}
