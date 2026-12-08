// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::remote::parse_casefold_option;
use crate::fs::fuchsia::RemoteFs;
use crate::task::CurrentTask;
use crate::task::container_namespace::{NamespaceNodePurpose, NsMountLease};
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::vfs::fs_args::MountParams;
use crate::vfs::{
    CacheMode, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsStr, RenameContext,
};
use fidl::endpoints::{DiscoverableProtocolMarker, SynchronousProxy, create_sync_proxy};
use fidl_fuchsia_fshost::StarnixVolumeProviderMarker;
use fidl_fuchsia_fxfs::{CryptMarker, DebugMarker};
use fidl_fuchsia_hardware_inlineencryption::DeviceMarker as InlineEncryptionDeviceMarker;
use fidl_fuchsia_io as fio;
use starnix_crypt::CryptService;
use starnix_logging::{Level, log, log_error};
use starnix_uapi::errors::Errno;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::{errno, error, from_status_like_fdio, statfs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use sync_io_client::SyncIo;
use thiserror::Error;

const CRYPT_THREAD_ROLE: &str = "fuchsia.starnix.remotevol.crypt";
// `KEY_FILE_PATH` determines where the volume-wide keys for the Starnix volume will live in the
// container's data storage capability.
const KEY_FILE_PATH: &str = "key_file";

/// Guards a mounted remote volume's exposed directory, ensuring `fuchsia.fs.Admin.Shutdown` is
/// called at most once when explicitly unmounted or dropped on mount failure.
struct MountedVolume {
    exposed_dir_proxy: fio::DirectorySynchronousProxy,
    unmounted: AtomicBool,
}

impl MountedVolume {
    fn new(exposed_dir_proxy: fio::DirectorySynchronousProxy) -> Self {
        Self { exposed_dir_proxy, unmounted: AtomicBool::new(false) }
    }

    fn unmount(&self) {
        if self.unmounted.swap(true, Ordering::AcqRel) {
            return;
        }
        let (proxy, server_end) = create_sync_proxy::<fidl_fuchsia_fs::AdminMarker>();
        if let Err(e) = fdio::service_connect_at(
            self.exposed_dir_proxy.as_channel(),
            &format!("svc/{}", fidl_fuchsia_fs::AdminMarker::PROTOCOL_NAME),
            server_end.into(),
        ) {
            log_error!(e:%; "StarnixVolumeProvider.Unmount failed to connect to fuchsia.fs.Admin");
            return;
        }

        if let Err(e) = proxy.shutdown(zx::MonotonicInstant::INFINITE) {
            log_error!(e:%; "StarnixVolumeProvider.Unmount failed at FIDL layer");
        }
    }
}

impl Drop for MountedVolume {
    fn drop(&mut self) {
        self.unmount();
    }
}

pub struct RemoteVolume<I> {
    remotefs: RemoteFs<I>,
    volume: MountedVolume,
    crypt_service: Arc<CryptService>,
    supports_hw_wrapped_keys: bool,
    _ns_lease: Option<NsMountLease>,
}

impl<I> RemoteVolume<I> {
    pub fn remotefs(&self) -> &RemoteFs<I> {
        &self.remotefs
    }
}

impl<I: SyncIo> FileSystemOps for RemoteVolume<I> {
    fn statfs(&self, fs: &FileSystem, current_task: &CurrentTask) -> Result<statfs, Errno> {
        self.remotefs.statfs(fs, current_task)
    }

    fn name(&self) -> &'static FsStr {
        "remotevol".into()
    }

    fn is_storage_backed(&self) -> bool {
        true
    }

    fn uses_external_node_ids(&self) -> bool {
        self.remotefs.uses_external_node_ids()
    }

    fn has_casefold_support(&self) -> bool {
        self.remotefs.has_casefold_support()
    }

    fn can_cache_negative_dentries(&self) -> bool {
        true
    }

    fn rename(
        &self,
        fs: &FileSystem,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        self.remotefs.rename(fs, current_task, context, old_name, new_name)
    }

    fn sync(&self, fs: &FileSystem, current_task: &CurrentTask) -> Result<(), Errno> {
        self.remotefs.sync(fs, current_task)
    }

    fn manages_timestamps(&self) -> bool {
        self.remotefs.manages_timestamps()
    }

    fn reconfigure(
        &self,
        fs: &FileSystem,
        current_task: &CurrentTask,
        flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<(), Errno> {
        self.remotefs.reconfigure(fs, current_task, flags, params)
    }

    fn unmount(&self) {
        self.volume.unmount();
    }

    fn crypt_service(&self) -> Option<Arc<CryptService>> {
        Some(self.crypt_service.clone())
    }

    fn supports_hw_wrapped_keys(&self) -> bool {
        self.supports_hw_wrapped_keys
    }

    fn drop_caches(&self, _fs: &FileSystem) -> Result<(), Errno> {
        let (proxy, server_end) = create_sync_proxy::<DebugMarker>();
        if let Err(e) = fdio::service_connect_at(
            self.volume.exposed_dir_proxy.as_channel(),
            &format!("svc/{}", DebugMarker::PROTOCOL_NAME),
            server_end.into(),
        ) {
            log_error!(e:%; "RemoteVolume.drop_caches failed to connect to fuchsia.fxfs.Debug");
            return error!(EIO);
        }

        match proxy.clear_caches(zx::MonotonicInstant::INFINITE) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(status)) => {
                let err = from_status_like_fdio!(zx::Status::err_from_raw(status));
                log_error!(err:?; "RemoteVolume.drop_caches failed");
                Err(err)
            }
            Err(e) => {
                log_error!(e:%; "RemoteVolume.drop_caches failed at FIDL layer");
                error!(EIO)
            }
        }
    }
}

