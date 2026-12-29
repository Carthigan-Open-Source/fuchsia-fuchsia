// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::FatFs;
use crate::directory::FatDirectory;
use crate::node::{Closer, FatNode, Node};
use crate::types::Disk;
use anyhow::Error;
use fidl_fuchsia_io as fio;
use futures::future::BoxFuture;
use futures::prelude::*;
use scopeguard::defer;
use std::any::Any;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use vfs::directory::dirents_sink::{AppendResult, Sealed, Sink};
use vfs::directory::entry::EntryInfo;
use vfs::directory::entry_container::Directory;
use vfs::directory::traversal_position::TraversalPosition;
use vfs::execution_scope::ExecutionScope;
use vfs::file::{File, FileIo};
use vfs::node::Node as _;
use zx::Status;

const SECTOR_SIZE: usize = 512;
const EXTRA_DISK_SIZE: u64 = 4 * 1024 * 1024;
const MAX_DEPTH: u32 = 5;
const MAX_VISITS: usize = 256;

/// Sparse in-memory disk backed by the fuzzer's input bytes plus a dirty-sector overlay.
///
/// Presents a virtual disk padded to a 512-byte boundary plus 4 MiB of writable zero space without
/// allocating or zeroing a 4 MiB buffer on every fuzzer iteration.
struct FuzzDisk {
    base: Vec<u8>,
    dirty: HashMap<u64, [u8; SECTOR_SIZE]>,
    len: u64,
    pos: u64,
}

impl FuzzDisk {
    fn new(input: &[u8]) -> Self {
        let rounded = ((input.len() as u64 / SECTOR_SIZE as u64) + 1) * SECTOR_SIZE as u64;
        let len = rounded.saturating_add(EXTRA_DISK_SIZE);
        Self { base: input.to_vec(), dirty: HashMap::new(), len, pos: 0 }
    }

    fn base_sector(&self, sector: u64) -> [u8; SECTOR_SIZE] {
        let mut buf = [0u8; SECTOR_SIZE];
        let start = sector.saturating_mul(SECTOR_SIZE as u64);
        if let Ok(start) = usize::try_from(start) {
            if start < self.base.len() {
                let avail = (self.base.len() - start).min(SECTOR_SIZE);
                buf[..avail].copy_from_slice(&self.base[start..start + avail]);
            }
        }
        buf
    }
}

impl Read for FuzzDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.len - self.pos).min(buf.len() as u64) as usize;
        let mut total = 0;
        while total < avail {
            let sector = self.pos / SECTOR_SIZE as u64;
            let offset = (self.pos % SECTOR_SIZE as u64) as usize;
            let to_copy = (avail - total).min(SECTOR_SIZE - offset);
            let dst = &mut buf[total..total + to_copy];
            if let Some(data) = self.dirty.get(&sector) {
                dst.copy_from_slice(&data[offset..offset + to_copy]);
            } else if let Ok(pos) = usize::try_from(self.pos)
                && pos < self.base.len()
            {
                let from_base = (self.base.len() - pos).min(to_copy);
                dst[..from_base].copy_from_slice(&self.base[pos..pos + from_base]);
                dst[from_base..].fill(0);
            } else {
                dst.fill(0);
            }
            self.pos += to_copy as u64;
            total += to_copy;
        }
        Ok(total)
    }
}

impl Write for FuzzDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.len - self.pos).min(buf.len() as u64) as usize;
        let mut total = 0;
        while total < avail {
            let sector = self.pos / SECTOR_SIZE as u64;
            let offset = (self.pos % SECTOR_SIZE as u64) as usize;
            let to_copy = (avail - total).min(SECTOR_SIZE - offset);
            let data = if let Some(existing) = self.dirty.get_mut(&sector) {
                existing
            } else {
                let initial = self.base_sector(sector);
                self.dirty.entry(sector).or_insert(initial)
            };
            data[offset..offset + to_copy].copy_from_slice(&buf[total..total + to_copy]);
            self.pos += to_copy as u64;
            total += to_copy;
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for FuzzDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        };
        match new_pos {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            )),
        }
    }
}

impl Disk for FuzzDisk {
    fn is_present(&self) -> bool {
        true
    }
}

