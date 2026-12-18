// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::args::StartCommand;
use discovery::gce_watcher;
use ffx_config::EnvironmentContext;
use ffx_gce::{
    AdvancedMachineFeatures, AttachedDisk, AttachedDiskInitializeParams, DEFAULT_GCE_DISK_SIZE,
    GCE_VBMETA_KEY_CONFIG, GCE_VBMETA_METADATA_CONFIG, GceClient, GceContext, GceTunnel,
    GceTunnelConfig, GuestOsFeature, Image, Instance, Metadata, MetadataItem, NetworkInterface,
    RawDisk, StartResult, VbmetaKeys, compute_bundle_hash, gce_vm_shape, generate_instance_name,
    normalize_machine_type, normalize_network, prepare_gce_disk_archive,
    product_bundle_architecture, read_gce_ssh_pubkey, resolve_enable_nested_virtualization,
    resolve_instance_labels, resolve_instance_scheduling, resolve_machine_type, resolve_network,
    resolve_skip_firewall_check, resolve_ssh_ingress_source_ranges, resolve_ssh_tunnel_mode,
    resolve_subnetwork, validate_nested_virtualization,
};
use ffx_writer::{MachineWriter, ToolIO as _};
use fho::{FfxMain, FfxTool, Result, return_user_error, user_error};
use prettytable::format::FormatBuilder;
use prettytable::{Table, row};
use std::io::Write;
use std::path::{Path, PathBuf};

const DEFAULT_BUCKET_SUFFIX: &str = "fuchsia-images";
const IMAGE_SERIAL_PREFIX: &str = "fuchsia-serial:";
const DEFAULT_DISK_SIZE_GB: i64 = (DEFAULT_GCE_DISK_SIZE / (1024 * 1024 * 1024)) as i64;
const DEFAULT_SERIAL_PORT: u32 = 1;

#[derive(Debug, FfxTool)]
pub struct StartTool {
    #[command]
    cmd: StartCommand,
    context: EnvironmentContext,
}

impl FfxMain for StartTool {
    type Writer = MachineWriter<StartResult>;
    type Error = fho::Error;

    async fn main(self, mut writer: Self::Writer) -> Result<()> {
        let instance_name = self
            .cmd
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(generate_instance_name);
        gce_watcher::Instance::validate_name(&instance_name).map_err(|e| user_error!("{e}"))?;
        let enable_nested_virtualization = resolve_enable_nested_virtualization(
            &self.context,
            self.cmd.enable_nested_virtualization,
        )
        .map_err(|e| user_error!("{e}"))?;

        let gce =
            GceContext::new(self.context.clone(), self.cmd.project.clone(), self.cmd.zone.clone())
                .await
                .map_err(|e| user_error!("{e}"))?;
        let instance = gce_watcher::Instance::new(&gce.project, &gce.zone, &instance_name)
            .map_err(|e| user_error!("{e}"))?;

        let (running_inst, instance_serial) = match gce
            .client
            .get_instance(&instance.project, &instance.zone, &instance.name)
            .await
            .map_err(|e| user_error!("Failed to query GCE instance '{}': {e}", instance.name))?
        {
            Some(inst) => {
                let existing_serial = extract_instance_serial(&inst);
                match decide_existing_instance_action(
                    &inst,
                    &instance.name,
                    enable_nested_virtualization,
                )? {
                    ExistingInstanceAction::ReuseRunning => {
                        writeln!(
                            writer.stderr(),
                            "Instance '{}' is already running in zone '{}'.",
                            instance.name,
                            instance.zone
                        )?;
                        (inst, existing_serial)
                    }
                    ExistingInstanceAction::StartStopped => {
                        writeln!(
                            writer.stderr(),
                            "Starting existing stopped instance '{}' in zone '{}'...",
                            instance.name,
                            instance.zone
                        )?;
                        let op = gce
                            .client
                            .start_instance(&instance.project, &instance.zone, &instance.name)
                            .await
                            .map_err(|e| {
                                user_error!("Failed to start instance '{}': {e}", instance.name)
                            })?;
                        gce.client
                            .wait_for_zone_operation(&instance.project, &instance.zone, &op)
                            .await
                            .map_err(|e| {
                                user_error!(
                                    "Failed waiting for instance '{}' to start: {e}",
                                    instance.name
                                )
                            })?;
                        let updated = gce
                            .client
                            .get_instance(&instance.project, &instance.zone, &instance.name)
                            .await
                            .map_err(|e| {
                                user_error!(
                                    "Failed to query started instance '{}': {e}",
                                    instance.name
                                )
                            })?
                            .ok_or_else(|| {
                                user_error!(
                                    "Instance '{}' was not found after starting",
                                    instance.name
                                )
                            })?;
                        (updated, existing_serial)
                    }
                }
            }
            None => {
                self.create_new_instance(&gce, &instance, enable_nested_virtualization, &mut writer)
                    .await?
            }
        };

        writeln!(
            writer.stderr(),
            "Establishing local SSH tunnel to '{}' ({})...",
            instance.name,
            instance.zone
        )?;
        let tunnel_config =
            build_tunnel_config(&self.context, &instance, &running_inst, instance_serial)?;

        let tunnel_data = GceTunnel::start_tunnel_with_config(&self.context, tunnel_config)
            .await
            .map_err(|e| user_error!("{e}"))?;

        let result = build_start_result(&instance, &running_inst, tunnel_data.ssh_port);

        output_start_result(&result, &mut writer)?;
        writer.flush()?;

        if self.cmd.serial {
            writeln!(
                writer.stderr(),
                "Streaming serial console output for '{}' (Ctrl-C to exit)...",
                instance.name
            )?;
            super::serial::stream_serial_output(
                &gce,
                &instance,
                DEFAULT_SERIAL_PORT,
                None,
                true,
                &mut writer,
            )
            .await?;
        }

        Ok(())
    }
}

