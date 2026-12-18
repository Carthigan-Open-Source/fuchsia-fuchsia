// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::client::{
    Body, DEFAULT_NETWORK, DEFAULT_SSH_INGRESS_SOURCE_RANGE, GceClient,
    IAP_SSH_INGRESS_SOURCE_RANGE, normalize_subnetwork,
};
use crate::error::{GceError, IoContext as _, Result};
use crate::image::GceVmShape;
use crate::models::{DurationSpec, Scheduling};
use crate::tunnel::SshTunnelMode;
use crate::{GceInstanceData, GceTunnel};
use credentials::Credentials;
use discovery::gce_watcher::Instance;
use ffx_config::EnvironmentContext;
use fuchsia_async::{MonotonicInstant, TimeoutExt as _};
use fuchsia_hyper::new_https_client;
use gcs::auth::new_access_token;
use http_body_util::BodyExt as _;
use hyper::{Method, Request, StatusCode};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Config key selecting the authentication mode (`"user"` or `"metadata"`).
pub const GCE_AUTH_MODE_KEY: &str = "gce.auth_mode";
/// Config key for the default GCP project ID.
pub const GCE_PROJECT_KEY: &str = "gce.project";
/// Config key for the default GCE zone.
pub const GCE_ZONE_KEY: &str = "gce.zone";
/// Config key for the GCS bucket used to stage disk images.
pub const GCE_BUCKET_KEY: &str = "gce.bucket";
/// Config key overriding the GCE VM machine type.
pub const GCE_MACHINE_TYPE_KEY: &str = "gce.machine_type";
/// Legacy config key for overriding the default GCE VM machine type.
pub const GCE_LEGACY_DEFAULT_MACHINE_TYPE_KEY: &str = "gce.default_machine_type";
/// Config key for the GCE VPC network.
pub const GCE_NETWORK_KEY: &str = "gce.network";
/// Config key for the GCE VPC subnetwork.
pub const GCE_SUBNETWORK_KEY: &str = "gce.subnetwork";
/// Config key overriding SSH ingress CIDR source range(s) (comma-separated).
pub const GCE_SSH_INGRESS_SOURCE_RANGE_KEY: &str = "gce.ssh_ingress_source_range";
/// Config key controlling whether to skip SSH firewall rule checks/creation.
pub const GCE_SKIP_FIREWALL_CHECK_KEY: &str = "gce.skip_firewall_check";
/// Config key controlling whether GCE VMs are created with nested virtualization enabled.
pub const GCE_ENABLE_NESTED_VIRTUALIZATION_KEY: &str = "gce.enable_nested_virtualization";
/// Config key specifying default GCE instance labels (JSON object or comma-separated `k=v`).
pub const GCE_INSTANCE_LABELS_KEY: &str = "gce.instance_labels";
/// Config key specifying maximum instance run duration in seconds (0 disables).
pub const GCE_MAX_RUN_DURATION_SECONDS_KEY: &str = "gce.max_run_duration_seconds";
/// Config key for the optional VBMeta signing key path.
pub const GCE_VBMETA_KEY_CONFIG: &str = "gce.vbmeta.key";
/// Config key for the optional VBMeta key metadata path.
pub const GCE_VBMETA_METADATA_CONFIG: &str = "gce.vbmeta.metadata";

/// GCE scheduling termination action applied when `maxRunDuration` is configured.
pub const INSTANCE_TERMINATION_ACTION_DELETE: &str = "DELETE";

const GCE_METADATA_HOST_ENV: &str = "GCE_METADATA_HOST";
const DEFAULT_GCE_METADATA_HOST: &str = "169.254.169.254";
const METADATA_FLAVOR_HEADER: &str = "Metadata-Flavor";
const METADATA_FLAVOR_VALUE: &str = "Google";
const METADATA_TOKEN_PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/token";
const METADATA_PROJECT_PATH: &str = "/computeMetadata/v1/project/project-id";
const METADATA_ZONE_PATH: &str = "/computeMetadata/v1/instance/zone";
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_GCE_INSTANCE_LABELS: usize = 64;
const MAX_GCE_LABEL_LEN: usize = 63;

/// Authentication mode used by `ffx gce` to obtain Google Cloud API access tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthMode {
    /// Authenticate with user OAuth2 credentials (`ffx auth generate` or gcloud ADC).
    #[default]
    User,
    /// Authenticate directly against the GCE instance metadata server (`Metadata-Flavor: Google`).
    Metadata,
}

impl AuthMode {
    /// Parses a `gce.auth_mode` setting value.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "user" => Ok(Self::User),
            "metadata" => Ok(Self::Metadata),
            _ => Err(GceError::InvalidConfig {
                key: GCE_AUTH_MODE_KEY,
                value: value.to_string(),
                expected: "\"user\" or \"metadata\"",
            }),
        }
    }
}

/// Resolves the configured [`AuthMode`] from `gce.auth_mode`, defaulting to [`AuthMode::User`].
pub fn resolve_auth_mode(context: &EnvironmentContext) -> Result<AuthMode> {
    match resolve_config_string(context, None, GCE_AUTH_MODE_KEY) {
        Some(value) => AuthMode::parse(&value),
        None => Ok(AuthMode::User),
    }
}

#[derive(Debug, Deserialize)]
struct MetadataTokenResponse {
    access_token: String,
}

/// Execution context for GCE commands, encapsulating project, zone, and an authenticated GCE API
/// client.
#[derive(Debug)]
pub struct GceContext {
    pub env_context: EnvironmentContext,
    pub project: String,
    pub zone: String,
    pub client: GceClient,
}

impl GceContext {
    /// Initializes a `GceContext` by resolving project and zone from CLI flags, `ffx config`, or
    /// (in `metadata` auth mode) the GCE metadata server, and obtaining an access token.
    pub async fn new(
        env_context: EnvironmentContext,
        project_flag: Option<String>,
        zone_flag: Option<String>,
    ) -> Result<Self> {
        let metadata_host = std::env::var(GCE_METADATA_HOST_ENV).ok();
        let base_url = metadata_base_url(metadata_host.as_deref());
        Self::new_with_metadata_base_url(env_context, project_flag, zone_flag, &base_url).await
    }

