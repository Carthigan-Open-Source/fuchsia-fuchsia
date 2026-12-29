// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::block_cache::BlockCache;
use crate::checkpoint::*;
use crate::crypto;
use crate::dir::{DentryBlock, DirEntry};
use crate::inode::{self, Inode};
use crate::nat::{Nat, NatJournal, RawNatEntry, SummaryBlock};
use crate::superblock::{
    BLOCK_SIZE, BLOCKS_PER_SEGMENT, F2FS_MAGIC, SUPERBLOCK_BACKUP_OFFSET, SUPERBLOCK_OFFSET,
    SuperBlock, f2fs_crc32,
};
use anyhow::{Error, anyhow, bail, ensure};
use async_trait::async_trait;
use fscrypt::MAX_SYMLINK_LEN;
use fscrypt::proxy_filename::ProxyFilename;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use storage_device::Device;
use storage_device::buffer::Buffer;
use zerocopy::FromBytes;

// On-disk F2FS block address sentinels (from Linux `include/linux/f2fs_fs.h`).
// `NULL_ADDR` indicates a zero page (when used as block_addr) or end of list (when used as nid),
// `COMPRESS_ADDR` marks slot 0 of a compressed cluster (slots 1..=k hold compressed blocks),
// and `NEW_ADDR` indicates a preallocated page that has not been written on disk yet.
pub const NULL_ADDR: u32 = 0;
pub const COMPRESS_ADDR: u32 = 0xffff_fffe;
pub const NEW_ADDR: u32 = 0xffffffff;

/// Decoded on-disk F2FS block address from an inode or direct node table.
///
/// Maps the sentinel constants defined by the F2FS on-disk format (`NULL_ADDR`, `NEW_ADDR`, and
/// `COMPRESS_ADDR`) into explicit variants.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BlockAddr {
    /// Sparse or preallocated-unwritten zero block (`NULL_ADDR` or `NEW_ADDR`).
    Unallocated,
    /// Slot-0 marker for a compressed cluster (`COMPRESS_ADDR`).
    Compressed,
    /// Allocated physical block address on disk.
    Block(u32),
}

impl From<u32> for BlockAddr {
    fn from(raw: u32) -> Self {
        match raw {
            NULL_ADDR | NEW_ADDR => Self::Unallocated,
            COMPRESS_ADDR => Self::Compressed,
            addr => Self::Block(addr),
        }
    }
}

/// This trait is exposed to allow unit testing of Inode and other structs.
/// It is implemented by F2fsReader.
#[async_trait]
pub(super) trait Reader {
    /// Read a raw block from disk.
    /// `block_addr` is the physical block offset on the device.
    async fn read_raw_block(&self, block_addr: u32) -> Result<Buffer<'_>, Error>;

    /// Reads a logical 'node' block from the disk (i.e. via NAT indirection)
    async fn read_node(&self, nid: u32) -> Result<Buffer<'_>, Error>;

    /// Attempt to retrieve a key given its identifier.
    fn get_key(&self, _identifier: &[u8; 16]) -> Option<&[u8; 64]> {
        None
    }

    /// Returns the filesystem UUID. This is needed for some decryption policies.
    fn fs_uuid(&self) -> &[u8; 16];

    /// Returns the superblock feature flags (`SuperBlock::feature`).
    fn superblock_features(&self) -> u32 {
        0
    }

    /// Returns the maximum number of node blocks a single inode may load.
    fn max_node_blocks(&self) -> usize {
        usize::MAX
    }

    /// Attempt to obtain a decryptor for a given crypto context.
    /// Will return None if the main key is not known.
    fn get_decryptor_for_inode(&self, inode: &Inode) -> Option<crypto::PerFileDecryptor> {
        if let Some(context) = inode.context {
            if let Some(main_key) = self.get_key(&context.main_key_identifier) {
                return Some(crypto::PerFileDecryptor::new(main_key, context, self.fs_uuid()));
            }
        }
        None
    }

    /// Look up a raw NAT entry given a node ID.
    async fn get_nat_entry(&self, nid: u32) -> Result<RawNatEntry, Error>;
}

pub struct F2fsReader {
    device: Arc<dyn Device>,
    superblock: SuperBlock,     // 1kb, points at checkpoints
    checkpoint: CheckpointPack, // pair of a/b segments (alternating versions)
    cp_start_block: u32,        // Start block of the active checkpoint
    nat: Nat,
    orphan_inodes: HashSet<u32>,

    // A simple key store.
    keys: HashMap<[u8; 16], [u8; 64]>,
    cache: BlockCache,
}

impl Drop for F2fsReader {
    fn drop(&mut self) {
        // Zero keys in RAM for extra safety.
        self.keys.values_mut().for_each(|v| {
            *v = [0u8; 64];
        });
    }
}

impl F2fsReader {
    pub fn superblock(&self) -> &SuperBlock {
        &self.superblock
    }

    pub fn checkpoint(&self) -> &CheckpointPack {
        &self.checkpoint
    }

    pub async fn open_device(device: Arc<dyn Device>) -> Result<Self, Error> {
        let (superblock, checkpoints) =
            match Self::try_from_superblock(device.as_ref(), SUPERBLOCK_OFFSET).await {
                Ok(x) => x,
                Err(e) => Self::try_from_superblock(device.as_ref(), SUPERBLOCK_BACKUP_OFFSET)
                    .await
                    .map_err(|_| e)?,
            };

        let mut last_error = anyhow!("No checkpoints found");

        for (checkpoint, cp_start_block) in checkpoints {
            let mut this = Self {
                device: device.clone(),
                superblock,
                checkpoint,
                cp_start_block,
                nat: Nat::new(0, 0, vec![], HashMap::new()),
                orphan_inodes: HashSet::new(),
                keys: HashMap::with_capacity(16),
                cache: BlockCache::new(1024, BLOCK_SIZE),
            };

            let nat_journal = match this.read_nat_journal().await {
                Ok(j) => j,
                Err(e) => {
                    let ver = this.checkpoint.header.checkpoint_ver;
                    log::warn!(
                        "Failed to initialize NAT journal from checkpoint (Ver {} at {}): {}. Trying next.",
                        ver,
                        cp_start_block,
                        e
                    );
                    last_error = e;
                    continue;
                }
            };

            match this.read_orphan_inodes().await {
                Ok(orphans) => {
                    this.orphan_inodes = orphans;
                    this.nat = Nat::new(
                        this.superblock.nat_blkaddr,
                        this.superblock.segment_count_nat,
                        this.checkpoint.nat_bitmap.clone(),
                        nat_journal,
                    );
                    return Ok(this);
                }
                Err(e) => {
                    let ver = this.checkpoint.header.checkpoint_ver;
                    log::warn!(
                        "Failed to read orphan inodes from checkpoint (Ver {} at {}): {}. Trying next.",
                        ver,
                        cp_start_block,
                        e
                    );
                    last_error = e;
                    continue;
                }
            }
        }

        Err(last_error)
    }

