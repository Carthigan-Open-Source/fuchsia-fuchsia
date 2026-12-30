// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{ErofsError, ErofsFilesystem, FeatureIncompat, FileNode, InodeDataLayout};
use fidl_fuchsia_storage_mapping as fmapping;
use fuchsia_sync::Mutex;
use std::collections::HashMap;

/// Manages a `fuchsia.storage.mapping/FileSession` for an EROFS volume.
pub struct VolumeMapper {
    session: fmapping::FileSessionSynchronousProxy,
    vmos_by_nid: Mutex<HashMap<u64, zx::Vmo>>,

    // Byte offset of the start of the EROFS image within the backing file.
    file_offset: u64,
}

impl VolumeMapper {
    /// Creates a new `VolumeMapper` over an established `FileSession`.
    pub fn new(session: fmapping::FileSessionSynchronousProxy, file_offset: u64) -> Self {
        Self { session, vmos_by_nid: Mutex::new(HashMap::new()), file_offset }
    }

    /// Returns a read-only VMO handle for `node`.
    ///
    /// Driver-backed pager VMOs (`FlatPlain`, `FlatInline`, `CompressedFull`, and
    /// `CompressedCompact`) are cached in `vmos_by_nid` for the lifetime of the `VolumeMapper` so
    /// that their driver mappings stay registered even if a VFS node is evicted while a process
    /// still has the VMO mapped, and so subsequent opens reuse the existing VMO. Empty files
    /// return an uncached anonymous 0-byte VMO directly.
    pub fn get_or_create_vmo(
        &self,
        fs: &ErofsFilesystem,
        node: &FileNode,
    ) -> Result<zx::Vmo, zx::Status> {
        let read_only_rights = zx::Rights::VMO_DEFAULT - zx::Rights::WRITE;
        if node.size() == 0 {
            return zx::Vmo::create(0)?.replace_handle(read_only_rights);
        }

        let nid = node.nid();
        if let Some(vmo) = self.vmos_by_nid.lock().get(&nid) {
            return vmo.duplicate_handle(zx::Rights::SAME_RIGHTS);
        }

        let (vmo, key) = self.create_vmo_internal(fs, node, read_only_rights)?;
        let mut vmos = self.vmos_by_nid.lock();
        if let Some(existing) = vmos.get(&nid) {
            let _ = self.session.close_vmo(key);
            return existing.duplicate_handle(zx::Rights::SAME_RIGHTS);
        }
        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        vmos.insert(nid, vmo);
        Ok(dup)
    }

