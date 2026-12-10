// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helper binary for the in-process remotevol integration test.
//!
//! - `--seed`: Populates `/data` with a deterministic fixture tree (under a normal read-write
//!   fuchsia.io remotevol mount) and calls `sync()`.
//! - `--check`: Verifies the fixture tree reads back across all supported read-only syscalls and
//!   that every mutating syscall fails with `EROFS` (under `remotevol_in_process`).
//!
//! Panics on the first failure.

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fmt::Debug;
use std::fs::{self, File};
use std::io::{Error, ErrorKind, IoSliceMut, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::ptr;

const MOUNT_POINT: &str = "/data";
const FXFS_MAGIC: u64 = 0x73667866;

const FILE: &str = "hello.txt";
const FILE_CONTENTS: &[u8] = b"in-process remotevol fixture\n";
const XATTR_NAME: &str = "user.test_attr";
const XATTR_VALUE: &[u8] = b"test_attr_value";
const LARGE_FILE: &str = "large.bin";
const LARGE_FILE_LEN: usize = 20_000;
const FILE_PERMISSIONS: u32 = 0o644;
const DIR: &str = "subdir";
const DIR_PERMISSIONS: u32 = 0o755;
const NESTED_FILE: &str = "nested.txt";
const NESTED_FILE_CONTENTS: &[u8] = b"nested fixture\n";
const SYMLINK: &str = "link";

fn main() {
    let root = Path::new(MOUNT_POINT);
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("expected --seed or --check");
    assert!(args.next().is_none(), "unexpected extra arguments");
    match mode.as_str() {
        "--seed" => seed_volume(root),
        "--check" => check_volume(root),
        other => panic!("unexpected mode {other:?}; expected --seed or --check"),
    }
}

fn c_path(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).expect("path contains NUL byte")
}

fn permissions(metadata: &fs::Metadata) -> u32 {
    metadata.permissions().mode() & 0o7777
}

fn expected_large_contents() -> Vec<u8> {
    (0..LARGE_FILE_LEN).map(|i| ((i * 31 + 7) & 0xff) as u8).collect()
}

fn seed_volume(root: &Path) {
    let file_path = root.join(FILE);
    fs::write(&file_path, FILE_CONTENTS).expect("write hello.txt failed");
    fs::set_permissions(&file_path, fs::Permissions::from_mode(FILE_PERMISSIONS))
        .expect("chmod hello.txt failed");

    let file_c = c_path(&file_path);
    let attr_name = CString::new(XATTR_NAME).unwrap();
    // SAFETY: `file_c` and `attr_name` are NUL-terminated and `XATTR_VALUE` is readable.
    let rc = unsafe {
        libc::setxattr(
            file_c.as_ptr(),
            attr_name.as_ptr(),
            XATTR_VALUE.as_ptr().cast(),
            XATTR_VALUE.len(),
            0,
        )
    };
    assert_eq!(rc, 0, "setxattr({XATTR_NAME}) failed: {}", Error::last_os_error());

    let large_path = root.join(LARGE_FILE);
    fs::write(&large_path, expected_large_contents()).expect("write large.bin failed");
    fs::set_permissions(&large_path, fs::Permissions::from_mode(FILE_PERMISSIONS))
        .expect("chmod large.bin failed");

    let subdir = root.join(DIR);
    fs::create_dir(&subdir).expect("mkdir subdir failed");
    fs::set_permissions(&subdir, fs::Permissions::from_mode(DIR_PERMISSIONS))
        .expect("chmod subdir failed");

    let nested_path = subdir.join(NESTED_FILE);
    fs::write(&nested_path, NESTED_FILE_CONTENTS).expect("write nested.txt failed");
    fs::set_permissions(&nested_path, fs::Permissions::from_mode(FILE_PERMISSIONS))
        .expect("chmod nested.txt failed");

    symlink(FILE, root.join(SYMLINK)).expect("symlink failed");

    // SAFETY: `libc::sync` takes no arguments and has no safety preconditions.
    unsafe { libc::sync() };
}

fn check_volume(root: &Path) {
    check_statfs(root);
    check_directories(root);
    check_files(root);
    check_symlink(root);
    check_xattrs(root);
    check_fsync(root);
    check_writes_fail(root);
}

fn check_statfs(root: &Path) {
    let path = c_path(root);
    let mut statfs_buf = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is NUL-terminated and `statfs_buf` is a valid out-pointer.
    let rc = unsafe { libc::statfs(path.as_ptr(), statfs_buf.as_mut_ptr()) };
    assert_eq!(rc, 0, "statfs({root:?}) failed: {}", Error::last_os_error());
    // SAFETY: `statfs` succeeded and initialized `statfs_buf`.
    let statfs_buf = unsafe { statfs_buf.assume_init() };
    assert_eq!(statfs_buf.f_type as u64, FXFS_MAGIC, "unexpected statfs f_type");
    assert!(statfs_buf.f_bsize > 0, "statfs f_bsize must be non-zero");
    assert!(statfs_buf.f_frsize > 0, "statfs f_frsize must be non-zero");
    assert!(statfs_buf.f_namelen > 0, "statfs f_namelen must be non-zero");
}

