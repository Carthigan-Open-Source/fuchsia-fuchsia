// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use fidl_fuchsia_io as fio;
use futures::future::BoxFuture;
use log::{debug, info};
use rand::RngExt as _;
use rand::rngs::SmallRng;
use rand::seq::IndexedRandom as _;
use storage_stress_test_utils::io::{DirEntry, Directory, DirentKind};
use stress_test::actor::{Actor, ActorError};
use zx::Status;

// An actor responsible for deleting files and directories randomly across the directory tree.
pub struct DeletionActor {
    rng: SmallRng,
    pub home_dir: Directory,
}

impl DeletionActor {
    pub fn new(rng: SmallRng, home_dir: Directory) -> Self {
        Self { rng, home_dir }
    }
}

async fn unlink_entry(parent: &Directory, name: &str, is_dir: bool) -> Result<(), Status> {
    let res = if is_dir { parent.remove_dir(name).await } else { parent.remove(name).await };
    match &res {
        Ok(()) => Ok(()),
        // Another actor may have concurrently renamed this entry out of `parent`, or inserted a
        // new child into a directory we just emptied.
        Err(Status::NOT_FOUND) => Ok(()),
        Err(Status::NOT_EMPTY) if is_dir => Ok(()),
        // Unlink should never fail because of insufficient resources, since it frees
        // resources.  This is especially important to verify for journaling and
        // log-structured filesystems like Fxfs.
        Err(Status::NO_SPACE) | Err(Status::NO_RESOURCES) | Err(Status::NO_MEMORY) => {
            panic!("Unlink failed with {:?}, but should always succeed.", res)
        }
        // Any other error is assumed to come from an intentional crash.
        // The environment verifies that an intentional crash occurred
        // and will panic if that is not the case.
        Err(s) => Err(*s),
    }
}

fn delete_entries<'a>(
    rng: &'a mut SmallRng,
    dir: &'a Directory,
    entries: Vec<DirEntry>,
    remove_all: bool,
) -> BoxFuture<'a, Result<(), Status>> {
    Box::pin(async move {
        let entries_to_delete = if remove_all {
            entries
        } else {
            let num_to_delete = rng.random_range(1..=entries.len());
            debug!("Deleting {} entries", num_to_delete);
            entries.sample(rng, num_to_delete).cloned().collect()
        };

        for entry in entries_to_delete {
            if entry.kind == DirentKind::Directory {
                let subdir = match dir
                    .open_directory(&entry.name, fio::PERM_READABLE | fio::PERM_WRITABLE)
                    .await
                {
                    Ok(subdir) => subdir,
                    Err(Status::NOT_FOUND) => continue,
                    Err(s) => return Err(s),
                };
                let sub_entries = subdir.dir_entries().await?;
                let prune_all = remove_all || rng.random_bool(0.5);
                if !sub_entries.is_empty() {
                    delete_entries(rng, &subdir, sub_entries, prune_all).await?;
                }
                drop(subdir);
                unlink_entry(dir, &entry.name, true).await?;
            } else {
                unlink_entry(dir, &entry.name, false).await?;
            }
        }

        Ok(())
    })
}

#[async_trait]
impl Actor for DeletionActor {
    async fn perform(&mut self) -> Result<(), ActorError> {
        // Get list of all entries at home_dir
        let entries = match self.home_dir.dir_entries().await {
            Ok(entries) => entries,
            // Any error is assumed to come from an intentional crash.
            // The environment verifies that an intentional crash occurred
            // and will panic if that is not the case.
            Err(s) => {
                info!("Deletion actor got status: {}", s);
                return Err(ActorError::ResetEnvironment);
            }
        };

        if entries.is_empty() {
            return Err(ActorError::DoNotCount);
        }

        match delete_entries(&mut self.rng, &self.home_dir, entries, false).await {
            Ok(()) => Ok(()),
            Err(s) => {
                info!("Deletion actor got status: {}", s);
                Err(ActorError::ResetEnvironment)
            }
        }
    }
}
