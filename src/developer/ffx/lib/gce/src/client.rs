// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::{GceError, IoContext as _, Result};
use crate::models::{
    FirewallAllowed, FirewallRule, Image, Instance, InstanceList, Operation, SerialPortOutput,
};
use fuchsia_hyper::{HttpsClient, new_https_client};
use http_body_util::BodyExt;
use hyper::{Method, Request, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;
use url::Url;

pub type Body = http_body_util::Full<hyper::body::Bytes>;

/// Polling interval when waiting for GCE global or zonal operations to complete.
const OPERATION_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Maximum time to wait for a GCE global or zonal operation to reach `DONE` before giving up.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Chunk size (64 MiB) for GCS resumable uploads.
///
/// GCS requires non-final chunks to be multiples of 256 KiB. Each chunk requires a sequential
/// HTTP PUT + `308 Resume Incomplete` round-trip, so 64 MiB amortizes round-trip latency (~16
/// requests per GiB instead of 128 at 8 MiB) while keeping host memory usage and per-chunk
/// retry retransmission bounded to 64 MiB.
const GCS_UPLOAD_CHUNK_SIZE: usize = 64 * 1024 * 1024;

/// Maximum number of retry attempts for a failed chunk in a GCS resumable upload.
const GCS_UPLOAD_MAX_RETRIES: u32 = 3;

/// Delay between retry attempts for a failed GCS upload chunk.
const GCS_UPLOAD_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Default GCE VPC network name.
pub const DEFAULT_NETWORK: &str = "default";

/// Default IPv4 CIDR block used for direct SSH ingress to GCE VMs.
pub const DEFAULT_SSH_INGRESS_SOURCE_RANGE: &str = "172.253.30.0/23";

/// Google Cloud Identity-Aware Proxy (IAP) TCP forwarding IPv4 CIDR block.
pub const IAP_SSH_INGRESS_SOURCE_RANGE: &str = "35.235.240.0/20";

const SSH_PORT: &str = "22";
const DEFAULT_FIREWALL_PRIORITY: u32 = 1000;
const MAX_FIREWALL_RULE_NAME_LEN: usize = 63;

/// Normalizes a GCE VPC network specification into a Compute Engine resource path.
///
/// Accepts a bare network name (`"my-vpc"`), a relative path (`"global/networks/my-vpc"` or
/// `"projects/<proj>/global/networks/my-vpc"`), or a full `https://` self-link. Empty inputs
/// normalize to `"global/networks/default"`.
pub fn normalize_network(network: &str) -> String {
    let trimmed = network.trim().trim_matches('/');
    if trimmed.starts_with("global/networks/")
        || trimmed.starts_with("projects/")
        || trimmed.starts_with("https://")
    {
        trimmed.to_string()
    } else {
        let net_name = if trimmed.is_empty() { DEFAULT_NETWORK } else { trimmed };
        format!("global/networks/{net_name}")
    }
}

/// Derives the GCP region name from a GCE zone (e.g., `"us-central1-a"` -> `"us-central1"`).
pub fn region_from_zone(zone: &str) -> String {
    let trimmed = zone.trim();
    match trimmed.rsplit_once('-') {
        Some((region, _)) if !region.is_empty() => region.to_string(),
        _ => trimmed.to_string(),
    }
}

/// Normalizes a GCE subnetwork specification into a Compute Engine resource path.
///
/// Accepts a bare subnetwork name (resolved to `"regions/<region>/subnetworks/<name>"` using
/// `zone`), a relative path (`"regions/<region>/subnetworks/<name>"` or
/// `"projects/<proj>/regions/<region>/subnetworks/<name>"`), or a full `https://` self-link.
/// Returns `None` for empty or whitespace-only inputs.
pub fn normalize_subnetwork(zone: &str, subnetwork: &str) -> Option<String> {
    let trimmed = subnetwork.trim().trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("regions/")
        || trimmed.starts_with("projects/")
        || trimmed.starts_with("https://")
    {
        Some(trimmed.to_string())
    } else {
        let region = region_from_zone(zone);
        Some(format!("regions/{region}/subnetworks/{trimmed}"))
    }
}

/// Extracts the short machine type name from a bare name or Compute Engine resource path.
///
/// Accepts a bare name (e.g., `"n2-standard-4"`) or a resource path/self-link starting with
/// `"zones/"`, `"projects/"`, or `"https://"` containing `"/machineTypes/<name>"`. Returns
/// `None` for empty, trailing-slash, or malformed inputs.
pub fn machine_type_short_name(machine_type: &str) -> Option<&str> {
    let trimmed = machine_type.trim();
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return None;
    }
    if trimmed.starts_with("zones/")
        || trimmed.starts_with("projects/")
        || trimmed.starts_with("https://")
    {
        let (_, name) = trimmed.rsplit_once("/machineTypes/")?;
        (!name.is_empty() && !name.contains('/')).then_some(name)
    } else if trimmed.contains('/') {
        None
    } else {
        Some(trimmed)
    }
}

/// Normalizes a GCE machine type specification into a Compute Engine resource path.
///
/// Accepts a bare machine type name (resolved to `"zones/<zone>/machineTypes/<name>"`), a
/// relative path (`"zones/<zone>/machineTypes/<name>"` or
/// `"projects/<proj>/zones/<zone>/machineTypes/<name>"`), or a full `https://` self-link.
/// Returns `None` for empty, trailing-slash, or malformed inputs.
pub fn normalize_machine_type(zone: &str, machine_type: &str) -> Option<String> {
    let short_name = machine_type_short_name(machine_type)?;
    let trimmed = machine_type.trim();
    if trimmed.starts_with("zones/")
        || trimmed.starts_with("projects/")
        || trimmed.starts_with("https://")
    {
        Some(trimmed.to_string())
    } else {
        Some(format!("zones/{zone}/machineTypes/{short_name}"))
    }
}

/// The Google Cloud API that serves an endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Compute,
    Storage,
}

/// A REST endpoint: the URL to call plus the API that serves it.
///
/// Carrying the API alongside the URL lets failures be annotated with service-specific
/// remediation at the point they are reported, rather than re-deriving the service from the URL.
#[derive(Clone, Debug)]
struct Endpoint {
    api: Api,
    url: Url,
}

/// Whether an operation is global or scoped to a zone, which determines how `gcloud` lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperationScope<'a> {
    Global,
    Zone(&'a str),
}

impl OperationScope<'_> {
    /// Renders the `gcloud` invocation that shows `op`, for use in user-facing diagnostics.
    fn list_command(&self, project: &str, op: &Operation) -> String {
        let scope = match self {
            Self::Global => "--global".to_string(),
            Self::Zone(zone) => format!("--zones={zone}"),
        };
        // An unnamed operation can still be found through the resource it targets.
        let filter = match (op.name.as_deref(), op.target_link.as_deref()) {
            (Some(name), _) => format!(" --filter=\"name={name}\""),
            (None, Some(target)) => format!(" --filter=\"targetLink={target}\""),
            (None, None) => String::new(),
        };
        format!("gcloud compute operations list --project={project} {scope}{filter}")
    }
}

/// High-level client for interacting with Google Compute Engine (GCE) and
/// Google Cloud Storage (GCS) APIs.
#[derive(Debug)]
pub struct GceClient {
    http: HttpClient,
    endpoints: endpoints::Endpoints,
}

impl GceClient {
    pub fn new(access_token: String) -> Self {
        Self { http: HttpClient::new(access_token), endpoints: endpoints::Endpoints::default() }
    }

    /// Fetches a GCE image by name, returning `Ok(None)` if the image does not exist
    /// (`404 Not Found`).
    pub async fn get_image(&self, project: &str, image_name: &str) -> Result<Option<Image>> {
        self.http.get_optional_json(self.endpoints.image(project, image_name)?).await
    }

    pub async fn insert_image(&self, project: &str, image: &Image) -> Result<Operation> {
        self.http.post_json(self.endpoints.images(project)?, image).await
    }

    pub async fn delete_image(&self, project: &str, image_name: &str) -> Result<Operation> {
        self.http.delete_json(self.endpoints.image(project, image_name)?).await
    }

