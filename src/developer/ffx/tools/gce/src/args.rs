// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};
use std::path::PathBuf;

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(
    subcommand,
    name = "gce",
    description = "Start and manage Fuchsia instances directly on Google Compute Engine (GCE).",
    note = "The `gce` command is used to start up, manage, and shut down Fuchsia instances running natively as GCE guest virtual machines without QEMU or nested virtualization."
)]
pub struct GceCommand {
    #[argh(subcommand)]
    pub subcommand: GceSubCommand,
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(subcommand)]
pub enum GceSubCommand {
    Start(StartCommand),
    List(ListCommand),
    Show(ShowCommand),
    Serial(SerialCommand),
    Stop(StopCommand),
}

#[derive(ArgsInfo, FromArgs, Debug, Default, PartialEq)]
#[argh(
    subcommand,
    name = "start",
    description = "Start a Fuchsia GCE virtual machine instance.",
    example = "To start a Fuchsia instance on GCE:\n\n    $ ffx gce start"
)]
pub struct StartCommand {
    /// product bundle directory path. If unset, uses default `product.path` from config.
    #[argh(positional)]
    pub product_bundle: Option<PathBuf>,

    /// name of the instance. If unset, a random instance name ("fuchsia-gce-<hex>") is generated.
    #[argh(option)]
    pub name: Option<String>,

    /// GCP Project ID. If unset, uses default from config.
    #[argh(option)]
    pub project: Option<String>,

    /// GCE zone. If unset, uses default from config.
    #[argh(option)]
    pub zone: Option<String>,

    /// GCE machine type. Defaults to "n2-standard-4" for x64 and "t2a-standard-4" for arm64.
    #[argh(option)]
    pub machine_type: Option<String>,

    /// GCS bucket used to store disk images. Defaults to "<project>-fuchsia-images".
    #[argh(option)]
    pub bucket: Option<String>,

    /// attach to the VM serial port output after starting.
    #[argh(switch)]
    pub serial: bool,

    /// reuse an existing GCE custom image if one with the matching bundle hash already exists.
    #[argh(switch)]
    pub reuse_image: bool,

    /// optional path to VBMeta signing key (.pem).
    #[argh(option)]
    pub vbmeta_key: Option<PathBuf>,

    /// optional path to VBMeta key metadata (.bin).
    #[argh(option)]
    pub vbmeta_metadata: Option<PathBuf>,

    /// GCE VPC network name or resource path. Defaults to `gce.network` or "default".
    #[argh(option)]
    pub network: Option<String>,

    /// GCE VPC subnetwork name or resource path. Defaults to `gce.subnetwork` if configured.
    #[argh(option)]
    pub subnetwork: Option<String>,

    /// skip checking or creating the SSH ingress firewall rule before starting the instance.
    #[argh(switch)]
    pub skip_firewall_check: bool,

    /// instance label in `key=value` format (may be repeated). Merged with `gce.instance_labels`.
    #[argh(option)]
    pub label: Vec<String>,

    /// maximum instance run duration in seconds; GCE deletes the instance when elapsed
    /// (0 disables). Defaults to `gce.max_run_duration_seconds` if configured.
    #[argh(option)]
    pub max_run_duration_seconds: Option<u64>,

    /// enable hardware nested virtualization on the GCE VM (x64 Intel machine types only,
    /// e.g. `n2-standard-4`). Defaults to `gce.enable_nested_virtualization` if configured.
    #[argh(switch)]
    pub enable_nested_virtualization: bool,
}

#[derive(ArgsInfo, FromArgs, Debug, Default, PartialEq)]
#[argh(subcommand, name = "list", description = "List Fuchsia GCE virtual machine instances.")]
pub struct ListCommand {
    /// GCP Project ID. If unset, uses default from config.
    #[argh(option)]
    pub project: Option<String>,

    /// GCE zone. If unset, uses default from config.
    #[argh(option)]
    pub zone: Option<String>,
}

#[derive(ArgsInfo, FromArgs, Debug, Default, PartialEq)]
#[argh(
    subcommand,
    name = "show",
    description = "Show detailed information about a Fuchsia GCE virtual machine instance."
)]
pub struct ShowCommand {
    /// name of the instance.
    #[argh(positional)]
    pub name: String,

    /// GCP Project ID. If unset, uses default from config.
    #[argh(option)]
    pub project: Option<String>,

    /// GCE zone. If unset, uses default from config.
    #[argh(option)]
    pub zone: Option<String>,
}

#[derive(ArgsInfo, FromArgs, Debug, Default, PartialEq)]
#[argh(
    subcommand,
    name = "serial",
    description = "Read or stream serial port output from a Fuchsia GCE virtual machine."
)]
pub struct SerialCommand {
    /// name of the instance.
    #[argh(positional)]
    pub name: String,

    /// GCP Project ID. If unset, uses default from config.
    #[argh(option)]
    pub project: Option<String>,

    /// GCE zone. If unset, uses default from config.
    #[argh(option)]
    pub zone: Option<String>,

    /// port number. Defaults to 1 (UART COM1).
    #[argh(option, default = "1")]
    pub port: u32,

    /// follow/stream output continuously as it becomes available.
    #[argh(switch)]
    pub follow: bool,

    /// start byte offset for reading output.
    #[argh(option)]
    pub start: Option<i64>,
}

#[derive(ArgsInfo, FromArgs, Debug, Default, PartialEq)]
#[argh(
    subcommand,
    name = "stop",
    description = "Stop or delete a running Fuchsia GCE virtual machine instance."
)]
pub struct StopCommand {
    /// name of the instance.
    #[argh(positional)]
    pub name: String,

    /// GCP Project ID. If unset, uses default from config.
    #[argh(option)]
    pub project: Option<String>,

    /// GCE zone. If unset, uses default from config.
    #[argh(option)]
    pub zone: Option<String>,

    /// if true, only stop the instance without deleting it.
    #[argh(switch)]
    pub keep: bool,
}
