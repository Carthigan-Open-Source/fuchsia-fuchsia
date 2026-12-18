// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Owns a dedicated `storage: "cache"` directory and forwards its root directly as the
//! `log-storage` directory capability.
//!
//! Because `Open` requests are forwarded directly to the backing filesystem via `remote_dir`, this
//! component is not in the steady-state I/O path and can escrow its outgoing directory and exit
//! once idle. Keeping persistent logs in a dedicated component's `/cache` root lets
//! `cache_manager` reclaim log files via `StorageAdmin::DeleteAllStorageContents` without
//! unlinking the root directory inode held by consumers or exposing unrelated cached data.

use anyhow::{Context as _, Error, anyhow};
use fidl::endpoints::{Proxy as _, ServerEnd};
use fidl_fuchsia_io as fio;
use fuchsia_component::escrow::EscrowOperation;
use fuchsia_component::server::{Item, ServiceFs, ServiceObjLocal};
use fuchsia_fs::directory::open_in_namespace;
use fuchsia_runtime::{HandleType, take_startup_handle};
use futures::{FutureExt as _, StreamExt as _, select_biased};
use std::pin::pin;

const CACHE_PATH: &str = "/cache";
const CAPABILITY_NAME: &str = "log-storage";
const IDLE_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

async fn serve_log_storage(
    cache_dir: fio::DirectoryProxy,
    outgoing_dir: ServerEnd<fio::DirectoryMarker>,
    idle_timeout: zx::MonotonicDuration,
) -> Result<Option<zx::Channel>, Error> {
    let cache_dir_watch = Clone::clone(&cache_dir);
    let mut cache_closed = pin!(cache_dir_watch.on_closed().fuse());

    let mut fs = ServiceFs::<ServiceObjLocal<'_, ()>>::new_local();
    fs.root_dir().add_remote(CAPABILITY_NAME, cache_dir);
    fs.serve_connection(outgoing_dir).context("serving outgoing directory")?;
    let mut fs = pin!(fs.until_stalled(idle_timeout));
    loop {
        select_biased! {
            signals = cache_closed => {
                match signals {
                    Ok(_) => return Err(anyhow!("{CACHE_PATH} directory peer closed")),
                    Err(status) => {
                        return Err(anyhow!("waiting on {CACHE_PATH} directory close: {status}"));
                    }
                }
            }
            item = fs.next().fuse() => match item {
                Some(Item::Stalled(channel)) => return Ok(Some(channel)),
                Some(Item::Request((), _)) => {}
                None => return Ok(None),
            }
        }
    }
}

#[fuchsia::main(logging_tags = ["log-storage"])]
async fn main() -> Result<(), Error> {
    let escrow = EscrowOperation::new();
    escrow.watch_for_stop().context("watching lifecycle stop")?;

    let cache_dir = open_in_namespace(CACHE_PATH, fio::PERM_READABLE | fio::PERM_WRITABLE)
        .with_context(|| format!("opening {CACHE_PATH}"))?;

    let outgoing_dir: ServerEnd<fio::DirectoryMarker> =
        take_startup_handle(HandleType::DirectoryRequest.into())
            .context("taking DirectoryRequest startup handle")?
            .into();

    if let Some(channel) = serve_log_storage(cache_dir, outgoing_dir, IDLE_TIMEOUT).await? {
        escrow.run(channel.into()).context("escrowing outgoing directory")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy;
    use fuchsia_async::Task;
    use fuchsia_fs::directory::{open_directory, open_file, read_file_to_string};
    use fuchsia_fs::file::write as write_file;
    use std::fs::{read_dir, remove_file};
    use tempfile::tempdir;

    #[fuchsia::test]
    async fn forwards_directory_survives_clear_and_idles() {
        let temp_dir = tempdir().unwrap();
        let cache_dir = open_in_namespace(
            temp_dir.path().to_str().unwrap(),
            fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .unwrap();

        let (outgoing_proxy, outgoing_server) = create_proxy::<fio::DirectoryMarker>();
        let server_task = Task::local(serve_log_storage(
            cache_dir,
            outgoing_server,
            zx::MonotonicDuration::from_millis(50),
        ));

        let (rw_dir, ro_dir) = futures::try_join!(
            open_directory(
                &outgoing_proxy,
                CAPABILITY_NAME,
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            ),
            open_directory(&outgoing_proxy, CAPABILITY_NAME, fio::PERM_READABLE),
        )
        .unwrap();

        let file = open_file(
            &rw_dir,
            "logcat",
            fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .unwrap();
        write_file(&file, b"before clear\n").await.unwrap();
        file.close().await.unwrap().unwrap();

        assert_eq!(read_file_to_string(&ro_dir, "logcat").await.unwrap(), "before clear\n");

        // Wait for the server to stall and escrow the outgoing directory while keeping clients
        // open. Clients hold direct backing-filesystem channels and keep working after exit.
        let escrowed = server_task.await.unwrap();
        assert!(escrowed.is_some());

        // Simulate `StorageAdmin::DeleteAllStorageContents` removing everything inside `/cache`
        // while keeping the root directory inode intact.
        for entry in read_dir(temp_dir.path()).unwrap() {
            remove_file(entry.unwrap().path()).unwrap();
        }

        let file = open_file(
            &rw_dir,
            "logcat",
            fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .unwrap();
        write_file(&file, b"after clear\n").await.unwrap();
        file.close().await.unwrap().unwrap();

        assert_eq!(read_file_to_string(&ro_dir, "logcat").await.unwrap(), "after clear\n");

        // Confirm read-only handles cannot create files.
        assert!(
            open_file(&ro_dir, "should_fail", fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_WRITABLE)
                .await
                .is_err()
        );
    }

    #[fuchsia::test]
    async fn exits_with_error_when_cache_dir_closes() {
        let (cache_dir, cache_server) = create_proxy::<fio::DirectoryMarker>();
        let (outgoing_proxy, outgoing_server) = create_proxy::<fio::DirectoryMarker>();

        let server_task = Task::local(serve_log_storage(
            cache_dir,
            outgoing_server,
            zx::MonotonicDuration::from_seconds(60),
        ));

        drop(cache_server);

        assert!(server_task.await.is_err());
        assert!(
            open_directory(&outgoing_proxy, CAPABILITY_NAME, fio::PERM_READABLE).await.is_err()
        );
    }
}