    fn create_vmo_internal(
        &self,
        fs: &ErofsFilesystem,
        node: &FileNode,
        read_only_rights: zx::Rights,
    ) -> Result<(zx::Vmo, u64), zx::Status> {
        let size = node.size();
        let block_size = fs.block_size();

        let backing_offset = |rel_offset: u64| {
            self.file_offset.checked_add(rel_offset).ok_or(zx::Status::IO_DATA_INTEGRITY)
        };

        let result = match node.data_layout() {
            InodeDataLayout::FlatPlain => {
                let rel_offset = node
                    .blkaddr_offset(block_size, 0)
                    .map_err(|e| ErofsError::from(e).to_status())?;
                let length = size
                    .checked_next_multiple_of(block_size)
                    .ok_or(zx::Status::IO_DATA_INTEGRITY)?;
                let extents = [fmapping::FileExtent::Block(fmapping::BlockExtent {
                    offset: backing_offset(rel_offset)?,
                    length,
                })];
                self.session.create_vmo(size, &extents, zx::MonotonicInstant::INFINITE)
            }
            InodeDataLayout::FlatInline => {
                let full_blocks_len = (size / block_size) * block_size;
                let tail_len = size - full_blocks_len;
                let mut extents = Vec::with_capacity(2);
                if full_blocks_len > 0 {
                    let rel_offset = node
                        .blkaddr_offset(block_size, 0)
                        .map_err(|e| ErofsError::from(e).to_status())?;
                    extents.push(fmapping::FileExtent::Block(fmapping::BlockExtent {
                        offset: backing_offset(rel_offset)?,
                        length: full_blocks_len,
                    }));
                }
                if tail_len > 0 {
                    let inline_rel =
                        node.metadata_end_offset().map_err(|e| ErofsError::from(e).to_status())?;
                    extents
                        .push(fmapping::FileExtent::InlineTailOffset(backing_offset(inline_rel)?));
                }
                self.session.create_vmo(size, &extents, zx::MonotonicInstant::INFINITE)
            }
            InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact => {
                let zmap_spec = node
                    .zmap_spec(
                        self.file_offset,
                        block_size,
                        fs.feature_incompat().contains(FeatureIncompat::ZERO_PADDING),
                    )
                    .map_err(|e| ErofsError::from(e).to_status())?;
                let layout = match zmap_spec.layout {
                    erofs_zmap::ZmapLayout::Full => fmapping::ErofsZmapLayout::Full,
                    erofs_zmap::ZmapLayout::Compact4B => fmapping::ErofsZmapLayout::Compact4B,
                    erofs_zmap::ZmapLayout::Compact2B => fmapping::ErofsZmapLayout::Compact2B,
                };
                let fidl_spec = fmapping::ErofsCompressedSpec {
                    image_offset: zmap_spec.image_offset,
                    zmap_offset: zmap_spec.zmap_offset,
                    zmap_length: zmap_spec.zmap_length,
                    block_size: zmap_spec.block_size,
                    layout,
                    zero_padding: zmap_spec.zero_padding,
                };
                self.session.create_compressed_vmo(size, &fidl_spec, zx::MonotonicInstant::INFINITE)
            }
        };

        let (key, vmo) = result.map_err(|_| zx::Status::PEER_CLOSED).and_then(|r| {
            r.map_err(|raw| match zx::Status::err_from_raw(raw) {
                zx::Status::INVALID_ARGS => zx::Status::IO_DATA_INTEGRITY,
                status => status,
            })
        })?;

        match vmo.replace_handle(read_only_rights) {
            Ok(vmo) => Ok((vmo, key)),
            Err(status) => {
                let _ = self.session.close_vmo(key);
                Err(status)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::VecReader;
    use crate::{Node, format};
    use futures::TryStreamExt as _;
    use std::sync::Arc;
    use zerocopy::byteorder::little_endian::{U16 as LEU16, U32 as LEU32, U64 as LEU64};
    use zerocopy::{FromZeros, IntoBytes as _};

    fn make_test_fs() -> ErofsFilesystem {
        let block_size = 4096usize;
        let num_blocks = 8;
        let mut image = vec![0u8; num_blocks * block_size];

        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(7),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(num_blocks as u32),
            meta_block_addr: LEU32::new(1),
            xattr_block_addr: LEU32::new(0),
            uuid: [0; 16],
            volume_name: [0; 16],
            feature_incompat: LEU32::new(0),
            available_compr_algs: LEU16::new(0),
            extra_devices: LEU32::new(0),
            dirblkbits: 0,
            reserved: [0; 37],
        };
        image[1024..1024 + 128].copy_from_slice(sb.as_bytes());

        // Root dir at nid 0 (offset 4096)
        let root_inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(2),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(1),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4096..4096 + 32].copy_from_slice(root_inode.as_bytes());

        // nid 1 (offset 4128): FlatPlain file, 5000 bytes, starting at block 2 (offset 8192)
        let plain_inode = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::FlatPlain as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(5000),
            reserved_1: [0; 4],
            i_u: 2u32.to_le_bytes(),
            ino: LEU32::new(2),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4128..4128 + 32].copy_from_slice(plain_inode.as_bytes());

        // nid 2 (offset 4160): FlatInline tail-only file, 500 bytes (inline data at 4192..4692)
        let inline_tail_only = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::FlatInline as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(500),
            reserved_1: [0; 4],
            i_u: 0u32.to_le_bytes(),
            ino: LEU32::new(3),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4160..4160 + 32].copy_from_slice(inline_tail_only.as_bytes());