    async fn new_with_metadata_base_url(
        env_context: EnvironmentContext,
        project_flag: Option<String>,
        zone_flag: Option<String>,
        metadata_base_url: &str,
    ) -> Result<Self> {
        match resolve_auth_mode(&env_context)? {
            AuthMode::User => {
                let project =
                    resolve_setting(&env_context, project_flag, "GCP project", "project")?;
                let zone = resolve_setting(&env_context, zone_flag, "GCE zone", "zone")?;

                let creds = load_credentials_or_adc().await;
                Self::new_with_credentials(env_context, project, zone, creds).await
            }
            AuthMode::Metadata => {
                let project = match resolve_config_string(
                    &env_context,
                    project_flag.as_deref(),
                    GCE_PROJECT_KEY,
                ) {
                    Some(p) => p,
                    None => fetch_metadata_project_from(metadata_base_url).await.ok_or(
                        GceError::MissingSetting { name: "GCP project", param: "project" },
                    )?,
                };
                let zone =
                    match resolve_config_string(&env_context, zone_flag.as_deref(), GCE_ZONE_KEY) {
                        Some(z) => z,
                        None => fetch_metadata_zone_from(metadata_base_url)
                            .await
                            .ok_or(GceError::MissingSetting { name: "GCE zone", param: "zone" })?,
                    };
                let access_token = fetch_metadata_access_token_from(metadata_base_url).await?;
                let client = GceClient::new(access_token);
                Ok(Self { env_context, project, zone, client })
            }
        }
    }

    /// Initializes a `GceContext` for a resolved project and zone using explicit `Credentials`.
    pub async fn new_with_credentials(
        env_context: EnvironmentContext,
        project: String,
        zone: String,
        creds: Credentials,
    ) -> Result<Self> {
        if creds.oauth2.refresh_token.is_empty() {
            return Err(GceError::MissingCredentials);
        }
        let access_token =
            new_access_token(&creds.gcs_credentials()).await.map_err(GceError::AccessToken)?;
        let client = GceClient::new(access_token);

        Ok(Self { env_context, project, zone, client })
    }

    /// Resolves the GCS bucket from `--bucket` or `gce.bucket`, falling back to
    /// `<project>-<default_suffix>`.
    pub fn resolve_bucket(&self, bucket_flag: Option<&str>, default_suffix: &str) -> String {
        resolve_config_string(&self.env_context, bucket_flag, GCE_BUCKET_KEY)
            .unwrap_or_else(|| format!("{}-{default_suffix}", self.project))
    }

    /// Returns `true` if a GCS bucket was explicitly specified via `--bucket` or `gce.bucket`.
    pub fn has_explicit_bucket(&self, bucket_flag: Option<&str>) -> bool {
        resolve_config_string(&self.env_context, bucket_flag, GCE_BUCKET_KEY).is_some()
    }

    /// Derives the GCE SSH serial port gateway endpoint for this context's zone.
    /// e.g. "us-central1-a" -> "us-central1-ssh-serialport.googleapis.com:9600"
    pub fn serial_endpoint(&self) -> String {
        get_serial_endpoint(&self.zone)
    }

    /// Reads instance state data for an instance in this context's project and zone.
    pub fn read_instance_data(&self, instance_name: &str) -> Result<Option<GceInstanceData>> {
        let instance = Instance::new(&self.project, &self.zone, instance_name)?;
        instance
            .read(&self.env_context)
            .io_context(|| format!("Failed to read GCE instance state for {}", instance.name))
    }

    /// Starts a background SSH tunnel to an instance in this context's project and zone.
    pub async fn start_tunnel(&self, instance_name: &str) -> Result<GceInstanceData> {
        GceTunnel::start_tunnel(&self.env_context, &self.project, &self.zone, instance_name).await
    }

    /// Stops the background SSH tunnel for an instance in this context's project and zone.
    pub fn stop_tunnel(&self, instance_name: &str) -> Result<()> {
        GceTunnel::stop_tunnel(&self.env_context, &self.project, &self.zone, instance_name)
    }

    /// Streams serial port output from an instance over the GCE SSH serial port gateway.
    pub async fn stream_ssh_serial<W: std::io::Write>(
        &self,
        instance_name: &str,
        port: u32,
        follow: bool,
        writer: &mut W,
    ) -> Result<()> {
        GceTunnel::stream_ssh_serial(
            &self.env_context,
            &self.project,
            &self.zone,
            instance_name,
            port,
            follow,
            writer,
        )
        .await
    }
}

/// Builds the metadata server base URL from `GCE_METADATA_HOST` (or the default
/// `169.254.169.254` link-local IP).
fn metadata_base_url(env_host: Option<&str>) -> String {
    let host = env_host
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GCE_METADATA_HOST)
        .trim_end_matches('/');
    if host.starts_with("http://") || host.starts_with("https://") {
        host.to_string()
    } else {
        format!("http://{host}")
    }
}

/// Sends a single GET request with `Metadata-Flavor: Google` to `url`.
async fn fetch_metadata_raw(url: &str) -> std::result::Result<(StatusCode, String), String> {
    let req = Request::builder()
        .method(Method::GET)
        .uri(url)
        .header(METADATA_FLAVOR_HEADER, METADATA_FLAVOR_VALUE)
        .body(Body::from(Vec::new()))
        .map_err(|e| e.to_string())?;
    let client = new_https_client();
    let fetch = async move {
        let res = client.request(req).await.map_err(|e| e.to_string())?;
        let status = res.status();
        let bytes = res.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        Ok::<_, String>((status, String::from_utf8_lossy(&bytes).into_owned()))
    };
    fetch
        .on_timeout(MonotonicInstant::now() + METADATA_REQUEST_TIMEOUT, || {
            Err(format!("timed out after {}s", METADATA_REQUEST_TIMEOUT.as_secs()))
        })
        .await
}

/// Fetches a bearer access token from the GCE metadata server.
async fn fetch_metadata_access_token_from(base_url: &str) -> Result<String> {
    let url = format!("{base_url}{METADATA_TOKEN_PATH}");
    let (status, body) = fetch_metadata_raw(&url)
        .await
        .map_err(|detail| GceError::MetadataAuth { url: url.clone(), detail })?;
    if !status.is_success() {
        return Err(GceError::MetadataAuth {
            url,
            detail: format!("HTTP {status}: {}", body.trim()),
        });
    }
    let parsed: MetadataTokenResponse =
        serde_json::from_str(&body).map_err(|e| GceError::MetadataAuth {
            url: url.clone(),
            detail: format!("invalid token JSON response: {e}"),
        })?;
    let token = parsed.access_token.trim().to_string();
    if token.is_empty() {
        return Err(GceError::MetadataAuth {
            url,
            detail: "metadata server returned an empty access_token".to_string(),
        });
    }
    Ok(token)
}

