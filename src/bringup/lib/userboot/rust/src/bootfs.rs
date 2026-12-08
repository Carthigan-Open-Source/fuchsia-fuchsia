// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, anyhow, bail};
use std::fmt::Write as _;
use zx::{Name, Vmo};
use zx_libc::sanitizer::Log;

/// Extracts the BOOTFS VMO from the ZBI VMO, mapping only the pages containing the
/// `STORAGE_BOOTFS` item payload and decompressing it if needed.
pub fn get_bootfs_vmo(zbi_vmo: &Vmo, check_crc: bool, log: &mut Log) -> Result<Vmo, Error> {
    // SAFETY: the ZBI VMO is only read by userboot (and by nothing else at
    // this point in boot), and its mappings here are released before this
    // function returns.
    let zbi = zbitl::View::new(unsafe { zbitl::MapUnownedVmo::new(zbi_vmo) });
    let mut bootfs_item = None;
    for item in &zbi {
        let item = item?;
        if item.header.r#type == zbi::Type::STORAGE_BOOTFS {
            bootfs_item = Some(item);
            break;
        }
    }
    let item = bootfs_item.ok_or_else(|| anyhow!("StorageBootFs item not found in ZBI"))?;
    if item.header.length == 0 {
        bail!("StorageBootFs item has empty payload");
    }

    if check_crc && item.header.flags.contains(zbi::Flags::CRC32) {
        writeln!(log, "Checking BOOTFS item CRC32 {:#x}...", item.header.crc32)?;
        if let Err(e) = zbi.check_crc32(&item) {
            writeln!(log, "*** BOOTFS payload DOES NOT MATCH item CRC32! ***")?;
            return Err(e.into());
        }
        writeln!(log, "BOOTFS payload matches item CRC32.")?;
    }

    let size = item.uncompressed_len();
    if item.is_compressed() && size == 0 {
        bail!("Compressed BOOTFS item has uncompressed size 0");
    }
    let vmo = Vmo::create(size.into())?;
    // Pre-commit pages so that decompression writes into populated page tables instead of taking
    // individual page faults on each page of the output VMO.
    vmo.op_range(zx::VmoOp::COMMIT, 0, size.into())?;
    // SAFETY: `vmo` was just created and no other handle to it exists.
    let mut bootfs = unsafe { zbitl::MapOwnedVmo::new(vmo) };
    zbi.copy_item(&item, &mut bootfs, 0, zbitl::HeapScratch::new)?;

    let bootfs_vmo = bootfs.into_vmo();
    bootfs_vmo.set_name(&Name::new("uncompressed-bootfs")?)?;
    Ok(bootfs_vmo)
}

#[cfg(test)]
mod tests {
    use super::*;

    use zerocopy::IntoBytes as _;

    /// `ZBI_FLAGS_STORAGE_COMPRESSED`, from <lib/zbi-format/internal/storage.h>.
    const STORAGE_COMPRESSED: zbi::Flags = zbi::Flags::from_bits_retain(1);

    fn header(r#type: zbi::Type, extra: u32, flags: zbi::Flags) -> zbi::Header {
        zbi::Header {
            r#type,
            length: 0,
            extra,
            flags,
            reserved0: 0,
            reserved1: 0,
            magic: 0,
            crc32: 0,
        }
    }

    fn create_test_zbi_vmo_with_prefix(
        prefix_items: &[(zbi::Type, &[u8])],
        payload: &[u8],
        compressed: bool,
        uncompressed_len_override: Option<u32>,
        with_crc: bool,
        corrupt_crc: bool,
    ) -> Vmo {
        let mut image = zbitl::View::new(Vec::new());
        image.clear().unwrap();
        for &(ty, data) in prefix_items {
            image.append(header(ty, 0, zbi::Flags::empty()), data).unwrap();
        }

        let extra = uncompressed_len_override.unwrap_or(payload.len() as u32);
        let mut flags = if with_crc { zbi::Flags::CRC32 } else { zbi::Flags::empty() };
        let bootfs_offset = image.size_bytes().unwrap();
        if compressed {
            flags |= STORAGE_COMPRESSED;
            let mut compressed_buf = vec![0u8; zstd_safe::compress_bound(payload.len())];
            let compressed_len = zstd_safe::compress(&mut compressed_buf, payload, 1).unwrap();
            image
                .append(
                    header(zbi::Type::STORAGE_BOOTFS, extra, flags),
                    &compressed_buf[..compressed_len],
                )
                .unwrap();
        } else {
            image.append(header(zbi::Type::STORAGE_BOOTFS, extra, flags), payload).unwrap();
        }

        let mut zbi_bytes = image.into_storage();
        if with_crc && corrupt_crc {
            let crc_offset = bootfs_offset as usize + 28;
            let crc = u32::from_le_bytes(zbi_bytes[crc_offset..crc_offset + 4].try_into().unwrap());
            zbi_bytes[crc_offset..crc_offset + 4].copy_from_slice(&(!crc).to_le_bytes());
        }

        let vmo = Vmo::create(zbi_bytes.len() as u64).unwrap();
        vmo.write(&zbi_bytes, 0).unwrap();
        vmo
    }

    fn create_test_zbi_vmo(
        payload: &[u8],
        compressed: bool,
        uncompressed_len_override: Option<u32>,
        with_crc: bool,
        corrupt_crc: bool,
    ) -> Vmo {
        create_test_zbi_vmo_with_prefix(
            &[],
            payload,
            compressed,
            uncompressed_len_override,
            with_crc,
            corrupt_crc,
        )
    }