    /// Fetches a GCE instance by name, returning `Ok(None)` if the instance does not exist
    /// (`404 Not Found`).
    pub async fn get_instance(
        &self,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<Option<Instance>> {
        self.http.get_optional_json(self.endpoints.instance(project, zone, instance_name)?).await
    }

    pub async fn get_serial_port_output(
        &self,
        project: &str,
        zone: &str,
        instance_name: &str,
        port: u32,
        start: Option<i64>,
    ) -> Result<SerialPortOutput> {
        let url = self.endpoints.serial_port_output(project, zone, instance_name, port, start)?;
        self.http.get_json(url).await
    }

    pub async fn list_instances(&self, project: &str, zone: &str) -> Result<Vec<Instance>> {
        let list: InstanceList =
            self.http.get_json(self.endpoints.list_instances(project, zone)?).await?;
        Ok(list.items)
    }

    pub async fn insert_instance(
        &self,
        project: &str,
        zone: &str,
        instance: &Instance,
    ) -> Result<Operation> {
        self.http.post_json(self.endpoints.instances(project, zone)?, instance).await
    }

    pub async fn delete_instance(
        &self,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<Operation> {
        self.http.delete_json(self.endpoints.instance(project, zone, instance_name)?).await
    }

    pub async fn stop_instance(
        &self,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<Operation> {
        self.http.post_empty_json(self.endpoints.stop_instance(project, zone, instance_name)?).await
    }

    pub async fn start_instance(
        &self,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<Operation> {
        self.http
            .post_empty_json(self.endpoints.start_instance(project, zone, instance_name)?)
            .await
    }

    pub async fn get_global_operation(&self, project: &str, op_name: &str) -> Result<Operation> {
        self.http.get_json(self.endpoints.global_operation(project, op_name)?).await
    }

    pub async fn get_zone_operation(
        &self,
        project: &str,
        zone: &str,
        op_name: &str,
    ) -> Result<Operation> {
        self.http.get_json(self.endpoints.zone_operation(project, zone, op_name)?).await
    }

    /// Polls `op` until it reaches `DONE`, fails, or [`OPERATION_TIMEOUT`] elapses.
    async fn wait_for_operation(
        &self,
        project: &str,
        scope: OperationScope<'_>,
        op: &Operation,
    ) -> Result<()> {
        let Some(op_name) = pending_operation_name(project, scope, op)? else {
            return Ok(());
        };

        let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
        loop {
            let current = match scope {
                OperationScope::Global => self.get_global_operation(project, op_name).await?,
                OperationScope::Zone(zone) => {
                    self.get_zone_operation(project, zone, op_name).await?
                }
            };
            check_operation_error(&current)?;

            if current.status.as_deref() == Some("DONE") {
                return Ok(());
            }

            if std::time::Instant::now() >= deadline {
                return Err(GceError::OperationTimeout {
                    op_name: op_name.to_string(),
                    minutes: OPERATION_TIMEOUT.as_secs() / 60,
                    list_command: scope.list_command(project, op),
                });
            }

            fuchsia_async::Timer::new(OPERATION_POLL_INTERVAL).await;
        }
    }

    /// Waits for a global operation returned by a mutating API call to complete.
    pub async fn wait_for_global_operation(&self, project: &str, op: &Operation) -> Result<()> {
        self.wait_for_operation(project, OperationScope::Global, op).await
    }

    /// Waits for a zonal operation returned by a mutating API call to complete.
    pub async fn wait_for_zone_operation(
        &self,
        project: &str,
        zone: &str,
        op: &Operation,
    ) -> Result<()> {
        self.wait_for_operation(project, OperationScope::Zone(zone), op).await
    }

    /// Fetches a GCE firewall rule by name, returning `Ok(None)` if the rule does not exist
    /// (`404 Not Found`).
    pub async fn get_firewall_rule(
        &self,
        project: &str,
        rule_name: &str,
    ) -> Result<Option<FirewallRule>> {
        self.http.get_optional_json(self.endpoints.firewall_rule(project, rule_name)?).await
    }

    pub async fn insert_firewall_rule(
        &self,
        project: &str,
        rule: &FirewallRule,
    ) -> Result<Operation> {
        self.http.post_json(self.endpoints.firewalls(project)?, rule).await
    }

    /// Ensures a firewall ingress rule allowing SSH traffic from [`DEFAULT_SSH_INGRESS_SOURCE_RANGE`]
    /// exists for `network`.
    pub async fn ensure_ssh_firewall_rule(
        &self,
        project: &str,
        network: &str,
        warn: &mut dyn std::io::Write,
    ) -> Result<()> {
        self.ensure_ssh_firewall_rule_with_ranges(
            project,
            network,
            &[DEFAULT_SSH_INGRESS_SOURCE_RANGE],
            warn,
        )
        .await
    }

    /// Ensures a firewall ingress rule allowing SSH traffic from `source_ranges` exists for
    /// `network`.
    ///
    /// If inspecting an existing rule returns `403 Forbidden` (for example, when using a
    /// restricted service account against pre-provisioned IAP firewall rules), a warning is
    /// written to `warn` and `Ok(())` is returned. Non-403 query errors are propagated. If the
    /// rule is absent and cannot be created (for example, missing `compute.firewalls.create`),
    /// the `gcloud` command that creates it is written to `warn` and `Ok(())` is returned.
    pub async fn ensure_ssh_firewall_rule_with_ranges<S: AsRef<str>>(
        &self,
        project: &str,
        network: &str,
        source_ranges: &[S],
        warn: &mut dyn std::io::Write,
    ) -> Result<()> {
        let mut ranges: Vec<String> = source_ranges
            .iter()
            .map(|s| s.as_ref().trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if ranges.is_empty() {
            ranges.push(DEFAULT_SSH_INGRESS_SOURCE_RANGE.to_string());
        }

        let is_iap = ranges.len() == 1 && ranges[0] == IAP_SSH_INGRESS_SOURCE_RANGE;
        let normalized_network = normalize_network(network);
        let firewall_project = firewall_project_for_network(project, &normalized_network);
        let candidate_names = ssh_firewall_candidate_names_for_mode(network, is_iap);
        for candidate in &candidate_names {
            match self.get_firewall_rule(firewall_project, candidate).await {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => {}
                Err(e) if e.is_forbidden() => {
                    log::warn!(
                        "Insufficient permissions to inspect SSH firewall rule '{candidate}': {e:?}"
                    );
                    writeln!(
                        warn,
                        "Warning: Unable to inspect SSH ingress firewall rule '{candidate}' \
                         (403 Forbidden). Proceeding assuming an equivalent rule already exists; \
                         set `ffx config set gce.skip_firewall_check true` to skip this check."
                    )
                    .io_context(|| "Failed to write firewall rule warning".to_string())?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        let rule_name = ssh_firewall_rule_name_for_mode(network, is_iap);
        let rule = FirewallRule {
            name: rule_name.clone(),
            network: Some(normalized_network.clone()),
            source_ranges: ranges,
            allowed: vec![FirewallAllowed {
                ip_protocol: "tcp".to_string(),
                ports: vec![SSH_PORT.to_string()],
            }],
            direction: Some("INGRESS".to_string()),
            priority: Some(DEFAULT_FIREWALL_PRIORITY),
        };

        if let Err(e) = self.insert_firewall_rule(firewall_project, &rule).await {
            log::warn!("Failed to insert SSH firewall rule {rule_name}: {e:?}");
            writeln!(
                warn,
                "Warning: SSH ingress firewall rule '{rule_name}' is missing and could not be \
                 created: {e}\nSSH to the VM will time out unless an equivalent rule already \
                 exists. Ask someone with `compute.firewalls.create` to run:\n  {}",
                create_firewall_rule_command(firewall_project, &rule)
            )
            .io_context(|| "Failed to write firewall rule warning".to_string())?;
        }
        Ok(())
    }

    /// Ensures the specified GCS bucket exists by attempting to create it directly
    /// and treating `409 Conflict` (already exists) and `403 Forbidden` (caller lacks
    /// `storage.buckets.create` on a shared project with pre-provisioned buckets, e.g., only has
    /// `roles/storage.objectAdmin`) as non-fatal.
    ///
    /// Note that GCS bucket names are globally unique, so `409 Conflict` or `403 Forbidden` can
    /// also mean the name is owned by a different project or does not exist yet. Those cases
    /// surface on the subsequent `upload_gcs_file` call, which [`remediation_hint`] annotates with
    /// advice to pick a different bucket.
    pub async fn ensure_bucket(&self, project: &str, bucket: &str) -> Result<()> {
        let url = self.endpoints.create_bucket(project)?;
        let body = serde_json::to_vec(&serde_json::json!({ "name": bucket }))
            .map_err(GceError::JsonSerialize)?;
        self.http
            .post_raw(url, "application/json", body, &[StatusCode::CONFLICT, StatusCode::FORBIDDEN])
            .await
    }

    /// Uploads a local file to GCS using the GCS Resumable Upload protocol
    /// (`uploadType=resumable`), streaming the file in fixed-size chunks to avoid loading large
    /// disk images into memory at once.
    pub async fn upload_gcs_file(
        &self,
        bucket: &str,
        object_name: &str,
        file_path: &Path,
    ) -> Result<()> {
        let mut file = File::open(file_path)
            .io_context(|| format!("Failed to open {}", file_path.display()))?;
        let total_size = file
            .metadata()
            .io_context(|| format!("Failed to read metadata for {}", file_path.display()))?
            .len();

        let init_url = self.endpoints.upload_gcs_object(bucket, object_name)?;
        let session_url =
            self.http.start_resumable_upload(init_url, "application/gzip", total_size).await?;

        // Upload failures already name the session URL, which identifies the destination object.
        upload_reader_resumable(
            &mut file,
            total_size,
            GCS_UPLOAD_CHUNK_SIZE,
            GCS_UPLOAD_MAX_RETRIES,
            GCS_UPLOAD_RETRY_DELAY,
            |content_range, chunk, is_final| {
                let url = session_url.clone();
                async move {
                    self.http
                        .put_upload_chunk(url, "application/gzip", &content_range, chunk, is_final)
                        .await
                }
            },
        )
        .await
    }

    pub async fn delete_gcs_file(&self, bucket: &str, object_name: &str) -> Result<()> {
        let url = self.endpoints.delete_gcs_object(bucket, object_name)?;
        self.http.delete_raw(url, &[StatusCode::NOT_FOUND]).await
    }
}

/// Fails if `op` reports an error, formatting all reported error items.
fn check_operation_error(op: &Operation) -> Result<()> {
    let Some(err) = op.error.as_ref().filter(|e| !e.errors.is_empty()) else {
        return Ok(());
    };
    let err_msg = err
        .errors
        .iter()
        .map(|e| {
            format!(
                "{}: {}",
                e.code.as_deref().unwrap_or_default(),
                e.message.as_deref().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(GceError::OperationFailed { message: err_msg })
}

/// Returns the name of `op` if it must still be awaited, or `None` if it has already completed.
fn pending_operation_name<'a>(
    project: &str,
    scope: OperationScope<'_>,
    op: &'a Operation,
) -> Result<Option<&'a str>> {
    check_operation_error(op)?;
    if op.status.as_deref() == Some("DONE") {
        return Ok(None);
    }
    op.name.as_deref().map(Some).ok_or_else(|| GceError::OperationMissingName {
        status: op.status.as_deref().unwrap_or("unknown").to_string(),
        list_command: scope.list_command(project, op),
    })
}

/// Renders the `gcloud` invocation that creates `rule`, for use in user-facing diagnostics.
fn create_firewall_rule_command(project: &str, rule: &FirewallRule) -> String {
    let ports = rule
        .allowed
        .iter()
        .map(|a| format!("{}:{}", a.ip_protocol, a.ports.join(",")))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "gcloud compute firewall-rules create {} --project={project} --network={} \
         --direction=INGRESS --source-ranges={} --allow={ports}",
        rule.name,
        rule.network.as_deref().unwrap_or("default"),
        rule.source_ranges.join(",")
    )
}

/// Returns advice on how to recover from an HTTP error status returned by `api`.
pub(crate) fn remediation_hint(api: Api, status: StatusCode) -> Option<&'static str> {
    match (api, status) {
        (_, StatusCode::UNAUTHORIZED) => Some(
            "Your Google Cloud credentials are missing or expired. Run `ffx auth generate`, or \
             verify the GCE metadata server service account when using `gce.auth_mode=metadata`.",
        ),
        (Api::Storage, StatusCode::FORBIDDEN) => Some(
            "Cloud Storage denied access. GCS bucket names are globally unique, so this name may \
             belong to another project; pick a different one with `--bucket <name>` or \
             `ffx config set gce.bucket <name>`. Otherwise, enable the API with \
             `gcloud services enable storage.googleapis.com`.",
        ),
        (Api::Compute, StatusCode::FORBIDDEN) => Some(
            "Compute Engine denied access. Enable the API with \
             `gcloud services enable compute.googleapis.com` and check that you have the required \
             IAM permissions on this project.",
        ),
        _ => None,
    }
}

/// Returns the GCP project that owns `normalized_network` for firewall rule API calls.
///
/// For Shared VPC networks (`projects/<host-proj>/global/networks/<net>` or a full Compute Engine
/// self-link), firewall rules live in `<host-proj>` rather than the VM's service project.
fn firewall_project_for_network<'a>(
    default_project: &'a str,
    normalized_network: &'a str,
) -> &'a str {
    let rest = normalized_network
        .strip_prefix("projects/")
        .or_else(|| normalized_network.split_once("/projects/").map(|(_, tail)| tail));
    match rest.and_then(|tail| tail.split('/').next()) {
        Some(host_project) if !host_project.is_empty() => host_project,
        _ => default_project,
    }
}

fn network_rule_suffix(network: &str) -> &str {
    network
        .trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_NETWORK)
}

fn ssh_firewall_rule_name_for_mode(network: &str, is_iap: bool) -> String {
    let prefix = if is_iap { "allow-iap-ssh-ingress-" } else { "allow-ssh-ingress-" };
    let network_suffix = network_rule_suffix(network);
    let candidate = format!("{prefix}{network_suffix}");
    if candidate.len() <= MAX_FIREWALL_RULE_NAME_LEN {
        return candidate;
    }

    // Cap at GCE's 63-character RFC 1035 limit while staying deterministic and collision-resistant
    // across long VPC names that share a common prefix.
    let digest = Sha256::digest(network_suffix.as_bytes());
    let hash = format!("{:02x}{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2], digest[3]);
    let max_suffix_len = MAX_FIREWALL_RULE_NAME_LEN - prefix.len() - 1 - hash.len();
    let truncated: String = network_suffix.chars().take(max_suffix_len).collect();
    let truncated = truncated.trim_end_matches('-');
    if truncated.is_empty() {
        format!("{prefix}{hash}")
    } else {
        format!("{prefix}{truncated}-{hash}")
    }
}

/// Returns firewall rule names to check for pre-existing SSH ingress on `network`.
///
/// For the `default` VPC network, GCP projects typically pre-provision `default-allow-ssh`
/// (`tcp:22` ingress), so checking both the primary rule name and `default-allow-ssh`
/// avoids a spurious `compute.firewalls.create` attempt (and `403 Forbidden` warning) when
/// `default-allow-ssh` is already present.
fn ssh_firewall_candidate_names_for_mode(network: &str, is_iap: bool) -> Vec<String> {
    let network_suffix = network_rule_suffix(network);
    let primary = ssh_firewall_rule_name_for_mode(network, is_iap);
    if network_suffix == DEFAULT_NETWORK {
        vec![primary, "default-allow-ssh".to_string()]
    } else {
        vec![primary]
    }
}

/// Reads from `reader` until `buf` is completely filled or EOF is reached.
fn read_full_chunk(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total_read = 0;
    while total_read < buf.len() {
        match reader.read(&mut buf[total_read..]) {
            Ok(0) => break,
            Ok(n) => total_read += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total_read)
}

/// Parses a GCS `Range` header (e.g., `bytes=0-8388607`) and returns the next byte offset
/// (`8388608`).
fn parse_range_header(range_header: &str) -> Option<u64> {
    let range = range_header.trim().strip_prefix("bytes=")?;
    let (_, end_str) = range.split_once('-')?;
    let end_byte = end_str.parse::<u64>().ok()?;
    end_byte.checked_add(1)
}

/// Incrementally reads chunks from `reader` and uploads them via `put_chunk`, supporting
/// automatic retry on transient errors and resuming from server-reported `Range` offsets.
async fn upload_reader_resumable<R, F, Fut>(
    reader: &mut R,
    total_size: u64,
    chunk_size: usize,
    max_retries: u32,
    retry_delay: Duration,
    mut put_chunk: F,
) -> Result<()>
where
    R: Read + Seek,
    F: FnMut(String, Vec<u8>, bool) -> Fut,
    Fut: std::future::Future<Output = Result<Option<u64>>>,
{
    if total_size == 0 {
        let mut attempt = 0;
        loop {
            match put_chunk("bytes */0".to_string(), Vec::new(), true).await {
                Ok(_) => return Ok(()),
                Err(_) if attempt < max_retries => {
                    attempt += 1;
                    fuchsia_async::Timer::new(retry_delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    let buf_size = std::cmp::min(total_size, chunk_size as u64) as usize;
    let mut buffer = vec![0u8; buf_size];
    let mut offset: u64 = 0;

    while offset < total_size {
        reader
            .seek(SeekFrom::Start(offset))
            .io_context(|| "Failed to seek upload file".to_string())?;
        let to_read = std::cmp::min(total_size - offset, buf_size as u64) as usize;
        let bytes_read = read_full_chunk(reader, &mut buffer[..to_read])
            .io_context(|| "Failed to read chunk from upload file".to_string())?;
        if bytes_read == 0 {
            return Err(GceError::UnexpectedEof { offset, total_size });
        }

        let end = offset + (bytes_read as u64) - 1;
        let is_final = offset + (bytes_read as u64) == total_size;
        let content_range = format!("bytes {offset}-{end}/{total_size}");

        let mut attempt = 0;
        let next_offset = loop {
            let chunk_vec = buffer[..bytes_read].to_vec();
            match put_chunk(content_range.clone(), chunk_vec, is_final).await {
                Ok(reported_next) => break reported_next,
                Err(_) if attempt < max_retries => {
                    attempt += 1;
                    fuchsia_async::Timer::new(retry_delay).await;
                }
                Err(err) => return Err(err),
            }
        };

        if is_final {
            offset = total_size;
        } else {
            let max_expected = offset + bytes_read as u64;
            let committed = next_offset.unwrap_or(max_expected);
            if committed <= offset || committed > max_expected {
                return Err(GceError::InvalidUploadOffset {
                    reported: committed,
                    start: offset,
                    end: max_expected,
                });
            }
            offset = committed;
        }
    }

    Ok(())
}

/// Authenticated HTTP transport and JSON serialization layer.
#[derive(Debug)]
struct HttpClient {
    access_token: String,
    https_client: HttpsClient,
}

impl HttpClient {
    fn new(access_token: String) -> Self {
        Self { access_token, https_client: new_https_client() }
    }

    async fn send_request(
        &self,
        method: Method,
        endpoint: Endpoint,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        allowed_statuses: &[StatusCode],
    ) -> Result<(StatusCode, hyper::HeaderMap, hyper::body::Bytes)> {
        let Endpoint { api, url } = endpoint;
        let mut builder = Request::builder().method(&method).uri(url.as_str());

        if !self.access_token.is_empty() {
            builder = builder.header("Authorization", format!("Bearer {}", self.access_token));
        }

        for &(k, v) in headers {
            builder = builder.header(k, v);
        }

        let req = builder.body(Body::from(body))?;
        let res = self
            .https_client
            .request(req)
            .await
            .map_err(|e| GceError::Transport { url: url.clone(), source: Box::new(e) })?;
        let status = res.status();
        let res_headers = res.headers().clone();

        let collected = res
            .into_body()
            .collect()
            .await
            .map_err(|e| GceError::Transport { url: url.clone(), source: Box::new(e) })?;
        let bytes = collected.to_bytes();

        if !status.is_success() && !allowed_statuses.contains(&status) {
            return Err(GceError::Api {
                api,
                status,
                url,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }

        Ok((status, res_headers, bytes))
    }

    async fn send_raw(
        &self,
        method: Method,
        endpoint: Endpoint,
        body: Option<(&str, Vec<u8>)>,
        allowed_statuses: &[StatusCode],
    ) -> Result<hyper::body::Bytes> {
        let (headers, body_bytes) = match body {
            Some((content_type, bytes)) => {
                let len_str = bytes.len().to_string();
                let (_, _, res_bytes) = self
                    .send_request(
                        method,
                        endpoint,
                        &[("Content-Type", content_type), ("Content-Length", &len_str)],
                        bytes,
                        allowed_statuses,
                    )
                    .await?;
                return Ok(res_bytes);
            }
            None => {
                let headers: &[(&str, &str)] = if method == Method::POST {
                    &[("Content-Type", "application/json"), ("Content-Length", "0")]
                } else {
                    &[]
                };
                (headers, Vec::new())
            }
        };

        let (_, _, res_bytes) =
            self.send_request(method, endpoint, headers, body_bytes, allowed_statuses).await?;
        Ok(res_bytes)
    }

    async fn start_resumable_upload(
        &self,
        endpoint: Endpoint,
        content_type: &str,
        total_size: u64,
    ) -> Result<Endpoint> {
        let total_size_str = total_size.to_string();
        let headers = [
            ("Content-Type", "application/json; charset=UTF-8"),
            ("Content-Length", "0"),
            ("X-Upload-Content-Type", content_type),
            ("X-Upload-Content-Length", &total_size_str),
        ];
        let api = endpoint.api;
        let (_, res_headers, _) =
            self.send_request(Method::POST, endpoint, &headers, Vec::new(), &[]).await?;
        let location = res_headers
            .get(hyper::header::LOCATION)
            .ok_or(GceError::MissingUploadSession)?
            .to_str()
            .map_err(|e| GceError::InvalidUploadSession { reason: e.to_string() })?;
        let url = Url::parse(location)
            .map_err(|e| GceError::InvalidUploadSession { reason: e.to_string() })?;
        Ok(Endpoint { api, url })
    }

    async fn put_upload_chunk(
        &self,
        session: Endpoint,
        content_type: &str,
        content_range: &str,
        chunk: Vec<u8>,
        is_final: bool,
    ) -> Result<Option<u64>> {
        let len_str = chunk.len().to_string();
        let headers = [
            ("Content-Type", content_type),
            ("Content-Length", &len_str),
            ("Content-Range", content_range),
        ];
        let allowed_statuses: &[StatusCode] =
            if is_final { &[] } else { &[StatusCode::PERMANENT_REDIRECT] };
        let (status, res_headers, _) =
            self.send_request(Method::PUT, session, &headers, chunk, allowed_statuses).await?;

        if status == StatusCode::PERMANENT_REDIRECT {
            let next_offset = res_headers
                .get(hyper::header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_range_header);
            return Ok(next_offset);
        }

        Ok(None)
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: Endpoint,
        body: Option<Vec<u8>>,
    ) -> Result<T> {
        let payload = body.map(|b| ("application/json", b));
        let bytes = self.send_raw(method, endpoint, payload, &[]).await?;
        serde_json::from_slice(&bytes).map_err(GceError::JsonParse)
    }

    async fn get_json<T: DeserializeOwned>(&self, endpoint: Endpoint) -> Result<T> {
        self.send_json(Method::GET, endpoint, None).await
    }

    async fn get_optional_json<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
    ) -> Result<Option<T>> {
        let (status, _, bytes) = self
            .send_request(Method::GET, endpoint, &[], Vec::new(), &[StatusCode::NOT_FOUND])
            .await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        serde_json::from_slice(&bytes).map(Some).map_err(GceError::JsonParse)
    }

    async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        body: &B,
    ) -> Result<T> {
        let bytes = serde_json::to_vec(body).map_err(GceError::JsonSerialize)?;
        self.send_json(Method::POST, endpoint, Some(bytes)).await
    }

    async fn post_empty_json<T: DeserializeOwned>(&self, endpoint: Endpoint) -> Result<T> {
        self.send_json(Method::POST, endpoint, None).await
    }

    async fn delete_json<T: DeserializeOwned>(&self, endpoint: Endpoint) -> Result<T> {
        self.send_json(Method::DELETE, endpoint, None).await
    }

    async fn post_raw(
        &self,
        endpoint: Endpoint,
        content_type: &str,
        body: Vec<u8>,
        allowed_statuses: &[StatusCode],
    ) -> Result<()> {
        self.send_raw(Method::POST, endpoint, Some((content_type, body)), allowed_statuses).await?;
        Ok(())
    }

    async fn delete_raw(&self, endpoint: Endpoint, allowed_statuses: &[StatusCode]) -> Result<()> {
        self.send_raw(Method::DELETE, endpoint, None, allowed_statuses).await?;
        Ok(())
    }
}

/// Endpoint construction for GCE and GCS REST APIs.
mod endpoints {
    use super::{Api, Endpoint, GceError, Result, Url};

    const COMPUTE_BASE: &str = "https://compute.googleapis.com/compute/v1";
    const STORAGE_BASE: &str = "https://storage.googleapis.com/storage/v1";
    const STORAGE_UPLOAD_BASE: &str = "https://storage.googleapis.com/upload/storage/v1";

    #[derive(Debug, Clone)]
    pub(super) struct Endpoints {
        pub(super) compute_base: String,
        pub(super) storage_base: String,
        pub(super) storage_upload_base: String,
    }

    impl Default for Endpoints {
        fn default() -> Self {
            Self {
                compute_base: COMPUTE_BASE.to_string(),
                storage_base: STORAGE_BASE.to_string(),
                storage_upload_base: STORAGE_UPLOAD_BASE.to_string(),
            }
        }
    }

    fn build(api: Api, base: &str, segments: &[&str], query: &[(&str, &str)]) -> Result<Endpoint> {
        let invalid = || GceError::InvalidEndpointUrl { base: base.to_string() };
        let mut url = Url::parse(base).map_err(|_| invalid())?;
        url.path_segments_mut().map_err(|_| invalid())?.extend(segments);
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(Endpoint { api, url })
    }

    impl Endpoints {
        fn compute(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Endpoint> {
            build(Api::Compute, &self.compute_base, segments, query)
        }

        fn storage(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Endpoint> {
            build(Api::Storage, &self.storage_base, segments, query)
        }

        pub fn images(&self, project: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "global", "images"], &[])
        }

        pub fn image(&self, project: &str, image_name: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "global", "images", image_name], &[])
        }

        pub fn instances(&self, project: &str, zone: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "zones", zone, "instances"], &[])
        }

        pub fn list_instances(&self, project: &str, zone: &str) -> Result<Endpoint> {
            self.instances(project, zone)
        }

        pub fn instance(&self, project: &str, zone: &str, instance_name: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "zones", zone, "instances", instance_name], &[])
        }

        pub fn start_instance(
            &self,
            project: &str,
            zone: &str,
            instance_name: &str,
        ) -> Result<Endpoint> {
            self.compute(
                &["projects", project, "zones", zone, "instances", instance_name, "start"],
                &[],
            )
        }

        pub fn stop_instance(
            &self,
            project: &str,
            zone: &str,
            instance_name: &str,
        ) -> Result<Endpoint> {
            self.compute(
                &["projects", project, "zones", zone, "instances", instance_name, "stop"],
                &[],
            )
        }

        pub fn serial_port_output(
            &self,
            project: &str,
            zone: &str,
            instance_name: &str,
            port: u32,
            start: Option<i64>,
        ) -> Result<Endpoint> {
            let port_str = port.to_string();
            let start_str = start.map(|s| s.to_string());
            let mut query = vec![("port", port_str.as_str())];
            if let Some(ref s) = start_str {
                query.push(("start", s.as_str()));
            }
            self.compute(
                &["projects", project, "zones", zone, "instances", instance_name, "serialPort"],
                &query,
            )
        }

        pub fn global_operation(&self, project: &str, op_name: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "global", "operations", op_name], &[])
        }

        pub fn zone_operation(&self, project: &str, zone: &str, op_name: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "zones", zone, "operations", op_name], &[])
        }

        pub fn firewalls(&self, project: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "global", "firewalls"], &[])
        }

