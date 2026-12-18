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
use std::io::Cursor;
use std::sync::Arc;
use vfs::directory::dirents_sink::{AppendResult, Sealed, Sink};
use vfs::directory::entry::EntryInfo;
use vfs::directory::entry_container::Directory;
use vfs::directory::traversal_position::TraversalPosition;
use vfs::file::{File, FileIo};
use vfs::node::Node as _;
use zx::Status;

impl Disk for std::io::Cursor<Box<[u8]>> {
    fn is_present(&self) -> bool {
        true
    }
}

const MAX_DEPTH: u32 = 5;
const MAX_VISITS: usize = 256;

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

async fn do_fuzz(disk: Cursor<Box<[u8]>>) -> Result<usize, Error> {
    let fs = FatFs::new(Box::new(disk), vfs::execution_scope::ExecutionScope::new())?;
    let root: Arc<FatDirectory> = fs.get_fatfs_root();

    root.open_ref().unwrap();
    let root_node = FatNode::Dir(root.clone());
    defer! { root.close() };
    let mut remaining_visits = MAX_VISITS;
    let _ = fuzz_node(&fs, root_node, 0, &mut remaining_visits).await;

    Ok(MAX_VISITS - remaining_visits)
}

pub fn fuzz_fatfs(fs: &[u8]) {
    let mut executor = fuchsia_async::TestExecutor::new();
    executor.run_singlethreaded(async {
        let mut vec = fs.to_vec();
        // Make sure the "disk" is always a length that's a multiple of 512.
        let rounded = ((vec.len() / 512) + 1) * 512;
        // Add an additional 4MiB to the disk size so fatfs has space to write to.
        vec.resize(rounded + 4 * 1024 * 1024, 0);
        let cursor = std::io::Cursor::new(vec.into_boxed_slice());

        let _ = do_fuzz(cursor).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use fatfs::{FormatVolumeOptions, format_volume};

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

        let visited = do_fuzz(Cursor::new(image.into_boxed_slice())).await.expect("do_fuzz failed");
        assert_eq!(visited, MAX_VISITS);
    }

    #[fuchsia::test]
    fn test_fuzz_fatfs_empty_input() {
        fuzz_fatfs(&[]);
    }
}
