// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fvm_lib::metadata::{BLOCK_SIZE, MAX_PARTITIONS, Metadata, PartitionEntry, SliceEntry};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use tempfile::TempDir;
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

const SLICE_SIZE: u64 = 32 * 1024;
const LZ4_MAGIC: u32 = 0x184D_2204;

// Sparse FVM format constants from //src/storage/fvm/fvm_sparse.h.
const SPARSE_FORMAT_MAGIC: u64 = 0x5352_5053_204d_5646;
const SPARSE_FORMAT_VERSION: u64 = 0x3;
const SPARSE_FLAG_LZ4: u32 = 0x1;
const SPARSE_FLAG_ZXCRYPT: u32 = 0x2;
const PARTITION_DESCRIPTOR_MAGIC: u64 = 0x0bde_4df7_cf5c_4c5d;
const EXTENT_DESCRIPTOR_MAGIC: u64 = 0xa5b8_7429_06e8_382e;

// Raw NAND FTL image header constants from //src/storage/volume_image/ftl/raw_nand_image.h.
const RAW_NAND_MAGIC: u64 = 0x12A1_7178_711A_711D;
const RAW_NAND_MAJOR_VERSION: u32 = 1;
const RAW_NAND_MINOR_VERSION: u32 = 1;
const RAW_NAND_FLAG_REQUIRE_WIPE_BEFORE_FLASH: u32 = 0x1;
const RAW_NAND_IMAGE_FORMAT_RAW: u32 = 0;

// Blobfs and Minfs superblock constants from //src/storage/{blobfs,minfs}/format.h.
const BLOBFS_MAGIC0: u64 = 0xac21_5347_9e69_4d21;
const BLOBFS_MAGIC1: u64 = 0x9850_00d4_d4d3_d314;
const BLOBFS_FLAG_FVM: u32 = 0x4;

const MINFS_MAGIC0: u64 = 0x0021_5346_6e69_4d21;
const MINFS_MAGIC1: u64 = 0x3850_00d3_d3d3_d304;
const MINFS_FLAG_FVM: u32 = 0x2;

#[repr(C, packed)]
#[derive(Clone, Copy, KnownLayout, FromBytes, Immutable, Unaligned)]
struct SparseImageHeader {
    magic: u64,
    version: u64,
    header_length: u64,
    slice_size: u64,
    partition_count: u64,
    maximum_disk_size: u64,
    flags: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy, KnownLayout, FromBytes, Immutable, Unaligned)]
struct SparsePartitionDescriptor {
    magic: u64,
    type_guid: [u8; 16],
    name: [u8; 24],
    flags: u32,
    extent_count: u32,
}

impl SparsePartitionDescriptor {
    fn name_str(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        std::str::from_utf8(&self.name[..end]).expect("partition name should be valid UTF-8")
    }
}

#[repr(C, packed)]
#[derive(Clone, Copy, KnownLayout, FromBytes, Immutable, Unaligned)]
struct SparseExtentDescriptor {
    magic: u64,
    _slice_start: u64,
    slice_count: u64,
    extent_length: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy, KnownLayout, FromBytes, Immutable, Unaligned)]
struct RawNandImageHeader {
    magic: u64,
    version_major: u32,
    version_minor: u32,
    flags: u32,
    format: u32,
    page_size: u32,
    oob_size: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, KnownLayout, FromBytes, Immutable)]
struct BlobfsSuperblockPrefix {
    magic0: u64,
    magic1: u64,
    _major_version: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, KnownLayout, FromBytes, Immutable)]
struct MinfsSuperblockPrefix {
    magic0: u64,
    magic1: u64,
    _major_version: u32,
    _deprecated2: u32,
    _checksum: u32,
    _generation_count: u32,
    flags: u32,
}

struct CommandResult {
    success: bool,
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl CommandResult {
    fn diagnostics(&self) -> String {
        format!(
            "exit_code={:?}\nstdout:\n{}\nstderr:\n{}",
            self.status_code, self.stdout, self.stderr
        )
    }
}

struct HostTools {
    fvm: PathBuf,
    blobfs: PathBuf,
    minfs: PathBuf,
}

fn find_host_tool(name: &str) -> PathBuf {
    let rel = Path::new("fvm_test_data").join(name);
    if rel.exists() {
        return rel;
    }
    let mut dir = std::env::current_exe().expect("failed to resolve current_exe()");
    while dir.pop() {
        let candidate = dir.join(&rel);
        if candidate.exists() {
            return candidate;
        }
    }
    panic!(
        "Could not find host tool '{name}' at {rel:?} relative to cwd {:?} or ancestors of {:?}",
        std::env::current_dir().ok(),
        std::env::current_exe().ok(),
    );
}

fn host_tools() -> &'static HostTools {
    static TOOLS: OnceLock<HostTools> = OnceLock::new();
    TOOLS.get_or_init(|| HostTools {
        fvm: find_host_tool("fvm"),
        blobfs: find_host_tool("blobfs"),
        minfs: find_host_tool("minfs"),
    })
}