impl StartTool {
    async fn create_new_instance(
        &self,
        gce: &GceContext,
        instance: &gce_watcher::Instance,
        enable_nested_virtualization: bool,
        writer: &mut MachineWriter<StartResult>,
    ) -> Result<(Instance, Option<String>)> {
        // Resolve and validate local configuration before synthesizing/uploading any disk image so
        // misconfigurations fail immediately.
        let tunnel_mode = resolve_ssh_tunnel_mode(&self.context).map_err(|e| user_error!("{e}"))?;
        let skip_firewall_check =
            resolve_skip_firewall_check(&self.context, self.cmd.skip_firewall_check)
                .map_err(|e| user_error!("{e}"))?;
        let (network, network_is_explicit) =
            resolve_network(&self.context, self.cmd.network.as_deref());
        let subnetwork =
            resolve_subnetwork(&self.context, self.cmd.subnetwork.as_deref(), &instance.zone);
        let ssh_ingress_source_ranges =
            resolve_ssh_ingress_source_ranges(&self.context, tunnel_mode);
        let labels = resolve_instance_labels(&self.context, &self.cmd.label)
            .map_err(|e| user_error!("{e}"))?;
        let scheduling =
            resolve_instance_scheduling(&self.context, self.cmd.max_run_duration_seconds)
                .map_err(|e| user_error!("{e}"))?;

        let pb_path =
            resolve_product_bundle(&self.context, self.cmd.product_bundle.as_deref()).await?;
        let vbmeta_keys = resolve_vbmeta_keys(
            &self.context,
            self.cmd.vbmeta_key.clone(),
            self.cmd.vbmeta_metadata.clone(),
        )?;
        let bucket = gce.resolve_bucket(self.cmd.bucket.as_deref(), DEFAULT_BUCKET_SUFFIX);

        // The VM shape has to match the image, so resolve the architecture before either the
        // image or the instance is created.
        let arch = product_bundle_architecture(&pb_path)
            .map_err(|e| user_error!("Failed to determine product bundle architecture: {e}"))?;
        let shape = gce_vm_shape(arch).map_err(|e| user_error!("{e}"))?;
        let machine_type =
            resolve_machine_type(&self.context, self.cmd.machine_type.as_deref(), shape);
        let machine_type_url = normalize_machine_type(&instance.zone, &machine_type)
            .ok_or_else(|| user_error!("Invalid GCE machine type '{machine_type}'."))?;
        if enable_nested_virtualization {
            validate_nested_virtualization(arch, &machine_type).map_err(|e| user_error!("{e}"))?;
        }

        // The key is baked into the image and set as instance metadata, so without it the VM
        // would boot but never be reachable over SSH.
        let ssh_pubkey = read_gce_ssh_pubkey(&self.context)
            .map_err(|e| user_error!("Failed to load SSH public key: {e}"))?
            .ok_or_else(|| {
                user_error!(
                    "No SSH public key is configured, so the GCE VM would be unreachable. Run \
                     `ffx config check-ssh-keys --create`."
                )
            })?;

        let bundle_hash = compute_bundle_hash(&pb_path, &ssh_pubkey, vbmeta_keys.as_ref())
            .map_err(|e| user_error!("Failed to compute product bundle hash: {e}"))?;
        let image_name = format!("fuchsia-image-{bundle_hash}");

        let image_serial = match gce
            .client
            .get_image(&instance.project, &image_name)
            .await
            .map_err(|e| user_error!("Failed to query GCE image '{image_name}': {e}"))?
        {
            Some(existing_img) => {
                let existing_serial =
                    extract_serial_from_description(existing_img.description.as_deref());
                if self.cmd.reuse_image || existing_serial.is_some() {
                    writeln!(
                        writer.stderr(),
                        "Reusing existing GCE image '{image_name}' in project '{}'...",
                        instance.project
                    )?;
                    existing_serial
                } else {
                    writeln!(
                        writer.stderr(),
                        "Replacing legacy GCE image '{image_name}' without serial metadata..."
                    )?;
                    let del_op =
                        gce.client.delete_image(&instance.project, &image_name).await.map_err(
                            |e| user_error!("Failed to delete legacy image '{image_name}': {e}"),
                        )?;
                    gce.client
                        .wait_for_global_operation(&instance.project, &del_op)
                        .await
                        .map_err(|e| {
                            user_error!(
                                "Failed waiting for legacy image '{image_name}' deletion: {e}"
                            )
                        })?;
                    Some(
                        self.build_and_register_image(
                            gce,
                            instance,
                            &pb_path,
                            vbmeta_keys.as_ref(),
                            &bucket,
                            &image_name,
                            shape.image_architecture,
                            writer,
                        )
                        .await?,
                    )
                }
            }
            None => Some(
                self.build_and_register_image(
                    gce,
                    instance,
                    &pb_path,
                    vbmeta_keys.as_ref(),
                    &bucket,
                    &image_name,
                    shape.image_architecture,
                    writer,
                )
                .await?,
            ),
        };

        match decide_firewall_check(skip_firewall_check, network_is_explicit, subnetwork.as_deref())
        {
            FirewallCheckDecision::Check => {
                gce.client
                    .ensure_ssh_firewall_rule_with_ranges(
                        &instance.project,
                        &network,
                        &ssh_ingress_source_ranges,
                        writer.stderr(),
                    )
                    .await
                    .map_err(|e| user_error!("Failed to configure SSH firewall rule: {e}"))?;
            }
            FirewallCheckDecision::SkippedByConfig => {}
            FirewallCheckDecision::SkippedSubnetworkOnly => {
                writeln!(
                    writer.stderr(),
                    "Skipping SSH firewall check because a subnetwork was specified without an \
                     explicit network; pass `--network` to verify firewall rules on that VPC."
                )?;
            }
        }

        let mut metadata_items = vec![
            MetadataItem { key: "serial-port-enable".to_string(), value: "true".to_string() },
            MetadataItem { key: "ssh-keys".to_string(), value: format!("fuchsia:{ssh_pubkey}") },
        ];
        if let Some(ref serial) = image_serial {
            metadata_items
                .push(MetadataItem { key: "fuchsia-serial".to_string(), value: serial.clone() });
        }

        let new_instance = Instance {
            name: Some(instance.name.clone()),
            machine_type: Some(machine_type_url),
            disks: vec![AttachedDisk {
                boot: true,
                auto_delete: true,
                initialize_params: Some(AttachedDiskInitializeParams {
                    source_image: Some(format!(
                        "projects/{}/global/images/{image_name}",
                        instance.project
                    )),
                    disk_size_gb: Some(DEFAULT_DISK_SIZE_GB),
                }),
                interface: None,
            }],
            network_interfaces: vec![build_network_interface(
                &network,
                network_is_explicit,
                subnetwork,
                shape.nic_type,
            )],
            metadata: Some(Metadata { items: metadata_items }),
            labels,
            scheduling,
            advanced_machine_features: build_advanced_machine_features(
                enable_nested_virtualization,
            ),
            ..Default::default()
        };

        if enable_nested_virtualization {
            writeln!(
                writer.stderr(),
                "Creating GCE instance '{}' ({machine_type}, nested virtualization enabled) in \
                 zone '{}'...",
                instance.name,
                instance.zone
            )?;
        } else {
            writeln!(
                writer.stderr(),
                "Creating GCE instance '{}' ({machine_type}) in zone '{}'...",
                instance.name,
                instance.zone
            )?;
        }
        let insert_op = gce
            .client
            .insert_instance(&instance.project, &instance.zone, &new_instance)
            .await
            .map_err(|e| {
                // Not every machine type is offered in every zone, which is especially easy to
                // hit with the arm64 default.
                user_error!(
                    "Failed to create GCE instance '{}': {e}\nCheck that '{machine_type}' is \
                     offered there with `gcloud compute machine-types list --project={} \
                     --zones={} --filter=\"name={machine_type}\"`.",
                    instance.name,
                    instance.project,
                    instance.zone
                )
            })?;
        gce.client
            .wait_for_zone_operation(&instance.project, &instance.zone, &insert_op)
            .await
            .map_err(|e| {
                user_error!("Failed waiting for GCE instance '{}' creation: {e}", instance.name)
            })?;

        let created = gce
            .client
            .get_instance(&instance.project, &instance.zone, &instance.name)
            .await
            .map_err(|e| {
                user_error!("Failed to fetch created GCE instance '{}': {e}", instance.name)
            })?
            .ok_or_else(|| user_error!("Created GCE instance '{}' was not found", instance.name))?;
        Ok((created, image_serial))
    }

