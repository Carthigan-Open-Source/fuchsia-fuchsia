// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::common::crypto::unlock_device;
use crate::common::{
    Boot, Flash, Unlock, check_skip_partitions, finish, flash_bootloader, flash_partitions,
    flashed_partition_count, is_locked, is_userspace_fastboot, lock_device, reboot_fastboot,
    set_slot_a_active, unskipped_partitions, verify_hardware,
};
use crate::error::FfxFastbootError;
use crate::file_resolver::FileResolver;
use crate::file_resolver::resolvers::Resolver;
use crate::manifest::resolvers::{
    ArchiveResolver, FlashManifestResolver, FlashManifestTarResolver, ManifestResolver,
};
use crate::plan_executor::{FlashConfig, flash_target};
use crate::util::Event;

type Result<T> = std::result::Result<T, FfxFastbootError>;
use assembly_partitions_config::UploadMethod;
use camino::Utf8Path;
use chrono::Duration;
use ffx_config::EnvironmentContext;
use ffx_fastboot_interface::fastboot_interface::FastbootInterface;
use ffx_fastboot_plan::{FileResolveError, FlashFile};
use ffx_flash_manifest::v1::Partition as PartitionV1;
use ffx_flash_manifest::v2::FlashManifest as FlashManifestV2;
use ffx_flash_manifest::{
    BootParams, Command, FlashManifestError, FlashManifestVersion, FlashPlanOptions,
    ManifestParams, convert_upload_method,
};
use pbms::load_product_bundle;
use product_bundle::ProductBundle;
use serde::Deserialize;
use std::fs::File;
use std::future::Future;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use tokio::sync::Mutex;
use tokio::sync::mpsc::Sender;

pub mod resolvers;
pub mod v1;
pub mod v2;
pub mod v3;
pub mod v4;

#[derive(Default, Deserialize)]
pub struct Image {
    pub name: String,
    pub path: String,
    // Ignore the rest of the fields
}

#[derive(Debug)]
enum ResolverFileKind {
    Direct(PathBuf),
    Manifest(String),
}

pub(crate) struct ResolverFlashFile<'a, F: FileResolver + Send> {
    resolver: &'a Mutex<&'a mut F>,
    kind: ResolverFileKind,
}

impl<F: FileResolver + Send> std::fmt::Debug for ResolverFlashFile<'_, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolverFlashFile").field("kind", &self.kind).finish()
    }
}

impl<'a, F: FileResolver + Send> ResolverFlashFile<'a, F> {
    pub(crate) fn manifest(resolver: &'a Mutex<&'a mut F>, file: &str) -> Self {
        Self { resolver, kind: ResolverFileKind::Manifest(file.to_owned()) }
    }

    pub(crate) fn host(resolver: &'a Mutex<&'a mut F>, path: &Path) -> Self {
        Self { resolver, kind: ResolverFileKind::Direct(path.to_path_buf()) }
    }
}

impl<F: FileResolver + Send> FlashFile for ResolverFlashFile<'_, F> {
    fn resolve(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<PathBuf, FileResolveError>> + Send + '_>>
    {
        Box::pin(async move {
            match &self.kind {
                ResolverFileKind::Direct(path) => Ok(path.clone()),
                ResolverFileKind::Manifest(file) => {
                    let mut guard = self.resolver.lock().await;
                    guard.get_file(file).await.map(PathBuf::from).map_err(|err| match err {
                        FfxFastbootError::CanonicalizePath { path, source } => {
                            FileResolveError::CanonicalizePath { path, source }
                        }
                        FfxFastbootError::PathOutsideDirectory { path, root } => {
                            FileResolveError::PathOutsideDirectory { path, root }
                        }
                        FfxFastbootError::FileNotFoundInArchive { file } => {
                            FileResolveError::FileNotFoundInArchive { file }
                        }
                        FfxFastbootError::InvalidArchiveFileName => {
                            FileResolveError::InvalidArchiveFileName { path: PathBuf::from(file) }
                        }
                        FfxFastbootError::Io(e) => FileResolveError::Io(e),
                        other => FileResolveError::ArchiveExtract { message: other.to_string() },
                    })
                }
            }
        })
    }
}

pub(crate) fn plan_options_from_params(
    cmd: &ManifestParams,
    ssh_key_upload_method: Option<&UploadMethod>,
) -> FlashPlanOptions {
    FlashPlanOptions {
        product: cmd.product.clone(),
        skip_verify: cmd.skip_verify,
        no_bootloader_reboot: cmd.no_bootloader_reboot,
        skip_partitions: cmd.skip_partitions.clone(),
        oem_stage: cmd.oem_stage.clone(),
        ssh_key: cmd.ssh_key.as_ref().map(PathBuf::from),
        ssh_key_upload_method: ssh_key_upload_method.map(convert_upload_method),
    }
}

pub(crate) fn flash_config_from_params(cmd: &ManifestParams) -> FlashConfig {
    FlashConfig {
        min_timeout_secs: cmd.flash_min_timeout_seconds,
        timeout_rate_mb_per_second: cmd.flash_timeout_rate_mb_per_second,
        streaming_flash: cmd.streaming_flash,
        stream_max_chunk_bytes: cmd.stream_max_chunk_bytes,
        override_max_download_size: None,
    }
}

pub(crate) async fn execute_plan_with_resolver<F, T>(
    messenger: &Sender<Event>,
    file_resolver: &mut F,
    fastboot_interface: &mut T,
    config: &FlashConfig,
    build: impl for<'a> FnOnce(
        &'a Mutex<&'a mut F>,
    ) -> std::result::Result<
        ffx_fastboot_plan::FlashPlan<ResolverFlashFile<'a, F>>,
        FlashManifestError,
    >,
) -> Result<()>
where
    F: FileResolver + Sync + Send,
    T: FastbootInterface,
{
    let resolver = Mutex::new(file_resolver);
    let plan = build(&resolver)?;
    flash_target(&plan, fastboot_interface, config, messenger).await
}