fn fuzz_node<'a>(
    fs: &'a FatFs,
    node: FatNode,
    depth: u32,
    remaining_visits: &'a mut usize,
) -> BoxFuture<'a, Result<(), Status>> {
    async move {
        if depth > MAX_DEPTH || *remaining_visits == 0 {
            // A FAT filesystem can contain directory cycles or duplicate entries pointing to an
            // ancestor directory, which would cause exponential traversal blowup if bounded only
            // by depth.
            return Ok(());
        }
        *remaining_visits -= 1;

        match node {
            FatNode::File(file) => {
                let mut buffer = vec![0u8; 2084];
                let _ = file.read_at(0, &mut buffer).await;
                let _ = file.write_at(256, "qwerty".as_bytes()).await;
                let _ = file.get_size().await;
            }
            FatNode::Dir(dir) => {
                let max_entries = *remaining_visits;
                let sink = FuzzSink::new(dir.clone(), depth, max_entries);
                let (pos, sealed): (TraversalPosition, Box<dyn Sealed>) =
                    dir.read_dirents(&TraversalPosition::Start, Box::new(sink)).await?;
                let sink = sealed.open().downcast::<FuzzSink>().unwrap();
                if sink.entries.len() < max_entries {
                    assert_eq!(pos, TraversalPosition::End);
                }
                if depth < MAX_DEPTH {
                    sink.walk(fs, remaining_visits).await;
                }
            }
        };

        Ok(())
    }
    .boxed()
}

struct FuzzSink {
    entries: Vec<String>,
    dir: Arc<FatDirectory>,
    depth: u32,
    max_entries: usize,
}

impl FuzzSink {
    fn new(dir: Arc<FatDirectory>, depth: u32, max_entries: usize) -> Self {
        Self { entries: Vec::new(), dir, depth, max_entries }
    }

    async fn walk(&self, fs: &FatFs, remaining_visits: &mut usize) {
        for name in self.entries.iter() {
            if *remaining_visits == 0 {
                break;
            }
            let mut closer = Closer::new();
            let entry = match self.dir.open_child(
                name,
                fio::OpenFlags::RIGHT_READABLE | fio::OpenFlags::RIGHT_WRITABLE,
                &mut closer,
            ) {
                Ok(entry) => entry,
                Err(_) => {
                    *remaining_visits -= 1;
                    continue;
                }
            };

            let _ = fuzz_node(fs, entry, self.depth + 1, remaining_visits).await;
        }
    }
}

impl Sink for FuzzSink {
    fn append(mut self: Box<Self>, _entry: &EntryInfo, name: &str) -> AppendResult {
        if name != ".." && name != "." {
            if self.entries.len() >= self.max_entries {
                return AppendResult::Sealed(self);
            }
            self.entries.push(name.to_owned());
        }
        AppendResult::Ok(self)
    }

    fn seal(self: Box<Self>) -> Box<dyn Sealed> {
        self
    }
}

