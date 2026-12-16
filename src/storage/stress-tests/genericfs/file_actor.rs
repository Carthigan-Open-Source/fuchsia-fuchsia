// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use futures::{SinkExt as _, StreamExt as _};
use log::{debug, info};
use rand::RngExt as _;
use rand::seq::IndexedRandom as _;
use std::collections::VecDeque;
use std::sync::OnceLock;
use storage_stress_test_utils::data::FileFactory;
use storage_stress_test_utils::io::{DirEntry, Directory, DirentKind};
use stress_test::actor::{Actor, ActorError};
use zx::Status;

const MAX_DIR_DEPTH: usize = 5;
const MAX_ENTRIES_PER_DIR: usize = 64;
const MAX_FILE_SIZE: u64 = 4 * 1024 * 1024;
const MAX_SMALL_IO_SIZE: u64 = 64 * 1024;
const MAX_SPARSE_GAP: u64 = 16 * 1024;
const MAX_SUBTREE_SCAN: usize = 32;

fn dir_flags() -> fio::Flags {
    fio::PERM_READABLE | fio::PERM_WRITABLE
}

fn join_rel_path(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn is_self_or_descendant(candidate_dir: &str, ancestor_dir: &str) -> bool {
    candidate_dir == ancestor_dir
        || candidate_dir.strip_prefix(ancestor_dir).is_some_and(|rest| rest.starts_with('/'))
}

#[derive(Debug)]
enum FileOperation {
    CreateFile,
    CreateDirectory,
    ReadFile,
    OverwriteFile,
    TruncateFile,
    Rename,
    Sync,
}

enum OpResult {
    Done { made_alloc_progress: bool },
    Skipped,
}

/// An actor that performs POSIX-like file and directory operations across a nested directory tree.
pub struct FileActor {
    pub factory: FileFactory,
    pub home_dir: Directory,
    dir_name_count: u64,
    progress_channel_and_task:
        OnceLock<(futures::channel::mpsc::UnboundedSender<()>, fasync::Task<()>)>,
}

impl FileActor {
    pub fn new(factory: FileFactory, home_dir: Directory) -> Self {
        Self { factory, home_dir, dir_name_count: 0, progress_channel_and_task: OnceLock::new() }
    }

    /// Arms a timer which will expire after `duration` and fail the test.
    /// Each time a non-empty file is successfully created, the timer is reset. This ensures
    /// forward progress.
    pub fn set_progress_timer(&self, duration: std::time::Duration) {
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let task = fasync::Task::spawn(async move {
            use futures::future::FutureExt;
            loop {
                let duration_clone = duration.clone();
                futures::select! {
                    () = fuchsia_async::Timer::new(duration_clone).fuse() =>
                        {
                            panic!("No progress made after {:?}", duration_clone);
                        }
                    _ = rx.next() => continue,
                }
            }
        });
        self.progress_channel_and_task.set((tx, task)).expect("Failed to set timer channel");
    }

    fn generate_dirname(&mut self) -> String {
        self.dir_name_count += 1;
        format!("dir_{}", self.dir_name_count)
    }

    fn choose_operation(&mut self) -> FileOperation {
        match self.factory.rng.random_range(0..100) {
            0..25 => FileOperation::CreateFile,
            25..40 => FileOperation::CreateDirectory,
            40..55 => FileOperation::ReadFile,
            55..70 => FileOperation::OverwriteFile,
            70..80 => FileOperation::TruncateFile,
            80..95 => FileOperation::Rename,
            _ => FileOperation::Sync,
        }
    }

    fn classify_error(status: Status, allow_not_found: bool) -> Result<OpResult, Status> {
        match status {
            Status::NO_SPACE => Ok(OpResult::Done { made_alloc_progress: false }),
            Status::NOT_FOUND if allow_not_found => Ok(OpResult::Skipped),
            _ => Err(status),
        }
    }

    /// Checks whether a creation failure (`BAD_STATE` on MinFS, `ACCESS_DENIED` on Fxfs) was
    /// caused by `DeletionActor` concurrently unlinking `rel_path`.
    async fn is_unlinked_subdir(&self, status: Status, rel_path: &str) -> bool {
        !rel_path.is_empty()
            && matches!(status, Status::BAD_STATE | Status::ACCESS_DENIED)
            && matches!(
                self.home_dir.open_directory(rel_path, fio::PERM_READABLE).await,
                Err(Status::NOT_FOUND)
            )
    }

    /// Walks randomly from `home_dir` up to `max_depth` levels deep, returning
    /// `(dir, rel_path, depth, entries)` where `dir == None` represents `&self.home_dir`.
    async fn walk_random_dir(
        &mut self,
        max_depth: usize,
    ) -> Result<(Option<Directory>, String, usize, Vec<DirEntry>), Status> {
        let mut current: Option<Directory> = None;
        let mut rel_path = String::new();
        let mut depth = 0;

        loop {
            let dir_ref = current.as_ref().unwrap_or(&self.home_dir);
            let entries = dir_ref.dir_entries().await?;
            if depth >= max_depth {
                return Ok((current, rel_path, depth, entries));
            }
            let subdirs: Vec<&DirEntry> =
                entries.iter().filter(|e| e.kind == DirentKind::Directory).collect();
            if subdirs.is_empty() || self.factory.rng.random_bool(0.4) {
                return Ok((current, rel_path, depth, entries));
            }
            let chosen = subdirs.choose(&mut self.factory.rng).unwrap();
            match dir_ref.open_directory(&chosen.name, dir_flags()).await {
                Ok(next) => {
                    rel_path = join_rel_path(&rel_path, &chosen.name);
                    current = Some(next);
                    depth += 1;
                }
                Err(Status::NOT_FOUND) => {
                    return Ok((current, rel_path, depth, entries));
                }
                Err(s) => return Err(s),
            }
        }
    }

    /// Returns `Ok(true)` if the directory subtree rooted at `root` has height
    /// `<= max_allowed_height` within the `MAX_SUBTREE_SCAN` directory open budget.
    async fn subtree_fits_within(
        root: Directory,
        max_allowed_height: usize,
    ) -> Result<bool, Status> {
        let mut queue = VecDeque::from([(root, 0usize)]);
        let mut opened = 1usize;

        while let Some((dir, height)) = queue.pop_front() {
            let entries = dir.dir_entries().await?;
            for entry in entries {
                if entry.kind == DirentKind::Directory {
                    if height + 1 > max_allowed_height || opened >= MAX_SUBTREE_SCAN {
                        return Ok(false);
                    }
                    match dir.open_directory(&entry.name, fio::PERM_READABLE).await {
                        Ok(child) => {
                            opened += 1;
                            queue.push_back((child, height + 1));
                        }
                        Err(Status::NOT_FOUND) => {}
                        Err(s) => return Err(s),
                    }
                }
            }
        }
        Ok(true)
    }

    async fn create_file(&mut self) -> Result<OpResult, Status> {
        let (dir, rel_path, _, entries) = self.walk_random_dir(MAX_DIR_DEPTH).await?;
        if entries.len() >= MAX_ENTRIES_PER_DIR {
            return Ok(OpResult::Skipped);
        }

        let filename = self.factory.generate_filename();
        let data_bytes = match self.factory.rng.random_range(0..100) {
            0..10 => Vec::new(),
            10..70 => {
                let len = self.factory.rng.random_range(1..=MAX_SMALL_IO_SIZE);
                self.factory.generate_bytes_with_size(len)
            }
            _ => self.factory.generate_bytes(),
        };

        debug!(rel_path:%, filename:%, len = data_bytes.len(); "Creating file");
        let dir_ref = dir.as_ref().unwrap_or(&self.home_dir);
        let file = match dir_ref
            .open_file(&filename, fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE)
            .await
        {
            Ok(file) => file,
            Err(s) if self.is_unlinked_subdir(s, &rel_path).await => {
                return Ok(OpResult::Skipped);
            }
            Err(s) => return Self::classify_error(s, !rel_path.is_empty()),
        };

        let res = async {
            if !data_bytes.is_empty() {
                file.write(&data_bytes).await?;
            }
            file.close().await
        }
        .await;

        match res {
            Ok(()) => Ok(OpResult::Done { made_alloc_progress: !data_bytes.is_empty() }),
            Err(s) => Self::classify_error(s, false),
        }
    }

    async fn create_directory(&mut self) -> Result<OpResult, Status> {
        let (mut owned_dir, mut rel_path, depth, entries) =
            self.walk_random_dir(MAX_DIR_DEPTH - 1).await?;
        if depth >= MAX_DIR_DEPTH || entries.len() >= MAX_ENTRIES_PER_DIR {
            return Ok(OpResult::Skipped);
        }

        let max_chain = std::cmp::min(3, MAX_DIR_DEPTH - depth);
        let chain_len = self.factory.rng.random_range(1..=max_chain);

        for _ in 0..chain_len {
            let dirname = self.generate_dirname();
            debug!(rel_path:%, dirname:%; "Creating directory");
            let current = owned_dir.as_ref().unwrap_or(&self.home_dir);
            match current.create_directory(&dirname, dir_flags()).await {
                Ok(child) => {
                    rel_path = join_rel_path(&rel_path, &dirname);
                    owned_dir = Some(child);
                }
                Err(s) if self.is_unlinked_subdir(s, &rel_path).await => {
                    return Ok(OpResult::Skipped);
                }
                Err(s) => return Self::classify_error(s, !rel_path.is_empty()),
            }
        }

        Ok(OpResult::Done { made_alloc_progress: false })
    }

    async fn read_file(&mut self) -> Result<OpResult, Status> {
        let (parent, rel_path, _, entries) = self.walk_random_dir(MAX_DIR_DEPTH).await?;
        let files: Vec<&DirEntry> = entries.iter().filter(|e| e.kind == DirentKind::File).collect();
        let Some(entry) = files.choose(&mut self.factory.rng) else {
            return Ok(OpResult::Skipped);
        };
        let filename = &entry.name;

        debug!(rel_path:%, filename:%; "Reading file");
        let parent_ref = parent.as_ref().unwrap_or(&self.home_dir);
        let file = match parent_ref.open_file(filename, fio::PERM_READABLE).await {
            Ok(file) => file,
            Err(Status::NOT_FOUND) => return Ok(OpResult::Skipped),
            Err(s) => return Err(s),
        };

        let size = file.uncompressed_size().await?;
        if size == 0 || self.factory.rng.random_bool(0.5) {
            let offset = size.saturating_sub(MAX_SMALL_IO_SIZE);
            file.seek(fio::SeekOrigin::Start, offset).await?;
            let data = file.read_until_eof().await?;
            assert_eq!(
                data.len() as u64,
                size - offset,
                "EOF read length mismatch for file {filename} (size {size}, offset {offset})"
            );
        } else {
            let offset = self.factory.rng.random_range(0..size);
            let max_len = std::cmp::min(MAX_SMALL_IO_SIZE, size - offset);
            let len = self.factory.rng.random_range(1..=max_len);
            file.seek(fio::SeekOrigin::Start, offset).await?;
            let data = file.read_num_bytes(len).await?;
            assert_eq!(
                data.len() as u64,
                len,
                "Read length mismatch for file {filename} at offset {offset} (requested {len}, size {size})"
            );
        }
        file.close().await?;

        Ok(OpResult::Done { made_alloc_progress: false })
    }

    async fn overwrite_file(&mut self) -> Result<OpResult, Status> {
        let (parent, rel_path, _, entries) = self.walk_random_dir(MAX_DIR_DEPTH).await?;
        let files: Vec<&DirEntry> = entries.iter().filter(|e| e.kind == DirentKind::File).collect();
        let Some(entry) = files.choose(&mut self.factory.rng) else {
            return Ok(OpResult::Skipped);
        };
        let filename = &entry.name;

        let parent_ref = parent.as_ref().unwrap_or(&self.home_dir);
        let file =
            match parent_ref.open_file(filename, fio::PERM_READABLE | fio::PERM_WRITABLE).await {
                Ok(file) => file,
                Err(Status::NOT_FOUND) => return Ok(OpResult::Skipped),
                Err(s) => return Err(s),
            };

        let res = async {
            let size = file.uncompressed_size().await?;
            let offset = if size >= MAX_FILE_SIZE {
                self.factory.rng.random_range(0..MAX_FILE_SIZE)
            } else if size == 0 || self.factory.rng.random_bool(0.3) {
                let max_gap = std::cmp::min(MAX_SPARSE_GAP, MAX_FILE_SIZE - 1 - size);
                size + self.factory.rng.random_range(0..=max_gap)
            } else {
                self.factory.rng.random_range(0..size)
            };

            let max_len = std::cmp::min(MAX_SMALL_IO_SIZE, MAX_FILE_SIZE - offset);
            let write_len = self.factory.rng.random_range(1..=max_len);
            let data = self.factory.generate_bytes_with_size(write_len);

            debug!(rel_path:%, filename:%, offset, write_len; "Overwriting file");
            file.seek(fio::SeekOrigin::Start, offset).await?;
            file.write(&data).await?;

            // Read back and verify written bytes on the same open handle.
            file.seek(fio::SeekOrigin::Start, offset).await?;
            let read_back = file.read_num_bytes(write_len).await?;
            assert_eq!(
                read_back, data,
                "Data mismatch after write to {filename} at offset {offset} (len {write_len})"
            );

            file.close().await
        }
        .await;

        match res {
            Ok(()) => Ok(OpResult::Done { made_alloc_progress: false }),
            Err(s) => Self::classify_error(s, false),
        }
    }

    async fn truncate_file(&mut self) -> Result<OpResult, Status> {
        let (parent, rel_path, _, entries) = self.walk_random_dir(MAX_DIR_DEPTH).await?;
        let files: Vec<&DirEntry> = entries.iter().filter(|e| e.kind == DirentKind::File).collect();
        let Some(entry) = files.choose(&mut self.factory.rng) else {
            return Ok(OpResult::Skipped);
        };
        let filename = &entry.name;

        let parent_ref = parent.as_ref().unwrap_or(&self.home_dir);
        let file =
            match parent_ref.open_file(filename, fio::PERM_READABLE | fio::PERM_WRITABLE).await {
                Ok(file) => file,
                Err(Status::NOT_FOUND) => return Ok(OpResult::Skipped),
                Err(s) => return Err(s),
            };

        let res = async {
            let old_size = file.uncompressed_size().await?;

            let choice = self.factory.rng.random_range(0..100);
            let new_size = if choice < 25 {
                0
            } else if choice < 65 && old_size > 0 {
                self.factory.rng.random_range(0..old_size)
            } else if old_size < MAX_FILE_SIZE {
                let grow = self.factory.rng.random_range(1..=MAX_SMALL_IO_SIZE);
                std::cmp::min(old_size.saturating_add(grow), MAX_FILE_SIZE)
            } else {
                self.factory.rng.random_range(0..old_size)
            };

            debug!(rel_path:%, filename:%, old_size, new_size; "Truncating file");
            file.truncate(new_size).await?;

            let actual_size = file.uncompressed_size().await?;
            assert_eq!(
                actual_size, new_size,
                "Size mismatch after truncating {filename} from {old_size} to {new_size}"
            );

            if new_size > old_size {
                let check_len = std::cmp::min(new_size - old_size, MAX_SMALL_IO_SIZE);
                file.seek(fio::SeekOrigin::Start, old_size).await?;
                let extended = file.read_num_bytes(check_len).await?;
                assert_eq!(extended.len() as u64, check_len);
                assert!(
                    extended.iter().all(|&b| b == 0),
                    "Non-zero byte in extended region of {filename} ({old_size}..{new_size})"
                );
            }

            file.close().await
        }
        .await;

        match res {
            Ok(()) => Ok(OpResult::Done { made_alloc_progress: false }),
            Err(s) => Self::classify_error(s, false),
        }
    }

    async fn rename_entry(&mut self) -> Result<OpResult, Status> {
        let (src_parent, src_parent_path, _, src_entries) =
            self.walk_random_dir(MAX_DIR_DEPTH).await?;
        let Some(src_entry) = src_entries.choose(&mut self.factory.rng).cloned() else {
            return Ok(OpResult::Skipped);
        };

        let (mut dst_parent, mut dst_dir_path, dst_depth, dst_entries) =
            self.walk_random_dir(MAX_DIR_DEPTH).await?;

        let dst_name = if src_entry.kind == DirentKind::Directory {
            let src_full_path = join_rel_path(&src_parent_path, &src_entry.name);
            let mut fall_back_to_home =
                is_self_or_descendant(&dst_dir_path, &src_full_path) || dst_depth >= MAX_DIR_DEPTH;

            if !fall_back_to_home && dst_depth > 0 {
                let max_allowed_height = MAX_DIR_DEPTH - 1 - dst_depth;
                let src_parent_ref = src_parent.as_ref().unwrap_or(&self.home_dir);
                let src_dir = match src_parent_ref
                    .open_directory(&src_entry.name, fio::PERM_READABLE)
                    .await
                {
                    Ok(dir) => dir,
                    Err(Status::NOT_FOUND) => return Ok(OpResult::Skipped),
                    Err(s) => return Err(s),
                };
                if !Self::subtree_fits_within(src_dir, max_allowed_height).await? {
                    fall_back_to_home = true;
                }
            }

            if fall_back_to_home {
                if !src_parent_path.is_empty()
                    && self.home_dir.dir_entries().await?.len() >= MAX_ENTRIES_PER_DIR
                {
                    return Ok(OpResult::Skipped);
                }
                dst_parent = None;
                dst_dir_path.clear();
            } else if dst_entries.len() >= MAX_ENTRIES_PER_DIR && dst_dir_path != src_parent_path {
                return Ok(OpResult::Skipped);
            }
            self.generate_dirname()
        } else {
            // Occasionally rename over an existing file in the destination directory to stress
            // atomic replacement.
            let overwrite_target = if self.factory.rng.random_bool(0.3) {
                let candidates: Vec<&DirEntry> = dst_entries
                    .iter()
                    .filter(|e| {
                        e.kind == DirentKind::File
                            && !(dst_dir_path == src_parent_path && e.name == src_entry.name)
                    })
                    .collect();
                candidates.choose(&mut self.factory.rng).map(|target| target.name.clone())
            } else {
                None
            };
            match overwrite_target {
                Some(name) => name,
                None => {
                    if dst_entries.len() >= MAX_ENTRIES_PER_DIR && dst_dir_path != src_parent_path {
                        return Ok(OpResult::Skipped);
                    }
                    self.factory.generate_filename()
                }
            }
        };

        debug!(
            src_parent_path:%,
            src_name:% = src_entry.name,
            dst_dir_path:%,
            dst_name:%;
            "Renaming entry"
        );
        let src_parent_ref = src_parent.as_ref().unwrap_or(&self.home_dir);
        let dst_parent_ref = dst_parent.as_ref().unwrap_or(&self.home_dir);
        match src_parent_ref.rename(&src_entry.name, dst_parent_ref, &dst_name).await {
            Ok(()) => Ok(OpResult::Done { made_alloc_progress: false }),
            Err(s) => Self::classify_error(s, true),
        }
    }

    async fn sync_node(&mut self) -> Result<OpResult, Status> {
        let (dir, rel_path, _, entries) = self.walk_random_dir(MAX_DIR_DEPTH).await?;
        let dir_ref = dir.as_ref().unwrap_or(&self.home_dir);
        if self.factory.rng.random_bool(0.5) {
            debug!(rel_path:%; "Syncing directory");
            match dir_ref.sync_directory().await {
                Ok(()) => Ok(OpResult::Done { made_alloc_progress: false }),
                Err(s) => Self::classify_error(s, false),
            }
        } else {
            let files: Vec<&DirEntry> =
                entries.iter().filter(|e| e.kind == DirentKind::File).collect();
            let Some(entry) = files.choose(&mut self.factory.rng) else {
                return Ok(OpResult::Skipped);
            };
            let filename = &entry.name;
            debug!(rel_path:%, filename:%; "Syncing file");
            let file = match dir_ref.open_file(filename, fio::PERM_READABLE).await {
                Ok(file) => file,
                Err(Status::NOT_FOUND) => return Ok(OpResult::Skipped),
                Err(s) => return Err(s),
            };
            let res = async {
                file.sync().await?;
                file.close().await
            }
            .await;
            match res {
                Ok(()) => Ok(OpResult::Done { made_alloc_progress: false }),
                Err(s) => Self::classify_error(s, false),
            }
        }
    }
}

#[async_trait]
impl Actor for FileActor {
    async fn perform(&mut self) -> Result<(), ActorError> {
        let op = self.choose_operation();
        let result = match op {
            FileOperation::CreateFile => self.create_file().await,
            FileOperation::CreateDirectory => self.create_directory().await,
            FileOperation::ReadFile => self.read_file().await,
            FileOperation::OverwriteFile => self.overwrite_file().await,
            FileOperation::TruncateFile => self.truncate_file().await,
            FileOperation::Rename => self.rename_entry().await,
            FileOperation::Sync => self.sync_node().await,
        };

        match result {
            Ok(OpResult::Done { made_alloc_progress }) => {
                if made_alloc_progress
                    && let Some((tx, _)) = self.progress_channel_and_task.get_mut()
                {
                    tx.send(()).await.unwrap();
                }
                Ok(())
            }
            Ok(OpResult::Skipped) => Err(ActorError::DoNotCount),
            // Any other error is assumed to come from an intentional crash.
            // The environment verifies that an intentional crash occurred
            // and will panic if that is not the case.
            Err(s) => {
                info!(op:?, status:% = s; "File actor got status");
                Err(ActorError::ResetEnvironment)
            }
        }
    }
}