        pub fn firewall_rule(&self, project: &str, rule_name: &str) -> Result<Endpoint> {
            self.compute(&["projects", project, "global", "firewalls", rule_name], &[])
        }

        pub fn create_bucket(&self, project: &str) -> Result<Endpoint> {
            self.storage(&["b"], &[("project", project)])
        }

        pub fn upload_gcs_object(&self, bucket: &str, object_name: &str) -> Result<Endpoint> {
            build(
                Api::Storage,
                &self.storage_upload_base,
                &["b", bucket, "o"],
                &[("uploadType", "resumable"), ("name", object_name)],
            )
        }

        pub fn delete_gcs_object(&self, bucket: &str, object_name: &str) -> Result<Endpoint> {
            self.storage(&["b", bucket, "o", object_name], &[])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Api, DEFAULT_SSH_INGRESS_SOURCE_RANGE, Duration, FirewallAllowed, FirewallRule, GceClient,
        GceError, HttpClient, IAP_SSH_INGRESS_SOURCE_RANGE, Operation, OperationScope, StatusCode,
        Url, endpoints, machine_type_short_name, normalize_machine_type, normalize_network,
        normalize_subnetwork, parse_range_header, region_from_zone, upload_reader_resumable,
    };
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    const GLOBAL: OperationScope<'static> = OperationScope::Global;