// Key file
// ========
//
// Version 1: No longer supported.
// Version 2:
//
//   +-2-+------- 32 -------+------- 32 -------+
//   | V |   metadata key   |     data key     |
//   +---+------------------+------------------+
//
// Version 2 includes a 16 bit version which indicates the version of the key file.  The key
// identifiers used for version 2 key files will use the lblk32 algorithm.

struct VolumeKeys {
    metadata: [u8; 32],
    data: [u8; 32],
}

#[derive(Error, Debug, Eq, PartialEq)]
enum KeyFileError {
    #[error("key file not found")]
    NotFound,
    #[error("failed to read key file")]
    ReadError(#[from] zx::Status),
    #[error("unsupported key file version")]
    UnsupportedVersion,
    #[error("unexpected content")]
    UnexpectedContent,
}

impl VolumeKeys {
    // `KEYS_SIZE` is the size of the two keys (the metadata key, and the data key) stored in the
    // key file.
    const KEYS_SIZE: usize = 64;

    // Includes 2 bytes for the version.
    const FILE_SIZE: usize = 2 + Self::KEYS_SIZE;

    const LATEST_VERSION: u16 = 2;

    /// Returns (keys, did_create).
    fn get_or_create(
        data: &fio::DirectorySynchronousProxy,
        key_path: &str,
    ) -> Result<(Self, bool), Errno> {
        match Self::get(data, key_path) {
            Ok(keys) => Ok((keys, false)),
            Err(KeyFileError::ReadError(status)) => {
                // If there's a read error, we just return the error rather than try and create a
                // key file.  Chances are that if we are unable to read the file, we'll be unable to
                // create the file too.  A missing key file is handled differently.
                Err(from_status_like_fdio!(status))
            }
            Err(e) => {
                log!(
                    if e == KeyFileError::NotFound { Level::Info } else { Level::Warn },
                    "Creating key file at {key_path} (reason={e:?}) which will \
                     cause existing data to be *wiped* if it exists."
                );
                Ok((Self::create(data, key_path)?, true))
            }
        }
    }

    /// Returns None rather than an error if the key file does not exist or is corrupt,
    /// but returns all other errors (e.g. if the connection to `data` is closed).
    fn get(data: &fio::DirectorySynchronousProxy, key_path: &str) -> Result<Self, KeyFileError> {
        match syncio::directory_read_file(data, key_path, zx::MonotonicInstant::INFINITE) {
            Ok(bytes) => {
                if bytes.len() == Self::FILE_SIZE {
                    if u16::from_le_bytes(bytes[0..2].try_into().unwrap()) != Self::LATEST_VERSION {
                        Err(KeyFileError::UnsupportedVersion)
                    } else {
                        Ok(Self {
                            metadata: bytes[2..34].try_into().unwrap(),
                            data: bytes[34..66].try_into().unwrap(),
                        })
                    }
                } else {
                    Err(KeyFileError::UnexpectedContent)
                }
            }
            Err(zx::Status::NOT_FOUND) => {
                // This is expected after an FDR or clean install.
                Err(KeyFileError::NotFound)
            }
            Err(status) => {
                log_error!(status:?; "Failed to read key file");
                Err(status.into())
            }
        }
    }

