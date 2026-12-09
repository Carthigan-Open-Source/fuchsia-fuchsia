// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::component::Component;
use fidl::endpoints::{
    ClientEnd, Proxy, ServerEnd, create_endpoints, create_proxy, create_request_stream,
};
use fidl_fuchsia_fs::AdminMarker;
use fidl_fuchsia_fs_startup::{
    CheckOptions, CreateOptions, FormatOptions, MountOptions, StartOptions, StartupMarker,
    VolumeMarker, VolumesMarker,
};
use fidl_fuchsia_fxfs::{CryptMarker, KeyPurpose};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block::BlockMarker;
use fuchsia_async as fasync;
use fuchsia_component_client::{
    connect_to_named_protocol_at_dir_root, connect_to_protocol_at_dir_svc,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use fxfs_crypt::{CryptService, Services};
use fxfs_insecure_crypto::{DATA_KEY, METADATA_KEY};
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use std::sync::Arc;
use test_vmo_backed_block_server::VmoBackedServer;
use zx::Status;

const BLOCK_SIZE: u32 = 4096;

struct CryptHarness {
    service: Arc<CryptService>,
    scope: fasync::Scope,
}

impl CryptHarness {
    fn new() -> Self {
        let service = Arc::new(CryptService::new());
        service.add_wrapping_key(0, DATA_KEY.to_vec()).expect("add data wrapping key failed");
        service
            .add_wrapping_key(1, METADATA_KEY.to_vec())
            .expect("add metadata wrapping key failed");
        service.set_active_key(KeyPurpose::Data, 0).expect("set active data key failed");
        service.set_active_key(KeyPurpose::Metadata, 1).expect("set active metadata key failed");
        Self { service, scope: fasync::Scope::new() }
    }

    fn connect(&self) -> ClientEnd<CryptMarker> {
        let (client, stream) = create_request_stream::<CryptMarker>();
        let service = self.service.clone();
        let _ = self.scope.spawn(async move {
            let _ = service.handle_request(Services::Crypt(stream)).await;
        });
        client
    }
}

struct MountedVolume {
    outgoing_dir: fio::DirectoryProxy,
    root: fio::DirectoryProxy,
}

impl MountedVolume {
    fn from_outgoing_dir_flags(outgoing_dir: fio::DirectoryProxy, flags: fio::Flags) -> Self {
        let (root, server_end) = create_proxy::<fio::DirectoryMarker>();
        outgoing_dir
            .open(
                "root",
                flags | fio::Flags::PROTOCOL_DIRECTORY,
                &fio::Options::default(),
                server_end.into_channel(),
            )
            .expect("open volume root failed");
        Self { outgoing_dir, root }
    }

    fn from_outgoing_dir(outgoing_dir: fio::DirectoryProxy) -> Self {
        Self::from_outgoing_dir_flags(outgoing_dir, fio::PERM_READABLE | fio::PERM_WRITABLE)
    }

    async fn lock_or_unmount(self) {
        let _ = self.root.close().await;
        let admin = connect_to_protocol_at_dir_svc::<AdminMarker>(&self.outgoing_dir)
            .expect("connect volume Admin failed");
        admin.shutdown().await.expect("volume Admin.Shutdown failed");
    }
}

// Runs `VmoBackedServer` on an isolated thread + executor so synchronous layer-pager faults
// cannot starve the block driver when pager-backed layer files are in use.
struct DedicatedBlockServer {
    tx: mpsc::UnboundedSender<ServerEnd<BlockMarker>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DedicatedBlockServer {
    fn from_vmo(vmo: zx::Vmo) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<ServerEnd<BlockMarker>>();
        let join = std::thread::spawn(move || {
            fasync::LocalExecutor::default().run_singlethreaded(async move {
                let server = Arc::new(
                    VmoBackedServer::from_vmo(BLOCK_SIZE, vmo).expect("VmoBackedServer failed"),
                );
                let scope = fasync::Scope::new();
                while let Some(server_end) = rx.next().await {
                    let server_clone = server.clone();
                    scope.spawn(async move {
                        let _ = server_clone.serve(server_end.into_stream()).await;
                    });
                }
                scope.cancel().await;
            });
        });
        Self { tx, join: Some(join) }
    }

    fn connect(&self) -> ClientEnd<BlockMarker> {
        let (client, server_end) = create_endpoints::<BlockMarker>();
        self.tx.unbounded_send(server_end).expect("block server thread stopped");
        client
    }

    async fn stop(mut self) {
        self.tx.close_channel();
        if let Some(join) = self.join.take() {
            fasync::unblock(move || join.join().expect("block server thread panicked")).await;
        }
    }
}

impl Drop for DedicatedBlockServer {
    fn drop(&mut self) {
        self.tx.close_channel();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct FidlFsHarness {
    vmo: zx::Vmo,
    export_dir: fio::DirectoryProxy,
    lifecycle: fidl_fuchsia_process_lifecycle::LifecycleProxy,
    component_task: fasync::Task<()>,
    crypt: CryptHarness,
    block_server: DedicatedBlockServer,
}

impl FidlFsHarness {
    async fn format_and_start(blocks: u64) -> Self {
        let vmo = zx::Vmo::create(blocks * u64::from(BLOCK_SIZE)).expect("Vmo::create failed");
        let harness = Self::from_vmo(vmo);
        harness.format().await;
        harness.start(StartOptions::default()).await.expect("initial Start failed");
        harness
    }

    fn from_vmo(vmo: zx::Vmo) -> Self {
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate VMO failed");
        let block_server = DedicatedBlockServer::from_vmo(vmo_dup);
        let (export_dir, server_end) = create_proxy::<fio::DirectoryMarker>();
        let (lifecycle, lifecycle_server) =
            create_proxy::<fidl_fuchsia_process_lifecycle::LifecycleMarker>();
        let component_task = fasync::Task::spawn(async move {
            Component::new()
                .run(server_end.into_channel(), Some(lifecycle_server.into_channel()))
                .await
                .expect("Component::run failed");
        });
        Self {
            vmo,
            export_dir,
            lifecycle,
            component_task,
            crypt: CryptHarness::new(),
            block_server,
        }
    }

    async fn format(&self) {
        let startup = connect_to_protocol_at_dir_svc::<StartupMarker>(&self.export_dir)
            .expect("connect Startup failed");
        startup
            .format(self.block_server.connect(), &FormatOptions::default())
            .await
            .expect("Format FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("Format failed");
    }

    async fn start(&self, options: StartOptions) -> Result<(), Status> {
        let startup = connect_to_protocol_at_dir_svc::<StartupMarker>(&self.export_dir)
            .expect("connect Startup failed");
        startup
            .start(self.block_server.connect(), &options)
            .await
            .expect("Start FIDL failed")
            .map_err(Status::err_from_raw)
    }

    async fn check_fs(&self) {
        let startup = connect_to_protocol_at_dir_svc::<StartupMarker>(&self.export_dir)
            .expect("connect Startup failed");
        startup
            .check(self.block_server.connect(), CheckOptions::default())
            .await
            .expect("Startup.Check FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("Startup.Check failed");
    }

    async fn check_volume(&self, name: &str, encrypted: bool) {
        let path = format!("volumes/{name}");
        let volume = connect_to_named_protocol_at_dir_root::<VolumeMarker>(&self.export_dir, &path)
            .expect("connect Volume protocol failed");
        let options = CheckOptions {
            crypt: encrypted.then(|| self.crypt.connect()),
            ..CheckOptions::default()
        };
        volume
            .check(options)
            .await
            .expect("Volume.Check FIDL failed")
            .map_err(Status::err_from_raw)
            .unwrap_or_else(|e| panic!("Volume.Check({name}) failed: {e:?}"));
    }

    async fn create_volume(&self, name: &str, encrypted: bool) -> Result<MountedVolume, Status> {
        let volumes = connect_to_protocol_at_dir_svc::<VolumesMarker>(&self.export_dir)
            .expect("connect Volumes failed");
        let (outgoing_dir, server_end) = create_proxy::<fio::DirectoryMarker>();
        let mount_options = MountOptions {
            crypt: encrypted.then(|| self.crypt.connect()),
            ..MountOptions::default()
        };
        volumes
            .create(name, server_end, CreateOptions::default(), mount_options)
            .await
            .expect("Volumes.Create FIDL failed")
            .map_err(Status::err_from_raw)?;
        Ok(MountedVolume::from_outgoing_dir(outgoing_dir))
    }

    async fn mount_volume_with_flags(
        &self,
        name: &str,
        encrypted: bool,
        flags: fio::Flags,
    ) -> Result<MountedVolume, Status> {
        let path = format!("volumes/{name}");
        let volume = connect_to_named_protocol_at_dir_root::<VolumeMarker>(&self.export_dir, &path)
            .expect("connect Volume protocol failed");
        let (outgoing_dir, server_end) = create_proxy::<fio::DirectoryMarker>();
        let options = MountOptions {
            crypt: encrypted.then(|| self.crypt.connect()),
            ..MountOptions::default()
        };
        volume
            .mount(server_end, options)
            .await
            .expect("Volume.Mount FIDL failed")
            .map_err(Status::err_from_raw)?;
        Ok(MountedVolume::from_outgoing_dir_flags(outgoing_dir, flags))
    }

    async fn mount_volume(&self, name: &str, encrypted: bool) -> Result<MountedVolume, Status> {
        self.mount_volume_with_flags(name, encrypted, fio::PERM_READABLE | fio::PERM_WRITABLE).await
    }

    async fn mount_volume_read_only(
        &self,
        name: &str,
        encrypted: bool,
    ) -> Result<MountedVolume, Status> {
        self.mount_volume_with_flags(name, encrypted, fio::PERM_READABLE).await
    }

    async fn remove_volume(&self, name: &str) -> Result<(), Status> {
        let volumes = connect_to_protocol_at_dir_svc::<VolumesMarker>(&self.export_dir)
            .expect("connect Volumes failed");
        volumes
            .remove(name)
            .await
            .expect("Volumes.Remove FIDL failed")
            .map_err(Status::err_from_raw)
    }

    async fn shutdown_fs(&self) {
        let admin = connect_to_protocol_at_dir_svc::<AdminMarker>(&self.export_dir)
            .expect("connect Admin failed");
        admin.shutdown().await.expect("Admin.Shutdown failed");
    }

    fn snapshot_vmo(&self) -> zx::Vmo {
        let size = self.vmo.get_size().expect("get_size failed");
        self.vmo.create_child(zx::VmoChildOptions::SNAPSHOT, 0, size).expect("VMO snapshot failed")
    }

    async fn stop(self) -> zx::Vmo {
        self.shutdown_fs().await;
        drop(self.export_dir);
        let _ = self.lifecycle.stop();
        let ch = self.lifecycle.into_channel().expect("into_channel failed");
        let _ = fasync::OnSignals::new(&ch, zx::Signals::CHANNEL_PEER_CLOSED).await;
        drop(ch);
        self.component_task.await;
        self.block_server.stop().await;
        self.vmo
    }
}

async fn open_file(
    dir: &fio::DirectoryProxy,
    name: &str,
    flags: fio::Flags,
) -> Result<fio::FileProxy, Status> {
    let (proxy, server_end) = create_proxy::<fio::FileMarker>();
    dir.open(
        name,
        flags | fio::Flags::PROTOCOL_FILE,
        &fio::Options::default(),
        server_end.into_channel(),
    )
    .map_err(|_| Status::PEER_CLOSED)?;
    // Query forces the open result (or channel epitaph) to resolve before returning.
    match proxy.query().await {
        Ok(_) => Ok(proxy),
        Err(fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(status)),
            ..
        }) => Err(status),
        Err(fidl::Error::ClientChannelClosed { .. }) => Err(Status::PEER_CLOSED),
        Err(e) => panic!("unexpected FIDL error on open({name}): {e:?}"),
    }
}

async fn open_rw_file(
    dir: &fio::DirectoryProxy,
    name: &str,
    flags: fio::Flags,
) -> Result<fio::FileProxy, Status> {
    open_file(dir, name, flags | fio::PERM_READABLE | fio::PERM_WRITABLE).await
}

async fn open_ro_file(dir: &fio::DirectoryProxy, name: &str) -> Result<fio::FileProxy, Status> {
    open_file(dir, name, fio::PERM_READABLE).await
}

async fn create_rw_file(dir: &fio::DirectoryProxy, name: &str) -> Result<fio::FileProxy, Status> {
    open_rw_file(dir, name, fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::FLAG_MUST_CREATE).await
}

async fn sync_file(file: &fio::FileProxy) -> Result<(), Status> {
    file.sync().await.expect("File.Sync FIDL failed").map_err(Status::err_from_raw)
}

async fn close_file(file: fio::FileProxy) {
    let _ = file.close().await;
}

fn expect_ok_or_no_space(res: Result<(), Status>, ctx: &str) {
    match res {
        Ok(()) | Err(Status::NO_SPACE) => {}
        Err(e) => panic!("{ctx} unexpected error: {e:?}"),
    }
}

async fn read_block(file: &fio::FileProxy, offset: u64) -> Vec<u8> {
    file.read_at(u64::from(BLOCK_SIZE), offset)
        .await
        .expect("File.ReadAt FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("read_at failed")
}

async fn write_all(file: &fio::FileProxy, mut data: &[u8]) -> Result<(), Status> {
    while !data.is_empty() {
        let chunk_len = data.len().min(fio::MAX_BUF as usize);
        let written = file
            .write(&data[..chunk_len])
            .await
            .expect("File.Write FIDL failed")
            .map_err(Status::err_from_raw)? as usize;
        assert!(written > 0, "zero-byte write progress");
        data = &data[written..];
    }
    Ok(())
}

async fn write_at_all(
    file: &fio::FileProxy,
    mut offset: u64,
    mut data: &[u8],
) -> Result<(), Status> {
    while !data.is_empty() {
        let chunk_len = data.len().min(fio::MAX_BUF as usize);
        let written = file
            .write_at(&data[..chunk_len], offset)
            .await
            .expect("File.WriteAt FIDL failed")
            .map_err(Status::err_from_raw)? as usize;
        assert!(written > 0, "zero-byte write_at progress");
        offset += written as u64;
        data = &data[written..];
    }
    Ok(())
}

async fn unlink_checked(dir: &fio::DirectoryProxy, name: &str) {
    dir.unlink(name, &fio::UnlinkOptions::default())
        .await
        .expect("Directory.Unlink FIDL failed")
        .map_err(Status::err_from_raw)
        .unwrap_or_else(|e| panic!("unlink({name}) failed: {e:?}"));
}

async fn rename_entry(
    src_dir: &fio::DirectoryProxy,
    src_name: &str,
    dst_dir: &fio::DirectoryProxy,
    dst_name: &str,
) -> Result<(), Status> {
    let token = dst_dir
        .get_token()
        .await
        .expect("Directory.GetToken FIDL failed")
        .map_err(Status::err_from_raw)?;
    src_dir
        .rename(src_name, token, dst_name)
        .await
        .expect("Directory.Rename FIDL failed")
        .map_err(Status::err_from_raw)
}

/// Fills `dir` via `fuchsia.io` until writes and 4 KiB xattr plugs all hit `ZX_ERR_NO_SPACE`,
/// returning the created filler filenames.
async fn fill_to_enospc(dir: &fio::DirectoryProxy, prefix: &str) -> Vec<String> {
    let mut names = Vec::new();
    let big = vec![0xAAu8; 65_536];
    let small = vec![0xBBu8; BLOCK_SIZE as usize];

    for idx in 0..64 {
        let name = format!("{prefix}_{idx}");
        let file = match create_rw_file(dir, &name).await {
            Ok(f) => f,
            Err(Status::NO_SPACE) => break,
            Err(e) => panic!("create({name}) hit unexpected error: {e:?}"),
        };
        names.push(name);

        let mut written_since_sync = 0usize;
        loop {
            match write_all(&file, &big).await {
                Ok(()) => {
                    written_since_sync += big.len();
                    if written_since_sync >= 262_144 {
                        sync_file(&file).await.expect("periodic sync failed");
                        written_since_sync = 0;
                    }
                }
                Err(Status::NO_SPACE) => break,
                Err(e) => panic!("64 KiB write hit unexpected error: {e:?}"),
            }
        }
        // Flushing releases per-batch page-cache metadata reservations so 4 KiB writes can proceed.
        sync_file(&file).await.expect("sync after 64 KiB writes failed");

        loop {
            match write_all(&file, &small).await {
                Ok(()) => sync_file(&file).await.expect("sync after 4 KiB write failed"),
                Err(Status::NO_SPACE) => break,
                Err(e) => panic!("4 KiB write hit unexpected error: {e:?}"),
            }
        }
        sync_file(&file).await.expect("sync after 4 KiB loop failed");

        // Plug any remaining single-block gaps that cannot fit a paged write's batch reservation.
        for plug in 0..16 {
            let attr = format!("user.plug.{plug}");
            match file
                .set_extended_attribute(
                    attr.as_bytes(),
                    fio::ExtendedAttributeValue::Bytes(vec![0xCC; BLOCK_SIZE as usize]),
                    fio::SetExtendedAttributeMode::Set,
                )
                .await
                .expect("SetExtendedAttribute FIDL failed")
                .map_err(Status::err_from_raw)
            {
                Ok(()) => {}
                Err(Status::NO_SPACE) => {
                    close_file(file).await;
                    dir.sync()
                        .await
                        .expect("Directory.Sync FIDL failed")
                        .map_err(Status::err_from_raw)
                        .expect("Directory.Sync failed");
                    return names;
                }
                Err(e) => panic!("xattr plug hit unexpected error: {e:?}"),
            }
        }
        close_file(file).await;
    }

    dir.sync()
        .await
        .expect("Directory.Sync FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("Directory.Sync failed");
    names
}

async fn verify_write_succeeds(dir: &fio::DirectoryProxy, name: &str) {
    let payload = vec![0x5Au8; 65_536];
    let file = create_rw_file(dir, name).await.expect("create after freeing space failed");
    write_all(&file, &payload).await.expect("write after freeing space failed");
    sync_file(&file).await.expect("sync after freeing space failed");
    let read_back = file
        .read_at(fio::MAX_BUF, 0)
        .await
        .expect("File.ReadAt FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("read_at failed");
    assert_eq!(read_back, &payload[..fio::MAX_BUF as usize]);
    close_file(file).await;
}

#[fuchsia::test(threads = 4)]
async fn fragmented_overwrite_and_recovery_at_full_disk() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let vol = harness.create_volume("vol", true).await.expect("create_volume failed");

    // Write 4 contiguous 1 MiB files and flush them to disk.
    let chunk64 = vec![0x11u8; 65_536];
    let mut base_files = Vec::new();
    for i in 0..4 {
        let f = create_rw_file(&vol.root, &format!("base_{i}")).await.expect("create base failed");
        for _ in 0..16 {
            write_all(&f, &chunk64).await.expect("initial 1 MiB write failed");
        }
        sync_file(&f).await.expect("initial sync failed");
        base_files.push(f);
    }

    // Overwrite every other 4 KiB block to fragment contiguous extents, then fill to ENOSPC.
    let block4 = vec![0x22u8; BLOCK_SIZE as usize];
    for f in &base_files {
        for blk in (0..256u64).step_by(2) {
            match write_at_all(f, blk * u64::from(BLOCK_SIZE), &block4).await {
                Ok(()) => {}
                Err(Status::NO_SPACE) => break,
                Err(e) => panic!("unexpected overwrite error: {e:?}"),
            }
        }
        if let Err(e) = sync_file(f).await {
            assert_eq!(e, Status::NO_SPACE, "unexpected overwrite sync error: {e:?}");
        }
    }
    let fillers = fill_to_enospc(&vol.root, "fill").await;

    // Verify fragmented extent data integrity on base_2 before cleanup.
    assert_eq!(
        read_block(&base_files[2], u64::from(BLOCK_SIZE)).await,
        vec![0x11u8; BLOCK_SIZE as usize]
    );
    assert_eq!(read_block(&base_files[2], 0).await, block4);

    // At ENOSPC, truncate must succeed and reclaim space.
    base_files[0]
        .resize(0)
        .await
        .expect("Resize FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("resize(0) failed at ENOSPC");
    sync_file(&base_files[0]).await.expect("sync after resize(0) failed at ENOSPC");

    for f in base_files {
        close_file(f).await;
    }

    // Re-fill the space freed by resize(0) so unlink also executes at ENOSPC.
    let refillers = fill_to_enospc(&vol.root, "refill").await;
    unlink_checked(&vol.root, "base_2").await;
    for f in fillers.into_iter().chain(refillers) {
        unlink_checked(&vol.root, &f).await;
    }

    verify_write_succeeds(&vol.root, "recovered").await;
    harness.check_fs().await;
    harness.check_volume("vol", true).await;
    vol.lock_or_unmount().await;
    harness.stop().await;
}

#[fuchsia::test(threads = 4)]
async fn zero_byte_files_and_xattrs_at_full_disk() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let vol = harness.create_volume("vol", true).await.expect("create_volume failed");

    for i in 0..600 {
        let f =
            create_rw_file(&vol.root, &format!("zero_{i:04}")).await.expect("create zero failed");
        close_file(f).await;
    }

    for i in 0..120 {
        let f =
            create_rw_file(&vol.root, &format!("xattr_{i:03}")).await.expect("create xattr failed");
        f.set_extended_attribute(
            b"user.payload",
            fio::ExtendedAttributeValue::Bytes(vec![0x55; BLOCK_SIZE as usize]),
            fio::SetExtendedAttributeMode::Set,
        )
        .await
        .expect("SetExtendedAttribute FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("set_extended_attribute failed");
        close_file(f).await;
    }
    vol.root
        .sync()
        .await
        .expect("Directory.Sync FIDL failed")
        .map_err(Status::err_from_raw)
        .expect("Directory.Sync failed");

    let fillers = fill_to_enospc(&vol.root, "fill").await;

    // Unlink all 600 zero-byte files at ENOSPC (writing tombstones without freeing data blocks),
    // then unlink the files holding out-of-line xattrs and fillers to reclaim space.
    for i in 0..600 {
        unlink_checked(&vol.root, &format!("zero_{i:04}")).await;
    }
    for i in 0..120 {
        unlink_checked(&vol.root, &format!("xattr_{i:03}")).await;
    }
    for f in fillers {
        unlink_checked(&vol.root, &f).await;
    }

    verify_write_succeeds(&vol.root, "recovered").await;
    harness.check_fs().await;
    harness.check_volume("vol", true).await;
    vol.lock_or_unmount().await;
    harness.stop().await;
}

#[fuchsia::test(threads = 4)]
async fn locked_encrypted_volume_spill_at_full_disk() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let vol_a = harness.create_volume("vol_a", true).await.expect("create vol_a failed");
    let vol_b = harness.create_volume("vol_b", true).await.expect("create vol_b failed");
    let vol_c = harness.create_volume("vol_c", true).await.expect("create vol_c failed");

    // Populate and partially delete files in vol_b, then lock it via Admin.Shutdown.
    let block4 = vec![0x77u8; BLOCK_SIZE as usize];
    for i in 0..200 {
        let f = create_rw_file(&vol_b.root, &format!("b_{i:03}")).await.expect("create b failed");
        if i % 3 == 0 {
            write_all(&f, &block4).await.expect("write b failed");
            sync_file(&f).await.expect("sync b failed");
        }
        close_file(f).await;
    }
    for i in 0..80 {
        unlink_checked(&vol_b.root, &format!("b_{i:03}")).await;
    }
    vol_b.lock_or_unmount().await;

    // Fill the filesystem via vol_a and churn vol_c while vol_b remains locked.
    let fillers_a = fill_to_enospc(&vol_a.root, "fa").await;
    for round in 0..20 {
        let name = format!("c_{round}");
        match create_rw_file(&vol_c.root, &name).await {
            Ok(f) => {
                expect_ok_or_no_space(write_all(&f, &block4).await, "vol_c write");
                expect_ok_or_no_space(sync_file(&f).await, "vol_c sync");
                close_file(f).await;
                unlink_checked(&vol_c.root, &name).await;
            }
            Err(Status::NO_SPACE) => {}
            Err(e) => panic!("vol_c create({name}) unexpected error: {e:?}"),
        }
    }

    // Unlock vol_b via Volume.Mount while the disk is still at ENOSPC, then verify surviving and
    // deleted files before draining vol_a.
    let vol_b = harness.mount_volume("vol_b", true).await.expect("unlock vol_b at ENOSPC failed");
    for name in ["b_099", "b_198"] {
        let survivor = open_ro_file(&vol_b.root, name)
            .await
            .unwrap_or_else(|e| panic!("open surviving file {name} in vol_b failed: {e:?}"));
        assert_eq!(read_block(&survivor, 0).await, block4);
        close_file(survivor).await;
    }
    for i in [0, 39, 79] {
        let name = format!("b_{i:03}");
        assert_eq!(
            open_ro_file(&vol_b.root, &name).await.unwrap_err(),
            Status::NOT_FOUND,
            "deleted file {name} unexpectedly exists in vol_b"
        );
    }

    for f in fillers_a {
        unlink_checked(&vol_a.root, &f).await;
    }

    verify_write_succeeds(&vol_b.root, "recovered_b").await;
    harness.check_fs().await;
    for name in ["vol_a", "vol_b", "vol_c"] {
        harness.check_volume(name, true).await;
    }
    vol_a.lock_or_unmount().await;
    vol_b.lock_or_unmount().await;
    vol_c.lock_or_unmount().await;
    harness.stop().await;
}

#[fuchsia::test(threads = 4)]
async fn delete_populated_volume_reclaims_space_at_full_disk() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let seed_chunk = vec![0x66u8; 65_536];
    let mut active: Vec<(String, MountedVolume)> = Vec::new();
    for i in 0..3 {
        let name = format!("v_{i}");
        let vol = harness.create_volume(&name, true).await.expect("initial create_volume failed");
        if i < 2 {
            // Seed v_0 and v_1 with 2 MiB each so deleting any volume frees real data at ENOSPC.
            let f = create_rw_file(&vol.root, "seed").await.expect("create seed failed");
            for _ in 0..32 {
                write_all(&f, &seed_chunk).await.expect("write seed failed");
            }
            sync_file(&f).await.expect("sync seed failed");
            close_file(f).await;
        }
        active.push((name, vol));
    }

    for cycle in 0..5 {
        {
            let (_, newest) = active.last().unwrap();
            let _ = fill_to_enospc(&newest.root, &format!("c{cycle}")).await;
        }

        // Unmount and remove the oldest volume while the disk is at ENOSPC.
        let (victim_name, victim_vol) = active.remove(0);
        victim_vol.lock_or_unmount().await;
        harness.remove_volume(&victim_name).await.expect("Volumes.Remove failed at ENOSPC");

        // Create a replacement volume in the space reclaimed from the deleted volume.
        let new_name = format!("v_new_{cycle}");
        let vol = harness
            .create_volume(&new_name, true)
            .await
            .unwrap_or_else(|e| panic!("cycle {cycle}: create_volume({new_name}) failed: {e:?}"));
        active.push((new_name, vol));
    }

    // Remove the oldest remaining volume to free space and verify writes recover.
    let (victim_name, victim_vol) = active.remove(0);
    victim_vol.lock_or_unmount().await;
    harness.remove_volume(&victim_name).await.expect("final Volumes.Remove failed");
    verify_write_succeeds(&active.last().unwrap().1.root, "recovered").await;

    harness.check_fs().await;
    for (name, vol) in active {
        harness.check_volume(&name, true).await;
        vol.lock_or_unmount().await;
    }
    harness.stop().await;
}

#[fuchsia::test(threads = 8)]
async fn concurrent_multi_volume_chaos_at_full_disk() {
    let harness = FidlFsHarness::format_and_start(8192).await; // 32 MiB
    let enc1 = harness.create_volume("enc1", true).await.expect("create enc1 failed");
    let enc2 = harness.create_volume("enc2", true).await.expect("create enc2 failed");
    let plain = harness.create_volume("plain", false).await.expect("create plain failed");

    let base_fillers = fill_to_enospc(&enc1.root, "base_fill").await;

    let roots = [Clone::clone(&enc1.root), Clone::clone(&enc2.root), Clone::clone(&plain.root)];
    let mut tasks = Vec::new();
    for tid in 0..8usize {
        let roots = roots.clone();
        tasks.push(fasync::Task::spawn(async move {
            let mut rng = SmallRng::seed_from_u64(0xDEAD_BEEF + tid as u64);
            let mut live: Vec<(usize, String)> = Vec::new();
            let buf = vec![tid as u8; 8192];

            for step in 0..120usize {
                let s_idx = rng.random_range(0..roots.len());
                let dir = &roots[s_idx];
                match rng.random_range(0..11) {
                    0..=2 => {
                        let name = format!("t{tid}_{step}");
                        match create_rw_file(dir, &name).await {
                            Ok(f) => {
                                if rng.random_bool(0.7) {
                                    expect_ok_or_no_space(write_all(&f, &buf).await, "write");
                                    expect_ok_or_no_space(sync_file(&f).await, "sync");
                                }
                                close_file(f).await;
                                live.push((s_idx, name));
                            }
                            Err(Status::NO_SPACE) => {}
                            Err(e) => panic!("create({name}) unexpected error: {e:?}"),
                        }
                    }
                    3..=4 if !live.is_empty() => {
                        let (li, name) = &live[rng.random_range(0..live.len())];
                        let f = open_rw_file(&roots[*li], name, fio::Flags::empty())
                            .await
                            .unwrap_or_else(|e| panic!("open({name}) failed: {e:?}"));
                        let off = rng.random_range(0..4u64) * u64::from(BLOCK_SIZE);
                        expect_ok_or_no_space(
                            write_at_all(&f, off, &buf[..BLOCK_SIZE as usize]).await,
                            "write_at",
                        );
                        expect_ok_or_no_space(sync_file(&f).await, "sync after write_at");
                        close_file(f).await;
                    }
                    5 if !live.is_empty() => {
                        let (li, name) = &live[rng.random_range(0..live.len())];
                        let f = open_rw_file(&roots[*li], name, fio::Flags::empty())
                            .await
                            .unwrap_or_else(|e| panic!("open({name}) failed: {e:?}"));
                        f.resize(0)
                            .await
                            .expect("Resize FIDL failed")
                            .map_err(Status::err_from_raw)
                            .expect("resize(0) must succeed at ENOSPC");
                        sync_file(&f).await.expect("sync after resize(0) must succeed");
                        close_file(f).await;
                    }
                    6..=7 if !live.is_empty() => {
                        let idx = rng.random_range(0..live.len());
                        let (li, name) = live.swap_remove(idx);
                        unlink_checked(&roots[li], &name).await;
                    }
                    8 if !live.is_empty() => {
                        let (li, name) = &live[rng.random_range(0..live.len())];
                        let f = open_rw_file(&roots[*li], name, fio::Flags::empty())
                            .await
                            .unwrap_or_else(|e| panic!("open({name}) failed: {e:?}"));
                        let set_res = f
                            .set_extended_attribute(
                                b"user.x",
                                fio::ExtendedAttributeValue::Bytes(vec![0xAB; BLOCK_SIZE as usize]),
                                fio::SetExtendedAttributeMode::Set,
                            )
                            .await
                            .expect("SetExtendedAttribute FIDL failed")
                            .map_err(Status::err_from_raw);
                        if set_res.is_ok() {
                            let rm_res = f
                                .remove_extended_attribute(b"user.x")
                                .await
                                .expect("RemoveExtendedAttribute FIDL failed")
                                .map_err(Status::err_from_raw);
                            expect_ok_or_no_space(rm_res, "remove_extended_attribute");
                        } else {
                            expect_ok_or_no_space(set_res, "set_extended_attribute");
                        }
                        close_file(f).await;
                    }
                    9 if !live.is_empty() => {
                        let idx = rng.random_range(0..live.len());
                        let (li, old_name) = &live[idx];
                        let new_name = format!("r{tid}_{step}");
                        match rename_entry(&roots[*li], old_name, &roots[*li], &new_name).await {
                            Ok(()) => live[idx].1 = new_name,
                            Err(Status::NO_SPACE) => {}
                            Err(e) => panic!("rename unexpected error: {e:?}"),
                        }
                    }
                    _ => {
                        dir.sync()
                            .await
                            .expect("Directory.Sync FIDL failed")
                            .map_err(Status::err_from_raw)
                            .expect("Directory.Sync must succeed at ENOSPC");
                    }
                }
            }
            live
        }));
    }

    let mut remaining = Vec::new();
    for t in tasks {
        remaining.extend(t.await);
    }
    for (li, name) in remaining {
        unlink_checked(&roots[li], &name).await;
    }
    for f in base_fillers {
        unlink_checked(&enc1.root, &f).await;
    }

    verify_write_succeeds(&enc1.root, "recovered").await;
    harness.check_fs().await;
    harness.check_volume("enc1", true).await;
    harness.check_volume("enc2", true).await;
    harness.check_volume("plain", false).await;
    drop(roots);
    enc1.lock_or_unmount().await;
    enc2.lock_or_unmount().await;
    plain.lock_or_unmount().await;
    harness.stop().await;
}

#[fuchsia::test(threads = 4)]
async fn crash_recovery_from_full_disk_snapshots() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let vol = harness.create_volume("vol", true).await.expect("create_volume failed");

    let sentinel_data = vec![0x42u8; BLOCK_SIZE as usize];
    let sentinel = create_rw_file(&vol.root, "sentinel").await.expect("create sentinel failed");
    write_all(&sentinel, &sentinel_data).await.expect("write sentinel failed");
    sync_file(&sentinel).await.expect("sync sentinel failed");
    close_file(sentinel).await;

    let mut snapshots = Vec::new();
    for round in 0..6 {
        let fillers = fill_to_enospc(&vol.root, &format!("r{round}")).await;
        // On odd rounds, also issue an unsynced overwrite before taking the snapshot so both
        // quiescent and dirty/unflushed full-disk crash states are covered.
        if round % 2 == 1 {
            let dirty = open_rw_file(&vol.root, &fillers[0], fio::Flags::empty())
                .await
                .expect("open filler for dirty write failed");
            expect_ok_or_no_space(
                write_at_all(&dirty, 0, &[0x99u8; BLOCK_SIZE as usize]).await,
                "dirty write_at",
            );
            snapshots.push((round, fillers.clone(), harness.snapshot_vmo()));
            close_file(dirty).await;
        } else {
            snapshots.push((round, fillers.clone(), harness.snapshot_vmo()));
        }
        for f in fillers {
            unlink_checked(&vol.root, &f).await;
        }
    }
    vol.lock_or_unmount().await;
    harness.stop().await;

    for (round, fillers, snap_vmo) in snapshots {
        let recovered = FidlFsHarness::from_vmo(snap_vmo);
        recovered
            .start(StartOptions::default())
            .await
            .unwrap_or_else(|e| panic!("round {round}: RW mount of full snapshot failed: {e:?}"));
        recovered.check_fs().await;
        recovered.check_volume("vol", true).await;

        let vol = recovered
            .mount_volume("vol", true)
            .await
            .unwrap_or_else(|e| panic!("round {round}: unlock vol failed: {e:?}"));
        // Verify synced pre-crash data survived before unlinking fillers.
        let s = open_ro_file(&vol.root, "sentinel")
            .await
            .unwrap_or_else(|e| panic!("round {round}: open sentinel failed: {e:?}"));
        assert_eq!(read_block(&s, 0).await, sentinel_data);
        close_file(s).await;

        for f in &fillers {
            unlink_checked(&vol.root, f).await;
        }
        verify_write_succeeds(&vol.root, "post_crash").await;
        recovered.check_fs().await;
        recovered.check_volume("vol", true).await;
        vol.lock_or_unmount().await;
        recovered.stop().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn repeated_fill_and_drain_on_tiny_8mib_device() {
    let harness = FidlFsHarness::format_and_start(2048).await; // 8 MiB
    let vol = harness.create_volume("tiny", true).await.expect("create_volume failed");

    for round in 0..12 {
        let fillers = fill_to_enospc(&vol.root, &format!("t{round}")).await;
        for f in fillers {
            unlink_checked(&vol.root, &f).await;
        }
        vol.root
            .sync()
            .await
            .expect("Directory.Sync FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("Directory.Sync failed");
    }

    verify_write_succeeds(&vol.root, "recovered").await;
    harness.check_fs().await;
    harness.check_volume("tiny", true).await;
    vol.lock_or_unmount().await;
    harness.stop().await;
}

#[fuchsia::test(threads = 4)]
async fn remount_100_percent_full_filesystem_read_write() {
    let harness = FidlFsHarness::format_and_start(4096).await; // 16 MiB
    let vol = harness.create_volume("vol", true).await.expect("create_volume failed");
    let fillers = fill_to_enospc(&vol.root, "full").await;
    assert!(!fillers.is_empty(), "expected at least one filler file");
    vol.lock_or_unmount().await;
    let vmo = harness.stop().await;

    let remounted = FidlFsHarness::from_vmo(vmo);

    // Offline fsck and a read-only mount must both succeed, confirming the full image is valid.
    remounted.check_fs().await;
    remounted
        .start(StartOptions { read_only: Some(true), ..StartOptions::default() })
        .await
        .expect("read-only Start on 100%-full filesystem failed");
    remounted.check_volume("vol", true).await;
    let ro_vol = remounted
        .mount_volume_read_only("vol", true)
        .await
        .expect("read-only Volume.Mount on 100%-full filesystem failed");
    let ro_file = open_ro_file(&ro_vol.root, &fillers[0])
        .await
        .expect("open pre-existing filler in read-only mode failed");
    assert_eq!(read_block(&ro_file, 0).await.len(), BLOCK_SIZE as usize);
    close_file(ro_file).await;
    assert_eq!(
        create_rw_file(&ro_vol.root, "ro_should_fail").await.unwrap_err(),
        Status::ACCESS_DENIED,
        "creating a file on a read-only full volume must fail"
    );
    ro_vol.lock_or_unmount().await;
    remounted.shutdown_fs().await;

    // Now mount the 100%-full filesystem read-write, delete files, and verify writes recover.
    remounted
        .start(StartOptions::default())
        .await
        .expect("read-write Start on 100%-full filesystem failed");
    let vol = remounted.mount_volume("vol", true).await.expect("unlock vol on full fs failed");
    for f in fillers {
        unlink_checked(&vol.root, &f).await;
    }
    verify_write_succeeds(&vol.root, "recovered").await;
    remounted.check_fs().await;
    remounted.check_volume("vol", true).await;
    vol.lock_or_unmount().await;
    remounted.stop().await;
}