    fn default_endpoints() -> endpoints::Endpoints {
        endpoints::Endpoints::default()
    }

    fn client_with_base(base_url: &str, token: &str) -> GceClient {
        GceClient {
            http: HttpClient::new(token.to_string()),
            endpoints: endpoints::Endpoints {
                compute_base: format!("{base_url}/compute/v1"),
                storage_base: format!("{base_url}/storage/v1"),
                storage_upload_base: format!("{base_url}/upload/storage/v1"),
            },
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        body: String,
    }

    /// Spawns a local single-shot-per-connection mock HTTP server that answers each request using
    /// `handler` and returns `(base_url, recorded_requests, server_task)`.
    async fn spawn_mock_http_server<F>(
        expected_requests: usize,
        handler: F,
    ) -> (String, Arc<Mutex<Vec<RecordedRequest>>>, fuchsia_async::Task<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, &'static str, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let task = fuchsia_async::Task::spawn(async move {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().await.expect("accept connection");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buf).await.expect("read request");
                    if n == 0 {
                        break raw.len();
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let header_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let mut content_length = 0usize;
                for line in header_str.lines().skip(1) {
                    if let Some((name, val)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = val.trim().parse().unwrap_or(0);
                        }
                    }
                }
                while raw.len() < header_end + content_length {
                    let n = stream.read(&mut buf).await.expect("read body");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let first_line = header_str.lines().next().unwrap_or_default();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let body = String::from_utf8_lossy(&raw[header_end..]).into_owned();
                recorded_clone.lock().unwrap().push(RecordedRequest {
                    method: method.clone(),
                    path: path.clone(),
                    body: body.clone(),
                });
                let (status, reason, resp_body) = handler(&method, &path, &body);
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(response.as_bytes()).await.expect("write response");
            }
        });
        (format!("http://{addr}"), recorded, task)
    }

    #[fuchsia::test]
    fn test_image_url_construction() {
        let url = default_endpoints().image("test-p", "test-img").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/global/images/test-img"
        );
    }

    #[fuchsia::test]
    fn test_images_url_construction() {
        let url = default_endpoints().images("test-p").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/global/images"
        );
    }

    #[fuchsia::test]
    fn test_list_instances_url_construction() {
        let url = default_endpoints().list_instances("test-p", "test-z").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances"
        );
    }

    #[fuchsia::test]
    fn test_get_instance_url_construction() {
        let url = default_endpoints().instance("test-p", "test-z", "test-inst").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst"
        );
    }

    #[fuchsia::test]
    fn test_get_serial_port_output_url_construction() {
        let url = default_endpoints()
            .serial_port_output("test-p", "test-z", "test-inst", 1, Some(100))
            .unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst/serialPort?port=1&start=100"
        );

        let url_no_start = default_endpoints()
            .serial_port_output("test-p", "test-z", "test-inst", 1, None)
            .unwrap();
        assert_eq!(
            url_no_start.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst/serialPort?port=1"
        );
    }

    #[fuchsia::test]
    fn test_start_instance_url_construction() {
        let url = default_endpoints().start_instance("test-p", "test-z", "test-inst").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst/start"
        );
    }

    #[fuchsia::test]
    fn test_stop_instance_url_construction() {
        let url = default_endpoints().stop_instance("test-p", "test-z", "test-inst").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst/stop"
        );
    }

    #[fuchsia::test]
    fn test_delete_instance_url_construction() {
        let url = default_endpoints().instance("test-p", "test-z", "test-inst").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/instances/test-inst"
        );
    }

    #[fuchsia::test]
    fn test_global_operation_url_construction() {
        let url = default_endpoints().global_operation("test-p", "operation-123").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/global/operations/operation-123"
        );
    }

    #[fuchsia::test]
    fn test_zone_operation_url_construction() {
        let url = default_endpoints().zone_operation("test-p", "test-z", "operation-123").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/zones/test-z/operations/operation-123"
        );
    }

    #[fuchsia::test]
    fn test_firewall_rule_url_construction() {
        let url = default_endpoints().firewall_rule("test-p", "test-firewall").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/global/firewalls/test-firewall"
        );
    }

    #[fuchsia::test]
    fn test_firewalls_url_construction() {
        let url = default_endpoints().firewalls("test-p").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://compute.googleapis.com/compute/v1/projects/test-p/global/firewalls"
        );
    }

    #[fuchsia::test]
    fn test_create_bucket_url_construction() {
        let url = default_endpoints().create_bucket("my-project").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://storage.googleapis.com/storage/v1/b?project=my-project"
        );
    }

    #[fuchsia::test]
    fn test_upload_gcs_url_construction() {
        let url = default_endpoints().upload_gcs_object("my-bucket", "folder/item.tar.gz").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://storage.googleapis.com/upload/storage/v1/b/my-bucket/o?uploadType=resumable&name=folder%2Fitem.tar.gz"
        );
    }

    #[fuchsia::test]
    fn test_delete_gcs_url_construction() {
        let url = default_endpoints().delete_gcs_object("my-bucket", "folder/item.tar.gz").unwrap();
        assert_eq!(
            url.url.as_str(),
            "https://storage.googleapis.com/storage/v1/b/my-bucket/o/folder%2Fitem.tar.gz"
        );
    }

    #[fuchsia::test]
    fn test_normalize_network_and_subnetwork() {
        assert_eq!(normalize_network("default"), "global/networks/default");
        assert_eq!(normalize_network(""), "global/networks/default");
        assert_eq!(normalize_network("///"), "global/networks/default");
        assert_eq!(normalize_network("custom-vpc"), "global/networks/custom-vpc");
        assert_eq!(normalize_network("global/networks/custom-vpc/"), "global/networks/custom-vpc");
        assert_eq!(
            normalize_network("projects/host-proj/global/networks/shared-vpc"),
            "projects/host-proj/global/networks/shared-vpc"
        );
        assert_eq!(
            normalize_network("https://www.googleapis.com/compute/v1/projects/p/global/networks/n"),
            "https://www.googleapis.com/compute/v1/projects/p/global/networks/n"
        );

        assert_eq!(region_from_zone("us-central1-a"), "us-central1");
        assert_eq!(region_from_zone("europe-west4-b"), "europe-west4");

        assert_eq!(normalize_subnetwork("us-central1-a", ""), None);
        assert_eq!(normalize_subnetwork("us-central1-a", "   "), None);
        assert_eq!(
            normalize_subnetwork("us-central1-a", "my-subnet").as_deref(),
            Some("regions/us-central1/subnetworks/my-subnet")
        );
        assert_eq!(
            normalize_subnetwork("us-central1-a", "regions/us-east1/subnetworks/other").as_deref(),
            Some("regions/us-east1/subnetworks/other")
        );
        assert_eq!(
            normalize_subnetwork(
                "us-central1-a",
                "projects/host-proj/regions/us-central1/subnetworks/shared-sub"
            )
            .as_deref(),
            Some("projects/host-proj/regions/us-central1/subnetworks/shared-sub")
        );
    }

    #[fuchsia::test]
    fn test_normalize_machine_type() {
        assert_eq!(machine_type_short_name("n2-standard-4"), Some("n2-standard-4"));
        assert_eq!(machine_type_short_name("  n2-standard-4  "), Some("n2-standard-4"));
        assert_eq!(
            machine_type_short_name("zones/us-central1-a/machineTypes/n2-standard-4"),
            Some("n2-standard-4")
        );
        assert_eq!(
            machine_type_short_name(
                "projects/my-proj/zones/us-central1-a/machineTypes/n2-standard-4"
            ),
            Some("n2-standard-4")
        );
        assert_eq!(
            machine_type_short_name(
                "https://www.googleapis.com/compute/v1/projects/my-proj/zones/us-central1-a/machineTypes/n2-standard-4"
            ),
            Some("n2-standard-4")
        );
        assert_eq!(machine_type_short_name(""), None);
        assert_eq!(machine_type_short_name("   "), None);
        assert_eq!(machine_type_short_name("zones/us-central1-a/machineTypes/"), None);
        assert_eq!(
            machine_type_short_name("zones/us-central1-a/machineTypes/n2-standard-4/"),
            None
        );
        assert_eq!(machine_type_short_name("zones/us-central1-a/other/n2-standard-4"), None);
        assert_eq!(machine_type_short_name("foo/n2-standard-4"), None);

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
            normalize_machine_type(
                "us-central1-a",
                "https://www.googleapis.com/compute/v1/projects/my-proj/zones/us-east1-b/machineTypes/n2-standard-4"
            )
            .as_deref(),
            Some(
                "https://www.googleapis.com/compute/v1/projects/my-proj/zones/us-east1-b/machineTypes/n2-standard-4"
            )
        );
        assert_eq!(normalize_machine_type("us-central1-a", ""), None);
        assert_eq!(normalize_machine_type("us-central1-a", "   "), None);
        assert_eq!(
            normalize_machine_type(
                "us-central1-a",
                "zones/us-central1-a/machineTypes/n2-standard-4/"
            ),
            None
        );
        assert_eq!(normalize_machine_type("us-central1-a", "foo/n2-standard-4"), None);
    }

    #[fuchsia::test]
    fn test_parse_range_header() {
        assert_eq!(parse_range_header("bytes=0-262143"), Some(262144));
        assert_eq!(parse_range_header(" bytes=0-0 "), Some(1));
        assert_eq!(parse_range_header("invalid"), None);
        assert_eq!(parse_range_header("bytes=100"), None);
    }

    #[fuchsia::test]
    async fn test_upload_reader_resumable_multi_chunk() {
        let data: Vec<u8> = (0..600).map(|i| (i % 251) as u8).collect();
        let total_size = data.len() as u64;
        let mut cursor = Cursor::new(data.clone());

        let recorded_ranges = Rc::new(RefCell::new(Vec::new()));
        let assembled = Rc::new(RefCell::new(Vec::new()));

        let ranges_clone = recorded_ranges.clone();
        let assembled_clone = assembled.clone();

        upload_reader_resumable(
            &mut cursor,
            total_size,
            256,
            3,
            Duration::from_millis(1),
            move |range, chunk, is_final| {
                ranges_clone.borrow_mut().push((range, chunk.len(), is_final));
                assembled_clone.borrow_mut().extend_from_slice(&chunk);
                async move { Ok(None) }
            },
        )
        .await
        .expect("upload should succeed");

        let ranges = recorded_ranges.borrow();
        assert_eq!(
            *ranges,
            vec![
                ("bytes 0-255/600".to_string(), 256, false),
                ("bytes 256-511/600".to_string(), 256, false),
                ("bytes 512-599/600".to_string(), 88, true),
            ]
        );
        assert_eq!(*assembled.borrow(), data);
    }

    #[fuchsia::test]
    async fn test_upload_reader_resumable_partial_range_and_retry() {
        let data: Vec<u8> = (0..100).collect();
        let total_size = data.len() as u64;
        let mut cursor = Cursor::new(data.clone());

        let calls = Rc::new(RefCell::new(Vec::new()));
        let calls_clone = calls.clone();

        upload_reader_resumable(
            &mut cursor,
            total_size,
            50,
            3,
            Duration::from_millis(1),
            move |range, chunk, is_final| {
                let call_idx = {
                    let mut c = calls_clone.borrow_mut();
                    c.push((range, chunk, is_final));
                    c.len()
                };
                async move {
                    match call_idx {
                        // First chunk (0..50): server commits only 0..29 (next offset = 30)
                        1 => Ok(Some(30)),
                        // Second chunk (30..80): simulate transient network failure
                        2 => Err(GceError::Transport {
                            url: Url::parse("https://storage.googleapis.com/upload").unwrap(),
                            source: Box::new(std::io::Error::other("transient network failure")),
                        }),
                        // Retry of second chunk (30..80): succeeds completely
                        3 => Ok(Some(80)),
                        // Final chunk (80..100): succeeds
                        4 => Ok(None),
                        _ => unreachable!(),
                    }
                }
            },
        )
        .await
        .expect("upload with partial range and retry should succeed");

        let recorded = calls.borrow();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[0].0, "bytes 0-49/100");
        assert_eq!(recorded[1].0, "bytes 30-79/100");
        assert_eq!(recorded[2].0, "bytes 30-79/100");
        assert_eq!(recorded[3].0, "bytes 80-99/100");
        assert!(recorded[3].2);
    }

    #[fuchsia::test]
    async fn test_upload_reader_resumable_empty_file() {
        let mut cursor = Cursor::new(Vec::<u8>::new());
        let recorded = Rc::new(RefCell::new(Vec::new()));
        let recorded_clone = recorded.clone();

        upload_reader_resumable(
            &mut cursor,
            0,
            256,
            1,
            Duration::from_millis(1),
            move |range, chunk, is_final| {
                recorded_clone.borrow_mut().push((range, chunk.len(), is_final));
                async move { Ok(None) }
            },
        )
        .await
        .expect("empty upload should succeed");

        assert_eq!(*recorded.borrow(), vec![("bytes */0".to_string(), 0, true)]);
    }

    #[fuchsia::test]
    fn test_ssh_firewall_rule_name() {
        assert_eq!(
            super::ssh_firewall_rule_name_for_mode("default", false),
            "allow-ssh-ingress-default"
        );
        assert_eq!(
            super::ssh_firewall_rule_name_for_mode("global/networks/default", false),
            "allow-ssh-ingress-default"
        );
        assert_eq!(
            super::ssh_firewall_rule_name_for_mode("global/networks/custom-net/", false),
            "allow-ssh-ingress-custom-net"
        );
        assert_eq!(super::ssh_firewall_rule_name_for_mode("", false), "allow-ssh-ingress-default");
        assert_eq!(
            super::ssh_firewall_rule_name_for_mode("///", false),
            "allow-ssh-ingress-default"
        );
        assert_eq!(
            super::ssh_firewall_rule_name_for_mode("custom-net", true),
            "allow-iap-ssh-ingress-custom-net"
        );

        assert_eq!(
            super::ssh_firewall_candidate_names_for_mode("default", false),
            vec!["allow-ssh-ingress-default", "default-allow-ssh"]
        );
        assert_eq!(
            super::ssh_firewall_candidate_names_for_mode("global/networks/default", false),
            vec!["allow-ssh-ingress-default", "default-allow-ssh"]
        );
        assert_eq!(
            super::ssh_firewall_candidate_names_for_mode("global/networks/custom-net/", false),
            vec!["allow-ssh-ingress-custom-net"]
        );
        assert_eq!(
            super::ssh_firewall_candidate_names_for_mode("default", true),
            vec!["allow-iap-ssh-ingress-default", "default-allow-ssh"]
        );
        assert_eq!(
            super::ssh_firewall_candidate_names_for_mode("custom-net", true),
            vec!["allow-iap-ssh-ingress-custom-net"]
        );
    }

    #[fuchsia::test]
    async fn test_ensure_ssh_firewall_rule_creates_with_iap_range() {
        let (base_url, recorded, server) = spawn_mock_http_server(2, |method, path, _body| {
            if method == "GET"
                && path
                    == "/compute/v1/projects/my-proj/global/firewalls/allow-iap-ssh-ingress-my-vpc"
            {
                (404, "Not Found", r#"{"error":{"code":404}}"#.to_string())
            } else if method == "POST" && path == "/compute/v1/projects/my-proj/global/firewalls" {
                (200, "OK", r#"{"name":"op-1","status":"DONE"}"#.to_string())
            } else {
                (500, "Internal Server Error", format!("unexpected {method} {path}"))
            }
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        let mut warn = Vec::new();
        client
            .ensure_ssh_firewall_rule_with_ranges(
                "my-proj",
                "my-vpc",
                &[IAP_SSH_INGRESS_SOURCE_RANGE],
                &mut warn,
            )
            .await
            .expect("ensure IAP firewall rule");
        server.await;

        assert!(warn.is_empty(), "unexpected warning: {}", String::from_utf8_lossy(&warn));
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(
            reqs[0].path,
            "/compute/v1/projects/my-proj/global/firewalls/allow-iap-ssh-ingress-my-vpc"
        );
        assert_eq!(reqs[1].method, "POST");
        assert_eq!(reqs[1].path, "/compute/v1/projects/my-proj/global/firewalls");
        let rule: FirewallRule = serde_json::from_str(&reqs[1].body).expect("parse inserted rule");
        assert_eq!(rule.name, "allow-iap-ssh-ingress-my-vpc");
        assert_eq!(rule.network.as_deref(), Some("global/networks/my-vpc"));
        assert_eq!(rule.source_ranges, vec![IAP_SSH_INGRESS_SOURCE_RANGE]);
    }

    #[fuchsia::test]
    async fn test_ensure_ssh_firewall_rule_downgrades_get_403_to_warning() {
        let (base_url, recorded, server) = spawn_mock_http_server(1, |method, _path, _body| {
            assert_eq!(method, "GET");
            (403, "Forbidden", r#"{"error":{"code":403,"message":"forbidden"}}"#.to_string())
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        let mut warn = Vec::new();
        client
            .ensure_ssh_firewall_rule_with_ranges(
                "my-proj",
                "my-vpc",
                &[IAP_SSH_INGRESS_SOURCE_RANGE],
                &mut warn,
            )
            .await
            .expect("403 on GET should downgrade to warning");
        server.await;

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let warn_str = String::from_utf8(warn).unwrap();
        assert!(warn_str.contains("403 Forbidden"), "{warn_str}");
        assert!(warn_str.contains("gce.skip_firewall_check"), "{warn_str}");
    }

    #[fuchsia::test]
    async fn test_ensure_ssh_firewall_rule_warns_on_insert_403_with_custom_range() {
        let (base_url, recorded, server) = spawn_mock_http_server(2, |method, _path, _body| {
            if method == "GET" {
                (404, "Not Found", r#"{"error":{"code":404}}"#.to_string())
            } else {
                (403, "Forbidden", r#"{"error":{"code":403,"message":"no create"}}"#.to_string())
            }
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        let mut warn = Vec::new();
        client
            .ensure_ssh_firewall_rule_with_ranges(
                "my-proj",
                "custom-vpc",
                &["10.20.0.0/16"],
                &mut warn,
            )
            .await
            .expect("403 on POST should warn and return Ok");
        server.await;

        assert_eq!(recorded.lock().unwrap().len(), 2);
        let warn_str = String::from_utf8(warn).unwrap();
        assert!(warn_str.contains("--source-ranges=10.20.0.0/16"), "{warn_str}");
        assert!(warn_str.contains("--network=global/networks/custom-vpc"), "{warn_str}");
    }

    #[fuchsia::test]
    async fn test_ensure_ssh_firewall_rule_propagates_non_403_get_error() {
        let (base_url, _recorded, server) = spawn_mock_http_server(1, |_method, _path, _body| {
            (500, "Internal Server Error", "boom".to_string())
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        let mut warn = Vec::new();
        let err = client
            .ensure_ssh_firewall_rule_with_ranges(
                "my-proj",
                "my-vpc",
                &[DEFAULT_SSH_INGRESS_SOURCE_RANGE],
                &mut warn,
            )
            .await
            .expect_err("500 on GET should propagate");
        server.await;
        assert!(matches!(err, GceError::Api { status: StatusCode::INTERNAL_SERVER_ERROR, .. }));
    }

    #[fuchsia::test]
    fn test_firewall_project_for_network() {
        assert_eq!(
            super::firewall_project_for_network("service-proj", "global/networks/default"),
            "service-proj"
        );
        assert_eq!(
            super::firewall_project_for_network("service-proj", "global/networks/custom-vpc"),
            "service-proj"
        );
        assert_eq!(
            super::firewall_project_for_network(
                "service-proj",
                "projects/host-proj/global/networks/shared-vpc"
            ),
            "host-proj"
        );
        assert_eq!(
            super::firewall_project_for_network(
                "service-proj",
                "https://www.googleapis.com/compute/v1/projects/host-proj/global/networks/shared-vpc"
            ),
            "host-proj"
        );
    }

    #[fuchsia::test]
    async fn test_ensure_ssh_firewall_rule_uses_shared_vpc_host_project() {
        let (base_url, recorded, server) = spawn_mock_http_server(2, |method, path, _body| {
            if method == "GET"
                && path
                    == "/compute/v1/projects/host-proj/global/firewalls/allow-iap-ssh-ingress-shared-vpc"
            {
                (404, "Not Found", r#"{"error":{"code":404}}"#.to_string())
            } else if method == "POST" && path == "/compute/v1/projects/host-proj/global/firewalls"
            {
                (403, "Forbidden", r#"{"error":{"code":403,"message":"denied"}}"#.to_string())
            } else {
                (500, "Internal Server Error", format!("unexpected {method} {path}"))
            }
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        let mut warn = Vec::new();
        client
            .ensure_ssh_firewall_rule_with_ranges(
                "service-proj",
                "projects/host-proj/global/networks/shared-vpc",
                &[IAP_SSH_INGRESS_SOURCE_RANGE],
                &mut warn,
            )
            .await
            .expect("Shared VPC firewall check should target host project");
        server.await;

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].path,
            "/compute/v1/projects/host-proj/global/firewalls/allow-iap-ssh-ingress-shared-vpc"
        );
        assert_eq!(reqs[1].path, "/compute/v1/projects/host-proj/global/firewalls");
        let warn_str = String::from_utf8(warn).unwrap();
        assert!(warn_str.contains("--project=host-proj"), "{warn_str}");
        assert!(!warn_str.contains("--project=service-proj"), "{warn_str}");
    }

    #[fuchsia::test]
    fn test_ssh_firewall_rule_name_caps_at_63_chars() {
        let long_net_a = format!("vpc-{}", "a".repeat(59));
        let long_net_b = format!("vpc-{}b", "a".repeat(58));
        assert_eq!(long_net_a.len(), 63);
        assert_eq!(long_net_b.len(), 63);

        for is_iap in [false, true] {
            let rule_a = super::ssh_firewall_rule_name_for_mode(&long_net_a, is_iap);
            let rule_b = super::ssh_firewall_rule_name_for_mode(&long_net_b, is_iap);
            assert!(rule_a.len() <= 63, "rule_a len {}: {rule_a}", rule_a.len());
            assert!(rule_b.len() <= 63, "rule_b len {}: {rule_b}", rule_b.len());
            assert!(!rule_a.ends_with('-'), "{rule_a}");
            assert!(!rule_a.contains("--"), "{rule_a}");
            assert_eq!(rule_a, super::ssh_firewall_rule_name_for_mode(&long_net_a, is_iap));
            assert_ne!(rule_a, rule_b);
            assert!(
                rule_a.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{rule_a}"
            );
        }

        // Truncation landing right on a hyphen must strip the trailing hyphen before adding `-hash`.
        // IAP prefix is 22 chars; max_suffix_len is 63 - 22 - 1 - 8 = 32, so index 31 is `-`.
        let hyphen_boundary_net = format!("{}-{}", "a".repeat(31), "b".repeat(20));
        let iap_rule = super::ssh_firewall_rule_name_for_mode(&hyphen_boundary_net, true);
        assert!(iap_rule.len() <= 63, "{iap_rule}");
        assert!(!iap_rule.contains("--"), "{iap_rule}");
        assert!(!iap_rule.ends_with('-'), "{iap_rule}");
    }

    #[fuchsia::test]
    async fn test_delete_gcs_file_handles_204_404_and_403() {
        let (base_url, recorded, server) = spawn_mock_http_server(3, |method, path, _body| {
            assert_eq!(method, "DELETE");
            if path.ends_with("/ok.tar.gz") {
                (204, "No Content", String::new())
            } else if path.ends_with("/missing.tar.gz") {
                (404, "Not Found", "not found".to_string())
            } else {
                (403, "Forbidden", "denied".to_string())
            }
        })
        .await;

        let client = client_with_base(&base_url, "tok");
        client.delete_gcs_file("my-bucket", "ok.tar.gz").await.expect("204 succeeds");
        client.delete_gcs_file("my-bucket", "missing.tar.gz").await.expect("404 succeeds");
        let err = client
            .delete_gcs_file("my-bucket", "denied.tar.gz")
            .await
            .expect_err("403 returns error");
        server.await;

        assert!(err.is_forbidden());
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].path, "/storage/v1/b/my-bucket/o/ok.tar.gz");
        assert_eq!(reqs[1].path, "/storage/v1/b/my-bucket/o/missing.tar.gz");
        assert_eq!(reqs[2].path, "/storage/v1/b/my-bucket/o/denied.tar.gz");
    }

    #[fuchsia::test]
    fn test_pending_operation_name() {
        let done = Operation { status: Some("DONE".to_string()), ..Default::default() };
        assert_eq!(super::pending_operation_name("p", GLOBAL, &done).unwrap(), None);

        let running = Operation {
            name: Some("operation-123".to_string()),
            status: Some("RUNNING".to_string()),
            ..Default::default()
        };
        assert_eq!(
            super::pending_operation_name("p", GLOBAL, &running).unwrap(),
            Some("operation-123")
        );

        // A pending operation without a name cannot be awaited, so dependent calls must not run.
        let nameless = Operation { status: Some("RUNNING".to_string()), ..Default::default() };
        let err = super::pending_operation_name("p", GLOBAL, &nameless).unwrap_err().to_string();
        assert!(err.contains("--project=p"), "{err}");

        let failed = Operation {
            status: Some("DONE".to_string()),
            error: Some(crate::models::OperationError {
                errors: vec![crate::models::OperationErrorItem {
                    code: Some("QUOTA_EXCEEDED".to_string()),
                    message: Some("out of quota".to_string()),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        };
        let err = super::pending_operation_name("p", GLOBAL, &failed).unwrap_err().to_string();
        assert!(err.contains("QUOTA_EXCEEDED: out of quota"), "{err}");
    }

    #[fuchsia::test]
    fn test_operation_scope_list_command() {
        let named = Operation { name: Some("operation-123".to_string()), ..Default::default() };
        assert_eq!(
            GLOBAL.list_command("my-proj", &named),
            "gcloud compute operations list --project=my-proj --global \
             --filter=\"name=operation-123\""
        );

        // Without a name, the target resource is the only handle the user has on the operation.
        let nameless = Operation {
            target_link: Some("https://compute.googleapis.com/vm".to_string()),
            ..Default::default()
        };
        assert_eq!(
            OperationScope::Zone("us-central1-a").list_command("my-proj", &nameless),
            "gcloud compute operations list --project=my-proj --zones=us-central1-a \
             --filter=\"targetLink=https://compute.googleapis.com/vm\""
        );
    }

    #[fuchsia::test]
    fn test_create_firewall_rule_command() {
        let rule = FirewallRule {
            name: "allow-ssh-ingress-default".to_string(),
            network: Some("global/networks/default".to_string()),
            source_ranges: vec!["172.253.30.0/23".to_string()],
            allowed: vec![FirewallAllowed {
                ip_protocol: "tcp".to_string(),
                ports: vec!["22".to_string()],
            }],
            direction: Some("INGRESS".to_string()),
            priority: Some(1000),
        };
        assert_eq!(
            super::create_firewall_rule_command("my-proj", &rule),
            "gcloud compute firewall-rules create allow-ssh-ingress-default --project=my-proj \
             --network=global/networks/default --direction=INGRESS \
             --source-ranges=172.253.30.0/23 --allow=tcp:22"
        );
    }

    #[fuchsia::test]
    fn test_remediation_hint() {
        let unauthorized = super::remediation_hint(Api::Compute, StatusCode::UNAUTHORIZED).unwrap();
        assert!(unauthorized.contains("ffx auth generate"), "{unauthorized}");
        assert!(unauthorized.contains("gce.auth_mode=metadata"), "{unauthorized}");
        assert!(
            super::remediation_hint(Api::Compute, StatusCode::FORBIDDEN)
                .unwrap()
                .contains("compute.googleapis.com")
        );
        assert!(
            super::remediation_hint(Api::Storage, StatusCode::FORBIDDEN)
                .unwrap()
                .contains("globally unique")
        );
        assert_eq!(super::remediation_hint(Api::Compute, StatusCode::NOT_FOUND), None);

        // Endpoints declare which API serves them, so the hint does not depend on the URL.
        assert_eq!(default_endpoints().images("my-proj").unwrap().api, Api::Compute);
        assert_eq!(default_endpoints().upload_gcs_object("b", "o").unwrap().api, Api::Storage);
    }
}