macro_rules! impl_flash_and_boot_via_plan {
    ($ty:ty) => {
        impl Flash for $ty {
            async fn flash<F, T>(
                &self,
                messenger: &Sender<Event>,
                file_resolver: &mut F,
                fastboot_interface: &mut T,
                cmd: ManifestParams,
                ssh_key_upload_method: Option<&UploadMethod>,
            ) -> Result<()>
            where
                F: FileResolver + Sync + Send,
                T: FastbootInterface,
            {
                let opts = plan_options_from_params(&cmd, ssh_key_upload_method);
                let config = flash_config_from_params(&cmd);
                execute_plan_with_resolver(
                    messenger,
                    file_resolver,
                    fastboot_interface,
                    &config,
                    |r| {
                        self.build_flash_plan(
                            &opts,
                            |file| ResolverFlashFile::manifest(r, file),
                            |path| ResolverFlashFile::host(r, path),
                        )
                    },
                )
                .await
            }
        }

        impl Boot for $ty {
            async fn boot<F, T>(
                &self,
                messenger: Sender<Event>,
                file_resolver: &mut F,
                slot: String,
                fastboot_interface: &mut T,
                cmd: ManifestParams,
            ) -> Result<()>
            where
                F: FileResolver + Sync + Send,
                T: FastbootInterface,
            {
                execute_plan_with_resolver(
                    &messenger,
                    file_resolver,
                    fastboot_interface,
                    &FlashConfig::default(),
                    |r| {
                        self.build_boot_plan(&cmd.product, &slot, cmd.skip_verify, |file| {
                            ResolverFlashFile::manifest(r, file)
                        })
                    },
                )
                .await
            }
        }
    };
}

macro_rules! impl_infallible_unlock_via_plan {
    ($ty:ty) => {
        impl Unlock for $ty {
            async fn unlock<F, T>(
                &self,
                messenger: &Sender<Event>,
                file_resolver: &mut F,
                fastboot_interface: &mut T,
            ) -> Result<()>
            where
                F: FileResolver + Sync + Send,
                T: FastbootInterface,
            {
                execute_plan_with_resolver(
                    messenger,
                    file_resolver,
                    fastboot_interface,
                    &FlashConfig::default(),
                    |r| Ok(self.build_unlock_plan(|file| ResolverFlashFile::manifest(r, file))),
                )
                .await
            }
        }
    };
}

impl_flash_and_boot_via_plan!(FlashManifestVersion);
impl_flash_and_boot_via_plan!(ffx_flash_manifest::v1::FlashManifest);
impl_flash_and_boot_via_plan!(ffx_flash_manifest::v2::FlashManifest);
impl_flash_and_boot_via_plan!(ffx_flash_manifest::v3::FlashManifest);
impl_flash_and_boot_via_plan!(ffx_flash_manifest::v4::FlashManifest);

impl Unlock for FlashManifestVersion {
    async fn unlock<F, T>(
        &self,
        messenger: &Sender<Event>,
        file_resolver: &mut F,
        fastboot_interface: &mut T,
    ) -> Result<()>
    where
        F: FileResolver + Sync + Send,
        T: FastbootInterface,
    {
        execute_plan_with_resolver(
            messenger,
            file_resolver,
            fastboot_interface,
            &FlashConfig::default(),
            |r| self.build_unlock_plan(|file| ResolverFlashFile::manifest(r, file)),
        )
        .await
    }
}

impl Unlock for ffx_flash_manifest::v1::FlashManifest {}
impl_infallible_unlock_via_plan!(ffx_flash_manifest::v2::FlashManifest);
impl_infallible_unlock_via_plan!(ffx_flash_manifest::v3::FlashManifest);
impl_infallible_unlock_via_plan!(ffx_flash_manifest::v4::FlashManifest);

/// Flash target of Fuchsia userspace fastboot that replaces the blob volume while keeping user
/// data intact.
const USERSPACE_BLOB_TARGET: &str = "blob";

/// Response timeout for `continue` after flashing the userspace `blob` target.
///
/// Userspace fastboot acknowledges `flash:blob` while a background filesystem sync is still
/// queued and joins that sync on `continue` before replying `OKAY` or
/// `FAIL("Background sync failed")`.
const USERSPACE_BLOB_CONTINUE_TIMEOUT: Duration = Duration::seconds(120);