fn run_tool(tool: &Path, args: &[&str]) -> CommandResult {
    let output = Command::new(tool)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {tool:?}: {e}"));
    CommandResult {
        success: output.status.success(),
        status_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_fvm(args: &[&str]) -> CommandResult {
    run_tool(&host_tools().fvm, args)
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths should be valid UTF-8")
}

fn create_blobfs_fixture(dir: &Path) -> PathBuf {
    // Create a deterministic 12 KiB blob and build a blobfs image containing it.
    let sample_blob = dir.join("sample_blob.bin");
    let payload: Vec<u8> = (0..(12 * 1024)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    fs::write(&sample_blob, &payload).expect("failed to write sample blob");

    let blobfs = dir.join("blobfs.blk");
    let res = run_tool(
        &host_tools().blobfs,
        &[path_str(&blobfs), "create", "--blob", path_str(&sample_blob)],
    );
    assert!(res.success, "blobfs create failed:\n{}", res.diagnostics());
    fs::remove_file(&sample_blob).expect("failed to remove temporary sample blob");
    blobfs
}

fn create_minfs_fixture(dir: &Path) -> PathBuf {
    let minfs = dir.join("minfs.blk");
    let minfs_spec = format!("{}@16M", path_str(&minfs));
    let res = run_tool(&host_tools().minfs, &[&minfs_spec, "create"]);
    assert!(res.success, "minfs create failed:\n{}", res.diagnostics());
    minfs
}

fn create_sparse_uncompressed_fixture(dir: &Path, blobfs: &Path, minfs: &Path) -> PathBuf {
    let out = dir.join("fixture.uncompressed.sparse.blk");
    let res = run_fvm(&[
        path_str(&out),
        "sparse",
        "--slice",
        "32k",
        "--max-disk-size",
        "32M",
        "--blob",
        path_str(blobfs),
        "--data",
        path_str(minfs),
    ]);
    assert!(res.success, "sparse uncompressed fixture failed:\n{}", res.diagnostics());
    out
}

fn create_sparse_lz4_fixture(dir: &Path, blobfs: &Path, minfs: &Path) -> PathBuf {
    let out = dir.join("fixture.lz4.sparse.blk");
    let res = run_fvm(&[
        path_str(&out),
        "sparse",
        "--compress",
        "lz4",
        "--slice",
        "32k",
        "--max-disk-size",
        "32M",
        "--blob",
        path_str(blobfs),
        "--data",
        path_str(minfs),
        "--reserve-slices",
        "2",
    ]);
    assert!(res.success, "sparse lz4 fixture failed:\n{}", res.diagnostics());
    out
}

fn create_small_sparse_lz4_fixture(dir: &Path, blobfs: &Path) -> PathBuf {
    let out = dir.join("small.lz4.sparse.blk");
    let res = run_fvm(&[
        path_str(&out),
        "sparse",
        "--compress",
        "lz4",
        "--slice",
        "32k",
        "--blob",
        path_str(blobfs),
    ]);
    assert!(res.success, "small sparse lz4 fixture failed:\n{}", res.diagnostics());
    out
}

fn create_small_sparse_uncompressed_fixture(dir: &Path, blobfs: &Path) -> PathBuf {
    let out = dir.join("small.uncompressed.sparse.blk");
    let res = run_fvm(&[path_str(&out), "sparse", "--slice", "32k", "--blob", path_str(blobfs)]);
    assert!(res.success, "small sparse uncompressed fixture failed:\n{}", res.diagnostics());
    out
}

fn create_empty_file(path: &Path, size: u64) {
    let file = File::create(path).unwrap_or_else(|e| panic!("failed to create {path:?}: {e}"));
    if size > 0 {
        file.set_len(size).unwrap_or_else(|e| panic!("failed to set_len({size}) on {path:?}: {e}"));
    }
}

fn create_filled_file(path: &Path, size: usize, fill_byte: u8) {
    let mut file = File::create(path).unwrap_or_else(|e| panic!("failed to create {path:?}: {e}"));
    let chunk = vec![fill_byte; size.min(64 * 1024)];
    let mut remaining = size;
    while remaining > 0 {
        let to_write = remaining.min(chunk.len());
        file.write_all(&chunk[..to_write])
            .unwrap_or_else(|e| panic!("failed to write {path:?}: {e}"));
        remaining -= to_write;
    }
}

fn read_bytes_at(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    let mut file = File::open(path).unwrap_or_else(|e| panic!("failed to open {path:?}: {e}"));
    file.seek(SeekFrom::Start(offset))
        .unwrap_or_else(|e| panic!("failed to seek {path:?} to {offset}: {e}"));
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)
        .unwrap_or_else(|e| panic!("failed to read {len} bytes at {offset} from {path:?}: {e}"));
    buf
}

fn read_struct_at<T: FromBytes + KnownLayout + Immutable>(path: &Path, offset: u64) -> T {
    let bytes = read_bytes_at(path, offset, std::mem::size_of::<T>());
    T::read_from_bytes(&bytes)
        .unwrap_or_else(|e| panic!("failed to parse struct from {path:?} at {offset}: {e:?}"))
}

fn assert_valid_fvm_blobfs_superblock(path: &Path) {
    let sb: BlobfsSuperblockPrefix = read_struct_at(path, 0);
    assert_eq!(sb.magic0, BLOBFS_MAGIC0);
    assert_eq!(sb.magic1, BLOBFS_MAGIC1);
    assert_ne!(sb.flags & BLOBFS_FLAG_FVM, 0);
}

fn assert_valid_fvm_minfs_superblock(path: &Path) {
    let sb: MinfsSuperblockPrefix = read_struct_at(path, 0);
    assert_eq!(sb.magic0, MINFS_MAGIC0);
    assert_eq!(sb.magic1, MINFS_MAGIC1);
    assert_ne!(sb.flags & MINFS_FLAG_FVM, 0);
}

/// Computes the expected `fvm_partition_size` and `pslice_count` matching
/// `fvm::Header::FromGrowableDiskSize` in `//src/storage/fvm/format.cc`.
fn expected_fvm_layout(initial_disk_size: u64, max_disk_size: u64, slice_size: u64) -> (u64, u64) {
    let vpartition_table_size = MAX_PARTITIONS * std::mem::size_of::<PartitionEntry>() as u64;
    let max_usable_slices = max_disk_size / slice_size;
    let alloc_table_size = ((max_usable_slices + 1) * std::mem::size_of::<SliceEntry>() as u64)
        .next_multiple_of(BLOCK_SIZE);
    let metadata_size = BLOCK_SIZE + vpartition_table_size + alloc_table_size;
    let data_start = metadata_size * 2;
    let initial_slices = initial_disk_size.saturating_sub(data_start) / slice_size;
    (data_start + initial_slices * slice_size, initial_slices)
}

fn load_fvm_metadata(path: &Path, offset: u64) -> Result<Metadata, String> {
    let mut file = File::open(path).map_err(|e| format!("open {path:?}: {e}"))?;
    let mut primary_hdr_block = vec![0u8; BLOCK_SIZE as usize];
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.read_exact(&mut primary_hdr_block))
        .map_err(|e| format!("read primary header at {offset}: {e}"))?;

    let (header, tables_len) = Metadata::validate_header(&primary_hdr_block)
        .map_err(|e| format!("validate primary header: {e:#}"))?;
    let mut primary_tables = vec![0u8; tables_len];
    file.read_exact(&mut primary_tables).map_err(|e| format!("read primary tables: {e}"))?;
    let meta_a = Metadata::from_bytes(&primary_hdr_block, &primary_tables);

    let secondary_offset = offset
        + header.offset_for_slot(1).map_err(|e| format!("compute secondary slot offset: {e:#}"))?;
    let meta_b = (|| {
        let mut secondary_hdr_block = vec![0u8; BLOCK_SIZE as usize];
        file.seek(SeekFrom::Start(secondary_offset))?;
        file.read_exact(&mut secondary_hdr_block)?;
        let (_, sec_tables_len) = Metadata::validate_header(&secondary_hdr_block)?;
        let mut secondary_tables = vec![0u8; sec_tables_len];
        file.read_exact(&mut secondary_tables)?;
        Metadata::from_bytes(&secondary_hdr_block, &secondary_tables)
    })();

    Metadata::pick(meta_a, meta_b)
        .map(|(_, metadata)| metadata)
        .ok_or_else(|| format!("both FVM metadata copies failed validation in {path:?}"))
}

fn find_partition(metadata: &Metadata, name: &str) -> Option<PartitionEntry> {
    metadata.partitions.values().copied().find(|entry| entry.name() == name)
}

fn read_sparse_partitions(
    path: &Path,
) -> (SparseImageHeader, Vec<(SparsePartitionDescriptor, Vec<SparseExtentDescriptor>)>) {
    let header: SparseImageHeader = read_struct_at(path, 0);
    let header_len = header.header_length as usize;
    let raw = read_bytes_at(path, 0, header_len);
    let mut cursor = &raw[std::mem::size_of::<SparseImageHeader>()..];
    let mut partitions = Vec::with_capacity(header.partition_count as usize);

    for _ in 0..header.partition_count {
        let (part, rest) = SparsePartitionDescriptor::read_from_prefix(cursor)
            .expect("sparse partition descriptor should fit in header");
        assert_eq!({ part.magic }, PARTITION_DESCRIPTOR_MAGIC);
        assert_ne!(part.type_guid, [0u8; 16]);
        cursor = rest;

        let mut extents = Vec::with_capacity(part.extent_count as usize);
        for _ in 0..part.extent_count {
            let (extent, rest) = SparseExtentDescriptor::read_from_prefix(cursor)
                .expect("sparse extent descriptor should fit in header");
            assert_eq!({ extent.magic }, EXTENT_DESCRIPTOR_MAGIC);
            assert!({ extent.extent_length } <= { extent.slice_count } * { header.slice_size });
            cursor = rest;
            extents.push(extent);
        }
        partitions.push((part, extents));
    }

    (header, partitions)
}

#[test]
fn usage_and_global_flag_errors() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let out = dir.path().join("out.blk");

    let no_args = run_fvm(&[]);
    assert!(!no_args.success);
    assert!(no_args.stderr.contains("usage: fvm"), "{}", no_args.diagnostics());

    let one_arg = run_fvm(&[path_str(&out)]);
    assert!(!one_arg.success);
    assert!(one_arg.stderr.contains("usage: fvm"), "{}", one_arg.diagnostics());

    let bad_cmd = run_fvm(&[path_str(&out), "not-a-command"]);
    assert!(!bad_cmd.success);
    assert!(bad_cmd.stderr.contains("Unrecognized command"), "{}", bad_cmd.diagnostics());

    let bad_compress =
        run_fvm(&[path_str(&out), "sparse", "--compress", "zstd", "--blob", path_str(&blobfs)]);
    assert!(!bad_compress.success);
    assert!(
        bad_compress.stderr.contains("Invalid compression type"),
        "{}",
        bad_compress.diagnostics()
    );

    let bad_disk_type = run_fvm(&[path_str(&out), "pave", "--disk-type", "tape"]);
    assert!(!bad_disk_type.success);
    assert!(bad_disk_type.stderr.contains("Unknown disk type"), "{}", bad_disk_type.diagnostics());

    let block_device_non_pave = run_fvm(&[
        path_str(&out),
        "create",
        "--disk-type",
        "block_device",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
    ]);
    assert!(!block_device_non_pave.success);
    assert!(
        block_device_non_pave.stderr.contains("Only the pave command is supported"),
        "{}",
        block_device_non_pave.diagnostics()
    );

    let zero_size = run_fvm(&[path_str(&out), "extend", "--length", "0"]);
    assert!(!zero_size.success);
    assert!(zero_size.stderr.contains("Bad size"), "{}", zero_size.diagnostics());

    let bad_unit = run_fvm(&[path_str(&out), "extend", "--length", "64T"]);
    assert!(!bad_unit.success);
    assert!(bad_unit.stderr.contains("Bad size"), "{}", bad_unit.diagnostics());
}