/// Queries an optional text metadata path, treating `404 Not Found` and transient failures as
/// `None` so callers fall back cleanly to explicit configuration.
async fn fetch_metadata_optional_string(base_url: &str, path: &str) -> Option<String> {
    let url = format!("{base_url}{path}");
    match fetch_metadata_raw(&url).await {
        Ok((StatusCode::OK, body)) => {
            let trimmed = body.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Ok((StatusCode::NOT_FOUND, _)) => {
            log::debug!("GCE metadata endpoint {url} returned 404 Not Found");
            None
        }
        Ok((status, body)) => {
            log::warn!("GCE metadata endpoint {url} returned HTTP {status}: {}", body.trim());
            None
        }
        Err(detail) => {
            log::warn!("Failed to query GCE metadata endpoint {url}: {detail}");
            None
        }
    }
}

async fn fetch_metadata_project_from(base_url: &str) -> Option<String> {
    fetch_metadata_optional_string(base_url, METADATA_PROJECT_PATH).await
}

async fn fetch_metadata_zone_from(base_url: &str) -> Option<String> {
    let raw = fetch_metadata_optional_string(base_url, METADATA_ZONE_PATH).await?;
    parse_metadata_zone(&raw)
}

/// Parses the zone name from a GCE metadata `instance/zone` response such as
/// `"projects/123456789/zones/us-central1-a"`.
fn parse_metadata_zone(raw: &str) -> Option<String> {
    raw.trim().rsplit('/').next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Loads Fuchsia [`Credentials`], falling back to Google Cloud Application Default Credentials
/// (`application_default_credentials.json`) if no OAuth2 refresh token is configured in
/// `~/.fuchsia/debug/google_credentials.json`.
async fn load_credentials_or_adc() -> Credentials {
    let mut creds = Credentials::load_or_new().await;
    if !creds.oauth2.refresh_token.is_empty() {
        return creds;
    }
    for path in adc_candidate_paths() {
        if let Some(oauth2) = load_adc_oauth2(&path) {
            log::debug!("Loaded OAuth2 credentials from {}", path.display());
            creds.oauth2 = oauth2;
            break;
        }
    }
    creds
}

/// Returns candidate paths for Google Cloud Application Default Credentials in priority order.
fn adc_candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        paths.push(path);
    }
    if let Some(dir) =
        std::env::var_os("CLOUDSDK_CONFIG").filter(|s| !s.is_empty()).map(PathBuf::from)
    {
        paths.push(dir.join("application_default_credentials.json"));
    }
    if let Some(home) = home::home_dir() {
        paths.push(home.join(".config/gcloud/application_default_credentials.json"));
    }
    paths
}

/// Parses an OAuth2 user credentials JSON file (such as `application_default_credentials.json`)
/// if it exists and contains a non-empty `refresh_token`.
fn load_adc_oauth2(path: &Path) -> Option<credentials::OAuth2Credentials> {
    let content = std::fs::read_to_string(path).ok()?;
    let oauth2: credentials::OAuth2Credentials = serde_json::from_str(&content).ok()?;
    (!oauth2.refresh_token.is_empty()).then_some(oauth2)
}

/// Derives the GCE SSH serial port gateway endpoint for a given zone.
/// e.g. "us-central1-a" -> "us-central1-ssh-serialport.googleapis.com:9600"
pub fn get_serial_endpoint(zone: &str) -> String {
    let parts: Vec<&str> = zone.split('-').collect();
    let region =
        if parts.len() > 1 { parts[..parts.len() - 1].join("-") } else { zone.to_string() };
    format!("{}-ssh-serialport.googleapis.com:9600", region.to_lowercase())
}

/// Returns the first non-empty value of `flag` or the `key` ffx config setting, trimmed.
///
/// Trimming keeps a stray space in a flag or config value from later failing validation of
/// project, zone, and instance names.
pub fn resolve_config_string(
    context: &EnvironmentContext,
    flag: Option<&str>,
    key: &str,
) -> Option<String> {
    flag.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).or_else(|| {
        context.get(key).ok().map(|s: String| s.trim().to_owned()).filter(|s| !s.is_empty())
    })
}

/// Resolves the GCE machine type from `--machine-type`, `gce.machine_type`, the legacy
/// `gce.default_machine_type` setting, or the architecture-specific default in `shape`.
pub fn resolve_machine_type(
    context: &EnvironmentContext,
    flag: Option<&str>,
    shape: GceVmShape,
) -> String {
    resolve_config_string(context, flag, GCE_MACHINE_TYPE_KEY)
        .or_else(|| resolve_config_string(context, None, GCE_LEGACY_DEFAULT_MACHINE_TYPE_KEY))
        .unwrap_or_else(|| shape.default_machine_type.to_string())
}

/// Resolves the GCE VPC network from `--network` or `gce.network`, defaulting to `"default"`.
///
/// The returned boolean is `true` if a network was explicitly specified via `--network` or set
/// to a non-default value in `gce.network`.
pub fn resolve_network(context: &EnvironmentContext, flag: Option<&str>) -> (String, bool) {
    if let Some(cli_net) = flag.map(str::trim).filter(|s| !s.is_empty()) {
        return (cli_net.to_string(), true);
    }
    match resolve_config_string(context, None, GCE_NETWORK_KEY) {
        Some(cfg_net) => {
            let is_explicit = cfg_net != DEFAULT_NETWORK;
            (cfg_net, is_explicit)
        }
        None => (DEFAULT_NETWORK.to_string(), false),
    }
}

/// Resolves and normalizes the optional GCE VPC subnetwork from `--subnetwork` or
/// `gce.subnetwork`.
pub fn resolve_subnetwork(
    context: &EnvironmentContext,
    flag: Option<&str>,
    zone: &str,
) -> Option<String> {
    resolve_config_string(context, flag, GCE_SUBNETWORK_KEY)
        .and_then(|s| normalize_subnetwork(zone, &s))
}

fn resolve_config_bool(
    context: &EnvironmentContext,
    key: &'static str,
    flag: bool,
) -> Result<bool> {
    if flag {
        return Ok(true);
    }
    match context.get::<serde_json::Value, _>(key) {
        Ok(serde_json::Value::Bool(b)) => Ok(b),
        Ok(serde_json::Value::Null) | Err(_) => Ok(false),
        Ok(serde_json::Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" | "false" => Ok(false),
            "true" => Ok(true),
            _ => Err(GceError::InvalidConfig {
                key,
                value: s,
                expected: "a boolean (`true` or `false`)",
            }),
        },
        Ok(other) => Err(GceError::InvalidConfig {
            key,
            value: other.to_string(),
            expected: "a boolean (`true` or `false`)",
        }),
    }
}

/// Resolves whether SSH ingress firewall rule inspection/creation should be skipped, checking
/// `--skip-firewall-check` and `gce.skip_firewall_check`.
pub fn resolve_skip_firewall_check(context: &EnvironmentContext, flag: bool) -> Result<bool> {
    resolve_config_bool(context, GCE_SKIP_FIREWALL_CHECK_KEY, flag)
}