/// Flashes a product-bundle manifest without wiping user data by writing `fxfs_partition` to the
/// userspace fastboot `blob` target.
async fn flash_no_wipe<F, T>(
    manifest: &FlashManifestV2,
    fxfs_partition: Option<&str>,
    messenger: &Sender<Event>,
    file_resolver: &mut F,
    fastboot_interface: &mut T,
    cmd: ManifestParams,
) -> Result<()>
where
    F: FileResolver + Sync,
    T: FastbootInterface,
{
    if !cmd.skip_verify {
        verify_hardware(&manifest.hw_revision, &manifest.product_matches, fastboot_interface)
            .await?;
    }
    let product = manifest
        .v1
        .0
        .iter()
        .find(|product| product.name == cmd.product)
        .ok_or_else(|| FfxFastbootError::MissingProduct(cmd.product.clone()))?;
    check_skip_partitions(product, &cmd.skip_partitions)?;
    let fxfs_name = fxfs_partition
        .filter(|name| product.partitions.iter().any(|p| p.name() == *name))
        .ok_or(FfxFastbootError::NoWipeMissingFxfs)?;
    if !cmd.skip_partitions.is_empty() {
        log::info!("Skipping partitions: {:?}", cmd.skip_partitions);
    }
    if product.requires_unlock && is_locked(fastboot_interface).await? {
        if manifest.credentials.is_empty() {
            return Err(FfxFastbootError::MissingCredentials);
        }
        unlock_device(messenger, file_resolver, &manifest.credentials, fastboot_interface).await?;
    }
    messenger
        .send(Event::FlashProduct {
            product_name: product.name.clone(),
            partition_count: flashed_partition_count(product, &cmd),
        })
        .await?;
    let set_active_performed =
        flash_bootloader(messenger, file_resolver, product, fastboot_interface, &cmd).await?;
    if product.requires_unlock && !is_locked(fastboot_interface).await? {
        lock_device(fastboot_interface).await?;
    }

    let mut fxfs = None;
    let mut other_partitions = Vec::new();
    for partition in unskipped_partitions(&product.partitions, &cmd.skip_partitions) {
        if partition.name() == fxfs_name {
            fxfs = Some(partition);
        } else {
            other_partitions.push(partition);
        }
    }
    // Flash directly instead of calling `flash_product` so we do not bounce back to the
    // bootloader when already in userspace fastboot, and skip staged OEM files and SSH keys
    // because they do not survive rebooting into userspace fastboot (keys in the preserved data
    // volume remain valid).
    flash_partitions(
        messenger,
        file_resolver,
        other_partitions,
        fastboot_interface,
        cmd.flash_min_timeout_seconds,
        cmd.flash_timeout_rate_mb_per_second,
        cmd.streaming_flash,
        cmd.stream_max_chunk_bytes,
    )
    .await?;
    let Some(fxfs) = fxfs else {
        return finish(fastboot_interface, set_active_performed).await;
    };
    if !set_active_performed {
        // Set slot A active before rebooting into userspace fastboot (which cannot erase `misc`)
        // and before streaming `blob` when already in userspace fastboot, so any `set_active`
        // failure aborts before writing blobs or queueing background sync.
        set_slot_a_active(fastboot_interface).await?;
    }
    if !is_userspace_fastboot(fastboot_interface).await? {
        reboot_fastboot(messenger, fastboot_interface).await?;
        if !is_userspace_fastboot(fastboot_interface).await? {
            return Err(FfxFastbootError::NoWipeNotInUserspaceFastboot);
        }
    }
    let blob_partition = PartitionV1::new(
        USERSPACE_BLOB_TARGET.to_string(),
        fxfs.file().to_string(),
        fxfs.variable().map(str::to_string),
        fxfs.variable_value().map(str::to_string),
    );
    flash_partitions(
        messenger,
        file_resolver,
        std::iter::once(&blob_partition),
        fastboot_interface,
        cmd.flash_min_timeout_seconds,
        cmd.flash_timeout_rate_mb_per_second,
        cmd.streaming_flash,
        cmd.stream_max_chunk_bytes,
    )
    .await?;
    // LINT.IfChange
    fastboot_interface
        .continue_boot_and_wait(USERSPACE_BLOB_CONTINUE_TIMEOUT)
        .await
        .map_err(FfxFastbootError::ContinueBootFailed)?;
    // LINT.ThenChange(//tools/lib/ffxutil/flash.go)
    Ok(())
}

/// Builds the flash manifest for `product_bundle` and flashes it with images under `root`.
async fn flash_product_bundle<F: FastbootInterface>(
    messenger: &Sender<Event>,
    product_bundle: &ProductBundle,
    root: PathBuf,
    fastboot_interface: &mut F,
    cmd: ManifestParams,
) -> Result<()> {
    let mut resolver = Resolver::new(root)?;
    if cmd.no_wipe && matches!(cmd.op, Command::Flash) {
        let (v3, fxfs_partition) = FlashManifestVersion::v3_from_product_bundle(product_bundle)?;
        let v2: FlashManifestV2 = (&v3).into();
        // Boxed to keep callers under clippy's `large_futures` limit.
        return Box::pin(flash_no_wipe(
            &v2,
            fxfs_partition.as_deref(),
            messenger,
            &mut resolver,
            fastboot_interface,
            cmd,
        ))
        .await;
    }
    let version = FlashManifestVersion::from_product_bundle(product_bundle)?;
    let mut manifest = FlashManifest { resolver, version };
    Box::pin(manifest.flash(messenger, fastboot_interface, cmd)).await
}

pub async fn from_sdk<F: FastbootInterface>(
    context: &EnvironmentContext,
    messenger: &Sender<Event>,
    fastboot_interface: &mut F,
    cmd: ManifestParams,
) -> Result<()> {
    log::debug!("fastboot manifest from_sdk");
    match cmd.product_bundle.as_ref() {
        Some(b) => {
            let product_bundle = load_product_bundle(context, b).await?.into();
            let root = PathBuf::from(b);
            flash_product_bundle(messenger, &product_bundle, root, fastboot_interface, cmd).await
        }
        None => Err(FfxFastbootError::ProductBundleRequired),
    }
}