    #[fuchsia::test]
    fn test_get_bootfs_vmo_uncompressed() {
        let payload = b"uncompressed bootfs payload data";
        let zbi_vmo = create_test_zbi_vmo(payload, false, None, false, false);
        let mut log = Log::new();

        let bootfs_vmo = get_bootfs_vmo(&zbi_vmo, false, &mut log).unwrap();

        assert_eq!(zbi_vmo.info().unwrap().num_mappings, 0);
        assert_eq!(zbi_vmo.info().unwrap().num_children, 0);
        assert_eq!(bootfs_vmo.get_name().unwrap(), "uncompressed-bootfs");
        let mut read_back = vec![0u8; payload.len()];
        bootfs_vmo.read(&mut read_back, 0).unwrap();
        assert_eq!(&read_back, payload);
    }

    #[fuchsia::test]
    fn test_get_bootfs_vmo_compressed_with_crc() {
        let payload = vec![0x5au8; 8192];
        let zbi_vmo = create_test_zbi_vmo(&payload, true, None, true, false);
        let mut log = Log::new();

        let bootfs_vmo = get_bootfs_vmo(&zbi_vmo, true, &mut log).unwrap();

        assert_eq!(zbi_vmo.info().unwrap().num_mappings, 0);
        assert_eq!(zbi_vmo.info().unwrap().num_children, 0);
        assert_eq!(bootfs_vmo.info().unwrap().num_mappings, 0);
        assert_eq!(bootfs_vmo.get_name().unwrap(), "uncompressed-bootfs");
        let mut read_back = vec![0u8; payload.len()];
        bootfs_vmo.read(&mut read_back, 0).unwrap();
        assert_eq!(read_back, payload);
    }

    #[fuchsia::test]
    fn test_get_bootfs_vmo_after_non_page_aligned_prefix_items() {
        let dummy_kernel = vec![0xa5u8; 5000];
        let cmdline = b"userboot.next=bin/test";
        let payload = vec![0x3cu8; 6000];
        let zbi_vmo = create_test_zbi_vmo_with_prefix(
            &[(zbi::Type::DISCARD, &dummy_kernel), (zbi::Type::CMDLINE, cmdline)],
            &payload,
            true,
            None,
            true,
            false,
        );
        let mut log = Log::new();

        let zbi = zbitl::View::new(&zbi_vmo);
        let items = zbi.iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].header.r#type, zbi::Type::CMDLINE);
        let read_cmdline =
            zbi_vmo.read_to_vec::<u8>(items[1].payload, items[1].header.length.into()).unwrap();
        assert_eq!(&read_cmdline, cmdline);

        let bootfs_vmo = get_bootfs_vmo(&zbi_vmo, true, &mut log).unwrap();
        assert_eq!(zbi_vmo.info().unwrap().num_mappings, 0);
        assert_eq!(zbi_vmo.info().unwrap().num_children, 0);
        let mut read_back = vec![0u8; payload.len()];
        bootfs_vmo.read(&mut read_back, 0).unwrap();
        assert_eq!(read_back, payload);
    }

    #[fuchsia::test]
    fn test_get_bootfs_vmo_crc_mismatch() {
        let payload = b"bootfs payload with bad crc";
        let zbi_vmo = create_test_zbi_vmo(payload, false, None, true, true);
        let mut log = Log::new();

        let error = get_bootfs_vmo(&zbi_vmo, true, &mut log).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<zbitl::Error<zx::Status>>(),
                Some(zbitl::Error::InvalidCrc32 { .. })
            ),
            "{error:?}"
        );
    }

    #[fuchsia::test]
    fn test_get_bootfs_vmo_compressed_zero_size() {
        let payload = b"non-empty";
        let zbi_vmo = create_test_zbi_vmo(payload, true, Some(0), false, false);
        let mut log = Log::new();

        let res = get_bootfs_vmo(&zbi_vmo, false, &mut log);
        assert!(res.is_err());
    }

    #[fuchsia::test]
    fn test_zbi_container_header_validation() {
        let payload = b"bootfs payload";
        let zbi_vmo = create_test_zbi_vmo(payload, false, None, false, false);
        let orig_header = zbitl::View::new(&zbi_vmo).container_header().unwrap();
        let mut log = Log::new();

        /// Asserts that `get_bootfs_vmo` rejects the ZBI with a container
        /// header error.
        fn assert_rejected(zbi_vmo: &Vmo, log: &mut Log) {
            let error = get_bootfs_vmo(zbi_vmo, false, log).unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<zbitl::Error<zx::Status>>(),
                    Some(
                        zbitl::Error::UnexpectedCrc32Flag { .. }
                            | zbitl::Error::MisalignedContainerLength { .. }
                    )
                ),
                "{error:?}"
            );
        }

        // Container header must not have ZBI_FLAGS_CRC32 set.
        let mut header_with_crc = orig_header;
        header_with_crc.flags |= zbi::Flags::CRC32;
        header_with_crc.crc32 = 0x1234_5678;
        zbi_vmo.write(header_with_crc.as_bytes(), 0).unwrap();
        assert_rejected(&zbi_vmo, &mut log);

        // Container header length must be a multiple of ZBI_ALIGNMENT.
        let mut header_unaligned_len = orig_header;
        header_unaligned_len.length -= 1;
        zbi_vmo.write(header_unaligned_len.as_bytes(), 0).unwrap();
        assert_rejected(&zbi_vmo, &mut log);
    }
}
