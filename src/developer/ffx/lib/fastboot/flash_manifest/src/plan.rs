// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::v1::{FlashManifest as FlashManifestV1, Partition as PartitionV1, Product as ProductV1};
use crate::v2::FlashManifest as FlashManifestV2;
use crate::v3::FlashManifest as FlashManifestV3;
use crate::v4::FlashManifest as FlashManifestV4;
use crate::{FlashManifestError, FlashManifestVersion};
use assembly_partitions_config::UploadMethod as AssemblyUploadMethod;
use ffx_fastboot_plan::{
    FlashOp, FlashPlan, LockMode, OemFile, PartitionFlash, SSH_OEM_COMMAND, TargetCondition,
    UnlockMode, UploadMethod, VariableCondition,
};
use std::path::{Path, PathBuf};

/// Slot suffixes ignored when matching partitions against `skip_partitions`.
const SLOT_SUFFIXES: [&str; 3] = ["_a", "_b", "_r"];

/// Returns `name` without its slot suffix, if it has one.
fn partition_base_name(name: &str) -> &str {
    SLOT_SUFFIXES.iter().find_map(|suffix| name.strip_suffix(suffix)).unwrap_or(name)
}

/// Converts an `assembly_partitions_config::UploadMethod` into [`ffx_fastboot_plan::UploadMethod`].
pub fn convert_upload_method(method: &AssemblyUploadMethod) -> UploadMethod {
    match method {
        AssemblyUploadMethod::Staged { command } => {
            UploadMethod::Staged { command: command.clone() }
        }
        AssemblyUploadMethod::Inline {
            command_prefix,
            command_max_length,
            init_command,
            finalize_command,
        } => UploadMethod::Inline {
            command_prefix: command_prefix.clone(),
            command_max_length: *command_max_length,
            init_command: init_command.clone(),
            finalize_command: finalize_command.clone(),
        },
    }
}

/// Manifest-level options controlling how a flash manifest is translated into a [`FlashPlan`].
///
/// Transport and wire-level tuning (timeouts, streaming chunk caps, download size overrides)
/// belong in `ffx_fastboot::FlashConfig`, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashPlanOptions {
    pub product: String,
    pub skip_verify: bool,
    pub no_bootloader_reboot: bool,
    pub skip_partitions: Vec<String>,
    pub oem_stage: Vec<OemFile>,
    pub ssh_key: Option<PathBuf>,
    pub ssh_key_upload_method: Option<UploadMethod>,
}

impl Default for FlashPlanOptions {
    fn default() -> Self {
        Self {
            product: "fuchsia".to_string(),
            skip_verify: false,
            no_bootloader_reboot: false,
            skip_partitions: vec![],
            oem_stage: vec![],
            ssh_key: None,
            ssh_key_upload_method: None,
        }
    }
}

/// Version-specific policy parameterized between V1 and V2+ manifests.
enum FlashPolicy<'a> {
    /// V1: no hardware verification, require unlocked up front, no post-bootloader relock.
    V1,
    /// V2+: verify hardware (unless `skip_verify`), unlock with credentials if locked,
    /// relock after bootloader partitions, and optional manifest-provided SSH upload method.
    V2Plus {
        hw_revision: &'a str,
        product_matches: &'a [String],
        credentials: &'a [String],
        manifest_ssh_method: Option<&'a UploadMethod>,
    },
}

/// Checks that every entry in `skip_partitions` is a base name matching at least one partition
/// in `product`, so typos and slotted names fail before any fastboot commands are issued.
fn check_skip_partitions(
    product: &ProductV1,
    skip_partitions: &[String],
) -> Result<(), FlashManifestError> {
    let all_partitions = || product.bootloader_partitions.iter().chain(&product.partitions);
    for name in skip_partitions {
        let base_name = partition_base_name(name);
        if base_name != name {
            return Err(FlashManifestError::SlottedSkipPartition {
                name: name.clone(),
                base_name: base_name.to_string(),
            });
        }
        if !all_partitions().any(|p| partition_base_name(p.name()) == name) {
            return Err(FlashManifestError::UnknownSkipPartition {
                name: name.clone(),
                available: all_partitions().map(|p| p.name().to_string()).collect(),
            });
        }
    }
    Ok(())
}