pub async fn from_local_product_bundle<F: FastbootInterface>(
    messenger: &Sender<Event>,
    path: PathBuf,
    fastboot_interface: &mut F,
    cmd: ManifestParams,
) -> Result<()> {
    log::debug!("fastboot manifest from_local_product_bundle");
    let path = Utf8Path::from_path(&*path).ok_or(FfxFastbootError::NonUtf8Path)?;

    match (path.is_file(), path.extension()) {
        (true, Some("zip")) => {
            // This is an awkward hack we've had to introduce thanks to
            // dtbo partition verifying in our image assembly.
            // When we load the product bundle `try_load_from` we call the
            // ImageMapper's verify functions, this requires the files to be
            // on disk to SHA them.
            let temp_dir = tempfile::tempdir()?;
            let tdir_path = temp_dir.path().to_owned();
            let file = File::open(path)?;
            let mut archive =
                zip::read::ZipArchive::new(file).map_err(FfxFastbootError::ZipArchiveOpen)?;
            for i in 0..archive.len() {
                let mut file = archive.by_index(i).map_err(FfxFastbootError::ZipArchiveRead)?;
                if file.is_file() {
                    let ofile_path = tdir_path
                        .join(file.mangled_name().map_err(FfxFastbootError::ZipArchiveRead)?);
                    if let Some(parent) = ofile_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let mut o_file = File::create(ofile_path)?;
                    std::io::copy(&mut file, &mut o_file)?;
                }
            }
            let tdir_path =
                Utf8Path::from_path(&*tdir_path).ok_or(FfxFastbootError::NonUtf8Path)?;
            let pb_path = if std::fs::exists(tdir_path.join("product_bundle"))? {
                tdir_path.join("product_bundle")
            } else {
                tdir_path.to_owned()
            };
            let product_bundle = ProductBundle::try_load_from(&pb_path)
                .map_err(FfxFastbootError::ProductBundleLoad)?;
            let res = flash_product_bundle(
                messenger,
                &product_bundle,
                tdir_path.into(),
                fastboot_interface,
                cmd,
            )
            .await;
            drop(temp_dir);
            res
        }
        (true, extension) => Err(FfxFastbootError::UnsupportedProductBundleExtension {
            extension: extension.unwrap_or_default().to_string(),
        }),
        (false, _) => {
            let product_bundle =
                ProductBundle::try_load_from(path).map_err(FfxFastbootError::ProductBundleLoad)?;
            flash_product_bundle(messenger, &product_bundle, path.into(), fastboot_interface, cmd)
                .await
        }
    }
}

pub async fn from_in_tree<T: FastbootInterface>(
    context: &EnvironmentContext,
    messenger: &Sender<Event>,
    fastboot_interface: &mut T,
    cmd: ManifestParams,
) -> Result<()> {
    log::debug!("fastboot manifest from_in_tree");
    if cmd.product_bundle.is_some() {
        log::debug!("in tree, but product bundle specified, use in-tree sdk");
        from_sdk(context, messenger, fastboot_interface, cmd).await
    } else {
        Err(FfxFastbootError::ManifestOrProductBundleRequired)
    }
}

pub async fn from_path<T: FastbootInterface>(
    messenger: &Sender<Event>,
    path: PathBuf,
    fastboot_interface: &mut T,
    cmd: ManifestParams,
) -> Result<()> {
    log::debug!("fastboot manifest from_path");
    if cmd.no_wipe {
        return Err(FfxFastbootError::NoWipeRequiresProductBundle);
    }
    let ext = path.extension().and_then(|e| e.to_str());
    let is_tar_gz = path.to_string_lossy().ends_with(".tar.gz") || ext == Some("tgz");
    let is_tar = ext == Some("tar");
    let is_zip = ext == Some("zip");

    if is_zip {
        let r = ArchiveResolver::new(path)?;
        load_flash_manifest(r).await?.flash(messenger, fastboot_interface, cmd).await
    } else if is_tar_gz || is_tar {
        let r = FlashManifestTarResolver::new(path)?;
        load_flash_manifest(r).await?.flash(messenger, fastboot_interface, cmd).await
    } else {
        let r = FlashManifestResolver::new(path)?;
        load_flash_manifest(r).await?.flash(messenger, fastboot_interface, cmd).await
    }
}

async fn load_flash_manifest<F: ManifestResolver + FileResolver + Sync>(
    resolver: F,
) -> Result<FlashManifest<impl FileResolver + Sync>> {
    let reader = File::open(resolver.get_manifest_path().await).map(BufReader::new)?;
    Ok(FlashManifest { resolver, version: FlashManifestVersion::load(reader)? })
}

pub struct FlashManifest<F: FileResolver + Sync> {
    resolver: F,
    version: FlashManifestVersion,
}

impl<F: FileResolver + Sync + Send> FlashManifest<F> {
    pub async fn flash<T: FastbootInterface>(
        &mut self,
        messenger: &Sender<Event>,
        fastboot_interface: &mut T,
        cmd: ManifestParams,
    ) -> Result<()> {
        match &cmd.op {
            Command::Flash => {
                self.version
                    .flash(messenger, &mut self.resolver, fastboot_interface, cmd, None)
                    .await
            }
            Command::Unlock(_) => {
                // Using the manifest, don't need the unlock credential from the UnlockCommand
                // here.
                self.version.unlock(messenger, &mut self.resolver, fastboot_interface).await
            }
            Command::Boot(BootParams { slot, .. }) => {
                self.version
                    .boot(
                        messenger.clone(),
                        &mut self.resolver,
                        slot.to_owned(),
                        fastboot_interface,
                        cmd,
                    )
                    .await
            }
        }
    }
}

////////////////////////////////////////////////////////////////////////////////
// tests

#[cfg(test)]
mod test {
    use super::*;
    type Result<T> = std::result::Result<T, anyhow::Error>;
    use crate::common::vars::{IS_USERSPACE_VAR, MAX_DOWNLOAD_SIZE_VAR, REVISION_VAR};
    use crate::file_resolver::test::TestResolver;
    use assembly_partitions_config::{BootloaderPartition, BootstrapPartition, PartitionsConfig};
    use camino::Utf8PathBuf;
    use ffx_flash_manifest::ManifestFile;
    use ffx_flash_manifest::v3::{FlashManifest as FlashManifestV3, Partition};
    use product_bundle::ProductBundleV2;
    use serde_json::{Value, from_str, json};
    use tempfile::NamedTempFile;
    use tokio::sync::mpsc;