    async fn build_and_register_image(
        &self,
        gce: &GceContext,
        instance: &gce_watcher::Instance,
        pb_path: &std::path::Path,
        vbmeta_keys: Option<&VbmetaKeys>,
        bucket: &str,
        image_name: &str,
        image_arch: &str,
        writer: &mut MachineWriter<StartResult>,
    ) -> Result<String> {
        let archive_dir = tempfile::tempdir().map_err(|e| {
            user_error!("Failed to create temporary directory for image archive: {e}")
        })?;
        let tar_gz_path = archive_dir.path().join("disk.tar.gz");

        writeln!(
            writer.stderr(),
            "Synthesizing UEFI GPT disk image from '{}'...",
            pb_path.display()
        )?;
        let serial = prepare_gce_disk_archive(&self.context, pb_path, vbmeta_keys, &tar_gz_path)
            .map_err(|e| user_error!("Failed to prepare GCE disk archive: {e}"))?;

        let object_name = gcs_image_object_name(image_name, &instance.name, &serial);
        writeln!(writer.stderr(), "Uploading disk archive to gs://{bucket}/{object_name}...")?;
        gce.client.ensure_bucket(&instance.project, bucket).await.map_err(|e| {
            user_error!(
                "Failed to ensure GCS bucket '{bucket}' in project '{}': {e}",
                instance.project
            )
        })?;
        let mut active_bucket = bucket;
        if let Err(err) = gce.client.upload_gcs_file(bucket, &object_name, &tar_gz_path).await {
            if !err.is_forbidden_or_not_found()
                || gce.has_explicit_bucket(self.cmd.bucket.as_deref())
                || bucket == instance.project
            {
                return Err(user_error!(
                    "Failed to upload disk image to gs://{bucket}/{object_name}: {err}"
                ));
            }
            let fallback = instance.project.as_str();
            writeln!(
                writer.stderr(),
                "Bucket 'gs://{bucket}' is unavailable; \
                 falling back to gs://{fallback}/{object_name}..."
            )?;
            gce.client.ensure_bucket(&instance.project, fallback).await.map_err(|e| {
                user_error!(
                    "Failed to ensure GCS bucket '{fallback}' in project '{}': {e}",
                    instance.project
                )
            })?;
            gce.client.upload_gcs_file(fallback, &object_name, &tar_gz_path).await.map_err(
                |e| {
                    user_error!("Failed to upload disk image to gs://{fallback}/{object_name}: {e}")
                },
            )?;
            active_bucket = fallback;
        }

        writeln!(writer.stderr(), "Registering GCE custom image '{image_name}'...")?;
        let image = Image {
            name: Some(image_name.to_string()),
            description: Some(format!("{IMAGE_SERIAL_PREFIX}{serial}")),
            architecture: Some(image_arch.to_string()),
            raw_disk: Some(RawDisk {
                source: format!("https://storage.googleapis.com/{active_bucket}/{object_name}"),
            }),
            guest_os_features: vec![
                GuestOsFeature { feature_type: "UEFI_COMPATIBLE".to_string() },
                GuestOsFeature { feature_type: "GVNIC".to_string() },
            ],
            ..Default::default()
        };
        let register_result = async {
            let op = gce
                .client
                .insert_image(&instance.project, &image)
                .await
                .map_err(|e| user_error!("Failed to register GCE image '{image_name}': {e}"))?;
            gce.client.wait_for_global_operation(&instance.project, &op).await.map_err(|e| {
                user_error!("Failed waiting for GCE image '{image_name}' registration: {e}")
            })
        }
        .await;

        cleanup_gcs_image_archive(&gce.client, active_bucket, &object_name, writer.stderr()).await;

        register_result?;
        Ok(serial)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingInstanceAction {
    ReuseRunning,
    StartStopped,
}

fn decide_existing_instance_action(
    inst: &Instance,
    instance_name: &str,
    enable_nested_virtualization: bool,
) -> Result<ExistingInstanceAction> {
    let action = match inst.status.as_deref() {
        Some("RUNNING") => ExistingInstanceAction::ReuseRunning,
        Some("TERMINATED" | "STOPPED") => ExistingInstanceAction::StartStopped,
        Some(other) => {
            return_user_error!(
                "Instance '{instance_name}' is in transitional state '{other}'. Wait a few \
                 seconds and run `ffx gce start` again, or run `ffx gce stop {instance_name}` \
                 to delete it and start over."
            );
        }
        None => {
            return_user_error!(
                "GCE did not report a status for instance '{instance_name}'. Check it with \
                 `ffx gce show {instance_name}`."
            );
        }
    };

    if enable_nested_virtualization && !inst.is_nested_virtualization_enabled() {
        return_user_error!(
            "Existing GCE instance '{instance_name}' does not have nested virtualization \
             enabled, and `ffx gce start` does not enable it in place. Delete and recreate it \
             with `ffx gce stop {instance_name}` and `ffx gce start --name {instance_name} \
             --enable-nested-virtualization`, or pass another `--name`."
        );
    }

    Ok(action)
}

fn build_advanced_machine_features(
    enable_nested_virtualization: bool,
) -> Option<AdvancedMachineFeatures> {
    enable_nested_virtualization
        .then_some(AdvancedMachineFeatures { enable_nested_virtualization: Some(true) })
}

fn build_tunnel_config(
    context: &EnvironmentContext,
    instance: &gce_watcher::Instance,
    running_inst: &Instance,
    instance_serial: Option<String>,
) -> Result<GceTunnelConfig> {
    let mut tunnel_config =
        GceTunnelConfig::new(context, &instance.project, &instance.zone, &instance.name)
            .map_err(|e| user_error!("{e}"))?
            .with_enable_nested_virtualization(running_inst.is_nested_virtualization_enabled());
    if let Some(serial) = instance_serial {
        tunnel_config = tunnel_config.with_serial_number(serial);
    }
    Ok(tunnel_config)
}

fn build_start_result(
    instance: &gce_watcher::Instance,
    running_inst: &Instance,
    ssh_port: u16,
) -> StartResult {
    StartResult {
        name: instance.name.clone(),
        project: instance.project.clone(),
        zone: instance.zone.clone(),
        status: running_inst.status.clone().unwrap_or_else(|| "RUNNING".to_string()),
        internal_ip: running_inst.internal_ip().map(str::to_owned),
        external_ip: running_inst.external_ip().map(str::to_owned),
        ssh_port: Some(ssh_port),
        enable_nested_virtualization: Some(running_inst.is_nested_virtualization_enabled()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirewallCheckDecision {
    /// Inspect and ensure an SSH ingress firewall rule exists on the resolved VPC network.
    Check,
    /// Explicitly skipped via `--skip-firewall-check` or `gce.skip_firewall_check`.
    SkippedByConfig,
    /// Skipped because a subnetwork was provided without an explicit network override, so Compute
    /// Engine infers the VPC network from the subnetwork instead of using `default`.
    SkippedSubnetworkOnly,
}

fn decide_firewall_check(
    skip_firewall_check: bool,
    network_is_explicit: bool,
    subnetwork: Option<&str>,
) -> FirewallCheckDecision {
    if skip_firewall_check {
        FirewallCheckDecision::SkippedByConfig
    } else if !network_is_explicit && subnetwork.is_some() {
        FirewallCheckDecision::SkippedSubnetworkOnly
    } else {
        FirewallCheckDecision::Check
    }
}

/// Builds a unique GCS archive object name for an image upload while keeping `image_name`
/// deterministic.
///
/// Including `instance_name` and a per-upload random token prevents concurrent `ffx gce start`
/// runs importing the same product bundle from overwriting or deleting each other's source
/// tarball during [`cleanup_gcs_image_archive`].
fn gcs_image_object_name(image_name: &str, instance_name: &str, upload_token: &str) -> String {
    let token = upload_token.trim().to_ascii_lowercase();
    format!("{image_name}-{instance_name}-{token}.tar.gz")
}

fn build_network_interface(
    network: &str,
    network_is_explicit: bool,
    subnetwork: Option<String>,
    nic_type: &str,
) -> NetworkInterface {
    // When a subnetwork is specified without an explicit network override, omit `network` so
    // Compute Engine infers the VPC network from the subnetwork (supporting custom and Shared
    // VPCs without colliding with `global/networks/default`).
    let nic_network = if network_is_explicit || subnetwork.is_none() {
        Some(normalize_network(network))
    } else {
        None
    };
    NetworkInterface {
        network: nic_network,
        subnetwork,
        network_ip: None,
        access_configs: Vec::new(),
        nic_type: Some(nic_type.to_string()),
    }
}

async fn cleanup_gcs_image_archive(
    client: &GceClient,
    bucket: &str,
    object_name: &str,
    warn: &mut dyn Write,
) {
    let delete_result = client.delete_gcs_file(bucket, object_name).await;
    report_gcs_cleanup_result(bucket, object_name, delete_result, warn);
}

fn report_gcs_cleanup_result(
    bucket: &str,
    object_name: &str,
    delete_result: ffx_gce::Result<()>,
    warn: &mut dyn Write,
) {
    if let Err(e) = delete_result {
        log::warn!("Failed to delete temporary GCS archive gs://{bucket}/{object_name}: {e:?}");
        let _ = writeln!(
            warn,
            "Warning: Failed to delete temporary GCS archive gs://{bucket}/{object_name}: {e}"
        );
    }
}

async fn resolve_product_bundle(
    context: &EnvironmentContext,
    product_bundle_flag: Option<&Path>,
) -> Result<PathBuf> {
    let pb_str = match product_bundle_flag.filter(|p| !p.as_os_str().is_empty()) {
        Some(path) => path.to_string_lossy().to_string(),
        None => pbms::get_product_bundle_path(context)
            .map_err(|e| user_error!("Failed to read configured product bundle path: {e}"))?,
    };
    let loaded = pbms::load_product_bundle(context, &pb_str)
        .await
        .map_err(|e| user_error!("Error loading product bundle: {e}"))?;
    Ok(loaded.loaded_from_path().as_std_path().to_path_buf())
}

fn resolve_vbmeta_keys(
    context: &EnvironmentContext,
    vbmeta_key_flag: Option<PathBuf>,
    vbmeta_metadata_flag: Option<PathBuf>,
) -> Result<Option<VbmetaKeys>> {
    let non_empty = |p: PathBuf| (!p.as_os_str().is_empty()).then_some(p);

    let key = vbmeta_key_flag
        .and_then(non_empty)
        .or_else(|| context.get::<PathBuf, _>(GCE_VBMETA_KEY_CONFIG).ok().and_then(non_empty));

    let metadata = vbmeta_metadata_flag
        .and_then(non_empty)
        .or_else(|| context.get::<PathBuf, _>(GCE_VBMETA_METADATA_CONFIG).ok().and_then(non_empty));

    match (key, metadata) {
        (Some(key), Some(metadata)) => {
            if !key.exists() {
                return_user_error!(
                    "VBMeta key file '{}' does not exist. Provide a valid path via `--vbmeta-key` or `ffx config set gce.vbmeta.key <path>`.",
                    key.display()
                );
            }
            if !metadata.exists() {
                return_user_error!(
                    "VBMeta metadata file '{}' does not exist. Provide a valid path via `--vbmeta-metadata` or `ffx config set gce.vbmeta.metadata <path>`.",
                    metadata.display()
                );
            }
            Ok(Some(VbmetaKeys { key, metadata }))
        }
        (Some(_), None) => return_user_error!(
            "VBMeta key was specified without VBMeta metadata. Provide `--vbmeta-metadata <path>` or configure `gce.vbmeta.metadata`."
        ),
        (None, Some(_)) => return_user_error!(
            "VBMeta metadata was specified without a VBMeta key. Provide `--vbmeta-key <path>` or configure `gce.vbmeta.key`."
        ),
        (None, None) => Ok(None),
    }
}

fn extract_instance_serial(inst: &Instance) -> Option<String> {
    inst.metadata
        .as_ref()?
        .items
        .iter()
        .find(|item| item.key == "fuchsia-serial")
        .map(|item| item.value.trim().to_string())
        .filter(|val| !val.is_empty())
}

fn extract_serial_from_description(description: Option<&str>) -> Option<String> {
    description?
        .trim()
        .strip_prefix(IMAGE_SERIAL_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn output_start_result(res: &StartResult, writer: &mut MachineWriter<StartResult>) -> Result<()> {
    if writer.is_machine() {
        writer.machine(res)?;
    } else {
        writeln!(writer, "Started GCE instance:")?;
        let table_format = FormatBuilder::new().indent(2).padding(0, 2).build();
        let mut table = Table::new();
        table.set_format(table_format);
        table.add_row(row!["Name:", &res.name]);
        table.add_row(row!["Status:", &res.status]);
        table.add_row(row!["Zone:", &res.zone]);
        table.add_row(row!["Project:", &res.project]);
        if let Some(port) = res.ssh_port {
            table.add_row(row!["Local SSH Tunnel:", &format!("127.0.0.1:{port}")]);
        }
        if let Some(enabled) = res.enable_nested_virtualization {
            table.add_row(row![
                "Nested Virtualization:",
                if enabled { "enabled" } else { "disabled" }
            ]);
        }
        table.add_row(row!["Internal IP:", res.internal_ip.as_deref().unwrap_or("-")]);
        table.add_row(row!["External IP:", res.external_ip.as_deref().unwrap_or("-")]);
        table.print(writer).map_err(|e| user_error!("{e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::{Format, TestBuffers};

    #[fuchsia::test]
    fn test_resolve_machine_type() {
        let env = ffx_config::test_init().expect("test env");
        let arm64 = gce_vm_shape(sdk_metadata::CpuArchitecture::Arm64).expect("arm64 shape");
        assert_eq!(resolve_machine_type(&env.context, None, arm64), "t2a-standard-4");
        // An explicit machine type wins over the architecture default.
        assert_eq!(
            resolve_machine_type(&env.context, Some("e2-standard-8"), arm64),
            "e2-standard-8"
        );
    }

    #[fuchsia::test]
    fn test_resolve_vbmeta_keys() {
        let temp = tempfile::tempdir().unwrap();
        let env = ffx_config::test_init().expect("test env");
        assert!(resolve_vbmeta_keys(&env.context, None, None).unwrap().is_none());
        assert!(resolve_vbmeta_keys(&env.context, Some(temp.path().join("k")), None).is_err());
    }

    #[fuchsia::test]
    fn test_extract_instance_serial() {
        let inst = Instance {
            metadata: Some(Metadata {
                items: vec![MetadataItem {
                    key: "fuchsia-serial".to_string(),
                    value: "GC-1234".to_string(),
                }],
            }),
            ..Default::default()
        };
        assert_eq!(extract_instance_serial(&inst).as_deref(), Some("GC-1234"));
    }

    #[fuchsia::test]
    fn test_extract_serial_from_description() {
        assert_eq!(
            extract_serial_from_description(Some("fuchsia-serial:GC-ABCD")).as_deref(),
            Some("GC-ABCD")
        );
        assert_eq!(extract_serial_from_description(Some("other description")), None);
        assert_eq!(extract_serial_from_description(None), None);
    }

    #[fuchsia::test]
    fn test_output_start_result_machine_json() {
        let test_buffers = TestBuffers::default();
        let mut writer = MachineWriter::new_test(Some(Format::Json), &test_buffers);
        let res = StartResult {
            name: "fuchsia-gce".to_string(),
            project: "my-proj".to_string(),
            zone: "us-central1-a".to_string(),
            status: "RUNNING".to_string(),
            internal_ip: Some("10.128.0.5".to_string()),
            external_ip: Some("35.1.2.3".to_string()),
            ssh_port: Some(41234),
            enable_nested_virtualization: None,
        };

        output_start_result(&res, &mut writer).unwrap();

        let (stdout, stderr) = test_buffers.into_strings();
        assert!(stderr.is_empty());
        assert!(!stdout.contains("enableNestedVirtualization"), "{stdout}");
        let parsed: StartResult = serde_json::from_str(&stdout).expect("valid json output");
        assert_eq!(parsed, res);
    }

    #[fuchsia::test]
    fn test_output_start_result_text() {
        let test_buffers = TestBuffers::default();
        let mut writer = MachineWriter::new_test(None, &test_buffers);
        let res = StartResult {
            name: "fuchsia-gce".to_string(),
            project: "my-proj".to_string(),
            zone: "us-central1-a".to_string(),
            status: "RUNNING".to_string(),
            internal_ip: Some("10.128.0.5".to_string()),
            external_ip: Some("35.1.2.3".to_string()),
            ssh_port: Some(41234),
            enable_nested_virtualization: None,
        };

        output_start_result(&res, &mut writer).unwrap();

        let (stdout, stderr) = test_buffers.into_strings();
        assert!(stderr.is_empty());
        assert!(stdout.contains("Started GCE instance:"));
        assert!(stdout.contains("Name:              fuchsia-gce"));
        assert!(stdout.contains("Status:            RUNNING"));
        assert!(stdout.contains("Zone:              us-central1-a"));
        assert!(stdout.contains("Project:           my-proj"));
        assert!(stdout.contains("Local SSH Tunnel:  127.0.0.1:41234"));
        assert!(stdout.contains("Internal IP:       10.128.0.5"));
        assert!(stdout.contains("External IP:       35.1.2.3"));
        assert!(!stdout.contains("Nested Virtualization:"), "{stdout}");
    }

    #[fuchsia::test]
    fn test_build_network_interface() {
        let default_nic = build_network_interface("default", false, None, "GVNIC");
        assert_eq!(default_nic.network.as_deref(), Some("global/networks/default"));
        assert_eq!(default_nic.subnetwork, None);
        assert_eq!(default_nic.nic_type.as_deref(), Some("GVNIC"));

        let custom_nic = build_network_interface(
            "custom-vpc",
            true,
            Some("regions/us-central1/subnetworks/custom-subnet".to_string()),
            "GVNIC",
        );
        assert_eq!(custom_nic.network.as_deref(), Some("global/networks/custom-vpc"));
        assert_eq!(
            custom_nic.subnetwork.as_deref(),
            Some("regions/us-central1/subnetworks/custom-subnet")
        );

        // When only a subnetwork is specified (network not explicitly overridden), omit `network`
        // so Compute Engine infers the VPC network from the subnetwork.
        let shared_vpc_nic = build_network_interface(
            "default",
            false,
            Some("projects/host-proj/regions/us-central1/subnetworks/shared-sub".to_string()),
            "GVNIC",
        );
        assert_eq!(shared_vpc_nic.network, None);
        assert_eq!(
            shared_vpc_nic.subnetwork.as_deref(),
            Some("projects/host-proj/regions/us-central1/subnetworks/shared-sub")
        );
    }

    #[fuchsia::test]
    fn test_report_gcs_cleanup_result() {
        let mut warn = Vec::new();
        report_gcs_cleanup_result("my-bucket", "fuchsia-image-abc.tar.gz", Ok(()), &mut warn);
        assert!(warn.is_empty());

        let err = Err(ffx_gce::GceError::Io {
            context: "delete failed".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        });
        report_gcs_cleanup_result("my-bucket", "fuchsia-image-abc.tar.gz", err, &mut warn);
        let msg = String::from_utf8(warn).unwrap();
        assert!(msg.contains("Warning:"), "{msg}");
        assert!(msg.contains("gs://my-bucket/fuchsia-image-abc.tar.gz"), "{msg}");
        assert!(msg.contains("delete failed"), "{msg}");
    }

    #[fuchsia::test]
    fn test_decide_firewall_check() {
        // Default VPC without a subnetwork checks the firewall rule.
        assert_eq!(decide_firewall_check(false, false, None), FirewallCheckDecision::Check);

        // Explicit network checks the firewall rule whether or not a subnetwork is also given.
        assert_eq!(decide_firewall_check(false, true, None), FirewallCheckDecision::Check);
        assert_eq!(
            decide_firewall_check(false, true, Some("regions/us-central1/subnetworks/custom")),
            FirewallCheckDecision::Check
        );

        // Subnetwork-only launch skips the firewall check instead of targeting `default`.
        assert_eq!(
            decide_firewall_check(
                false,
                false,
                Some("projects/host-proj/regions/us-central1/subnetworks/shared-sub")
            ),
            FirewallCheckDecision::SkippedSubnetworkOnly
        );

        // Explicit skip flag/config always wins.
        assert_eq!(decide_firewall_check(true, true, None), FirewallCheckDecision::SkippedByConfig);
        assert_eq!(
            decide_firewall_check(true, false, Some("regions/us-central1/subnetworks/custom")),
            FirewallCheckDecision::SkippedByConfig
        );
    }

    #[fuchsia::test]
    fn test_gcs_image_object_name_isolates_concurrent_uploads() {
        let image_name = "fuchsia-abcdef012345";
        let obj_a = gcs_image_object_name(image_name, "vm-a", "GC-1111");
        let obj_b = gcs_image_object_name(image_name, "vm-b", "GC-2222");
        assert_ne!(obj_a, obj_b);
        assert_eq!(obj_a, "fuchsia-abcdef012345-vm-a-gc-1111.tar.gz");
        assert_eq!(obj_b, "fuchsia-abcdef012345-vm-b-gc-2222.tar.gz");

        // Even concurrent uploads with the same image and instance name get distinct object names
        // via per-upload random serial tokens, isolating post-import cleanup.
        let tok1 = ffx_gce::generate_serial_number();
        let tok2 = ffx_gce::generate_serial_number();
        let concurrent_1 = gcs_image_object_name(image_name, "shared-vm", &tok1);
        let concurrent_2 = gcs_image_object_name(image_name, "shared-vm", &tok2);
        assert_ne!(concurrent_1, concurrent_2);
        assert!(concurrent_1.starts_with("fuchsia-abcdef012345-shared-vm-gc-"), "{concurrent_1}");
        assert!(concurrent_1.ends_with(".tar.gz"), "{concurrent_1}");

        let mut warn = Vec::new();
        let err = Err(ffx_gce::GceError::Io {
            context: "delete denied".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        });
        report_gcs_cleanup_result("my-bucket", &concurrent_1, err, &mut warn);
        let msg = String::from_utf8(warn).unwrap();
        assert!(msg.contains(&concurrent_1), "{msg}");
        assert!(!msg.contains(&concurrent_2), "{msg}");
    }

    #[fuchsia::test]
    fn test_build_advanced_machine_features() {
        assert_eq!(build_advanced_machine_features(false), None);
        assert_eq!(
            build_advanced_machine_features(true),
            Some(AdvancedMachineFeatures { enable_nested_virtualization: Some(true) })
        );
    }

    #[fuchsia::test]
    fn test_decide_existing_instance_action_nested_virtualization() {
        let mk_inst = |status: Option<&str>, features: Option<AdvancedMachineFeatures>| Instance {
            name: Some("session-vm".to_string()),
            status: status.map(str::to_owned),
            advanced_machine_features: features,
            ..Default::default()
        };
        let nested_on = Some(AdvancedMachineFeatures { enable_nested_virtualization: Some(true) });
        let nested_off =
            Some(AdvancedMachineFeatures { enable_nested_virtualization: Some(false) });
        let nested_unset = Some(AdvancedMachineFeatures { enable_nested_virtualization: None });

        // Requesting nested virt on RUNNING/TERMINATED/STOPPED VM without it fails fast with
        // actionable remediation.
        for status in ["RUNNING", "TERMINATED", "STOPPED"] {
            for features in [None, nested_off.clone(), nested_unset.clone()] {
                let inst = mk_inst(Some(status), features);
                let err = decide_existing_instance_action(&inst, "session-vm", true)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("ffx gce stop session-vm"), "{status}: {err}");
                assert!(err.contains("--name"), "{status}: {err}");
            }
        }

        // Requesting nested virt on an already-nested VM succeeds for RUNNING/TERMINATED/STOPPED.
        assert_eq!(
            decide_existing_instance_action(
                &mk_inst(Some("RUNNING"), nested_on.clone()),
                "session-vm",
                true
            )
            .unwrap(),
            ExistingInstanceAction::ReuseRunning
        );
        assert_eq!(
            decide_existing_instance_action(
                &mk_inst(Some("TERMINATED"), nested_on.clone()),
                "session-vm",
                true
            )
            .unwrap(),
            ExistingInstanceAction::StartStopped
        );
        assert_eq!(
            decide_existing_instance_action(
                &mk_inst(Some("STOPPED"), nested_on.clone()),
                "session-vm",
                true
            )
            .unwrap(),
            ExistingInstanceAction::StartStopped
        );

        // Reusing an already-nested VM when nested virt is not requested remains allowed.
        assert_eq!(
            decide_existing_instance_action(
                &mk_inst(Some("RUNNING"), nested_on.clone()),
                "session-vm",
                false
            )
            .unwrap(),
            ExistingInstanceAction::ReuseRunning
        );
        assert_eq!(
            decide_existing_instance_action(
                &mk_inst(Some("STOPPED"), nested_on),
                "session-vm",
                false
            )
            .unwrap(),
            ExistingInstanceAction::StartStopped
        );

        // Non-nested request against non-nested VM remains allowed.
        assert_eq!(
            decide_existing_instance_action(&mk_inst(Some("RUNNING"), None), "session-vm", false)
                .unwrap(),
            ExistingInstanceAction::ReuseRunning
        );

        // Transitional or missing status fails with status error.
        let staging_err =
            decide_existing_instance_action(&mk_inst(Some("STAGING"), None), "session-vm", true)
                .unwrap_err()
                .to_string();
        assert!(staging_err.contains("transitional state 'STAGING'"), "{staging_err}");

        let missing_err =
            decide_existing_instance_action(&mk_inst(None, None), "session-vm", false)
                .unwrap_err()
                .to_string();
        assert!(missing_err.contains("did not report a status"), "{missing_err}");
    }

    #[fuchsia::test]
    fn test_start_result_and_tunnel_config_propagate_nested_virtualization() {
        let env = ffx_config::test_init().expect("test env");
        let inst_id = gce_watcher::Instance::new("my-proj", "us-central1-a", "nested-vm").unwrap();

        let nested_inst = Instance {
            name: Some("nested-vm".to_string()),
            status: Some("RUNNING".to_string()),
            advanced_machine_features: Some(AdvancedMachineFeatures {
                enable_nested_virtualization: Some(true),
            }),
            ..Default::default()
        };
        let nested_cfg =
            build_tunnel_config(&env.context, &inst_id, &nested_inst, Some("GC-123".to_string()))
                .unwrap();
        assert_eq!(nested_cfg.enable_nested_virtualization, Some(true));
        assert_eq!(nested_cfg.serial_number.as_deref(), Some("GC-123"));

        let nested_res = build_start_result(&inst_id, &nested_inst, 41234);
        assert_eq!(nested_res.enable_nested_virtualization, Some(true));

        let json_bufs = TestBuffers::default();
        let mut json_writer = MachineWriter::new_test(Some(Format::Json), &json_bufs);
        output_start_result(&nested_res, &mut json_writer).unwrap();
        let (json_out, _) = json_bufs.into_strings();
        assert!(json_out.contains("\"enableNestedVirtualization\":true"), "{json_out}");

        let text_bufs = TestBuffers::default();
        let mut text_writer = MachineWriter::new_test(None, &text_bufs);
        output_start_result(&nested_res, &mut text_writer).unwrap();
        let (text_out, _) = text_bufs.into_strings();
        assert!(text_out.contains("Nested Virtualization:  enabled"), "{text_out}");

        let plain_inst = Instance {
            name: Some("nested-vm".to_string()),
            status: Some("RUNNING".to_string()),
            ..Default::default()
        };
        let plain_cfg = build_tunnel_config(&env.context, &inst_id, &plain_inst, None).unwrap();
        assert_eq!(plain_cfg.enable_nested_virtualization, Some(false));

        let plain_res = build_start_result(&inst_id, &plain_inst, 41235);
        assert_eq!(plain_res.enable_nested_virtualization, Some(false));

        let plain_text_bufs = TestBuffers::default();
        let mut plain_text_writer = MachineWriter::new_test(None, &plain_text_bufs);
        output_start_result(&plain_res, &mut plain_text_writer).unwrap();
        let (plain_text_out, _) = plain_text_bufs.into_strings();
        assert!(plain_text_out.contains("Nested Virtualization:  disabled"), "{plain_text_out}");
    }

    #[fuchsia::test]
    fn test_normalize_machine_type_avoids_double_prefix() {
        assert_eq!(
            normalize_machine_type("us-central1-a", "n2-standard-4").as_deref(),
            Some("zones/us-central1-a/machineTypes/n2-standard-4")
        );
        assert_eq!(
            normalize_machine_type("us-central1-a", "zones/us-east1-b/machineTypes/n2-standard-4")
                .as_deref(),
            Some("zones/us-east1-b/machineTypes/n2-standard-4")
        );
        assert_eq!(
            normalize_machine_type(
                "us-central1-a",
                "projects/my-proj/zones/us-east1-b/machineTypes/n2-standard-4"
            )
            .as_deref(),
            Some("projects/my-proj/zones/us-east1-b/machineTypes/n2-standard-4")
        );
        assert_eq!(
            normalize_machine_type("us-central1-a", "zones/us-central1-a/machineTypes/"),
            None
        );
    }
}