fn filter_partitions<F>(
    partitions: &[PartitionV1],
    skip_partitions: &[String],
    manifest_file: &impl Fn(&str) -> F,
) -> Vec<PartitionFlash<F>> {
    partitions
        .iter()
        .filter(|p| !skip_partitions.iter().any(|s| s == partition_base_name(p.name())))
        .map(|p| PartitionFlash {
            name: p.name().to_string(),
            image: manifest_file(p.file()),
            condition: match (p.variable(), p.variable_value()) {
                (Some(var), Some(val)) => {
                    Some(VariableCondition { variable: var.to_string(), value: val.to_string() })
                }
                _ => None,
            },
        })
        .collect()
}

fn append_post_partition_uploads<F>(
    ops: &mut Vec<FlashOp<F>>,
    product: &ProductV1,
    options: &FlashPlanOptions,
    manifest_ssh_method: Option<&UploadMethod>,
    manifest_file: &impl Fn(&str) -> F,
    host_file: &impl Fn(&Path) -> F,
) {
    // 1. CLI --oem-stage files (resolved from host filesystem).
    for oem_file in &options.oem_stage {
        ops.push(FlashOp::UploadFile {
            file: host_file(Path::new(oem_file.file())),
            method: UploadMethod::Staged { command: oem_file.command().to_string() },
        });
    }

    // 2. SSH authorized keys (resolved from host filesystem).
    // Caller-supplied `options.ssh_key_upload_method` takes precedence over the manifest default.
    if let Some(ssh_key) = &options.ssh_key {
        let method = options
            .ssh_key_upload_method
            .clone()
            .or_else(|| manifest_ssh_method.cloned())
            .unwrap_or_else(|| UploadMethod::Staged { command: SSH_OEM_COMMAND.to_string() });
        ops.push(FlashOp::UploadFile { file: host_file(ssh_key), method });
    }

    // 3. Manifest-defined OEM files (resolved relative to manifest/archive).
    for oem_file in &product.oem_files {
        ops.push(FlashOp::UploadFile {
            file: manifest_file(oem_file.file()),
            method: UploadMethod::Staged { command: oem_file.command().to_string() },
        });
    }
}

fn build_product_flash_plan<F>(
    products: &[ProductV1],
    options: &FlashPlanOptions,
    policy: FlashPolicy<'_>,
    manifest_file: &impl Fn(&str) -> F,
    host_file: &impl Fn(&Path) -> F,
) -> Result<FlashPlan<F>, FlashManifestError> {
    let product = products
        .iter()
        .find(|p| p.name == options.product)
        .ok_or_else(|| FlashManifestError::MissingProduct(options.product.clone()))?;
    check_skip_partitions(product, &options.skip_partitions)?;
    if !options.skip_partitions.is_empty() {
        log::debug!("Skipping partitions: {:?}", options.skip_partitions);
    }

    let mut ops = Vec::new();
    match policy {
        FlashPolicy::V1 => {
            if product.requires_unlock {
                ops.push(FlashOp::RequireUnlocked);
            }
        }
        FlashPolicy::V2Plus { hw_revision, product_matches, credentials, .. } => {
            if !options.skip_verify {
                ops.push(FlashOp::VerifyHardware {
                    hw_revision: hw_revision.to_owned(),
                    product_matches: product_matches.to_vec(),
                });
            }
            if product.requires_unlock {
                let credentials = credentials.iter().map(|c| manifest_file(c)).collect();
                ops.push(FlashOp::Unlock { credentials, mode: UnlockMode::IfLocked });
            }
        }
    }

    let bootloader_parts =
        filter_partitions(&product.bootloader_partitions, &options.skip_partitions, manifest_file);
    if !bootloader_parts.is_empty() {
        ops.push(FlashOp::FlashPartitions(bootloader_parts));
        if !options.no_bootloader_reboot {
            ops.push(FlashOp::When {
                condition: TargetCondition::NotUserspaceFastboot,
                ops: vec![
                    FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                    FlashOp::RebootBootloader,
                ],
            });
        }
    }

    if matches!(policy, FlashPolicy::V2Plus { .. }) && product.requires_unlock {
        ops.push(FlashOp::Lock { mode: LockMode::IfUnlocked });
    }

    let product_parts =
        filter_partitions(&product.partitions, &options.skip_partitions, manifest_file);
    if !product_parts.is_empty() {
        ops.push(FlashOp::FlashPartitions(product_parts));
    }
    if !options.no_bootloader_reboot {
        ops.push(FlashOp::When {
            condition: TargetCondition::UserspaceFastboot,
            ops: vec![FlashOp::RebootBootloader],
        });
    }

    let manifest_ssh_method = match policy {
        FlashPolicy::V1 => None,
        FlashPolicy::V2Plus { manifest_ssh_method, .. } => manifest_ssh_method,
    };
    append_post_partition_uploads(
        &mut ops,
        product,
        options,
        manifest_ssh_method,
        manifest_file,
        host_file,
    );

    ops.push(FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true });
    ops.push(FlashOp::ContinueBoot);

    Ok(FlashPlan::new(Some(product.name.clone()), ops))
}