    const UNKNOWN_VERSION: &'static str = r#"{
        "version": 99999,
        "manifest": "test"
    }"#;

    const MANIFEST: &'static str = r#"{
        "version": 1,
        "manifest": []
    }"#;

    const ARRAY_MANIFEST: &'static str = r#"[{
        "version": 1,
        "manifest": []
    }]"#;

    #[test]
    fn test_deserialization() -> Result<()> {
        let _manifest: ManifestFile = from_str(MANIFEST)?;
        Ok(())
    }

    #[test]
    fn test_serialization() -> Result<()> {
        let manifest = FlashManifestVersion::V3(FlashManifestV3 {
            hw_revision: "board".into(),
            product_matches: vec![],
            credentials: vec![],
            products: vec![],
        });
        let mut buf = Vec::new();
        manifest.write(&mut buf).unwrap();
        let str = String::from_utf8(buf).unwrap();
        assert_eq!(
            str,
            r#"{
  "manifest": {
    "hw_revision": "board"
  },
  "version": 3
}"#
        );
        Ok(())
    }

    #[test]
    fn test_serialization_v4() -> Result<()> {
        use assembly_partitions_config::UploadMethod;
        use ffx_flash_manifest::v4::FlashManifest as FlashManifestV4;
        let manifest = FlashManifestVersion::V4(FlashManifestV4 {
            v3: FlashManifestV3 {
                hw_revision: "board".into(),
                product_matches: vec![],
                credentials: vec![],
                products: vec![],
            },
            ssh_key_upload_method: Some(UploadMethod::Staged { command: "test".to_string() }),
        });
        let mut buf = Vec::new();
        manifest.write(&mut buf).unwrap();
        let str = String::from_utf8(buf).unwrap();
        assert_eq!(
            str,
            r#"{
  "manifest": {
    "hw_revision": "board",
    "ssh_key_upload_method": {
      "type": "staged",
      "command": "test"
    }
  },
  "version": 4
}"#
        );
        Ok(())
    }

    #[test]
    fn test_loading_unknown_version() {
        let manifest_contents = UNKNOWN_VERSION.to_string();
        let result = FlashManifestVersion::load(BufReader::new(manifest_contents.as_bytes()));
        assert!(result.is_err());
    }

    #[fuchsia::test]
    async fn test_loading_version_1() -> Result<()> {
        let manifest_contents = MANIFEST.to_string();
        FlashManifestVersion::load(BufReader::new(manifest_contents.as_bytes()))?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_loading_version_1_from_array() -> Result<()> {
        let manifest_contents = ARRAY_MANIFEST.to_string();
        FlashManifestVersion::load(BufReader::new(manifest_contents.as_bytes()))?;
        Ok(())
    }

    #[test]
    fn test_from_product_bundle_bootstrap_partitions() {
        let pb = ProductBundle::V2(ProductBundleV2 {
            product_name: String::default(),
            product_version: String::default(),
            partitions: PartitionsConfig {
                bootstrap_partitions: vec![BootstrapPartition {
                    name: "bootstrap_part".into(),
                    condition: None,
                    image: Utf8PathBuf::from("bootstrap_image"),
                }],
                bootloader_partitions: vec![BootloaderPartition {
                    name: Some("bootloader_part".into()),
                    image: Utf8PathBuf::from("bootloader_image"),
                    partition_type: "".into(),
                }],
                partitions: vec![],
                hardware_revision: String::default(),
                product_matches: vec![],
                unlock_credentials: vec![],
                ssh_key_upload_method: None,
            },
            sdk_version: String::default(),
            system_a: None,
            system_b: None,
            system_r: None,
            platform_tools_a: vec![],
            platform_tools_b: vec![],
            platform_tools_r: vec![],
            repositories: vec![],
            update_package_hash: None,
            virtual_devices_path: None,
            release_info: None,
        });
        let manifest = match FlashManifestVersion::from_product_bundle(&pb).unwrap() {
            FlashManifestVersion::V3(manifest) => manifest,
            _ => panic!("Expected a V3 FlashManifest"),
        };
        let bootstrap_product = manifest.products.iter().find(|&p| p.name == "bootstrap").unwrap();
        // The important piece here is that the bootstrap partition comes first.
        assert_eq!(
            bootstrap_product.bootloader_partitions,
            vec![
                Partition {
                    name: "bootstrap_part".into(),
                    path: "bootstrap_image".into(),
                    condition: None
                },
                Partition {
                    name: "bootloader_part".into(),
                    path: "bootloader_image".into(),
                    condition: None
                },
            ]
        )
    }

    #[test]
    fn test_from_product_bundle_v4() {
        use assembly_partitions_config::UploadMethod;
        let pb = ProductBundle::V2(ProductBundleV2 {
            product_name: String::default(),
            product_version: String::default(),
            partitions: PartitionsConfig {
                ssh_key_upload_method: Some(UploadMethod::Staged {
                    command: "oem custom-ssh".into(),
                }),
                ..Default::default()
            },
            sdk_version: String::default(),
            system_a: None,
            system_b: None,
            system_r: None,
            platform_tools_a: vec![],
            platform_tools_b: vec![],
            platform_tools_r: vec![],
            repositories: vec![],
            update_package_hash: None,
            virtual_devices_path: None,
            release_info: None,
        });

        let manifest = match FlashManifestVersion::from_product_bundle(&pb).unwrap() {
            FlashManifestVersion::V4(manifest) => manifest,
            _ => panic!("Expected a V4 FlashManifest"),
        };
        assert_eq!(
            manifest.ssh_key_upload_method,
            Some(UploadMethod::Staged { command: "oem custom-ssh".into() })
        );
    }

    #[fuchsia::test]
    async fn test_from_local_product_bundle_path_traversal() {
        use std::io::Write;
        use zip::CompressionMethod;
        use zip::write::SimpleFileOptions as FileOptions;

        let tmp_dir = tempfile::tempdir().unwrap();
        let zip_path = tmp_dir.path().join("traversal.zip");

        let file = File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = FileOptions::default().compression_method(CompressionMethod::Stored);

        let target_file_name = "ffx_fastboot_manifest_test_traversal_target.txt";
        let traversal_path = format!("../{}", target_file_name);

        zip.start_file(traversal_path, options).unwrap();
        zip.write_all(b"malicious content").unwrap();
        zip.finish().unwrap();

        let messenger = tokio::sync::mpsc::channel(1).0;
        let (_state, mut interface) = ffx_fastboot_interface::test::setup();
        let cmd = ManifestParams::default();

        let result = from_local_product_bundle(&messenger, zip_path, &mut interface, cmd).await;

        // This needs to be an error as there is no product_bundle.json
        assert!(result.is_err());

        let escaped_path = std::env::temp_dir().join(target_file_name);
        let escaped_exists = escaped_path.exists();
        if escaped_exists {
            std::fs::remove_file(&escaped_path).unwrap();
        }
        assert!(!escaped_exists, "File escaped to {}", escaped_path.display());
    }

    #[derive(Default)]
    struct NoWipeScenario<'a> {
        bootloader_partitions: &'a [&'a str],
        partitions: &'a [&'a str],
        skip_partitions: &'a [&'a str],
        initial_vars: &'a [(&'a str, &'a str)],
        no_bootloader_reboot: bool,
        fxfs_partition: Option<&'a str>,
        fastboot_reboot_stays_in_bootloader: bool,
        ssh_key: bool,
    }

    struct NoWipeOutcome {
        result: std::result::Result<(), FfxFastbootError>,
        events: Vec<Event>,
        bootloader_reboots: usize,
        fastboot_reboots: usize,
        set_actives: Vec<String>,
        set_actives_in_userspace: Vec<String>,
        continue_boots: usize,
        continue_boot_timeouts: Vec<Duration>,
        oem_commands: Vec<String>,
        staged_files: Vec<String>,
    }

    impl NoWipeOutcome {
        fn steps(&self) -> Vec<String> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::FlashPartition { partition_name } => {
                        Some(format!("flash:{partition_name}"))
                    }
                    Event::RebootStarted => Some("reboot:bootloader".to_string()),
                    Event::RebootFastbootStarted => Some("reboot:fastboot".to_string()),
                    _ => None,
                })
                .collect()
        }
    }

    impl NoWipeScenario<'_> {
        async fn run(self) -> NoWipeOutcome {
            let total = self.bootloader_partitions.len() + self.partitions.len();
            let tmp_img_files: Vec<_> =
                (0..total).map(|_| NamedTempFile::new().expect("tmp access failed")).collect();
            let paths: Vec<_> = tmp_img_files
                .iter()
                .map(|tmp| tmp.path().to_str().expect("non-unicode tmp path"))
                .collect();
            let ssh_file = self.ssh_key.then(|| NamedTempFile::new().expect("tmp access failed"));
            let ssh_key = ssh_file.as_ref().map(|tmp| tmp.path().to_string_lossy().to_string());
            let bl_json: Vec<_> = self
                .bootloader_partitions
                .iter()
                .enumerate()
                .map(|(i, name)| json!([name, paths[i]]))
                .collect();
            let part_json: Vec<_> = self
                .partitions
                .iter()
                .enumerate()
                .map(|(i, name)| json!([name, paths[self.bootloader_partitions.len() + i]]))
                .collect();
            let manifest = json!({
                "hw_revision": "zedboot",
                "products": [
                    {
                        "name": "zedboot",
                        "bootloader_partitions": bl_json,
                        "partitions": part_json,
                        "oem_files": []
                    }
                ]
            });
            let v2: FlashManifestV2 = from_str(&manifest.to_string()).expect("parse manifest");
            let (state, mut proxy) = ffx_fastboot_interface::test::setup();
            {
                let mut state = state.lock().unwrap();
                state.set_var(REVISION_VAR.to_string(), "zedboot".to_string());
                state.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
                state.set_multiple_vars(self.initial_vars.iter().copied());
                state.fastboot_reboot_stays_in_bootloader =
                    self.fastboot_reboot_stays_in_bootloader;
            }

            let (client, mut server) = mpsc::channel(100);
            let result = flash_no_wipe(
                &v2,
                self.fxfs_partition,
                &client,
                &mut TestResolver::new(),
                &mut proxy,
                ManifestParams {
                    product: "zedboot".to_string(),
                    skip_partitions: self.skip_partitions.iter().map(|s| s.to_string()).collect(),
                    no_bootloader_reboot: self.no_bootloader_reboot,
                    no_wipe: true,
                    ssh_key,
                    ..Default::default()
                },
            )
            .await;
            drop(client);

            let mut events = vec![];
            while let Some(event) = server.recv().await {
                events.push(event);
            }
            let state = state.lock().unwrap();
            NoWipeOutcome {
                result,
                events,
                bootloader_reboots: state.bootloader_reboots,
                fastboot_reboots: state.fastboot_reboots,
                set_actives: state.set_actives.clone(),
                set_actives_in_userspace: state.set_actives_in_userspace.clone(),
                continue_boots: state.continue_boots,
                continue_boot_timeouts: state.continue_boot_timeouts.clone(),
                oem_commands: state.oem_commands.clone(),
                staged_files: state.staged_files.clone(),
            }
        }
    }

    #[fuchsia::test]
    async fn test_no_wipe_happy_path() {
        let out = NoWipeScenario {
            bootloader_partitions: &["fake_firmware_a"],
            partitions: &["boot_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            fxfs_partition: Some("super"),
            ssh_key: true,
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe flash");
        assert_eq!(
            out.steps(),
            vec![
                "flash:fake_firmware_a",
                "reboot:bootloader",
                "flash:boot_a",
                "reboot:fastboot",
                "flash:blob",
            ]
        );
        assert_eq!(out.fastboot_reboots, 1);
        assert_eq!(out.set_actives, vec!["a"]);
        assert!(out.set_actives_in_userspace.is_empty());
        assert_eq!(out.continue_boots, 1);
        assert_eq!(out.continue_boot_timeouts, vec![Duration::seconds(120)]);
        assert!(out.oem_commands.is_empty());
        assert!(out.staged_files.is_empty());
    }

    #[fuchsia::test]
    async fn test_no_wipe_without_bootloader_partitions_sets_active_before_reboot_fastboot() {
        let out = NoWipeScenario {
            partitions: &["boot_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            fxfs_partition: Some("super"),
            ssh_key: true,
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe flash");
        assert_eq!(out.steps(), vec!["flash:boot_a", "reboot:fastboot", "flash:blob"]);
        assert_eq!(out.bootloader_reboots, 0);
        assert_eq!(out.fastboot_reboots, 1);
        assert_eq!(out.set_actives, vec!["a"]);
        assert!(
            out.set_actives_in_userspace.is_empty(),
            "set_active must run in the bootloader before reboot-fastboot"
        );
        assert_eq!(out.continue_boots, 1);
        assert_eq!(out.continue_boot_timeouts, vec![Duration::seconds(120)]);
        assert!(out.oem_commands.is_empty());
        assert!(out.staged_files.is_empty());
    }

    #[fuchsia::test]
    async fn test_no_wipe_without_fxfs_partition_errors_before_flashing() {
        let out = NoWipeScenario {
            bootloader_partitions: &["fake_firmware_a"],
            partitions: &["boot_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            ..Default::default()
        }
        .run()
        .await;
        assert!(matches!(out.result, Err(FfxFastbootError::NoWipeMissingFxfs)));
        assert!(out.steps().is_empty());
    }

    #[fuchsia::test]
    async fn test_no_wipe_fails_when_reboot_fastboot_stays_in_bootloader() {
        let out = NoWipeScenario {
            bootloader_partitions: &["fake_firmware_a"],
            partitions: &["boot_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            fxfs_partition: Some("super"),
            fastboot_reboot_stays_in_bootloader: true,
            ..Default::default()
        }
        .run()
        .await;
        assert!(matches!(out.result, Err(FfxFastbootError::NoWipeNotInUserspaceFastboot)));
        let steps = out.steps();
        assert!(!steps.iter().any(|s| s == "flash:blob"));
        assert!(!steps.iter().any(|s| s == "flash:super"));
    }

    #[fuchsia::test]
    async fn test_no_wipe_with_skipped_fxfs_partition_skips_reboot_fastboot() {
        let out = NoWipeScenario {
            bootloader_partitions: &["fake_firmware_a"],
            partitions: &["boot_a", "super"],
            skip_partitions: &["super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            fxfs_partition: Some("super"),
            ssh_key: true,
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe with skipped fxfs");
        assert_eq!(out.steps(), vec!["flash:fake_firmware_a", "reboot:bootloader", "flash:boot_a"]);
        assert_eq!(out.fastboot_reboots, 0);
        assert_eq!(out.set_actives, vec!["a"]);
        assert!(out.set_actives_in_userspace.is_empty());
        assert_eq!(out.continue_boots, 1);
        assert!(out.continue_boot_timeouts.is_empty());
        assert!(out.oem_commands.is_empty());
        assert!(out.staged_files.is_empty());
    }

    #[fuchsia::test]
    async fn test_no_wipe_in_userspace_skips_reboot_fastboot() {
        let out = NoWipeScenario {
            partitions: &["zircon_a", "vbmeta_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "yes")],
            fxfs_partition: Some("super"),
            ssh_key: true,
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe in userspace fastboot");
        assert_eq!(out.steps(), vec!["flash:zircon_a", "flash:vbmeta_a", "flash:blob"]);
        assert_eq!(out.bootloader_reboots, 0);
        assert_eq!(out.fastboot_reboots, 0);
        assert_eq!(out.set_actives, vec!["a"]);
        assert_eq!(out.continue_boots, 1);
        assert_eq!(out.continue_boot_timeouts, vec![Duration::seconds(120)]);
        assert!(out.oem_commands.is_empty());
        assert!(out.staged_files.is_empty());
    }

    #[fuchsia::test]
    async fn test_no_wipe_in_userspace_redirects_custom_fxfs_partition_to_blob() {
        let out = NoWipeScenario {
            partitions: &["zircon_a", "vbmeta_a", "custom_fxfs"],
            initial_vars: &[(IS_USERSPACE_VAR, "yes")],
            fxfs_partition: Some("custom_fxfs"),
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe with custom fxfs partition in userspace fastboot");
        assert_eq!(out.steps(), vec!["flash:zircon_a", "flash:vbmeta_a", "flash:blob"]);
        assert_eq!(out.bootloader_reboots, 0);
        assert_eq!(out.fastboot_reboots, 0);
        assert_eq!(out.set_actives, vec!["a"]);
        assert_eq!(out.continue_boots, 1);
        assert_eq!(out.continue_boot_timeouts, vec![Duration::seconds(120)]);
    }

    #[fuchsia::test]
    async fn test_no_wipe_with_no_bootloader_reboot_sets_active_before_reboot_fastboot() {
        let out = NoWipeScenario {
            bootloader_partitions: &["fake_firmware_a"],
            partitions: &["boot_a", "super"],
            initial_vars: &[(IS_USERSPACE_VAR, "no")],
            no_bootloader_reboot: true,
            fxfs_partition: Some("super"),
            ssh_key: true,
            ..Default::default()
        }
        .run()
        .await;
        out.result.as_ref().expect("no-wipe with no_bootloader_reboot");
        assert_eq!(
            out.steps(),
            vec!["flash:fake_firmware_a", "flash:boot_a", "reboot:fastboot", "flash:blob"]
        );
        assert_eq!(out.bootloader_reboots, 0);
        assert_eq!(out.fastboot_reboots, 1);
        assert_eq!(out.set_actives, vec!["a"]);
        assert!(
            out.set_actives_in_userspace.is_empty(),
            "set_active must run in the bootloader before reboot-fastboot"
        );
        assert_eq!(out.continue_boots, 1);
        assert_eq!(out.continue_boot_timeouts, vec![Duration::seconds(120)]);
        assert!(out.oem_commands.is_empty());
        assert!(out.staged_files.is_empty());
    }

    #[fuchsia::test]
    async fn test_from_path_rejects_no_wipe() {
        let manifest_file = NamedTempFile::new().expect("tmp access failed");
        let (_, mut interface) = ffx_fastboot_interface::test::setup();
        let (tx, _rx) = mpsc::channel(4);
        let res = from_path(
            &tx,
            manifest_file.path().to_path_buf(),
            &mut interface,
            ManifestParams { no_wipe: true, ..Default::default() },
        )
        .await;
        assert!(matches!(res, Err(FfxFastbootError::NoWipeRequiresProductBundle)));
    }

    #[fuchsia::test]
    async fn test_from_local_product_bundle_no_wipe() {
        async fn run_bundle(
            no_wipe: bool,
            image_name: &str,
            partitions: Value,
            system_a_entry: impl FnOnce(&str) -> Value,
        ) -> (std::result::Result<(), FfxFastbootError>, Vec<String>, usize) {
            let dir = tempfile::tempdir().unwrap();
            let dir_utf8 = Utf8PathBuf::try_from(dir.path().to_path_buf()).unwrap();
            let img_path = dir_utf8.join(image_name);
            std::fs::write(&img_path, b"img").unwrap();
            let pb: ProductBundleV2 = serde_json::from_value(json!({
                "product_name": "test",
                "product_version": "0.1",
                "sdk_version": "0.1",
                "release_info": null,
                "partitions": {
                    "hardware_revision": "board",
                    "bootstrap_partitions": [],
                    "bootloader_partitions": [],
                    "partitions": partitions,
                    "unlock_credentials": []
                },
                "system_a": [system_a_entry(img_path.as_str())]
            }))
            .expect("parse product bundle");
            ProductBundle::V2(pb).write(&dir_utf8).expect("write product bundle");

            let (state, mut interface) = ffx_fastboot_interface::test::setup();
            {
                let mut state = state.lock().unwrap();
                state.set_var(IS_USERSPACE_VAR.to_string(), "no".to_string());
                state.set_var(REVISION_VAR.to_string(), "board".to_string());
                state.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
            }
            let (tx, mut rx) = mpsc::channel(32);
            let res = from_local_product_bundle(
                &tx,
                dir.path().to_path_buf(),
                &mut interface,
                ManifestParams { no_wipe, ..Default::default() },
            )
            .await;
            drop(tx);
            let mut flashed = vec![];
            while let Some(event) = rx.recv().await {
                if let Event::FlashPartition { partition_name } = event {
                    flashed.push(partition_name);
                }
            }
            let fastboot_reboots = state.lock().unwrap().fastboot_reboots;
            (res, flashed, fastboot_reboots)
        }

        let fxfs_entry = |path: &str| {
            json!({
                "type": "blk",
                "name": "fxfs.fastboot",
                "path": path,
                "contents": {
                    "packages": { "base": [], "cache": [] },
                    "maximum_contents_size": null
                }
            })
        };

        let (res, flashed, fastboot_reboots) = run_bundle(
            true,
            "fxfs.sparse.blk",
            json!([{ "type": "Fxfs", "name": "super" }]),
            fxfs_entry,
        )
        .await;
        res.expect("no-wipe flash from local product bundle");
        assert!(flashed.iter().any(|p| p == "blob"), "expected blob flash, got {flashed:?}");
        assert!(!flashed.iter().any(|p| p == "super"), "did not expect super flash: {flashed:?}");
        assert_eq!(fastboot_reboots, 1);

        let (res, flashed, fastboot_reboots) = run_bundle(
            false,
            "fxfs.sparse.blk",
            json!([{ "type": "Fxfs", "name": "super" }]),
            fxfs_entry,
        )
        .await;
        res.expect("default flash from local product bundle");
        assert!(flashed.iter().any(|p| p == "super"), "expected super flash, got {flashed:?}");
        assert!(!flashed.iter().any(|p| p == "blob"), "did not expect blob flash: {flashed:?}");
        assert_eq!(fastboot_reboots, 0);

        let (res, flashed, _) = run_bundle(
            true,
            "fvm.fastboot.blk",
            json!([
                { "type": "FVM", "name": "fvm" },
                { "type": "Fxfs", "name": "super" }
            ]),
            |path| {
                json!({
                    "type": "blk",
                    "name": "fvm.fastboot",
                    "path": path
                })
            },
        )
        .await;
        assert!(matches!(res, Err(FfxFastbootError::NoWipeMissingFxfs)));
        assert!(flashed.is_empty(), "expected no flashes on error, got {flashed:?}");
    }
}
