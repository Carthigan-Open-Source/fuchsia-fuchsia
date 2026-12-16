// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Iris logical-to-physical partition mapping for [`paver_core::block::NamedBlockBoardPartitions`].

use paver_core::block::{
    NamedBlockBoardPartitions, NamedPhysicalPartitionMapper, open_any_matching_partition,
};
use paver_core::data_sink::{ZIRCON_A_PARTITION, ZIRCON_B_PARTITION};
use paver_core::partition::PartitionClient;
use std::num::NonZero;

const FVM_PARTITION: &str = "fvm";
const BOOT_A_PARTITION: &str = "boot_a";
const BOOT_B_PARTITION: &str = "boot_b";
const RECOVERY_ZBI_A_PARTITION: &str = "recovery_zbi_a";
const RECOVERY_ZBI_B_PARTITION: &str = "recovery_zbi_b";
const VENDOR_BOOT_A_PARTITION: &str = "vendor_boot_a";
const VENDOR_BOOT_B_PARTITION: &str = "vendor_boot_b";
const SUPER_PARTITION: &str = "super";
const SUPER_AND_USERDATA_PARTITION: &str = "super_and_userdata";

/// Candidate GPT partition names for the system volume (`"fvm"` / `"super"`) on Iris.
///
/// Depending on the `merge_super_and_userdata` board configuration (and whether `userdata` is
/// present on GPT), `gpt2` exposes either `"super"` or the composite `"super_and_userdata"`
/// partition (mutually exclusive).
const SUPER_PARTITION_CANDIDATES: &[&str] = &[SUPER_PARTITION, SUPER_AND_USERDATA_PARTITION];

/// Iris physical partition mapper, matching `IrisPartitioner` in `//src/firmware/paver/iris.cc`.
#[derive(Debug, Default)]
pub struct IrisPartitionMapper;

impl NamedPhysicalPartitionMapper for IrisPartitionMapper {
    async fn open_partition<P: PartitionClient + 'static>(
        &self,
        partition_name: &str,
        physical_part_opener: impl AsyncFn(&str) -> Result<P, zx::Status>,
    ) -> Result<Box<dyn PartitionClient>, zx::Status> {
        let physical_name = match partition_name {
            ZIRCON_A_PARTITION => BOOT_A_PARTITION,
            ZIRCON_B_PARTITION => BOOT_B_PARTITION,
            RECOVERY_ZBI_A_PARTITION => VENDOR_BOOT_A_PARTITION,
            RECOVERY_ZBI_B_PARTITION => VENDOR_BOOT_B_PARTITION,
            FVM_PARTITION | SUPER_PARTITION => {
                let client =
                    open_any_matching_partition(SUPER_PARTITION_CANDIDATES, physical_part_opener)
                        .await?;
                return Ok(Box::new(client));
            }
            name if (name.ends_with("_a") || name.ends_with("_b")) && name.len() > 2 => name,
            _ => {
                log::debug!(partition_name; "Unsupported partition on iris");
                return Err(zx::Status::NOT_SUPPORTED);
            }
        };
        let client = physical_part_opener(physical_name).await?;
        Ok(Box::new(client))
    }
}

/// [`NamedBlockBoardPartitions`] specialized for Iris.
pub type IrisBoardPartitions = NamedBlockBoardPartitions<IrisPartitionMapper>;

/// Bounce-buffer and transfer-VMO capacity (4 MiB) for Iris block partition I/O.
///
/// Selected from local `BlockDevice` throughput benchmarks on Iris UFS (64 MiB partition, 1 MiB
/// driver `max_transfer_bytes`): 4 MiB hits peak write throughput (~935 MiB/s vs. ~723 MiB/s at
/// 1 MiB and ~920 MiB/s at 8 MiB) and ~96% of peak read throughput (~1,037 MiB/s vs. ~1,079 MiB/s
/// at 8-16 MiB), while larger buffers regress copy cache locality with negligible I/O gain.
pub const BOUNCE_VMO_BYTES: NonZero<usize> = NonZero::new(4 * 1024 * 1024).unwrap();

#[cfg(test)]
mod tests {
    use super::*;
    use fake_block_client::FakeBlockClient;
    use paver_core::data_sink::{
        BOOTLOADER_A_PARTITION, BOOTLOADER_B_PARTITION, BOOTLOADER_R_PARTITION, VBMETA_A_PARTITION,
        VBMETA_B_PARTITION, VBMETA_R_PARTITION, ZIRCON_R_PARTITION,
    };
    use paver_core::partition::BlockPartitionClient;
    use std::cell::RefCell;

    const TEST_BLOCK_SIZE: u32 = 512;
    const TEST_BLOCK_COUNT: usize = 8;

    async fn fake_partition_client(
        block_count: usize,
    ) -> Result<BlockPartitionClient<FakeBlockClient>, zx::Status> {
        BlockPartitionClient::new(
            FakeBlockClient::new(TEST_BLOCK_SIZE, block_count),
            BOUNCE_VMO_BYTES,
            BOUNCE_VMO_BYTES,
        )
        .await
    }