/// Resolves whether hardware nested virtualization should be enabled on the GCE VM, checking
/// `--enable-nested-virtualization` and `gce.enable_nested_virtualization`.
pub fn resolve_enable_nested_virtualization(
    context: &EnvironmentContext,
    flag: bool,
) -> Result<bool> {
    resolve_config_bool(context, GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, flag)
}

/// Resolves the SSH ingress CIDR source range(s) from `gce.ssh_ingress_source_range` (comma-
/// separated), falling back to [`DEFAULT_SSH_INGRESS_SOURCE_RANGE`] for direct mode or
/// [`IAP_SSH_INGRESS_SOURCE_RANGE`] for Cloud IAP mode.
pub fn resolve_ssh_ingress_source_ranges(
    context: &EnvironmentContext,
    tunnel_mode: SshTunnelMode,
) -> Vec<String> {
    if let Some(configured) = resolve_config_string(context, None, GCE_SSH_INGRESS_SOURCE_RANGE_KEY)
    {
        let ranges: Vec<String> = configured
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !ranges.is_empty() {
            return ranges;
        }
    }
    match tunnel_mode {
        SshTunnelMode::Direct => vec![DEFAULT_SSH_INGRESS_SOURCE_RANGE.to_string()],
        SshTunnelMode::Iap => vec![IAP_SSH_INGRESS_SOURCE_RANGE.to_string()],
    }
}

/// Parses and validates a single `key=value` GCE instance label entry.
pub fn parse_label_entry(entry: &str) -> Result<(String, String)> {
    let trimmed = entry.trim();
    let Some((key, value)) = trimmed.split_once('=') else {
        return Err(GceError::InvalidConfig {
            key: GCE_INSTANCE_LABELS_KEY,
            value: entry.to_string(),
            expected: "`key=value` format",
        });
    };
    let key = key.trim();
    let value = value.trim();
    validate_gce_label(key, value)?;
    Ok((key.to_string(), value.to_string()))
}

/// Validates a GCE label key and value against Compute Engine naming constraints.
pub fn validate_gce_label(key: &str, value: &str) -> Result<()> {
    let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
    if key.is_empty()
        || key.len() > MAX_GCE_LABEL_LEN
        || !key.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        || !key.chars().all(valid_char)
    {
        return Err(GceError::InvalidConfig {
            key: GCE_INSTANCE_LABELS_KEY,
            value: format!("{key}={value}"),
            expected: "label keys of 1-63 lowercase ASCII letters, digits, `_`, or `-`, \
                       starting with a lowercase letter",
        });
    }
    if value.len() > MAX_GCE_LABEL_LEN || !value.chars().all(valid_char) {
        return Err(GceError::InvalidConfig {
            key: GCE_INSTANCE_LABELS_KEY,
            value: format!("{key}={value}"),
            expected: "label values of 0-63 lowercase ASCII letters, digits, `_`, or `-`",
        });
    }
    Ok(())
}

/// Resolves GCE instance labels by merging `gce.instance_labels` (JSON object, JSON array of
/// `key=value`, or comma-separated `key=value` string) with CLI `--label` entries (CLI wins on
/// duplicate keys).
pub fn resolve_instance_labels(
    context: &EnvironmentContext,
    cli_labels: &[String],
) -> Result<BTreeMap<String, String>> {
    let mut labels = BTreeMap::new();
    match context.get::<serde_json::Value, _>(GCE_INSTANCE_LABELS_KEY) {
        Ok(serde_json::Value::Null) | Err(_) => {}
        Ok(serde_json::Value::Object(map)) => {
            for (k, v) in map {
                let Some(val_str) = v.as_str() else {
                    return Err(GceError::InvalidConfig {
                        key: GCE_INSTANCE_LABELS_KEY,
                        value: format!("{k}={v}"),
                        expected: "string label values",
                    });
                };
                validate_gce_label(&k, val_str)?;
                labels.insert(k, val_str.to_string());
            }
        }
        Ok(serde_json::Value::String(s)) => {
            for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (k, v) = parse_label_entry(part)?;
                labels.insert(k, v);
            }
        }
        Ok(serde_json::Value::Array(items)) => {
            for item in items {
                let Some(entry) = item.as_str() else {
                    return Err(GceError::InvalidConfig {
                        key: GCE_INSTANCE_LABELS_KEY,
                        value: item.to_string(),
                        expected: "`key=value` string entries",
                    });
                };
                let (k, v) = parse_label_entry(entry)?;
                labels.insert(k, v);
            }
        }
        Ok(other) => {
            return Err(GceError::InvalidConfig {
                key: GCE_INSTANCE_LABELS_KEY,
                value: other.to_string(),
                expected: "a JSON object, list of `key=value` strings, or comma-separated `key=value` string",
            });
        }
    }

    for entry in cli_labels {
        let (k, v) = parse_label_entry(entry)?;
        labels.insert(k, v);
    }

    if labels.len() > MAX_GCE_INSTANCE_LABELS {
        return Err(GceError::InvalidConfig {
            key: GCE_INSTANCE_LABELS_KEY,
            value: format!("{} labels", labels.len()),
            expected: "at most 64 GCE instance labels",
        });
    }

    Ok(labels)
}

/// Resolves GCE instance [`Scheduling`] from `--max-run-duration-seconds` or
/// `gce.max_run_duration_seconds`.
///
/// Passing `Some(0)` on the CLI or configuring `0` disables `maxRunDuration` and returns
/// `Ok(None)` so no `scheduling` object is sent to Compute Engine.
pub fn resolve_instance_scheduling(
    context: &EnvironmentContext,
    max_run_duration_flag: Option<u64>,
) -> Result<Option<Scheduling>> {
    let seconds = match max_run_duration_flag {
        Some(0) => None,
        Some(secs) => Some(secs),
        None => resolve_max_run_duration_config(context)?,
    };
    Ok(seconds.map(|secs| Scheduling {
        max_run_duration: Some(DurationSpec { seconds: secs.to_string() }),
        instance_termination_action: Some(INSTANCE_TERMINATION_ACTION_DELETE.to_string()),
    }))
}

fn resolve_max_run_duration_config(context: &EnvironmentContext) -> Result<Option<u64>> {
    match context.get::<serde_json::Value, _>(GCE_MAX_RUN_DURATION_SECONDS_KEY) {
        Ok(serde_json::Value::Null) | Err(_) => Ok(None),
        Ok(serde_json::Value::Number(n)) => {
            let Some(secs) = n.as_u64() else {
                return Err(GceError::InvalidConfig {
                    key: GCE_MAX_RUN_DURATION_SECONDS_KEY,
                    value: n.to_string(),
                    expected: "a non-negative integer number of seconds",
                });
            };
            Ok((secs > 0).then_some(secs))
        }
        Ok(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let secs = trimmed.parse::<u64>().map_err(|_| GceError::InvalidConfig {
                key: GCE_MAX_RUN_DURATION_SECONDS_KEY,
                value: s.clone(),
                expected: "a non-negative integer number of seconds",
            })?;
            Ok((secs > 0).then_some(secs))
        }
        Ok(other) => Err(GceError::InvalidConfig {
            key: GCE_MAX_RUN_DURATION_SECONDS_KEY,
            value: other.to_string(),
            expected: "a non-negative integer number of seconds",
        }),
    }
}

