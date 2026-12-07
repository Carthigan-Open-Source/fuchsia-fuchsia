// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde::Deserialize;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};
use thiserror::Error;

pub const MAX_ZBI_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_VBMETA_BYTES: u64 = 1024 * 1024;
pub const MAX_STORAGE_BYTES: u64 = 11 * 1024 * 1024 * 1024;
pub const ANDROID_SPARSE_MAGIC: [u8; 4] = [0x3a, 0xff, 0x26, 0xed];
pub const ANDROID_SPARSE_HEADER_MIN_BYTES: usize = 28;

#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("invalid fuchsia-boot JSON ({category}) at line {line}, column {column}")]
    InvalidJson { category: &'static str, line: usize, column: usize },

    #[error("unsupported fuchsia-boot metadata version {0} (expected 1)")]
    UnsupportedVersion(u32),

    #[error("invalid artifact specification for {kind}: {reason}")]
    InvalidArtifact { kind: &'static str, reason: String },

    #[error("core mode requires a storage specification")]
    MissingStorageForCore,

    #[error("invalid storage {field}: expected {expected}, got {actual}")]
    InvalidStorageMetadata { field: &'static str, expected: &'static str, actual: String },

    #[error("invalid URL for {kind}: {reason}")]
    InvalidUrl { kind: &'static str, reason: String },

    #[error("invalid sha256 for {kind}: {reason}")]
    InvalidSha256 { kind: &'static str, reason: String },

    #[error("invalid boot_nonce: expected 16 ASCII hex characters")]
    InvalidBootNonce,

    #[error("invalid extra_cmdline: {0}")]
    InvalidExtraCmdline(&'static str),

    #[error("storage payload does not start with a valid Android sparse header")]
    InvalidAndroidSparseHeader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootMode {
    Bringup,
    Core,
}

impl fmt::Display for BootMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootMode::Bringup => f.write_str("bringup"),
            BootMode::Core => f.write_str("core"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUrl {
    pub addr: SocketAddrV4,
    pub request_target: String,
    pub host_header: String,
    pub redacted: String,
}

impl fmt::Display for ValidatedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactSpec {
    pub url: ValidatedUrl,
    pub sha256: [u8; 32],
    pub sha256_hex: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageSpec {
    pub partition: String,
    pub format: String,
    pub artifact: ArtifactSpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootManifest {
    pub version: u32,
    pub mode: BootMode,
    pub zbi: ArtifactSpec,
    pub vbmeta: Option<ArtifactSpec>,
    pub storage: Option<StorageSpec>,
    pub boot_nonce: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBootManifest {
    version: u32,
    mode: BootMode,
    zbi: RawArtifactSpec,
    vbmeta: Option<RawArtifactSpec>,
    storage: Option<RawStorageSpec>,
    extra_cmdline: Option<String>,
    boot_nonce: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArtifactSpec {
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStorageSpec {
    partition: String,
    format: String,
    url: String,
    sha256: String,
    size: u64,
}

pub fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

pub fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn parse_sha256_hex(
    input: &str,
    kind: &'static str,
) -> Result<([u8; 32], String), MetadataError> {
    if input.len() != 64 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MetadataError::InvalidSha256 {
            kind,
            reason: format!("expected 64 hex characters, got length {}", input.len()),
        });
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in input.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| MetadataError::InvalidSha256 { kind, reason: "non-utf8".into() })?;
        out[idx] = u8::from_str_radix(s, 16).map_err(|_| MetadataError::InvalidSha256 {
            kind,
            reason: "invalid hex digit".into(),
        })?;
    }
    Ok((out, input.to_ascii_lowercase()))
}

pub fn validate_boot_nonce(input: &str) -> Result<String, MetadataError> {
    if input.len() != 16 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MetadataError::InvalidBootNonce);
    }
    Ok(input.to_ascii_lowercase())
}

pub fn parse_rfc1918_http_url(
    raw: &str,
    kind: &'static str,
) -> Result<ValidatedUrl, MetadataError> {
    let rest = raw.strip_prefix("http://").ok_or_else(|| MetadataError::InvalidUrl {
        kind,
        reason: "URL must use lowercase http:// scheme".into(),
    })?;

    if rest.is_empty() {
        return Err(MetadataError::InvalidUrl { kind, reason: "empty authority".into() });
    }

    let Some(slash_idx) = rest.find('/') else {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL must contain a non-empty path segment".into(),
        });
    };

    let authority = &rest[..slash_idx];
    let request_target = &rest[slash_idx..];

    if authority.contains('@') {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL authority must not contain credentials".into(),
        });
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "IPv6 addresses are not permitted".into(),
        });
    }
    if authority.contains('?') || authority.contains('#') {
        return Err(MetadataError::InvalidUrl { kind, reason: "malformed URL authority".into() });
    }

    let Some((ip_str, port_str)) = authority.split_once(':') else {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL authority must specify explicit <ipv4>:<port>".into(),
        });
    };

    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL port must be a valid decimal integer".into(),
        });
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| MetadataError::InvalidUrl { kind, reason: "URL port out of range".into() })?;
    if port == 0 {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL port 0 is not permitted".into(),
        });
    }

    let ip: Ipv4Addr = ip_str.parse().map_err(|_| MetadataError::InvalidUrl {
        kind,
        reason: "URL host must be a numeric IPv4 literal (DNS names disallowed)".into(),
    })?;

    if !is_rfc1918(ip) {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: format!("IPv4 address {ip} is outside RFC1918 private ranges"),
        });
    }

    if request_target.len() <= 1 || request_target.starts_with("/?") {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL must include a non-empty artifact path".into(),
        });
    }
    if request_target.contains('#') {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL must not contain a fragment".into(),
        });
    }
    if request_target.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err(MetadataError::InvalidUrl {
            kind,
            reason: "URL path contains control characters or whitespace".into(),
        });
    }

    let addr = SocketAddrV4::new(ip, port);
    let host_header = addr.to_string();
    let redacted = format!("http://{host_header}/<redacted>");

    Ok(ValidatedUrl { addr, request_target: request_target.to_owned(), host_header, redacted })
}