fn check_dir_entries_and_seek(dir_path: &Path, expected_names: BTreeSet<String>) {
    let path = c_path(dir_path);
    // SAFETY: `path` is a valid, NUL-terminated C string.
    let dir = unsafe { libc::opendir(path.as_ptr()) };
    assert!(!dir.is_null(), "opendir({dir_path:?}) failed: {}", Error::last_os_error());

    let next_dirent = |context: &str| -> Option<(String, u64)> {
        // SAFETY: `__errno_location()` returns a valid, aligned, non-null pointer to the calling
        // thread's `errno` slot. Clearing it before `readdir` distinguishes EOF from error.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `dir` is a valid, open `DIR*` owned exclusively by this function.
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            // SAFETY: `__errno_location()` returns a valid, aligned, non-null pointer to the
            // calling thread's `errno` slot.
            let errno = unsafe { *libc::__errno_location() };
            assert_eq!(errno, 0, "{context} failed with errno {errno}");
            return None;
        }
        // SAFETY: `readdir` returned a non-null, properly aligned `dirent*` that remains valid
        // until the next `readdir`/`closedir` on `dir`. `d_ino` is initialized, and `d_name` is a
        // NUL-terminated C string; taking its address with `&raw const` avoids forming a reference
        // to the full fixed-size `[c_char; 256]` array past the NUL terminator.
        let (name, d_ino) = unsafe {
            let name = CStr::from_ptr((&raw const (*entry).d_name).cast())
                .to_str()
                .expect("dirent name is not UTF-8")
                .to_owned();
            (name, (*entry).d_ino as u64)
        };
        Some((name, d_ino))
    };

    // Record every entry in order along with the `telldir` cookie right before reading it.
    let mut entries: Vec<(libc::c_long, String, u64)> = Vec::new();
    loop {
        // SAFETY: `dir` is a valid, open `DIR*` owned exclusively by this function.
        let pos = unsafe { libc::telldir(dir) };
        assert_ne!(pos, -1, "telldir({dir_path:?}) failed: {}", Error::last_os_error());

        let Some((name, d_ino)) = next_dirent(&format!("readdir({dir_path:?})")) else {
            break;
        };
        entries.push((pos, name, d_ino));
    }

    // Verify `d_ino == st_ino` parity with `lstat` and check the non-dot entry names.
    // Skip `..` at the mount point root because `lstat("/data/..")` crosses into the parent mount.
    let mut non_dot_names = BTreeSet::new();
    for (_, name, d_ino) in &entries {
        if name != ".." || dir_path != Path::new(MOUNT_POINT) {
            let entry_path = dir_path.join(name);
            let st = fs::symlink_metadata(&entry_path)
                .unwrap_or_else(|e| panic!("lstat({entry_path:?}) failed: {e}"));
            assert_eq!(
                *d_ino,
                st.ino(),
                "d_ino != st_ino for {entry_path:?}: dirent={d_ino}, lstat={}",
                st.ino()
            );
        }
        if name != "." && name != ".." {
            assert!(non_dot_names.insert(name.clone()), "duplicate dirent {name:?}");
        }
    }
    assert_eq!(non_dot_names, expected_names, "unexpected entries in {dir_path:?}");

    // Verify `seekdir` replays the exact suffix from a midpoint cookie and from the start.
    for seek_index in [0, entries.len() / 2] {
        let (target_pos, _, _) = &entries[seek_index];
        // SAFETY: `dir` is a valid, open `DIR*` and `*target_pos` came from `telldir(dir)`.
        unsafe { libc::seekdir(dir, *target_pos) };

        let mut replayed = Vec::new();
        while let Some(item) = next_dirent("readdir after seekdir") {
            replayed.push(item);
        }

        let expected_suffix: Vec<(String, u64)> =
            entries[seek_index..].iter().map(|(_, n, ino)| (n.clone(), *ino)).collect();
        assert_eq!(
            replayed, expected_suffix,
            "seekdir({dir_path:?}, index={seek_index}) did not replay expected entries"
        );
    }

    // SAFETY: `dir` is a valid `DIR*` opened by `opendir`.
    assert_eq!(unsafe { libc::closedir(dir) }, 0, "closedir({dir_path:?}) failed");
}

