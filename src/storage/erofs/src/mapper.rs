// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{ErofsError, ErofsFilesystem, FileNode, InodeDataLayout};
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
    /// Driver-backed pager VMOs (`FlatPlain` and `FlatInline`) are cached in `vmos_by_nid` for the
    /// lifetime of the `VolumeMapper` so that their driver mappings stay registered even if a VFS
    /// node is evicted while a process still has the VMO mapped, and so subsequent opens reuse the
    /// existing VMO. Anonymous VMOs created for empty or compressed files (`key == None`) are
    /// returned directly so their memory can be reclaimed once the caller drops the VMO.
    pub fn get_or_create_vmo(
        &self,
        fs: &ErofsFilesystem,
        node: &FileNode,
    ) -> Result<zx::Vmo, zx::Status> {
        let nid = node.nid();
        if let Some(vmo) = self.vmos_by_nid.lock().get(&nid) {
            return vmo.duplicate_handle(zx::Rights::SAME_RIGHTS);
        }

        let (vmo, key) = self.create_vmo_internal(fs, node)?;
        let Some(key) = key else {
            return Ok(vmo);
        };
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
    ) -> Result<(zx::Vmo, Option<u64>), zx::Status> {
        let size = node.size();
        let block_size = fs.block_size();
        let read_only_rights = zx::Rights::VMO_DEFAULT - zx::Rights::WRITE;

        if size == 0 {
            let vmo = zx::Vmo::create(0)?.replace_handle(read_only_rights)?;
            return Ok((vmo, None));
        }

        let backing_offset = |rel_offset: u64| {
            self.file_offset.checked_add(rel_offset).ok_or(zx::Status::IO_DATA_INTEGRITY)
        };

        let extents = match node.data_layout() {
            InodeDataLayout::FlatPlain => {
                let rel_offset = node
                    .blkaddr_offset(block_size, 0)
                    .map_err(|e| ErofsError::from(e).to_status())?;
                let length = size
                    .checked_next_multiple_of(block_size)
                    .ok_or(zx::Status::IO_DATA_INTEGRITY)?;
                vec![fmapping::FileExtent::Block(fmapping::BlockExtent {
                    offset: backing_offset(rel_offset)?,
                    length,
                })]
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
                extents
            }
            InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact => {
                let vmo = zx::Vmo::create(size)?;
                let mut buf = vec![0u8; size as usize];
                fs.read_file_range(node, 0, &mut buf).map_err(ErofsError::to_status)?;
                vmo.write(&buf, 0)?;
                let vmo = vmo.replace_handle(read_only_rights)?;
                return Ok((vmo, None));
            }
        };

        let (key, vmo) = self
            .session
            .create_vmo(size, &extents, zx::MonotonicInstant::INFINITE)
            .map_err(|_| zx::Status::PEER_CLOSED)
            .and_then(|r| {
                r.map_err(|raw| match zx::Status::err_from_raw(raw) {
                    zx::Status::INVALID_ARGS => zx::Status::IO_DATA_INTEGRITY,
                    status => status,
                })
            })?;

        match vmo.replace_handle(read_only_rights) {
            Ok(vmo) => Ok((vmo, Some(key))),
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
    use zerocopy::IntoBytes as _;
    use zerocopy::byteorder::little_endian::{U16 as LEU16, U32 as LEU32, U64 as LEU64};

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
}