/// Redact any path segment / secret token or unparsed URL authority so logs never leak tokens.
pub fn redact_url_str(raw: &str) -> String {
    if let Ok(validated) = parse_rfc1918_http_url(raw, "artifact") {
        return validated.redacted;
    }
    "<redacted-url>".to_owned()
}

fn validate_artifact(
    raw: RawArtifactSpec,
    kind: &'static str,
    max_bytes: u64,
) -> Result<ArtifactSpec, MetadataError> {
    if raw.size == 0 || raw.size > max_bytes {
        return Err(MetadataError::InvalidArtifact {
            kind,
            reason: format!("size {} must be within 1..={}", raw.size, max_bytes),
        });
    }
    let url = parse_rfc1918_http_url(&raw.url, kind)?;
    let (sha256, sha256_hex) = parse_sha256_hex(&raw.sha256, kind)?;
    Ok(ArtifactSpec { url, sha256, sha256_hex, size: raw.size })
}

fn format_serde_category(category: serde_json::error::Category) -> &'static str {
    match category {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    }
}

pub fn parse_and_validate_manifest(json_str: &str) -> Result<BootManifest, MetadataError> {
    let raw: RawBootManifest =
        serde_json::from_str(json_str).map_err(|e| MetadataError::InvalidJson {
            category: format_serde_category(e.classify()),
            line: e.line(),
            column: e.column(),
        })?;

    if raw.version != 1 {
        return Err(MetadataError::UnsupportedVersion(raw.version));
    }

    let boot_nonce = validate_boot_nonce(&raw.boot_nonce)?;

    if raw.extra_cmdline.is_some() {
        return Err(MetadataError::InvalidExtraCmdline("extra_cmdline is not supported yet"));
    }

    let zbi = validate_artifact(raw.zbi, "zbi", MAX_ZBI_BYTES)?;
    let vbmeta =
        raw.vbmeta.map(|v| validate_artifact(v, "vbmeta", MAX_VBMETA_BYTES)).transpose()?;

    let storage = match raw.storage {
        Some(s) => {
            if s.partition != "fvm" {
                return Err(MetadataError::InvalidStorageMetadata {
                    field: "partition",
                    expected: "fvm",
                    actual: s.partition,
                });
            }
            if s.format != "android_sparse" {
                return Err(MetadataError::InvalidStorageMetadata {
                    field: "format",
                    expected: "android_sparse",
                    actual: s.format,
                });
            }
            let artifact = validate_artifact(
                RawArtifactSpec { url: s.url, sha256: s.sha256, size: s.size },
                "storage",
                MAX_STORAGE_BYTES,
            )?;
            Some(StorageSpec { partition: s.partition, format: s.format, artifact })
        }
        None => None,
    };

    if raw.mode == BootMode::Core && storage.is_none() {
        return Err(MetadataError::MissingStorageForCore);
    }

    Ok(BootManifest { version: raw.version, mode: raw.mode, zbi, vbmeta, storage, boot_nonce })
}

pub fn validate_android_sparse_header(prefix: &[u8]) -> Result<(), MetadataError> {
    if prefix.len() < ANDROID_SPARSE_HEADER_MIN_BYTES
        || prefix[..ANDROID_SPARSE_MAGIC.len()] != ANDROID_SPARSE_MAGIC
    {
        return Err(MetadataError::InvalidAndroidSparseHeader);
    }
    Ok(())
}