impl Sealed for FuzzSink {
    fn open(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

async fn do_fuzz(disk: Box<dyn Disk>) -> Result<usize, Error> {
    let scope = ExecutionScope::new();
    let fs = FatFs::new(disk, scope.clone())?;
    let root: Arc<FatDirectory> = fs.get_fatfs_root();

    root.open_ref().unwrap();
    let root_node = FatNode::Dir(root.clone());
    defer! { root.close() };
    let mut remaining_visits = MAX_VISITS;
    let _ = fuzz_node(&fs, root_node, 0, &mut remaining_visits).await;

    // Cancel any pending flush timer spawned by `FatFilesystem::mark_dirty` before dropping the
    // executor.
    scope.shutdown();
    scope.wait().await;

    Ok(MAX_VISITS - remaining_visits)
}

pub fn fuzz_fatfs(fs: &[u8]) {
    fuchsia_async::LocalExecutor::default().run_singlethreaded(async {
        let _ = do_fuzz(Box::new(FuzzDisk::new(fs))).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use fatfs::{FormatVolumeOptions, format_volume};
    use std::io::Cursor;

    #[fuchsia::test]
    async fn test_fuzz_cyclic_directory_bounded() {
        let mut image = vec![0u8; 2048 << 10];
        format_volume(Cursor::new(image.as_mut_slice()), FormatVolumeOptions::new())
            .expect("format_volume failed");

        let bytes_per_sector = u16::from_le_bytes([image[11], image[12]]) as usize;
        let reserved_sectors = u16::from_le_bytes([image[14], image[15]]) as usize;
        let num_fats = image[16] as usize;
        let sectors_per_fat = u16::from_le_bytes([image[22], image[23]]) as usize;
        assert!(sectors_per_fat > 0, "expected FAT12/FAT16 fixed root directory");
        let root_dir_offset = (reserved_sectors + num_fats * sectors_per_fat) * bytes_per_sector;

        // Populate 20 root directory entries (both duplicate and distinct names) with
        // `ATTR_DIRECTORY` (0x10) and `first_cluster == 0`, which `fatfs` resolves back to the
        // FAT16 root directory. Without a visit budget, depth 0..=5 would visit 20^6 nodes.
        for i in 0..20usize {
            let entry = &mut image[root_dir_offset + i * 32..root_dir_offset + (i + 1) * 32];
            let name = if i < 10 {
                *b"DUP        "
            } else {
                let mut buf = *b"DIR00      ";
                buf[3] = b'0' + ((i / 10) as u8);
                buf[4] = b'0' + ((i % 10) as u8);
                buf
            };
            entry[0..11].copy_from_slice(&name);
            entry[11] = 0x10; // ATTR_DIRECTORY
            // first_cluster_lo (bytes 26..28) remains 0 -> points back to root directory.
        }

        let visited = do_fuzz(Box::new(FuzzDisk::new(&image))).await.expect("do_fuzz failed");
        assert_eq!(visited, MAX_VISITS);
    }

    #[fuchsia::test]
    fn test_fuzz_fatfs_empty_input() {
        fuzz_fatfs(&[]);
    }

    #[fuchsia::test]
    fn test_do_fuzz_cancels_dirty_timer() {
        let mut image = vec![0u8; 2048 << 10];
        format_volume(Cursor::new(image.as_mut_slice()), FormatVolumeOptions::new())
            .expect("format_volume failed");
        {
            let fs =
                fatfs::FileSystem::new(Cursor::new(image.as_mut_slice()), fatfs::FsOptions::new())
                    .expect("open formatted volume");
            let mut file = fs.root_dir().create_file("hello.txt").expect("create_file");
            file.write_all(b"initial").expect("write_all");
        }
        // Run multiple iterations on the same executor; each writes to hello.txt (triggering
        // mark_dirty) and must cancel its pending flush timer before returning.
        let mut executor = fuchsia_async::TestExecutor::new();
        for _ in 0..5 {
            let visited = executor
                .run_singlethreaded(do_fuzz(Box::new(FuzzDisk::new(&image))))
                .expect("do_fuzz failed");
            assert!(visited >= 2, "expected to visit root and hello.txt, got {visited}");
            assert_eq!(fuchsia_async::TestExecutor::next_timer(), None);
        }
    }

    #[fuchsia::test]
    fn test_fuzz_disk_sparse_read_write_seek() {
        let input: Vec<u8> = (0u8..=255).cycle().take(600).collect();
        let mut disk = FuzzDisk::new(&input);
        assert_eq!(disk.seek(SeekFrom::End(0)).unwrap(), 1024 + EXTRA_DISK_SIZE);

        // Read across the end of `input` into zero-padded region.
        disk.seek(SeekFrom::Start(590)).unwrap();
        let mut buf = [0xAAu8; 30];
        assert_eq!(disk.read(&mut buf).unwrap(), 30);
        assert_eq!(&buf[..10], &input[590..600]);
        assert_eq!(&buf[10..], &[0u8; 20]);

        // Write across a sector boundary (sector 0 -> sector 1) and beyond `input` into sparse area.
        disk.seek(SeekFrom::Start(508)).unwrap();
        assert_eq!(disk.write(b"ABCDEFGH").unwrap(), 8);
        disk.seek(SeekFrom::Start(506)).unwrap();
        let mut cross = [0u8; 12];
        assert_eq!(disk.read(&mut cross).unwrap(), 12);
        assert_eq!(&cross[..2], &input[506..508]);
        assert_eq!(&cross[2..10], b"ABCDEFGH");
        assert_eq!(&cross[10..], &input[516..518]);

        // Sparse write near end of virtual disk without allocating intermediate sectors.
        disk.seek(SeekFrom::End(-4)).unwrap();
        assert_eq!(disk.write(b"WXYZ1234").unwrap(), 4);
        assert_eq!(disk.dirty.len(), 3);
        disk.seek(SeekFrom::End(-4)).unwrap();
        let mut tail = [0u8; 8];
        assert_eq!(disk.read(&mut tail).unwrap(), 4);
        assert_eq!(&tail[..4], b"WXYZ");

        // Negative seek returns InvalidInput.
        assert_eq!(disk.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert_eq!(
            disk.seek(SeekFrom::Current(-1)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