fn resolve_setting(
    context: &EnvironmentContext,
    flag: Option<String>,
    name: &'static str,
    param: &'static str,
) -> Result<String> {
    let config_key = format!("gce.{param}");
    resolve_config_string(context, flag.as_deref(), &config_key)
        .ok_or(GceError::MissingSetting { name, param })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[fuchsia::test]
    async fn test_gce_context_unauthenticated() {
        let env = ffx_config::test_init().expect("test env");
        let res = GceContext::new_with_credentials(
            env.context.clone(),
            "test-project".to_string(),
            "test-zone".to_string(),
            Credentials::new(),
        )
        .await;
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(err.contains("No Google Cloud credentials found"));
        assert!(err.contains("ffx auth generate"));
        assert!(err.contains("gcloud auth application-default login"));
    }

    #[fuchsia::test]
    fn test_load_adc_oauth2() {
        let temp = tempfile::tempdir().expect("temp dir");
        let adc_path = temp.path().join("application_default_credentials.json");

        // Missing file returns None.
        assert!(load_adc_oauth2(&adc_path).is_none());

        // Valid ADC authorized_user JSON with refresh_token returns Some.
        std::fs::write(
            &adc_path,
            r#"{
                "account": "",
                "client_id": "test-client-id.apps.googleusercontent.com",
                "client_secret": "test-secret",
                "quota_project_id": "my-project",
                "refresh_token": "test-refresh-token",
                "type": "authorized_user",
                "universe_domain": "googleapis.com"
            }"#,
        )
        .expect("write adc file");
        let loaded = load_adc_oauth2(&adc_path).expect("should parse valid ADC");
        assert_eq!(loaded.client_id, "test-client-id.apps.googleusercontent.com");
        assert_eq!(loaded.client_secret, "test-secret");
        assert_eq!(loaded.refresh_token, "test-refresh-token");

        // Empty refresh_token returns None.
        std::fs::write(
            &adc_path,
            r#"{
                "client_id": "id",
                "client_secret": "secret",
                "refresh_token": ""
            }"#,
        )
        .expect("write empty adc file");
        assert!(load_adc_oauth2(&adc_path).is_none());
    }

    #[fuchsia::test]
    fn test_has_explicit_bucket() {
        let env = ffx_config::test_init().expect("test env");
        let ctx = GceContext {
            env_context: env.context.clone(),
            project: "my-gcp-project".to_string(),
            zone: "us-central1-a".to_string(),
            client: GceClient::new("token".to_string()),
        };
        assert!(!ctx.has_explicit_bucket(None));
        assert!(!ctx.has_explicit_bucket(Some("   ")));
        assert!(ctx.has_explicit_bucket(Some("custom-bucket")));

        let configured_env = ffx_config::test_env()
            .user_config("gce.bucket", "configured-bucket")
            .build()
            .expect("configured test env");
        let configured_ctx = GceContext {
            env_context: configured_env.context.clone(),
            project: "my-gcp-project".to_string(),
            zone: "us-central1-a".to_string(),
            client: GceClient::new("token".to_string()),
        };
        assert!(configured_ctx.has_explicit_bucket(None));
    }

    #[fuchsia::test]
    async fn test_gce_context_missing_zone() {
        let env = ffx_config::test_init().expect("test env");
        let res =
            GceContext::new(env.context.clone(), Some("test-project".to_string()), None).await;
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(err.contains("No GCE zone specified"));
        assert!(err.contains("ffx config set gce.zone"));
    }

    #[fuchsia::test]
    async fn test_gce_context_missing_project() {
        let env = ffx_config::test_init().expect("test env");
        let res = GceContext::new(env.context.clone(), None, Some("test-zone".to_string())).await;
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(err.contains("No GCP project specified"));
        assert!(err.contains("ffx config set gce.project"));
    }

    #[fuchsia::test]
    fn test_resolve_config_string_trims() {
        let env = ffx_config::test_env()
            .user_config("gce.project", "  configured-project  ")
            .build()
            .expect("test env");
        assert_eq!(
            resolve_config_string(&env.context, Some("  flag-project  "), "gce.project").as_deref(),
            Some("flag-project")
        );
        // A whitespace-only flag falls through to the (trimmed) config value.
        assert_eq!(
            resolve_config_string(&env.context, Some("   "), "gce.project").as_deref(),
            Some("configured-project")
        );
        assert_eq!(resolve_config_string(&env.context, None, "gce.zone"), None);
    }

    #[fuchsia::test]
    async fn test_gce_context_struct() {
        let env = ffx_config::test_init().expect("test env");
        let ctx = GceContext {
            env_context: env.context.clone(),
            project: "test-proj".to_string(),
            zone: "test-zone".to_string(),
            client: GceClient::new("token123".to_string()),
        };
        assert_eq!(ctx.project, "test-proj");
        assert_eq!(ctx.zone, "test-zone");
        assert_eq!(ctx.env_context.get::<String, _>("gce.project").ok(), Some("".to_string()));
    }

    #[fuchsia::test]
    fn test_serial_endpoint() {
        assert_eq!(
            get_serial_endpoint("us-central1-a"),
            "us-central1-ssh-serialport.googleapis.com:9600"
        );
        assert_eq!(
            get_serial_endpoint("europe-west1-b"),
            "europe-west1-ssh-serialport.googleapis.com:9600"
        );
    }

    #[fuchsia::test]
    fn test_resolve_bucket() {
        let env = ffx_config::test_init().expect("test env");
        let ctx = GceContext {
            env_context: env.context.clone(),
            project: "my-gcp-project".to_string(),
            zone: "us-central1-a".to_string(),
            client: GceClient::new("token".to_string()),
        };

        // Flag takes precedence
        assert_eq!(ctx.resolve_bucket(Some("custom-bucket"), "fuchsia-images"), "custom-bucket");
        assert_eq!(
            ctx.resolve_bucket(Some("  custom-bucket  "), "fuchsia-images"),
            "custom-bucket"
        );

        // Whitespace-only or empty flag falls back to default when config is unset
        assert_eq!(
            ctx.resolve_bucket(Some("   "), "fuchsia-images"),
            "my-gcp-project-fuchsia-images"
        );
        assert_eq!(ctx.resolve_bucket(None, "fuchsia-images"), "my-gcp-project-fuchsia-images");

        // Config fallback takes precedence over default
        let configured_env = ffx_config::test_env()
            .user_config("gce.bucket", "configured-bucket")
            .build()
            .expect("configured test env");
        let configured_ctx = GceContext {
            env_context: configured_env.context.clone(),
            project: "my-gcp-project".to_string(),
            zone: "us-central1-a".to_string(),
            client: GceClient::new("token".to_string()),
        };
        assert_eq!(configured_ctx.resolve_bucket(None, "fuchsia-images"), "configured-bucket");
        assert_eq!(
            configured_ctx.resolve_bucket(Some("   "), "fuchsia-images"),
            "configured-bucket"
        );
        assert_eq!(
            configured_ctx.resolve_bucket(Some("flag-override"), "fuchsia-images"),
            "flag-override"
        );

        // Whitespace-only config falls back to default
        let whitespace_env = ffx_config::test_env()
            .user_config("gce.bucket", "   ")
            .build()
            .expect("whitespace test env");
        let whitespace_ctx = GceContext {
            env_context: whitespace_env.context.clone(),
            project: "my-gcp-project".to_string(),
            zone: "us-central1-a".to_string(),
            client: GceClient::new("token".to_string()),
        };
        assert_eq!(
            whitespace_ctx.resolve_bucket(None, "fuchsia-images"),
            "my-gcp-project-fuchsia-images"
        );
    }

    async fn spawn_mock_metadata_server<F>(
        expected_requests: usize,
        handler: F,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<(String, bool)>>>, fuchsia_async::Task<()>)
    where
        F: Fn(&str, bool) -> (u16, &'static str, String) + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind metadata");
        let addr = listener.local_addr().expect("local addr");
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let task = fuchsia_async::Task::spawn(async move {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).await.expect("read");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&raw);
                let path = header_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                let has_flavor = header_str.lines().skip(1).any(|line| {
                    line.split_once(':').is_some_and(|(k, v)| {
                        k.eq_ignore_ascii_case(METADATA_FLAVOR_HEADER)
                            && v.trim() == METADATA_FLAVOR_VALUE
                    })
                });
                recorded_clone.lock().unwrap().push((path.clone(), has_flavor));
                let (status, reason, body) = handler(&path, has_flavor);
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.expect("write");
            }
        });
        (format!("http://{addr}"), recorded, task)
    }

    #[fuchsia::test]
    fn test_auth_mode_parsing_and_resolution() {
        assert_eq!(AuthMode::parse("").unwrap(), AuthMode::User);
        assert_eq!(AuthMode::parse("user").unwrap(), AuthMode::User);
        assert_eq!(AuthMode::parse("USER").unwrap(), AuthMode::User);
        assert_eq!(AuthMode::parse(" metadata ").unwrap(), AuthMode::Metadata);
        assert!(matches!(
            AuthMode::parse("unknown").unwrap_err(),
            GceError::InvalidConfig { key: GCE_AUTH_MODE_KEY, .. }
        ));

        let default_env = ffx_config::test_init().expect("default env");
        assert_eq!(resolve_auth_mode(&default_env.context).unwrap(), AuthMode::User);

        let metadata_env = ffx_config::test_env()
            .user_config(GCE_AUTH_MODE_KEY, "metadata")
            .build()
            .expect("metadata env");
        assert_eq!(resolve_auth_mode(&metadata_env.context).unwrap(), AuthMode::Metadata);
    }

    #[fuchsia::test]
    fn test_metadata_base_url_and_zone_parsing() {
        assert_eq!(metadata_base_url(None), "http://169.254.169.254");
        assert_eq!(metadata_base_url(Some("   ")), "http://169.254.169.254");
        assert_eq!(metadata_base_url(Some("127.0.0.1:8080")), "http://127.0.0.1:8080");
        assert_eq!(metadata_base_url(Some("http://127.0.0.1:8080/")), "http://127.0.0.1:8080");
        assert_eq!(
            metadata_base_url(Some("metadata.google.internal")),
            "http://metadata.google.internal"
        );

        assert_eq!(
            parse_metadata_zone("projects/123456789/zones/us-central1-a\n").as_deref(),
            Some("us-central1-a")
        );
        assert_eq!(parse_metadata_zone("us-west1-b").as_deref(), Some("us-west1-b"));
        assert_eq!(parse_metadata_zone("projects/123456789/zones/"), None);
        assert_eq!(parse_metadata_zone("   "), None);
    }

    #[fuchsia::test]
    async fn test_gce_context_metadata_auth_explicit_project_and_zone() {
        let (base_url, recorded, server) = spawn_mock_metadata_server(1, |path, has_flavor| {
            assert!(has_flavor, "Metadata-Flavor: Google header must be sent");
            assert_eq!(path, METADATA_TOKEN_PATH);
            (
                200,
                "OK",
                r#"{"access_token":"meta-tok-123","expires_in":3599,"token_type":"Bearer"}"#
                    .to_string(),
            )
        })
        .await;

        let env = ffx_config::test_env()
            .user_config(GCE_AUTH_MODE_KEY, "metadata")
            .user_config(GCE_PROJECT_KEY, "cfg-project")
            .user_config(GCE_ZONE_KEY, "us-central1-a")
            .build()
            .expect("metadata env");

        let ctx =
            GceContext::new_with_metadata_base_url(env.context.clone(), None, None, &base_url)
                .await
                .expect("metadata context should succeed");
        server.await;

        assert_eq!(ctx.project, "cfg-project");
        assert_eq!(ctx.zone, "us-central1-a");
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0], (METADATA_TOKEN_PATH.to_string(), true));
    }

    #[fuchsia::test]
    async fn test_gce_context_metadata_auth_zone_404_falls_back_gracefully() {
        // When `instance/zone` returns 404 and no zone is configured, return MissingSetting
        // prompting the user to supply `--zone` or `gce.zone`.
        let (base_url, recorded, server) = spawn_mock_metadata_server(2, |path, has_flavor| {
            assert!(has_flavor);
            if path == METADATA_PROJECT_PATH {
                (200, "OK", "meta-project".to_string())
            } else if path == METADATA_ZONE_PATH {
                (404, "Not Found", "not found".to_string())
            } else {
                (500, "Internal Server Error", format!("unexpected {path}"))
            }
        })
        .await;

        let env = ffx_config::test_env()
            .user_config(GCE_AUTH_MODE_KEY, "metadata")
            .build()
            .expect("metadata env");

        let err =
            GceContext::new_with_metadata_base_url(env.context.clone(), None, None, &base_url)
                .await
                .expect_err("missing zone after 404 should fail with MissingSetting");
        server.await;
        assert!(matches!(err, GceError::MissingSetting { param: "zone", .. }), "{err}");
        assert_eq!(recorded.lock().unwrap().len(), 2);

        // When explicit `--zone` is provided, `instance/zone` is skipped and token fetch succeeds.
        let (base_url2, _recorded2, server2) = spawn_mock_metadata_server(2, |path, has_flavor| {
            assert!(has_flavor);
            if path == METADATA_PROJECT_PATH {
                (200, "OK", "meta-project".to_string())
            } else if path == METADATA_TOKEN_PATH {
                (200, "OK", r#"{"access_token":"tok-after-404"}"#.to_string())
            } else {
                (500, "Internal Server Error", format!("unexpected {path}"))
            }
        })
        .await;
        let ctx = GceContext::new_with_metadata_base_url(
            env.context.clone(),
            None,
            Some("us-central1-a".to_string()),
            &base_url2,
        )
        .await
        .expect("explicit zone flag should succeed");
        server2.await;
        assert_eq!(ctx.project, "meta-project");
        assert_eq!(ctx.zone, "us-central1-a");
    }

    #[fuchsia::test]
    async fn test_gce_context_metadata_auth_discovers_project_and_zone() {
        let (base_url, _recorded, server) = spawn_mock_metadata_server(3, |path, has_flavor| {
            assert!(has_flavor);
            match path {
                METADATA_PROJECT_PATH => (200, "OK", "discovered-project\n".to_string()),
                METADATA_ZONE_PATH => (200, "OK", "projects/12345/zones/us-east1-b".to_string()),
                METADATA_TOKEN_PATH => (200, "OK", r#"{"access_token":"tok"}"#.to_string()),
                _ => (404, "Not Found", String::new()),
            }
        })
        .await;

        let env = ffx_config::test_env()
            .user_config(GCE_AUTH_MODE_KEY, "metadata")
            .build()
            .expect("metadata env");
        let ctx =
            GceContext::new_with_metadata_base_url(env.context.clone(), None, None, &base_url)
                .await
                .expect("auto-discover project and zone");
        server.await;
        assert_eq!(ctx.project, "discovered-project");
        assert_eq!(ctx.zone, "us-east1-b");
    }

    #[fuchsia::test]
    async fn test_gce_context_metadata_auth_token_error() {
        let (base_url, _recorded, server) = spawn_mock_metadata_server(1, |_path, _has_flavor| {
            (500, "Internal Server Error", "metadata unavailable".to_string())
        })
        .await;
        let env = ffx_config::test_env()
            .user_config(GCE_AUTH_MODE_KEY, "metadata")
            .build()
            .expect("metadata env");
        let err = GceContext::new_with_metadata_base_url(
            env.context.clone(),
            Some("p".to_string()),
            Some("us-central1-a".to_string()),
            &base_url,
        )
        .await
        .expect_err("500 token response must fail");
        server.await;
        assert!(matches!(err, GceError::MetadataAuth { .. }), "{err}");
    }

    #[fuchsia::test]
    fn test_resolve_machine_type_reconciles_defaults_and_legacy_key() {
        let x64 = crate::image::gce_vm_shape(sdk_metadata::CpuArchitecture::X64).unwrap();
        let arm64 = crate::image::gce_vm_shape(sdk_metadata::CpuArchitecture::Arm64).unwrap();

        // Default config does not break arm64 defaults.
        let default_env = ffx_config::test_init().expect("default env");
        assert_eq!(resolve_machine_type(&default_env.context, None, x64), "n2-standard-4");
        assert_eq!(resolve_machine_type(&default_env.context, None, arm64), "t2a-standard-4");

        // `gce.machine_type` overrides the architecture default.
        let machine_env = ffx_config::test_env()
            .user_config(GCE_MACHINE_TYPE_KEY, "n2-standard-8")
            .build()
            .expect("machine env");
        assert_eq!(resolve_machine_type(&machine_env.context, None, x64), "n2-standard-8");
        assert_eq!(resolve_machine_type(&machine_env.context, None, arm64), "n2-standard-8");
        assert_eq!(
            resolve_machine_type(&machine_env.context, Some("c2-standard-4"), arm64),
            "c2-standard-4"
        );

        // Legacy `gce.default_machine_type` still works if set explicitly without `gce.machine_type`.
        let legacy_env = ffx_config::test_env()
            .user_config(GCE_LEGACY_DEFAULT_MACHINE_TYPE_KEY, "e2-standard-4")
            .build()
            .expect("legacy env");
        assert_eq!(resolve_machine_type(&legacy_env.context, None, x64), "e2-standard-4");

        // `gce.machine_type` takes precedence over legacy `gce.default_machine_type`.
        let both_env = ffx_config::test_env()
            .user_config(GCE_LEGACY_DEFAULT_MACHINE_TYPE_KEY, "e2-standard-4")
            .user_config(GCE_MACHINE_TYPE_KEY, "n2-standard-16")
            .build()
            .expect("both env");
        assert_eq!(resolve_machine_type(&both_env.context, None, x64), "n2-standard-16");
    }

    #[fuchsia::test]
    fn test_resolve_network_subnetwork_and_firewall_settings() {
        let default_env = ffx_config::test_init().expect("default env");
        assert_eq!(resolve_network(&default_env.context, None), ("default".to_string(), false));
        assert_eq!(
            resolve_network(&default_env.context, Some("custom-vpc")),
            ("custom-vpc".to_string(), true)
        );
        assert_eq!(resolve_subnetwork(&default_env.context, None, "us-central1-a"), None);
        assert_eq!(
            resolve_subnetwork(&default_env.context, Some("my-subnet"), "us-central1-a").as_deref(),
            Some("regions/us-central1/subnetworks/my-subnet")
        );
        assert!(!resolve_skip_firewall_check(&default_env.context, false).unwrap());
        assert!(resolve_skip_firewall_check(&default_env.context, true).unwrap());
        assert_eq!(
            resolve_ssh_ingress_source_ranges(&default_env.context, SshTunnelMode::Direct),
            vec![DEFAULT_SSH_INGRESS_SOURCE_RANGE]
        );
        assert_eq!(
            resolve_ssh_ingress_source_ranges(&default_env.context, SshTunnelMode::Iap),
            vec![IAP_SSH_INGRESS_SOURCE_RANGE]
        );

        let configured_env = ffx_config::test_env()
            .user_config(GCE_NETWORK_KEY, "sandbox-vpc")
            .user_config(GCE_SUBNETWORK_KEY, "sandbox-subnet")
            .user_config(GCE_SKIP_FIREWALL_CHECK_KEY, true)
            .user_config(GCE_SSH_INGRESS_SOURCE_RANGE_KEY, "10.0.0.0/8, 35.235.240.0/20")
            .build()
            .expect("configured env");
        assert_eq!(
            resolve_network(&configured_env.context, None),
            ("sandbox-vpc".to_string(), true)
        );
        assert_eq!(
            resolve_subnetwork(&configured_env.context, None, "us-central1-a").as_deref(),
            Some("regions/us-central1/subnetworks/sandbox-subnet")
        );
        assert!(resolve_skip_firewall_check(&configured_env.context, false).unwrap());
        assert_eq!(
            resolve_ssh_ingress_source_ranges(&configured_env.context, SshTunnelMode::Direct),
            vec!["10.0.0.0/8", "35.235.240.0/20"]
        );
    }

    #[fuchsia::test]
    fn test_resolve_instance_labels() {
        let default_env = ffx_config::test_init().expect("default env");
        assert!(resolve_instance_labels(&default_env.context, &[]).unwrap().is_empty());

        // JSON object config merged with CLI override.
        let obj_env = ffx_config::test_env()
            .user_config(
                GCE_INSTANCE_LABELS_KEY,
                serde_json::json!({"managed-by": "ffx", "owner": "config-user"}),
            )
            .build()
            .expect("obj env");
        let merged = resolve_instance_labels(
            &obj_env.context,
            &["owner=cli-user".to_string(), "env=ci".to_string()],
        )
        .unwrap();
        assert_eq!(merged.get("managed-by").map(String::as_str), Some("ffx"));
        assert_eq!(merged.get("owner").map(String::as_str), Some("cli-user"));
        assert_eq!(merged.get("env").map(String::as_str), Some("ci"));

        // Comma-separated string config.
        let str_env = ffx_config::test_env()
            .user_config(GCE_INSTANCE_LABELS_KEY, "env=test, team=fuchsia")
            .build()
            .expect("str env");
        let parsed_str = resolve_instance_labels(&str_env.context, &[]).unwrap();
        assert_eq!(parsed_str.get("env").map(String::as_str), Some("test"));
        assert_eq!(parsed_str.get("team").map(String::as_str), Some("fuchsia"));

        // Invalid label syntax and uppercase keys fail validation.
        assert!(resolve_instance_labels(&default_env.context, &["no-equals".to_string()]).is_err());
        assert!(resolve_instance_labels(&default_env.context, &["Upper=val".to_string()]).is_err());
        assert!(resolve_instance_labels(&default_env.context, &["1bad=val".to_string()]).is_err());
        assert!(
            resolve_instance_labels(&default_env.context, &["key=BAD_VAL".to_string()]).is_err()
        );
        // Empty value is legal in GCE.
        let empty_val =
            resolve_instance_labels(&default_env.context, &["marker=".to_string()]).unwrap();
        assert_eq!(empty_val.get("marker").map(String::as_str), Some(""));
    }

    #[fuchsia::test]
    fn test_resolve_instance_scheduling() {
        let default_env = ffx_config::test_init().expect("default env");
        assert_eq!(resolve_instance_scheduling(&default_env.context, None).unwrap(), None);
        assert_eq!(resolve_instance_scheduling(&default_env.context, Some(0)).unwrap(), None);
        assert_eq!(
            resolve_instance_scheduling(&default_env.context, Some(7200)).unwrap(),
            Some(Scheduling {
                max_run_duration: Some(DurationSpec { seconds: "7200".to_string() }),
                instance_termination_action: Some("DELETE".to_string()),
            })
        );

        let configured_env = ffx_config::test_env()
            .user_config(GCE_MAX_RUN_DURATION_SECONDS_KEY, 3600)
            .build()
            .expect("configured env");
        assert_eq!(
            resolve_instance_scheduling(&configured_env.context, None).unwrap(),
            Some(Scheduling {
                max_run_duration: Some(DurationSpec { seconds: "3600".to_string() }),
                instance_termination_action: Some("DELETE".to_string()),
            })
        );
        // Explicit `--max-run-duration-seconds 0` disables configured duration.
        assert_eq!(resolve_instance_scheduling(&configured_env.context, Some(0)).unwrap(), None);

        // String numeric values are also accepted (e.g. from `ffx -c`).
        let str_env = ffx_config::test_env()
            .user_config(GCE_MAX_RUN_DURATION_SECONDS_KEY, "1800")
            .build()
            .expect("str env");
        assert_eq!(
            resolve_instance_scheduling(&str_env.context, None)
                .unwrap()
                .unwrap()
                .max_run_duration
                .unwrap()
                .seconds,
            "1800"
        );

        // Invalid values return InvalidConfig.
        let bad_env = ffx_config::test_env()
            .user_config(GCE_MAX_RUN_DURATION_SECONDS_KEY, "not-a-number")
            .build()
            .expect("bad env");
        assert!(matches!(
            resolve_instance_scheduling(&bad_env.context, None).unwrap_err(),
            GceError::InvalidConfig { key: GCE_MAX_RUN_DURATION_SECONDS_KEY, .. }
        ));
    }

    #[fuchsia::test]
    fn test_resolve_enable_nested_virtualization() {
        let default_env = ffx_config::test_init().expect("default env");
        assert!(!resolve_enable_nested_virtualization(&default_env.context, false).unwrap());
        assert!(resolve_enable_nested_virtualization(&default_env.context, true).unwrap());

        let bool_true_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, true)
            .build()
            .expect("bool true env");
        assert!(resolve_enable_nested_virtualization(&bool_true_env.context, false).unwrap());

        let bool_false_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, false)
            .build()
            .expect("bool false env");
        assert!(!resolve_enable_nested_virtualization(&bool_false_env.context, false).unwrap());
        assert!(resolve_enable_nested_virtualization(&bool_false_env.context, true).unwrap());

        let str_true_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, " TRUE ")
            .build()
            .expect("str true env");
        assert!(resolve_enable_nested_virtualization(&str_true_env.context, false).unwrap());

        let str_false_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, "false")
            .build()
            .expect("str false env");
        assert!(!resolve_enable_nested_virtualization(&str_false_env.context, false).unwrap());

        let str_empty_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, "")
            .build()
            .expect("str empty env");
        assert!(!resolve_enable_nested_virtualization(&str_empty_env.context, false).unwrap());

        let bad_str_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, "yes")
            .build()
            .expect("bad str env");
        assert!(matches!(
            resolve_enable_nested_virtualization(&bad_str_env.context, false).unwrap_err(),
            GceError::InvalidConfig { key: GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, .. }
        ));

        let bad_type_env = ffx_config::test_env()
            .user_config(GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, 1)
            .build()
            .expect("bad type env");
        assert!(matches!(
            resolve_enable_nested_virtualization(&bad_type_env.context, false).unwrap_err(),
            GceError::InvalidConfig { key: GCE_ENABLE_NESTED_VIRTUALIZATION_KEY, .. }
        ));
    }
}
