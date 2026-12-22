// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::remote::{parse_casefold_option, parse_uncached_option, reject_attr_overrides};
use crate::fs::fuchsia::RemoteFs;
use crate::task::container_namespace::{NamespaceNodePurpose, NsMountLease};
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::{
    CacheMode, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsStr,
    RenameContext, TimestampPolicy,
};
use fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker, SynchronousProxy, create_sync_proxy};
use fidl_fuchsia_fshost::{
    MountMode, StarnixVolumeProviderMarker, StarnixVolumeProviderSynchronousProxy,
};
use fidl_fuchsia_fxfs::{CryptMarker, DebugMarker, RemoteVolumeMarker};
use fidl_fuchsia_hardware_inlineencryption::DeviceMarker as InlineEncryptionDeviceMarker;
use fidl_fuchsia_io as fio;
use fs_args::MountParams;
use starnix_crypt::CryptService;
use starnix_logging::{log_error, log_info, track_stub};
use starnix_sync::{FuchsiaRemoteVolumeLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::{errno, error, from_status_like_fdio, statfs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use sync_io_client::{RemoteIo, SyncIo};
use thiserror::Error;

const CRYPT_THREAD_ROLE: &str = "fuchsia.starnix.remotevol.crypt";
// `KEY_FILE_PATH` determines where the volume-wide keys for the Starnix volume will live in the
// container's data storage capability.
const KEY_FILE_PATH: &str = "key_file";

enum RemoteVolumeBackend {
    /// Mounted with `StarnixVolumeProvider.Mount`. Fxfs serves the volume over fuchsia.io, and
    /// the proxy is the volume's exposed directory.
    Fidl(fio::DirectorySynchronousProxy),
    /// Mounted with `StarnixVolumeProvider.MountRemote` and read in-process. `unmount` takes the
    /// `Volume` and calls `Volume::close` to flush and unmount the volume synchronously in Fxfs.
    InProcess { volume: LockDepMutex<Option<remote_volume::Volume>, FuchsiaRemoteVolumeLock> },
}

/// Guards a mounted remote volume's backend, ensuring it is shut down at most once when explicitly
/// unmounted or dropped on mount failure, while keeping any namespace mount lease alive until
/// shutdown finishes.
struct MountedVolume {
    backend: RemoteVolumeBackend,
    unmounted: AtomicBool,
    // `Drop::drop` runs `self.unmount()` before Rust drops fields, so the namespace mount lease
    // stays alive until unmount completes.
    _ns_lease: Option<Arc<NsMountLease>>,
}

impl MountedVolume {
    fn new(backend: RemoteVolumeBackend, ns_lease: Option<Arc<NsMountLease>>) -> Self {
        Self { backend, unmounted: AtomicBool::new(false), _ns_lease: ns_lease }
    }

    fn unmount(&self) {
        if self.unmounted.swap(true, Ordering::AcqRel) {
            return;
        }
        match &self.backend {
            RemoteVolumeBackend::Fidl(exposed_dir_proxy) => {
                let (proxy, server_end) = create_sync_proxy::<fidl_fuchsia_fs::AdminMarker>();
                if let Err(e) = fdio::service_connect_at(
                    exposed_dir_proxy.as_channel(),
                    &format!("svc/{}", fidl_fuchsia_fs::AdminMarker::PROTOCOL_NAME),
                    server_end.into(),
                ) {
                    log_error!(
                        e:%;
                        "StarnixVolumeProvider.Unmount failed to connect to fuchsia.fs.Admin"
                    );
                    return;
                }

                if let Err(e) = proxy.shutdown(zx::MonotonicInstant::INFINITE) {
                    log_error!(e:%; "StarnixVolumeProvider.Unmount failed at FIDL layer");
                }
            }
            RemoteVolumeBackend::InProcess { volume } => {
                let volume = volume.lock().take();
                if let Some(volume) = volume {
                    if let Err(e) = volume.close() {
                        log_error!(e:%; "RemoteVolume.Close failed");
                    }
                }
            }
        }
    }
}

impl Drop for MountedVolume {
    fn drop(&mut self) {
        self.unmount();
    }
}

struct RemoteVolumeMount {
    crypt_service: Arc<CryptService>,
    supports_hw_wrapped_keys: bool,
    options: FileSystemOptions,
    cache_mode: CacheMode,
}

pub struct RemoteVolume<I> {
    remotefs: RemoteFs<I>,
    volume: MountedVolume,
    crypt_service: Arc<CryptService>,
    supports_hw_wrapped_keys: bool,
}

impl<I> RemoteVolume<I> {
    pub fn remotefs(&self) -> &RemoteFs<I> {
        &self.remotefs
    }
}

impl<I: SyncIo> RemoteVolume<I> {
    /// Creates a `remotevol` file system whose root is `root_io`.
    ///
    /// If `root_rights` does not allow writes, the file system is mounted read-only so the VFS
    /// rejects writes with `EROFS` before they reach `root_io`.
    fn new_fs(
        kernel: &Kernel,
        root_io: I,
        root_rights: fio::Flags,
        volume: MountedVolume,
        mut mount: RemoteVolumeMount,
    ) -> Result<FileSystemHandle, Errno> {
        let (remotefs, root_node, info, node_id) =
            RemoteFs::new_with_io(root_io, root_rights, &mount.options, "remotevol")?;

        if !root_rights.contains(fio::PERM_WRITABLE) {
            mount.options.flags |= FileSystemFlags::RDONLY;
        }

        let use_remote_ids = remotefs.use_remote_ids();
        let remotevol = RemoteVolume {
            remotefs,
            volume,
            crypt_service: mount.crypt_service,
            supports_hw_wrapped_keys: mount.supports_hw_wrapped_keys,
        };
        let fs = FileSystem::new(kernel, mount.cache_mode, remotevol, mount.options)?;

        if use_remote_ids {
            fs.create_root_with_info(node_id, root_node, info);
        } else {
            let root_ino = fs.allocate_ino();
            fs.create_root_with_info(root_ino, root_node, info);
        }

        Ok(fs)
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

    fn supports_posix_acl(&self) -> bool {
        // NOTE(https://fxbug.dev/570053552): In-process volumes lack writes and out-of-line
        // (> 256B) xattr reads, failing closed with `EROFS`/`ENOTSUP` until fixed.
        self.remotefs.supports_posix_acl()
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

    fn timestamp_policy(&self) -> TimestampPolicy {
        self.remotefs.timestamp_policy()
    }

    fn reconfigure(
        &self,
        current_task: &CurrentTask,
        flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        self.remotefs.reconfigure(current_task, flags, params)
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
        let RemoteVolumeBackend::Fidl(exposed_dir_proxy) = &self.volume.backend else {
            track_stub!(TODO("https://fxbug.dev/570053552"), "remotevol in-process drop_caches");
            return Ok(());
        };
        let (proxy, server_end) = create_sync_proxy::<DebugMarker>();
        if let Err(e) = fdio::service_connect_at(
            exposed_dir_proxy.as_channel(),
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

    /// Returns `(keys, did_create)`.
    ///
    /// Creates a new key file only when the file is missing (`KeyFileError::NotFound`). Fails
    /// closed with `EIO` on corrupt or unsupported key files rather than recreating them and
    /// wiping existing volume data.
    fn get_or_create(
        data: &fio::DirectorySynchronousProxy,
        key_path: &str,
    ) -> Result<(Self, bool), Errno> {
        match Self::get(data, key_path) {
            Ok(keys) => Ok((keys, false)),
            Err(KeyFileError::NotFound) => {
                log_info!("Creating key file at {key_path}");
                Ok((Self::create(data, key_path)?, true))
            }
            Err(KeyFileError::ReadError(status)) => {
                // If there's a read error, return the error rather than trying to create a key
                // file.
                Err(from_status_like_fdio!(status))
            }
            Err(error @ (KeyFileError::UnsupportedVersion | KeyFileError::UnexpectedContent)) => {
                log_error!(
                    error:?;
                    "Refusing to recreate corrupt or unsupported key file at {key_path}"
                );
                error!(EIO)
            }
        }
    }

    /// Removes a newly created key file when mounting fails after creation, so a failed boot does
    /// not leave an orphaned random key file behind.
    fn remove(data: &fio::DirectorySynchronousProxy, key_path: &str) {
        match data.unlink(key_path, &fio::UnlinkOptions::default(), zx::MonotonicInstant::INFINITE)
        {
            Ok(Ok(())) => {}
            Ok(Err(status)) => {
                log_error!(
                    status:? = zx::Status::err_from_raw(status);
                    "Failed to remove newly created key file at {key_path}"
                );
            }
            Err(error) => {
                log_error!(
                    error:?;
                    "FIDL transport error removing newly created key file at {key_path}"
                );
            }
        }
    }

    /// Reads and validates the key file at `key_path`.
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
    parse_casefold_option(&options)?;
    reject_attr_overrides(&options)?;
    if parse_uncached_option(&options)? {
        return error!(EINVAL);
    }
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

    // Attempt to connect to the inline encryption device before creating a key file so a failure
    // here does not leave an orphaned key file behind.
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

    let (keys, created_key_file) = VolumeKeys::get_or_create(&key_location_proxy, KEY_FILE_PATH)?;
    let crypt_service =
        Arc::new(CryptService::new(&keys.metadata, &keys.data, inline_encryption_provider));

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
        MountMode::AlwaysCreate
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
        MountMode::MaybeCreate
    };

    let mount = RemoteVolumeMount {
        crypt_service,
        supports_hw_wrapped_keys,
        options,
        cache_mode: CacheMode::Cached(kernel.fs_cache_config()),
    };

    // Keep a clone of `ns_lease` until after any newly created key file is removed on failure.
    let ns_lease = ns_lease.map(Arc::new);
    let ns_lease_keepalive = ns_lease.clone();
    let result = if kernel.features.remotevol_in_process {
        mount_in_process(kernel, &volume_provider, crypt_client_end, mode, ns_lease, mount)
    } else {
        mount_fidl(kernel, &volume_provider, crypt_client_end, mode, ns_lease, mount)
    };
    if result.is_err() && created_key_file {
        VolumeKeys::remove(&key_location_proxy, KEY_FILE_PATH);
    }
    drop(ns_lease_keepalive);
    result
}

/// Mounts the volume with `StarnixVolumeProvider.Mount`, so Fxfs serves it over fuchsia.io.
fn mount_fidl(
    kernel: &Kernel,
    volume_provider: &StarnixVolumeProviderSynchronousProxy,
    crypt: ClientEnd<CryptMarker>,
    mode: MountMode,
    ns_lease: Option<Arc<NsMountLease>>,
    mount: RemoteVolumeMount,
) -> Result<FileSystemHandle, Errno> {
    let (exposed_dir_client_end, exposed_dir_server) =
        fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
    let guid = volume_provider
        .mount(crypt, mode, exposed_dir_server, zx::MonotonicInstant::INFINITE)
        .map_err(|e| {
            log_error!("FIDL transport error on StarnixVolumeProvider.Mount {:?}", e);
            errno!(ENOENT)
        })?
        .map_err(|e| {
            let error = from_status_like_fdio!(zx::Status::err_from_raw(e));
            log_error!(error:?; "StarnixVolumeProvider.Mount failed");
            error
        })?;

    mount.crypt_service.set_uuid(guid);

    let exposed_dir_proxy = exposed_dir_client_end.into_sync_proxy();
    let root = syncio::directory_open_directory_async(
        &exposed_dir_proxy,
        "root",
        fio::PERM_READABLE | fio::PERM_WRITABLE,
    );
    let volume = MountedVolume::new(RemoteVolumeBackend::Fidl(exposed_dir_proxy), ns_lease);
    let root = root.map_err(|e| errno!(EIO, format!("Failed to open root: {e}")))?;

    let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
    let root_io = RemoteIo::new(fio::NodeSynchronousProxy::new(root.into_channel()));

    RemoteVolume::new_fs(kernel, root_io, rights, volume, mount)
}

/// Mounts the volume with `StarnixVolumeProvider.MountRemote` and reads it in-process.
///
/// The in-process volume is read-only for now, so the file system is mounted read-only.
fn mount_in_process(
    kernel: &Kernel,
    volume_provider: &StarnixVolumeProviderSynchronousProxy,
    crypt: ClientEnd<CryptMarker>,
    mode: MountMode,
    ns_lease: Option<Arc<NsMountLease>>,
    mount: RemoteVolumeMount,
) -> Result<FileSystemHandle, Errno> {
    let (volume_client_end, volume_server) =
        fidl::endpoints::create_endpoints::<RemoteVolumeMarker>();
    let (info, initial_layers, guid) = volume_provider
        .mount_remote(crypt, mode, volume_server, zx::MonotonicInstant::INFINITE)
        .map_err(|e| {
            log_error!("FIDL transport error on StarnixVolumeProvider.MountRemote {:?}", e);
            errno!(ENOENT)
        })?
        .map_err(|e| {
            let error = from_status_like_fdio!(zx::Status::err_from_raw(e));
            log_error!(error:?; "StarnixVolumeProvider.MountRemote failed");
            error
        })?;

    mount.crypt_service.set_uuid(guid);

    // This blocks on reads that Fxfs serves. That's fine here, because Fxfs runs in another
    // process. On error, `Volume::new` closes the remote volume synchronously before returning so
    // it is unmounted before `ns_lease` drops.
    let volume = remote_volume::Volume::new(info, initial_layers, volume_client_end)
        .map_err(|e| errno!(EIO, format!("Failed to open in-process volume: {e:#}")))?;
    let root_io = volume.root();
    let volume = MountedVolume::new(
        RemoteVolumeBackend::InProcess { volume: LockDepMutex::new(Some(volume)) },
        ns_lease,
    );

    RemoteVolume::new_fs(
        kernel,
        root_io,
        // TODO(https://fxbug.dev/570053552): In-process volumes are read-only until client writes
        // are supported.
        fio::PERM_READABLE,
        volume,
        mount,
    )
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::security;
    use crate::task::KernelFeatures;
    use crate::task::container_namespace::ContainerNamespace;
    use crate::testing::{
        spawn_kernel_and_run, spawn_kernel_with_features_and_run,
        spawn_kernel_with_namespace_and_features_and_run, spawn_kernel_with_namespace_and_run,
    };
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::{
        CheckAccessReason, DirectoryMode, FscryptNodePolicy, LookupContext, Namespace,
        NamespaceNode, PosixAcl, PosixAclEntry, PosixAclKind, PosixAclTag, RenameFlags, UnlinkKind,
        WhatToMount, XattrOp,
    };
    use bstr::ByteSlice;
    use fidl::endpoints::Proxy;
    use fidl_fuchsia_component_runner as frunner;
    use fidl_fuchsia_fshost::{StarnixVolumeProviderRequest, StarnixVolumeProviderRequestStream};
    use fidl_fuchsia_fxfs::{LayerSet, RemoteVolumeRequest, VolumeInfo};
    use fidl_fuchsia_hardware_inlineencryption::DeviceRequestStream as InlineEncryptionDeviceRequestStream;
    use futures::TryStreamExt;
    use fxfs_testing::{TestFixture, TestFixtureOptions};
    use starnix_sync::Mutex;
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::{Access, FileMode, mode};
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{OnceLock, Weak};
    use sync_io_client::{
        AllocateMode, Factory, RemoteDirectory, XattrSetMode, zxio_fsverity_descriptor_t,
    };

    fn assert_check_access(
        current_task: &CurrentTask,
        node: &NamespaceNode,
        uid: u32,
        flags: security::PermissionFlags,
        expected: Result<(), Errno>,
    ) {
        let prev_creds = Credentials::clone(&current_task.current_creds());
        current_task.set_creds(Credentials::with_ids(uid, uid));
        let res = node.entry.node.check_access(
            current_task,
            &node.mount,
            flags,
            CheckAccessReason::Access,
            node.entry.as_ref(),
        );
        current_task.set_creds(prev_creds);
        assert_eq!(res, expected);
    }

    fn new_test_remote_volume_with_rights(
        current_task: &CurrentTask,
        client: zx::Channel,
        rights: fio::Flags,
    ) -> FileSystemHandle {
        RemoteVolume::new_fs(
            current_task.kernel(),
            RemoteIo::new(fio::NodeSynchronousProxy::new(client)),
            rights,
            MountedVolume::new(
                RemoteVolumeBackend::Fidl(fio::DirectorySynchronousProxy::new(
                    zx::Channel::create().0,
                )),
                None,
            ),
            RemoteVolumeMount {
                crypt_service: Arc::new(CryptService::new(&[0; 32], &[1; 32], None)),
                supports_hw_wrapped_keys: false,
                options: FileSystemOptions::default(),
                cache_mode: CacheMode::Uncached,
            },
        )
        .expect("RemoteVolume::new_fs failed")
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
    async fn test_timestamp_policy() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let fs = new_test_remote_volume(&current_task, client);
            assert_eq!(fs.timestamp_policy(), TimestampPolicy::FilesystemManaged);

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
            assert_eq!(ro_fs.flags(), FileSystemFlags::RDONLY);
            ro_fs
                .reconfigure(&current_task, FileSystemFlags::LAZYTIME, &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(ro_fs.flags(), FileSystemFlags::LAZYTIME | FileSystemFlags::RDONLY);

            let rw_fs = new_test_remote_volume(&current_task, rw_client);
            rw_fs
                .reconfigure(&current_task, FileSystemFlags::RDONLY, &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(rw_fs.flags(), FileSystemFlags::RDONLY);

            rw_fs
                .reconfigure(&current_task, FileSystemFlags::empty(), &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(rw_fs.flags(), FileSystemFlags::empty());
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_vol_rejects_attr_overrides() {
        spawn_kernel_and_run(async move |current_task| {
            // Reject `uid`/`gid`/`fmode`/`dmode` (including valueless flags) before contacting
            // `StarnixVolumeProvider`, creating keys, running fsck, or mounting.
            for raw in [
                b"uid=1036".as_slice(),
                b"gid=1007",
                b"fmode=0640",
                b"dmode=0750",
                b"uid",
                b"fmode",
            ] {
                let options = FileSystemOptions {
                    flags: FileSystemFlags::RDONLY,
                    params: MountParams::parse(raw.into()).expect("parse params"),
                    ..Default::default()
                };
                assert_eq!(new_remote_vol(&current_task, options).unwrap_err(), errno!(EINVAL));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_vol_rejects_uncached() {
        spawn_kernel_and_run(async move |current_task| {
            // `new_remote_vol` must reject `uncached` and invalid `uncached=<val>` with EINVAL
            // before attempting to contact `StarnixVolumeProvider` or inspect `keylocation`.
            for (flags, bad_param) in [
                (FileSystemFlags::RDONLY, b"uncached".as_slice()),
                (FileSystemFlags::RDONLY, b"uncached=1"),
                (FileSystemFlags::empty(), b"uncached"),
            ] {
                let options = FileSystemOptions {
                    flags,
                    params: MountParams::parse(bad_param.into()).expect("parse params"),
                    ..Default::default()
                };
                assert_eq!(new_remote_vol(&current_task, options).unwrap_err(), errno!(EINVAL));
            }
        })
        .await;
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
        let ns_data_check = clone_sync_dir(&ns_data);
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
            assert_eq!(
                VolumeKeys::get(&ns_data_check, "fbe_keys/key_file").err(),
                Some(KeyFileError::NotFound),
                "failed mount must remove newly created key_file"
            );

            // Mounting succeeds once the provider succeeds, and holds the exclusive lease for the
            // lifetime of the returned `FileSystem`.
            fail_mount.store(false, Ordering::Release);
            let fs =
                new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys,casefold"))
                    .expect("mount should succeed after failed mount released lease");
            assert!(!fs.supports_hw_wrapped_keys());
            let saved_keys = VolumeKeys::get(&ns_data_check, "fbe_keys/key_file")
                .expect("key_file should exist after successful mount");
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
            let preserved_keys = VolumeKeys::get(&ns_data_check, "fbe_keys/key_file")
                .expect("failed remount must preserve existing key_file");
            assert_eq!(
                (preserved_keys.metadata, preserved_keys.data),
                (saved_keys.metadata, saved_keys.data)
            );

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

    #[::fuchsia::test(threads = 2)]
    async fn test_in_process_ns_lease_lifecycle() {
        const VOLUME_NAME: &str = "in_process";
        const MODE_FAIL_MOUNT_REMOTE: u8 = 0;
        const MODE_FAIL_VOLUME_NEW: u8 = 1;
        const MODE_MOUNT_REAL: u8 = 2;

        fn assert_lease_held(kernel_ref: &OnceLock<Weak<Kernel>>, context: &str) {
            let kernel =
                kernel_ref.get().and_then(Weak::upgrade).expect("kernel alive during unmount");
            // Volume teardown (on `Volume::new` failure, post-mount failure, or unmount) must
            // finish before `_ns_lease` is dropped.
            assert_eq!(
                kernel.container_namespace.acquire_mount_lease("/data/fbe_keys").unwrap_err(),
                errno!(EBUSY),
                "lease must remain held during {context}"
            );
        }

        let fixture = TestFixture::new_unencrypted().await;
        let ns_data = fuchsia_fs::directory::open_directory(
            fixture.root(),
            "ns_data",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
        )
        .await
        .expect("create ns_data");

        // Seed a volume with a casefolded root, then unmount it so `mount_remote_volume` can mount
        // it in-process. Mounting without `casefold` then fails with `EUCLEAN` in
        // `RemoteFs::new_with_io` after `Volume::new` succeeds.
        {
            let volumes_directory = fixture.volumes_directory();
            let vol = volumes_directory
                .create_and_mount_volume(VOLUME_NAME, None, false, Default::default())
                .await
                .expect("create_and_mount_volume failed");
            let (exposed_dir, exposed_dir_server) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&vol, exposed_dir_server, false)
                .expect("serve_volume failed");
            let root_dir = fuchsia_fs::directory::open_directory(
                &exposed_dir,
                "root",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .await
            .expect("open root failed");
            root_dir
                .update_attributes(&fio::MutableNodeAttributes {
                    casefold: Some(true),
                    ..Default::default()
                })
                .await
                .expect("update_attributes FIDL failed")
                .map_err(zx::Status::err_from_raw)
                .expect("enable casefold on volume root failed");
            drop(root_dir);
            drop(exposed_dir);

            let store_id = vol.volume().store().store_object_id();
            drop(vol);
            volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");
        }

        let kernel_ref: Arc<OnceLock<Weak<Kernel>>> = Arc::new(OnceLock::new());
        let kernel_ref_for_svc = Arc::clone(&kernel_ref);
        let close_count = Arc::new(AtomicUsize::new(0));
        let close_count_for_svc = Arc::clone(&close_count);
        let mount_mode = Arc::new(AtomicU8::new(MODE_FAIL_MOUNT_REMOTE));
        let mount_mode_for_svc = Arc::clone(&mount_mode);
        let volumes_directory_for_svc = Arc::clone(fixture.volumes_directory());
        let scope = vfs::ExecutionScope::new();
        let scope_for_svc = scope.clone();

        let svc_dir = vfs::pseudo_directory! {
            StarnixVolumeProviderMarker::PROTOCOL_NAME => vfs::service::host(
                move |mut stream: StarnixVolumeProviderRequestStream| {
                    let kernel_ref = Arc::clone(&kernel_ref_for_svc);
                    let close_count = Arc::clone(&close_count_for_svc);
                    let mount_mode = Arc::clone(&mount_mode_for_svc);
                    let volumes_directory = Arc::clone(&volumes_directory_for_svc);
                    let scope = scope_for_svc.clone();
                    async move {
                        while let Ok(Some(req)) = stream.try_next().await {
                            match req {
                                StarnixVolumeProviderRequest::Check { responder, .. } => {
                                    let _ = responder.send(Ok(()));
                                }
                                StarnixVolumeProviderRequest::Mount { responder, .. } => {
                                    let _ =
                                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                }
                                StarnixVolumeProviderRequest::MountRemote {
                                    volume,
                                    responder,
                                    ..
                                } => match mount_mode.load(Ordering::Acquire) {
                                    MODE_FAIL_MOUNT_REMOTE => {
                                        let _ = responder.send(Err(zx::Status::IO.into_raw()));
                                    }
                                    MODE_FAIL_VOLUME_NEW => {
                                        let kernel_ref = Arc::clone(&kernel_ref);
                                        let close_count = Arc::clone(&close_count);
                                        scope.spawn(async move {
                                            let mut stream = volume.into_stream();
                                            while let Ok(Some(req)) = stream.try_next().await {
                                                match req {
                                                    RemoteVolumeRequest::Close { responder } => {
                                                        assert_lease_held(
                                                            &kernel_ref,
                                                            "Volume::new cleanup RemoteVolume.Close",
                                                        );
                                                        close_count.fetch_add(1, Ordering::AcqRel);
                                                        let _ = responder.send(Ok(()));
                                                        break;
                                                    }
                                                    other => panic!(
                                                        "unexpected RemoteVolumeRequest: {other:?}"
                                                    ),
                                                }
                                            }
                                        });
                                        let _ = responder.send(Ok((
                                            VolumeInfo {
                                                block_size: 0,
                                                store_object_id: 1,
                                                root_directory_object_id: 2,
                                                graveyard_directory_object_id: 3,
                                                fifo: zx::Vmo::create(0).unwrap(),
                                                fifo_capacity_slots: 0,
                                            },
                                            LayerSet { sequence: 0, layers: vec![] },
                                            &[0u8; 16],
                                        )));
                                    }
                                    MODE_MOUNT_REAL => {
                                        let (real_proxy, real_server) =
                                            fidl::endpoints::create_proxy::<RemoteVolumeMarker>();
                                        let (info, initial_layers, guid) = volumes_directory
                                            .mount_remote_volume(VOLUME_NAME, None, real_server)
                                            .await
                                            .expect("mount_remote_volume failed");
                                        let remote_vol = volumes_directory
                                            .mounted_remote_volume(info.store_object_id)
                                            .expect("remote volume should be mounted");
                                        let kernel_ref = Arc::clone(&kernel_ref);
                                        let close_count = Arc::clone(&close_count);
                                        scope.spawn(async move {
                                            let mut stream = volume.into_stream();
                                            let mut real_proxy = Some(real_proxy);
                                            let mut remote_vol = Some(remote_vol);
                                            while let Ok(Some(req)) = stream.try_next().await {
                                                match req {
                                                    RemoteVolumeRequest::QueryFilesystem {
                                                        responder,
                                                    } => {
                                                        let res = real_proxy
                                                            .as_ref()
                                                            .expect("real_proxy open")
                                                            .query_filesystem()
                                                            .await
                                                            .expect("QueryFilesystem FIDL failed");
                                                        let _ = responder
                                                            .send(res.as_ref().map_err(|&e| e));
                                                    }
                                                    RemoteVolumeRequest::Close { responder } => {
                                                        assert_lease_held(
                                                            &kernel_ref,
                                                            "RemoteVolume.Close",
                                                        );
                                                        let res = real_proxy
                                                            .take()
                                                            .expect("real_proxy open")
                                                            .close()
                                                            .await
                                                            .expect("Close FIDL failed");
                                                        if let Some(remote_vol) = remote_vol.take()
                                                        {
                                                            remote_vol.wait().await;
                                                        }
                                                        close_count.fetch_add(1, Ordering::AcqRel);
                                                        let _ = responder.send(res);
                                                        break;
                                                    }
                                                    other => panic!(
                                                        "unexpected RemoteVolumeRequest: {other:?}"
                                                    ),
                                                }
                                            }
                                            drop(real_proxy);
                                            if let Some(remote_vol) = remote_vol {
                                                remote_vol.wait().await;
                                            }
                                        });
                                        let _ = responder.send(Ok((info, initial_layers, &guid)));
                                    }
                                    other => panic!("unexpected mount_mode: {other}"),
                                },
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

        let close_count_for_test = Arc::clone(&close_count);
        let features = KernelFeatures { remotevol_in_process: true, ..Default::default() };
        spawn_kernel_with_namespace_and_features_and_run(
            container_namespace,
            features,
            async move |current_task| {
                kernel_ref.set(Arc::downgrade(current_task.kernel())).expect("set kernel");

                // Failing in `StarnixVolumeProvider.MountRemote` after `open_ns_dir()` must
                // release the `/data/fbe_keys` lease so a subsequent mount can proceed.
                assert_eq!(
                    new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                        .unwrap_err(),
                    errno!(EIO),
                    "expected EIO from failing StarnixVolumeProvider.MountRemote"
                );
                assert_eq!(close_count_for_test.load(Ordering::Acquire), 0);

                // Failing in `Volume::new` after `MountRemote` succeeds must close the remote
                // volume synchronously while still holding the lease, then release the lease.
                mount_mode.store(MODE_FAIL_VOLUME_NEW, Ordering::Release);
                assert_eq!(
                    new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                        .unwrap_err(),
                    errno!(EIO),
                    "expected EIO from failing Volume::new"
                );
                assert_eq!(close_count_for_test.load(Ordering::Acquire), 1);

                // Failing in `RemoteFs::new_with_io` after `Volume::new` succeeds must run
                // `RemoteVolume.Close` while still holding the lease, then release the lease.
                mount_mode.store(MODE_MOUNT_REAL, Ordering::Release);
                assert_eq!(
                    new_remote_vol(current_task, mount_options(b"keylocation=/data/fbe_keys"))
                        .unwrap_err(),
                    errno!(EUCLEAN),
                    "expected EUCLEAN mounting casefolded volume root without casefold"
                );
                assert_eq!(close_count_for_test.load(Ordering::Acquire), 2);

                // Mounting with `casefold` succeeds and holds the exclusive lease for the lifetime
                // of the returned `FileSystem`.
                let fs = new_remote_vol(
                    current_task,
                    mount_options(b"keylocation=/data/fbe_keys,casefold"),
                )
                .expect("mount should succeed after post-mount failure released lease");
                assert!(fs.downcast_ops::<RemoteVolume<remote_volume::LocalFxIo>>().is_some());
                assert!(!fs.supports_hw_wrapped_keys());
                assert_eq!(
                    new_remote_vol(
                        current_task,
                        mount_options(b"keylocation=/data/fbe_keys,casefold"),
                    )
                    .unwrap_err(),
                    errno!(EBUSY)
                );

                // Dropping the `FileSystem` closes the remote volume while holding the lease, then
                // releases the lease so the volume can be mounted again.
                drop(fs);
                assert_eq!(close_count_for_test.load(Ordering::Acquire), 3);

                let inlinecrypt_fs = new_remote_vol(
                    current_task,
                    mount_options(b"keylocation=/data/fbe_keys,casefold,inlinecrypt"),
                )
                .expect("inlinecrypt mount should succeed");
                assert!(inlinecrypt_fs.supports_hw_wrapped_keys());
            },
        )
        .await;

        assert_eq!(close_count.load(Ordering::Acquire), 4);
        scope.shutdown();
        scope.wait().await;
        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_in_process_mount() {
        const VOLUME_NAME: &str = "in_process";
        const FILE_NAME: &str = "hello.txt";
        const FILE_CONTENTS: &[u8] = b"hello from fxfs";
        const INLINE_ACL_FILE_NAME: &str = "inline_acl.txt";
        const OUT_OF_LINE_ACL_FILE_NAME: &str = "out_of_line_acl.txt";

        let make_acl = |named_user_count: u32| {
            let access_rw = Access::READ.union(Access::WRITE);
            let access_none = Access::EXIST;
            let mut entries = Vec::with_capacity(named_user_count as usize + 4);
            entries.push(PosixAclEntry { tag: PosixAclTag::UserObj, perm: access_rw });
            for i in 0..named_user_count {
                entries
                    .push(PosixAclEntry { tag: PosixAclTag::User(100010 + i), perm: Access::READ });
            }
            entries.push(PosixAclEntry { tag: PosixAclTag::GroupObj, perm: access_none });
            entries.push(PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ });
            entries.push(PosixAclEntry { tag: PosixAclTag::Other, perm: access_none });
            PosixAcl::new(entries).expect("valid ACL")
        };
        // 31 entries = 4 + 31 * 8 = 252 bytes (<= 256-byte inline xattr limit).
        let inline_acl = make_acl(27);
        assert!(inline_acl.to_xattr().len() <= 256);
        // 32 entries = 4 + 32 * 8 = 260 bytes (> 256-byte inline xattr limit).
        let out_of_line_acl = make_acl(28);
        assert!(out_of_line_acl.to_xattr().len() > 256);

        let fixture = TestFixture::new_unencrypted().await;
        let volumes_directory = fixture.volumes_directory();
        // Seed files, then unmount so `mount_remote_volume` can mount the volume remotely.
        let vol = volumes_directory
            .create_and_mount_volume(VOLUME_NAME, None, false, Default::default())
            .await
            .expect("create_and_mount_volume failed");
        let (exposed_dir, exposed_dir_server) =
            fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        volumes_directory
            .serve_volume(&vol, exposed_dir_server, false)
            .expect("serve_volume failed");
        let root_dir = fuchsia_fs::directory::open_directory(
            &exposed_dir,
            "root",
            fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .expect("open root failed");
        let seeded_file = fuchsia_fs::directory::open_file(
            &root_dir,
            FILE_NAME,
            fio::Flags::FLAG_MUST_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .expect("create seeded file failed");
        fuchsia_fs::file::write(&seeded_file, FILE_CONTENTS).await.expect("write failed");
        fuchsia_fs::file::close(seeded_file).await.expect("close failed");

        for (name, acl) in
            [(INLINE_ACL_FILE_NAME, &inline_acl), (OUT_OF_LINE_ACL_FILE_NAME, &out_of_line_acl)]
        {
            let file = fuchsia_fs::directory::open_file(
                &root_dir,
                name,
                fio::Flags::FLAG_MUST_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .await
            .expect("create seeded ACL file failed");
            file.update_attributes(&fio::MutableNodeAttributes {
                mode: Some(mode!(IFREG, 0o640).bits()),
                uid: Some(0),
                gid: Some(0),
                ..Default::default()
            })
            .await
            .expect("update_attributes FIDL failed")
            .map_err(zx::Status::err_from_raw)
            .expect("update_attributes failed");
            file.set_extended_attribute(
                PosixAclKind::Access.xattr_name().as_bytes(),
                fio::ExtendedAttributeValue::Bytes(acl.to_xattr()),
                fio::SetExtendedAttributeMode::Set,
            )
            .await
            .expect("set_extended_attribute FIDL failed")
            .map_err(zx::Status::err_from_raw)
            .expect("set_extended_attribute failed");
            fuchsia_fs::file::close(file).await.expect("close seeded ACL file failed");
        }

        drop(root_dir);
        drop(exposed_dir);

        let store_id = vol.volume().store().store_object_id();
        drop(vol);
        volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");

        let (client_end, server_end) = fidl::endpoints::create_endpoints::<RemoteVolumeMarker>();
        let (info, initial_layers, _guid) = volumes_directory
            .mount_remote_volume(VOLUME_NAME, None, server_end)
            .await
            .expect("mount_remote_volume failed");
        let remote_vol = volumes_directory
            .mounted_remote_volume(info.store_object_id)
            .expect("remote volume should be mounted");
        let root_directory_object_id = info.root_directory_object_id;

        // The kernel runs on its own thread, so `Volume::new` doesn't block the executor that
        // serves the volume.
        spawn_kernel_and_run(async move |current_task| {
            let volume = remote_volume::Volume::new(info, initial_layers, client_end)
                .expect("Volume::new failed");
            let fs = RemoteVolume::new_fs(
                current_task.kernel(),
                volume.root(),
                fio::PERM_READABLE,
                MountedVolume::new(
                    RemoteVolumeBackend::InProcess { volume: LockDepMutex::new(Some(volume)) },
                    None,
                ),
                RemoteVolumeMount {
                    crypt_service: Arc::new(CryptService::new(&[0; 32], &[1; 32], None)),
                    supports_hw_wrapped_keys: false,
                    options: FileSystemOptions::default(),
                    cache_mode: CacheMode::Cached(current_task.kernel().fs_cache_config()),
                },
            )
            .expect("RemoteVolume::new_fs failed");
            let ns = Namespace::new(fs.clone());
            let root = ns.root();
            let create_file = || {
                root.create_node(&current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
            };

            // `query_filesystem` reports Fxfs, so the file system uses Fxfs's object IDs as inode
            // numbers and enables POSIX ACLs.
            assert!(
                fs.downcast_ops::<RemoteVolume<remote_volume::LocalFxIo>>()
                    .expect("expected in-process RemoteVolume")
                    .uses_external_node_ids()
            );
            assert!(fs.supports_posix_acl());
            let root_stat = root.entry.node.stat(&current_task).expect("stat failed");
            assert!(FileMode::from_bits(root_stat.st_mode).is_dir());
            assert_eq!(root_stat.st_ino, root_directory_object_id);

            // Reading the seeded file succeeds.
            let file = root
                .lookup_child(&current_task, &mut LookupContext::default(), FILE_NAME.into())
                .expect("lookup seeded file failed")
                .open(&current_task, OpenFlags::RDONLY)
                .expect("open seeded file failed");
            let mut buf = VecOutputBuffer::new(FILE_CONTENTS.len());
            let read_len = file.read(&current_task, &mut buf).expect("read failed");
            assert_eq!(read_len, FILE_CONTENTS.len());
            assert_eq!(buf.data(), FILE_CONTENTS);

            // Inline POSIX ACL xattrs (<= 256 bytes) are read and enforced in-process, while
            // writes on the read-only mount return `EROFS`.
            let inline_file = root
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    INLINE_ACL_FILE_NAME.into(),
                )
                .expect("lookup inline ACL file failed");
            assert_eq!(inline_file.entry.node.info().mode, mode!(IFREG, 0o640));
            assert_check_access(
                &current_task,
                &inline_file,
                100010,
                security::PermissionFlags::READ,
                Ok(()),
            );
            assert_check_access(
                &current_task,
                &inline_file,
                100010,
                security::PermissionFlags::EXEC,
                error!(EACCES),
            );
            assert_check_access(
                &current_task,
                &inline_file,
                100099,
                security::PermissionFlags::READ,
                error!(EACCES),
            );
            assert_eq!(
                inline_file
                    .entry
                    .node
                    .get_posix_acl(&current_task, PosixAclKind::Access)
                    .expect("get inline ACL failed")
                    .as_deref(),
                Some(&inline_acl)
            );
            assert_eq!(
                inline_file.entry.node.set_xattr(
                    &current_task,
                    &inline_file.mount,
                    PosixAclKind::Access.xattr_name(),
                    &inline_acl.to_xattr(),
                    XattrOp::Set,
                ),
                error!(EROFS)
            );
            assert_eq!(
                inline_file.entry.node.remove_xattr(
                    &current_task,
                    &inline_file.mount,
                    PosixAclKind::Access.xattr_name(),
                ),
                error!(EROFS)
            );

            // Out-of-line POSIX ACL xattrs (> 256 bytes, 32+ entries) fail closed with `ENOTSUP`.
            let out_of_line_file = root
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    OUT_OF_LINE_ACL_FILE_NAME.into(),
                )
                .expect("lookup out-of-line ACL file failed");
            assert_eq!(out_of_line_file.entry.node.info().mode, mode!(IFREG, 0o640));
            assert_check_access(
                &current_task,
                &out_of_line_file,
                100010,
                security::PermissionFlags::READ,
                error!(ENOTSUP),
            );
            assert_eq!(
                out_of_line_file.entry.node.get_posix_acl(&current_task, PosixAclKind::Access),
                error!(ENOTSUP)
            );
            assert_eq!(
                out_of_line_file.entry.node.get_xattr(
                    &current_task,
                    &out_of_line_file.mount,
                    PosixAclKind::Access.xattr_name(),
                    usize::MAX,
                ),
                error!(ENOTSUP)
            );
            assert_eq!(
                out_of_line_file.entry.node.set_xattr(
                    &current_task,
                    &out_of_line_file.mount,
                    PosixAclKind::Access.xattr_name(),
                    &out_of_line_acl.to_xattr(),
                    XattrOp::Set,
                ),
                error!(EROFS)
            );
            assert_eq!(
                out_of_line_file.entry.node.remove_xattr(
                    &current_task,
                    &out_of_line_file.mount,
                    PosixAclKind::Access.xattr_name(),
                ),
                error!(EROFS)
            );

            assert_eq!(
                root.lookup_child(&current_task, &mut LookupContext::default(), "missing".into())
                    .err(),
                Some(errno!(ENOENT))
            );
            assert_eq!(create_file().err(), Some(errno!(EROFS)));
            // syncfs succeeds, because there's nothing to flush.
            fs.sync(&current_task).expect("sync failed");

            // Remounting read-write doesn't make the file system writable.
            fs.reconfigure(&current_task, FileSystemFlags::empty(), &MountParams::default())
                .expect("reconfigure failed");
            assert_eq!(create_file().err(), Some(errno!(EROFS)));
        })
        .await;
        // Wait for `FxRemoteVolume::serve` to finish exiting after `RemoteVolume.Close` replies
        // so its `Arc<FxRemoteVolume>` (and transitive reference to `FakeDevice`) is dropped before
        // `fixture.close()` checks device uniqueness.
        remote_vol.wait().await;
        drop(remote_vol);
        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_posix_acl_support_and_persistence() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        let access_rw = Access::READ.union(Access::WRITE);
        let access_none = Access::EXIST;
        let file_acl = PosixAcl::new(vec![
            PosixAclEntry { tag: PosixAclTag::UserObj, perm: access_rw },
            PosixAclEntry { tag: PosixAclTag::User(100010), perm: access_rw },
            PosixAclEntry { tag: PosixAclTag::GroupObj, perm: access_none },
            PosixAclEntry { tag: PosixAclTag::Mask, perm: access_rw },
            PosixAclEntry { tag: PosixAclTag::Other, perm: access_none },
        ])
        .expect("valid ACL");

        let file_acl_1 = file_acl.clone();
        spawn_kernel_and_run(async move |current_task| {
            let fs = new_test_remote_volume(&current_task, client);
            assert!(fs.supports_posix_acl(), "Fxfs RemoteVolume must forward supports_posix_acl");
            let root = Namespace::new(fs).root();
            let file = root
                .create_node(&current_task, "vol_file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create vol_file");
            file.entry
                .node
                .set_xattr(
                    &current_task,
                    &file.mount,
                    PosixAclKind::Access.xattr_name(),
                    &file_acl_1.to_xattr(),
                    XattrOp::Set,
                )
                .expect("set ACL on RemoteVolume");
            assert_eq!(file.entry.node.info().mode, mode!(IFREG, 0o660));
        })
        .await;

        let device = fixture.close().await;
        let fixture =
            TestFixture::open(device, TestFixtureOptions { format: false, ..Default::default() })
                .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed after remount");

        spawn_kernel_and_run(async move |current_task| {
            let fs = new_test_remote_volume(&current_task, client);
            assert!(fs.supports_posix_acl());
            let root = Namespace::new(fs).root();
            let file = root
                .lookup_child(&current_task, &mut LookupContext::default(), "vol_file".into())
                .expect("lookup vol_file");
            assert_eq!(file.entry.node.info().mode, mode!(IFREG, 0o660));
            // Verify cold-cache ACL enforcement across remount before warming via `get_posix_acl`.
            assert_check_access(
                &current_task,
                &file,
                100010,
                security::PermissionFlags::READ | security::PermissionFlags::WRITE,
                Ok(()),
            );
            assert_check_access(
                &current_task,
                &file,
                100011,
                security::PermissionFlags::READ,
                error!(EACCES),
            );
            assert_eq!(
                file.entry
                    .node
                    .get_posix_acl(&current_task, PosixAclKind::Access)
                    .expect("get ACL after remount")
                    .as_deref(),
                Some(&file_acl)
            );
        })
        .await;

        fixture.close().await;
    }

    #[derive(Default)]
    struct IoCounters {
        open_count: AtomicUsize,
        /// One-shot error consumed by the next `open` call on any node sharing these counters.
        inject_open_err: Mutex<Option<zx::Status>>,
    }

    impl IoCounters {
        fn take_opens(&self) -> usize {
            self.open_count.swap(0, Ordering::SeqCst)
        }
    }

    struct CountingFactory<F> {
        inner: F,
        counters: Arc<IoCounters>,
    }

    impl<F: Factory<CountingRemoteIo>> Factory<RemoteIo> for CountingFactory<F> {
        type Result = F::Result;

        fn create_node(self, io: RemoteIo, info: fio::NodeInfo) -> Self::Result {
            self.inner.create_node(CountingRemoteIo { inner: io, counters: self.counters }, info)
        }
        fn create_directory(self, io: RemoteIo, info: fio::DirectoryInfo) -> Self::Result {
            self.inner
                .create_directory(CountingRemoteIo { inner: io, counters: self.counters }, info)
        }
        fn create_file(self, io: RemoteIo, info: fio::FileInfo) -> Self::Result {
            self.inner.create_file(CountingRemoteIo { inner: io, counters: self.counters }, info)
        }
        fn create_symlink(self, io: RemoteIo, info: fio::SymlinkInfo) -> Self::Result {
            self.inner.create_symlink(CountingRemoteIo { inner: io, counters: self.counters }, info)
        }
    }

    struct CountingRemoteIo {
        inner: RemoteIo,
        counters: Arc<IoCounters>,
    }

    // In `RemoteNode`, `lookup` uses `open`, `lookup_pipelined` uses `open_pipelined`, and
    // create uses `open` with create flags, while `link_into`, `unlink`, `rename`, and
    // `create_symlink` do not resolve names for the VFS. Counting `open` and `open_pipelined`
    // is therefore sufficient to verify that cached negatives skip backing pre-lookups.
    impl SyncIo for CountingRemoteIo {
        type Directory = RemoteDirectory;

        fn attr_get(
            &self,
            query: fio::NodeAttributesQuery,
        ) -> Result<(fio::MutableNodeAttributes, fio::ImmutableNodeAttributes), zx::Status>
        {
            self.inner.attr_get(query)
        }
        fn attr_set(&self, attributes: fio::MutableNodeAttributes) -> Result<(), zx::Status> {
            self.inner.attr_set(attributes)
        }
        fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
            self.inner.query_filesystem()
        }
        fn open<F: Factory<Self>>(
            &self,
            path: &str,
            flags: fio::Flags,
            create_attributes: Option<fio::MutableNodeAttributes>,
            query: fio::NodeAttributesQuery,
            factory: F,
        ) -> Result<F::Result, zx::Status> {
            self.counters.open_count.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = self.counters.inject_open_err.lock().take() {
                return Err(status);
            }
            self.inner.open(
                path,
                flags,
                create_attributes,
                query,
                CountingFactory { inner: factory, counters: Arc::clone(&self.counters) },
            )
        }
        fn open_pipelined<F: Factory<Self>>(
            &self,
            paths: &[&str],
            flags: fio::Flags,
            query: fio::NodeAttributesQuery,
            mut factory_fn: impl FnMut() -> F,
        ) -> impl Iterator<Item = Result<F::Result, zx::Status>> {
            self.counters.open_count.fetch_add(paths.len(), Ordering::SeqCst);
            let counters = Arc::clone(&self.counters);
            self.inner.open_pipelined(paths, flags, query, move || CountingFactory {
                inner: factory_fn(),
                counters: Arc::clone(&counters),
            })
        }
        fn link_into(&self, target_dir: &Self, name: &str) -> Result<(), zx::Status> {
            self.inner.link_into(&target_dir.inner, name)
        }
        fn unlink(&self, name: &str, flags: fio::UnlinkFlags) -> Result<(), zx::Status> {
            self.inner.unlink(name, flags)
        }
        fn rename(
            &self,
            old_path: &str,
            new_directory: &Self,
            new_path: &str,
        ) -> Result<(), zx::Status> {
            self.inner.rename(old_path, &new_directory.inner, new_path)
        }
        fn create_symlink(&self, name: &str, target: &[u8]) -> Result<Self, zx::Status> {
            Ok(CountingRemoteIo {
                inner: self.inner.create_symlink(name, target)?,
                counters: Arc::clone(&self.counters),
            })
        }
        fn read_partial(&self, offset: u64, max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
            self.inner.read_partial(offset, max)
        }
        fn write(&self, offset: u64, data: &[u8]) -> Result<usize, zx::Status> {
            self.inner.write(offset, data)
        }
        fn supports_vectored(&self) -> bool {
            self.inner.supports_vectored()
        }
        fn discard_stream(&mut self) {
            self.inner.discard_stream();
        }
        unsafe fn readv(
            &self,
            offset: u64,
            iovecs: &mut [zx::sys::zx_iovec_t],
        ) -> Result<usize, zx::Status> {
            // SAFETY: Forwarding to `RemoteIo::readv` with the caller's invariants.
            unsafe { self.inner.readv(offset, iovecs) }
        }
        fn writev(&self, offset: u64, iovecs: &[zx::sys::zx_iovec_t]) -> Result<usize, zx::Status> {
            self.inner.writev(offset, iovecs)
        }
        fn truncate(&self, length: u64) -> Result<(), zx::Status> {
            self.inner.truncate(length)
        }
        fn vmo_get(&self, flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
            self.inner.vmo_get(flags)
        }
        fn sync(&self) -> Result<(), zx::Status> {
            self.inner.sync()
        }
        fn enable_verity(&self, descriptor: &zxio_fsverity_descriptor_t) -> Result<(), zx::Status> {
            self.inner.enable_verity(descriptor)
        }
        fn allocate(&self, offset: u64, len: u64, mode: AllocateMode) -> Result<(), zx::Status> {
            self.inner.allocate(offset, len, mode)
        }
        fn xattr_get(&self, name: &[u8]) -> Result<Vec<u8>, zx::Status> {
            self.inner.xattr_get(name)
        }
        fn xattr_set(
            &self,
            name: &[u8],
            value: &[u8],
            mode: XattrSetMode,
        ) -> Result<(), zx::Status> {
            self.inner.xattr_set(name, value, mode)
        }
        fn xattr_remove(&self, name: &[u8]) -> Result<(), zx::Status> {
            self.inner.xattr_remove(name)
        }
        fn xattr_list(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
            self.inner.xattr_list()
        }
        fn open_directory(&self) -> Result<Self::Directory, zx::Status> {
            self.inner.open_directory()
        }
    }

    fn new_cached_counting_remote_volume(
        current_task: &CurrentTask,
        client: zx::Channel,
        params: &[u8],
    ) -> (FileSystemHandle, Arc<IoCounters>) {
        let counters = Arc::new(IoCounters::default());
        let kernel = current_task.kernel();
        let fs = RemoteVolume::new_fs(
            kernel,
            CountingRemoteIo {
                inner: RemoteIo::new(fio::NodeSynchronousProxy::new(client)),
                counters: Arc::clone(&counters),
            },
            fio::PERM_READABLE | fio::PERM_WRITABLE,
            MountedVolume::new(
                RemoteVolumeBackend::Fidl(fio::DirectorySynchronousProxy::new(
                    zx::Channel::create().0,
                )),
                None,
            ),
            RemoteVolumeMount {
                crypt_service: Arc::new(CryptService::new(&[0; 32], &[1; 32], None)),
                supports_hw_wrapped_keys: false,
                options: FileSystemOptions {
                    params: MountParams::parse(params.into()).expect("parse params"),
                    ..Default::default()
                },
                cache_mode: CacheMode::Cached(kernel.fs_cache_config()),
            },
        )
        .expect("RemoteVolume::new_fs failed");
        counters.take_opens();
        (fs, counters)
    }

    fn assert_lookup_err(
        current_task: &CurrentTask,
        dir: &NamespaceNode,
        name: &str,
        expected: Errno,
    ) {
        assert_eq!(
            dir.lookup_child(current_task, &mut LookupContext::default(), name.into())
                .expect_err("expected lookup error"),
            expected
        );
    }

    /// Runs `f` against an isolated Starnix test kernel with a cached counting `RemoteVolume`
    /// mounted at `/vol`. The kernel task runs on its own thread (`fasync::unblock`) while the
    /// `#[::fuchsia::test(threads = 2)]` executor runs the Fxfs `TestFixture` server (matching the
    /// other Fxfs-backed tests in this file). Inside the test kernel a single task runs with no
    /// background lookups or dcache purges touching `/vol`, keeping `Open` counts deterministic.
    /// After `f` returns, `/vol` is unmounted and delayed releases are drained before
    /// `fixture.close()`.
    async fn run_cached_counting_remote_volume_test<F>(mount_params: &'static [u8], f: F)
    where
        F: FnOnce(&mut CurrentTask, FileSystemHandle, NamespaceNode, Arc<IoCounters>)
            + Send
            + Sync
            + 'static,
    {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let (fs, counters) =
                    new_cached_counting_remote_volume(current_task, client, mount_params);
                let fs_weak = Arc::downgrade(&fs);
                let task_root = current_task.fs().root();
                task_root.entry.create_dir_for_testing(current_task, "vol".into()).unwrap();
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "vol".into())
                    .unwrap()
                    .mount(WhatToMount::Fs(fs.clone()), MountpointFlags::empty())
                    .unwrap();
                let root = task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "vol".into())
                    .unwrap();
                f(current_task, fs, root, counters);

                // Drain delayed releases, unmount `/vol`, and drain again so every `RemoteNode`
                // flushes pending metadata updates (e.g. symlink atime) and forgets before
                // `fixture.close()`.
                current_task.trigger_delayed_releaser();
                task_root
                    .lookup_child(current_task, &mut LookupContext::default(), "vol".into())
                    .expect("lookup /vol")
                    .unmount(UnmountFlags::empty())
                    .expect("unmount /vol");
                current_task.trigger_delayed_releaser();
                assert!(fs_weak.upgrade().is_none(), "RemoteVolume FileSystem still alive");
            },
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_negative_dentry_lookup_and_errors() {
        run_cached_counting_remote_volume_test(b"", |current_task, _fs, root, counters| {
            // 1. Repeated missing lookup hits the negative cache (1 backing Open total).
            assert_lookup_err(current_task, &root, "missing", errno!(ENOENT));
            assert_lookup_err(current_task, &root, "missing", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "repeated missing lookup hits negative cache");

            // 2. Non-ENOENT lookup errors must not be cached as negative entries.
            *counters.inject_open_err.lock() = Some(zx::Status::IO);
            assert_lookup_err(current_task, &root, "io_err", errno!(EIO));
            assert_eq!(counters.take_opens(), 1, "injected EIO lookup reaches backing");
            assert_lookup_err(current_task, &root, "io_err", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "lookup after EIO must not hit negative cache");
            assert_lookup_err(current_task, &root, "io_err", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "subsequent ENOENT hits negative cache");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_negative_dentry_create_mkdir_symlink_link() {
        run_cached_counting_remote_volume_test(b"", |current_task, _fs, root, counters| {
            // 1. create_node over a cached negative skips pre-lookup and invalidates negative.
            assert_lookup_err(current_task, &root, "file", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative for create_node");
            let file_node = root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create over negative");
            assert_eq!(counters.take_opens(), 1, "create_node over negative skips pre-lookup");
            root.lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup created file");
            assert_eq!(counters.take_opens(), 0, "post-create file lookup hits dcache");

            // 2. mkdir over a cached negative, followed by rmdir seeding negative.
            assert_lookup_err(current_task, &root, "sub", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative for mkdir");
            root.create_node(current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("mkdir over negative");
            assert_eq!(counters.take_opens(), 1, "mkdir over negative skips pre-lookup");
            root.unlink(current_task, "sub".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("rmdir");
            assert_lookup_err(current_task, &root, "sub", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "lookup after rmdir hits seeded negative");

            // 3. create_symlink over a cached negative, followed by unlink seeding negative.
            assert_lookup_err(current_task, &root, "sym", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative for create_symlink");
            root.create_symlink(current_task, "sym".into(), "file".into())
                .expect("symlink over negative");
            assert_eq!(counters.take_opens(), 0, "create_symlink over negative skips pre-lookup");
            root.lookup_child(current_task, &mut LookupContext::default(), "sym".into())
                .expect("lookup symlink");
            assert_eq!(counters.take_opens(), 0, "post-create symlink lookup hits dcache");
            root.unlink(
                current_task,
                "sym".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink symlink");
            assert_lookup_err(current_task, &root, "sym", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "lookup after symlink unlink hits negative");

            // 4. Hard link over a cached negative, followed by unlink seeding negative.
            assert_lookup_err(current_task, &root, "hlink", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative for hard link");
            root.link(current_task, "hlink".into(), &file_node).expect("hardlink over negative");
            assert_eq!(counters.take_opens(), 0, "hard link over negative skips pre-lookup");
            root.lookup_child(current_task, &mut LookupContext::default(), "hlink".into())
                .expect("lookup hardlink");
            assert_eq!(counters.take_opens(), 0, "post-link lookup hits dcache");
            root.unlink(
                current_task,
                "hlink".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink hardlink");
            assert_lookup_err(current_task, &root, "hlink", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "lookup after hardlink unlink hits negative");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_negative_dentry_rename() {
        run_cached_counting_remote_volume_test(b"", |current_task, _fs, root, counters| {
            root.create_node(current_task, "src".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create src");
            assert_eq!(counters.take_opens(), 2, "create src (lookup + create open)");

            // Rename over a cached target negative invalidates dst negative and seeds src negative.
            assert_lookup_err(current_task, &root, "dst", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative for rename dst");
            NamespaceNode::rename(
                current_task,
                &root,
                "src".into(),
                &root,
                "dst".into(),
                RenameFlags::empty(),
            )
            .expect("rename over negative");
            assert_eq!(counters.take_opens(), 0, "rename over negative skips pre-lookup");
            root.lookup_child(current_task, &mut LookupContext::default(), "dst".into())
                .expect("lookup renamed dst");
            assert_eq!(counters.take_opens(), 0, "post-rename dst lookup hits dcache");
            assert_lookup_err(current_task, &root, "src", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "post-rename src lookup hits seeded negative");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_negative_dentry_casefold_and_drop_caches() {
        run_cached_counting_remote_volume_test(b"casefold", |current_task, _fs, root, counters| {
            // 1. Casefolded directory canonicalizes negative hits and create invalidation.
            let cf = root
                .create_node(current_task, "cf".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("mkdir cf");
            cf.entry.set_casefold(current_task, true).expect("set_casefold");
            assert_eq!(counters.take_opens(), 2, "mkdir cf (lookup + create open) + set_casefold");
            assert_lookup_err(current_task, &cf, "MiXeD", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed casefolded negative");
            assert_lookup_err(current_task, &cf, "mixed", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "casefolded negative hit on alternate case");
            cf.create_node(current_task, "MIXED".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create casefolded over negative");
            assert_eq!(
                counters.take_opens(),
                1,
                "create over casefolded negative skips pre-lookup"
            );
            cf.lookup_child(current_task, &mut LookupContext::default(), "mixed".into())
                .expect("lookup casefolded created file");
            assert_eq!(counters.take_opens(), 0, "post-create casefolded lookup hits dcache");

            // 2. drop_caches purges cached negative entries so subsequent lookup hits Fxfs.
            assert_lookup_err(current_task, &root, "before_drop", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed negative before drop_caches");
            assert_lookup_err(current_task, &root, "before_drop", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 0, "negative hit before drop_caches");
            current_task.kernel().mounts.drop_caches(current_task);
            assert_lookup_err(current_task, &root, "before_drop", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "lookup after drop_caches misses cache");
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_remote_volume_negative_dentry_fscrypt_starnix_gating() {
        // Exercises Starnix-side CryptService gating on a cached RemoteVolume. The test fixture's
        // Fxfs volume uses its own unlinked InsecureCrypt, so end-to-end Fxfs lock-mode agreement
        // is verified separately in syscall tests (`fscrypt_test.rs`).
        run_cached_counting_remote_volume_test(b"", |current_task, fs, root, counters| {
            let crypt_service = fs.crypt_service().expect("RemoteVolume exposes CryptService");
            let enc_dir = root
                .create_node(current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("mkdir enc");
            let raw_key = [0x42u8; 64];
            let key_id = crypt_service.add_wrapping_key(&raw_key, 0).expect("add key");
            enc_dir.entry.node.update_info(|info| {
                info.encryption_policy =
                    Some(FscryptNodePolicy { key_identifier: key_id, ..Default::default() });
            });
            assert_eq!(counters.take_opens(), 2, "mkdir enc (lookup + create open)");

            // While unlocked in CryptService, misses are cached as negative entries.
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "unlocked miss hits negative cache");
            assert_lookup_err(current_task, &enc_dir, "absent_swept", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "seed second negative before lock");

            // Removing the key locks the directory on the Starnix side. Even *before*
            // `forget_dir_entry_uses()` sweeps the dcache, stale cached negatives must be bypassed
            // via `fail_if_locked` and new misses must not be cached.
            crypt_service.forget_wrapping_key(key_id, 0).expect("forget key");
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_eq!(
                counters.take_opens(),
                2,
                "locked lookups bypass stale negative before forget_dir_entry_uses and do not cache"
            );

            // Mirroring `FS_IOC_REMOVE_ENCRYPTION_KEY`'s dcache sweep clears untouched negatives
            // (`absent_swept`) as well; re-adding the key re-enables negative caching.
            fs.forget_dir_entry_uses();
            let key_id2 = crypt_service.add_wrapping_key(&raw_key, 0).expect("re-add key");
            assert_eq!(key_id2, key_id);
            assert_lookup_err(current_task, &enc_dir, "absent_swept", errno!(ENOENT));
            assert_lookup_err(current_task, &enc_dir, "absent_swept", errno!(ENOENT));
            assert_eq!(
                counters.take_opens(),
                1,
                "swept negative misses once after unlock then caches"
            );
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_lookup_err(current_task, &enc_dir, "absent", errno!(ENOENT));
            assert_eq!(counters.take_opens(), 1, "re-unlocked directory caches negative again");
        })
        .await;
    }

    fn clone_sync_dir(dir: &fio::DirectoryProxy) -> fio::DirectorySynchronousProxy {
        let (server, client) = zx::Channel::create();
        dir.clone(server.into()).expect("clone failed");
        fio::DirectorySynchronousProxy::new(client)
    }

    async fn write_key_file(dir: &fio::DirectoryProxy, bytes: &[u8]) {
        let file = fuchsia_fs::directory::open_file(
            dir,
            KEY_FILE_PATH,
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::FILE_TRUNCATE | fio::PERM_WRITABLE,
        )
        .await
        .expect("open key_file failed");
        fuchsia_fs::file::write(&file, bytes).await.expect("write key_file failed");
        fuchsia_fs::file::close(file).await.expect("close key_file failed");
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_volume_keys_create_remove_and_fail_closed() {
        let fixture = TestFixture::new().await;

        // 1. Missing key file is created cleanly, and a subsequent call reuses the same keys.
        let dir = clone_sync_dir(fixture.root());
        let (created_keys, did_create) =
            fuchsia_async::unblock(move || VolumeKeys::get_or_create(&dir, KEY_FILE_PATH))
                .await
                .expect("get_or_create on missing key file failed");
        assert!(did_create);

        let dir = clone_sync_dir(fixture.root());
        let (loaded_keys, did_create_again) =
            fuchsia_async::unblock(move || VolumeKeys::get_or_create(&dir, KEY_FILE_PATH))
                .await
                .expect("get_or_create on existing key file failed");
        assert!(!did_create_again);
        assert_eq!(created_keys.metadata, loaded_keys.metadata);
        assert_eq!(created_keys.data, loaded_keys.data);

        // 2. Removing the newly created key file leaves it absent.
        let dir = clone_sync_dir(fixture.root());
        fuchsia_async::unblock(move || VolumeKeys::remove(&dir, KEY_FILE_PATH)).await;
        let dir = clone_sync_dir(fixture.root());
        let get_after_remove =
            fuchsia_async::unblock(move || VolumeKeys::get(&dir, KEY_FILE_PATH)).await;
        assert_eq!(get_after_remove.err(), Some(KeyFileError::NotFound));

        // 3. Unsupported version fails closed with EIO and does not overwrite the file.
        let mut unsupported_bytes = [0xAAu8; VolumeKeys::FILE_SIZE];
        unsupported_bytes[..2].copy_from_slice(&99u16.to_le_bytes());
        write_key_file(fixture.root(), &unsupported_bytes).await;
        let dir = clone_sync_dir(fixture.root());
        let err =
            fuchsia_async::unblock(move || VolumeKeys::get_or_create(&dir, KEY_FILE_PATH).err())
                .await;
        assert_eq!(err, Some(errno!(EIO)));
        assert_eq!(
            fuchsia_fs::directory::read_file(fixture.root(), KEY_FILE_PATH)
                .await
                .expect("read_file failed"),
            unsupported_bytes
        );

        // 4. Truncated / unexpected content fails closed with EIO and does not overwrite the file.
        let corrupt_bytes = b"truncated";
        write_key_file(fixture.root(), corrupt_bytes).await;
        let dir = clone_sync_dir(fixture.root());
        let err =
            fuchsia_async::unblock(move || VolumeKeys::get_or_create(&dir, KEY_FILE_PATH).err())
                .await;
        assert_eq!(err, Some(errno!(EIO)));
        assert_eq!(
            fuchsia_fs::directory::read_file(fixture.root(), KEY_FILE_PATH)
                .await
                .expect("read_file failed"),
            corrupt_bytes
        );

        fixture.close().await;
    }
}