    #[fuchsia::test]
    async fn test_iris_partition_mapping_and_unsupported_names() {
        let mapper = IrisPartitionMapper;

        for (input_name, expected_name) in [
            (ZIRCON_A_PARTITION, BOOT_A_PARTITION),
            (ZIRCON_B_PARTITION, BOOT_B_PARTITION),
            (BOOT_A_PARTITION, BOOT_A_PARTITION),
            (BOOT_B_PARTITION, BOOT_B_PARTITION),
            (RECOVERY_ZBI_A_PARTITION, VENDOR_BOOT_A_PARTITION),
            (RECOVERY_ZBI_B_PARTITION, VENDOR_BOOT_B_PARTITION),
            (VBMETA_A_PARTITION, VBMETA_A_PARTITION),
            (VBMETA_B_PARTITION, VBMETA_B_PARTITION),
            (BOOTLOADER_A_PARTITION, BOOTLOADER_A_PARTITION),
            (BOOTLOADER_B_PARTITION, BOOTLOADER_B_PARTITION),
            ("abl_a", "abl_a"),
            ("dtbo_b", "dtbo_b"),
        ] {
            let opened = RefCell::new(Vec::new());
            let res = mapper
                .open_partition(input_name, async |name| {
                    opened.borrow_mut().push(name.to_string());
                    fake_partition_client(TEST_BLOCK_COUNT).await
                })
                .await;
            assert!(res.is_ok(), "Expected {input_name:?} to succeed");
            assert_eq!(opened.into_inner(), vec![expected_name]);
        }

        for unsupported in [
            "",
            "_a",
            "_b",
            ZIRCON_R_PARTITION,
            VBMETA_R_PARTITION,
            "abl_r",
            "bootloader",
            BOOTLOADER_R_PARTITION,
            "abr_meta",
            "devinfo",
            SUPER_AND_USERDATA_PARTITION,
            "recovery_zbi_r",
            "unknown",
        ] {
            let opened = RefCell::new(Vec::new());
            let res = mapper
                .open_partition(unsupported, async |name| {
                    opened.borrow_mut().push(name.to_string());
                    fake_partition_client(TEST_BLOCK_COUNT).await
                })
                .await;
            assert_eq!(
                res.err(),
                Some(zx::Status::NOT_SUPPORTED),
                "Expected {unsupported:?} to be NOT_SUPPORTED"
            );
            assert!(opened.borrow().is_empty(), "Opener should not be called for {unsupported:?}");
        }

        // Errors returned by the underlying physical partition opener propagate unchanged.
        for status in [zx::Status::NOT_FOUND, zx::Status::IO] {
            let res = mapper
                .open_partition(ZIRCON_A_PARTITION, async |_name| {
                    Err::<BlockPartitionClient<FakeBlockClient>, _>(status)
                })
                .await;
            assert_eq!(res.err(), Some(status));
        }
    }

    #[fuchsia::test]
    async fn test_iris_super_partition_candidates() {
        let mapper = IrisPartitionMapper;

        // Logical "fvm" and "super" resolve to whichever of "super" or "super_and_userdata"
        // exists on storage.
        for (present_name, block_count) in
            [(SUPER_PARTITION, 8usize), (SUPER_AND_USERDATA_PARTITION, 16usize)]
        {
            for input_name in [FVM_PARTITION, SUPER_PARTITION] {
                let client = mapper
                    .open_partition(input_name, async |name| {
                        if name == present_name {
                            fake_partition_client(block_count).await
                        } else {
                            Err(zx::Status::NOT_FOUND)
                        }
                    })
                    .await
                    .unwrap_or_else(|e| {
                        panic!("Expected {input_name:?} -> {present_name:?} to succeed: {e:?}")
                    });
                assert_eq!(
                    client.partition_size().unwrap(),
                    TEST_BLOCK_SIZE as u64 * block_count as u64,
                );
            }
        }

        // When neither candidate exists, both are probed and NOT_FOUND is returned.
        let probed = RefCell::new(Vec::new());
        let err = mapper
            .open_partition(SUPER_PARTITION, async |name| {
                probed.borrow_mut().push(name.to_string());
                Err::<BlockPartitionClient<FakeBlockClient>, _>(zx::Status::NOT_FOUND)
            })
            .await
            .err();
        assert_eq!(err, Some(zx::Status::NOT_FOUND));
        let mut probed = probed.into_inner();
        probed.sort();
        assert_eq!(probed, vec![SUPER_PARTITION, SUPER_AND_USERDATA_PARTITION]);

        // Non-NOT_FOUND errors from a candidate propagate instead of being masked.
        let err = mapper
            .open_partition(SUPER_PARTITION, async |name| {
                if name == SUPER_AND_USERDATA_PARTITION {
                    Err::<BlockPartitionClient<FakeBlockClient>, _>(zx::Status::IO)
                } else {
                    Err(zx::Status::NOT_FOUND)
                }
            })
            .await
            .err();
        assert_eq!(err, Some(zx::Status::IO));
    }
}