fn build_slot_boot_plan<'a, F>(
    partitions: impl Iterator<Item = (&'a str, &'a str)>,
    slot: &str,
    hw_verify: Option<(&str, &[String])>,
    manifest_file: impl Fn(&str) -> F,
) -> Result<FlashPlan<F>, FlashManifestError> {
    let slot_suffix = format!("_{slot}");
    let slot_partitions: Vec<(&'a str, &'a str)> =
        partitions.filter(|(name, _)| name.ends_with(&slot_suffix)).collect();
    let zbi = slot_partitions.iter().find(|(name, _)| name.contains("zircon"));
    let boot_img = slot_partitions.iter().find(|(name, _)| *name == format!("boot_{slot}"));
    let vbmeta = slot_partitions.iter().find(|(name, _)| name.contains("vbmeta"));

    let boot_op = match zbi.or(boot_img) {
        Some((_, zbi_file)) => FlashOp::Boot {
            zbi: manifest_file(zbi_file),
            vbmeta: vbmeta.map(|(_, vbmeta_file)| manifest_file(vbmeta_file)),
        },
        None => {
            return Err(FlashManifestError::MatchingPartitionsNotFound {
                slot: slot.to_string(),
                missing: "zbi".to_string(),
            });
        }
    };

    let mut ops = Vec::with_capacity(if hw_verify.is_some() { 2 } else { 1 });
    if let Some((hw_revision, product_matches)) = hw_verify {
        ops.push(FlashOp::VerifyHardware {
            hw_revision: hw_revision.to_owned(),
            product_matches: product_matches.to_vec(),
        });
    }
    ops.push(boot_op);
    Ok(FlashPlan::new(None, ops))
}

fn build_unlock_plan_from_credentials<F>(
    credentials: &[String],
    manifest_file: impl Fn(&str) -> F,
) -> FlashPlan<F> {
    let credentials = credentials.iter().map(|c| manifest_file(c)).collect();
    FlashPlan::single(FlashOp::Unlock { credentials, mode: UnlockMode::RequireLocked })
}

impl FlashManifestV1 {
    /// Translates a V1 manifest into an ordered [`FlashPlan`].
    pub fn build_flash_plan<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        build_product_flash_plan(&self.0, options, FlashPolicy::V1, &manifest_file, &host_file)
    }

    /// Translates a V1 manifest into a [`FlashPlan`] that RAM-boots the specified product slot.
    pub fn build_boot_plan<F>(
        &self,
        product_name: &str,
        slot: &str,
        _skip_verify: bool,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        let product = self
            .0
            .iter()
            .find(|p| p.name == product_name)
            .ok_or_else(|| FlashManifestError::MissingProduct(product_name.to_string()))?;
        build_slot_boot_plan(
            product.partitions.iter().map(|p| (p.name(), p.file())),
            slot,
            None,
            manifest_file,
        )
    }
}