        // nid 20 (offset 4096 + 20 * 32 = 4736): FlatInline multi-extent file, 4096 + 300 bytes,
        // full block at block 4 (offset 16384), inline tail at 4768..5068
        let inline_multi = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::FlatInline as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(4096 + 300),
            reserved_1: [0; 4],
            i_u: 4u32.to_le_bytes(),
            ino: LEU32::new(4),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4736..4736 + 32].copy_from_slice(inline_multi.as_bytes());

        // nid 40 (offset 4096 + 40 * 32 = 5376): Empty file (0 bytes)
        let empty_inode = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::FlatPlain as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: 0u32.to_le_bytes(),
            ino: LEU32::new(5),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[5376..5376 + 32].copy_from_slice(empty_inode.as_bytes());

        // nid 42 (offset 4096 + 42 * 32 = 5440): Extended FlatPlain file with `size == u64::MAX`,
        // overflowing `checked_next_multiple_of(block_size)`.
        let overflow_inode = format::InodeExtended {
            format: LEU16::new(1 | ((InodeDataLayout::FlatPlain as u16) << 1)),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            reserved_1: [0; 2],
            size: LEU64::new(u64::MAX),
            i_u: 2u32.to_le_bytes(),
            ino: LEU32::new(6),
            uid: LEU32::new(0),
            gid: LEU32::new(0),
            mtime: LEU64::new(0),
            mtime_ns: LEU32::new(0),
            link_count: LEU32::new(1),
            reserved_2: [0; 16],
        };
        image[5440..5440 + 64].copy_from_slice(overflow_inode.as_bytes());

        // nid 44 (offset 4096 + 44 * 32 = 5504): FlatPlain file with out-of-bounds block address.
        let oob_inode = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::FlatPlain as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(4096),
            reserved_1: [0; 4],
            i_u: 999u32.to_le_bytes(),
            ino: LEU32::new(7),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[5504..5504 + 32].copy_from_slice(oob_inode.as_bytes());

        ErofsFilesystem::new(Arc::new(VecReader::new(image))).expect("parse test fs")
    }

    #[fuchsia::test]
    fn test_volume_mapper_extents_and_caching() {
        let fs = make_test_fs();
        let file_offset = 4096u64;
        let backing_end = file_offset + 8 * 4096;
        let created_vmos =
            Arc::new(Mutex::new(Vec::<(u64, u64, Vec<fmapping::FileExtent>)>::new()));
        let created_vmos_clone = created_vmos.clone();

        let (session, server_end) =
            fidl::endpoints::create_sync_proxy::<fmapping::FileSessionMarker>();
        std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                let mut next_key = 1u64;
                while let Ok(Some(req)) = stream.try_next().await {
                    match req {
                        fmapping::FileSessionRequest::CreateVmo { size, extents, responder } => {
                            if extents.iter().any(|e| {
                                matches!(
                                    e,
                                    fmapping::FileExtent::Block(fmapping::BlockExtent {
                                        offset,
                                        length,
                                    }) if offset.saturating_add(*length) > backing_end
                                )
                            }) {
                                let _ = responder.send(Err(zx::Status::INVALID_ARGS.into_raw()));
                                continue;
                            }
                            let key = next_key;
                            next_key += 1;
                            created_vmos_clone.lock().push((key, size, extents));
                            let vmo = zx::Vmo::create(size).unwrap();
                            let _ = responder.send(Ok((key, vmo)));
                        }
                        fmapping::FileSessionRequest::CloseVmo { .. } => {}
                        _ => unreachable!(),
                    }
                }
            });
        });
        let mapper = VolumeMapper::new(session, file_offset);

        // 1. Empty file (nid 40): creates 0-byte read-only VMO without any RPC, and does not retain
        // the anonymous VMO in `vmos_by_nid`.
        let Node::File(empty_node) = fs.node(40).unwrap() else { panic!() };
        let empty_vmo = mapper.get_or_create_vmo(&fs, &empty_node).unwrap();
        assert_eq!(empty_vmo.get_size().unwrap(), 0);
        assert!(!empty_vmo.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert!(created_vmos.lock().is_empty());
        assert!(!mapper.vmos_by_nid.lock().contains_key(&40));

        // 2. FlatPlain file (nid 1, 5000 bytes at block 2 = 8192):
        let Node::File(plain_node) = fs.node(1).unwrap() else { panic!() };
        let plain_vmo1 = mapper.get_or_create_vmo(&fs, &plain_node).unwrap();
        let plain_vmo2 = mapper.get_or_create_vmo(&fs, &plain_node).unwrap();
        assert_eq!(plain_vmo1.koid().unwrap(), plain_vmo2.koid().unwrap());
        assert!(mapper.vmos_by_nid.lock().contains_key(&1));
        assert!(!plain_vmo1.basic_info().unwrap().rights.contains(zx::Rights::WRITE));

        // 3. FlatInline tail-only file (nid 2, 500 bytes at inline offset 4160 + 32 = 4192):
        let Node::File(inline_node) = fs.node(2).unwrap() else { panic!() };
        let _inline_vmo = mapper.get_or_create_vmo(&fs, &inline_node).unwrap();

        // 4. FlatInline multi-extent file (nid 20, 4396 bytes: block 4 + inline offset 4768):
        let Node::File(multi_node) = fs.node(20).unwrap() else { panic!() };
        let _multi_vmo = mapper.get_or_create_vmo(&fs, &multi_node).unwrap();

        // 5. Corrupt sizes / out-of-bounds extents (`CreateVmo` returning `INVALID_ARGS`) map to
        // `IO_DATA_INTEGRITY`.
        for bad_nid in [42, 44] {
            let Node::File(bad_node) = fs.node(bad_nid).unwrap() else { panic!() };
            assert_eq!(
                mapper.get_or_create_vmo(&fs, &bad_node).unwrap_err(),
                zx::Status::IO_DATA_INTEGRITY
            );
        }

        assert_eq!(
            *created_vmos.lock(),
            vec![
                (
                    1,
                    5000,
                    vec![fmapping::FileExtent::Block(fmapping::BlockExtent {
                        offset: file_offset + 2 * 4096,
                        length: 8192,
                    })],
                ),
                (2, 500, vec![fmapping::FileExtent::InlineTailOffset(file_offset + 4192)]),
                (
                    3,
                    4396,
                    vec![
                        fmapping::FileExtent::Block(fmapping::BlockExtent {
                            offset: file_offset + 4 * 4096,
                            length: 4096,
                        }),
                        fmapping::FileExtent::InlineTailOffset(file_offset + 4768),
                    ],
                ),
            ]
        );
    }

    const COMPRESSED_FULL_NID: u64 = 1;
    const COMPRESSED_FULL_BLOCKS: usize = 2;
    const COMPRESSED_FULL_TAIL_BYTES: usize = 17;
    const COMPRESSED_FULL_LCLUSTERS: u32 = 3;
    const COMPACT_4B_NID: u64 = 4;
    const COMPACT_4B_BLOCKS: usize = 5;
    const COMPACT_2B_NID: u64 = 8;
    // 6-entry 4B alignment preamble (24 bytes) + one 16-entry 2B pack (32 bytes) = 56-byte zmap.
    const COMPACT_2B_BLOCKS: usize = 22;
    const EMPTY_COMPRESSED_NID: u64 = 16;

    fn make_compressed_test_fs(
        block_size_bits: u8,
        feature_incompat: FeatureIncompat,
    ) -> ErofsFilesystem {
        let block_size = 1usize << block_size_bits;
        let superblock_offset = format::SUPERBLOCK_OFFSET as usize;
        let superblock_size = std::mem::size_of::<format::SuperBlock>();
        let inode_slot_size = format::INODE_SLOT_SIZE as usize;
        let compact_inode_size = std::mem::size_of::<format::InodeCompact>();
        let compression_header_size = std::mem::size_of::<format::CompressionMapHeader>();
        // Ensure the superblock fits cleanly before the metadata block.
        let meta_block_addr = ((superblock_offset + superblock_size).next_multiple_of(block_size)
            / block_size)
            .max(1);
        let num_blocks = meta_block_addr + 8;
        let mut image = vec![0u8; num_blocks * block_size];
        let meta_base = meta_block_addr * block_size;

        let superblock = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            block_size_bits,
            inode_count: LEU64::new(5),
            blocks: LEU32::new(num_blocks as u32),
            meta_block_addr: LEU32::new(meta_block_addr as u32),
            feature_incompat: LEU32::new(feature_incompat.bits()),
            ..FromZeros::new_zeroed()
        };
        image[superblock_offset..superblock_offset + superblock_size]
            .copy_from_slice(superblock.as_bytes());

        // Root dir at nid 0.
        let root_inode = format::InodeCompact {
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(2),
            ino: LEU32::new(1),
            ..FromZeros::new_zeroed()
        };
        image[meta_base..meta_base + compact_inode_size].copy_from_slice(root_inode.as_bytes());

        let mut next_ino = 2u32;
        let mut write_compressed_inode =
            |nid: u64,
             layout: InodeDataLayout,
             size: u32,
             compressed_blocks: u32,
             advisory_flags: u16| {
                let offset = meta_base + (nid as usize) * inode_slot_size;
                let ino = next_ino;
                next_ino += 1;
                let inode = format::InodeCompact {
                    format: LEU16::new((layout as u16) << 1),
                    mode: LEU16::new(0o100644),
                    link_count: LEU16::new(1),
                    size: LEU32::new(size),
                    i_u: compressed_blocks.to_le_bytes(),
                    ino: LEU32::new(ino),
                    ..FromZeros::new_zeroed()
                };
                image[offset..offset + compact_inode_size].copy_from_slice(inode.as_bytes());
                let compression_header = format::CompressionMapHeader {
                    advisory_flags: LEU16::new(advisory_flags),
                    ..FromZeros::new_zeroed()
                };
                image[offset + compact_inode_size
                    ..offset + compact_inode_size + compression_header_size]
                    .copy_from_slice(compression_header.as_bytes());
            };

        write_compressed_inode(
            COMPRESSED_FULL_NID,
            InodeDataLayout::CompressedFull,
            (COMPRESSED_FULL_BLOCKS * block_size + COMPRESSED_FULL_TAIL_BYTES) as u32,
            1,
            0,
        );
        write_compressed_inode(
            COMPACT_4B_NID,
            InodeDataLayout::CompressedCompact,
            (COMPACT_4B_BLOCKS * block_size) as u32,
            2,
            0,
        );
        write_compressed_inode(
            COMPACT_2B_NID,
            InodeDataLayout::CompressedCompact,
            (COMPACT_2B_BLOCKS * block_size) as u32,
            3,
            crate::CompressionAdvise::COMPACTED_2B.bits(),
        );
        write_compressed_inode(EMPTY_COMPRESSED_NID, InodeDataLayout::CompressedFull, 0, 0, 0);

        ErofsFilesystem::new(Arc::new(VecReader::new(image))).expect("parse compressed test fs")
    }

    #[fuchsia::test]
    fn test_volume_mapper_compressed_vmos() {
        const BLOCK_SIZE_4K: u64 = 4096;
        const BLOCK_SIZE_512: u64 = 512;
        let fs_4k = make_compressed_test_fs(12, FeatureIncompat::ZERO_PADDING);
        fn spawn_compressed_vmo_server() -> (
            fmapping::FileSessionSynchronousProxy,
            Arc<Mutex<Vec<(u64, u64, fmapping::ErofsCompressedSpec)>>>,
            Arc<Mutex<Option<zx::Status>>>,
        ) {
            let created = Arc::new(Mutex::new(Vec::new()));
            let created_clone = created.clone();
            let next_error = Arc::new(Mutex::new(Option::<zx::Status>::None));
            let next_error_clone = next_error.clone();
            let (session, server_end) =
                fidl::endpoints::create_sync_proxy::<fmapping::FileSessionMarker>();
            std::thread::spawn(move || {
                let mut executor = fuchsia_async::LocalExecutor::default();
                executor.run_singlethreaded(async move {
                    let mut stream = server_end.into_stream();
                    let mut next_key = 1u64;
                    while let Ok(Some(req)) = stream.try_next().await {
                        match req {
                            fmapping::FileSessionRequest::CreateCompressedVmo {
                                size,
                                spec,
                                responder,
                            } => {
                                if let Some(err) = next_error_clone.lock().take() {
                                    let _ = responder.send(Err(err.into_raw()));
                                    continue;
                                }
                                let key = next_key;
                                next_key += 1;
                                created_clone.lock().push((key, size, spec));
                                let vmo = zx::Vmo::create(size).unwrap();
                                let _ = responder.send(Ok((key, vmo)));
                            }
                            fmapping::FileSessionRequest::CloseVmo { .. } => {}
                            _ => unreachable!("unexpected FileSessionRequest"),
                        }
                    }
                });
            });
            (session, created, next_error)
        }

        let file_offset = 8192u64;
        let (session, created, _next_error) = spawn_compressed_vmo_server();
        let mapper = VolumeMapper::new(session, file_offset);

        // 1. CompressedFull: cached in `vmos_by_nid`, read-only rights, exact spec.
        let Node::File(full_node) = fs_4k.node(COMPRESSED_FULL_NID).unwrap() else { panic!() };
        let full_vmo1 = mapper.get_or_create_vmo(&fs_4k, &full_node).unwrap();
        let full_vmo2 = mapper.get_or_create_vmo(&fs_4k, &full_node).unwrap();
        assert_eq!(full_vmo1.koid().unwrap(), full_vmo2.koid().unwrap());
        assert!(mapper.vmos_by_nid.lock().contains_key(&COMPRESSED_FULL_NID));
        assert!(!full_vmo1.basic_info().unwrap().rights.contains(zx::Rights::WRITE));

        // 2. CompressedCompact 4B and 2B.
        let Node::File(compact_4b_node) = fs_4k.node(COMPACT_4B_NID).unwrap() else { panic!() };
        let _compact_4b_vmo = mapper.get_or_create_vmo(&fs_4k, &compact_4b_node).unwrap();
        let Node::File(compact_2b_node) = fs_4k.node(COMPACT_2B_NID).unwrap() else { panic!() };
        let _compact_2b_vmo = mapper.get_or_create_vmo(&fs_4k, &compact_2b_node).unwrap();

        // 0-byte compressed inode returns an uncached empty read-only VMO without calling
        // `zmap_spec` or issuing a `CreateCompressedVmo` RPC.
        let Node::File(empty_node) = fs_4k.node(EMPTY_COMPRESSED_NID).unwrap() else { panic!() };
        let empty_vmo = mapper.get_or_create_vmo(&fs_4k, &empty_node).unwrap();
        assert_eq!(empty_vmo.get_size().unwrap(), 0);
        assert!(!empty_vmo.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert!(!mapper.vmos_by_nid.lock().contains_key(&EMPTY_COMPRESSED_NID));

        let expected_full_zmap_offset = file_offset
            + BLOCK_SIZE_4K
            + COMPRESSED_FULL_NID * format::INODE_SLOT_SIZE
            + std::mem::size_of::<format::InodeCompact>() as u64
            + format::LEGACY_MAP_HEADER_SIZE;
        let expected_full_zmap_length =
            COMPRESSED_FULL_LCLUSTERS * (std::mem::size_of::<format::LClusterIndex>() as u32);
        let recorded = created.lock().clone();
        assert_eq!(recorded.len(), 3);
        assert_eq!(
            recorded[0].1,
            (COMPRESSED_FULL_BLOCKS as u64) * BLOCK_SIZE_4K + COMPRESSED_FULL_TAIL_BYTES as u64
        );
        assert_eq!(
            recorded[0].2,
            fmapping::ErofsCompressedSpec {
                image_offset: file_offset,
                zmap_offset: expected_full_zmap_offset,
                zmap_length: expected_full_zmap_length,
                block_size: BLOCK_SIZE_4K as u32,
                layout: fmapping::ErofsZmapLayout::Full,
                zero_padding: true,
            }
        );
        assert_eq!(recorded[1].1, (COMPACT_4B_BLOCKS as u64) * BLOCK_SIZE_4K);
        assert_eq!(recorded[1].2.layout, fmapping::ErofsZmapLayout::Compact4B);
        assert_eq!(recorded[1].2.block_size, BLOCK_SIZE_4K as u32);
        assert!(recorded[1].2.zero_padding);
        assert_eq!(recorded[2].1, (COMPACT_2B_BLOCKS as u64) * BLOCK_SIZE_4K);
        assert_eq!(recorded[2].2.layout, fmapping::ErofsZmapLayout::Compact2B);
        assert_eq!(recorded[2].2.zmap_length, 56);
        assert_eq!(recorded[2].2.block_size, BLOCK_SIZE_4K as u32);

        // Client-side `zmap_spec` failure (overflowing `file_offset`) returns `IO_DATA_INTEGRITY`
        // with zero RPCs.
        let (overflow_session, overflow_created, _overflow_error) = spawn_compressed_vmo_server();
        let overflow_mapper = VolumeMapper::new(overflow_session, u64::MAX);
        assert_eq!(
            overflow_mapper.get_or_create_vmo(&fs_4k, &full_node).unwrap_err(),
            zx::Status::IO_DATA_INTEGRITY
        );
        assert!(overflow_created.lock().is_empty());

        // 3. Error mapping (`INVALID_ARGS -> IO_DATA_INTEGRITY`, `IO -> IO`) and 512-byte EROFS
        // block size support.
        let fs_512 = make_compressed_test_fs(9, FeatureIncompat::empty());
        let Node::File(node_512) = fs_512.node(COMPRESSED_FULL_NID).unwrap() else { panic!() };
        let (session_512, created_512, next_error_512) = spawn_compressed_vmo_server();
        let mapper_512 = VolumeMapper::new(session_512, 0);

        *next_error_512.lock() = Some(zx::Status::INVALID_ARGS);
        assert_eq!(
            mapper_512.get_or_create_vmo(&fs_512, &node_512).unwrap_err(),
            zx::Status::IO_DATA_INTEGRITY
        );

        *next_error_512.lock() = Some(zx::Status::IO);
        assert_eq!(mapper_512.get_or_create_vmo(&fs_512, &node_512).unwrap_err(), zx::Status::IO);

        let vmo_512 = mapper_512.get_or_create_vmo(&fs_512, &node_512).unwrap();
        let vmo_512_cached = mapper_512.get_or_create_vmo(&fs_512, &node_512).unwrap();
        assert_eq!(vmo_512.koid().unwrap(), vmo_512_cached.koid().unwrap());
        let recorded_512 = created_512.lock().clone();
        assert_eq!(recorded_512.len(), 1);
        assert_eq!(
            recorded_512[0].1,
            (COMPRESSED_FULL_BLOCKS as u64) * BLOCK_SIZE_512 + COMPRESSED_FULL_TAIL_BYTES as u64
        );
        assert_eq!(recorded_512[0].2.block_size, 512);
        assert!(!recorded_512[0].2.zero_padding);
        assert_eq!(recorded_512[0].2.layout, fmapping::ErofsZmapLayout::Full);

        // 4. Real `simple_lz4.erofs` image: `mixed_compression` goes through
        // `CreateCompressedVmo` and produces a spec that passes `erofs_zmap` validation.
        let image_bytes = std::fs::read("/pkg/data/simple_lz4.erofs").expect("read simple_lz4");
        let image_len = image_bytes.len() as u64;
        let lz4_fs =
            ErofsFilesystem::new(Arc::new(VecReader::new(image_bytes))).expect("parse simple_lz4");
        let root = lz4_fs.root_node();
        let Some(Node::File(mixed_node)) =
            lz4_fs.lookup(&root, "mixed_compression").expect("lookup mixed_compression")
        else {
            panic!("mixed_compression file not found");
        };
        let (lz4_session, lz4_specs, _lz4_error) = spawn_compressed_vmo_server();
        let lz4_mapper = VolumeMapper::new(lz4_session, 0);
        let _mixed_vmo = lz4_mapper.get_or_create_vmo(&lz4_fs, &mixed_node).unwrap();
        let specs = lz4_specs.lock().clone();
        assert_eq!(specs.len(), 1);
        let (_key, size, fidl_spec) = specs[0];
        let layout = match fidl_spec.layout {
            fmapping::ErofsZmapLayout::Full => erofs_zmap::ZmapLayout::Full,
            fmapping::ErofsZmapLayout::Compact4B => erofs_zmap::ZmapLayout::Compact4B,
            fmapping::ErofsZmapLayout::Compact2B => erofs_zmap::ZmapLayout::Compact2B,
            _ => panic!("unknown layout"),
        };
        let zmap_spec = erofs_zmap::ErofsZmapSpec {
            image_offset: fidl_spec.image_offset,
            zmap_offset: fidl_spec.zmap_offset,
            zmap_length: fidl_spec.zmap_length,
            file_size: size,
            block_size: fidl_spec.block_size,
            layout,
            zero_padding: fidl_spec.zero_padding,
        };
        zmap_spec.validate(image_len).expect("valid zmap spec for simple_lz4.erofs");
    }
}
