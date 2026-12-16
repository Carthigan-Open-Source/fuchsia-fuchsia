// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error, anyhow, bail, ensure};
use assembled_system::Image;
use assembly_partitions_config::{Partition, PartitionsConfig, Slot};
use byteorder::{BigEndian, WriteBytesExt};
use camino::{Utf8Path, Utf8PathBuf};
use fatfs::{FsOptions, NullTimeProvider, OemCpConverter, TimeProvider};
use gpt::partition_types::{OperatingSystem, Type as PartType};
use gpt::{DiskDevice, GptDisk};
use product_bundle::{LoadedProductBundle, ProductBundle};
use rand::{Rng as _, SeedableRng as _};
use rand_xorshift::XorShiftRng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use zerocopy::{Immutable, IntoBytes};

pub mod args;
use args::{Arch, BootPart, TopLevel};

const GUID_BOOTLOADER_STRING: PartType = PartType {
    guid: uuid::uuid!("5ECE94FE-4C86-11E8-A15B-480FCF35F8E6"),
    os: OperatingSystem::None,
};
const GPT_ZIRCON_ABR_TYPE_GUID: PartType = PartType {
    guid: uuid::uuid!("9B37FFF6-2E58-466A-983A-F7926D0B04E0"),
    os: OperatingSystem::None,
};
const GPT_VBMETA_ABR_TYPE_GUID: PartType = PartType {
    guid: uuid::uuid!("421A8BFC-85D9-4D85-ACDA-B64EEC0133E9"),
    os: OperatingSystem::None,
};
const GPT_DURABLE_BOOT_TYPE_GUID: PartType = PartType {
    guid: uuid::uuid!("A409E16B-78AA-4ACC-995C-302352621A41"),
    os: OperatingSystem::None,
};
const INSTALLER_GUID: PartType = PartType {
    guid: uuid::uuid!("4DCE98CE-E77E-45C1-A863-CAF92F1330C1"),
    os: OperatingSystem::None,
};
const GPT_FVM_TYPE_GUID: PartType = PartType {
    guid: uuid::uuid!("49FD7CB8-DF15-4E73-B9D9-992070127F0F"),
    os: OperatingSystem::None,
};

/// On QEMU, the bootloader will look for an EFI application commandline in this partition, to
/// allow tests to control the boot mode.
///
/// The bootloader will match against the partition name; the type GUID doesn't matter.
const QEMU_COMMANDLINE_PARTITION_NAME: &str = "qemu-commandline";
const QEMU_COMMANDLINE_PARTITION_SIZE: u64 = 1024;
const QEMU_COMMANDLINE_PARTITION_GUID: PartType = PartType {
    guid: uuid::uuid!("F5F38420-F848-423C-9945-3D845492A05A"),
    os: OperatingSystem::None,
};

// The relevant part of the product bundle metadata schema, as realized by
// entries in the product_bundles.json build API module.
#[derive(Deserialize, Serialize)]
struct ProductBundleMetadata {
    name: String,
    path: Utf8PathBuf,
}

// Shift takes something that implements Read + Write + Seek and offsets it by `offset`.  This is
// used to allow fatfs to read the ESP partition.  There are no checks to ensure that fatfs doesn't
// escape the partition, but that shouldn't happen.
struct Shift<T> {
    inner: T,
    offset: u64,
}

impl<T: Seek> Shift<T> {
    fn new(mut inner: T, offset: u64) -> Self {
        assert_eq!(inner.seek(SeekFrom::Start(offset)).unwrap(), offset);
        Self { inner, offset }
    }
}

impl<T: Read> Read for Shift<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<T: Write> Write for Shift<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Seek> Seek for Shift<T> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match pos {
            SeekFrom::Start(offset) => {
                Ok(self.inner.seek(SeekFrom::Start(offset + self.offset))? - self.offset)
            }
            SeekFrom::End(_) => panic!("Not supported"),
            SeekFrom::Current(offset) => {
                Ok(self.inner.seek(SeekFrom::Current(offset))? - self.offset)
            }
        }
    }
}

fn get_product_bundle_partitions(path: &Utf8Path) -> Result<PartitionsConfig, Error> {
    let product_bundle = LoadedProductBundle::try_load_from(path)?;

    match product_bundle.into() {
        ProductBundle::V2(pb) => Ok(pb.partitions),
    }
}

fn get_bootloader_partition_name(partitions: &Option<PartitionsConfig>) -> Result<&str, Error> {
    if let Some(partitions) = &partitions {
        match &partitions.bootloader_partitions[..] {
            [bootloader_partition] => {
                if let Some(name) = &bootloader_partition.name {
                    return Ok(name);
                } else {
                    bail!("product bundle bootloader partition doesn't have a name");
                }
            }
            [] => bail!("product bundle doesn't have any bootloader partitions"),
            _ => bail!("product bundles with multiple bootloader partitions is not supported"),
        }
    }

    Ok("bootloader")
}

fn get_zbi_partition_name(
    partitions: &Option<PartitionsConfig>,
    partition_slot: Slot,
) -> Result<&str, Error> {
    let Some(partitions) = partitions else {
        return Ok(match partition_slot {
            Slot::A => "zircon_a",
            Slot::B => "zircon_b",
            Slot::R => "zircon_r",
        });
    };

    for partition in &partitions.partitions {
        if let Partition::ZBI { name, slot, .. } = &partition {
            if slot == &partition_slot {
                return Ok(name);
            }
        }
    }

    bail!("could not find ZBI partition name for slot {partition_slot:?}")
}

fn get_vbmeta_partition_name(
    partitions: &Option<PartitionsConfig>,
    partition_slot: Slot,
) -> Result<&str, Error> {
    let Some(partitions) = partitions else {
        return Ok(match partition_slot {
            Slot::A => "vbmeta_a",
            Slot::B => "vbmeta_b",
            Slot::R => "vbmeta_r",
        });
    };

    for partition in &partitions.partitions {
        if let Partition::VBMeta { name, slot, .. } = &partition {
            if slot == &partition_slot {
                return Ok(name);
            }
        }
    }

    bail!("could not find ZBI partition name for slot {partition_slot:?}")
}

/// Create a protective MBR
///
/// The disk size is the number of logical blocks on the disk.
fn write_protective_mbr<D>(disk: &mut D, disk_size: u64, block_size: u64) -> Result<usize, Error>
where
    D: DiskDevice,
{
    let mbr = gpt::mbr::ProtectiveMBR::with_lb_size(
        // The with_lb_size fn expects the disk size minus 1 block since the protected partition
        // begins at LBA 1, not 0.
        u32::try_from((disk_size - 1) / block_size).unwrap_or(0xffffffff),
    );
    Ok(mbr.overwrite_lba0(disk)?)
}

pub fn run(mut args: TopLevel) -> Result<(), Error> {
    check_args(&mut args)?;

    let product_bundle_partitions = if let Some(pbms_path) = &args.product_bundle {
        Some(get_product_bundle_partitions(pbms_path)?)
    } else {
        None
    };

    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(args.resize.is_some())
        .create(args.resize.is_some())
        .open(&args.disk_path)
        .context(format!("Failed to open output file {}", args.disk_path))?;

    let disk_size = if let Some(size) = args.resize {
        disk.set_len(size)?;
        size
    } else {
        disk.seek(SeekFrom::End(0))?
    };

    let mut config = gpt::GptConfig::new().writable(true);
    if let Some(block_size) = args.block_size {
        config = config.logical_block_size(block_size.try_into()?);
    }
    let mut gpt_disk = config.create_from_device(Box::new(&mut disk), None)?;
    gpt_disk.update_partitions(BTreeMap::new())?;

    let efi_partition_name = get_bootloader_partition_name(&product_bundle_partitions)?;
    let efi_part =
        add_partition(&mut gpt_disk, efi_partition_name, args.efi_size, GUID_BOOTLOADER_STRING)?;

    // If a QEMU commandline is specified, this tuple will hold (partition_range, contents).
    let qemu_commandline = match args.qemu_commandline {
        Some(ref commandline) => Some((
            add_partition(
                &mut gpt_disk,
                QEMU_COMMANDLINE_PARTITION_NAME,
                QEMU_COMMANDLINE_PARTITION_SIZE,
                QEMU_COMMANDLINE_PARTITION_GUID,
            )?,
            commandline,
        )),
        None => None,
    };

    struct Partitions {
        zircon_a: Range<u64>,
        vbmeta_a: Range<u64>,
        zircon_b: Range<u64>,
        vbmeta_b: Range<u64>,
        zircon_r: Range<u64>,
        vbmeta_r: Range<u64>,
        abr_meta: Range<u64>,
    }

    let block_size: u64 = gpt_disk.logical_block_size().clone().into();

    let abr_partitions = if !args.no_abr {
        let (b_abr_size, b_vbmeta_size) = if args.no_dup_abr || args.recovery_only {
            (block_size, block_size)
        } else {
            (args.abr_size, args.vbmeta_size)
        };
        let (r_abr_size, r_vbmeta_size) = if args.no_dup_abr {
            (block_size, block_size)
        } else {
            (args.abr_size, args.vbmeta_size)
        };
        Some(Partitions {
            zircon_a: add_partition(
                &mut gpt_disk,
                get_zbi_partition_name(&product_bundle_partitions, Slot::A)?,
                args.abr_size,
                GPT_ZIRCON_ABR_TYPE_GUID,
            )?,
            vbmeta_a: add_partition(
                &mut gpt_disk,
                get_vbmeta_partition_name(&product_bundle_partitions, Slot::A)?,
                args.vbmeta_size,
                GPT_VBMETA_ABR_TYPE_GUID,
            )?,
            zircon_b: add_partition(
                &mut gpt_disk,
                get_zbi_partition_name(&product_bundle_partitions, Slot::B)?,
                b_abr_size,
                GPT_ZIRCON_ABR_TYPE_GUID,
            )?,
            vbmeta_b: add_partition(
                &mut gpt_disk,
                get_vbmeta_partition_name(&product_bundle_partitions, Slot::B)?,
                b_vbmeta_size,
                GPT_VBMETA_ABR_TYPE_GUID,
            )?,
            zircon_r: add_partition(
                &mut gpt_disk,
                get_zbi_partition_name(&product_bundle_partitions, Slot::R)?,
                r_abr_size,
                GPT_ZIRCON_ABR_TYPE_GUID,
            )?,
            vbmeta_r: add_partition(
                &mut gpt_disk,
                get_vbmeta_partition_name(&product_bundle_partitions, Slot::R)?,
                r_vbmeta_size,
                GPT_VBMETA_ABR_TYPE_GUID,
            )?,
            abr_meta: add_partition(
                &mut gpt_disk,
                "durable_boot",
                args.vbmeta_size,
                GPT_DURABLE_BOOT_TYPE_GUID,
            )?,
        })
    } else {
        None
    };

    let fvm_part = if !args.ramdisk_only && !args.use_fxfs {
        let avail = gpt_disk
            .find_free_sectors()
            .iter()
            .map(|(_offset, length)| *length)
            .max()
            .ok_or_else(|| anyhow!("Not enough free space for system partition"))?
            * block_size;
        let size = std::cmp::min(avail, args.system_disk_size.unwrap_or(avail));
        if args.use_sparse_fvm {
            Some(add_partition(&mut gpt_disk, "storage-sparse", size, INSTALLER_GUID)?)
        } else {
            Some(add_partition(&mut gpt_disk, "fvm", size, GPT_FVM_TYPE_GUID)?)
        }
    } else {
        None
    };
    let fxfs_part = if !args.ramdisk_only && args.fxfs.is_some() {
        assert!(fvm_part.is_none(), "Can't have both FVM and Fxfs");
        let size = match args.system_disk_size {
            Some(size) => size,
            None => {
                gpt_disk
                    .find_free_sectors()
                    .iter()
                    .map(|(_offset, length)| *length)
                    .max()
                    .ok_or_else(|| anyhow!("Not enough free space for system partition"))?
                    * block_size
            }
        };
        // For now, we use the same name and type as FVM because the paver looks for this.
        Some(add_partition(&mut gpt_disk, "fvm", size, GPT_FVM_TYPE_GUID)?)
    } else {
        None
    };

    if let Some(seed) = &args.seed {
        let mut seed_bytes = [0; 16];
        for chunk in seed.as_bytes().chunks(16) {
            seed_bytes.iter_mut().zip(chunk.iter()).for_each(|(x, b)| *x ^= *b);
        }
        let mut rng = XorShiftRng::from_seed(seed_bytes);
        let mut bytes = [0; 16];

        rng.fill_bytes(&mut bytes);
        let uuid = uuid::Builder::from_bytes(bytes)
            .with_variant(uuid::Variant::RFC4122)
            .with_version(uuid::Version::Random)
            .into_uuid();

        gpt_disk.update_guid(Some(uuid));

        let mut partitions = gpt_disk.partitions().clone();
        for (_id, partition) in &mut partitions {
            rng.fill_bytes(&mut bytes);
            let uuid = uuid::Builder::from_bytes(bytes)
                .with_variant(uuid::Variant::RFC4122)
                .with_version(uuid::Version::Random)
                .into_uuid();
            partition.part_guid = uuid;
        }
        gpt_disk.update_partitions(partitions)?;
    }

    gpt_disk.write()?;

    write_protective_mbr(&mut disk, disk_size, block_size)?;

    let search_path = if let Some(build_dir) = &args.fuchsia_build_dir {
        // Use tools from the build directory over $PATH.
        let host_path = match args.host_arch {
            Arch::X64 => "host_x64",
            Arch::Arm64 => "host_arm64",
        };
        format!("{}/{}:{}", build_dir, host_path, std::env::var("PATH").unwrap_or(String::new()))
    } else {
        String::new()
    };

    let mut command = if let Some(p) = &args.mkfs_msdosfs {
        Command::new(p)
    } else {
        Command::new("mkfs-msdosfs")
    };

    // If a seed is provided, use a fixed timestamp.
    if args.seed.is_some() {
        command.arg("-T").arg("1661998826");
    }

    let output = command
        .arg("-@")
        .arg(format!("{}", efi_part.start))
        .arg("-S")
        .arg(format!("{}", args.efi_size + efi_part.start))
        .arg("-F")
        .arg("32")
        .arg("-L")
        .arg("ESP")
        .arg("-O")
        .arg("Fuchsia")
        .arg("-b")
        .arg(format!("{}", block_size))
        .arg(&args.disk_path)
        .env("PATH", &search_path)
        .output()
        .context("Failed to run mkfs-msdosfs")?;

    if !output.status.success() {
        bail!(
            "mkfs-msdosfs failed, stdout={}, stderr={}",
            std::str::from_utf8(&output.stdout).unwrap(),
            std::str::from_utf8(&output.stderr).unwrap()
        );
    }

    if args.seed.is_some() {
        write_esp_content(
            Shift::new(&mut disk, efi_part.start),
            &args,
            FsOptions::new().time_provider(NullTimeProvider::new()),
        )?;
    } else {
        write_esp_content(Shift::new(&mut disk, efi_part.start), &args, FsOptions::new())?;
    }

    if let Some((partition, contents)) = qemu_commandline {
        // Bootloader expects a nul-terminated string.
        let contents = CString::new(contents.as_bytes())?;
        let contents = contents.as_bytes_with_nul();
        let part_size = partition.end - partition.start;
        if contents.len() > part_size.try_into()? {
            bail!("QEMU commandline contents too large (max {})", part_size);
        }
        disk.write_all_at(contents, partition.start)?;
    }

    let preserve_holes = args.resize.is_some();

    if let Some(partitions) = abr_partitions {
        if args.recovery_only {
            copy_partition(
                &mut disk,
                partitions.zircon_r,
                &args.zircon_r.unwrap(),
                preserve_holes,
            )?;
            let vbmeta_r_start = partitions.vbmeta_r.start;
            if let Some(vbmeta_r) = &args.vbmeta_r {
                copy_partition(&mut disk, partitions.vbmeta_r, vbmeta_r, preserve_holes)?;
            }
            if args.resize.is_none() {
                // Clear stale data when reusing an untruncated existing disk/file;
                // truncated --resize images already leave these blocks as sparse zeros.
                let zeros = vec![0u8; block_size as usize];
                for part in [
                    &partitions.zircon_a,
                    &partitions.vbmeta_a,
                    &partitions.zircon_b,
                    &partitions.vbmeta_b,
                ] {
                    disk.write_all_at(&zeros, part.start)?;
                }
                if args.vbmeta_r.is_none() {
                    disk.write_all_at(&zeros, vbmeta_r_start)?;
                }
            }
        } else {
            copy_partition(
                &mut disk,
                partitions.zircon_a,
                &args.zircon_a.unwrap(),
                preserve_holes,
            )?;
            copy_partition(
                &mut disk,
                partitions.vbmeta_a,
                &args.vbmeta_a.unwrap(),
                preserve_holes,
            )?;
            if args.no_dup_abr {
                if args.resize.is_none() {
                    // Clear stale data when reusing an untruncated existing disk/file;
                    // truncated --resize images already leave these blocks as sparse zeros.
                    let zeros = vec![0u8; block_size as usize];
                    for part in [
                        &partitions.zircon_b,
                        &partitions.vbmeta_b,
                        &partitions.zircon_r,
                        &partitions.vbmeta_r,
                    ] {
                        disk.write_all_at(&zeros, part.start)?;
                    }
                }
            } else {
                copy_partition(
                    &mut disk,
                    partitions.zircon_b,
                    &args.zircon_b.unwrap(),
                    preserve_holes,
                )?;
                copy_partition(
                    &mut disk,
                    partitions.vbmeta_b,
                    &args.vbmeta_b.unwrap(),
                    preserve_holes,
                )?;
                copy_partition(
                    &mut disk,
                    partitions.zircon_r,
                    &args.zircon_r.unwrap(),
                    preserve_holes,
                )?;
                copy_partition(
                    &mut disk,
                    partitions.vbmeta_r,
                    &args.vbmeta_r.unwrap(),
                    preserve_holes,
                )?;
            }
        }
        write_abr(&mut disk, partitions.abr_meta.start, args.abr_boot, args.no_dup_abr)?;
    }

    if let Some(fvm_part) = fvm_part {
        if args.empty_system_disk {
            if args.verbose {
                println!("Allocating empty FVM partition in GPT image");
            }
            if args.resize.is_none() {
                // Clear stale FVM/Fxfs header blocks (and the 512 KiB Fxfs backup
                // superblock region) when reusing an untruncated existing disk/file;
                // truncated --resize images already leave blocks as sparse zeros.
                const FXFS_BACKUP_SUPERBLOCK_OFFSET: u64 = 512 * 1024;
                let fvm_len = fvm_part.end - fvm_part.start;
                let zeros = vec![0u8; std::cmp::min(fvm_len, 64 * 1024) as usize];
                disk.write_all_at(&zeros, fvm_part.start)?;
                if let Some(rem) =
                    fvm_len.checked_sub(FXFS_BACKUP_SUPERBLOCK_OFFSET).filter(|&r| r > 0)
                {
                    let backup_len = std::cmp::min(rem, zeros.len() as u64) as usize;
                    disk.write_all_at(
                        &zeros[..backup_len],
                        fvm_part.start + FXFS_BACKUP_SUPERBLOCK_OFFSET,
                    )?;
                }
            }
        } else {
            if args.verbose {
                println!("Populating FVM in GPT image");
            }
            if args.use_sparse_fvm {
                copy_partition(&mut disk, fvm_part, &args.sparse_fvm.unwrap(), preserve_holes)?;
            } else {
                let status = Command::new("fvm")
                    .arg(&args.disk_path)
                    .arg("create")
                    .arg("--offset")
                    .arg(format!("{}", fvm_part.start))
                    .arg("--length")
                    .arg(format!("{}", fvm_part.end - fvm_part.start))
                    .arg("--slice")
                    .arg("8388608")
                    .arg("--blob")
                    .arg(args.blob.unwrap())
                    .arg("--with-empty-minfs")
                    .env("PATH", &search_path)
                    .status()
                    .context("Failed to run fvm tool")?;
                ensure!(status.success(), "fvm tool failed");
            }
        }
    }

    if let Some(fxfs_part) = fxfs_part {
        copy_partition(&mut disk, fxfs_part, &args.fxfs.unwrap(), preserve_holes)?;
    }

    Ok(())
}