impl FlashManifestV2 {
    fn build_flash_plan_with_ssh_method<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_ssh_method: Option<&UploadMethod>,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        build_product_flash_plan(
            &self.v1.0,
            options,
            FlashPolicy::V2Plus {
                hw_revision: &self.hw_revision,
                product_matches: &self.product_matches,
                credentials: &self.credentials,
                manifest_ssh_method,
            },
            &manifest_file,
            &host_file,
        )
    }

    /// Translates a V2 manifest into an ordered [`FlashPlan`].
    pub fn build_flash_plan<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        self.build_flash_plan_with_ssh_method(options, None, manifest_file, host_file)
    }

    /// Translates a V2 manifest into an explicit bootloader unlock [`FlashPlan`].
    pub fn build_unlock_plan<F>(&self, manifest_file: impl Fn(&str) -> F) -> FlashPlan<F> {
        build_unlock_plan_from_credentials(&self.credentials, manifest_file)
    }

    /// Translates a V2 manifest into a slot boot [`FlashPlan`].
    pub fn build_boot_plan<F>(
        &self,
        product_name: &str,
        slot: &str,
        skip_verify: bool,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        let product = self
            .v1
            .0
            .iter()
            .find(|p| p.name == product_name)
            .ok_or_else(|| FlashManifestError::MissingProduct(product_name.to_string()))?;
        let hw_verify =
            (!skip_verify).then_some((self.hw_revision.as_str(), self.product_matches.as_slice()));
        build_slot_boot_plan(
            product.partitions.iter().map(|p| (p.name(), p.file())),
            slot,
            hw_verify,
            manifest_file,
        )
    }
}

impl FlashManifestV3 {
    fn build_flash_plan_with_ssh_method<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_ssh_method: Option<&UploadMethod>,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        let v2: FlashManifestV2 = self.into();
        v2.build_flash_plan_with_ssh_method(options, manifest_ssh_method, manifest_file, host_file)
    }

    /// Translates a V3 manifest into an ordered [`FlashPlan`].
    pub fn build_flash_plan<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        self.build_flash_plan_with_ssh_method(options, None, manifest_file, host_file)
    }

    /// Translates a V3 manifest into an explicit bootloader unlock [`FlashPlan`].
    pub fn build_unlock_plan<F>(&self, manifest_file: impl Fn(&str) -> F) -> FlashPlan<F> {
        build_unlock_plan_from_credentials(&self.credentials, manifest_file)
    }

    /// Translates a V3 manifest into a slot boot [`FlashPlan`].
    pub fn build_boot_plan<F>(
        &self,
        product_name: &str,
        slot: &str,
        skip_verify: bool,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        let product = self
            .products
            .iter()
            .find(|p| p.name == product_name)
            .ok_or_else(|| FlashManifestError::MissingProduct(product_name.to_string()))?;
        let hw_verify =
            (!skip_verify).then_some((self.hw_revision.as_str(), self.product_matches.as_slice()));
        build_slot_boot_plan(
            product.partitions.iter().map(|p| (p.name.as_str(), p.path.as_str())),
            slot,
            hw_verify,
            manifest_file,
        )
    }
}

impl FlashManifestV4 {
    /// Translates a V4 manifest into an ordered [`FlashPlan`].
    pub fn build_flash_plan<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        let manifest_method = self.ssh_key_upload_method.as_ref().map(convert_upload_method);
        self.v3.build_flash_plan_with_ssh_method(
            options,
            manifest_method.as_ref(),
            manifest_file,
            host_file,
        )
    }

    /// Translates a V4 manifest into an explicit bootloader unlock [`FlashPlan`].
    pub fn build_unlock_plan<F>(&self, manifest_file: impl Fn(&str) -> F) -> FlashPlan<F> {
        self.v3.build_unlock_plan(manifest_file)
    }

    /// Translates a V4 manifest into a slot boot [`FlashPlan`].
    pub fn build_boot_plan<F>(
        &self,
        product_name: &str,
        slot: &str,
        skip_verify: bool,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        self.v3.build_boot_plan(product_name, slot, skip_verify, manifest_file)
    }
}

impl FlashManifestVersion {
    /// Translates any manifest version (V1–V4) into an ordered [`FlashPlan`].
    pub fn build_flash_plan<F>(
        &self,
        options: &FlashPlanOptions,
        manifest_file: impl Fn(&str) -> F,
        host_file: impl Fn(&Path) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        match self {
            Self::V1(v) => v.build_flash_plan(options, manifest_file, host_file),
            Self::V2(v) => v.build_flash_plan(options, manifest_file, host_file),
            Self::V3(v) => v.build_flash_plan(options, manifest_file, host_file),
            Self::V4(v) => v.build_flash_plan(options, manifest_file, host_file),
        }
    }