fn check_directories(root: &Path) {
    assert!(fs::metadata(root).expect("stat of mount root failed").is_dir());
    check_dir_entries_and_seek(
        root,
        BTreeSet::from([DIR.into(), FILE.into(), LARGE_FILE.into(), SYMLINK.into()]),
    );

    let subdir = root.join(DIR);
    let metadata = fs::metadata(&subdir).expect("stat of subdir failed");
    assert!(metadata.is_dir());
    assert_eq!(permissions(&metadata), DIR_PERMISSIONS);
    check_dir_entries_and_seek(&subdir, BTreeSet::from([NESTED_FILE.into()]));
}

fn check_readv(file_path: &Path, expected: &[u8], chunk_sizes: &[usize]) {
    let mut file =
        File::open(file_path).unwrap_or_else(|e| panic!("open({file_path:?}) failed: {e}"));
    let mut bufs: Vec<Vec<u8>> = chunk_sizes.iter().map(|&n| vec![0u8; n]).collect();
    let mut slices: Vec<IoSliceMut<'_>> =
        bufs.iter_mut().map(|b| IoSliceMut::new(b.as_mut_slice())).collect();
    let n = file
        .read_vectored(&mut slices)
        .unwrap_or_else(|e| panic!("read_vectored({file_path:?}) failed: {e}"));
    let total_requested: usize = chunk_sizes.iter().sum();
    let expected_len = total_requested.min(expected.len());
    assert_eq!(n, expected_len, "unexpected readv byte count on {file_path:?}");

    let mut combined = Vec::with_capacity(n);
    let mut remaining = n;
    for buf in &bufs {
        let take = remaining.min(buf.len());
        combined.extend_from_slice(&buf[..take]);
        remaining -= take;
    }
    assert_eq!(combined.as_slice(), &expected[..expected_len], "readv data mismatch");
}

fn check_mmap_read(file_path: &Path, expected: &[u8]) {
    let file = File::open(file_path).unwrap_or_else(|e| panic!("open({file_path:?}) failed: {e}"));
    // SAFETY: `file` is open for reading and `expected.len() > 0`.
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            expected.len(),
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED, "mmap({file_path:?}) failed: {}", Error::last_os_error());
    // SAFETY: `mmap` succeeded for `expected.len()` readable bytes.
    let mapped = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), expected.len()) };
    assert_eq!(mapped, expected, "mmap contents mismatch for {file_path:?}");
    // SAFETY: `ptr` and `expected.len()` match the preceding `mmap` call.
    assert_eq!(unsafe { libc::munmap(ptr, expected.len()) }, 0, "munmap({file_path:?}) failed");
}

fn check_files(root: &Path) {
    // Regular file: stat, read, pread, readv, mmap.
    let file_path = root.join(FILE);
    let metadata = fs::metadata(&file_path).expect("stat of hello.txt failed");
    assert!(metadata.is_file());
    assert_eq!(permissions(&metadata), FILE_PERMISSIONS);
    assert_eq!(metadata.len(), FILE_CONTENTS.len() as u64);
    assert_eq!(fs::read(&file_path).expect("read of hello.txt failed"), FILE_CONTENTS);

    let file = File::open(&file_path).expect("open of hello.txt failed");
    let mut pread_buf = [0u8; 10];
    let n = file.read_at(&mut pread_buf, 5).expect("pread of hello.txt failed");
    assert_eq!(n, pread_buf.len());
    assert_eq!(&pread_buf, &FILE_CONTENTS[5..15]);
    check_readv(&file_path, FILE_CONTENTS, &[7, 64]);
    check_mmap_read(&file_path, FILE_CONTENTS);

    // Multi-page file (> 4 pages): stat, read, cross-page pread, scatter readv, mmap.
    let large_path = root.join(LARGE_FILE);
    let expected_large = expected_large_contents();
    let large_meta = fs::metadata(&large_path).expect("stat of large.bin failed");
    assert!(large_meta.is_file());
    assert_eq!(permissions(&large_meta), FILE_PERMISSIONS);
    assert_eq!(large_meta.len(), LARGE_FILE_LEN as u64);
    assert_eq!(fs::read(&large_path).expect("read of large.bin failed"), expected_large);

    let large_file = File::open(&large_path).expect("open of large.bin failed");
    let mut cross_page = vec![0u8; 5000];
    large_file.read_exact_at(&mut cross_page, 4000).expect("cross-page pread of large.bin failed");
    assert_eq!(cross_page.as_slice(), &expected_large[4000..9000]);
    check_readv(&large_path, &expected_large, &[100, 4096, 5000]);
    check_mmap_read(&large_path, &expected_large);

    // Nested file inside subdirectory.
    let nested_path = root.join(DIR).join(NESTED_FILE);
    let nested_meta = fs::metadata(&nested_path).expect("stat of nested.txt failed");
    assert!(nested_meta.is_file());
    assert_eq!(permissions(&nested_meta), FILE_PERMISSIONS);
    assert_eq!(nested_meta.len(), NESTED_FILE_CONTENTS.len() as u64);
    assert_eq!(fs::read(&nested_path).expect("read of nested.txt failed"), NESTED_FILE_CONTENTS);
}