fn check_args(args: &mut TopLevel) -> Result<(), Error> {
    if args.ramdisk_only {
        if args.blob.is_some() || args.sparse_fvm.is_some() || args.use_sparse_fvm {
            bail!(
                "--ramdisk_only incompatible with --blob, --sparse-fvm and \
                   --use-sparse-fvm"
            );
        }
    } else if (args.blob.is_some()) && (args.sparse_fvm.is_some() || args.use_sparse_fvm) {
        bail!("--blob incompatbile with --use-sparse-fvm|--sparse-fvm");
    }

    if args.empty_system_disk
        && (args.ramdisk_only
            || args.sparse_fvm.is_some()
            || args.use_sparse_fvm
            || args.blob.is_some()
            || args.use_fxfs
            || args.fxfs.is_some())
    {
        bail!(
            "--empty-system-disk incompatible with --ramdisk-only, --blob, \
               --sparse-fvm, --use-sparse-fvm, --fxfs and --use-fxfs"
        );
    }

    if args.recovery_only {
        if args.no_abr {
            bail!("--recovery-only incompatible with --no-abr");
        }
        if args.no_dup_abr {
            bail!("--recovery-only incompatible with --no-dup-abr");
        }
        if !matches!(args.abr_boot, BootPart::BootR) {
            bail!("--recovery-only is only supported with --abr-boot r");
        }
    }

    if args.no_dup_abr {
        if args.no_abr {
            bail!("--no-dup-abr incompatible with --no-abr");
        }
        if !matches!(args.abr_boot, BootPart::BootA) {
            bail!("--no-dup-abr is only supported with --abr-boot a");
        }
    }

    if args.sparse_fvm.is_some() {
        args.use_sparse_fvm = true
    }

    if args.fuchsia_build_dir.is_none() {
        if let Ok(build_dir) = std::env::var("FUCHSIA_BUILD_DIR") {
            args.fuchsia_build_dir = Some(build_dir.into())
        }
    }

    let mut dependencies = vec![];

    if args.product_bundle.is_none() {
        args.product_bundle = get_build_product_bundle_path(args, &mut dependencies)?;
    };

    let product_bundle_path = if let Some(product_bundle_dir) = &args.product_bundle {
        Some(product_bundle_dir.join("product_bundle.json"))
    } else {
        None
    };
    // This is a separate statement so that 'product_bundle_path' lives long enough to provide a
    // value that can be referenced by 'dependencies' until the end of the fn.
    if let Some(path) = &product_bundle_path {
        dependencies.push(path.as_path());
    }

    // The order of precedence for file paths is as follows:
    //
    //  1) --zircon_[a|b], --vbmeta_[a|b], and fvm/fxfs image args first.
    //  2) --zbi, for both zircon_a and zircon_b.
    //  3) the images in the product bundle, and if using fxfs:
    //      a)  the sparse image
    //      b)  the full image (as it's being removed as an output)

    // Apply the --zbi argument to the zircon_[a|b] args, if it's been specified.
    if !args.recovery_only
        && let Some(path) = &args.zbi
    {
        args.zircon_a.get_or_insert_with(|| path.clone());
        if !args.no_dup_abr {
            args.zircon_b.get_or_insert_with(|| path.clone());
        }
    }

    // Apply --zedboot as a fallback for --zircon-r in --recovery-only mode before reading
    // product_bundle so explicit CLI --zedboot takes precedence over product_bundle.system_r,
    // while explicit CLI --zircon-r retains highest precedence.
    if args.recovery_only
        && let Some(path) = &args.zedboot
    {
        args.zircon_r.get_or_insert_with(|| path.clone());
    }

    // If there's a product bundle, use that for all remaining, unset, image paths.
    if let Some(product_bundle_dir) = &args.product_bundle {
        match LoadedProductBundle::try_load_from(product_bundle_dir)?.into() {
            ProductBundle::V2(product_bundle) => {
                // If the bundle contains images for slot b, use them for slot b args that haven't
                // been provided.
                if !args.no_dup_abr
                    && !args.recovery_only
                    && let Some(system_b) = product_bundle.system_b
                {
                    for image in &system_b {
                        match image {
                            Image::ZBI { path, .. } => {
                                args.zircon_b.get_or_insert_with(|| path.clone());
                            }
                            Image::VBMeta(utf8_path_buf) => {
                                args.vbmeta_b.get_or_insert_with(|| utf8_path_buf.clone());
                            }
                            _ => {}
                        }
                    }
                }

                // If the bundle contains images for slot a, use them for for slot a AND slot b args
                // that haven't been provided.
                if let Some(system_a) = product_bundle.system_a {
                    for image in &system_a {
                        match image {
                            Image::ZBI { path, .. } if !args.recovery_only => {
                                args.zircon_a.get_or_insert_with(|| path.clone());
                                if !args.no_dup_abr {
                                    args.zbi.get_or_insert_with(|| path.clone());
                                    args.zircon_b.get_or_insert_with(|| path.clone());
                                }
                            }
                            Image::VBMeta(utf8_path_buf) if !args.recovery_only => {
                                args.vbmeta_a.get_or_insert_with(|| utf8_path_buf.clone());
                                if !args.no_dup_abr {
                                    args.vbmeta_b.get_or_insert_with(|| utf8_path_buf.clone());
                                }
                            }

                            // Always set these paths if present in the product bundle, but they
                            // won't be used if args.ramdisk_only or args.empty_system_disk is true.
                            Image::FVMSparse(utf8_path_buf) if !args.empty_system_disk => {
                                args.sparse_fvm.get_or_insert_with(|| utf8_path_buf.clone());
                            }
                            Image::BlobFS { path, .. } if !args.empty_system_disk => {
                                args.blob.get_or_insert_with(|| path.clone());
                            }
                            Image::FxfsSparse { path, .. } if !args.empty_system_disk => {
                                args.fxfs.get_or_insert_with(|| path.clone());
                            }
                            _ => {}
                        }
                    }

                    if !args.empty_system_disk {
                        // fall back to the full (non-sparse) Fxfs image if we didn't find a
                        // sparse one.
                        if args.fxfs.is_none() {
                            args.fxfs = system_a.iter().find_map(|i| match i {
                                Image::Fxfs(path) => Some(path.clone()),
                                _ => None,
                            });
                        }

                        if !args.ramdisk_only && !args.use_sparse_fvm && args.blob.is_none() {
                            if args.fxfs.is_some() {
                                args.use_fxfs = true;
                            } else if args.sparse_fvm.is_none() {
                                // If the product bundle has no filesystem images in system_a (e.g.
                                // bringup), build a ramdisk-only UEFI volume.
                                args.ramdisk_only = true;
                            }
                        }
                    }
                }

                // And the recovery zbi
                if !args.no_dup_abr
                    && let Some(system_r) = product_bundle.system_r
                {
                    for image in &system_r {
                        match image {
                            Image::ZBI { path, .. } => {
                                if !args.recovery_only {
                                    args.zedboot.get_or_insert_with(|| path.clone());
                                }
                                args.zircon_r.get_or_insert_with(|| path.clone());
                            }
                            Image::VBMeta(utf8_path_buf) => {
                                args.vbmeta_r.get_or_insert_with(|| utf8_path_buf.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    };

    if args.bootloader.is_none() {
        if let Some(build_dir) = &args.fuchsia_build_dir {
            let bootloader_dir = match args.arch {
                Arch::X64 => build_dir.join("kernel.efi_x64"),
                Arch::Arm64 => build_dir.join("kernel.efi_arm64"),
            };
            let candidate = bootloader_dir.join("fuchsia-efi.efi");
            if candidate.exists() || args.product_bundle.is_none() {
                args.bootloader = Some(candidate);
            }
        } else if args.product_bundle.is_none() {
            bail!("Missing --bootloader");
        }
    }

    if let Some(bootloader) = &args.bootloader {
        dependencies.push(bootloader);
    }

    if !args.no_dup_abr && !args.recovery_only {
        ensure!(args.zbi.is_some(), "Missing --zbi");
        dependencies.push(args.zbi.as_ref().unwrap());
        ensure!(args.zedboot.is_some(), "Missing --zedboot");
        dependencies.push(args.zedboot.as_ref().unwrap());
    }

    if !args.no_abr {
        if args.recovery_only {
            ensure!(args.zircon_r.is_some(), "Missing --zircon-r");
            dependencies.push(args.zircon_r.as_ref().unwrap());
            if let Some(vbmeta_r) = &args.vbmeta_r {
                dependencies.push(vbmeta_r);
            }
        } else {
            ensure!(args.zircon_a.is_some(), "Missing --zircon_a");
            dependencies.push(args.zircon_a.as_ref().unwrap());
            ensure!(args.vbmeta_a.is_some(), "Missing --vbmeta_a");
            dependencies.push(args.vbmeta_a.as_ref().unwrap());
            if !args.no_dup_abr {
                ensure!(args.zircon_b.is_some(), "Missing --zircon_b");
                dependencies.push(args.zircon_b.as_ref().unwrap());
                ensure!(args.vbmeta_b.is_some(), "Missing --vbmeta_b");
                dependencies.push(args.vbmeta_b.as_ref().unwrap());
                ensure!(args.zircon_r.is_some(), "Missing --zircon_r");
                dependencies.push(args.zircon_r.as_ref().unwrap());
                ensure!(args.vbmeta_r.is_some(), "Missing --vbmeta_r");
                dependencies.push(args.vbmeta_r.as_ref().unwrap());
            }
        }
    }

    if !args.ramdisk_only && !args.empty_system_disk {
        if args.use_sparse_fvm {
            ensure!(args.sparse_fvm.is_some(), "Missing --sparse-fvm");
            dependencies.push(args.sparse_fvm.as_ref().unwrap());
        } else if args.use_fxfs {
            ensure!(args.fxfs.is_some(), "Missing --fxfs");
            dependencies.push(args.fxfs.as_ref().unwrap());
        } else {
            ensure!(args.blob.is_some(), "Missing --blob");
            dependencies.push(args.blob.as_ref().unwrap());
        }
    }

    if args.depfile {
        // Write a dependency file
        // The output file and dependencies needs to be relative to the build dir.
        let mut disk_path = args.disk_path.as_path();
        if let Some(build_dir) = &args.fuchsia_build_dir {
            if let Ok(dir) = disk_path.strip_prefix(build_dir) {
                disk_path = dir;
            }

            for dep in dependencies.iter_mut() {
                if let Ok(d) = dep.strip_prefix(build_dir) {
                    *dep = d;
                }
            }
        }
        let depfile = format!("{}.d", args.disk_path);
        std::fs::write(
            &depfile,
            format!(
                "{}: {}",
                disk_path,
                dependencies.iter().map(|dep| dep.as_str()).collect::<Vec<_>>().join(" ")
            ),
        )
        .context(format!("Failed to write {}", depfile))?;
    }

    Ok(())
}

fn get_build_product_bundle_path(
    args: &TopLevel,
    dependencies: &mut Vec<&Utf8Path>,
) -> Result<Option<Utf8PathBuf>, Error> {
    let Some(build_dir) = &args.fuchsia_build_dir else { return Ok(None) };
    let Some(name) = &args.product_bundle_name else { return Ok(None) };

    dependencies.push(Utf8Path::new("product_bundles.json"));
    let product_bundles_path = &build_dir.join(dependencies.last().unwrap());
    let f = match File::open(product_bundles_path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("{product_bundles_path} not found");
        }
        Err(err) => {
            return Err(err.into());
        }
    };

    let product_bundles: Vec<ProductBundleMetadata> = serde_json::from_reader(BufReader::new(f))?;
    match product_bundles.iter().find(|&pb| &pb.name == name) {
        None => Ok(None),
        Some(pb) => Ok(Some(build_dir.join(&pb.path))),
    }
}

fn read_file(path: impl AsRef<std::path::Path>) -> Result<Vec<u8>, Error> {
    std::fs::read(&path).context(format!("Failed to read {}", path.as_ref().display()))
}

// Adds a partition and returns the partition byte range.
fn add_partition<D: DiskDevice>(
    disk: &mut GptDisk<D>,
    name: &str,
    size: u64,
    part_type: PartType,
) -> Result<Range<u64>, Error> {
    ensure!(size > 0, "Failed to add {} partition: size must be greater than zero", name);
    let part_id = disk
        .add_partition(name, size, part_type, 0, None)
        .context(format!("Failed to add {} partition (size={})", name, size))?;
    Ok(part_range(disk, part_id))
}

fn read_bootloader_from_product_bundle(
    product_bundle_dir: &Utf8Path,
    bootloader_name: &str,
) -> Result<Vec<u8>, Error> {
    let ProductBundle::V2(pb) = LoadedProductBundle::try_load_from(product_bundle_dir)?.into();
    if pb.partitions.bootloader_partitions.is_empty() {
        bail!("product bundle has no bootloader partitions");
    }
    for bootloader_part in &pb.partitions.bootloader_partitions {
        let Ok(esp_file) = File::open(&bootloader_part.image) else {
            continue;
        };
        let Ok(fs) = fatfs::FileSystem::new(esp_file, FsOptions::new()) else {
            continue;
        };
        if let Ok(mut file) = fs.root_dir().open_file(&format!("EFI/BOOT/{}", bootloader_name)) {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    bail!("Could not find EFI/BOOT/{} in any bootloader partition", bootloader_name);
}

fn write_esp_content<TP: TimeProvider, OCC: OemCpConverter>(
    part: impl Read + Write + Seek,
    args: &TopLevel,
    options: FsOptions<TP, OCC>,
) -> Result<(), Error> {
    // If a seed is provided, all timestamps used will be the epoch.
    let fs = fatfs::FileSystem::new(part, options)?;

    {
        let root_dir = fs.root_dir();

        let bootloader_name = match args.arch {
            Arch::X64 => "bootx64.efi",
            Arch::Arm64 => "bootaa64.efi",
        };

        let bootloader_bytes = if let Some(bootloader) = &args.bootloader {
            read_file(bootloader)?
        } else if let Some(product_bundle_dir) = &args.product_bundle {
            read_bootloader_from_product_bundle(product_bundle_dir, bootloader_name)?
        } else {
            bail!("Missing --bootloader");
        };

        root_dir.create_dir("EFI")?;
        root_dir.create_dir("EFI/Google")?;
        root_dir.create_dir("EFI/Google/GSetup")?;
        root_dir
            .create_file("EFI/Google/GSetup/Boot")?
            .write_all(format!("efi\\boot\\{}", bootloader_name).as_bytes())?;

        root_dir.create_dir("EFI/BOOT")?;
        root_dir
            .create_file(&format!("EFI/BOOT/{}", bootloader_name))?
            .write_all(&bootloader_bytes)?;

        if args.no_abr {
            root_dir
                .create_file("zircon.bin")?
                .write_all(&read_file(args.zbi.as_ref().unwrap())?)?;
            root_dir
                .create_file("zedboot.bin")?
                .write_all(&read_file(args.zedboot.as_ref().unwrap())?)?;
        }

        if let Some(cmdline) = &args.cmdline {
            root_dir.create_file("cmdline")?.write_all(&read_file(cmdline)?)?;
        }
    }

    fs.unmount()?;

    Ok(())
}

const COPY_BUF_SIZE: usize = 256 * 1024;
const HOLE_BLOCK_SIZE: usize = 4096;

// Fold 64-byte chunks (`as_chunks::<64>()`) via bitwise OR so LLVM can emit branchless SIMD
// comparisons (e.g. SSE2 on x86-64) per cache line with early exit on non-zero chunks, while
// handling unaligned slices and arbitrary remainder lengths safely without heap allocation or
// `unsafe`.
fn is_all_zero(buf: &[u8]) -> bool {
    let (chunks, rem) = buf.as_chunks::<64>();
    chunks.iter().all(|c| c.iter().fold(0u8, |acc, &b| acc | b) == 0)
        && rem.iter().fold(0u8, |acc, &b| acc | b) == 0
}

fn read_up_to_eof<R: Read>(mut reader: R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn write_partition_slice(
    disk: &mut File,
    disk_offset: u64,
    data: &[u8],
    preserve_holes: bool,
) -> Result<(), Error> {
    if !preserve_holes {
        disk.write_all_at(data, disk_offset)?;
        return Ok(());
    }

    // Align zero checks to 4 KiB boundaries of `disk_offset` so unwritten 4 KiB
    // host filesystem blocks remain sparse holes even when `range.start` is
    // only 512-byte sector-aligned. Adjacent non-zero sub-blocks are coalesced
    // into a single `write_all_at` call.
    let mut pending_start: Option<usize> = None;
    let mut pos = 0;
    while pos < data.len() {
        let misalign = ((disk_offset + pos as u64) % HOLE_BLOCK_SIZE as u64) as usize;
        let step = std::cmp::min(data.len() - pos, HOLE_BLOCK_SIZE - misalign);
        let piece = &data[pos..pos + step];
        if is_all_zero(piece) {
            if let Some(start) = pending_start.take() {
                disk.write_all_at(&data[start..pos], disk_offset + start as u64)?;
            }
        } else if pending_start.is_none() {
            pending_start = Some(pos);
        }
        pos += step;
    }
    if let Some(start) = pending_start {
        disk.write_all_at(&data[start..data.len()], disk_offset + start as u64)?;
    }
    Ok(())
}

fn write_repeated_u32(
    disk: &mut File,
    disk_offset: u64,
    len: u64,
    value: u32,
    pattern_buf: &mut Vec<u8>,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let buf_bytes = std::cmp::min(len, COPY_BUF_SIZE as u64) as usize;
    let alloc_len = buf_bytes.next_multiple_of(4);
    pattern_buf.resize(alloc_len, 0);
    if value == 0 {
        pattern_buf.fill(0);
    } else {
        let pattern = value.to_le_bytes();
        for slot in pattern_buf.chunks_exact_mut(4) {
            slot.copy_from_slice(&pattern);
        }
    }
    let mut written = 0u64;
    while written < len {
        let to_write = std::cmp::min(len - written, buf_bytes as u64) as usize;
        disk.write_all_at(&pattern_buf[..to_write], disk_offset + written)?;
        written += to_write as u64;
    }
    Ok(())
}

// Copies the file at `source` path to the disk. `range` is the partition byte range.
// When `preserve_holes` is true (output file was freshly truncated + resized), skip
// `DontCare`, zero `Fill`, and 4 KiB-aligned all-zero sub-blocks so host sparse holes
// are preserved without allocating blocks. When false, write explicit zeros across
// `min(src_unsparsed_len, range_len)` so stale data on an existing disk/file is cleared.
fn copy_partition(
    disk: &mut File,
    range: Range<u64>,
    source: &Utf8Path,
    preserve_holes: bool,
) -> Result<(), Error> {
    let source_file = std::fs::File::open(source).context(format!("Failed to read {}", source))?;
    let mut reader = std::io::BufReader::new(source_file);
    let max_len = range.end.saturating_sub(range.start);

    let is_sparse = sparse::is_sparse_image(&mut reader);
    reader.seek(SeekFrom::Start(0)).context(format!("Failed to rewind {}", source))?;

    if is_sparse {
        let sparse_reader = sparse::reader::SparseReader::new(reader)
            .map_err(|e| anyhow!("cannot inflate sparse image: {e}"))?;
        let (reader, _offset, unsparsed_size, chunks, _block_size) = sparse_reader.destruct();
        let source_file = reader.into_inner();
        if unsparsed_size > max_len {
            println!("{} too big", source);
        }

        let mut raw_buf = Vec::new();
        let mut pattern_buf = Vec::new();
        let write_fill = |disk: &mut File,
                          pattern_buf: &mut Vec<u8>,
                          start: u64,
                          size: u64,
                          value: u32|
         -> Result<(), Error> {
            if (preserve_holes && value == 0) || start >= max_len {
                return Ok(());
            }
            let copy_len = std::cmp::min(size, max_len - start);
            write_repeated_u32(disk, range.start + start, copy_len, value, pattern_buf)
        };
        for (chunk, data_offset) in chunks {
            match chunk {
                sparse::Chunk::Raw { start, size } => {
                    if start >= max_len {
                        continue;
                    }
                    let copy_len = std::cmp::min(size, max_len - start);
                    if copy_len == 0 {
                        continue;
                    }
                    let data_offset = data_offset
                        .ok_or_else(|| anyhow!("missing data offset for sparse raw chunk"))?;
                    let target_len = std::cmp::min(copy_len, COPY_BUF_SIZE as u64) as usize;
                    if raw_buf.len() < target_len {
                        raw_buf.resize(target_len, 0);
                    }
                    let mut copied = 0u64;
                    while copied < copy_len {
                        let to_read =
                            std::cmp::min(copy_len - copied, COPY_BUF_SIZE as u64) as usize;
                        let read_offset = data_offset
                            .checked_add(copied)
                            .ok_or_else(|| anyhow!("sparse raw chunk offset overflow"))?;
                        source_file.read_exact_at(&mut raw_buf[..to_read], read_offset).map_err(
                            |e| {
                                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                                    anyhow!(
                                        "unexpected EOF reading sparse raw chunk from {}",
                                        source
                                    )
                                } else {
                                    anyhow!("cannot read sparse raw chunk: {e}")
                                }
                            },
                        )?;
                        write_partition_slice(
                            disk,
                            range.start + start + copied,
                            &raw_buf[..to_read],
                            preserve_holes,
                        )?;
                        copied += to_read as u64;
                    }
                }
                sparse::Chunk::Fill { start, size, value } => {
                    write_fill(disk, &mut pattern_buf, start, size, value)?;
                }
                sparse::Chunk::DontCare { start, size } => {
                    write_fill(disk, &mut pattern_buf, start, size, 0)?;
                }
                sparse::Chunk::Crc32 { .. } => {}
            }
        }
    } else {
        let mut buf = vec![0u8; std::cmp::min(max_len, COPY_BUF_SIZE as u64) as usize];
        let mut written = 0u64;
        while written < max_len {
            let to_read = std::cmp::min(max_len - written, buf.len() as u64) as usize;
            let n = read_up_to_eof(&mut reader, &mut buf[..to_read])
                .map_err(|e| anyhow!("cannot read image: {e}"))?;
            if n == 0 {
                break;
            }
            write_partition_slice(disk, range.start + written, &buf[..n], preserve_holes)?;
            written += n as u64;
        }
        if written == max_len {
            let mut probe = [0u8; 1];
            if read_up_to_eof(&mut reader, &mut probe)
                .map_err(|e| anyhow!("cannot read image: {e}"))?
                > 0
            {
                println!("{} too big", source);
            }
        }
    }
    Ok(())
}

// Returns the partition range given a partition ID.
fn part_range<D: DiskDevice>(disk: &GptDisk<D>, part_id: u32) -> Range<u64> {
    let lbs = u64::from(disk.logical_block_size().clone());
    let part = &disk.partitions()[&part_id];
    part.first_lba * lbs..(part.last_lba + 1) * lbs
}

// Routines for writing the ABR.
const MAX_TRIES: u8 = 7;
const MAX_PRIORITY: u8 = 15;

#[derive(IntoBytes, Immutable)]
#[repr(C, packed)]
#[derive(Default)]
struct AbrData {
    magic: [u8; 4],
    version_major: u8,
    version_minor: u8,
    reserved1: u16,
    slot_data: [AbrSlotData; 2],
    one_shot_recovery_boot: u8,
    reserved2: [u8; 11],
    // A CRC32 comes next.
}

#[derive(IntoBytes, Immutable)]
#[repr(C, packed)]
#[derive(Default)]
struct AbrSlotData {
    priority: u8,
    tries_remaining: u8,
    successful_boot: u8,
    reserved: u8,
}

impl AbrSlotData {
    fn with_priority(priority: u8) -> AbrSlotData {
        AbrSlotData { tries_remaining: MAX_TRIES, priority, ..Default::default() }
    }
}

// Writes the ABR to the disk at `offset`.
fn write_abr(
    disk: &mut File,
    offset: u64,
    boot_part: BootPart,
    no_dup_abr: bool,
) -> Result<(), Error> {
    let data = AbrData {
        magic: b"\0AB0".clone(),
        version_major: 2,
        version_minor: 1,
        slot_data: match boot_part {
            BootPart::BootA => {
                let slot_b =
                    if no_dup_abr { AbrSlotData::default() } else { AbrSlotData::with_priority(1) };
                [AbrSlotData::with_priority(MAX_PRIORITY), slot_b]
            }
            BootPart::BootB => {
                [AbrSlotData::with_priority(1), AbrSlotData::with_priority(MAX_PRIORITY)]
            }
            BootPart::BootR => [AbrSlotData::with_priority(0), AbrSlotData::with_priority(0)],
        },
        ..Default::default()
    };

    disk.seek(SeekFrom::Start(offset))?;
    disk.write_all(data.as_bytes())?;
    disk.write_u32::<BigEndian>(
        crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(data.as_bytes()),
    )?;
    Ok(())
}

/// Sets up a Fuchsia disk with the required partitions and an imaged UEFI partition.
pub fn make_empty_disk_with_uefi(disk_path: &Path, efi_data: &[u8]) -> anyhow::Result<()> {
    // TODO(http://b/369045905): Some of this can probably be deduplicated with run()
    const EFI_SIZE: u64 = 63 * 1024 * 1024;
    const VBMETA_SIZE: u64 = 64 * 1024;
    const ABR_SIZE: u64 = 256 * 1024 * 1024;

    // For x64, the FVM size is hardcoded to 16GB.
    // If the partition size is less than 16GB, it fails to mount.
    const DISK_SIZE: u64 = 20 * 1024 * 1024 * 1024;

    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(true)
        .create(true)
        .open(disk_path)
        .context(format!("Failed to open output file {}", disk_path.display()))?;

    disk.set_len(DISK_SIZE)?;

    let config = gpt::GptConfig::new().writable(true);
    let mut gpt_disk = config.create_from_device(Box::new(&mut disk), None)?;
    gpt_disk.update_partitions(std::collections::BTreeMap::new())?;

    struct Partitions {
        efi: Range<u64>,
        _zircon_a: Range<u64>,
        _vbmeta_a: Range<u64>,
        _zircon_b: Range<u64>,
        _vbmeta_b: Range<u64>,
        _zircon_r: Range<u64>,
        _vbmeta_r: Range<u64>,
        _abr_meta: Range<u64>,
    }

    let part = Partitions {
        efi: add_partition(&mut gpt_disk, "bootloader", EFI_SIZE, GUID_BOOTLOADER_STRING)?,
        _zircon_a: add_partition(&mut gpt_disk, "zircon_a", ABR_SIZE, GPT_ZIRCON_ABR_TYPE_GUID)?,
        _vbmeta_a: add_partition(&mut gpt_disk, "vbmeta_a", VBMETA_SIZE, GPT_VBMETA_ABR_TYPE_GUID)?,
        _zircon_b: add_partition(&mut gpt_disk, "zircon_b", ABR_SIZE, GPT_ZIRCON_ABR_TYPE_GUID)?,
        _vbmeta_b: add_partition(&mut gpt_disk, "vbmeta_b", VBMETA_SIZE, GPT_VBMETA_ABR_TYPE_GUID)?,
        _zircon_r: add_partition(&mut gpt_disk, "zircon_r", ABR_SIZE, GPT_ZIRCON_ABR_TYPE_GUID)?,
        _vbmeta_r: add_partition(&mut gpt_disk, "vbmeta_r", VBMETA_SIZE, GPT_VBMETA_ABR_TYPE_GUID)?,
        _abr_meta: add_partition(
            &mut gpt_disk,
            "durable_boot",
            VBMETA_SIZE,
            GPT_DURABLE_BOOT_TYPE_GUID,
        )?,
    };

    let block_size: u64 = gpt_disk.logical_block_size().clone().into();

    let fvm_size =
        gpt_disk.find_free_sectors().iter().map(|(_offset, length)| length).max().unwrap()
            * block_size;

    let _fvm_part = add_partition(&mut gpt_disk, "fvm", fvm_size, GPT_FVM_TYPE_GUID)?;

    gpt_disk.write()?;

    write_protective_mbr(&mut disk, DISK_SIZE, block_size)?;

    disk.write_all_at(efi_data, part.efi.start)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use argh::FromArgs;
    use gpt::disk::read_disk;
    use std::os::unix::fs::MetadataExt;
    use std::str::from_utf8;
    use tempfile::TempDir;

    /// Returns the directory containing the test data, which the test runner
    /// stages in the current directory.
    fn test_data_dir() -> Utf8PathBuf {
        let cwd = Utf8PathBuf::from_path_buf(std::env::current_dir().unwrap()).unwrap();
        cwd.join("make-fuchsia-vol_test_data")
    }

    fn compare_golden(test_data_dir: &Utf8Path, image_path: &Utf8Path) {
        let image = std::fs::read(&image_path).expect("Unable to read image");
        let file =
            std::fs::File::open(test_data_dir.join("golden")).expect("Unable to read golden");
        let golden = zstd::decode_all(file).expect("Unable to decompress");

        // If this fails, here are some tips for debugging:
        //
        // Create a loopback device:
        //
        //   sudo losetup -fP /tmp/image
        //
        // Inspect the partition map:
        //
        //   fdisk /tmp/image
        //
        // Verify the ESP partition:
        //
        //   sudo fsck sudo fsck /dev/loop0p1
        //
        // Mount the ESP partition:
        //
        //   mkdir /tmp/esp
        //   sudo mount -t vfat -o loop /dev/loop0p1 /tmp/esp
        //
        // To overwrite the golden image:
        //
        //   zstd /tmp/image -o golden
        //
        // View the contents of one of the partitions e.g. the AbrMeta partition:
        //
        //   sudo dd if=/dev/loop0p8 | hexdump -C
        assert!(image == golden);
    }

    #[test]
    fn test_with_product_bundle_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();

        for i in 0..11 {
            std::fs::write(dir.join(format!("placeholder.{}", i)), vec![i; 8192]).unwrap();
        }

        let test_data_dir = test_data_dir();

        {
            let f = File::create(test_data_dir.join("product_bundles.json")).unwrap();
            let pbs: [ProductBundleMetadata; 0] = [];
            serde_json::to_writer(&f, &pbs).unwrap();
        }

        const IMAGE_SIZE: usize = 67108864;

        let image_path = dir.join("image");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                image_path.as_str(),
                "--abr-size",
                "8192",
                "--resize",
                &format!("{}", IMAGE_SIZE),
                "--seed",
                "test_compare_golden",
                "--efi-size",
                "40000000",
                "--bootloader",
                dir.join("placeholder.0").as_str(),
                "--zbi",
                dir.join("placeholder.1").as_str(),
                "--zedboot",
                dir.join("placeholder.2").as_str(),
                "--cmdline",
                dir.join("placeholder.3").as_str(),
                "--sparse-fvm",
                dir.join("placeholder.4").as_str(),
                "--zircon-a",
                dir.join("placeholder.5").as_str(),
                "--vbmeta-a",
                dir.join("placeholder.6").as_str(),
                "--zircon-b",
                dir.join("placeholder.7").as_str(),
                "--vbmeta-b",
                dir.join("placeholder.8").as_str(),
                "--zircon-r",
                dir.join("placeholder.9").as_str(),
                "--vbmeta-r",
                dir.join("placeholder.10").as_str(),
                "--fuchsia-build-dir",
                test_data_dir.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
                "--product-bundle-name",
                "my-product-bundle",
            ],
        )
        .unwrap())
        .expect("run failed");

        compare_golden(&test_data_dir, &image_path);
    }

    #[test]
    fn test_with_product_bundle_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();

        for i in 0..11 {
            std::fs::write(dir.join(format!("placeholder.{}", i)), vec![i; 8192]).unwrap();
        }

        let test_data_dir = test_data_dir();

        const IMAGE_SIZE: usize = 67108864;

        let image_path = dir.join("image");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                image_path.as_str(),
                "--abr-size",
                "8192",
                "--resize",
                &format!("{}", IMAGE_SIZE),
                "--seed",
                "test_compare_golden",
                "--efi-size",
                "40000000",
                "--bootloader",
                dir.join("placeholder.0").as_str(),
                "--zbi",
                dir.join("placeholder.1").as_str(),
                "--zedboot",
                dir.join("placeholder.2").as_str(),
                "--cmdline",
                dir.join("placeholder.3").as_str(),
                "--sparse-fvm",
                dir.join("placeholder.4").as_str(),
                "--zircon-a",
                dir.join("placeholder.5").as_str(),
                "--vbmeta-a",
                dir.join("placeholder.6").as_str(),
                "--zircon-b",
                dir.join("placeholder.7").as_str(),
                "--vbmeta-b",
                dir.join("placeholder.8").as_str(),
                "--zircon-r",
                dir.join("placeholder.9").as_str(),
                "--vbmeta-r",
                dir.join("placeholder.10").as_str(),
                "--fuchsia-build-dir",
                test_data_dir.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
                "--product-bundle",
                test_data_dir.as_str(),
            ],
        )
        .unwrap())
        .expect("run failed");

        compare_golden(&test_data_dir, &image_path);
    }

    /// Calls `make-fuchsia-vol` with common args plus a QEMU commandline string.
    ///
    /// Returns a (temp_directory, image_path) tuple on success.
    fn make_vol_with_commandline(commandline: &str) -> Result<(TempDir, Utf8PathBuf), Error> {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let image_path = dir.join("image");

        for i in 0..11 {
            std::fs::write(dir.join(format!("placeholder.{}", i)), vec![i; 8192]).unwrap();
        }

        let test_data_dir = test_data_dir();

        const IMAGE_SIZE: usize = 67108864;

        // Same args as the above tests, but with `--qemu-commandline` also.
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                image_path.as_str(),
                "--abr-size",
                "8192",
                "--resize",
                &format!("{}", IMAGE_SIZE),
                "--seed",
                "test_compare_golden",
                "--efi-size",
                "40000000",
                "--bootloader",
                dir.join("placeholder.0").as_str(),
                "--zbi",
                dir.join("placeholder.1").as_str(),
                "--zedboot",
                dir.join("placeholder.2").as_str(),
                "--cmdline",
                dir.join("placeholder.3").as_str(),
                "--sparse-fvm",
                dir.join("placeholder.4").as_str(),
                "--zircon-a",
                dir.join("placeholder.5").as_str(),
                "--vbmeta-a",
                dir.join("placeholder.6").as_str(),
                "--zircon-b",
                dir.join("placeholder.7").as_str(),
                "--vbmeta-b",
                dir.join("placeholder.8").as_str(),
                "--zircon-r",
                dir.join("placeholder.9").as_str(),
                "--vbmeta-r",
                dir.join("placeholder.10").as_str(),
                "--fuchsia-build-dir",
                test_data_dir.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
                "--product-bundle",
                test_data_dir.as_str(),
                "--qemu-commandline",
                commandline,
            ],
        )
        .unwrap())?;

        Ok((tmp, image_path))
    }

    #[test]
    fn test_qemu_commandline() {
        let (_tmp, image_path) = make_vol_with_commandline("boot_mode=fastboot").unwrap();

        // Find the partition location from the GPT.
        let disk = read_disk(&image_path).unwrap();
        let partition = disk
            .partitions()
            .iter()
            .find(|p| p.1.name == QEMU_COMMANDLINE_PARTITION_NAME)
            .unwrap()
            .1;

        // Make sure the partition contains our expected contents.
        let file = File::open(&image_path).unwrap();
        let mut buffer = [0u8; 19];
        assert!(
            file.read_exact_at(
                &mut buffer,
                partition.bytes_start(*disk.logical_block_size()).unwrap()
            )
            .is_ok()
        );
        assert_eq!(&buffer, b"boot_mode=fastboot\0");
    }

    #[test]
    fn test_qemu_commandline_too_long() {
        // The commandline plus a nul-terminator needs to fit in the partition, so trying to
        // provide contents equal to the partition size should fail.
        let too_long_commandline = vec![b'a'; QEMU_COMMANDLINE_PARTITION_SIZE as usize];
        assert!(make_vol_with_commandline(from_utf8(&too_long_commandline).unwrap()).is_err());
    }

    fn write_test_v2_bundle(dir: &Utf8Path, include_fxfs: bool) {
        let test_data_dir = test_data_dir();
        let mut pb: serde_json::Value =
            serde_json::from_reader(File::open(test_data_dir.join("product_bundle.json")).unwrap())
                .unwrap();

        std::fs::create_dir_all(dir.join("partitions")).unwrap();
        std::fs::write(dir.join("partitions/fuchsia.esp.blk"), b"esp").unwrap();
        for f in ["fuchsia.zbi", "fuchsia.vbmeta", "zedboot.zbi", "zedboot.vbmeta"] {
            std::fs::write(dir.join(f), b"stub").unwrap();
        }

        let mut system_a = vec![
            serde_json::json!({ "type": "zbi", "name": "zircon-a", "path": "fuchsia.zbi", "signed": false }),
            serde_json::json!({ "type": "vbmeta", "name": "zircon-a", "path": "fuchsia.vbmeta" }),
        ];
        if include_fxfs {
            std::fs::write(dir.join("fxfs.sparse.blk"), b"fxfs").unwrap();
            system_a.push(serde_json::json!({
                "type": "blk",
                "name": "fxfs.fastboot",
                "path": "fxfs.sparse.blk",
                "contents": { "packages": { "base": [], "cache": [] }, "maximum_contents_size": null }
            }));
        }
        pb["system_a"] = serde_json::Value::Array(system_a);
        pb["system_r"] = serde_json::json!([
            { "type": "zbi", "name": "zircon-a", "path": "zedboot.zbi", "signed": false },
            { "type": "vbmeta", "name": "zircon-a", "path": "zedboot.vbmeta" }
        ]);
        serde_json::to_writer(File::create(dir.join("product_bundle.json")).unwrap(), &pb).unwrap();
    }

    #[test]
    fn test_check_args_v2_bundle_autodetects_fxfs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        write_test_v2_bundle(dir, true);
        let bootloader = dir.join("bootloader.efi");
        std::fs::write(&bootloader, b"efi").unwrap();

        let mut args = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                dir.join("disk.raw").as_str(),
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                dir.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut args).unwrap();
        assert!(args.use_fxfs);
        assert!(!args.ramdisk_only);
        assert_eq!(args.fxfs.unwrap().file_name(), Some("fxfs.sparse.blk"));

        let mut ramdisk_args = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                dir.join("disk.raw").as_str(),
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                dir.as_str(),
                "--ramdisk-only",
            ],
        )
        .unwrap();
        check_args(&mut ramdisk_args).unwrap();
        assert!(ramdisk_args.ramdisk_only);
        assert!(!ramdisk_args.use_fxfs);
    }

    #[test]
    fn test_check_args_v2_bundle_infers_ramdisk_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        write_test_v2_bundle(dir, false);
        let bootloader = dir.join("bootloader.efi");
        std::fs::write(&bootloader, b"efi").unwrap();

        let mut args = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                dir.join("disk.raw").as_str(),
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                dir.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut args).unwrap();
        assert!(args.ramdisk_only);
        assert!(!args.use_fxfs);
    }

    #[test]
    fn test_no_dup_abr_skips_b_and_r_payloads_and_shrinks_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let test_data_dir = test_data_dir();

        for i in 0..11 {
            std::fs::write(dir.join(format!("placeholder.{}", i)), vec![i; 8192]).unwrap();
        }

        const EFI_BYTES: u64 = 40_000_000;
        const ABR_BYTES: u64 = 20 * 1024 * 1024;
        // 64 MiB fits bootloader (40 MB) + zircon_a (20 MiB) + vbmeta_a + durable_boot +
        // 4 minimal 1-block B/R entries, but cannot fit 3 x 20 MiB ABR slots.
        const SMALL_IMAGE_SIZE: u64 = 64 * 1024 * 1024;

        let efi_str = EFI_BYTES.to_string();
        let abr_str = ABR_BYTES.to_string();
        let size_str = SMALL_IMAGE_SIZE.to_string();
        let common_args = |path: &Utf8Path| {
            vec![
                path.as_str().to_string(),
                "--ramdisk-only".to_string(),
                "--abr-size".to_string(),
                abr_str.clone(),
                "--efi-size".to_string(),
                efi_str.clone(),
                "--resize".to_string(),
                size_str.clone(),
                "--seed".to_string(),
                "test_no_dup_abr".to_string(),
                "--bootloader".to_string(),
                dir.join("placeholder.0").to_string(),
                "--zbi".to_string(),
                dir.join("placeholder.1").to_string(),
                "--zedboot".to_string(),
                dir.join("placeholder.2").to_string(),
                "--zircon-a".to_string(),
                dir.join("placeholder.5").to_string(),
                "--vbmeta-a".to_string(),
                dir.join("placeholder.6").to_string(),
                "--zircon-b".to_string(),
                dir.join("placeholder.7").to_string(),
                "--vbmeta-b".to_string(),
                dir.join("placeholder.8").to_string(),
                "--zircon-r".to_string(),
                dir.join("placeholder.9").to_string(),
                "--vbmeta-r".to_string(),
                dir.join("placeholder.10").to_string(),
                "--mkfs-msdosfs".to_string(),
                test_data_dir.join("mkfs-msdosfs").to_string(),
            ]
        };

        // Without --no-dup-abr, 3 x 20 MiB + 40 MB exceeds 64 MiB.
        let full_path = dir.join("full.raw");
        let full_argv = common_args(&full_path);
        let full_refs: Vec<&str> = full_argv.iter().map(String::as_str).collect();
        assert!(
            run(TopLevel::from_args(&["make-fuchsia-vol"], &full_refs).unwrap()).is_err(),
            "default duplicated ABR layout should not fit in 64 MiB"
        );

        // With --no-dup-abr, the exact same 64 MiB image succeeds.
        let compact_path = dir.join("compact.raw");
        let mut compact_argv = common_args(&compact_path);
        compact_argv.push("--no-dup-abr".to_string());
        compact_argv.push("--depfile".to_string());
        let compact_refs: Vec<&str> = compact_argv.iter().map(String::as_str).collect();
        run(TopLevel::from_args(&["make-fuchsia-vol"], &compact_refs).unwrap())
            .expect("run with --no-dup-abr failed");

        assert_eq!(std::fs::metadata(&compact_path).unwrap().len(), SMALL_IMAGE_SIZE);

        // Depfile must include slot A inputs and exclude unused B/R/zedboot inputs.
        let depfile = std::fs::read_to_string(format!("{compact_path}.d")).unwrap();
        assert!(depfile.contains("placeholder.0"), "depfile missing bootloader: {depfile}");
        assert!(depfile.contains("placeholder.5"), "depfile missing zircon_a: {depfile}");
        assert!(depfile.contains("placeholder.6"), "depfile missing vbmeta_a: {depfile}");
        for unused in
            ["placeholder.2", "placeholder.7", "placeholder.8", "placeholder.9", "placeholder.10"]
        {
            assert!(!depfile.contains(unused), "depfile unexpectedly contains {unused}: {depfile}");
        }

        let disk = read_disk(&compact_path).unwrap();
        let lbs = *disk.logical_block_size();
        let block_size = u64::from(lbs);
        let find_part = |name: &str| {
            disk.partitions()
                .values()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("missing partition {name}"))
                .clone()
        };

        let expected_layout = [
            ("bootloader", GUID_BOOTLOADER_STRING, EFI_BYTES),
            ("zircon_a", GPT_ZIRCON_ABR_TYPE_GUID, ABR_BYTES),
            ("vbmeta_a", GPT_VBMETA_ABR_TYPE_GUID, args::VBMETA_SIZE),
            ("zircon_b", GPT_ZIRCON_ABR_TYPE_GUID, block_size),
            ("vbmeta_b", GPT_VBMETA_ABR_TYPE_GUID, block_size),
            ("zircon_r", GPT_ZIRCON_ABR_TYPE_GUID, block_size),
            ("vbmeta_r", GPT_VBMETA_ABR_TYPE_GUID, block_size),
            ("durable_boot", GPT_DURABLE_BOOT_TYPE_GUID, args::VBMETA_SIZE),
        ];
        assert_eq!(disk.partitions().len(), expected_layout.len());
        for (name, expected_type, expected_size) in expected_layout {
            let p = find_part(name);
            assert_eq!(p.part_type_guid, expected_type, "wrong type GUID for {name}");
            assert_eq!(p.bytes_len(lbs).unwrap(), expected_size, "wrong size for {name}");
        }

        let file = File::open(&compact_path).unwrap();
        let mut buf = vec![0u8; 8192];
        file.read_exact_at(&mut buf, find_part("zircon_a").bytes_start(lbs).unwrap()).unwrap();
        assert_eq!(buf, vec![5u8; 8192]);
        file.read_exact_at(&mut buf, find_part("vbmeta_a").bytes_start(lbs).unwrap()).unwrap();
        assert_eq!(buf, vec![6u8; 8192]);

        for empty_name in ["zircon_b", "vbmeta_b", "zircon_r", "vbmeta_r"] {
            let mut sector = vec![0xffu8; block_size as usize];
            file.read_exact_at(&mut sector, find_part(empty_name).bytes_start(lbs).unwrap())
                .unwrap();
            assert_eq!(sector, vec![0u8; block_size as usize], "{empty_name} must be zero-filled");
        }

        // Verify durable_boot ABR metadata activates slot A with priority 15, 7 tries, zeroed slot B, and valid CRC.
        let mut abr_buf = [0u8; std::mem::size_of::<AbrData>() + 4];
        file.read_exact_at(&mut abr_buf, find_part("durable_boot").bytes_start(lbs).unwrap())
            .unwrap();
        let (body, crc_bytes) = abr_buf.split_at(std::mem::size_of::<AbrData>());
        assert_eq!(&body[0..4], b"\0AB0");
        assert_eq!(body[4], 2);
        assert_eq!(body[5], 1);
        assert_eq!(&body[8..11], &[MAX_PRIORITY, MAX_TRIES, 0]);
        assert_eq!(&body[12..15], &[0, 0, 0]);
        let expected_crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(body);
        assert_eq!(u32::from_be_bytes(crc_bytes.try_into().unwrap()), expected_crc);
    }

    #[test]
    fn test_no_dup_abr_tight_aligned_without_b_r_args_and_clears_existing_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let test_data_dir = test_data_dir();

        let bootloader = dir.join("bootloader.efi");
        let zircon_a = dir.join("zircon_a.zbi");
        let vbmeta_a = dir.join("vbmeta_a.vbmeta");
        std::fs::write(&bootloader, vec![0x11u8; 4096]).unwrap();
        std::fs::write(&zircon_a, vec![0x22u8; 10_000]).unwrap();
        std::fs::write(&vbmeta_a, vec![0x33u8; 1024]).unwrap();

        // Pre-fill an existing 42 MiB image with non-zero bytes and omit --resize so
        // --no-dup-abr must zero the minimal 1-block B/R partitions in place.
        const IMAGE_SIZE: u64 = 42 * 1024 * 1024;
        let image_path = dir.join("existing.raw");
        {
            let f = File::create(&image_path).unwrap();
            f.set_len(IMAGE_SIZE).unwrap();
            // Fill the area right after the 40_000_000-byte ESP partition where ABR entries land.
            f.write_all_at(&vec![0xAAu8; 256 * 1024], 40_000_000).unwrap();
        }

        // Omit --zbi, --zedboot, --zircon-b, --vbmeta-b, --zircon-r, and --vbmeta-r,
        // and pass a non-block-aligned tight --abr-size of 10_000 bytes (rounds up to 10_240).
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                image_path.as_str(),
                "--ramdisk-only",
                "--no-dup-abr",
                "--efi-size",
                "40000000",
                "--abr-size",
                "10000",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-a",
                zircon_a.as_str(),
                "--vbmeta-a",
                vbmeta_a.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("run failed");

        let disk = read_disk(&image_path).unwrap();
        let lbs = *disk.logical_block_size();
        let block_size = u64::from(lbs);
        let find_part = |name: &str| disk.partitions().values().find(|p| p.name == name).unwrap();
        assert_eq!(find_part("zircon_a").bytes_len(lbs).unwrap(), 10_240);
        assert_eq!(find_part("zircon_r").part_type_guid, GPT_ZIRCON_ABR_TYPE_GUID);

        let file = File::open(&image_path).unwrap();
        for empty_name in ["zircon_b", "vbmeta_b", "zircon_r", "vbmeta_r"] {
            let p = find_part(empty_name);
            assert_eq!(p.bytes_len(lbs).unwrap(), block_size);
            let mut sector = vec![0xFFu8; block_size as usize];
            file.read_exact_at(&mut sector, p.bytes_start(lbs).unwrap()).unwrap();
            assert_eq!(
                sector,
                vec![0u8; block_size as usize],
                "stale bytes remained in {empty_name}"
            );
        }
    }

    #[test]
    fn test_no_dup_abr_check_args_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        write_test_v2_bundle(dir, false);
        let bootloader = dir.join("bootloader.efi");
        std::fs::write(&bootloader, b"efi").unwrap();

        let disk = dir.join("disk.raw");
        let make_args = |extra: &[&str]| {
            let mut argv = vec![
                disk.as_str(),
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                dir.as_str(),
                "--no-dup-abr",
            ];
            argv.extend_from_slice(extra);
            TopLevel::from_args(&["make-fuchsia-vol"], &argv).unwrap()
        };

        let mut args = make_args(&[]);
        check_args(&mut args).unwrap();
        assert!(args.zircon_a.is_some());
        assert!(args.vbmeta_a.is_some());
        assert!(args.zbi.is_none());
        assert!(args.zircon_b.is_none());
        assert!(args.vbmeta_b.is_none());
        assert!(args.zircon_r.is_none());
        assert!(args.vbmeta_r.is_none());
        assert!(args.zedboot.is_none());

        let err = check_args(&mut make_args(&["--no-abr"])).unwrap_err();
        assert!(err.to_string().contains("--no-dup-abr incompatible with --no-abr"), "{err}");

        for slot in ["b", "r"] {
            let err = check_args(&mut make_args(&["--abr-boot", slot])).unwrap_err();
            assert!(
                err.to_string().contains("--no-dup-abr is only supported with --abr-boot a"),
                "{err}"
            );
        }
    }

    #[test]
    fn test_zero_partition_size_and_full_disk_return_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let test_data_dir = test_data_dir();

        let bootloader = dir.join("bootloader.efi");
        let zircon_a = dir.join("zircon_a.zbi");
        let vbmeta_a = dir.join("vbmeta_a.vbmeta");
        let sparse_fvm = dir.join("sparse.fvm");
        for path in [&bootloader, &zircon_a, &vbmeta_a, &sparse_fvm] {
            std::fs::write(path, vec![1u8; 512]).unwrap();
        }

        // --abr-size 0 should return an Err instead of panicking in gpt::add_partition.
        let err = run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                dir.join("zero_abr.raw").as_str(),
                "--ramdisk-only",
                "--no-dup-abr",
                "--efi-size",
                "40000000",
                "--abr-size",
                "0",
                "--resize",
                "42000000",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-a",
                zircon_a.as_str(),
                "--vbmeta-a",
                vbmeta_a.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .unwrap_err();
        assert!(err.to_string().contains("size must be greater than zero"), "{err}");

        // Exact fit for GPT headers (34 + 33 sectors) + efi + ABR entries leaves 0 sectors
        // for the system partition, which should return an Err instead of panicking.
        const BLOCK: u64 = 512;
        const EFI: u64 = 40_000_000;
        const ABR: u64 = 8192;
        let exact_no_fvm =
            (34 + 33) * BLOCK + EFI + ABR + args::VBMETA_SIZE + 4 * BLOCK + args::VBMETA_SIZE;
        let err = run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                dir.join("no_fvm_space.raw").as_str(),
                "--no-dup-abr",
                "--efi-size",
                &EFI.to_string(),
                "--abr-size",
                &ABR.to_string(),
                "--resize",
                &exact_no_fvm.to_string(),
                "--bootloader",
                bootloader.as_str(),
                "--zircon-a",
                zircon_a.as_str(),
                "--vbmeta-a",
                vbmeta_a.as_str(),
                "--sparse-fvm",
                sparse_fvm.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .unwrap_err();
        assert!(err.to_string().contains("Not enough free space for system partition"), "{err}");
    }

    #[test]
    fn test_make_empty_disk_with_uefi_zircon_r_guid() {
        let tmp = tempfile::tempdir().unwrap();
        let disk_path = tmp.path().join("empty.raw");
        make_empty_disk_with_uefi(&disk_path, b"efi").unwrap();

        let disk = read_disk(&disk_path).unwrap();
        for name in ["zircon_a", "zircon_b", "zircon_r"] {
            let p = disk.partitions().values().find(|p| p.name == name).unwrap();
            assert_eq!(p.part_type_guid, GPT_ZIRCON_ABR_TYPE_GUID, "wrong type GUID for {name}");
        }
        for name in ["vbmeta_a", "vbmeta_b", "vbmeta_r"] {
            let p = disk.partitions().values().find(|p| p.name == name).unwrap();
            assert_eq!(p.part_type_guid, GPT_VBMETA_ABR_TYPE_GUID, "wrong type GUID for {name}");
        }
    }

    fn fs_supports_sparse_holes(dir: &Utf8Path) -> bool {
        let sparse_probe_path = dir.join(".sparse_probe");
        let sparse_file = File::create(&sparse_probe_path).unwrap();
        sparse_file.set_len(1024 * 1024).unwrap();
        sparse_file.sync_all().unwrap();
        let sparse_alloc = sparse_file.metadata().unwrap().blocks() * 512;
        let _ = std::fs::remove_file(&sparse_probe_path);

        let dense_probe_path = dir.join(".dense_probe");
        let mut dense_file = File::create(&dense_probe_path).unwrap();
        dense_file.write_all(&vec![0u8; 1024 * 1024]).unwrap();
        dense_file.sync_all().unwrap();
        let dense_alloc = dense_file.metadata().unwrap().blocks() * 512;
        let _ = std::fs::remove_file(&dense_probe_path);

        sparse_alloc < 512 * 1024 && dense_alloc >= 512 * 1024
    }

    fn build_test_sparse_image(dir: &Utf8Path) -> (Utf8PathBuf, Vec<u8>) {
        let raw1_len = 600 * 1024usize;
        let mut raw_bytes = vec![0u8; raw1_len + 8192];
        // Leading unaligned non-zero bytes, followed by >256 KiB zero run,
        // non-zero span crossing COPY_BUF_SIZE (256 KiB), another zero run, and tail.
        for (i, b) in raw_bytes[..100].iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3).wrapping_add(1);
        }
        for (i, b) in raw_bytes[260 * 1024..272 * 1024].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(0x41);
        }
        for (i, b) in raw_bytes[599 * 1024..raw1_len].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(0x80);
        }
        // Second Raw chunk: 4096 zero bytes followed by 4096 non-zero bytes.
        raw_bytes[raw1_len + 4096..raw1_len + 8192].fill(0x5C);

        let chunks = vec![
            sparse::Chunk::DontCare { start: 0, size: 4 * 1024 * 1024 },
            sparse::Chunk::Raw { start: 0, size: raw1_len as u64 },
            sparse::Chunk::Fill { start: 0, size: 4 * 1024 * 1024, value: 0 },
            sparse::Chunk::Crc32 { checksum: 0xDEAD_BEEF },
            sparse::Chunk::Fill { start: 0, size: 600 * 1024, value: 0x1234_5678 },
            sparse::Chunk::Raw { start: raw1_len as u64, size: 8192 },
            sparse::Chunk::DontCare { start: 0, size: 4 * 1024 * 1024 },
            sparse::Chunk::Crc32 { checksum: 0xCAFE_BABE },
        ];

        let sparse_path = dir.join("test.sparse.blk");
        let mut sparse_out = File::create(&sparse_path).unwrap();
        sparse::SparseFileWriter::new(chunks)
            .write(&mut std::io::Cursor::new(&raw_bytes), &mut sparse_out)
            .unwrap();
        sparse_out.flush().unwrap();

        let mut sparse_in = File::open(&sparse_path).unwrap();
        let mut unsparsed = std::io::Cursor::new(Vec::new());
        sparse::unsparse(&mut sparse_in, &mut unsparsed).unwrap();
        (sparse_path, unsparsed.into_inner())
    }

    #[test]
    fn test_copy_partition_sparse_matches_unsparse_and_preserves_holes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let supports_sparse = fs_supports_sparse_holes(dir);
        let (sparse_path, expected) = build_test_sparse_image(dir);
        let unsparsed_len = expected.len() as u64;

        // Test both 4 KiB-aligned and 512-byte sector-aligned (non-4KiB-aligned) offsets.
        for start_offset in [4096u64, 34 * 512] {
            let disk_len = start_offset + unsparsed_len + 8192;
            let range = start_offset..start_offset + unsparsed_len;

            let sparse_disk_path = dir.join(format!("sparse_{start_offset}.raw"));
            let mut sparse_disk = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .create(true)
                .open(&sparse_disk_path)
                .unwrap();
            sparse_disk.set_len(disk_len).unwrap();
            copy_partition(&mut sparse_disk, range.clone(), &sparse_path, true).unwrap();
            sparse_disk.sync_all().unwrap();

            let dense_disk_path = dir.join(format!("dense_{start_offset}.raw"));
            let mut dense_disk = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .create(true)
                .open(&dense_disk_path)
                .unwrap();
            dense_disk.set_len(disk_len).unwrap();
            copy_partition(&mut dense_disk, range.clone(), &sparse_path, false).unwrap();
            dense_disk.sync_all().unwrap();

            let sparse_bytes = std::fs::read(&sparse_disk_path).unwrap();
            let dense_bytes = std::fs::read(&dense_disk_path).unwrap();
            assert_eq!(sparse_bytes, dense_bytes, "sparse vs dense mismatch at {start_offset}");
            assert!(sparse_bytes[..start_offset as usize].iter().all(|&b| b == 0));
            assert_eq!(
                &sparse_bytes[start_offset as usize..(start_offset + unsparsed_len) as usize],
                &expected[..]
            );
            assert!(
                sparse_bytes[(start_offset + unsparsed_len) as usize..].iter().all(|&b| b == 0)
            );

            if supports_sparse {
                let sparse_alloc = std::fs::metadata(&sparse_disk_path).unwrap().blocks() * 512;
                let dense_alloc = std::fs::metadata(&dense_disk_path).unwrap().blocks() * 512;
                assert!(
                    sparse_alloc < dense_alloc / 4,
                    "expected sparse holes to save blocks (sparse_alloc={sparse_alloc}, dense_alloc={dense_alloc}, unsparsed_len={unsparsed_len})"
                );
            }
        }

        // Verify strict `max_len` truncation across DontCare, Raw, and non-4B-aligned Fill.
        let truncate_points = [
            4 * 1024 * 1024 + 300_003, // mid-Raw (unaligned)
            4 * 1024 * 1024 + 600 * 1024 + 4 * 1024 * 1024 + 300_003, // mid-Fill (non-4B aligned)
            2 * 1024 * 1024 + 512,     // mid-DontCare
        ];
        for max_len in truncate_points {
            for preserve_holes in [true, false] {
                let start = 34 * 512u64;
                let disk_len = start + max_len + 4096;
                let trunc_path = dir.join(format!("trunc_{max_len}_{preserve_holes}.raw"));
                let mut disk = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .truncate(true)
                    .create(true)
                    .open(&trunc_path)
                    .unwrap();
                disk.set_len(disk_len).unwrap();
                // Sentinel bytes immediately after `range.end` must never be overwritten.
                disk.write_all_at(&[0xBBu8; 4096], start + max_len).unwrap();

                copy_partition(&mut disk, start..start + max_len, &sparse_path, preserve_holes)
                    .unwrap();

                let actual = std::fs::read(&trunc_path).unwrap();
                assert_eq!(
                    &actual[start as usize..(start + max_len) as usize],
                    &expected[..max_len as usize],
                    "truncated mismatch at max_len={max_len}, preserve_holes={preserve_holes}"
                );
                assert_eq!(&actual[(start + max_len) as usize..], &[0xBBu8; 4096]);
            }
        }
    }

    #[test]
    fn test_copy_partition_non_sparse_matches_full_read_and_preserves_holes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let supports_sparse = fs_supports_sparse_holes(dir);

        // Build a 4 MiB raw file with small non-zero islands and large zero spans.
        let src_len = 4 * 1024 * 1024usize;
        let mut raw_data = vec![0u8; src_len];
        for (i, b) in raw_data[..150].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(1);
        }
        // Cross COPY_BUF_SIZE (256 KiB) boundary at 2 MiB + 250 KiB .. + 270 KiB.
        for (i, b) in raw_data[2 * 1024 * 1024 + 250 * 1024..2 * 1024 * 1024 + 270 * 1024]
            .iter_mut()
            .enumerate()
        {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let raw_path = dir.join("raw_with_zeros.bin");
        std::fs::write(&raw_path, &raw_data).unwrap();

        let start = 34 * 512u64;
        let disk_len = start + src_len as u64 + 4096;
        let range = start..start + src_len as u64;

        let sparse_path = dir.join("raw_sparse.raw");
        let mut sparse_disk = OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .create(true)
            .open(&sparse_path)
            .unwrap();
        sparse_disk.set_len(disk_len).unwrap();
        copy_partition(&mut sparse_disk, range.clone(), &raw_path, true).unwrap();
        sparse_disk.sync_all().unwrap();

        let dense_path = dir.join("raw_dense.raw");
        let mut dense_disk = OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .create(true)
            .open(&dense_path)
            .unwrap();
        dense_disk.set_len(disk_len).unwrap();
        copy_partition(&mut dense_disk, range, &raw_path, false).unwrap();
        dense_disk.sync_all().unwrap();

        let sparse_bytes = std::fs::read(&sparse_path).unwrap();
        let dense_bytes = std::fs::read(&dense_path).unwrap();
        assert_eq!(sparse_bytes, dense_bytes);
        assert_eq!(&sparse_bytes[start as usize..start as usize + src_len], &raw_data[..]);

        if supports_sparse {
            let sparse_alloc = std::fs::metadata(&sparse_path).unwrap().blocks() * 512;
            let dense_alloc = std::fs::metadata(&dense_path).unwrap().blocks() * 512;
            assert!(
                sparse_alloc < dense_alloc / 4,
                "expected sparse non-sparse copy to skip zero blocks (sparse_alloc={sparse_alloc}, dense_alloc={dense_alloc})"
            );
        }

        // Verify truncation at unaligned max_len preserves sentinel past range.end.
        let max_len = 2 * 1024 * 1024 + 260 * 1024 + 17;
        for preserve_holes in [true, false] {
            let trunc_path = dir.join(format!("raw_trunc_{preserve_holes}.raw"));
            let mut disk = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .create(true)
                .open(&trunc_path)
                .unwrap();
            disk.set_len(start + max_len + 512).unwrap();
            disk.write_all_at(&[0xCCu8; 512], start + max_len).unwrap();
            copy_partition(&mut disk, start..start + max_len, &raw_path, preserve_holes).unwrap();
            let actual = std::fs::read(&trunc_path).unwrap();
            assert_eq!(
                &actual[start as usize..(start + max_len) as usize],
                &raw_data[..max_len as usize]
            );
            assert_eq!(&actual[(start + max_len) as usize..], &[0xCCu8; 512]);
        }

        // Verify tiny (< 28-byte sparse header) non-sparse files are rewound and copied intact.
        let tiny_path = dir.join("tiny.bin");
        let tiny_bytes = b"hello-zbi-13!";
        std::fs::write(&tiny_path, tiny_bytes).unwrap();
        for preserve_holes in [true, false] {
            let out_path = dir.join(format!("tiny_out_{preserve_holes}.raw"));
            let mut disk = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .create(true)
                .open(&out_path)
                .unwrap();
            disk.set_len(4096).unwrap();
            copy_partition(&mut disk, 512..1024, &tiny_path, preserve_holes).unwrap();
            let mut got = vec![0u8; tiny_bytes.len()];
            disk.read_exact_at(&mut got, 512).unwrap();
            assert_eq!(&got, tiny_bytes);
        }
    }

    #[test]
    fn test_is_all_zero() {
        let lengths = [0, 1, 7, 8, 63, 64, 65, 127, 128, 129, 4095, 4096, 4097];
        for len in lengths {
            let zeros = vec![0u8; len];
            assert!(is_all_zero(&zeros), "expected all-zero slice of len {len} to be true");
        }

        // Unaligned sub-slices (`&buf[1..]`, `&buf[3..]`) with non-zero bytes in the skipped prefix.
        let mut backing = vec![0u8; 4097 + 3];
        for offset in [1usize, 3] {
            backing[..offset].fill(0xFF);
            assert!(
                is_all_zero(&backing[offset..]),
                "expected unaligned zero tail &backing[{offset}..] to be true"
            );
            for len in lengths {
                assert!(
                    is_all_zero(&backing[offset..offset + len]),
                    "expected unaligned zero slice [{offset}..{}] to be true",
                    offset + len
                );
            }
            backing[..offset].fill(0);
        }

        // Single non-zero byte at start, 8B/64B chunk boundaries, middle, and remainder positions.
        let buf_len = 4096 + 17;
        let last_rem_idx = buf_len - 1;
        for idx in [0, 1, 7, 63, 64, 128 + 3, 2048, last_rem_idx] {
            for val in [0x01u8, 0x80u8] {
                let mut buf = vec![0u8; buf_len];
                buf[idx] = val;
                assert!(
                    !is_all_zero(&buf),
                    "expected non-zero byte {val:#x} at index {idx} to return false"
                );
                if idx >= 1 {
                    assert!(
                        !is_all_zero(&buf[1..]),
                        "expected non-zero byte {val:#x} at index {idx} in &buf[1..] to return false"
                    );
                }
                if idx >= 3 {
                    assert!(
                        !is_all_zero(&buf[3..]),
                        "expected non-zero byte {val:#x} at index {idx} in &buf[3..] to return false"
                    );
                }
            }
        }

        // Remainder-only and unaligned remainder non-zero bytes across short and boundary lengths.
        for len in [1, 7, 8, 63, 64, 65, 127, 128, 129, 4097] {
            for idx in [0, len / 2, len - 1] {
                let mut buf = vec![0u8; len];
                buf[idx] = 0x55;
                assert!(
                    !is_all_zero(&buf),
                    "len={len}: expected non-zero byte at {idx} to return false"
                );
            }
        }
    }

    #[test]
    fn test_copy_partition_preserve_holes_skips_zero_writes() {
        // Filesystem-independent proof that `preserve_holes = true` issues zero writes
        // to `DontCare`, `Fill(0)`, and 4 KiB-disk-aligned all-zero blocks: pre-fill
        // the backing buffer with 0xDD and verify skipped regions remain 0xDD.
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let (sparse_path, expected_sparse) = build_test_sparse_image(dir);

        for start in [4096u64, 34 * 512] {
            let end = start + expected_sparse.len() as u64;
            let disk_len = end + 4096;
            let probe_path = dir.join(format!("skip_probe_sparse_{start}.raw"));
            std::fs::write(&probe_path, vec![0xDDu8; disk_len as usize]).unwrap();

            let mut disk = OpenOptions::new().read(true).write(true).open(&probe_path).unwrap();
            copy_partition(&mut disk, start..end, &sparse_path, true).unwrap();
            let actual = std::fs::read(&probe_path).unwrap();

            let sr = sparse::reader::SparseReader::new(File::open(&sparse_path).unwrap()).unwrap();
            let mut skipped_blocks = 0usize;
            let mut written_blocks = 0usize;
            for (chunk, _) in sr.chunks() {
                match *chunk {
                    sparse::Chunk::DontCare { start: cs, size } => {
                        let lo = (start + cs) as usize;
                        let hi = lo + size as usize;
                        assert!(
                            actual[lo..hi].iter().all(|&b| b == 0xDD),
                            "start={start}: DontCare [{lo}..{hi}) was unexpectedly written"
                        );
                        skipped_blocks += (size as usize) / HOLE_BLOCK_SIZE;
                    }
                    sparse::Chunk::Fill { start: cs, size, value: 0 } => {
                        let lo = (start + cs) as usize;
                        let hi = lo + size as usize;
                        assert!(
                            actual[lo..hi].iter().all(|&b| b == 0xDD),
                            "start={start}: Fill(0) [{lo}..{hi}) was unexpectedly written"
                        );
                        skipped_blocks += (size as usize) / HOLE_BLOCK_SIZE;
                    }
                    sparse::Chunk::Fill { start: cs, size, .. } => {
                        let lo = (start + cs) as usize;
                        let hi = lo + size as usize;
                        assert_eq!(
                            &actual[lo..hi],
                            &expected_sparse[cs as usize..cs as usize + size as usize]
                        );
                        written_blocks += (size as usize) / HOLE_BLOCK_SIZE;
                    }
                    sparse::Chunk::Raw { start: cs, size } => {
                        let mut pos = 0usize;
                        let len = size as usize;
                        while pos < len {
                            let disk_off = start + cs + pos as u64;
                            let misalign = (disk_off % HOLE_BLOCK_SIZE as u64) as usize;
                            let step = std::cmp::min(len - pos, HOLE_BLOCK_SIZE - misalign);
                            let expected_piece =
                                &expected_sparse[cs as usize + pos..cs as usize + pos + step];
                            let actual_piece = &actual[disk_off as usize..disk_off as usize + step];
                            if is_all_zero(expected_piece) {
                                assert!(
                                    actual_piece.iter().all(|&b| b == 0xDD),
                                    "start={start}: zero Raw piece at {disk_off} was written"
                                );
                                skipped_blocks += 1;
                            } else {
                                assert_eq!(actual_piece, expected_piece);
                                written_blocks += 1;
                            }
                            pos += step;
                        }
                    }
                    sparse::Chunk::Crc32 { .. } => {}
                }
            }
            assert!(skipped_blocks > 2000, "expected >2000 skipped blocks, got {skipped_blocks}");
            assert!(written_blocks > 100, "expected >100 written blocks, got {written_blocks}");
        }

        let mut raw_data = vec![0u8; 700 * 1024];
        raw_data[..100].fill(0x21);
        raw_data[300 * 1024..310 * 1024].fill(0x43);
        let raw_path = dir.join("raw_holes.bin");
        std::fs::write(&raw_path, &raw_data).unwrap();

        for start in [4096u64, 34 * 512] {
            let end = start + raw_data.len() as u64;
            let disk_len = end + 4096;
            let probe_path = dir.join(format!("skip_probe_raw_{start}.raw"));
            std::fs::write(&probe_path, vec![0xDDu8; disk_len as usize]).unwrap();

            let mut disk = OpenOptions::new().read(true).write(true).open(&probe_path).unwrap();
            copy_partition(&mut disk, start..end, &raw_path, true).unwrap();
            let actual = std::fs::read(&probe_path).unwrap();

            let mut skipped_4k_blocks = 0usize;
            let mut written_4k_blocks = 0usize;
            let first_page = (start as usize / HOLE_BLOCK_SIZE) * HOLE_BLOCK_SIZE;
            let last_page_end = (end as usize).div_ceil(HOLE_BLOCK_SIZE) * HOLE_BLOCK_SIZE;
            for page_start in (first_page..last_page_end).step_by(HOLE_BLOCK_SIZE) {
                let page_end = page_start + HOLE_BLOCK_SIZE;
                let overlap_start = std::cmp::max(page_start, start as usize);
                let overlap_end = std::cmp::min(page_end, end as usize);
                let src_slice =
                    &raw_data[overlap_start - start as usize..overlap_end - start as usize];
                if is_all_zero(src_slice) {
                    assert!(
                        actual[overlap_start..overlap_end].iter().all(|&b| b == 0xDD),
                        "raw start={start}: zero block [{overlap_start}..{overlap_end}) was written"
                    );
                    skipped_4k_blocks += 1;
                } else {
                    assert_eq!(&actual[overlap_start..overlap_end], src_slice);
                    written_4k_blocks += 1;
                }
            }
            assert!(skipped_4k_blocks > 100, "expected many skipped 4K blocks for raw");
            assert!(written_4k_blocks > 0, "expected written 4K blocks for raw");
        }
    }

    #[test]
    fn test_copy_partition_clears_stale_bytes_when_preserve_holes_false() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let (sparse_path, expected_sparse) = build_test_sparse_image(dir);

        let start = 34 * 512u64;
        let part_len = expected_sparse.len() as u64 + 8192;
        let disk_path = dir.join("existing_sparse.raw");
        {
            let f = File::create(&disk_path).unwrap();
            f.set_len(start + part_len + 4096).unwrap();
            f.write_all_at(&vec![0xAAu8; part_len as usize + 4096], start).unwrap();
        }
        let mut disk = OpenOptions::new().read(true).write(true).open(&disk_path).unwrap();
        copy_partition(&mut disk, start..start + part_len, &sparse_path, false).unwrap();

        let mut got = vec![0u8; expected_sparse.len()];
        disk.read_exact_at(&mut got, start).unwrap();
        assert_eq!(got, expected_sparse, "stale bytes remained after preserve_holes=false copy");
        // Bytes past min(src_unsparsed_len, max_len) are outside the source length and untouched.
        let mut tail = vec![0u8; 4096];
        disk.read_exact_at(&mut tail, start + expected_sparse.len() as u64).unwrap();
        assert_eq!(tail, vec![0xAAu8; 4096]);

        // Also test a non-sparse zero-filled source against pre-filled stale bytes.
        let zero_raw = dir.join("zero_raw.bin");
        let zero_len = 600 * 1024usize;
        std::fs::write(&zero_raw, vec![0u8; zero_len]).unwrap();
        let raw_disk_path = dir.join("existing_raw.raw");
        {
            let f = File::create(&raw_disk_path).unwrap();
            f.set_len(start + zero_len as u64 + 4096).unwrap();
            f.write_all_at(&vec![0x55u8; zero_len + 4096], start).unwrap();
        }
        let mut raw_disk = OpenOptions::new().read(true).write(true).open(&raw_disk_path).unwrap();
        copy_partition(&mut raw_disk, start..start + zero_len as u64, &zero_raw, false).unwrap();
        let mut got_zeros = vec![0xFFu8; zero_len];
        raw_disk.read_exact_at(&mut got_zeros, start).unwrap();
        assert_eq!(got_zeros, vec![0u8; zero_len], "stale bytes remained in raw copy");
    }

    #[test]
    fn test_copy_partition_truncated_sparse_raw_chunk_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();

        let raw_len = 8192usize;
        let raw_bytes = vec![0xABu8; raw_len];
        let chunks = vec![
            sparse::Chunk::DontCare { start: 0, size: 4096 },
            sparse::Chunk::Raw { start: 0, size: raw_len as u64 },
        ];
        let unsparsed_len = 4096 + raw_len as u64;

        let sparse_path = dir.join("truncated.sparse.blk");
        {
            let mut sparse_out = File::create(&sparse_path).unwrap();
            sparse::SparseFileWriter::new(chunks)
                .write(&mut std::io::Cursor::new(&raw_bytes), &mut sparse_out)
                .unwrap();
            sparse_out.flush().unwrap();
            let full_len = sparse_out.metadata().unwrap().len();
            // Trim 1 KiB off the trailing Chunk::Raw payload while keeping all sparse
            // and chunk headers intact so SparseReader::new still succeeds via seek.
            sparse_out.set_len(full_len - 1024).unwrap();
            sparse_out.sync_all().unwrap();
        }

        assert!(
            sparse::reader::SparseReader::new(File::open(&sparse_path).unwrap()).is_ok(),
            "header and chunk headers should remain intact for SparseReader::new"
        );

        for preserve_holes in [true, false] {
            let disk_path = dir.join(format!("disk_{preserve_holes}.raw"));
            let mut disk = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .create(true)
                .open(&disk_path)
                .unwrap();
            disk.set_len(unsparsed_len).unwrap();

            let err = copy_partition(&mut disk, 0..unsparsed_len, &sparse_path, preserve_holes)
                .unwrap_err();
            assert!(
                err.to_string().contains("unexpected EOF reading sparse raw chunk"),
                "preserve_holes={preserve_holes}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn test_run_resize_vs_no_resize_fxfs_sparse_holes_and_stale_zero_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let supports_sparse = fs_supports_sparse_holes(dir);
        let test_data_dir = test_data_dir();

        let (fxfs_sparse_path, expected_fxfs) = build_test_sparse_image(dir);
        let bootloader = dir.join("bootloader.efi");
        let zircon_a = dir.join("zircon_a.zbi");
        let vbmeta_a = dir.join("vbmeta_a.vbmeta");
        std::fs::write(&bootloader, vec![0x11u8; 4096]).unwrap();
        // Give zircon_a leading data and a trailing 1 MiB zero block.
        let mut zbi_bytes = vec![0u8; 1024 * 1024 + 4096];
        zbi_bytes[..4096].fill(0x22);
        std::fs::write(&zircon_a, &zbi_bytes).unwrap();
        std::fs::write(&vbmeta_a, vec![0x33u8; 4096]).unwrap();

        const IMAGE_SIZE: u64 = 64 * 1024 * 1024;
        const EFI_SIZE: u64 = 40_000_000;
        const ABR_SIZE: u64 = 2 * 1024 * 1024;
        let resized_path = dir.join("resized_fxfs.raw");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                resized_path.as_str(),
                "--no-dup-abr",
                "--use-fxfs",
                "--fxfs",
                fxfs_sparse_path.as_str(),
                "--efi-size",
                &EFI_SIZE.to_string(),
                "--abr-size",
                &ABR_SIZE.to_string(),
                "--resize",
                &IMAGE_SIZE.to_string(),
                "--seed",
                "test_sparse_holes_run",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-a",
                zircon_a.as_str(),
                "--vbmeta-a",
                vbmeta_a.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("run with --resize failed");

        let gpt_disk = read_disk(&resized_path).unwrap();
        let lbs = *gpt_disk.logical_block_size();
        let fxfs_part = gpt_disk.partitions().values().find(|p| p.name == "fvm").unwrap();
        let fxfs_start = fxfs_part.bytes_start(lbs).unwrap();
        let fxfs_len = fxfs_part.bytes_len(lbs).unwrap();
        assert!(fxfs_len >= expected_fxfs.len() as u64);

        let resized_file = File::open(&resized_path).unwrap();
        let mut actual_fxfs = vec![0u8; expected_fxfs.len()];
        resized_file.read_exact_at(&mut actual_fxfs, fxfs_start).unwrap();
        assert_eq!(actual_fxfs, expected_fxfs);

        // Pre-fill an existing 64 MiB image with stale 0x55 bytes and run without `--resize`.
        let existing_path = dir.join("existing_fxfs.raw");
        {
            let f = File::create(&existing_path).unwrap();
            f.set_len(IMAGE_SIZE).unwrap();
            f.write_all_at(&vec![0x55u8; expected_fxfs.len()], fxfs_start).unwrap();
        }
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                existing_path.as_str(),
                "--no-dup-abr",
                "--use-fxfs",
                "--fxfs",
                fxfs_sparse_path.as_str(),
                "--efi-size",
                &EFI_SIZE.to_string(),
                "--abr-size",
                &ABR_SIZE.to_string(),
                "--seed",
                "test_sparse_holes_run",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-a",
                zircon_a.as_str(),
                "--vbmeta-a",
                vbmeta_a.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("run without --resize failed");

        let existing_file = File::open(&existing_path).unwrap();
        let mut existing_fxfs = vec![0xFFu8; expected_fxfs.len()];
        existing_file.read_exact_at(&mut existing_fxfs, fxfs_start).unwrap();
        assert_eq!(
            existing_fxfs, expected_fxfs,
            "run without --resize must overwrite stale bytes with zeros across sparse holes"
        );

        if supports_sparse {
            resized_file.sync_all().unwrap();
            existing_file.sync_all().unwrap();
            let resized_alloc = resized_file.metadata().unwrap().blocks() * 512;
            let existing_alloc = existing_file.metadata().unwrap().blocks() * 512;
            assert!(
                resized_alloc < existing_alloc / 2,
                "expected --resize output to preserve sparse holes (resized_alloc={resized_alloc}, existing_alloc={existing_alloc})"
            );
        }
    }

    #[test]
    fn test_recovery_only_empty_system_disk_layout_abr_and_sparse_holes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let test_data_dir = test_data_dir();
        let supports_sparse = fs_supports_sparse_holes(dir);

        let bootloader = dir.join("bootloader.efi");
        let zircon_r = dir.join("zircon_r.zbi");
        let vbmeta_r = dir.join("vbmeta_r.vbmeta");
        std::fs::write(&bootloader, vec![0x11u8; 4096]).unwrap();
        std::fs::write(&zircon_r, vec![0x5Au8; 16 * 1024]).unwrap();
        std::fs::write(&vbmeta_r, vec![0x6Bu8; 2048]).unwrap();

        const EFI_BYTES: u64 = 40_000_000;
        const ABR_BYTES: u64 = 8 * 1024 * 1024;
        const SYSTEM_DISK_BYTES: u64 = 32 * 1024 * 1024;
        const IMAGE_SIZE: u64 = 128 * 1024 * 1024;

        let efi_str = EFI_BYTES.to_string();
        let abr_str = ABR_BYTES.to_string();
        let system_disk_str = SYSTEM_DISK_BYTES.to_string();
        let image_size_str = IMAGE_SIZE.to_string();

        // Sub-case 1: --vbmeta-r omitted, --system-disk-size set, --resize creates sparse image.
        let disk_no_vbmeta = dir.join("recovery_no_vbmeta.raw");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk_no_vbmeta.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--efi-size",
                &efi_str,
                "--abr-size",
                &abr_str,
                "--system-disk-size",
                &system_disk_str,
                "--resize",
                &image_size_str,
                "--seed",
                "test_recovery_only",
                "--depfile",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-r",
                zircon_r.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("recovery-only empty-system-disk run without vbmeta-r failed");

        assert_eq!(std::fs::metadata(&disk_no_vbmeta).unwrap().len(), IMAGE_SIZE);
        let depfile = std::fs::read_to_string(format!("{disk_no_vbmeta}.d")).unwrap();
        assert!(depfile.contains("bootloader.efi"), "depfile missing bootloader: {depfile}");
        assert!(depfile.contains("zircon_r.zbi"), "depfile missing zircon_r: {depfile}");
        assert!(!depfile.contains("vbmeta_r"), "depfile unexpectedly contains vbmeta_r: {depfile}");

        let gpt_disk = read_disk(&disk_no_vbmeta).unwrap();
        let lbs = *gpt_disk.logical_block_size();
        let block_size = u64::from(lbs);
        let find_part = |name: &str| {
            gpt_disk
                .partitions()
                .values()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("missing partition {name}"))
                .clone()
        };

        let expected_layout = [
            ("bootloader", GUID_BOOTLOADER_STRING, EFI_BYTES),
            ("zircon_a", GPT_ZIRCON_ABR_TYPE_GUID, ABR_BYTES),
            ("vbmeta_a", GPT_VBMETA_ABR_TYPE_GUID, args::VBMETA_SIZE),
            ("zircon_b", GPT_ZIRCON_ABR_TYPE_GUID, block_size),
            ("vbmeta_b", GPT_VBMETA_ABR_TYPE_GUID, block_size),
            ("zircon_r", GPT_ZIRCON_ABR_TYPE_GUID, ABR_BYTES),
            ("vbmeta_r", GPT_VBMETA_ABR_TYPE_GUID, args::VBMETA_SIZE),
            ("durable_boot", GPT_DURABLE_BOOT_TYPE_GUID, args::VBMETA_SIZE),
            ("fvm", GPT_FVM_TYPE_GUID, SYSTEM_DISK_BYTES),
        ];
        assert_eq!(gpt_disk.partitions().len(), expected_layout.len());
        for (name, expected_type, expected_size) in expected_layout {
            let p = find_part(name);
            assert_eq!(p.part_type_guid, expected_type, "wrong type GUID for {name}");
            assert_eq!(p.bytes_len(lbs).unwrap(), expected_size, "wrong size for {name}");
        }

        let file = File::open(&disk_no_vbmeta).unwrap();
        let mut zircon_r_actual = vec![0u8; 16 * 1024];
        file.read_exact_at(&mut zircon_r_actual, find_part("zircon_r").bytes_start(lbs).unwrap())
            .unwrap();
        assert_eq!(zircon_r_actual, vec![0x5Au8; 16 * 1024]);

        for unpopulated in ["zircon_a", "vbmeta_a", "zircon_b", "vbmeta_b", "vbmeta_r"] {
            let mut sector = vec![0xFFu8; block_size as usize];
            file.read_exact_at(&mut sector, find_part(unpopulated).bytes_start(lbs).unwrap())
                .unwrap();
            assert_eq!(sector, vec![0u8; block_size as usize], "{unpopulated} must start zeroed");
        }

        let mut fvm_header = vec![0xFFu8; 64 * 1024];
        file.read_exact_at(&mut fvm_header, find_part("fvm").bytes_start(lbs).unwrap()).unwrap();
        assert_eq!(fvm_header, vec![0u8; 64 * 1024]);

        // Verify durable_boot ABR metadata marks A and B unbootable (priority 0) so R boots.
        let mut abr_buf = [0u8; std::mem::size_of::<AbrData>() + 4];
        file.read_exact_at(&mut abr_buf, find_part("durable_boot").bytes_start(lbs).unwrap())
            .unwrap();
        let (body, crc_bytes) = abr_buf.split_at(std::mem::size_of::<AbrData>());
        assert_eq!(&body[0..4], b"\0AB0");
        assert_eq!(body[4], 2);
        assert_eq!(body[5], 1);
        assert_eq!(&body[8..11], &[0, MAX_TRIES, 0]);
        assert_eq!(&body[12..15], &[0, MAX_TRIES, 0]);
        let expected_crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(body);
        assert_eq!(u32::from_be_bytes(crc_bytes.try_into().unwrap()), expected_crc);

        if supports_sparse {
            file.sync_all().unwrap();
            let allocated = file.metadata().unwrap().blocks() * 512;
            assert!(
                allocated < SYSTEM_DISK_BYTES / 2,
                "expected sparse holes across empty partitions (allocated={allocated})"
            );
        }

        // Sub-case 2: --vbmeta-r provided and --system-disk-size omitted claims remaining free sectors.
        let disk_with_vbmeta = dir.join("recovery_with_vbmeta.raw");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk_with_vbmeta.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--efi-size",
                &efi_str,
                "--abr-size",
                &abr_str,
                "--resize",
                &image_size_str,
                "--seed",
                "test_recovery_only_vbmeta",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-r",
                zircon_r.as_str(),
                "--vbmeta-r",
                vbmeta_r.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("recovery-only empty-system-disk run with vbmeta-r failed");

        let gpt_disk2 = read_disk(&disk_with_vbmeta).unwrap();
        let lbs2 = *gpt_disk2.logical_block_size();
        let vbmeta_r_part2 =
            gpt_disk2.partitions().values().find(|p| p.name == "vbmeta_r").unwrap();
        let fvm_part2 = gpt_disk2.partitions().values().find(|p| p.name == "fvm").unwrap();
        assert_eq!(fvm_part2.part_type_guid, GPT_FVM_TYPE_GUID);
        assert!(fvm_part2.bytes_len(lbs2).unwrap() > SYSTEM_DISK_BYTES);

        let mut vbmeta_r_actual = vec![0u8; 2048];
        File::open(&disk_with_vbmeta)
            .unwrap()
            .read_exact_at(&mut vbmeta_r_actual, vbmeta_r_part2.bytes_start(lbs2).unwrap())
            .unwrap();
        assert_eq!(vbmeta_r_actual, vec![0x6Bu8; 2048]);
    }

    #[test]
    fn test_recovery_only_empty_system_disk_without_resize_clears_stale_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let test_data_dir = test_data_dir();

        let bootloader = dir.join("bootloader.efi");
        let zircon_r = dir.join("zircon_r.zbi");
        std::fs::write(&bootloader, vec![0x11u8; 4096]).unwrap();
        std::fs::write(&zircon_r, vec![0x5Au8; 8192]).unwrap();

        const EFI_BYTES: u64 = 40_000_000;
        const ABR_BYTES: u64 = 1024 * 1024;
        const IMAGE_SIZE: u64 = 64 * 1024 * 1024;

        let efi_str = EFI_BYTES.to_string();
        let abr_str = ABR_BYTES.to_string();
        let image_size_str = IMAGE_SIZE.to_string();

        // Discover deterministic partition offsets with an initial resized run.
        let probe_path = dir.join("probe.raw");
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                probe_path.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--efi-size",
                &efi_str,
                "--abr-size",
                &abr_str,
                "--resize",
                &image_size_str,
                "--seed",
                "test_stale_clear",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-r",
                zircon_r.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .unwrap();

        let probe_gpt = read_disk(&probe_path).unwrap();
        let lbs = *probe_gpt.logical_block_size();
        let block_size = u64::from(lbs);
        let find_probe =
            |name: &str| probe_gpt.partitions().values().find(|p| p.name == name).unwrap().clone();

        const FXFS_BACKUP_OFFSET: u64 = 512 * 1024;
        const HEADER_CLEAR_LEN: u64 = 64 * 1024;

        let fvm = find_probe("fvm");
        let fvm_start = fvm.bytes_start(lbs).unwrap();
        let fvm_len = fvm.bytes_len(lbs).unwrap();
        assert!(
            fvm_len > FXFS_BACKUP_OFFSET + HEADER_CLEAR_LEN,
            "expected default fvm partition > 576 KiB, got {fvm_len}"
        );

        // Create a pre-populated untruncated image with 0xAA bytes across every unused partition,
        // the first 64 KiB of "fvm", and the 512 KiB Fxfs backup superblock region.
        let existing_path = dir.join("existing.raw");
        {
            let f = File::create(&existing_path).unwrap();
            f.set_len(IMAGE_SIZE).unwrap();
            for name in ["zircon_a", "vbmeta_a", "zircon_b", "vbmeta_b", "vbmeta_r"] {
                f.write_all_at(
                    &vec![0xAAu8; block_size as usize],
                    find_probe(name).bytes_start(lbs).unwrap(),
                )
                .unwrap();
            }
            f.write_all_at(&vec![0xAAu8; HEADER_CLEAR_LEN as usize], fvm_start).unwrap();
            f.write_all_at(
                &vec![0xAAu8; HEADER_CLEAR_LEN as usize],
                fvm_start + FXFS_BACKUP_OFFSET,
            )
            .unwrap();
        }

        // Run WITHOUT --resize so untruncated header blocks must be zeroed in place.
        run(TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                existing_path.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--efi-size",
                &efi_str,
                "--abr-size",
                &abr_str,
                "--seed",
                "test_stale_clear",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-r",
                zircon_r.as_str(),
                "--mkfs-msdosfs",
                test_data_dir.join("mkfs-msdosfs").as_str(),
            ],
        )
        .unwrap())
        .expect("run without --resize failed");

        let file = File::open(&existing_path).unwrap();
        for name in ["zircon_a", "vbmeta_a", "zircon_b", "vbmeta_b", "vbmeta_r"] {
            let mut sector = vec![0xFFu8; block_size as usize];
            file.read_exact_at(&mut sector, find_probe(name).bytes_start(lbs).unwrap()).unwrap();
            assert_eq!(sector, vec![0u8; block_size as usize], "stale bytes left in {name}");
        }

        let mut fvm_header = vec![0xFFu8; HEADER_CLEAR_LEN as usize];
        file.read_exact_at(&mut fvm_header, fvm_start).unwrap();
        assert_eq!(
            fvm_header,
            vec![0u8; HEADER_CLEAR_LEN as usize],
            "stale bytes left in fvm header"
        );

        let mut fvm_backup = vec![0xFFu8; HEADER_CLEAR_LEN as usize];
        file.read_exact_at(&mut fvm_backup, fvm_start + FXFS_BACKUP_OFFSET).unwrap();
        assert_eq!(
            fvm_backup,
            vec![0u8; HEADER_CLEAR_LEN as usize],
            "stale bytes left in fvm backup superblock region"
        );

        // Verify bounds safety for smaller-than-512KiB (<64 KiB) and partial-backup
        // (512 KiB..576 KiB) fvm partitions: only bytes inside fvm_part are cleared,
        // leaving trailing sentinel bytes untouched.
        for system_disk_size in [32 * 1024u64, FXFS_BACKUP_OFFSET + 8192] {
            let size_str = system_disk_size.to_string();
            let small_path = dir.join(format!("small_{system_disk_size}.raw"));
            let sentinel_len = (FXFS_BACKUP_OFFSET + HEADER_CLEAR_LEN - system_disk_size) as usize;
            {
                let f = File::create(&small_path).unwrap();
                f.set_len(IMAGE_SIZE).unwrap();
                let init_clear = std::cmp::min(system_disk_size, HEADER_CLEAR_LEN) as usize;
                f.write_all_at(&vec![0xAAu8; init_clear], fvm_start).unwrap();
                if let Some(backup_len) = system_disk_size.checked_sub(FXFS_BACKUP_OFFSET) {
                    f.write_all_at(
                        &vec![0xAAu8; backup_len as usize],
                        fvm_start + FXFS_BACKUP_OFFSET,
                    )
                    .unwrap();
                }
                f.write_all_at(&vec![0xBBu8; sentinel_len], fvm_start + system_disk_size).unwrap();
            }

            run(TopLevel::from_args(
                &["make-fuchsia-vol"],
                &[
                    small_path.as_str(),
                    "--recovery-only",
                    "--empty-system-disk",
                    "--abr-boot",
                    "r",
                    "--efi-size",
                    &efi_str,
                    "--abr-size",
                    &abr_str,
                    "--system-disk-size",
                    &size_str,
                    "--seed",
                    "test_stale_clear",
                    "--bootloader",
                    bootloader.as_str(),
                    "--zircon-r",
                    zircon_r.as_str(),
                    "--mkfs-msdosfs",
                    test_data_dir.join("mkfs-msdosfs").as_str(),
                ],
            )
            .unwrap())
            .expect("bounded small fvm run without --resize failed");

            let small_gpt = read_disk(&small_path).unwrap();
            let small_fvm = small_gpt.partitions().values().find(|p| p.name == "fvm").unwrap();
            assert_eq!(small_fvm.bytes_start(*small_gpt.logical_block_size()).unwrap(), fvm_start);
            assert_eq!(
                small_fvm.bytes_len(*small_gpt.logical_block_size()).unwrap(),
                system_disk_size
            );

            let small_file = File::open(&small_path).unwrap();
            let head_len = std::cmp::min(system_disk_size, HEADER_CLEAR_LEN) as usize;
            let mut head = vec![0xFFu8; head_len];
            small_file.read_exact_at(&mut head, fvm_start).unwrap();
            assert_eq!(head, vec![0u8; head_len], "stale head bytes for size {system_disk_size}");

            if let Some(backup_len) = system_disk_size.checked_sub(FXFS_BACKUP_OFFSET) {
                let mut backup = vec![0xFFu8; backup_len as usize];
                small_file.read_exact_at(&mut backup, fvm_start + FXFS_BACKUP_OFFSET).unwrap();
                assert_eq!(
                    backup,
                    vec![0u8; backup_len as usize],
                    "stale backup bytes for size {system_disk_size}"
                );
            }

            let mut trailing = vec![0u8; sentinel_len];
            small_file.read_exact_at(&mut trailing, fvm_start + system_disk_size).unwrap();
            assert_eq!(
                trailing,
                vec![0xBBu8; sentinel_len],
                "clearing overran fvm partition end for size {system_disk_size}"
            );
        }
    }

    #[test]
    fn test_recovery_only_and_empty_system_disk_check_args_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();
        let bootloader = dir.join("bootloader.efi");
        std::fs::write(&bootloader, b"efi").unwrap();

        // 1. PB with Fxfs + system_a + system_r under --recovery-only --empty-system-disk:
        //    must ignore system_a/system_b/Fxfs, pull zircon_r/vbmeta_r from system_r, keep
        //    ramdisk_only=false, and omit system_a/Fxfs files from --depfile.
        let fxfs_pb_dir = dir.join("pb_fxfs");
        std::fs::create_dir_all(&fxfs_pb_dir).unwrap();
        write_test_v2_bundle(&fxfs_pb_dir, true);

        let disk = dir.join("disk.raw");
        let mut args = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--depfile",
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                fxfs_pb_dir.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut args).unwrap();
        assert!(!args.ramdisk_only);
        assert!(!args.use_fxfs);
        assert!(!args.use_sparse_fvm);
        assert!(args.zircon_a.is_none());
        assert!(args.vbmeta_a.is_none());
        assert!(args.zircon_b.is_none());
        assert!(args.vbmeta_b.is_none());
        assert!(args.zbi.is_none());
        assert!(args.zedboot.is_none());
        assert!(args.fxfs.is_none());
        assert!(args.blob.is_none());
        assert!(args.sparse_fvm.is_none());
        assert_eq!(args.zircon_r.as_ref().unwrap().file_name(), Some("zedboot.zbi"));
        assert_eq!(args.vbmeta_r.as_ref().unwrap().file_name(), Some("zedboot.vbmeta"));

        let depfile = std::fs::read_to_string(format!("{disk}.d")).unwrap();
        assert!(depfile.contains("zedboot.zbi"), "depfile missing zedboot.zbi: {depfile}");
        assert!(depfile.contains("zedboot.vbmeta"), "depfile missing zedboot.vbmeta: {depfile}");
        for excluded in ["fuchsia.zbi", "fuchsia.vbmeta", "fxfs.sparse.blk"] {
            assert!(
                !depfile.contains(excluded),
                "depfile unexpectedly contains {excluded}: {depfile}"
            );
        }

        // 2. PB without storage images (normally inferred ramdisk_only) with --empty-system-disk:
        //    must keep args.ramdisk_only == false so the empty "fvm" partition is still created.
        let bringup_pb_dir = dir.join("pb_bringup");
        std::fs::create_dir_all(&bringup_pb_dir).unwrap();
        write_test_v2_bundle(&bringup_pb_dir, false);
        let mut empty_only_args = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk.as_str(),
                "--empty-system-disk",
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                bringup_pb_dir.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut empty_only_args).unwrap();
        assert!(!empty_only_args.ramdisk_only);
        assert!(!empty_only_args.use_fxfs);
        assert_eq!(empty_only_args.zircon_a.as_ref().unwrap().file_name(), Some("fuchsia.zbi"));

        // 3. CLI --zedboot fallback overrides PB system_r, while CLI --zircon-r overrides --zedboot,
        //    and --zbi is ignored under --recovery-only.
        let cli_zedboot = dir.join("cli_zedboot.zbi");
        let cli_zircon_r = dir.join("cli_zircon_r.zbi");
        let cli_zbi = dir.join("cli_zbi.zbi");
        let mut zedboot_fallback = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                fxfs_pb_dir.as_str(),
                "--zbi",
                cli_zbi.as_str(),
                "--zedboot",
                cli_zedboot.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut zedboot_fallback).unwrap();
        assert!(zedboot_fallback.zircon_a.is_none());
        assert!(zedboot_fallback.zircon_b.is_none());
        assert_eq!(zedboot_fallback.zircon_r.as_ref(), Some(&cli_zedboot));

        let mut zircon_r_wins = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--bootloader",
                bootloader.as_str(),
                "--zedboot",
                cli_zedboot.as_str(),
                "--zircon-r",
                cli_zircon_r.as_str(),
            ],
        )
        .unwrap();
        check_args(&mut zircon_r_wins).unwrap();
        assert_eq!(zircon_r_wins.zircon_r.as_ref(), Some(&cli_zircon_r));

        // 4. Incompatible flags and missing required inputs return clear errors.
        let bad_empty_cases: &[&[&str]] = &[
            &["--empty-system-disk", "--ramdisk-only"],
            &["--empty-system-disk", "--blob", "blob.blk"],
            &["--empty-system-disk", "--sparse-fvm", "fvm.sparse.blk"],
            &["--empty-system-disk", "--use-sparse-fvm"],
            &["--empty-system-disk", "--fxfs", "fxfs.blk"],
            &["--empty-system-disk", "--use-fxfs"],
        ];
        for extra in bad_empty_cases {
            let mut argv = vec![
                disk.as_str(),
                "--bootloader",
                bootloader.as_str(),
                "--product-bundle",
                bringup_pb_dir.as_str(),
            ];
            argv.extend_from_slice(extra);
            let mut parsed = TopLevel::from_args(&["make-fuchsia-vol"], &argv).unwrap();
            let err = check_args(&mut parsed).unwrap_err();
            assert!(
                err.to_string().contains("--empty-system-disk incompatible with"),
                "{extra:?}: {err}"
            );
        }

        let bad_recovery_cases: &[(&[&str], &str)] = &[
            (&["--recovery-only"], "--recovery-only is only supported with --abr-boot r"),
            (
                &["--recovery-only", "--abr-boot", "b"],
                "--recovery-only is only supported with --abr-boot r",
            ),
            (
                &["--recovery-only", "--abr-boot", "r", "--no-abr"],
                "--recovery-only incompatible with --no-abr",
            ),
            (
                &["--recovery-only", "--abr-boot", "r", "--no-dup-abr"],
                "--recovery-only incompatible with --no-dup-abr",
            ),
            (
                &["--recovery-only", "--no-dup-abr"],
                "--recovery-only incompatible with --no-dup-abr",
            ),
        ];
        for (extra, expected_err) in bad_recovery_cases {
            let mut argv = vec![
                disk.as_str(),
                "--empty-system-disk",
                "--bootloader",
                bootloader.as_str(),
                "--zircon-r",
                cli_zircon_r.as_str(),
            ];
            argv.extend_from_slice(extra);
            let mut parsed = TopLevel::from_args(&["make-fuchsia-vol"], &argv).unwrap();
            let err = check_args(&mut parsed).unwrap_err();
            assert!(err.to_string().contains(expected_err), "{extra:?}: {err}");
        }

        let mut missing_zircon_r = TopLevel::from_args(
            &["make-fuchsia-vol"],
            &[
                disk.as_str(),
                "--recovery-only",
                "--empty-system-disk",
                "--abr-boot",
                "r",
                "--bootloader",
                bootloader.as_str(),
            ],
        )
        .unwrap();
        let err = check_args(&mut missing_zircon_r).unwrap_err();
        assert!(err.to_string().contains("Missing --zircon-r"), "{err}");
    }
}