    /// Creates a new key file at the latest version, with new random metadata and data keys.
    fn create(data: &fio::DirectorySynchronousProxy, key_path: &str) -> Result<Self, Errno> {
        let mut bytes = [0; Self::FILE_SIZE];
        bytes[..2].copy_from_slice(&Self::LATEST_VERSION.to_le_bytes());
        starnix_crypto::cprng_draw(&mut bytes[2..]);
        let tmp_file = syncio::directory_create_tmp_file(
            data,
            fio::PERM_READABLE,
            zx::MonotonicInstant::INFINITE,
        )
        .map_err(|e| {
            let err = from_status_like_fdio!(e);
            log_error!("Failed to create tmp file with error: {:?}", err);
            err
        })?;
        tmp_file
            .write(&bytes, zx::MonotonicInstant::INFINITE)
            .map_err(|e| {
                log_error!("FIDL transport error on File.Write {:?}", e);
                errno!(ENOENT)
            })?
            .map_err(|e| {
                let err = from_status_like_fdio!(zx::Status::err_from_raw(e));
                log_error!("File.Write failed with {:?}", err);
                err
            })?;
        tmp_file
            .sync(zx::MonotonicInstant::INFINITE)
            .map_err(|e| {
                log_error!("FIDL transport error on File.Sync {:?}", e);
                errno!(ENOENT)
            })?
            .map_err(|e| {
                let err = from_status_like_fdio!(zx::Status::err_from_raw(e));
                log_error!("File.Sync failed with {:?}", err);
                err
            })?;
        let token = data
            .get_token(zx::MonotonicInstant::INFINITE)
            .map_err(|e| {
                log_error!("transport error on get_token for the data directory, error: {:?}", e);
                errno!(ENOENT)
            })?
            .map_err(|status| {
                let err = from_status_like_fdio!(zx::Status::err_from_raw(status));
                log_error!("Failed to get_token for the data directory, error: {:?}", err);
                err
            })?;

        tmp_file
            .link_into(
                token,
                key_path,
                &fio::LinkIntoOptions::default(),
                zx::MonotonicInstant::INFINITE,
            )
            .map_err(|e| {
                log_error!("FIDL transport error on File.LinkInto {:?}", e);
                errno!(EIO)
            })?
            .map_err(|e| {
                let err = from_status_like_fdio!(zx::Status::err_from_raw(e));
                log_error!("File.LinkInto failed with {:?}", err);
                err
            })?;
        Ok(Self {
            metadata: bytes[2..34].try_into().unwrap(),
            data: bytes[34..].try_into().unwrap(),
        })
    }
}

pub fn new_remote_vol(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    let kernel = current_task.kernel();
    if kernel.features.remotevol_in_process {
        // TODO(https://fxbug.dev/570047887): In process volume implementation is in progress.
        log_error!("TODO(b/570047887): remotevol_in_process is not yet implemented");
        return Err(errno!(ENOTSUP));
    }
    parse_casefold_option(&options)?;
    // TODO(https://fxbug.dev/460156877): Starnix cannot handle multiple volumes.
    let volume_provider = current_task
        .kernel()
        .connect_to_protocol_at_container_svc::<StarnixVolumeProviderMarker>()
        .map_err(|_| errno!(ENOENT))?
        .into_sync_proxy();

    // We need one crypt instance for fsck, the other for mounting.
    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    let (crypt2_client_end, crypt2_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();

    let key_location = match options.params.get(FsStr::new(b"keylocation")) {
        Some(path) => str::from_utf8(path.as_bytes()).map_err(|_| errno!(EINVAL))?,
        None => {
            // TODO(https://fxbug.dev/460156877): Starnix cannot handle unencrypted volumes.
            log_error!(
                "TODO(b/460156877): Starnix is unable to mount remote volumes without encryption. \
                Encrypted volumes should specify a keylocation in the mount flags."
            );
            return Err(errno!(EINVAL));
        }
    };

    let open_flags =
        fio::PERM_READABLE | fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_DIRECTORY;
    let (root, subdir, ns_lease) = kernel.open_ns_dir(
        current_task,
        key_location,
        open_flags,
        NamespaceNodePurpose::VolumeKeys,
    )?;

    let open_rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
    let subdir = if subdir.is_empty() { ".".to_string() } else { subdir };
    let key_location_proxy = syncio::directory_open_directory_async(&root, &subdir, open_rights)
        .map_err(|e| errno!(EIO, format!("Failed to open proxy for keylocation: {e}")))?;

    let (keys, created_key_file) = VolumeKeys::get_or_create(&key_location_proxy, KEY_FILE_PATH)?;

    // Attempt to connect to the inline encryption device if mount options specify inline crypt
    let inline_encryption_provider = if options.params.get(FsStr::new(b"inlinecrypt")).is_some() {
        match current_task
            .kernel()
            .connect_to_protocol_at_container_svc::<InlineEncryptionDeviceMarker>()
        {
            Ok(client_end) => Some(client_end.into_sync_proxy()),
            Err(error) => {
                log_error!(error:?; "Error connecting to inline encryption device");
                return Err(error);
            }
        }
    } else {
        None
    };
    let supports_hw_wrapped_keys = inline_encryption_provider.is_some();
    let crypt_service =
        Arc::new(CryptService::new(&keys.metadata, &keys.data, inline_encryption_provider));

    let (exposed_dir_client_end, exposed_dir_server) =
        fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();

    let crypt_service_clone = Arc::clone(&crypt_service);
    let closure = async move |_: &CurrentTask| {
        let (r1, r2) = futures::join!(
            crypt_service_clone.handle_connection(crypt_proxy.into_stream()),
            crypt_service_clone.handle_connection(crypt2_proxy.into_stream())
        );
        match (r1, r2) {
            (Err(e1), Err(e2)) => {
                log_error!("Error while handling Crypt connections: {e1:?}, {e2:?}")
            }
            (Err(e), Ok(())) => log_error!("Error while handling Crypt connection: {e:?}"),
            (Ok(()), Err(e)) => log_error!("Error while handling Crypt2 connection: {e:?}"),
            (Ok(()), Ok(())) => {}
        }
    };
    let req = SpawnRequestBuilder::new()
        .with_debug_name("remote-volume-crypt")
        .with_role(CRYPT_THREAD_ROLE)
        .with_async_closure(closure)
        .build();
    kernel.kthreads.spawner().spawn_from_request(req);

    let mode = if created_key_file {
        fidl_fuchsia_fshost::MountMode::AlwaysCreate
    } else {
        // If fsck fails, return an error.  This might trigger a reboot, which is OK -- the device
        // should eventually land back into recovery mode.
        volume_provider
            .check(crypt2_client_end, zx::MonotonicInstant::INFINITE)
            .map_err(|e| {
                log_error!("FIDL transport error on StarnixVolumeProvider.Check {:?}", e);
                errno!(ENOENT)
            })?
            .map_err(|e| {
                let error = from_status_like_fdio!(zx::Status::err_from_raw(e));
                log_error!(
                    error:?;
                    "Volume check failed. The filesystem might be corrupt!");
                error
            })?;
        fidl_fuchsia_fshost::MountMode::MaybeCreate
    };
    let guid = volume_provider
        .mount(crypt_client_end, mode, exposed_dir_server, zx::MonotonicInstant::INFINITE)
        .map_err(|e| {
            log_error!("FIDL transport error on StarnixVolumeProvider.Mount {:?}", e);
            errno!(ENOENT)
        })?
        .map_err(|e| {
            let error = from_status_like_fdio!(zx::Status::err_from_raw(e));
            log_error!(error:?; "StarnixVolumeProvider.Mount failed");
            error
        })?;

    crypt_service.set_uuid(guid);

    let volume = MountedVolume::new(exposed_dir_client_end.into_sync_proxy());

    let root = syncio::directory_open_directory_async(
        &volume.exposed_dir_proxy,
        "root",
        fio::PERM_READABLE | fio::PERM_WRITABLE,
    )
    .map_err(|e| errno!(EIO, format!("Failed to open root: {e}")))?;

    let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;

    let (remotefs, root_node, info, node_id) =
        RemoteFs::new(root.into_channel(), rights, &options, "remotevol")?;

    let use_remote_ids = remotefs.use_remote_ids();
    let remotevol = RemoteVolume {
        remotefs,
        volume,
        crypt_service,
        supports_hw_wrapped_keys,
        _ns_lease: ns_lease,
    };
    let fs =
        FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), remotevol, options)?;

