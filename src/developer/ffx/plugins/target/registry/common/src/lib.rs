// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Code shared by the `ffx target registry` subcommands.

use ffx_target::{RegisteredTarget, TargetInfoQuery};
use fho::FfxError;
use safe_string::TermSafe;
use schemars::JsonSchema;
use serde::Serialize;
use std::fmt;
use thiserror::Error;

#[derive(FfxError, Error, Debug)]
pub enum RegistryError {
    #[user]
    #[error("No queries given. {0}")]
    NoQueries(&'static str),

    #[user]
    #[error("`--all` cannot be combined with target queries.")]
    AllWithQueries,

    #[user]
    #[error("No registrable targets were found. The registry was not changed.")]
    NoTargetsFound,

    #[user]
    #[error("Required argument `-c ssh.priv=` not specified. Unable to identify targets.")]
    MissingSshPrivKey,

    #[user]
    #[error(
        "Invalid query '{}': {}",
        TermSafe::from_str_escaped(query),
        TermSafe::from_str_escaped(reason)
    )]
    InvalidQuery { query: String, reason: String },

    #[user]
    #[error(
        "'{}' is an address, which `watch` can't keep current. Register it with `ffx target registry set`.",
        TermSafe::from_str_escaped(.0)
    )]
    AddressQuery(String),

    #[user]
    #[error("Discovery stopped, so the registry is no longer being kept current.")]
    DiscoveryEnded,

    #[user]
    #[error("No target found for '{}'. The registry was not changed.", TermSafe::from_str_escaped(.0))]
    NotFound(String),

    #[user]
    #[error(
        "Could not identify the target at '{}': {}. The registry was not changed.",
        TermSafe::from_str_escaped(query),
        TermSafe::from_str_escaped(reason)
    )]
    Unidentified { query: String, reason: String },

    #[user]
    #[error(
        "'{}' matches {count} targets. The registry was not changed.",
        TermSafe::from_str_escaped(query)
    )]
    Ambiguous { query: String, count: usize },

    #[user]
    #[error(
        "The target matching '{}' has no address to register; it may be in the bootloader. The registry was not changed.",
        TermSafe::from_str_escaped(.0)
    )]
    NotRegistrable(String),

    #[user]
    #[error(
        "'{}' and '{}' match the same target. The registry was not changed.",
        TermSafe::from_str_escaped(first),
        TermSafe::from_str_escaped(second)
    )]
    Duplicate { first: String, second: String },

    #[user]
    #[error("Failed to discover targets: {0}")]
    Discovery(#[source] ffx_target::FfxTargetCrateError),

    #[user]
    #[error("Failed to write the registry: {0}")]
    Write(#[source] ffx_target::FfxTargetCrateError),

    #[user]
    #[error("FFX Writer error: {0}")]
    FfxWriter(#[from] ffx_writer::Error),
}

/// One target as recorded in the registry.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct RegistryEntry {
    /// The target's nodename, if known.
    pub nodename: Option<String>,
    /// The target's serial number, if known.
    pub id: Option<String>,
    /// The address ffx connects to for this target.
    pub address: String,
}

impl From<&RegisteredTarget> for RegistryEntry {
    fn from(target: &RegisteredTarget) -> Self {
        Self {
            nodename: target.nodename.clone(),
            id: target.id.clone(),
            address: target.address.optional_port_str(),
        }
    }
}

/// Formats a [`RegistryEntry`] for human-readable display, escaping terminal control characters
/// via [`TermSafe::from_str_escaped`]. The struct fields and [`Serialize`] output retain the raw,
/// unescaped values.
impl fmt::Display for RegistryEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nodename = self.nodename.as_deref().map(TermSafe::from_str_escaped);
        let id = self.id.as_deref().map(TermSafe::from_str_escaped);
        write!(
            f,
            "{} (id: {}) at {}",
            nodename.as_deref().unwrap_or("<unknown>"),
            id.as_deref().unwrap_or("<unknown>"),
            TermSafe::from_str_escaped(&self.address),
        )
    }
}

/// Parses one non-empty target query.
pub fn parse_query(query: &str) -> Result<TargetInfoQuery, RegistryError> {
    let invalid = |reason: String| RegistryError::InvalidQuery { query: query.to_string(), reason };
    let parsed = TargetInfoQuery::try_from(query).map_err(|e| invalid(e.to_string()))?;
    if matches!(parsed, TargetInfoQuery::First) {
        return Err(invalid("the query is empty".to_string()));
    }
    Ok(parsed)
}