    /// Translates any manifest version into an explicit unlock [`FlashPlan`].
    /// Returns [`FlashManifestError::UnlockNotSupported`] for V1 manifests.
    pub fn build_unlock_plan<F>(
        &self,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        match self {
            Self::V1(_) => Err(FlashManifestError::UnlockNotSupported),
            Self::V2(v) => Ok(v.build_unlock_plan(manifest_file)),
            Self::V3(v) => Ok(v.build_unlock_plan(manifest_file)),
            Self::V4(v) => Ok(v.build_unlock_plan(manifest_file)),
        }
    }

    /// Translates any manifest version into a slot boot [`FlashPlan`].
    pub fn build_boot_plan<F>(
        &self,
        product_name: &str,
        slot: &str,
        skip_verify: bool,
        manifest_file: impl Fn(&str) -> F,
    ) -> Result<FlashPlan<F>, FlashManifestError> {
        match self {
            Self::V1(v) => v.build_boot_plan(product_name, slot, skip_verify, manifest_file),
            Self::V2(v) => v.build_boot_plan(product_name, slot, skip_verify, manifest_file),
            Self::V3(v) => v.build_boot_plan(product_name, slot, skip_verify, manifest_file),
            Self::V4(v) => v.build_boot_plan(product_name, slot, skip_verify, manifest_file),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::v3::{Condition, ExplicitOemFile, Partition as PartitionV3, Product as ProductV3};

    fn str_manifest(s: &str) -> String {
        format!("manifest:{s}")
    }

    fn str_host(p: &Path) -> String {
        format!("host:{}", p.display())
    }

    #[fuchsia::test]
    fn test_v1_requires_unlock_and_no_verify_or_relock() {
        let v1 = FlashManifestVersion::V1(FlashManifestV1(vec![ProductV1 {
            name: "fuchsia".to_string(),
            bootloader_partitions: vec![PartitionV1::new(
                "bl".to_string(),
                "bl.img".to_string(),
                Some("rev".to_string()),
                Some("1".to_string()),
            )],
            partitions: vec![PartitionV1::new(
                "zircon_a".to_string(),
                "z.zbi".to_string(),
                None,
                None,
            )],
            oem_files: vec![OemFile::new("manifest-oem".to_string(), "m.bin".to_string())],
            requires_unlock: true,
        }]));

        let opts = FlashPlanOptions {
            product: "fuchsia".to_string(),
            oem_stage: vec![OemFile::new("cli-oem".to_string(), "/tmp/c.bin".to_string())],
            ssh_key: Some(PathBuf::from("/home/u/.ssh/authorized_keys")),
            ..Default::default()
        };

        let plan = v1.build_flash_plan(&opts, str_manifest, str_host).expect("build v1 plan");
        assert_eq!(plan.product_name.as_deref(), Some("fuchsia"));
        assert_eq!(plan.partition_count(), 2);
        assert_eq!(
            plan.ops,
            vec![
                FlashOp::RequireUnlocked,
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "bl".to_string(),
                    image: "manifest:bl.img".to_string(),
                    condition: Some(VariableCondition {
                        variable: "rev".to_string(),
                        value: "1".to_string(),
                    }),
                }]),
                FlashOp::When {
                    condition: TargetCondition::NotUserspaceFastboot,
                    ops: vec![
                        FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                        FlashOp::RebootBootloader,
                    ],
                },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: "manifest:z.zbi".to_string(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::UserspaceFastboot,
                    ops: vec![FlashOp::RebootBootloader],
                },
                FlashOp::UploadFile {
                    file: "host:/tmp/c.bin".to_string(),
                    method: UploadMethod::Staged { command: "cli-oem".to_string() },
                },
                FlashOp::UploadFile {
                    file: "host:/home/u/.ssh/authorized_keys".to_string(),
                    method: UploadMethod::Staged { command: SSH_OEM_COMMAND.to_string() },
                },
                FlashOp::UploadFile {
                    file: "manifest:m.bin".to_string(),
                    method: UploadMethod::Staged { command: "manifest-oem".to_string() },
                },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ]
        );
        assert!(matches!(
            v1.build_unlock_plan(str_manifest),
            Err(FlashManifestError::UnlockNotSupported)
        ));
    }

    #[fuchsia::test]
    fn test_v4_inline_ssh_unlock_relock_and_skip_verify() {
        let v4 = FlashManifestVersion::V4(FlashManifestV4 {
            v3: FlashManifestV3 {
                hw_revision: "sherlock".to_string(),
                product_matches: vec!["sherlock-prod".to_string()],
                credentials: vec!["cred.zip".to_string()],
                products: vec![ProductV3 {
                    name: "fuchsia".to_string(),
                    bootloader_partitions: vec![PartitionV3 {
                        name: "bootloader_a".to_string(),
                        path: "bl.bin".to_string(),
                        condition: Some(Condition {
                            variable: "slot".to_string(),
                            value: "a".to_string(),
                        }),
                    }],
                    partitions: vec![
                        PartitionV3 {
                            name: "zircon_a".to_string(),
                            path: "z.zbi".to_string(),
                            condition: None,
                        },
                        PartitionV3 {
                            name: "modem_a".to_string(),
                            path: "m.img".to_string(),
                            condition: None,
                        },
                    ],
                    oem_files: vec![ExplicitOemFile {
                        command: "oem-m".to_string(),
                        path: "o.bin".to_string(),
                    }],
                    requires_unlock: true,
                }],
            },
            ssh_key_upload_method: Some(AssemblyUploadMethod::Inline {
                command_prefix: "add-key=".to_string(),
                command_max_length: 64,
                init_command: Some("init".to_string()),
                finalize_command: Some("done".to_string()),
            }),
        });

        let opts = FlashPlanOptions {
            product: "fuchsia".to_string(),
            skip_partitions: vec!["modem".to_string()],
            ssh_key: Some(PathBuf::from("/keys/authorized_keys")),
            no_bootloader_reboot: true,
            ..Default::default()
        };

        let plan = v4.build_flash_plan(&opts, str_manifest, str_host).expect("build v4 plan");
        assert_eq!(plan.partition_count(), 2);
        assert_eq!(
            plan.ops,
            vec![
                FlashOp::VerifyHardware {
                    hw_revision: "sherlock".to_string(),
                    product_matches: vec!["sherlock-prod".to_string()],
                },
                FlashOp::Unlock {
                    credentials: vec!["manifest:cred.zip".to_string()],
                    mode: UnlockMode::IfLocked,
                },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "bootloader_a".to_string(),
                    image: "manifest:bl.bin".to_string(),
                    condition: Some(VariableCondition {
                        variable: "slot".to_string(),
                        value: "a".to_string(),
                    }),
                }]),
                FlashOp::Lock { mode: LockMode::IfUnlocked },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: "manifest:z.zbi".to_string(),
                    condition: None,
                }]),
                FlashOp::UploadFile {
                    file: "host:/keys/authorized_keys".to_string(),
                    method: UploadMethod::Inline {
                        command_prefix: "add-key=".to_string(),
                        command_max_length: 64,
                        init_command: Some("init".to_string()),
                        finalize_command: Some("done".to_string()),
                    },
                },
                FlashOp::UploadFile {
                    file: "manifest:o.bin".to_string(),
                    method: UploadMethod::Staged { command: "oem-m".to_string() },
                },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ]
        );

        // With `skip_verify: true`, `VerifyHardware` is omitted while the rest of the plan is unchanged.
        let skip_verify_plan = v4
            .build_flash_plan(
                &FlashPlanOptions { skip_verify: true, ..opts.clone() },
                str_manifest,
                str_host,
            )
            .expect("build skip_verify plan");
        assert_eq!(skip_verify_plan.ops, plan.ops[1..]);

        // Caller `options.ssh_key_upload_method` overrides the V4 manifest method.
        let override_method = UploadMethod::Staged { command: "caller-ssh-cmd".to_string() };
        let override_plan = v4
            .build_flash_plan(
                &FlashPlanOptions { ssh_key_upload_method: Some(override_method.clone()), ..opts },
                str_manifest,
                str_host,
            )
            .expect("build override plan");
        assert!(override_plan.ops.contains(&FlashOp::UploadFile {
            file: "host:/keys/authorized_keys".to_string(),
            method: override_method,
        }));

        let unlock_plan = v4.build_unlock_plan(str_manifest).expect("build unlock plan");
        assert_eq!(
            unlock_plan,
            FlashPlan::single(FlashOp::Unlock {
                credentials: vec!["manifest:cred.zip".to_string()],
                mode: UnlockMode::RequireLocked,
            })
        );
    }

    #[fuchsia::test]
    fn test_v4_staged_upload_method_and_requires_unlock_false() {
        let v4 = FlashManifestVersion::V4(FlashManifestV4 {
            v3: FlashManifestV3 {
                hw_revision: "board".to_string(),
                credentials: vec!["cred.zip".to_string()],
                products: vec![ProductV3 {
                    name: "fuchsia".to_string(),
                    bootloader_partitions: vec![PartitionV3 {
                        name: "bootloader_a".to_string(),
                        path: "bl.bin".to_string(),
                        condition: None,
                    }],
                    partitions: vec![PartitionV3 {
                        name: "zircon_a".to_string(),
                        path: "z.zbi".to_string(),
                        condition: None,
                    }],
                    requires_unlock: false,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ssh_key_upload_method: Some(AssemblyUploadMethod::Staged {
                command: "manifest-staged-ssh".to_string(),
            }),
        });

        let plan = v4
            .build_flash_plan(
                &FlashPlanOptions {
                    product: "fuchsia".to_string(),
                    ssh_key: Some(PathBuf::from("/keys/auth")),
                    no_bootloader_reboot: true,
                    ..Default::default()
                },
                str_manifest,
                str_host,
            )
            .expect("v4 staged plan");

        // requires_unlock: false omits both Unlock and Lock.
        assert!(!plan.ops.iter().any(|op| matches!(
            op,
            FlashOp::Unlock { .. } | FlashOp::Lock { .. } | FlashOp::RequireUnlocked
        )));
        assert!(plan.ops.contains(&FlashOp::UploadFile {
            file: "host:/keys/auth".to_string(),
            method: UploadMethod::Staged { command: "manifest-staged-ssh".to_string() },
        }));

        // V1 with requires_unlock: false omits RequireUnlocked.
        let v1 = FlashManifestVersion::V1(FlashManifestV1(vec![ProductV1 {
            name: "fuchsia".to_string(),
            bootloader_partitions: vec![],
            partitions: vec![PartitionV1::new(
                "zircon_a".to_string(),
                "z.zbi".to_string(),
                None,
                None,
            )],
            oem_files: vec![],
            requires_unlock: false,
        }]));
        let v1_plan = v1
            .build_flash_plan(&FlashPlanOptions::default(), str_manifest, str_host)
            .expect("v1 requires_unlock=false");
        assert!(!v1_plan.ops.iter().any(|op| matches!(op, FlashOp::RequireUnlocked)));
    }

    #[fuchsia::test]
    fn test_skip_partitions_validation_errors() {
        let v3 = FlashManifestVersion::V3(FlashManifestV3 {
            hw_revision: "board".to_string(),
            products: vec![ProductV3 {
                name: "fuchsia".to_string(),
                partitions: vec![PartitionV3 {
                    name: "zircon_a".to_string(),
                    path: "z.zbi".to_string(),
                    condition: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        });

        let err = v3
            .build_flash_plan(
                &FlashPlanOptions {
                    product: "fuchsia".to_string(),
                    skip_partitions: vec!["zircon_a".to_string()],
                    ..Default::default()
                },
                str_manifest,
                str_host,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            FlashManifestError::SlottedSkipPartition { name, base_name }
                if name == "zircon_a" && base_name == "zircon"
        ));

        let err = v3
            .build_flash_plan(
                &FlashPlanOptions {
                    product: "fuchsia".to_string(),
                    skip_partitions: vec!["modem".to_string()],
                    ..Default::default()
                },
                str_manifest,
                str_host,
            )
            .unwrap_err();
        assert!(
            matches!(err, FlashManifestError::UnknownSkipPartition { name, .. } if name == "modem")
        );
    }

    #[fuchsia::test]
    fn test_build_boot_plan_selects_slot_zbi_and_vbmeta_and_missing_product() {
        let v3 = FlashManifestVersion::V3(FlashManifestV3 {
            hw_revision: "board".to_string(),
            products: vec![ProductV3 {
                name: "fuchsia".to_string(),
                partitions: vec![
                    PartitionV3 {
                        name: "zircon_a".to_string(),
                        path: "za.zbi".to_string(),
                        condition: None,
                    },
                    PartitionV3 {
                        name: "vbmeta_a".to_string(),
                        path: "va.vbmeta".to_string(),
                        condition: None,
                    },
                    PartitionV3 {
                        name: "boot_b".to_string(),
                        path: "bb.img".to_string(),
                        condition: None,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        });

        let plan_a = v3.build_boot_plan("fuchsia", "a", false, str_manifest).expect("slot a");
        assert_eq!(
            plan_a,
            FlashPlan::new(
                None,
                vec![
                    FlashOp::VerifyHardware {
                        hw_revision: "board".to_string(),
                        product_matches: vec![],
                    },
                    FlashOp::Boot {
                        zbi: "manifest:za.zbi".to_string(),
                        vbmeta: Some("manifest:va.vbmeta".to_string()),
                    },
                ],
            )
        );

        let plan_b = v3.build_boot_plan("fuchsia", "b", true, str_manifest).expect("slot b");
        assert_eq!(
            plan_b,
            FlashPlan::single(FlashOp::Boot { zbi: "manifest:bb.img".to_string(), vbmeta: None })
        );

        let err_r = v3.build_boot_plan("fuchsia", "r", false, str_manifest).unwrap_err();
        assert!(matches!(
            err_r,
            FlashManifestError::MatchingPartitionsNotFound { slot, missing }
                if slot == "r" && missing == "zbi"
        ));

        let err_missing = v3.build_boot_plan("unknown", "a", false, str_manifest).unwrap_err();
        assert!(matches!(err_missing, FlashManifestError::MissingProduct(p) if p == "unknown"));

        // Verify V1/V2 MissingProduct on boot as well.
        let v1 = FlashManifestVersion::V1(FlashManifestV1(vec![]));
        let v1_err = v1.build_boot_plan("unknown", "a", false, str_manifest).unwrap_err();
        assert!(matches!(v1_err, FlashManifestError::MissingProduct(p) if p == "unknown"));
    }

    #[fuchsia::test]
    fn test_missing_product_empty_and_fully_skipped_partitions_and_skip_verify() {
        let v4 = FlashManifestVersion::V4(FlashManifestV4 {
            v3: FlashManifestV3 {
                hw_revision: "board".to_string(),
                products: vec![
                    ProductV3 {
                        name: "fuchsia".to_string(),
                        bootloader_partitions: vec![PartitionV3 {
                            name: "firmware_a".to_string(),
                            path: "fw.bin".to_string(),
                            condition: None,
                        }],
                        partitions: vec![PartitionV3 {
                            name: "zircon_a".to_string(),
                            path: "z.zbi".to_string(),
                            condition: None,
                        }],
                        ..Default::default()
                    },
                    ProductV3 {
                        name: "empty".to_string(),
                        bootloader_partitions: vec![],
                        partitions: vec![],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ssh_key_upload_method: None,
        });

        let missing_err = v4
            .build_flash_plan(
                &FlashPlanOptions { product: "unknown".to_string(), ..Default::default() },
                str_manifest,
                str_host,
            )
            .unwrap_err();
        assert!(matches!(missing_err, FlashManifestError::MissingProduct(p) if p == "unknown"));

        // Skipping all bootloader AND product partitions omits both FlashPartitions ops and the
        // mid-plan bootloader reboot.
        let fully_skipped = v4
            .build_flash_plan(
                &FlashPlanOptions {
                    product: "fuchsia".to_string(),
                    skip_verify: true,
                    skip_partitions: vec!["firmware".to_string(), "zircon".to_string()],
                    ssh_key: Some(PathBuf::from("/keys/auth")),
                    ..Default::default()
                },
                str_manifest,
                str_host,
            )
            .expect("fully skipped plan");
        assert_eq!(fully_skipped.partition_count(), 0);
        assert_eq!(
            fully_skipped.ops,
            vec![
                FlashOp::When {
                    condition: TargetCondition::UserspaceFastboot,
                    ops: vec![FlashOp::RebootBootloader],
                },
                FlashOp::UploadFile {
                    file: "host:/keys/auth".to_string(),
                    method: UploadMethod::Staged { command: SSH_OEM_COMMAND.to_string() },
                },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ]
        );

        // Product with empty bootloader and product partition lists emits no FlashPartitions ops.
        let empty_plan = v4
            .build_flash_plan(
                &FlashPlanOptions {
                    product: "empty".to_string(),
                    skip_verify: true,
                    no_bootloader_reboot: true,
                    ..Default::default()
                },
                str_manifest,
                str_host,
            )
            .expect("empty product plan");
        assert_eq!(empty_plan.partition_count(), 0);
        assert_eq!(
            empty_plan.ops,
            vec![
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ]
        );
    }
}