    async fn try_from_superblock(
        device: &dyn Device,
        superblock_offset: u64,
    ) -> Result<(SuperBlock, Vec<(CheckpointPack, u32)>), Error> {
        let superblock = SuperBlock::read_from_device(device, superblock_offset).await?;
        let checkpoint_addr = superblock.cp_blkaddr;
        let checkpoint_a_offset = BLOCK_SIZE as u64 * checkpoint_addr as u64;
        let checkpoint_b_addr = checkpoint_addr
            .checked_add(BLOCKS_PER_SEGMENT as u32)
            .ok_or_else(|| anyhow!("Checkpoint B block address overflow"))?;
        let checkpoint_b_offset = BLOCK_SIZE as u64 * checkpoint_b_addr as u64;

        let mut checkpoints = Vec::new();

        // Read both checkpoints and collect valid ones with their block addresses
        if let Ok(cp) =
            CheckpointPack::read_from_device(device, checkpoint_a_offset, superblock.cp_payload)
                .await
        {
            checkpoints.push((cp, checkpoint_addr));
        }
        if let Ok(cp) =
            CheckpointPack::read_from_device(device, checkpoint_b_offset, superblock.cp_payload)
                .await
        {
            checkpoints.push((cp, checkpoint_b_addr));
        }

        if checkpoints.is_empty() {
            bail!("Failed to read any valid checkpoint");
        }

        // Sort by version descending (newest first)
        checkpoints.sort_by(|(a, _), (b, _)| {
            let va = a.header.checkpoint_ver;
            let vb = b.header.checkpoint_ver;
            vb.cmp(&va)
        });

        // Min metadata segment count is 1 superblock, 1 ssa, (ckpt + sit + nat) * 2
        const MIN_METADATA_SEGMENT_COUNT: u32 = 8;

        // Use newest for validation
        let first_cp = &checkpoints[0].0;

        // Make sure the metadata fits on the device
        let metadata_segment_count = superblock
            .segment_count_sit
            .checked_add(superblock.segment_count_nat)
            .and_then(|v| v.checked_add(first_cp.header.rsvd_segment_count))
            .and_then(|v| v.checked_add(superblock.segment_count_ssa))
            .and_then(|v| v.checked_add(superblock.segment_count_ckpt))
            .ok_or_else(|| anyhow::anyhow!("Segment counts overflow"))?;
        ensure!(
            metadata_segment_count <= superblock.segment_count
                && metadata_segment_count >= MIN_METADATA_SEGMENT_COUNT,
            "Bad segment counts in checkpoint"
        );
        Ok((superblock, checkpoints))
    }

    /// Returns the block address that the checkpoint starts at.
    pub fn checkpoint_start_addr(&self) -> u32 {
        self.cp_start_block
    }

    fn nat(&self) -> &Nat {
        &self.nat
    }
    /// Returns the absolute block address of the summary block (default or compact).
    pub fn summary_block_addr(&self) -> u32 {
        self.checkpoint_start_addr() + self.checkpoint.header.cp_pack_start_sum
    }

    async fn read_nat_journal(&mut self) -> Result<HashMap<u32, RawNatEntry>, Error> {
        if self.checkpoint.header.ckpt_flags & CKPT_FLAG_COMPACT_SUMMARY != 0 {
            // The "compact summary" feature packs NAT/SIT/summary into one block.
            // The NAT journal entries come first.
            let summary_addr = self.summary_block_addr();
            let block = self.read_raw_block(summary_addr).await?;
            let n_nats = block.as_ptr_slice().read::<u16>().unwrap();
            let nat_journal = block
                .as_ptr_slice()
                .subslice(2..2 + std::mem::size_of::<NatJournal>())
                .read::<NatJournal>()
                .unwrap();
            ensure!(
                (n_nats as usize) <= nat_journal.entries.len(),
                "n_nats {} larger than block size {}",
                n_nats,
                nat_journal.entries.len()
            );
            Ok(HashMap::from_iter(
                nat_journal.entries[..n_nats as usize].iter().map(|e| (e.ino, e.entry)),
            ))
        } else {
            // Read the default summary block location from the "hot data" segment.
            // If orphans are present, `summary_block_addr` automatically skips the orphan block.
            let summary_addr = self.summary_block_addr();
            let block = self.read_raw_block(summary_addr).await?;

            let summary = block
                .as_ptr_slice()
                .read::<SummaryBlock>()
                .ok_or_else(|| anyhow!("Block size too small"))?;
            ensure!(summary.footer.entry_type == 0u8, "sum_type != 0 in summary footer");
            // `summary.footer.check_sum` is unused in Linux F2FS (zeroed in `reset_curseg` and
            // never populated on write or validated in `read_normal_summaries`).
            // `CP_CRC_RECOVERY_FLAG` only stores the checkpoint CRC32 in the upper 32 bits of
            // `node_footer.cp_ver` for roll-forward recovery of fsync'd dnodes, and is unrelated to
            // summary blocks.
            let n_nats = summary.n_nats;
            ensure!(
                (n_nats as usize) <= summary.nat_journal.entries.len(),
                "n_nats {} larger than block size {}",
                n_nats,
                summary.nat_journal.entries.len()
            );
            let mut out = HashMap::new();
            for i in 0..n_nats as usize {
                out.insert(
                    summary.nat_journal.entries[i].ino,
                    summary.nat_journal.entries[i].entry,
                );
            }
            Ok(out)
        }
    }

    async fn read_orphan_inodes(&mut self) -> Result<HashSet<u32>, Error> {
        let mut orphans = HashSet::new();
        if self.checkpoint.header.ckpt_flags & CP_ORPHAN_PRESENT_FLAG != 0 {
            let start_blk = self
                .checkpoint_start_addr()
                .checked_add(1)
                .and_then(|v| v.checked_add(self.superblock.cp_payload))
                .ok_or_else(|| anyhow!("Orphan block start address overflow"))?;
            let end_blk = self.summary_block_addr();
            ensure!(start_blk < end_blk, "CP_ORPHAN_PRESENT_FLAG set with zero orphan blocks");
            let total_orphan_blocks = (end_blk - start_blk) as u16;
            let root_ino = self.superblock.root_ino;
            for blk_addr in start_blk..end_blk {
                let block = self.read_raw_block(blk_addr).await?;
                let orphan_block = block
                    .as_ptr_slice()
                    .read::<OrphanBlock>()
                    .ok_or_else(|| anyhow!("Block size too small for OrphanBlock"))?;
                let blk_index = (blk_addr - start_blk + 1) as u16;
                let blk_addr_val = orphan_block.blk_addr;
                let blk_count_val = orphan_block.blk_count;
                ensure!(
                    blk_addr_val == blk_index,
                    "Invalid orphan block blk_addr: {blk_addr_val} != {blk_index}"
                );
                ensure!(
                    blk_count_val == total_orphan_blocks,
                    "Invalid orphan block blk_count: {blk_count_val} != {total_orphan_blocks}"
                );
                #[cfg(not(fuzz))]
                if orphan_block.check_sum != 0 {
                    let data = block.to_vec();
                    let expected_crc = orphan_block.check_sum;
                    let actual_crc = f2fs_crc32(F2FS_MAGIC, &data[..BLOCK_SIZE - 4]);
                    ensure!(
                        actual_crc == expected_crc,
                        "Bad OrphanBlock checksum ({actual_crc:08x} != {expected_crc:08x})"
                    );
                }
                let entry_count = orphan_block.entry_count as usize;
                ensure!(
                    entry_count <= ORPHANS_PER_BLOCK,
                    "Invalid orphan entry count: {entry_count} > {ORPHANS_PER_BLOCK}"
                );
                for i in 0..entry_count {
                    let ino = orphan_block.ino[i];
                    ensure!(ino >= root_ino && ino != NEW_ADDR, "Invalid orphan ino {ino}");
                    orphans.insert(ino);
                }
            }
        }
        Ok(orphans)
    }

    /// Returns the set of orphan inode numbers recorded in the active checkpoint.
    pub fn orphan_inodes(&self) -> &HashSet<u32> {
        &self.orphan_inodes
    }

    /// Returns true if the specified inode number is recorded as an orphan.
    pub fn is_orphan(&self, ino: u32) -> bool {
        self.orphan_inodes.contains(&ino)
    }

    pub fn root_ino(&self) -> u32 {
        self.superblock.root_ino
    }

    /// Gives the maximum addressable inode (inclusive), bounded by both the NAT bitmap capacity
    /// and the NAT segment region size (excluding `nat_journal`). Returns 0 if no NAT blocks are
    /// addressable. Callers assigning object IDs above this value must still reject collisions
    /// with entries from `nat_journal`.
    pub fn max_ino(&self) -> u32 {
        self.nat.max_nid()
    }

    /// Registers a new main key.
    /// This 'unlocks' any files using this key.
    pub fn add_key(&mut self, main_key: &[u8; 64]) -> [u8; 16] {
        let identifier = fscrypt::main_key_to_identifier(main_key);
        println!("Adding key with identifier {}", hex::encode(identifier));
        self.keys.insert(identifier.clone(), main_key.clone());
        identifier
    }