#[test]
fn create_basic_partitions() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let out = dir.path().join("basic.fvm.blk");

    let res = run_fvm(&[
        path_str(&out),
        "create",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
        "--data",
        path_str(&minfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let metadata = load_fvm_metadata(&out, 0).expect("valid FVM metadata");
    assert_eq!(metadata.header.slice_size, SLICE_SIZE);
    assert!(metadata.header.pslice_count > 0);

    let blobfs_part = find_partition(&metadata, "blobfs").expect("blobfs partition");
    assert!(blobfs_part.slices > 0);

    let data_part = find_partition(&metadata, "data").expect("data partition");
    assert!(data_part.slices > 0);
}

#[test]
fn create_with_placeholders_and_resize_to_fit() {
    const TARGET_LENGTH: u64 = 32 * 1024 * 1024;
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let out = dir.path().join("trimmed.fvm.blk");

    let res = run_fvm(&[
        path_str(&out),
        "create",
        "--slice",
        "32k",
        "--length",
        "32M",
        "--resize-image-file-to-fit",
        "--blob",
        path_str(&blobfs),
        "--with-empty-data",
        "--with-empty-account-partition",
        "--reserve-slices",
        "3",
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let actual_file_size = fs::metadata(&out).unwrap().len();
    assert!(actual_file_size < TARGET_LENGTH);

    let metadata = load_fvm_metadata(&out, 0).expect("valid FVM metadata");
    let (expected_part_size, _) = expected_fvm_layout(TARGET_LENGTH, TARGET_LENGTH, SLICE_SIZE);
    assert_eq!(metadata.header.fvm_partition_size, expected_part_size);

    assert!(find_partition(&metadata, "blobfs").is_some());
    assert!(find_partition(&metadata, "data").is_some());
    assert!(find_partition(&metadata, "account").is_some());
    let reserved = find_partition(&metadata, "internal").expect("internal reserved partition");
    assert_eq!(reserved.slices, 3);
}

#[test]
fn create_embedded_at_offset() {
    const OFFSET: u64 = 64 * 1024;
    const LENGTH: u64 = 12 * 1024 * 1024;
    const SENTINEL: u8 = 0xA5;

    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let out = dir.path().join("embedded.img");

    create_filled_file(&out, OFFSET as usize, SENTINEL);
    File::options().write(true).open(&out).unwrap().set_len(OFFSET + LENGTH).unwrap();

    let res = run_fvm(&[
        path_str(&out),
        "create",
        "--offset",
        "64k",
        "--length",
        "12M",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    // Prefix before --offset must remain untouched.
    let prefix = read_bytes_at(&out, 0, OFFSET as usize);
    assert!(prefix.iter().all(|&b| b == SENTINEL));

    let metadata = load_fvm_metadata(&out, OFFSET).expect("valid embedded FVM metadata");
    let (expected_part_size, _) = expected_fvm_layout(LENGTH, LENGTH, SLICE_SIZE);
    assert_eq!(metadata.header.fvm_partition_size, expected_part_size);
    assert!(find_partition(&metadata, "blobfs").is_some());
}

#[test]
fn create_partition_variants_and_reserve_options() {
    const MIN_DATA_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_BYTES: u64 = 16 * 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let out = dir.path().join("variants.fvm.blk");

    let res = run_fvm(&[
        path_str(&out),
        "create",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
        "--minimum-inodes",
        "128",
        "--minimum-data-bytes",
        "4M",
        "--maximum-bytes",
        "16M",
        "--data-unsafe",
        path_str(&minfs),
        "--system",
        path_str(&minfs),
        "--default",
        path_str(&minfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let metadata = load_fvm_metadata(&out, 0).expect("valid FVM metadata");
    let blobfs_part = find_partition(&metadata, "blobfs").expect("blobfs partition");
    let blobfs_bytes = blobfs_part.slices as u64 * SLICE_SIZE;
    assert!(
        blobfs_bytes >= MIN_DATA_BYTES && blobfs_bytes <= MAX_BYTES,
        "expected blobfs partition size in [{MIN_DATA_BYTES}, {MAX_BYTES}], got {blobfs_bytes}"
    );
    assert!(find_partition(&metadata, "data-unsafe").is_some());
    assert!(find_partition(&metadata, "system").is_some());
    assert!(find_partition(&metadata, "default").is_some());

    // --maximum-bytes smaller than required partition size must fail.
    let too_small_max = dir.path().join("too_small_max.fvm.blk");
    let res = run_fvm(&[
        path_str(&too_small_max),
        "create",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
        "--maximum-bytes",
        "32k",
    ]);
    assert!(!res.success, "{}", res.diagnostics());
}

#[test]
fn create_error_cases() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let out = dir.path().join("bad_slice.fvm.blk");

    let bad_slice =
        run_fvm(&[path_str(&out), "create", "--slice", "1000", "--blob", path_str(&blobfs)]);
    assert!(!bad_slice.success, "{}", bad_slice.diagnostics());

    let missing = dir.path().join("missing.blk");
    let missing_input =
        run_fvm(&[path_str(&out), "create", "--slice", "32k", "--blob", path_str(&missing)]);
    assert!(!missing_input.success, "{}", missing_input.diagnostics());
}

#[test]
fn sparse_uncompressed_and_compressed() {
    const MAX_DISK_SIZE: u64 = 32 * 1024 * 1024;
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_uncompressed = create_sparse_uncompressed_fixture(dir.path(), &blobfs, &minfs);
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    // Verify uncompressed sparse image header and partitions.
    let (header, partitions) = read_sparse_partitions(&sparse_uncompressed);
    assert_eq!({ header.magic }, SPARSE_FORMAT_MAGIC);
    assert_eq!({ header.version }, SPARSE_FORMAT_VERSION);
    assert_eq!({ header.slice_size }, SLICE_SIZE);
    assert_eq!({ header.maximum_disk_size }, MAX_DISK_SIZE);
    assert_eq!({ header.flags } & SPARSE_FLAG_LZ4, 0);
    assert_eq!({ header.partition_count }, 2);
    assert_eq!(partitions.len(), 2);
    assert_eq!(partitions[0].0.name_str(), "blobfs");
    assert_eq!({ partitions[0].0.flags } & SPARSE_FLAG_ZXCRYPT, 0);
    assert_eq!(partitions[1].0.name_str(), "data");
    assert_ne!({ partitions[1].0.flags } & SPARSE_FLAG_ZXCRYPT, 0);

    // Verify LZ4-compressed sparse image header, partitions, and size reduction.
    let (lz4_header, lz4_partitions) = read_sparse_partitions(&sparse_lz4);
    assert_eq!({ lz4_header.magic }, SPARSE_FORMAT_MAGIC);
    assert_eq!({ lz4_header.version }, SPARSE_FORMAT_VERSION);
    assert_eq!({ lz4_header.slice_size }, SLICE_SIZE);
    assert_eq!({ lz4_header.maximum_disk_size }, MAX_DISK_SIZE);
    assert_ne!({ lz4_header.flags } & SPARSE_FLAG_LZ4, 0);
    assert_eq!({ lz4_header.partition_count }, 3);
    assert_eq!(lz4_partitions.len(), 3);
    assert!(
        fs::metadata(&sparse_lz4).unwrap().len()
            < fs::metadata(&sparse_uncompressed).unwrap().len()
    );

    let missing_out = dir.path().join("bad.sparse.blk");
    let missing_in = dir.path().join("nonexistent.blk");
    let missing_res = run_fvm(&[
        path_str(&missing_out),
        "sparse",
        "--slice",
        "32k",
        "--blob",
        path_str(&missing_in),
    ]);
    assert!(!missing_res.success, "{}", missing_res.diagnostics());
}

#[test]
fn check_valid_sparse_images() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_uncompressed = create_sparse_uncompressed_fixture(dir.path(), &blobfs, &minfs);
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    // Positional syntax on uncompressed sparse image.
    let res = run_fvm(&[path_str(&sparse_uncompressed), "check"]);
    assert!(res.success, "{}", res.diagnostics());
    assert!(res.stderr.contains("valid FVM Sparse Image"), "{}", res.diagnostics());

    // Flag syntax on compressed sparse image.
    let res = run_fvm(&["check", "--sparse", path_str(&sparse_lz4)]);
    assert!(res.success, "{}", res.diagnostics());
    assert!(res.stderr.contains("valid FVM Sparse Image"), "{}", res.diagnostics());

    // Both syntaxes with matching --max-disk-size.
    let res = run_fvm(&["check", "--max-disk-size", "32M", "--sparse", path_str(&sparse_lz4)]);
    assert!(res.success, "{}", res.diagnostics());

    let res = run_fvm(&[path_str(&sparse_lz4), "check", "--max-disk-size", "32M"]);
    assert!(res.success, "{}", res.diagnostics());
}

#[test]
fn check_invalid_and_corrupted_sparse_images() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_uncompressed = create_sparse_uncompressed_fixture(dir.path(), &blobfs, &minfs);
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    // Mismatched --max-disk-size.
    let mismatch = run_fvm(&["check", "--max-disk-size", "64M", "--sparse", path_str(&sparse_lz4)]);
    assert!(!mismatch.success, "{}", mismatch.diagnostics());
    assert!(mismatch.stderr.contains("does not match max disk size"), "{}", mismatch.diagnostics());

    // Truncated uncompressed sparse image (header intact, extent data truncated).
    let truncated_uncompressed = dir.path().join("truncated_uncompressed.sparse.blk");
    fs::copy(&sparse_uncompressed, &truncated_uncompressed).unwrap();
    let header: SparseImageHeader = read_struct_at(&truncated_uncompressed, 0);
    File::options()
        .write(true)
        .open(&truncated_uncompressed)
        .unwrap()
        .set_len(header.header_length + 1)
        .unwrap();
    let trunc_uncomp = run_fvm(&[path_str(&truncated_uncompressed), "check"]);
    assert!(!trunc_uncomp.success, "{}", trunc_uncomp.diagnostics());
    assert!(
        trunc_uncomp.stderr.contains("Extent accumulated length"),
        "{}",
        trunc_uncomp.diagnostics()
    );

    // Truncated compressed sparse image (fails during LZ4 decompression).
    let truncated_lz4 = dir.path().join("truncated_lz4.sparse.blk");
    fs::copy(&sparse_lz4, &truncated_lz4).unwrap();
    let lz4_header: SparseImageHeader = read_struct_at(&truncated_lz4, 0);
    let lz4_size = fs::metadata(&truncated_lz4).unwrap().len();
    assert!(lz4_size / 2 > { lz4_header.header_length });
    File::options().write(true).open(&truncated_lz4).unwrap().set_len(lz4_size / 2).unwrap();
    let trunc_lz4 = run_fvm(&["check", "--sparse", path_str(&truncated_lz4)]);
    assert!(!trunc_lz4.success, "{}", trunc_lz4.diagnostics());

    // Non-sparse file (raw blobfs image).
    let non_sparse = run_fvm(&[path_str(&blobfs), "check"]);
    assert!(!non_sparse.success, "{}", non_sparse.diagnostics());

    // Nonexistent file.
    let missing_path = dir.path().join("does_not_exist.sparse.blk");
    let missing = run_fvm(&["check", "--sparse", path_str(&missing_path)]);
    assert!(!missing.success, "{}", missing.diagnostics());

    // Wrong flag instead of --sparse.
    let wrong_flag = run_fvm(&["check", "--raw", path_str(&sparse_lz4)]);
    assert!(!wrong_flag.success, "{}", wrong_flag.diagnostics());
}

#[test]
fn size_prints_minimum_and_validates_disk_fit() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_uncompressed = create_sparse_uncompressed_fixture(dir.path(), &blobfs, &minfs);
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    let size_res = run_fvm(&[path_str(&sparse_lz4), "size"]);
    assert!(size_res.success, "{}", size_res.diagnostics());
    let min_size: u64 = size_res
        .stdout
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unexpected size stdout {:?}: {e}", size_res.stdout));
    assert!(min_size > 0);

    // Uncompressed sparse image without reserved slices should report a smaller positive size.
    let uncomp_res = run_fvm(&[path_str(&sparse_uncompressed), "size"]);
    assert!(uncomp_res.success, "{}", uncomp_res.diagnostics());
    let uncomp_size: u64 = uncomp_res
        .stdout
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unexpected size stdout {:?}: {e}", uncomp_res.stdout));
    assert!(uncomp_size > 0 && uncomp_size < min_size);

    // Exact fit and larger disk succeed silently with empty stdout.
    let min_size_str = min_size.to_string();
    let fit_exact = run_fvm(&[path_str(&sparse_lz4), "size", "--disk", &min_size_str]);
    assert!(fit_exact.success, "{}", fit_exact.diagnostics());
    assert!(fit_exact.stdout.is_empty(), "{}", fit_exact.diagnostics());

    let larger_str = (min_size + 1024 * 1024).to_string();
    let fit_larger = run_fvm(&[path_str(&sparse_lz4), "size", "--disk", &larger_str]);
    assert!(fit_larger.success, "{}", fit_larger.diagnostics());
    assert!(fit_larger.stdout.is_empty(), "{}", fit_larger.diagnostics());

    // Exact boundary check: min_size - 1 must fail.
    let just_under_str = (min_size - 1).to_string();
    let just_under = run_fvm(&[path_str(&sparse_lz4), "size", "--disk", &just_under_str]);
    assert!(!just_under.success, "{}", just_under.diagnostics());

    // Significantly smaller disk with size suffix also fails.
    let too_small = run_fvm(&[path_str(&sparse_lz4), "size", "--disk", "64k"]);
    assert!(!too_small.success, "{}", too_small.diagnostics());

    // Missing input file fails.
    let missing_path = dir.path().join("missing.sparse.blk");
    let missing = run_fvm(&[path_str(&missing_path), "size"]);
    assert!(!missing.success, "{}", missing.diagnostics());
}

#[test]
fn pave_file_block_device_and_embedded() {
    const PAVE_SIZE: u64 = 24 * 1024 * 1024;
    const SPARSE_MAX_DISK_SIZE: u64 = 32 * 1024 * 1024;
    const OVERRIDE_MAX_DISK_SIZE: u64 = 64 * 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    // Pave with explicit --length and --max-disk-size override.
    let paved_file = dir.path().join("paved_file.blk");
    create_empty_file(&paved_file, 0);
    let res = run_fvm(&[
        path_str(&paved_file),
        "pave",
        "--length",
        "24M",
        "--max-disk-size",
        "64M",
        "--disk-type",
        "file",
        "--sparse",
        path_str(&sparse_lz4),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let metadata = load_fvm_metadata(&paved_file, 0).expect("valid paved FVM metadata");
    let (expected_override_size, _) =
        expected_fvm_layout(PAVE_SIZE, OVERRIDE_MAX_DISK_SIZE, SLICE_SIZE);
    let (_, expected_max_slices) =
        expected_fvm_layout(OVERRIDE_MAX_DISK_SIZE, OVERRIDE_MAX_DISK_SIZE, SLICE_SIZE);
    assert_eq!(metadata.header.fvm_partition_size, expected_override_size);
    assert!(metadata.max_allocation_table_entries() >= expected_max_slices);
    assert!(find_partition(&metadata, "blobfs").is_some());
    assert!(find_partition(&metadata, "data").is_some());

    // Verify partition payload data survived the LZ4 sparse -> pave round-trip by unpacking and
    // checking both superblocks.
    let paved_unpack_prefix = format!("{}/paved_", path_str(dir.path()));
    let unpack_res = run_fvm(&[&paved_unpack_prefix, "unpack", path_str(&paved_file)]);
    assert!(unpack_res.success, "{}", unpack_res.diagnostics());
    assert_valid_fvm_blobfs_superblock(&PathBuf::from(format!("{paved_unpack_prefix}blobfs")));
    assert_valid_fvm_minfs_superblock(&PathBuf::from(format!("{paved_unpack_prefix}data")));

    let (expected_paved_size, _) = expected_fvm_layout(PAVE_SIZE, SPARSE_MAX_DISK_SIZE, SLICE_SIZE);

    // Pave with --disk-type block_device using the target file's existing size (no --length).
    let paved_block = dir.path().join("paved_block.blk");
    create_empty_file(&paved_block, PAVE_SIZE);
    let res = run_fvm(&[
        path_str(&paved_block),
        "pave",
        "--disk-type",
        "block_device",
        "--sparse",
        path_str(&sparse_lz4),
    ]);
    assert!(res.success, "{}", res.diagnostics());
    let block_meta = load_fvm_metadata(&paved_block, 0).expect("valid block_device FVM metadata");
    assert_eq!(block_meta.header.fvm_partition_size, expected_paved_size);

    // Pave embedded at --offset with sentinel bytes preserved before offset.
    const OFFSET: u64 = 64 * 1024;
    const SENTINEL: u8 = 0x5A;
    let embedded = dir.path().join("paved_embedded.blk");
    create_filled_file(&embedded, OFFSET as usize, SENTINEL);
    File::options().write(true).open(&embedded).unwrap().set_len(OFFSET + PAVE_SIZE).unwrap();
    let res = run_fvm(&[
        path_str(&embedded),
        "pave",
        "--offset",
        "64k",
        "--length",
        "24M",
        "--sparse",
        path_str(&sparse_lz4),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let prefix = read_bytes_at(&embedded, 0, OFFSET as usize);
    assert!(prefix.iter().all(|&b| b == SENTINEL));

    let embedded_meta = load_fvm_metadata(&embedded, OFFSET).expect("valid embedded FVM metadata");
    assert_eq!(embedded_meta.header.fvm_partition_size, expected_paved_size);

    // Error cases: missing --sparse, nonexistent target file, and target length too small.
    let missing_sparse = run_fvm(&[path_str(&paved_file), "pave", "--length", "24M"]);
    assert!(!missing_sparse.success, "{}", missing_sparse.diagnostics());

    let no_such_target = dir.path().join("no_such_target.blk");
    let missing_target = run_fvm(&[
        path_str(&no_such_target),
        "pave",
        "--length",
        "24M",
        "--sparse",
        path_str(&sparse_lz4),
    ]);
    assert!(!missing_target.success, "{}", missing_target.diagnostics());

    let too_small = dir.path().join("too_small.blk");
    create_empty_file(&too_small, 0);
    let small_res = run_fvm(&[
        path_str(&too_small),
        "pave",
        "--length",
        "128k",
        "--sparse",
        path_str(&sparse_lz4),
    ]);
    assert!(!small_res.success, "{}", small_res.diagnostics());
}

#[test]
fn extend_grows_and_respects_flags() {
    const INITIAL_SIZE: u64 = 16 * 1024 * 1024;
    const GROWN_SIZE: u64 = 24 * 1024 * 1024;
    const TRIMMED_TARGET_SIZE: u64 = 32 * 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let img = dir.path().join("extend.fvm.blk");

    let res = run_fvm(&[
        path_str(&img),
        "create",
        "--slice",
        "32k",
        "--length",
        "16M",
        "--blob",
        path_str(&blobfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let initial_meta = load_fvm_metadata(&img, 0).expect("valid initial FVM metadata");
    let (expected_initial_size, _) = expected_fvm_layout(INITIAL_SIZE, INITIAL_SIZE, SLICE_SIZE);
    assert_eq!(initial_meta.header.fvm_partition_size, expected_initial_size);
    let initial_pslices = initial_meta.header.pslice_count;

    // Extend from 16M to 24M.
    let res = run_fvm(&[path_str(&img), "extend", "--length", "24M"]);
    assert!(res.success, "{}", res.diagnostics());
    assert_eq!(fs::metadata(&img).unwrap().len(), GROWN_SIZE);

    let grown_meta = load_fvm_metadata(&img, 0).expect("valid grown FVM metadata");
    let (expected_grown_size, _) = expected_fvm_layout(GROWN_SIZE, GROWN_SIZE, SLICE_SIZE);
    assert_eq!(grown_meta.header.fvm_partition_size, expected_grown_size);
    assert!(grown_meta.header.pslice_count > initial_pslices);
    assert!(find_partition(&grown_meta, "blobfs").is_some());

    // Attempting to shrink without --length-is-lowerbound fails.
    let shrink_fail = run_fvm(&[path_str(&img), "extend", "--length", "16M"]);
    assert!(!shrink_fail.success, "{}", shrink_fail.diagnostics());

    // Attempting to shrink WITH --length-is-lowerbound is a no-op.
    let shrink_noop =
        run_fvm(&[path_str(&img), "extend", "--length", "16M", "--length-is-lowerbound"]);
    assert!(shrink_noop.success, "{}", shrink_noop.diagnostics());
    assert_eq!(fs::metadata(&img).unwrap().len(), GROWN_SIZE);

    // Extending with --resize-image-file-to-fit grows metadata size while trimming trailing space.
    let trim_res =
        run_fvm(&[path_str(&img), "extend", "--length", "32M", "--resize-image-file-to-fit"]);
    assert!(trim_res.success, "{}", trim_res.diagnostics());
    assert!(fs::metadata(&img).unwrap().len() < TRIMMED_TARGET_SIZE);

    let trimmed_meta = load_fvm_metadata(&img, 0).expect("valid trimmed FVM metadata");
    let (expected_trimmed_size, _) =
        expected_fvm_layout(TRIMMED_TARGET_SIZE, TRIMMED_TARGET_SIZE, SLICE_SIZE);
    assert_eq!(trimmed_meta.header.fvm_partition_size, expected_trimmed_size);

    // Nonexistent image fails.
    let missing_path = dir.path().join("missing.fvm.blk");
    let missing_res = run_fvm(&[path_str(&missing_path), "extend", "--length", "16M"]);
    assert!(!missing_res.success, "{}", missing_res.diagnostics());
}

#[test]
fn decompress_sparse_lz4_raw_and_auto_detect() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let sparse_lz4 = create_sparse_lz4_fixture(dir.path(), &blobfs, &minfs);

    // 1. Decompress an LZ4-compressed sparse image via --sparse.
    let decomp_sparse = dir.path().join("decompressed.sparse.blk");
    create_empty_file(&decomp_sparse, 0);
    let res = run_fvm(&[path_str(&decomp_sparse), "decompress", "--sparse", path_str(&sparse_lz4)]);
    assert!(res.success, "{}", res.diagnostics());

    let decomp_header: SparseImageHeader = read_struct_at(&decomp_sparse, 0);
    assert_eq!({ decomp_header.magic }, SPARSE_FORMAT_MAGIC);
    assert_eq!({ decomp_header.flags } & SPARSE_FLAG_LZ4, 0);

    let check_res = run_fvm(&[path_str(&decomp_sparse), "check"]);
    assert!(check_res.success, "{}", check_res.diagnostics());

    // 2. Create a raw FVM image and an LZ4-compressed raw FVM image.
    let raw_fvm = dir.path().join("raw.fvm.blk");
    let res =
        run_fvm(&[path_str(&raw_fvm), "create", "--slice", "32k", "--blob", path_str(&blobfs)]);
    assert!(res.success, "{}", res.diagnostics());

    let raw_lz4 = dir.path().join("raw.fvm.blk.lz4");
    let res = run_fvm(&[
        path_str(&raw_lz4),
        "create",
        "--compress",
        "lz4",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());
    let lz4_magic: u32 = read_struct_at(&raw_lz4, 0);
    assert_eq!(lz4_magic, LZ4_MAGIC);

    // Decompress LZ4 raw image via --lz4.
    let decomp_lz4 = dir.path().join("decompressed_lz4.fvm.blk");
    let res = run_fvm(&[path_str(&decomp_lz4), "decompress", "--lz4", path_str(&raw_lz4)]);
    assert!(res.success, "{}", res.diagnostics());
    let lz4_meta = load_fvm_metadata(&decomp_lz4, 0).expect("valid decompressed raw FVM");
    assert!(find_partition(&lz4_meta, "blobfs").is_some());

    // Copy raw FVM image via --raw.
    let decomp_raw = dir.path().join("decompressed_raw.fvm.blk");
    let res = run_fvm(&[path_str(&decomp_raw), "decompress", "--raw", path_str(&raw_fvm)]);
    assert!(res.success, "{}", res.diagnostics());
    assert_eq!(fs::read(&decomp_raw).unwrap(), fs::read(&raw_fvm).unwrap());

    // 3. Verify --default auto-detection for all three formats.
    let auto_sparse = dir.path().join("auto_sparse.blk");
    create_empty_file(&auto_sparse, 0);
    let res = run_fvm(&[path_str(&auto_sparse), "decompress", "--default", path_str(&sparse_lz4)]);
    assert!(res.success, "{}", res.diagnostics());
    let auto_sparse_header: SparseImageHeader = read_struct_at(&auto_sparse, 0);
    assert_eq!({ auto_sparse_header.flags } & SPARSE_FLAG_LZ4, 0);
    assert_eq!(fs::read(&auto_sparse).unwrap(), fs::read(&decomp_sparse).unwrap());
    let check_auto = run_fvm(&[path_str(&auto_sparse), "check"]);
    assert!(check_auto.success, "{}", check_auto.diagnostics());

    let auto_lz4 = dir.path().join("auto_lz4.blk");
    let res = run_fvm(&[path_str(&auto_lz4), "decompress", "--default", path_str(&raw_lz4)]);
    assert!(res.success, "{}", res.diagnostics());
    assert!(load_fvm_metadata(&auto_lz4, 0).is_ok());

    let auto_raw = dir.path().join("auto_raw.blk");
    let res = run_fvm(&[path_str(&auto_raw), "decompress", "--default", path_str(&raw_fvm)]);
    assert!(res.success, "{}", res.diagnostics());
    assert_eq!(fs::read(&auto_raw).unwrap(), fs::read(&raw_fvm).unwrap());

    // 4. Error cases: unknown magic with --default, wrong arg count, invalid flag, missing file.
    let garbage = dir.path().join("garbage.bin");
    create_filled_file(&garbage, 64, 0xCC);
    let out_err = dir.path().join("out.bin");
    assert!(!run_fvm(&[path_str(&out_err), "decompress", "--default", path_str(&garbage)]).success);
    assert!(!run_fvm(&[path_str(&out_err), "decompress", "--raw"]).success);
    assert!(!run_fvm(&[path_str(&out_err), "decompress", "--bogus", path_str(&raw_fvm)]).success);
    let missing_in = dir.path().join("missing.blk");
    assert!(
        !run_fvm(&[path_str(&out_err), "decompress", "--default", path_str(&missing_in)]).success
    );
}

#[test]
fn unpack_raw_fvm_partitions() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let minfs = create_minfs_fixture(dir.path());
    let raw_fvm = dir.path().join("unpack_src.fvm.blk");

    let res = run_fvm(&[
        path_str(&raw_fvm),
        "create",
        "--slice",
        "32k",
        "--blob",
        path_str(&blobfs),
        "--data",
        path_str(&minfs),
        "--data-unsafe",
        path_str(&minfs),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let prefix = format!("{}/part_", path_str(dir.path()));
    let res = run_fvm(&[&prefix, "unpack", path_str(&raw_fvm)]);
    assert!(res.success, "{}", res.diagnostics());

    let unpacked_blobfs = PathBuf::from(format!("{prefix}blobfs"));
    let unpacked_data = PathBuf::from(format!("{prefix}data"));
    // Dashes in partition names ("data-unsafe") are replaced with underscores ("data_unsafe").
    let unpacked_data_unsafe = PathBuf::from(format!("{prefix}data_unsafe"));

    assert!(unpacked_blobfs.exists());
    assert!(unpacked_data.exists());
    assert!(unpacked_data_unsafe.exists());

    assert_valid_fvm_blobfs_superblock(&unpacked_blobfs);
    assert_valid_fvm_minfs_superblock(&unpacked_data);

    let unsafe_sb: MinfsSuperblockPrefix = read_struct_at(&unpacked_data_unsafe, 0);
    assert_eq!(unsafe_sb.magic0, MINFS_MAGIC0);
    assert_eq!(unsafe_sb.magic1, MINFS_MAGIC1);

    // Error cases: wrong arg count, nonexistent input, non-FVM input.
    assert!(!run_fvm(&[&prefix, "unpack"]).success);
    let missing = dir.path().join("missing.fvm.blk");
    assert!(!run_fvm(&[&prefix, "unpack", path_str(&missing)]).success);
    assert!(!run_fvm(&[&prefix, "unpack", path_str(&blobfs)]).success);
}

#[test]
fn ftl_raw_nand_creates_valid_image_and_truncates_existing() {
    const PAGE_SIZE: u32 = 4096;
    const OOB_SIZE: u8 = 16;
    const OVERSIZED_EXISTING_FILE: u64 = 20 * 1024 * 1024;

    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let small_sparse_lz4 = create_small_sparse_lz4_fixture(dir.path(), &blobfs);
    let nand_out = dir.path().join("fvm.ftl.nand.blk");

    // Pre-populate a larger file to verify ftl-raw-nand truncates pre-existing content.
    create_empty_file(&nand_out, OVERSIZED_EXISTING_FILE);

    let res = run_fvm(&[
        path_str(&nand_out),
        "ftl-raw-nand",
        "--nand-page-size",
        "4096",
        "--nand-oob-size",
        "16",
        "--nand-pages-per-block",
        "64",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(res.success, "{}", res.diagnostics());

    let header_size = std::mem::size_of::<RawNandImageHeader>() as u64;
    let output_size = fs::metadata(&nand_out).unwrap().len();
    assert!(output_size > header_size);
    assert!(output_size < OVERSIZED_EXISTING_FILE);
    assert_eq!((output_size - header_size) % (PAGE_SIZE as u64 + OOB_SIZE as u64), 0);

    let header: RawNandImageHeader = read_struct_at(&nand_out, 0);
    assert_eq!({ header.magic }, RAW_NAND_MAGIC);
    assert_eq!({ header.version_major }, RAW_NAND_MAJOR_VERSION);
    assert_eq!({ header.version_minor }, RAW_NAND_MINOR_VERSION);
    assert_eq!({ header.flags }, RAW_NAND_FLAG_REQUIRE_WIPE_BEFORE_FLASH);
    assert_eq!({ header.format }, RAW_NAND_IMAGE_FORMAT_RAW);
    assert_eq!({ header.page_size }, PAGE_SIZE);
    assert_eq!({ header.oob_size }, OOB_SIZE);
    assert_eq!(header.reserved, [0xFF, 0xFF, 0xFF]);

    // Also verify --max-disk-size override succeeds.
    let nand_max_disk = dir.path().join("fvm_max_disk.ftl.nand.blk");
    let res = run_fvm(&[
        path_str(&nand_max_disk),
        "ftl-raw-nand",
        "--max-disk-size",
        "8M",
        "--nand-page-size",
        "4096",
        "--nand-oob-size",
        "16",
        "--nand-pages-per-block",
        "64",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(res.success, "{}", res.diagnostics());
}

#[test]
fn ftl_raw_nand_error_cases() {
    let dir = TempDir::new().unwrap();
    let blobfs = create_blobfs_fixture(dir.path());
    let small_sparse_lz4 = create_small_sparse_lz4_fixture(dir.path(), &blobfs);
    let small_sparse_uncompressed = create_small_sparse_uncompressed_fixture(dir.path(), &blobfs);
    let nand_out = dir.path().join("err.ftl.nand.blk");

    let run_ftl = |extra_args: &[&str]| {
        let mut args = vec![path_str(&nand_out), "ftl-raw-nand"];
        args.extend_from_slice(extra_args);
        run_fvm(&args)
    };
    let run_ftl_with_default_geom = |tail_args: &[&str]| {
        let mut args = vec![
            "--nand-page-size",
            "4096",
            "--nand-oob-size",
            "16",
            "--nand-pages-per-block",
            "64",
            "--nand-block-count",
            "64",
        ];
        args.extend_from_slice(tail_args);
        run_ftl(&args)
    };

    // Missing required NAND geometry flags.
    let no_page = run_ftl(&[
        "--nand-oob-size",
        "16",
        "--nand-pages-per-block",
        "64",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(!no_page.success);
    assert!(
        no_page.stderr.contains("page size must be greater than zero"),
        "{}",
        no_page.diagnostics()
    );

    let no_oob = run_ftl(&[
        "--nand-page-size",
        "4096",
        "--nand-pages-per-block",
        "64",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(!no_oob.success);
    assert!(
        no_oob.stderr.contains("oob size must be greater than zero"),
        "{}",
        no_oob.diagnostics()
    );

    let no_ppb = run_ftl(&[
        "--nand-page-size",
        "4096",
        "--nand-oob-size",
        "16",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(!no_ppb.success);
    assert!(
        no_ppb.stderr.contains("pages per block must be greater than zero"),
        "{}",
        no_ppb.diagnostics()
    );

    let no_blocks = run_ftl(&[
        "--nand-page-size",
        "4096",
        "--nand-oob-size",
        "16",
        "--nand-pages-per-block",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(!no_blocks.success);
    assert!(
        no_blocks.stderr.contains("block count must be greater than zero"),
        "{}",
        no_blocks.diagnostics()
    );

    // OOB size >= 256 bytes rejected.
    let oob_overflow = run_ftl(&[
        "--nand-page-size",
        "4096",
        "--nand-oob-size",
        "256",
        "--nand-pages-per-block",
        "64",
        "--nand-block-count",
        "64",
        "--sparse",
        path_str(&small_sparse_lz4),
    ]);
    assert!(!oob_overflow.success);
    assert!(
        oob_overflow.stderr.contains("OOB Byte size must lower than 256 bytes"),
        "{}",
        oob_overflow.diagnostics()
    );

    // Uncompressed sparse image that fits within the 16 MiB NAND geometry must be rejected
    // specifically because FTL raw NAND generation requires LZ4-compressed sparse input.
    let uncompressed =
        run_ftl_with_default_geom(&["--sparse", path_str(&small_sparse_uncompressed)]);
    assert!(!uncompressed.success, "{}", uncompressed.diagnostics());
    assert!(uncompressed.stderr.contains("Only Lz4 supported"), "{}", uncompressed.diagnostics());

    // Non---sparse input flag, missing file, and wrong arg count.
    assert!(!run_ftl_with_default_geom(&["--raw", path_str(&small_sparse_lz4)]).success);
    let missing = dir.path().join("missing.sparse.blk");
    assert!(!run_ftl_with_default_geom(&["--sparse", path_str(&missing)]).success);
    assert!(!run_ftl_with_default_geom(&[]).success);
}
