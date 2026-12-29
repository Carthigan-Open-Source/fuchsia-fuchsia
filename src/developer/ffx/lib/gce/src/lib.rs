// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod client;
pub mod context;
pub mod error;
pub mod image;
pub mod models;
pub mod tunnel;

pub use client::{
    Api, DEFAULT_NETWORK, DEFAULT_SSH_INGRESS_SOURCE_RANGE, GceClient,
    IAP_SSH_INGRESS_SOURCE_RANGE, machine_type_short_name, normalize_machine_type,
    normalize_network, normalize_subnetwork, region_from_zone,
};
pub use context::{
    AuthMode, GCE_AUTH_MODE_KEY, GCE_BUCKET_KEY, GCE_ENABLE_NESTED_VIRTUALIZATION_KEY,
    GCE_INSTANCE_LABELS_KEY, GCE_LEGACY_DEFAULT_MACHINE_TYPE_KEY, GCE_MACHINE_TYPE_KEY,
    GCE_MAX_RUN_DURATION_SECONDS_KEY, GCE_NETWORK_KEY, GCE_PROJECT_KEY,
    GCE_SKIP_FIREWALL_CHECK_KEY, GCE_SSH_INGRESS_SOURCE_RANGE_KEY, GCE_SUBNETWORK_KEY,
    GCE_VBMETA_KEY_CONFIG, GCE_VBMETA_METADATA_CONFIG, GCE_ZONE_KEY, GceContext,
    INSTANCE_TERMINATION_ACTION_DELETE, get_serial_endpoint, parse_label_entry, resolve_auth_mode,
    resolve_config_string, resolve_enable_nested_virtualization, resolve_instance_labels,
    resolve_instance_scheduling, resolve_machine_type, resolve_network,
    resolve_skip_firewall_check, resolve_ssh_ingress_source_ranges, resolve_subnetwork,
    validate_gce_label,
};
pub use discovery::gce_watcher::{GceInstance, GceInstanceData, GceWatcher};
pub use error::{BoxedError, GceError, Result};
pub use image::{
    BUNDLE_HASH_HEX_LEN, DEFAULT_GCE_DISK_SIZE, GceVmShape, VbmetaKeys, compute_bundle_hash,
    gce_vm_shape, generate_instance_name, generate_serial_number, package_gce_tar_gz,
    prepare_gce_disk_archive, product_bundle_architecture, validate_nested_virtualization,
};
pub use models::{
    AccessConfig, AdvancedMachineFeatures, AttachedDisk, AttachedDiskInitializeParams,
    DurationSpec, FirewallAllowed, FirewallRule, GuestOsFeature, Image, Instance, InstanceList,
    Metadata, MetadataItem, NetworkInterface, Operation, RawDisk, Scheduling, SerialPortOutput,
    StartResult, StopResult,
};
pub use tunnel::{
    DEFAULT_IAP_GCLOUD_BINARY, GCE_IAP_GCLOUD_BINARY_KEY, GCE_SSH_TUNNEL_MODE_KEY, GceTunnel,
    GceTunnelConfig, SshTunnelMode, read_gce_ssh_pubkey, read_gce_ssh_pubkeys,
    resolve_iap_gcloud_binary, resolve_ssh_tunnel_mode,
};