    /// Read an inode for a directory and return entries.
    pub async fn readdir(&self, ino: u32) -> Result<Vec<DirEntry>, Error> {
        let inode = Inode::try_load(self, ino).await?;
        let decryptor = self.get_decryptor_for_inode(&inode);
        let mode = inode.header.mode;
        let advise_flags = inode.header.advise_flags;
        let flags = inode.header.flags;
        ensure!(mode.contains(inode::Mode::Directory), "not a directory");
        if let Some(entries) = inode.get_inline_dir_entries(
            advise_flags.contains(inode::AdviseFlags::Encrypted),
            flags.contains(inode::Flags::Casefold),
            &decryptor,
        )? {
            Ok(entries)
        } else {
            let mut entries = Vec::new();

            // Entries are stored in a series of increasingly larger hash tables.
            // Bound iteration to `inode.header.size` so extents past EOF are not walked as
            // directory blocks.
            let dir_size = inode.header.size;
            ensure!(
                dir_size <= BLOCK_SIZE as u64 * u32::MAX as u64,
                "Directory size {dir_size} exceeds maximum supported size"
            );
            let dir_blocks = dir_size.div_ceil(BLOCK_SIZE as u64);
            let mut visited_blocks = HashSet::new();
            for extent in inode.data_blocks() {
                if extent.logical_block_num as u64 >= dir_blocks {
                    break;
                }
                let end_logical =
                    (extent.logical_block_num as u64 + extent.length as u64).min(dir_blocks);
                let count = (end_logical - extent.logical_block_num as u64) as u32;
                for i in 0..count {
                    let block_addr = extent
                        .physical_block_num
                        .checked_add(i)
                        .ok_or_else(|| anyhow!("Directory block address overflow"))?;
                    ensure!(
                        visited_blocks.insert(block_addr),
                        "Duplicate directory block address {block_addr} in inode {ino}"
                    );
                    let dentry_block = self
                        .read_raw_block(block_addr)
                        .await?
                        .as_ptr_slice()
                        .read::<DentryBlock>()
                        .ok_or_else(|| anyhow!("Block size too small"))?;
                    entries.append(&mut dentry_block.get_entries(
                        ino,
                        advise_flags.contains(inode::AdviseFlags::Encrypted),
                        flags.contains(inode::Flags::Casefold),
                        &decryptor,
                    )?);
                }
            }
            Ok(entries)
        }
    }

    /// Read an inode and associated blocks from disk.
    pub async fn read_inode(&self, ino: u32) -> Result<Box<Inode>, Error> {
        Inode::try_load(self, ino).await
    }

    /// Returns the symlink target as stored on disk. For encrypted symlinks, this is the ciphertext
    /// without its 2-byte length prefix.
    pub async fn read_raw_symlink(&self, inode: &Inode) -> Result<Vec<u8>, Error> {
        ensure!(inode.header.mode.is_symlink(), "Not a symlink");
        let mut filename = if let Some(inline_data) = inode.inline_data.as_deref() {
            inline_data.to_vec()
        } else {
            // Targets too large to be inlined are stored in the first data block.
            ensure!(inode.header.size < BLOCK_SIZE as u64, "invalid symlink size");
            let BlockAddr::Block(block_addr) = inode.data_block_addr(0) else {
                bail!("missing symlink block");
            };
            self.read_raw_block(block_addr).await?.subslice(..inode.header.size as usize).to_vec()
        };
        if inode.header.advise_flags.contains(inode::AdviseFlags::Encrypted) {
            // Encrypted symlinks have a 2-byte length prefix.
            ensure!(filename.len() >= 2, "invalid encrypted symlink");
            let symlink_len = u16::read_from_bytes(&filename[..2]).unwrap();
            filename.drain(..2);
            filename.truncate(symlink_len as usize);
            ensure!(symlink_len == filename.len() as u16, "invalid encrypted symlink");
        }
        ensure!(!filename.is_empty(), "empty symlink");
        Ok(filename)
    }

    /// Takes an inode for a symlink and the link as a set of bytes, decrypted if possible.
    pub async fn read_symlink(&self, inode: &Inode) -> Result<Box<[u8]>, Error> {
        let mut filename = self.read_raw_symlink(inode).await?;
        if inode.header.advise_flags.contains(inode::AdviseFlags::Encrypted) {
            if let Some(decryptor) = self.get_decryptor_for_inode(inode) {
                decryptor.decrypt_filename_data(
                    inode.footer.ino,
                    &mut filename,
                    MAX_SYMLINK_LEN,
                )?;
            } else {
                // Symlinks don't have a hash code, so we just use 0.
                let proxy_filename: String = ProxyFilename::new_with_hash_code(0, &filename).into();
                filename = proxy_filename.into_bytes();
            }
        }
        Ok(filename.into_boxed_slice())
    }

    /// Reads and returns a data block of a file.
    /// On success, this will return Some(Buffer) containing the data or None if the file is sparse.
    pub async fn read_data(&self, inode: &Inode, block_num: u32) -> Result<Option<Vec<u8>>, Error> {
        let inline_flags = inode.header.inline_flags;
        ensure!(
            !inline_flags.contains(crate::InlineFlags::Data),
            "Can't use read_data() on inline file."
        );
        // Check compressed-cluster membership before returning `Ok(None)` on `Unallocated` so
        // trailing saved slots `k+1..cluster_blocks-1` fail closed instead of appearing as sparse
        // zeros.
        let mut cached_block_addr = None;
        if let Some(params) = inode.compression_params()? {
            let cluster_start = params.align_down_cluster_blocks(block_num);
            let cluster_addr = inode.data_block_addr(cluster_start);
            ensure!(
                cluster_addr != BlockAddr::Compressed,
                "Block {block_num} belongs to a compressed cluster; use compressed_data_extents()"
            );
            if block_num == cluster_start {
                cached_block_addr = Some(cluster_addr);
            }
        }
        let block_addr = match cached_block_addr.unwrap_or_else(|| inode.data_block_addr(block_num))
        {
            BlockAddr::Unallocated => return Ok(None),
            BlockAddr::Compressed => {
                bail!("Cannot read compressed cluster slot directly via read_data()")
            }
            BlockAddr::Block(addr) => addr,
        };
        let buffer = self.read_raw_block(block_addr).await?;
        let mut data = buffer.to_vec();
        if let Some(decryptor) = self.get_decryptor_for_inode(inode) {
            decryptor.decrypt_data(inode.footer.ino, block_num, &mut data);
        }
        Ok(Some(data))
    }

    /// Reads and (when encrypted and the key is registered) decrypts a single physical block
    /// belonging to a compressed cluster at `logical_block_num`, using `logical_block_num` as the
    /// fscrypt DUN (matching F2FS's `COMPRESS_ADDR` slot-shifted encryption tweak).
    pub async fn read_compressed_block_bytes(
        &self,
        inode: &Inode,
        logical_block_num: u32,
        physical_block_num: u32,
    ) -> Result<Vec<u8>, Error> {
        let main_end = self.superblock.main_end_blkaddr()?;
        ensure!(
            matches!(BlockAddr::from(physical_block_num), BlockAddr::Block(_))
                && (self.superblock.main_blkaddr..main_end).contains(&physical_block_num),
            "Invalid compressed physical block address {physical_block_num}"
        );
        let mut data = self.read_raw_block(physical_block_num).await?.to_vec();
        if let Some(decryptor) = self.get_decryptor_for_inode(inode) {
            decryptor.decrypt_data(inode.footer.ino, logical_block_num, &mut data);
        }
        Ok(data)
    }
}

#[async_trait]
impl Reader for F2fsReader {
    /// `block_addr` is the physical block offset on the device.
    async fn read_raw_block(&self, block_addr: u32) -> Result<Buffer<'_>, Error> {
        let device_blocks = self.device.size() / BLOCK_SIZE as u64;
        ensure!(
            (block_addr as u64) < device_blocks,
            "Block address {block_addr} out of bounds (device has {device_blocks} blocks)"
        );
        if let Some(block) = self.cache.get_buffer(block_addr, self.device.as_ref()).await {
            return Ok(block);
        }