    if use_remote_ids {
        fs.create_root_with_info(node_id, root_node, info);
    } else {
        let root_ino = fs.allocate_ino();
        fs.create_root_with_info(root_ino, root_node, info);
    }

    Ok(fs)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::task::Kernel;
    use crate::task::container_namespace::ContainerNamespace;
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_with_namespace_and_run};
    use crate::vfs::Namespace;
    use crate::vfs::buffers::VecInputBuffer;
    use fidl::endpoints::Proxy;
    use fidl_fuchsia_component_runner as frunner;
    use fidl_fuchsia_fshost::{StarnixVolumeProviderRequest, StarnixVolumeProviderRequestStream};
    use fidl_fuchsia_hardware_inlineencryption::DeviceRequestStream as InlineEncryptionDeviceRequestStream;
    use futures::TryStreamExt;
    use fxfs_testing::TestFixture;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{OnceLock, Weak};

    fn new_test_remote_volume_with_rights(
        current_task: &CurrentTask,
        client: zx::Channel,
        rights: fio::Flags,
    ) -> FileSystemHandle {
        let options = FileSystemOptions::default();
        if !rights.contains(fio::PERM_WRITABLE) {
            options.flags.fetch_or(FileSystemFlags::RDONLY, Ordering::Relaxed);
        }
        let (remotefs, root_node, info, node_id) =
            RemoteFs::new(client, rights, &options, "remotevol").expect("RemoteFs::new failed");
        let remotevol = RemoteVolume {
            remotefs,
            volume: MountedVolume::new(fio::DirectorySynchronousProxy::new(
                zx::Channel::create().0,
            )),
            crypt_service: Arc::new(CryptService::new(&[0; 32], &[1; 32], None)),
            supports_hw_wrapped_keys: false,
            _ns_lease: None,
        };
        let fs = FileSystem::new(current_task.kernel(), CacheMode::Uncached, remotevol, options)
            .expect("FileSystem::new failed");
        fs.create_root_with_info(node_id, root_node, info);
        fs
    }

    fn new_test_remote_volume(current_task: &CurrentTask, client: zx::Channel) -> FileSystemHandle {
        new_test_remote_volume_with_rights(
            current_task,
            client,
            fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_sync_flushes_open_file() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");
        let device = fixture.fs().device();

        let crashed_device = spawn_kernel_and_run(async move |current_task| {
            let fs = new_test_remote_volume(&current_task, client);
            let ns = Namespace::new(fs.clone());
            let file = ns
                .root()
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create_node failed")
                .open(&current_task, OpenFlags::RDWR)
                .expect("open failed");
            file.write(&current_task, &mut VecInputBuffer::new(b"hello")).expect("write failed");

            // Sync without closing or fsyncing the file, then simulate a crash.
            fs.sync(&current_task).expect("sync failed");
            device.snapshot().expect("snapshot failed")
        })
        .await;
        fixture.close().await;

        let fixture = TestFixture::new_with_device(crashed_device).await;
        assert_eq!(
            fuchsia_fs::directory::read_file(fixture.root(), "file")
                .await
                .expect("read_file failed"),
            b"hello"
        );
        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_manages_timestamps() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let fs = new_test_remote_volume(&current_task, client);
            assert!(fs.manages_timestamps());

            let ns = Namespace::new(fs);
            let child = ns
                .root()
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create_node failed");
            let file = child.open(&current_task, OpenFlags::RDWR).expect("open failed");

            let (ctime_before_write, mtime_before_write) = {
                let info = child
                    .entry
                    .node
                    .fetch_and_refresh_info(&current_task)
                    .expect("fetch_and_refresh_info failed");
                (info.time_status_change, info.time_modify)
            };

            let written = file
                .write(&current_task, &mut VecInputBuffer::new(b"hello"))
                .expect("write failed");
            assert_eq!(written, 5);

            // Fxfs manages timestamps for RemoteVolume, so cached node info must remain unchanged
            // until refreshed from the remote filesystem.
            let (ctime_after_write_no_refresh, mtime_after_write_no_refresh) = {
                let info = child.entry.node.info();
                (info.time_status_change, info.time_modify)
            };
            assert_eq!(ctime_after_write_no_refresh, ctime_before_write);
            assert_eq!(mtime_after_write_no_refresh, mtime_before_write);

            let (ctime_after_write_refresh, mtime_after_write_refresh) = {
                let info = child
                    .entry
                    .node
                    .fetch_and_refresh_info(&current_task)
                    .expect("fetch_and_refresh_info failed");
                (info.time_status_change, info.time_modify)
            };
            assert_eq!(ctime_after_write_refresh, mtime_after_write_refresh);
            assert!(ctime_after_write_refresh > ctime_before_write);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_reconfigure_preserves_readonly() {
        let fixture = TestFixture::new().await;
        let (ro_server, ro_client) = zx::Channel::create();
        fixture.root().clone(ro_server.into()).expect("clone failed");
        let (rw_server, rw_client) = zx::Channel::create();
        fixture.root().clone(rw_server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let ro_fs =
                new_test_remote_volume_with_rights(&current_task, ro_client, fio::PERM_READABLE);
            assert_eq!(ro_fs.options.flags.load(Ordering::Relaxed), FileSystemFlags::RDONLY);
            ro_fs
                .reconfigure(&current_task, FileSystemFlags::LAZYTIME, &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(
                ro_fs.options.flags.load(Ordering::Relaxed),
                FileSystemFlags::LAZYTIME | FileSystemFlags::RDONLY
            );

            let rw_fs = new_test_remote_volume(&current_task, rw_client);
            rw_fs
                .reconfigure(&current_task, FileSystemFlags::RDONLY, &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(rw_fs.options.flags.load(Ordering::Relaxed), FileSystemFlags::RDONLY);

            rw_fs
                .reconfigure(&current_task, FileSystemFlags::empty(), &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(rw_fs.options.flags.load(Ordering::Relaxed), FileSystemFlags::empty());
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_new_remote_vol_ns_lease_lifecycle() {
        let fixture = TestFixture::new().await;
        let ns_data = fuchsia_fs::directory::open_directory(
            fixture.root(),
            "ns_data",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
        )
        .await
        .expect("create ns_data");
        let vol_root = fuchsia_fs::directory::open_directory(
            fixture.root(),
            "vol_root",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
        )
        .await
        .expect("create vol_root");

        let kernel_ref: Arc<OnceLock<Weak<Kernel>>> = Arc::new(OnceLock::new());
        let kernel_ref_for_admin = Arc::clone(&kernel_ref);
        let shutdown_count = Arc::new(AtomicUsize::new(0));
        let shutdown_count_for_admin = Arc::clone(&shutdown_count);
        let vol_exposed = vfs::pseudo_directory! {
            "root" => vfs::remote::remote_dir(vol_root),
            "svc" => vfs::pseudo_directory! {
                fidl_fuchsia_fs::AdminMarker::PROTOCOL_NAME => vfs::service::host(
                    move |mut stream: fidl_fuchsia_fs::AdminRequestStream| {
                        let kernel_ref = Arc::clone(&kernel_ref_for_admin);
                        let shutdown_count = Arc::clone(&shutdown_count_for_admin);
                        async move {
                            while let Ok(Some(req)) = stream.try_next().await {
                                match req {
                                    fidl_fuchsia_fs::AdminRequest::Shutdown { responder } => {
                                        let kernel = kernel_ref
                                            .get()
                                            .and_then(Weak::upgrade)
                                            .expect("kernel alive during unmount");
                                        // Volume shutdown (both on unmount and post-mount failure)
                                        // must finish before `_ns_lease` is dropped.
                                        assert_eq!(
                                            kernel
                                                .container_namespace
                                                .acquire_mount_lease("/data/fbe_keys")
                                                .unwrap_err(),
                                            errno!(EBUSY),
                                            "lease must remain held during Admin.Shutdown"
                                        );
                                        shutdown_count.fetch_add(1, Ordering::AcqRel);
                                        let _ = responder.send();
                                    }
                                }
                            }
                        }
                    },
                ),
            },
        };

        let scope = vfs::ExecutionScope::new();
        let fail_mount = Arc::new(AtomicBool::new(true));
        let fail_mount_for_svc = Arc::clone(&fail_mount);
        let scope_for_svc = scope.clone();
        let svc_dir = vfs::pseudo_directory! {
            StarnixVolumeProviderMarker::PROTOCOL_NAME => vfs::service::host(
                move |mut stream: StarnixVolumeProviderRequestStream| {
                    let fail_mount = Arc::clone(&fail_mount_for_svc);
                    let vol_exposed = Arc::clone(&vol_exposed);
                    let scope = scope_for_svc.clone();
                    async move {
                        while let Ok(Some(req)) = stream.try_next().await {
                            match req {
                                StarnixVolumeProviderRequest::Check { responder, .. } => {
                                    let _ = responder.send(Ok(()));
                                }
                                StarnixVolumeProviderRequest::Mount {
                                    exposed_dir,
                                    responder,
                                    ..
                                } => {
                                    if fail_mount.load(Ordering::Acquire) {
                                        let _ = responder.send(Err(zx::Status::IO.into_raw()));
                                    } else {
                                        vfs::directory::serve_on(
                                            Arc::clone(&vol_exposed),
                                            fio::PERM_READABLE | fio::PERM_WRITABLE,
                                            scope.clone(),
                                            exposed_dir,
                                        );
                                        let _ = responder.send(Ok(&[0u8; 16]));
                                    }
                                }
                                StarnixVolumeProviderRequest::MountRemote { responder, .. } => {
                                    let _ =
                                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                }
                            }
                        }
                    }
                },
            ),
            InlineEncryptionDeviceMarker::PROTOCOL_NAME => vfs::service::host(
                |mut stream: InlineEncryptionDeviceRequestStream| async move {
                    while let Ok(Some(_)) = stream.try_next().await {}
                },
            ),
        };
        let svc_proxy = vfs::directory::serve_read_only(svc_dir, scope.clone());

        let container_namespace = ContainerNamespace::from(vec![
            frunner::ComponentNamespaceEntry {
                path: Some("/svc".to_string()),
                directory: Some(svc_proxy.into_client_end().expect("svc client_end")),
                ..Default::default()
            },
            frunner::ComponentNamespaceEntry {
                path: Some("/data".to_string()),
                directory: Some(ns_data.into_client_end().expect("data client_end")),
                ..Default::default()
            },
        ]);

        let mount_options = |params: &[u8]| FileSystemOptions {
            params: MountParams::parse(params.into()).expect("parse mount params"),
            ..Default::default()
        };

        let shutdown_count_for_test = Arc::clone(&shutdown_count);
        spawn_kernel_with_namespace_and_run(container_namespace, async move |current_task| {
            kernel_ref.set(Arc::downgrade(current_task.kernel())).expect("set kernel");

            // Failing in `StarnixVolumeProvider.Mount` after `open_ns_dir()` must release the
            // acquired `/data/fbe_keys` lease so a subsequent mount can proceed.
            assert_eq!(
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                    .unwrap_err(),
                errno!(EIO),
                "expected EIO from failing StarnixVolumeProvider.Mount"
            );
            assert_eq!(shutdown_count_for_test.load(Ordering::Acquire), 0);

            // Mounting succeeds once the provider succeeds, and holds the exclusive lease for the
            // lifetime of the returned `FileSystem`.
            fail_mount.store(false, Ordering::Release);
            let fs =
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys,casefold"))
                    .expect("mount should succeed after failed mount released lease");
            assert!(!fs.supports_hw_wrapped_keys());
            assert_eq!(
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                    .unwrap_err(),
                errno!(EBUSY)
            );
            fs.root().set_casefold(current_task, true).expect("enable casefold on volume root");

            // Dropping the `FileSystem` shuts down the volume once while holding the lease, then
            // releases the lease so the volume can be mounted again.
            drop(fs);
            assert_eq!(shutdown_count_for_test.load(Ordering::Acquire), 1);

            // Failing in `RemoteFs::new` after `StarnixVolumeProvider.Mount` succeeds must shut
            // down the mounted volume while still holding the lease, then release the lease.
            assert_eq!(
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                    .unwrap_err(),
                errno!(EUCLEAN),
                "expected EUCLEAN mounting casefolded volume root without casefold"
            );
            assert_eq!(shutdown_count_for_test.load(Ordering::Acquire), 2);

            let remounted =
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys,casefold"))
                    .expect("remount should succeed after post-mount failure released lease");
            assert!(!remounted.supports_hw_wrapped_keys());
            drop(remounted);
            assert_eq!(shutdown_count_for_test.load(Ordering::Acquire), 3);

            let inlinecrypt_fs = new_remote_vol(
                current_task,
                mount_options(b"keylocation=/data/fbe_keys,casefold,inlinecrypt"),
            )
            .expect("inlinecrypt mount should succeed");
            assert!(inlinecrypt_fs.supports_hw_wrapped_keys());
        })
        .await;

        assert_eq!(shutdown_count.load(Ordering::Acquire), 4);
        scope.shutdown();
        scope.wait().await;
        fixture.close().await;
    }
}