fn check_symlink(root: &Path) {
    let link = root.join(SYMLINK);
    let metadata = fs::symlink_metadata(&link).expect("lstat of symlink failed");
    assert!(metadata.file_type().is_symlink());
    assert_eq!(fs::read_link(&link).expect("readlink failed"), Path::new(FILE));
    assert_eq!(fs::read(&link).expect("reading through symlink failed"), FILE_CONTENTS);
}

fn check_xattrs(root: &Path) {
    let file_path = c_path(&root.join(FILE));
    let attr_name = CString::new(XATTR_NAME).unwrap();

    // `getxattr` returns the seeded inline extended attribute value.
    let mut val_buf = vec![0u8; 128];
    // SAFETY: `file_path` and `attr_name` are NUL-terminated and `val_buf` is valid for writes.
    let val_len = unsafe {
        libc::getxattr(
            file_path.as_ptr(),
            attr_name.as_ptr(),
            val_buf.as_mut_ptr().cast(),
            val_buf.len(),
        )
    };
    assert!(val_len >= 0, "getxattr({XATTR_NAME}) failed: {}", Error::last_os_error());
    assert_eq!(&val_buf[..val_len as usize], XATTR_VALUE);

    // Missing attribute returns ENODATA.
    let missing_name = CString::new("user.missing_attr").unwrap();
    // SAFETY: `file_path` and `missing_name` are NUL-terminated.
    let missing_rc =
        unsafe { libc::getxattr(file_path.as_ptr(), missing_name.as_ptr(), ptr::null_mut(), 0) };
    assert_eq!(missing_rc, -1, "getxattr on missing attr unexpectedly succeeded");
    assert_eq!(Error::last_os_error().raw_os_error(), Some(libc::ENODATA));

    // `listxattr` contains the seeded attribute name.
    let mut list_buf = vec![0u8; 256];
    // SAFETY: `file_path` is NUL-terminated and `list_buf` is valid for writes.
    let list_len = unsafe {
        libc::listxattr(file_path.as_ptr(), list_buf.as_mut_ptr().cast(), list_buf.len())
    };
    assert!(list_len >= 0, "listxattr failed: {}", Error::last_os_error());
    let names: Vec<&str> = list_buf[..list_len as usize]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| std::str::from_utf8(s).expect("xattr name is not UTF-8"))
        .collect();
    assert!(names.contains(&XATTR_NAME), "listxattr did not contain {XATTR_NAME:?}: got {names:?}");
}

fn check_fsync(root: &Path) {
    for path in [root.join(FILE), root.to_path_buf(), root.join(DIR)] {
        let f = File::open(&path).unwrap_or_else(|e| panic!("open({path:?}) failed: {e}"));
        f.sync_all().unwrap_or_else(|e| panic!("fsync({path:?}) failed: {e}"));
    }
}

fn assert_read_only<T: Debug>(operation: &str, result: std::io::Result<T>) {
    match result {
        Err(error) if error.kind() == ErrorKind::ReadOnlyFilesystem => {}
        other => panic!("{operation}: expected EROFS, got {other:?}"),
    }
}

fn check_writes_fail(root: &Path) {
    let file = root.join(FILE);
    assert_read_only("creating a file", fs::File::create(root.join("new_file")));
    assert_read_only("opening a file for writing", fs::OpenOptions::new().write(true).open(&file));
    assert_read_only("creating a directory", fs::create_dir(root.join("new_dir")));
    assert_read_only("creating a symlink", symlink(FILE, root.join("new_symlink")));
    assert_read_only("renaming a file", fs::rename(&file, root.join("renamed")));
    assert_read_only("removing a file", fs::remove_file(&file));

    let file_c = c_path(&file);
    let attr_name = CString::new("user.write_test").unwrap();
    let attr_val = b"blocked";
    // SAFETY: `file_c` and `attr_name` are NUL-terminated and `attr_val` is readable.
    let rc = unsafe {
        libc::setxattr(
            file_c.as_ptr(),
            attr_name.as_ptr(),
            attr_val.as_ptr().cast(),
            attr_val.len(),
            0,
        )
    };
    assert_eq!(rc, -1, "setxattr unexpectedly succeeded on read-only mount");
    assert_eq!(
        Error::last_os_error().raw_os_error(),
        Some(libc::EROFS),
        "setxattr: expected EROFS, got {}",
        Error::last_os_error()
    );
}