        const READAHEAD: u64 = 16;
        let max_end = std::cmp::min(device_blocks, u32::MAX as u64 + 1);
        let end = std::cmp::min(block_addr as u64 + READAHEAD, max_end);
        let count = end.saturating_sub(block_addr as u64).max(1) as usize;

        let mut buffer = self.device.allocate_buffer(count * BLOCK_SIZE).await;
        self.device
            .read(block_addr as u64 * BLOCK_SIZE as u64, buffer.as_mut())
            .await
            .map_err(|_| anyhow!("device read failed"))?;

        for i in 0..count {
            let Some(addr) = block_addr.checked_add(i as u32) else {
                break;
            };
            let subslice = buffer.as_ptr_slice().subslice(i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE);
            self.cache.insert(addr, subslice.to_vec());
        }
        Ok(self.cache.get_buffer(block_addr, self.device.as_ref()).await.unwrap())
    }

    async fn read_node(&self, nid: u32) -> Result<Buffer<'_>, Error> {
        let nat_entry = self.get_nat_entry(nid).await?;
        let block_addr = nat_entry.block_addr;
        let entry_ino = nat_entry.ino;
        let main_start = self.superblock.main_blkaddr;
        let main_end = self.superblock.main_end_blkaddr()?;
        ensure!(
            entry_ino != NULL_ADDR && entry_ino != NEW_ADDR,
            "Invalid NAT ino {entry_ino} for nid {nid}"
        );
        ensure!(
            block_addr != NULL_ADDR
                && block_addr != NEW_ADDR
                && (main_start..main_end).contains(&block_addr),
            "Invalid node block address {block_addr} for nid {nid}"
        );
        self.read_raw_block(block_addr).await
    }

    fn get_key(&self, identifier: &[u8; 16]) -> Option<&[u8; 64]> {
        self.keys.get(identifier)
    }

    fn fs_uuid(&self) -> &[u8; 16] {
        &self.superblock.uuid
    }

    fn superblock_features(&self) -> u32 {
        self.superblock.feature
    }

    fn max_node_blocks(&self) -> usize {
        let valid_nodes = self.checkpoint.header.valid_node_count as usize;
        let main_blocks =
            (self.superblock.segment_count_main as usize).saturating_mul(BLOCKS_PER_SEGMENT);
        valid_nodes.min(main_blocks)
    }

    async fn get_nat_entry(&self, nid: u32) -> Result<RawNatEntry, Error> {
        if let Some(entry) = self.nat().nat_journal.get(&nid) {
            return Ok(*entry);
        }
        let nat_block_addr = self.nat().get_nat_block_for_entry(nid)?;
        let offset = self.nat().get_nat_block_offset_for_entry(nid);
        let block = self.read_raw_block(nat_block_addr).await?;
        let entry = block
            .as_ptr_slice()
            .subslice(offset..offset + std::mem::size_of::<RawNatEntry>())
            .read::<RawNatEntry>()
            .ok_or_else(|| anyhow!("Block size too small"))?;
        Ok(entry)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::dir::FileType;
    use crate::inode::{Flags, InodeExtraAttr, InodeHeader, Mode};
    use crate::nat::NatJournalEntry;
    use crate::{open_f2fs_test_image, xattr};
    use f2fs_compression::COMPRESS_ALGORITHM_LZ4;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;
    use zerocopy::{FromZeros, IntoBytes};

    #[fuchsia::test]
    async fn test_open_fs() {
        let device = open_f2fs_test_image();

        let f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");
        // Root inode is a known constant.
        assert_eq!(f2fs.root_ino(), 3);
        let superblock = &f2fs.superblock;
        let major_ver = superblock.major_ver;
        let minor_ver = superblock.minor_ver;
        assert_eq!(major_ver, 1);
        assert_eq!(minor_ver, 16);
        assert_eq!(superblock.get_total_size(), 256 << 20);
        assert_eq!(superblock.get_volume_name().expect("get volume name"), "testimage");
    }

    #[fuchsia::test]
    async fn test_open_fs_backup_superblock() {
        let device: Arc<dyn Device> = Arc::new(open_f2fs_test_image());

        // Corrupt the primary superblock in block 0 so open_device must fall back to the
        // backup superblock in block 1.
        let mut zero_block = device.allocate_buffer(BLOCK_SIZE).await;
        zero_block.fill(0);
        device.write(0, zero_block.as_ref()).await.expect("corrupt primary superblock");

        assert!(SuperBlock::read_from_device(device.as_ref(), SUPERBLOCK_OFFSET).await.is_err());
        let backup_sb = SuperBlock::read_from_device(device.as_ref(), SUPERBLOCK_BACKUP_OFFSET)
            .await
            .expect("read backup superblock");

        let f2fs = F2fsReader::open_device(device.clone()).await.expect("open via backup sb");
        assert_eq!(f2fs.superblock, backup_sb);
        assert_eq!(f2fs.root_ino(), 3);
        let major_ver = f2fs.superblock.major_ver;
        let minor_ver = f2fs.superblock.minor_ver;
        assert_eq!(major_ver, 1);
        assert_eq!(minor_ver, 16);
        assert_eq!(f2fs.superblock.get_total_size(), 256 << 20);
        assert_eq!(f2fs.superblock.get_volume_name().expect("get volume name"), "testimage");

        // Corrupting the backup superblock as well should cause open_device to fail.
        device
            .write(BLOCK_SIZE as u64, zero_block.as_ref())
            .await
            .expect("corrupt backup superblock");
        drop(zero_block);
        assert!(F2fsReader::open_device(device).await.is_err());
    }

    // Helper method to walk paths.
    async fn resolve_inode_path(f2fs: &F2fsReader, path: &str) -> Result<u32, Error> {
        let path = PathBuf::from(path.strip_prefix("/").unwrap());
        let mut ino = f2fs.root_ino();
        for filename in &path {
            let entries = f2fs.readdir(ino).await?;
            if let Some(entry) = entries.iter().filter(|e| *e.filename == *filename).next() {
                ino = entry.ino;
            } else {
                bail!("Not found.");
            }
        }
        Ok(ino)
    }

    #[fuchsia::test]
    async fn test_basic_dirs() {
        let device = open_f2fs_test_image();

        let f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");
        let root_ino = f2fs.root_ino();
        let root_entries = f2fs.readdir(root_ino).await.expect("readdir");
        assert_eq!(root_entries.len(), 7);
        assert_eq!(root_entries[0].filename, "a");
        assert_eq!(root_entries[0].file_type, FileType::Directory);
        assert_eq!(root_entries[1].filename, "large_dir");
        assert_eq!(root_entries[2].filename, "large_dir2");
        assert_eq!(root_entries[3].filename, "sparse.dat");
        assert_eq!(root_entries[4].filename, "verity");
        assert_eq!(root_entries[5].filename, "fscrypt");
        assert_eq!(root_entries[6].filename, "large_zero");

        let inlined_file_ino =
            resolve_inode_path(&f2fs, "/a/b/c/inlined").await.expect("resolve inlined");
        let inode = Inode::try_load(&f2fs, inlined_file_ino).await.expect("load inode");
        let block_size = inode.header.block_size;
        let size = inode.header.size;
        // 1 inode block + 1 xattr node block (for >200B security.selinux).
        assert_eq!(block_size, 2);
        assert_eq!(size, 12);
        assert_eq!(inode.inline_data.unwrap().as_ref(), "inline_data\n".as_bytes());

        const REG_FILE_SIZE: u64 = 8 * BLOCK_SIZE as u64 + 8;
        // 9 data blocks + 1 inode block + 1 xattr node block (for >200B user.large).
        const REG_FILE_BLOCKS: u64 = 9 + 1 + 1;
        let regular_file_ino =
            resolve_inode_path(&f2fs, "/a/b/c/regular").await.expect("resolve regular");
        let inode = Inode::try_load(&f2fs, regular_file_ino).await.expect("load inode");
        let block_size = inode.header.block_size;
        let size = inode.header.size;
        assert_eq!(block_size, REG_FILE_BLOCKS);
        assert_eq!(size, REG_FILE_SIZE);
        assert!(inode.inline_data.is_none());
        for i in 0..8 {
            assert_eq!(
                f2fs.read_data(&inode, i).await.expect("read data").unwrap(),
                vec![0u8; BLOCK_SIZE]
            );
        }
        assert_eq!(
            &f2fs.read_data(&inode, 8).await.expect("read data").unwrap()[..9],
            b"01234567\0"
        );

        let symlink_ino =
            resolve_inode_path(&f2fs, "/a/b/c/symlink").await.expect("resolve symlink");
        let inode = Inode::try_load(&f2fs, symlink_ino).await.expect("load inode");
        assert_eq!(f2fs.read_symlink(&inode).await.expect("read_symlink").as_ref(), b"regular");

        let noinline_symlink_ino = resolve_inode_path(&f2fs, "/a/b/c/noinline_symlink")
            .await
            .expect("resolve noinline_symlink");
        let inode = Inode::try_load(&f2fs, noinline_symlink_ino).await.expect("load inode");
        assert!(inode.inline_data.is_none());
        assert_eq!(f2fs.read_symlink(&inode).await.expect("read_symlink").as_ref(), b"regular");

        let long_symlink_ino =
            resolve_inode_path(&f2fs, "/a/b/c/long_symlink").await.expect("resolve long_symlink");
        let inode = Inode::try_load(&f2fs, long_symlink_ino).await.expect("load inode");
        assert!(inode.inline_data.is_none());
        assert_eq!(
            f2fs.read_symlink(&inode).await.expect("read_symlink").as_ref(),
            &[b'x'; MAX_SYMLINK_LEN]
        );

        let hardlink_ino =
            resolve_inode_path(&f2fs, "/a/b/c/hardlink").await.expect("resolve hardlink");
        let inode = Inode::try_load(&f2fs, hardlink_ino).await.expect("load inode");
        let block_size = inode.header.block_size;
        let size = inode.header.size;
        assert_eq!(block_size, REG_FILE_BLOCKS);
        assert_eq!(size, REG_FILE_SIZE);

        let chowned_ino =
            resolve_inode_path(&f2fs, "/a/b/c/chowned").await.expect("resolve chowned");
        let inode = Inode::try_load(&f2fs, chowned_ino).await.expect("load inode");
        let uid = inode.header.uid;
        let gid = inode.header.gid;
        assert_eq!(uid, 999);
        assert_eq!(gid, 999);

        let projected_ino =
            resolve_inode_path(&f2fs, "/a/b/c/projected").await.expect("resolve projected");
        let inode = Inode::try_load(&f2fs, projected_ino).await.expect("load inode");
        let project_id = inode.extra.as_ref().expect("extra attr").project_id;
        assert_eq!(project_id, 123);

        let projected_dir_ino =
            resolve_inode_path(&f2fs, "/a/b/c/projected_dir").await.expect("resolve projected_dir");
        let inode = Inode::try_load(&f2fs, projected_dir_ino).await.expect("load inode");
        let project_id = inode.extra.as_ref().expect("extra attr").project_id;
        assert_eq!(project_id, 456);

        let large_dir = resolve_inode_path(&f2fs, "/large_dir").await.expect("resolve large_dir");
        assert_eq!(f2fs.readdir(large_dir).await.expect("readdir").len(), 2001);

        let large_dir2 = resolve_inode_path(&f2fs, "/large_dir2").await.expect("resolve large_dir");
        assert_eq!(f2fs.readdir(large_dir2).await.expect("readdir").len(), 1);

        let sparse_dat =
            resolve_inode_path(&f2fs, "/sparse.dat").await.expect("resolve sparse.dat");
        let inode = Inode::try_load(&f2fs, sparse_dat).await.expect("load inode");
        let data_blocks: Vec<_> = inode.data_blocks().into_iter().collect();
        assert_eq!(data_blocks.len(), 6);
        assert_eq!(data_blocks[0].logical_block_num, 0);
        assert_eq!(data_blocks[0].length, 1);
        // Raw read of block.
        let block =
            f2fs.read_raw_block(data_blocks[0].physical_block_num).await.expect("read sparse");
        assert_eq!(&block.to_vec()[..3], b"foo");
        // The following chain of blocks are designed to land in each of the self.nids[] ranges.
        assert_eq!(data_blocks[1].logical_block_num, 923);
        assert_eq!(data_blocks[1].length, 1);
        assert_eq!(data_blocks[2].logical_block_num, 1941);
        assert_eq!(data_blocks[2].length, 1);
        assert_eq!(data_blocks[3].logical_block_num, 2959);
        assert_eq!(data_blocks[3].length, 1);
        assert_eq!(data_blocks[4].logical_block_num, 1039283);
        assert_eq!(data_blocks[4].length, 1);
        assert_eq!(data_blocks[5].logical_block_num, 104671683);
        assert_eq!(data_blocks[5].length, 2);
        let block =
            f2fs.read_raw_block(data_blocks[5].physical_block_num).await.expect("read sparse");
        assert_eq!(block.to_vec(), vec![0; BLOCK_SIZE]);
        // Exercise helper method to read block.
        assert_eq!(
            &f2fs.read_data(&inode, 104671684).await.expect("read data block").unwrap()[..3],
            b"bar"
        );
        // Exercise helper method on zero page. Expect to get back 'None'.
        assert!(f2fs.read_data(&inode, 104671684 - 10).await.expect("read data block").is_none());
    }

    #[fuchsia::test]
    async fn test_xattr() {
        let device = open_f2fs_test_image();

        let f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");
        let sparse_dat =
            resolve_inode_path(&f2fs, "/sparse.dat").await.expect("resolve sparse.dat");
        let inode = Inode::try_load(&f2fs, sparse_dat).await.expect("load inode");
        assert_eq!(
            inode.xattr,
            vec![
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"a".to_owned()),
                    value: Box::new(b"value".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"c".to_owned()),
                    value: Box::new(b"value".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"padding_test_1".to_owned()),
                    value: Box::new(b"v".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"padding_test_2".to_owned()),
                    value: Box::new(b"va".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"padding_test_3".to_owned()),
                    value: Box::new(b"val".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"padding_test_4".to_owned()),
                    value: Box::new(b"valu".to_owned())
                },
                xattr::XattrEntry {
                    index: xattr::Index::User,
                    name: Box::new(b"padding_test_5".to_owned()),
                    value: Box::new(b"value".to_owned())
                },
            ]
        );
    }

    #[fuchsia::test]
    async fn test_fsverity() {
        let device = open_f2fs_test_image();
        let mut f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");
        f2fs.add_key(&[0u8; 64]);
        let verity_files = vec![
            "/verity/inlined",
            "/verity/regular",
            "/verity/merkle_layers.dat",
            "/fscrypt/a/b/regular",
        ];
        for file_path in verity_files {
            let file = resolve_inode_path(&f2fs, file_path).await.expect("resolve file");
            let inode = Inode::try_load(&f2fs, file).await.expect("load inode");
            assert!(inode.header.advise_flags.contains(inode::AdviseFlags::Verity));
        }
        // Verify other files aren't marked for verity.
        let file = resolve_inode_path(&f2fs, "/a/b/c/regular").await.expect("resolve file");
        let inode = Inode::try_load(&f2fs, file).await.expect("load inode");
        assert!(!inode.header.advise_flags.contains(inode::AdviseFlags::Verity));
        // TODO(https://fxbug.dev/399727919): Handle the verity descriptor and merkle tree parsing.
    }

    #[fuchsia::test]
    async fn test_fbe() {
        // Note: The synthetic filenames below are based on the nonce generated at file/directory
        // creation time. This will differ each time a new image is generated.
        // They can be extracted with a simple 'ls -l' by mounting the generated image. i.e.
        //   $ zstd -d testdata/f2fs.img.st
        //   $ sudo mount testdata/f2fs.img /mnt
        //   $ ls /mnt/fscrypt -lR

        // /fscrypt/<a>/<b>/<symlink>
        let str_a = "w9QHNwAAAADMmAApjboFfJeuFTnJTa3v";
        let str_b = "znmS9wAAAAAW5D_suWOBEYkQbf4jGUfQ";
        let str_symlink = "mzQ2pQAAAABEPa__Thwj6cAtL3SKZOfI";
        let bytes_symlink_content = b"AAAAAAAAAAALLlmBtUUH0E46j9sAujdC";
        let str_long_symlink = "DT4BmwAAAABNwEO6qhKXkMMCs34xp3aJ";
        let bytes_long_symlink_content = b"AAAAAAAAAABKabiVJgDsllHEtHgbclwrUpAt4AglONzFoLx2vLBJBl1LGs1OtuRDPEGtVVWEBAQQACsWJsbbnjIhSyyCYucMl8iulPc1Uy5uEC4J3-8sKmH5rQrrTOF8Wdk0q71PW7hWju3N3-W3Rkjkw00Mo_IgD5oC4Oxogar7wOoo9kGygcawtG5CHQE9wUSiTfhF2XO9vAiaoyfJnedYefpHmRINgCtvkOmxoQSwLPKdz6oqgejZRgFk";

        let mut expected: HashSet<_> = [
            // files in fscrypt/ dir.
            "aDsMGQAAAADLWSk16tVZuGzf2yTFiibx",
            "iKOTNgAAAADx6b5Twce73vdC9dIcqeIe",
            "KtMKAwAAAAA-BNeVdglihupsf4Wi1ef1",
            "OFG4XwAAAAAO7fpk-Qoj4AjE7VLkGtyR",
            "QzN1pgAAAAAhgGQaKRcpxXuv5Ez8c0fR2Efc3MlsEJkJoohww92SM6Su67-USv_hW9a3ii_9vXl_IjnWDYBjYmUBrLgmasJtwKgtz8MKsbc4PpBSUs-eLiTmk_3wbdy6f8OR5xtOQacablc1fHMZhwMCMSiEdKOMzZhNnRTjaN9UsTWy2eh69Pb9xzkkh8L8OZoXK6y4lBs0J1p9C_8BCnZ0dR_M7sefdZqL_OkqUvAChYsYSW14ZOTsz4hd",
            "SLRchwAAAAA3f8mt_nHSuLTk7SMm89Wx",
            "T1HDCQAAAACX8w8puSmIfGapMp6LoCZA",
            "VvOe6gAAAAB2wa93mcL06WqE5RFzfJI_",
            "w9QHNwAAAADMmAApjboFfJeuFTnJTa3v",
        ]
        .into_iter()
        .collect();

        let device = open_f2fs_test_image();

        let mut f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");

        // First without the key...
        // (The filenames below have been extracted from the generated image by
        // mounting it and manually inspecting.)
        resolve_inode_path(&f2fs, "/fscrypt/a/b/regular")
            .await
            .expect_err("resolve fscrypt regular");
        let fscrypt_dir_ino =
            resolve_inode_path(&f2fs, "/fscrypt").await.expect("resolve encrypted dir");
        let entries = f2fs.readdir(fscrypt_dir_ino).await.expect("readdir");
        println!("entries {entries:?}");

        for entry in entries {
            assert!(expected.remove(entry.filename.as_str()), "unexpected entry {entry:?}");
        }
        assert!(expected.is_empty());

        resolve_inode_path(&f2fs, &format!("/fscrypt/{str_a}"))
            .await
            .expect("resolve encrypted dir");
        let enc_symlink_ino =
            resolve_inode_path(&f2fs, &format!("/fscrypt/{str_a}/{str_b}/{str_symlink}"))
                .await
                .expect("resolve encrypted symlink");
        let symlink_inode =
            Inode::try_load(&f2fs, enc_symlink_ino).await.expect("load symlink inode");
        assert_eq!(
            &*f2fs.read_symlink(&symlink_inode).await.expect("read_symlink"),
            bytes_symlink_content
        );
        let enc_long_symlink_ino =
            resolve_inode_path(&f2fs, &format!("/fscrypt/{str_a}/{str_b}/{str_long_symlink}"))
                .await
                .expect("resolve encrypted long_symlink");
        let long_symlink_inode =
            Inode::try_load(&f2fs, enc_long_symlink_ino).await.expect("load long_symlink inode");
        assert!(long_symlink_inode.inline_data.is_none());
        assert_eq!(
            &*f2fs.read_symlink(&long_symlink_inode).await.expect("read_symlink"),
            bytes_long_symlink_content
        );

        // ...now try with the key
        f2fs.add_key(&[0u8; 64]);
        let regular_ino = resolve_inode_path(&f2fs, "/fscrypt/a/b/regular")
            .await
            .expect("resolve fscrypt regular");
        let regular = f2fs.read_inode(regular_ino).await.expect("read fscrypt regular inode");
        let BlockAddr::Block(regular_block_addr) = regular.data_block_addr(1) else {
            panic!("expected allocated block for /fscrypt/a/b/regular slot 1");
        };
        // The fixture's second block uses the same fscrypt tweak as a payload in slot 1.
        let payload = f2fs
            .read_compressed_block_bytes(&regular, 1, regular_block_addr)
            .await
            .expect("read_compressed_block_bytes");
        assert_eq!(&payload[..5], b"asdf\n");
        let inlined_ino = resolve_inode_path(&f2fs, "/fscrypt/a/b/inlined")
            .await
            .expect("resolve fscrypt inlined");
        let short_file = Inode::try_load(&f2fs, inlined_ino).await.expect("load symlink inode");
        assert!(
            !short_file.header.inline_flags.contains(inode::InlineFlags::Data),
            "encrypted files shouldn't be inlined"
        );
        let short_data =
            f2fs.read_data(&short_file, 0).await.expect("read_data").expect("non-empty page");
        assert_eq!(&short_data[..short_file.header.size as usize], b"test45678abcdef_12345678");

        let symlink_ino = resolve_inode_path(&f2fs, "/fscrypt/a/b/symlink")
            .await
            .expect("resolve fscrypt symlink");
        assert_eq!(symlink_ino, enc_symlink_ino);

        let symlink_inode = Inode::try_load(&f2fs, symlink_ino).await.expect("load symlink inode");
        let symlink = f2fs.read_symlink(&symlink_inode).await.expect("read_symlink");
        assert_eq!(*symlink, *b"inlined");

        let long_symlink_ino = resolve_inode_path(&f2fs, "/fscrypt/a/b/long_symlink")
            .await
            .expect("resolve fscrypt long_symlink");
        assert_eq!(long_symlink_ino, enc_long_symlink_ino);

        let long_symlink_inode =
            Inode::try_load(&f2fs, long_symlink_ino).await.expect("load long_symlink inode");
        let long_symlink = f2fs.read_symlink(&long_symlink_inode).await.expect("read_symlink");
        assert_eq!(&*long_symlink, &[b'x'; MAX_SYMLINK_LEN]);
    }

    #[fuchsia::test]
    async fn test_summary_block_addr() {
        let device = open_f2fs_test_image();
        let mut f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");

        // Case 1: No Orphan Flag
        f2fs.checkpoint.header.ckpt_flags = 0; // Clear all
        f2fs.checkpoint.header.cp_pack_start_sum = 100;
        let base = f2fs.checkpoint_start_addr();
        assert_eq!(f2fs.summary_block_addr(), base + 100);

        // Case 2: With Orphan Flag (cp_pack_start_sum already points to summary block)
        f2fs.checkpoint.header.ckpt_flags = CP_ORPHAN_PRESENT_FLAG;
        assert_eq!(f2fs.summary_block_addr(), base + 100);

        // Case 3: Compact Summary + Orphan
        f2fs.checkpoint.header.ckpt_flags = CP_ORPHAN_PRESENT_FLAG | CKPT_FLAG_COMPACT_SUMMARY;
        assert_eq!(f2fs.summary_block_addr(), base + 100);
    }

    #[fuchsia::test]
    async fn test_orphan_inodes() {
        let device = open_f2fs_test_image();
        let f2fs = F2fsReader::open_device(Arc::new(device)).await.expect("open ok");
        assert_eq!(f2fs.orphan_inodes().len(), 3);
        for &ino in f2fs.orphan_inodes() {
            assert!(f2fs.is_orphan(ino));
        }
        assert!(!f2fs.is_orphan(f2fs.root_ino()));
        assert!(!f2fs.is_orphan(99999));

        // Invariant: Orphan files are unlinked and therefore must not appear in directory dentries.
        let entries = f2fs.readdir(f2fs.root_ino()).await.expect("readdir ok");
        for entry in entries {
            assert!(
                !f2fs.is_orphan(entry.ino),
                "Orphan inode {} unexpectedly found in root dentry",
                entry.ino
            );
        }
    }

    #[fuchsia::test]
    async fn test_non_compact_summary_block() {
        let device: Arc<dyn Device> = Arc::new(open_f2fs_test_image());
        let orig = F2fsReader::open_device(device.clone()).await.expect("open ok");
        let cp_start_block = orig.checkpoint_start_addr();
        let orig_ver = orig.checkpoint().header.checkpoint_ver;
        let cp_total_blocks = orig.checkpoint().header.cp_pack_total_block_count;
        let summary_addr = orig.summary_block_addr();
        let mut expected_journal = orig.nat().nat_journal.clone();
        let checkpoint_a_addr = orig.superblock().cp_blkaddr;
        let checkpoint_b_addr = checkpoint_a_addr + BLOCKS_PER_SEGMENT as u32;
        let other_cp_addr =
            if cp_start_block == checkpoint_a_addr { checkpoint_b_addr } else { checkpoint_a_addr };
        drop(orig);

        assert!(summary_addr < cp_start_block + cp_total_blocks - 1);

        // Invalidate the inactive checkpoint so open_device cannot silently fall back to it.
        let mut block = device.allocate_buffer(BLOCK_SIZE).await;
        block.fill(0);
        device
            .write(other_cp_addr as u64 * BLOCK_SIZE as u64, block.as_ref())
            .await
            .expect("zero inactive checkpoint");

        // Rewrite the active checkpoint header and its backup copy with CKPT_FLAG_COMPACT_SUMMARY
        // cleared and CP_CRC_RECOVERY_FLAG set, updating the checkpoint CRC.
        let update_cp_header = |buf: &mut [u8]| {
            let mut header =
                CheckpointHeader::read_from_bytes(&buf[..std::mem::size_of::<CheckpointHeader>()])
                    .expect("parse checkpoint header");
            header.ckpt_flags =
                (header.ckpt_flags & !CKPT_FLAG_COMPACT_SUMMARY) | CP_CRC_RECOVERY_FLAG;
            buf[..std::mem::size_of::<CheckpointHeader>()].copy_from_slice(header.as_bytes());
            let checksum_offset = header.checksum_offset as usize;
            let crc = f2fs_crc32(F2FS_MAGIC, &buf[..checksum_offset]);
            buf[checksum_offset..checksum_offset + std::mem::size_of::<u32>()]
                .copy_from_slice(crc.as_bytes());
        };

        for cp_blk in [cp_start_block, cp_start_block + cp_total_blocks - 1] {
            let offset = cp_blk as u64 * BLOCK_SIZE as u64;
            device.read(offset, block.as_mut()).await.expect("read checkpoint block");
            let mut data = block.to_vec();
            update_cp_header(&mut data);
            block.copy_from_slice(&data);
            device.write(offset, block.as_ref()).await.expect("write checkpoint block");
        }

        // Write a non-compact SummaryBlock at `summary_addr` with `footer.check_sum == 0`
        // (matching Linux F2FS `reset_curseg` / `write_current_sum_page` behavior).
        let mut summary = SummaryBlock::new_zeroed();
        const SENTINEL_NID: u32 = 0x00ff_ffff;
        assert!(expected_journal.len() < summary.nat_journal.entries.len());
        assert!(
            expected_journal
                .insert(
                    SENTINEL_NID,
                    RawNatEntry { version: 7, ino: SENTINEL_NID, block_addr: 0x1234 },
                )
                .is_none()
        );
        summary.n_nats = expected_journal.len() as u16;
        for (i, (&ino, &entry)) in expected_journal.iter().enumerate() {
            summary.nat_journal.entries[i] = NatJournalEntry { ino, entry };
        }
        summary.footer.entry_type = 0; // SUM_TYPE_DATA
        summary.footer.check_sum = 0;

        block.copy_from_slice(summary.as_bytes());
        device
            .write(summary_addr as u64 * BLOCK_SIZE as u64, block.as_ref())
            .await
            .expect("write non-compact summary block");

        // Opening the image must succeed on the non-compact summary path with
        // CP_CRC_RECOVERY_FLAG set and summary.footer.check_sum == 0.
        let f2fs = F2fsReader::open_device(device.clone()).await.expect("open non-compact ok");
        let reopened_ver = f2fs.checkpoint().header.checkpoint_ver;
        let reopened_flags = f2fs.checkpoint().header.ckpt_flags;
        assert_eq!(f2fs.checkpoint_start_addr(), cp_start_block);
        assert_eq!(reopened_ver, orig_ver);
        assert_eq!(reopened_flags & CKPT_FLAG_COMPACT_SUMMARY, 0);
        assert_ne!(reopened_flags & CP_CRC_RECOVERY_FLAG, 0);
        assert_eq!(f2fs.nat().nat_journal, expected_journal);
        let root_entries = f2fs.readdir(f2fs.root_ino()).await.expect("readdir ok");
        assert!(!root_entries.is_empty());

        // An invalid summary footer entry_type (SUM_TYPE_NODE instead of SUM_TYPE_DATA) must fail.
        summary.footer.entry_type = 1;
        block.copy_from_slice(summary.as_bytes());
        device
            .write(summary_addr as u64 * BLOCK_SIZE as u64, block.as_ref())
            .await
            .expect("write invalid summary block");
        drop(block);
        assert!(F2fsReader::open_device(device).await.is_err());
    }

    #[fuchsia::test]
    async fn test_read_node_and_raw_block_bounds() {
        let device: Arc<dyn Device> = Arc::new(open_f2fs_test_image());
        let block_count = device.block_count();
        let mut f2fs = F2fsReader::open_device(device).await.expect("open ok");
        let main_start = f2fs.superblock().main_blkaddr;
        let main_end = f2fs.superblock().main_end_blkaddr().expect("main_end");

        // Out-of-bounds physical block read must fail.
        assert!(f2fs.read_raw_block(block_count as u32).await.is_err());

        // Node NAT entries with NULL_ADDR, NEW_ADDR, metadata-region, or out-of-range block
        // addresses, or zero ino, must be rejected by read_node.
        const TEST_NID: u32 = 9999;
        for bad_entry in [
            RawNatEntry { version: 0, ino: TEST_NID, block_addr: NULL_ADDR },
            RawNatEntry { version: 0, ino: TEST_NID, block_addr: NEW_ADDR },
            RawNatEntry { version: 0, ino: TEST_NID, block_addr: main_start - 1 },
            RawNatEntry { version: 0, ino: TEST_NID, block_addr: main_end },
            RawNatEntry { version: 0, ino: NULL_ADDR, block_addr: main_start },
        ] {
            f2fs.nat.nat_journal.insert(TEST_NID, bad_entry);
            assert!(
                f2fs.read_node(TEST_NID).await.is_err(),
                "read_node should reject {bad_entry:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_readdir_bounded_by_inode_size_while_verity_preserves_past_eof() {
        let device: Arc<dyn Device> = Arc::new(open_f2fs_test_image());
        let f2fs = F2fsReader::open_device(device.clone()).await.expect("open ok");

        // fs-verity files store Merkle/descriptor blocks past `header.size`, so `data_blocks()`
        // must still yield extents past EOF.
        let verity_ino =
            resolve_inode_path(&f2fs, "/verity/merkle_layers.dat").await.expect("resolve verity");
        let verity_inode = f2fs.read_inode(verity_ino).await.expect("load verity inode");
        let verity_eof_block = verity_inode.header.size.div_ceil(BLOCK_SIZE as u64) as u32;
        assert!(
            verity_inode.data_blocks().any(|e| e.logical_block_num >= verity_eof_block),
            "fs-verity inode should yield Merkle/descriptor extents past i_size"
        );

        // Shrink `/large_dir`'s `header.size` to 0 on disk while leaving its data blocks intact;
        // `readdir` must bound iteration to `header.size` and return no entries.
        let large_dir_ino =
            resolve_inode_path(&f2fs, "/large_dir").await.expect("resolve large_dir");
        let large_dir_inode = f2fs.read_inode(large_dir_ino).await.expect("load large_dir");
        assert!(large_dir_inode.data_blocks().next().is_some());
        let inode_blkaddr = large_dir_inode.block_addrs[0];
        drop(f2fs);

        let mut block = device.allocate_buffer(BLOCK_SIZE).await;
        let offset = inode_blkaddr as u64 * BLOCK_SIZE as u64;
        device.read(offset, block.as_mut()).await.expect("read dir inode");
        let mut data = block.to_vec();
        let size_offset = std::mem::offset_of!(inode::InodeHeader, size);
        data[size_offset..size_offset + std::mem::size_of::<u64>()]
            .copy_from_slice(&0u64.to_le_bytes());
        block.copy_from_slice(&data);
        device.write(offset, block.as_ref()).await.expect("write patched dir inode");
        drop(block);

        let f2fs = F2fsReader::open_device(device).await.expect("reopen ok");
        let patched_dir = f2fs.read_inode(large_dir_ino).await.expect("reload large_dir");
        assert!(patched_dir.data_blocks().next().is_some());
        assert!(f2fs.readdir(large_dir_ino).await.expect("readdir ok").is_empty());
    }

    #[fuchsia::test]
    async fn test_readdir_rejects_duplicate_dentry_block_address() {
        let device: Arc<dyn Device> = Arc::new(open_f2fs_test_image());
        let f2fs = F2fsReader::open_device(device.clone()).await.expect("open ok");
        let large_dir_ino =
            resolve_inode_path(&f2fs, "/large_dir").await.expect("resolve large_dir");
        let large_dir_inode = f2fs.read_inode(large_dir_ino).await.expect("load large_dir");
        let BlockAddr::Block(first_addr) = large_dir_inode.data_block_addr(0) else {
            panic!("expected allocated directory block");
        };
        let inode_blkaddr = large_dir_inode.block_addrs[0];
        let extra_size = large_dir_inode.extra.as_ref().map_or(0, |e| { e.extra_size } as usize);
        let addrs_offset = std::mem::size_of::<inode::InodeHeader>() + extra_size;
        drop(f2fs);

        let mut block = device.allocate_buffer(BLOCK_SIZE).await;
        let offset = inode_blkaddr as u64 * BLOCK_SIZE as u64;
        device.read(offset, block.as_mut()).await.expect("read dir inode");
        let mut data = block.to_vec();
        assert_eq!(
            u32::from_le_bytes(data[addrs_offset..addrs_offset + 4].try_into().unwrap()),
            first_addr
        );
        // Point logical block 1 to the same physical DentryBlock as logical block 0, and ensure
        // header.size spans at least 2 blocks.
        data[addrs_offset + 4..addrs_offset + 8].copy_from_slice(&first_addr.to_le_bytes());
        let size_offset = std::mem::offset_of!(inode::InodeHeader, size);
        let min_size = (2 * BLOCK_SIZE) as u64;
        let cur_size = u64::from_le_bytes(data[size_offset..size_offset + 8].try_into().unwrap());
        if cur_size < min_size {
            data[size_offset..size_offset + 8].copy_from_slice(&min_size.to_le_bytes());
        }
        block.copy_from_slice(&data);
        device.write(offset, block.as_ref()).await.expect("write patched dir inode");
        drop(block);

        let f2fs = F2fsReader::open_device(device).await.expect("reopen ok");
        let err = f2fs
            .readdir(large_dir_ino)
            .await
            .expect_err("duplicate directory block address must fail");
        assert!(
            err.to_string().contains("Duplicate directory block address"),
            "unexpected error: {err}"
        );
    }

    #[fuchsia::test]
    async fn test_read_data_and_compressed_block_bounds() {
        let f2fs = F2fsReader::open_device(Arc::new(open_f2fs_test_image())).await.expect("open");
        let main_blk = f2fs.superblock.main_blkaddr;
        let main_end = f2fs.superblock.main_end_blkaddr().expect("main_end");
        let block_count = f2fs.superblock.block_count as u32;

        let mut header = InodeHeader::new_zeroed();
        header.mode = Mode::RegularFile;
        header.flags = Flags::Compression;
        header.inline_flags = crate::InlineFlags::ExtraAttr;
        header.size = 8 * BLOCK_SIZE as u64;
        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = std::mem::size_of::<InodeExtraAttr>() as u16;
        extra.compression_algorithm = COMPRESS_ALGORITHM_LZ4;
        extra.log_cluster_size = 2;

        // Cluster 0: compressed (slot 0 marker, slot 1 payload, slot 2 NEW_ADDR, slot 3 NULL_ADDR).
        // Cluster 1: uncompressed (slot 4 valid block, slot 5 sparse NULL_ADDR).
        let mut inode = f2fs.read_inode(f2fs.root_ino()).await.expect("read root inode");
        inode.header = header;
        inode.extra = Some(extra);
        inode.inline_data = None;
        inode.inline_dentry = None;
        inode.i_addrs =
            vec![COMPRESS_ADDR, main_blk, NEW_ADDR, NULL_ADDR, main_blk, NULL_ADDR, 0, 0];
        inode.context = None;

        for slot in 0..4 {
            assert!(
                f2fs.read_data(&inode, slot).await.is_err(),
                "read_data must fail closed on compressed cluster slot {slot}"
            );
        }
        assert!(f2fs.read_data(&inode, 4).await.unwrap().is_some());
        assert!(f2fs.read_data(&inode, 5).await.unwrap().is_none());

        // `read_compressed_block_bytes` rejects sentinels and out-of-range addresses.
        for bad_addr in [NULL_ADDR, NEW_ADDR, COMPRESS_ADDR, main_blk - 1, main_end, block_count] {
            assert!(
                f2fs.read_compressed_block_bytes(&inode, 1, bad_addr).await.is_err(),
                "expected error for physical block {bad_addr}"
            );
        }
        assert_eq!(
            f2fs.read_compressed_block_bytes(&inode, 1, main_blk).await.unwrap().len(),
            BLOCK_SIZE
        );

        // Misplaced `COMPRESS_ADDR` on an uncompressed inode fails closed.
        inode.header.flags = Flags::empty();
        assert!(f2fs.read_data(&inode, 0).await.is_err());

        // `read_raw_symlink` rejects `COMPRESS_ADDR`.
        inode.header.mode = Mode::from_bits_retain(0o120000);
        inode.header.size = 4;
        assert!(f2fs.read_raw_symlink(&inode).await.is_err());
    }

    #[fuchsia::test]
    async fn test_max_ino() {
        let f2fs = F2fsReader::open_device(Arc::new(open_f2fs_test_image())).await.expect("open");
        let bitmap_blocks = (f2fs.checkpoint().nat_bitmap.len() as u64) * 8;
        let region_blocks =
            (f2fs.superblock().segment_count_nat as u64 / 2) * (BLOCKS_PER_SEGMENT as u64);
        let expected_max_ino =
            (bitmap_blocks.min(region_blocks) * crate::nat::NAT_ENTRY_PER_BLOCK as u64 - 1) as u32;
        assert_eq!(f2fs.max_ino(), expected_max_ino);

        // Every real inode in the test image (including the 2001 entries under `/large_dir`)
        // must be within `max_ino()`.
        let large_dir = resolve_inode_path(&f2fs, "/large_dir").await.expect("resolve large_dir");
        let entries = f2fs.readdir(large_dir).await.expect("readdir large_dir");
        assert!(entries.iter().any(|e| e.ino as usize > f2fs.checkpoint().nat_bitmap.len() * 8));
        for entry in &entries {
            assert!(entry.ino <= f2fs.max_ino());
        }
        assert!(f2fs.nat().get_nat_block_for_entry(f2fs.max_ino()).is_ok());
        assert!(f2fs.nat().get_nat_block_for_entry(f2fs.max_ino() + 1).is_err());
    }
}
